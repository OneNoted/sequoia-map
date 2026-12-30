use crate::handoff::{Gate, Service};
use crate::history::writer::WriterState;
use crate::services::territory_poller::serialize_all_formats;
use crate::state::{
    AppState, CachedWarController, ExtraTerrInfo, GuildColorMap, IngestTerritoryOverride,
    LiveSnapshot, PreSerializedEvent,
};
use chrono::{DateTime, Utc};
use sequoia_shared::{LiveState, WarControllerState};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Error, Result};
use std::sync::Arc;
use std::sync::atomic::Ordering;

#[derive(Serialize, Deserialize)]
struct Handoff<W = WriterState> {
    live: LiveState,
    writer: W,
    overrides: HashMap<String, IngestTerritoryOverride>,
    extra: HashMap<String, ExtraTerrInfo>,
    colors: GuildColorMap,
    wars: Option<(WarControllerState, DateTime<Utc>)>,
    next_poll: u64,
    #[serde(default)]
    access: Vec<([u8; 32], i64, bool)>,
}

pub struct Writer(tokio::task::AbortHandle);

impl Drop for Writer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn lock(db: &sqlx::PgPool) -> Result<sqlx_postgres::PgConnection> {
    let mut conn = db.acquire().await.map_err(Error::other)?.detach();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
    while !sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock(1936548176)")
        .fetch_one(&mut conn)
        .await
        .map_err(Error::other)?
    {
        if std::time::Instant::now() >= deadline {
            return Err(Error::other("map already has a writer"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    Ok(conn)
}

pub async fn writer(db: &sqlx::PgPool) -> Result<Writer> {
    let mut conn = lock(db).await?;
    if std::env::var_os("MAP_INSTANCE").is_some() {
        crate::db_migrations::writer_mode(db, true).await?;
        sqlx::query("INSERT INTO map_writer(instance,backend) VALUES(current_setting('application_name'),pg_backend_pid()) ON CONFLICT(singleton) DO UPDATE SET instance=excluded.instance, backend=excluded.backend")
            .execute(&mut conn).await.map_err(Error::other)?;
    }
    Ok(Writer(crate::spawn_essential(
        "PostgreSQL writer",
        async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                if !matches!(
                    tokio::time::timeout(
                        std::time::Duration::from_secs(3),
                        sqlx::query("SELECT 1").execute(&mut conn)
                    )
                    .await,
                    Ok(Ok(_))
                ) {
                    tracing::error!("lost PostgreSQL writer connection");
                    std::process::exit(1);
                }
            }
        },
    )))
}

impl Service for AppState {
    type Lease = Writer;

    async fn acquire(&self) -> Result<Writer> {
        writer(self.db.as_ref().unwrap()).await
    }

    async fn verify_lease(&self) -> Result<()> {
        sqlx::query(
            "SELECT 1 FROM map_writer w JOIN pg_locks l ON l.pid = w.backend
             WHERE w.instance = current_setting('application_name')
               AND l.locktype = 'advisory' AND l.classid = 0 AND l.objid = 1936548176
               AND l.objsubid = 1 AND l.granted",
        )
        .fetch_one(self.db.as_ref().unwrap())
        .await
        .map_err(Error::other)?;
        Ok(())
    }

    async fn legacy(&self) -> Result<()> {
        let db = self.db.as_ref().unwrap();
        let _lease = lock(db).await?;
        crate::db_migrations::writer_mode(db, false).await
    }

    async fn recover(&self) -> Result<()> {
        let db = self.db.as_ref().unwrap();
        let mut writer = WriterState::default();
        let floor = writer.recover(db).await.map_err(Error::other)?;
        self.resource_metrics
            .recover(db)
            .await
            .map_err(Error::other)?;
        let owners = crate::history::read::territories_at(db, crate::history::end_of_time())
            .await
            .map_err(Error::other)?
            .ownership;
        let mut live = self.live_snapshot.write().await;
        for (name, owner) in owners {
            let guild = sequoia_shared::GuildRef {
                uuid: owner.guild_uuid,
                name: owner.guild_name,
                prefix: owner.guild_prefix,
                color: owner.guild_color,
            };
            let acquired = owner.acquired_at.parse().map_err(Error::other)?;
            let territory =
                live.territories
                    .entry(name)
                    .or_insert_with(|| sequoia_shared::Territory {
                        guild: guild.clone(),
                        acquired,
                        location: sequoia_shared::Region {
                            start: [0; 2],
                            end: [0; 2],
                        },
                        resources: Default::default(),
                        connections: vec![],
                        runtime: None,
                    });
            territory.guild = guild;
            territory.acquired = acquired;
        }
        live.seq = floor;
        if !live.territories.is_empty() {
            let (snapshot, territories, state, ownership) =
                serialize_all_formats(floor, &live.timestamp, &live.territories)
                    .ok_or_else(|| Error::other("invalid recovered map"))?;
            live.snapshot_json = snapshot;
            live.territories_json = territories;
            live.live_state_json = state;
            live.ownership_json = ownership;
        }
        drop(live);
        self.next_seq.store(floor, Ordering::Relaxed);
        self.next_poll.store(0, Ordering::Relaxed);
        self.ingest_overrides.write().await.clear();
        *self.history.lock().await = writer;
        Ok(())
    }

    fn gate(&self) -> Gate {
        self.writer_gate.clone()
    }

    async fn save(&self) -> Result<Vec<u8>> {
        let mut writer = self.history.lock().await;
        if writer.has_pending() {
            writer.retry(self.db.as_ref().unwrap()).await;
            if writer.has_pending() {
                return Err(Error::other("history has uncommitted batches"));
            }
        }
        let live = self.live_snapshot.read().await;
        if live.territories.is_empty() || live.seq != self.next_seq.load(Ordering::Relaxed) {
            return Err(Error::other("no consistent live snapshot"));
        }
        let snapshot = Handoff {
            live: LiveState {
                seq: live.seq,
                timestamp: live.timestamp.clone(),
                territories: live.territories.clone(),
            },
            writer: &*writer,
            overrides: self.ingest_overrides.read().await.clone(),
            extra: self.extra_terr.read().await.clone(),
            colors: self.guild_colors.read().await.clone(),
            wars: self
                .warcontroller_cache
                .read()
                .await
                .as_ref()
                .map(|w| (w.state.clone(), w.fetched_at)),
            next_poll: self.next_poll.load(Ordering::Relaxed),
            access: self
                .war_access
                .iter()
                .filter_map(|entry| {
                    let (until, access) = *entry.value();
                    let remaining = until.checked_duration_since(std::time::Instant::now())?;
                    Some((
                        *entry.key(),
                        Utc::now().timestamp_millis() + remaining.as_millis() as i64,
                        access.known()?,
                    ))
                })
                .collect(),
        };
        Ok(serde_json::to_vec(&snapshot)?)
    }

    async fn load(&self, bytes: Vec<u8>) -> Result<()> {
        let snapshot: Handoff = if let Some(bytes) = bytes.strip_prefix(b"bootstrap\n") {
            let mut writer = WriterState::default();
            let floor = writer
                .recover(self.db.as_ref().unwrap())
                .await
                .map_err(Error::other)?;
            let mut live: LiveState = serde_json::from_slice(bytes)?;
            if live.territories.is_empty() || live.seq > floor {
                return Err(Error::other("invalid legacy snapshot"));
            }
            live.seq = floor;
            Handoff {
                live,
                writer,
                overrides: Default::default(),
                extra: Default::default(),
                colors: self.guild_colors.read().await.clone(),
                wars: None,
                next_poll: 0,
                access: vec![],
            }
        } else {
            serde_json::from_slice(&bytes)?
        };
        if let Some(db) = &self.db {
            self.resource_metrics
                .recover(db)
                .await
                .map_err(Error::other)?;
        }
        let LiveState {
            seq,
            timestamp,
            territories,
        } = snapshot.live;
        let (snapshot_json, territories_json, live_state_json, ownership_json) =
            serialize_all_formats(seq, &timestamp, &territories)
                .ok_or_else(|| Error::other("invalid snapshot"))?;
        *self.live_snapshot.write().await = LiveSnapshot {
            seq,
            timestamp,
            territories,
            snapshot_json,
            territories_json,
            live_state_json,
            ownership_json,
        };
        self.war_access.clear();
        for (key, expiry, granted) in snapshot.access {
            let left = expiry - Utc::now().timestamp_millis();
            if left > 0 {
                use crate::routes::war_access::WarAccess;
                let access = if granted {
                    WarAccess::Granted
                } else {
                    WarAccess::Denied
                };
                self.war_access.insert(
                    key,
                    (
                        std::time::Instant::now() + std::time::Duration::from_millis(left as u64),
                        access,
                    ),
                );
            }
        }
        self.draining.store(false, Ordering::Release);
        self.next_seq.store(seq, Ordering::Relaxed);
        self.next_poll.store(snapshot.next_poll, Ordering::Relaxed);
        *self.history.lock().await = snapshot.writer;
        *self.ingest_overrides.write().await = snapshot.overrides;
        *self.extra_terr.write().await = snapshot.extra;
        *self.guild_colors.write().await = snapshot.colors;
        if let Some((state, fetched_at)) = snapshot.wars {
            let json = Arc::new(serde_json::to_vec(&state)?.into());
            *self.warcontroller_cache.write().await = Some(CachedWarController {
                state,
                json,
                fetched_at,
            });
        }
        tracing::info!(seq, "restored live writer");
        Ok(())
    }

    fn drain(&self, draining: bool) {
        self.draining.store(draining, Ordering::Release);
        if draining {
            let _ = self.event_tx.send(PreSerializedEvent::Drain);
        }
    }
}
