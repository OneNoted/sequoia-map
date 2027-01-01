use std::collections::HashMap;
use std::io::{Error, Result};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sequoia_shared::{LiveState, WarControllerState};
use serde::{Deserialize, Serialize};
use sqlx_core::connection::Connection;
use tokio::sync::{RwLock, watch};
use tokio::time::{sleep, timeout};
use tracing::{error, info, warn};

use crate::history::writer::WriterState;
use crate::services::territory_poller::serialize_all_formats;
use crate::state::{
    AppState, CachedWarController, ExtraTerrInfo, GuildColorMap, IngestTerritoryOverride,
    LiveSnapshot, PreSerializedEvent,
};

pub type Gate = Arc<RwLock<()>>;

const LOOK: Duration = Duration::from_millis(250);
const ANSWER: Duration = Duration::from_secs(3);
const AGAIN: Duration = Duration::from_secs(1);

#[derive(Serialize, Deserialize)]
struct Handover<W = WriterState> {
    live: LiveState,
    writer: W,
    overrides: HashMap<String, IngestTerritoryOverride>,
    extra: HashMap<String, ExtraTerrInfo>,
    colors: GuildColorMap,
    wars: Option<(WarControllerState, DateTime<Utc>)>,
    next_poll: u64,
}

pub struct Lease(sqlx_postgres::PgConnection);

impl Lease {
    pub async fn free(db: &sqlx::PgPool) -> Result<Option<Self>> {
        let mut conn = db.acquire().await.map_err(Error::other)?.detach();
        let taken = sqlx::query_scalar("SELECT pg_try_advisory_lock(1936548176)")
            .fetch_one(&mut conn)
            .await
            .map_err(Error::other)?;
        Ok(if taken { Some(Self(conn)) } else { None })
    }

    async fn claim(db: &sqlx::PgPool) -> Result<Self> {
        let mut conn = db.acquire().await.map_err(Error::other)?.detach();
        sqlx::query("SELECT pg_advisory_lock(1936548176)")
            .execute(&mut conn)
            .await
            .map_err(Error::other)?;
        Ok(Self(conn))
    }

    async fn wanted(&mut self) -> Result<()> {
        loop {
            sleep(LOOK).await;
            let waiting = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
                   AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                   AND classid = 0 AND objid = 1936548176 AND objsubid = 1)",
            )
            .fetch_one(&mut self.0);
            if timeout(ANSWER, waiting).await?.map_err(Error::other)? {
                return Ok(());
            }
        }
    }
}

pub async fn start(state: &AppState, db: &sqlx::PgPool) -> Result<Lease> {
    let lease = match Lease::free(db).await? {
        Some(lease) => lease,
        None => {
            info!("another server is recording; preparing to take over");
            state.captures.load(db).await;
            Lease::claim(db).await?
        }
    };
    resume(state, db).await?;
    Ok(lease)
}

pub async fn keep(state: AppState, mut lease: Lease, mut stopping: watch::Receiver<bool>) {
    let Some(db) = state.db.clone() else { return };
    loop {
        let asked = tokio::select! {
            asked = lease.wanted() => asked,
            _ = stopping.wait_for(|stop| *stop) => Ok(()),
        };
        let paused = state.writer_gate.write().await;
        match asked {
            Ok(()) => {
                if let Err(error) = leave(&state, &db, &mut lease).await {
                    warn!(%error, "cannot hand recording over yet");
                    drop(paused);
                    sleep(AGAIN).await;
                    continue;
                }
                info!("handed recording over");
            }
            Err(error) => error!(%error, "lost the recording lock; paused until it is back"),
        }
        let _ = timeout(ANSWER, lease.0.close()).await;
        if *stopping.borrow() {
            return std::future::pending().await;
        }
        lease = regain(&state, &db).await;
    }
}

async fn leave(state: &AppState, db: &sqlx::PgPool, lease: &mut Lease) -> Result<()> {
    let saved = save(state, db).await?;
    sqlx::query(
        "INSERT INTO map_handover (state) VALUES ($1)
         ON CONFLICT (singleton) DO UPDATE SET state = excluded.state, saved_at = now()",
    )
    .bind(saved)
    .execute(&mut lease.0)
    .await
    .map_err(Error::other)?;
    Ok(())
}

async fn regain(state: &AppState, db: &sqlx::PgPool) -> Lease {
    loop {
        sleep(AGAIN).await;
        let lease = match Lease::free(db).await {
            Ok(Some(lease)) => lease,
            Ok(None) => continue,
            Err(error) => {
                warn!(%error, "cannot ask for the recording lock");
                continue;
            }
        };
        match resume(state, db).await {
            Ok(()) => return lease,
            Err(error) => warn!(%error, "cannot resume recording"),
        }
    }
}

async fn resume(state: &AppState, db: &sqlx::PgPool) -> Result<()> {
    let left = sqlx::query_as::<_, (Vec<u8>, bool)>(
        "DELETE FROM map_handover RETURNING state, saved_at > now() - interval '1 minute'",
    )
    .fetch_optional(db)
    .await
    .map_err(Error::other)?;
    let loaded = match left {
        Some((saved, true)) => load(state, &saved).await,
        _ => Err(Error::other("nothing recent was left")),
    };
    if let Err(reason) = loaded {
        info!(%reason, "reading the map back from its history");
        recover(state, db).await?;
    }
    state
        .resource_metrics
        .recover(db)
        .await
        .map_err(Error::other)?;
    let live = state.live_snapshot.read().await;
    if !live.territories.is_empty() {
        let _ = state.event_tx.send(PreSerializedEvent::Snapshot {
            seq: live.seq,
            json: live.snapshot_json.clone(),
        });
    }
    info!(seq = live.seq, "recording");
    Ok(())
}

fn rendered(live: LiveState) -> Result<LiveSnapshot> {
    let (snapshot_json, territories_json, live_state_json, ownership_json) =
        serialize_all_formats(live.seq, &live.timestamp, &live.territories)
            .ok_or_else(|| Error::other("the live map cannot be serialized"))?;
    Ok(LiveSnapshot {
        seq: live.seq,
        timestamp: live.timestamp,
        territories: live.territories,
        snapshot_json,
        territories_json,
        live_state_json,
        ownership_json,
    })
}

pub(crate) async fn recover(state: &AppState, db: &sqlx::PgPool) -> Result<()> {
    let mut writer = WriterState::default();
    let floor = writer.recover(db).await.map_err(Error::other)?;
    let owners = crate::history::read::territories_at(db, crate::history::end_of_time())
        .await
        .map_err(Error::other)?
        .ownership;
    let mut live = state.live_snapshot.write().await;
    for (name, owner) in owners {
        let guild = sequoia_shared::GuildRef {
            uuid: owner.guild_uuid,
            name: owner.guild_name,
            prefix: owner.guild_prefix,
            color: owner.guild_color,
        };
        let acquired = owner.acquired_at.parse().map_err(Error::other)?;
        let territory = live
            .territories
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
        *live = rendered(LiveState {
            seq: floor,
            timestamp: live.timestamp.clone(),
            territories: std::mem::take(&mut live.territories),
        })?;
    }
    drop(live);
    state.next_seq.store(floor, Ordering::Relaxed);
    state.next_poll.store(0, Ordering::Relaxed);
    state.ingest_overrides.write().await.clear();
    *state.history.lock().await = writer;
    Ok(())
}

pub(crate) async fn save(state: &AppState, db: &sqlx::PgPool) -> Result<Vec<u8>> {
    let mut writer = state.history.lock().await;
    if writer.has_pending() {
        writer.retry(db).await;
        if writer.has_pending() {
            return Err(Error::other("history has uncommitted batches"));
        }
    }
    let live = state.live_snapshot.read().await;
    if live.territories.is_empty() || live.seq != state.next_seq.load(Ordering::Relaxed) {
        return Err(Error::other("no consistent live snapshot"));
    }
    Ok(serde_json::to_vec(&Handover {
        live: LiveState {
            seq: live.seq,
            timestamp: live.timestamp.clone(),
            territories: live.territories.clone(),
        },
        writer: &*writer,
        overrides: state.ingest_overrides.read().await.clone(),
        extra: state.extra_terr.read().await.clone(),
        colors: state.guild_colors.read().await.clone(),
        wars: state
            .warcontroller_cache
            .read()
            .await
            .as_ref()
            .map(|wars| (wars.state.clone(), wars.fetched_at)),
        next_poll: state.next_poll.load(Ordering::Relaxed),
    })?)
}

pub(crate) async fn load(state: &AppState, saved: &[u8]) -> Result<()> {
    let saved: Handover = serde_json::from_slice(saved)?;
    let wars = match saved.wars {
        Some((wars, fetched_at)) => Some(CachedWarController {
            json: Arc::new(serde_json::to_vec(&wars)?.into()),
            state: wars,
            fetched_at,
        }),
        None => None,
    };
    let live = rendered(saved.live)?;
    state.next_seq.store(live.seq, Ordering::Relaxed);
    state.next_poll.store(saved.next_poll, Ordering::Relaxed);
    *state.live_snapshot.write().await = live;
    *state.history.lock().await = saved.writer;
    *state.ingest_overrides.write().await = saved.overrides;
    *state.extra_terr.write().await = saved.extra;
    *state.guild_colors.write().await = saved.colors;
    *state.warcontroller_cache.write().await = wars;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn soon<T>(work: impl Future<Output = T>) -> T {
        timeout(Duration::from_secs(10), work)
            .await
            .expect("the switch takes too long")
    }

    #[tokio::test]
    async fn recording_moves_to_a_waiting_server_and_back_when_that_one_dies() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            return;
        };
        let db = sqlx::PgPool::connect(&url).await.unwrap();
        let mut alone = db.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock(73019001)")
            .execute(&mut *alone)
            .await
            .unwrap();
        crate::db_migrations::run(&db).await.unwrap();
        crate::test_support::reset_history(&db).await;

        let first = AppState::new(Some(db.clone()));
        let lease = soon(start(&first, &db)).await.unwrap();
        let seq = first.next_seq.load(Ordering::Relaxed);
        *first.live_snapshot.write().await = rendered(LiveState {
            seq,
            timestamp: "2027-01-01T00:00:00Z".into(),
            territories: serde_json::from_value(serde_json::json!({"Ragni": {
                "guild": {"uuid": "g", "name": "Guild", "prefix": "G"},
                "acquired": "2027-01-01T00:00:00Z",
                "location": {"start": [1, 2], "end": [3, 4]}
            }}))
            .unwrap(),
        })
        .unwrap();
        first.next_poll.store(77, Ordering::Relaxed);
        let (stop, stopping) = watch::channel(false);
        tokio::spawn(keep(first.clone(), lease, stopping));

        let second = AppState::new(Some(db.clone()));
        let lease = soon(start(&second, &db)).await.unwrap();
        assert_eq!(
            second.live_snapshot.read().await.live_state_json,
            first.live_snapshot.read().await.live_state_json
        );
        assert_eq!(second.next_poll.load(Ordering::Relaxed), 77);
        assert!(first.writer_gate.try_read().is_err());
        assert!(Lease::free(&db).await.unwrap().is_none());

        let mut events = first.event_tx.subscribe();
        drop(lease);
        drop(soon(first.writer_gate.read()).await);
        assert!(matches!(
            events.try_recv(),
            Ok(PreSerializedEvent::Snapshot { .. })
        ));

        stop.send(true).unwrap();
        soon(async {
            while Lease::free(&db).await.unwrap().is_none() {
                sleep(LOOK).await;
            }
        })
        .await;
        let left: i64 = sqlx::query_scalar("SELECT count(*) FROM map_handover")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(left, 1);
    }
}
