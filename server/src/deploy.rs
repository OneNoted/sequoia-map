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
struct Handoff {
    live: LiveState,
    writer: WriterState,
    overrides: HashMap<String, IngestTerritoryOverride>,
    extra: HashMap<String, ExtraTerrInfo>,
    colors: GuildColorMap,
    wars: Option<(WarControllerState, DateTime<Utc>)>,
    next_poll: u64,
}

impl Service for AppState {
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
            writer: std::mem::take(&mut *writer),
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
        };
        let result = serde_json::to_vec(&snapshot);
        *writer = snapshot.writer;
        Ok(result?)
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
            }
        } else {
            serde_json::from_slice(&bytes)?
        };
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

    fn drain(&self) {
        self.draining.store(true, Ordering::Release);
        let _ = self.event_tx.send(PreSerializedEvent::Drain);
    }
}
