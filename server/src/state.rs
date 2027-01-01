use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use dashmap::DashMap;
use sequoia_shared::{
    ClaimDocumentV1, GuildRef, LiveState, MapIntelOverlay, MapIntelSummary, Resources,
    SeasonScalarSample, TerritoryMap, TerritoryRuntimeData, WarControllerState,
};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::{Mutex, RwLock, broadcast};
use tracing::warn;

use crate::config::{
    WYNNCRAFT_GUILD_LIST_URL, internal_ingest_token, map_image_assets_dir,
    max_history_sr_sample_rows, max_ingest_updates_per_request, seq_live_handoff_v1_enabled,
    sse_broadcast_buffer, upstream_connect_timeout, upstream_http_timeout,
};
use crate::history::writer::HistoryWriter;
use crate::map_image::MapImages;
use crate::map_image::board::Boards;
use crate::routes::war_access::WarAccess;
use crate::services::wynncraft_api::GuildSeasonDefinition;

pub type GuildColor = (u8, u8, u8);
pub type GuildColorMap = HashMap<String, GuildColor>;
pub type CachedScalarSample = (SeasonScalarSample, Arc<Bytes>);

fn initial_claim_id_seed() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let pid = u64::from(std::process::id());
    (now ^ (now >> 32) ^ pid) & u64::from(u32::MAX)
}

/// Normalize guild names for resilient color cache lookups.
/// - trims leading/trailing whitespace
/// - collapses interior whitespace to single spaces
/// - lowercases using Unicode rules
pub fn normalize_guild_color_key(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }

    let mut normalized = String::with_capacity(trimmed.len());
    let mut saw_whitespace = false;

    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            if !saw_whitespace {
                normalized.push(' ');
                saw_whitespace = true;
            }
            continue;
        }

        saw_whitespace = false;
        for lower in ch.to_lowercase() {
            normalized.push(lower);
        }
    }

    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

/// Build a normalized guild-color index for robust case/spacing-insensitive lookups.
pub fn build_guild_color_lookup(colors: &GuildColorMap) -> GuildColorMap {
    let mut lookup = HashMap::with_capacity(colors.len());
    for (guild_name, color) in colors {
        if let Some(key) = normalize_guild_color_key(guild_name) {
            lookup.entry(key).or_insert(*color);
        }
    }
    lookup
}

/// Resolve guild color by exact-name first, then normalized-name fallback.
pub fn lookup_guild_color(
    colors: &GuildColorMap,
    normalized_lookup: &GuildColorMap,
    guild_name: &str,
) -> Option<GuildColor> {
    colors.get(guild_name).copied().or_else(|| {
        normalize_guild_color_key(guild_name).and_then(|key| normalized_lookup.get(&key).copied())
    })
}

/// Pre-serialized SSE event — serialized once by the poller, shared by all clients via Arc.
#[derive(Debug, Clone)]
pub enum PreSerializedEvent {
    Drain,
    Snapshot {
        seq: u64,
        json: Arc<Bytes>,
    },
    Update {
        seq: u64,
        json: Arc<Bytes>,
    },
    RuntimeUpdate {
        seq: u64,
        json: Arc<Bytes>,
    },
    /// War controller state. Deliberately carries no `seq`: it rides the same SSE
    /// connection as territory events but is not part of their sequence stream, so it
    /// must never influence client-side gap detection or live resync.
    WarController {
        /// The payload's own `timestamp`, so a receiver can drop a frame older than what it
        /// has already emitted - seeds, lag replays and live frames can otherwise interleave.
        timestamp: i64,
        /// Whether this is a clear this server generated on its *own* clock, rather than a
        /// frame the backend stamped - today, the poller's staleness expiry. Every real
        /// frame carries the backend's clock, so a clear cannot be ordered against them:
        /// if the backend runs even slightly ahead, the drop loses the comparison and every
        /// connected client keeps rendering the war the cache was deliberately dropped for.
        /// A receiver must let these through unconditionally and never adopt the stamp as a
        /// watermark. An empty state the *backend* sent is ordinary data, and is `false`.
        clears: bool,
        json: Arc<Bytes>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IngestTerritoryOverride {
    pub guild: Option<GuildRef>,
    pub acquired: Option<DateTime<Utc>>,
    pub runtime: Option<TerritoryRuntimeData>,
    pub observed_at: DateTime<Utc>,
    pub confidence: f32,
}

#[derive(Debug, Clone)]
pub struct LiveSnapshot {
    pub seq: u64,
    pub timestamp: String,
    pub territories: TerritoryMap,
    pub snapshot_json: Arc<Bytes>,
    pub territories_json: Arc<Bytes>,
    pub live_state_json: Arc<Bytes>,
    pub ownership_json: Arc<Bytes>,
}

impl Default for LiveSnapshot {
    fn default() -> Self {
        let seq = 0;
        let timestamp = Utc::now().to_rfc3339();
        let territories = TerritoryMap::new();
        let live_state_json = serde_json::to_vec(&LiveState {
            seq,
            timestamp: timestamp.clone(),
            territories: territories.clone(),
        })
        .map(Bytes::from)
        .unwrap_or_else(|_| Bytes::from_static(br#"{"seq":0,"timestamp":"","territories":{}}"#));

        Self {
            seq,
            timestamp,
            territories,
            snapshot_json: Arc::new(Bytes::new()),
            territories_json: Arc::new(Bytes::from_static(b"{}")),
            live_state_json: Arc::new(live_state_json),
            ownership_json: Arc::new(Bytes::from_static(b"{}")),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtraTerrInfo {
    #[serde(default)]
    pub resources: Resources,
    #[serde(default)]
    pub connections: Vec<String>,
}

#[derive(Clone)]
pub struct AppState {
    pub writer_gate: crate::handover::Gate,
    pub draining: Arc<AtomicBool>,
    pub next_poll: Arc<AtomicU64>,
    pub live_snapshot: Arc<RwLock<LiveSnapshot>>,
    pub next_seq: Arc<AtomicU64>,
    /// Owns ownership changes to the live map and their durable history.
    pub history: Arc<HistoryWriter>,
    pub captures: Arc<crate::history::captures::Captures>,
    pub resource_metrics: Arc<crate::history::ticks::Metrics>,
    pub event_tx: broadcast::Sender<PreSerializedEvent>,
    pub guild_cache: Arc<DashMap<String, CachedGuild>>,
    pub guild_catalog_cache: Arc<RwLock<Option<CachedGuildCatalog>>>,
    pub season_leaderboard_cache: Arc<RwLock<Option<CachedSeasonLeaderboard>>>,
    pub season_leaderboard_fetch_lock: Arc<Mutex<()>>,
    pub guild_seasons_cache: Arc<RwLock<Option<CachedGuildSeasons>>>,
    pub guild_seasons_fetch_lock: Arc<Mutex<()>>,
    pub map_intel_cache: Arc<RwLock<Option<CachedMapIntel>>>,
    pub map_intel_fetch_lock: Arc<Mutex<()>>,
    /// War roles by Minecraft UUID from the public rank-profile feed. Public data only.
    pub rank_roles_cache: Arc<RwLock<Option<CachedRankRoles>>>,
    /// Held while the feed is read; holds when the last read failed, so reads back off.
    pub rank_roles_fetch_lock: Arc<Mutex<Option<DateTime<Utc>>>>,
    /// Recent war-feature access answers by session-token digest, with when each expires.
    pub war_access: Arc<DashMap<[u8; 32], (std::time::Instant, WarAccess)>>,
    /// Latest war controller state from the Sequoia backend, with its pre-serialized payload.
    pub warcontroller_cache: Arc<RwLock<Option<CachedWarController>>>,
    /// Extra territory data (resources, connections) from bundled and supplemental sources.
    pub extra_terr: Arc<RwLock<HashMap<String, ExtraTerrInfo>>>,
    pub extra_data_dirty: Arc<AtomicBool>,
    /// Guild name -> RGB color from Athena/Wynntils.
    pub guild_colors: Arc<RwLock<GuildColorMap>>,
    pub guild_colors_dirty: Arc<AtomicBool>,
    /// Canonical territory overrides from ingest service (ownership/runtime).
    pub ingest_overrides: Arc<RwLock<HashMap<String, IngestTerritoryOverride>>>,
    /// Latest computed season scalar sample and pre-serialized API payload.
    pub latest_scalar_sample: Arc<RwLock<Option<CachedScalarSample>>>,
    pub http_client: reqwest::Client,
    /// PostgreSQL history pool; tests may omit persistence.
    pub db: Option<PgPool>,
    pub seq_live_handoff_v1: bool,
    pub internal_ingest_token: Option<String>,
    pub max_ingest_updates_per_request: usize,
    pub max_history_sr_sample_rows: i64,
    pub next_claim_id: Arc<AtomicU64>,
    pub guild_catalog_url: Arc<String>,
    pub observability: Arc<ObservabilityCounters>,
    /// Renderer and caches behind the public map image endpoints.
    pub map_images: MapImages,
    pub map_boards: Boards,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedGuild {
    pub data: String,
    pub fetched_at: DateTime<Utc>,
    /// When Wynncraft produced `data`, which its CDN may have held before `fetched_at`.
    pub observed_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct CachedRankRoles {
    /// The feed's own Discord-sync staleness flag.
    pub stale: bool,
    pub roles: HashMap<String, Vec<sequoia_shared::member_war::WarRole>>,
    pub progression: HashMap<String, sequoia_shared::member_war::ProgressionRank>,
    /// Each positioned progression rank the feed holds, by Minecraft UUID.
    pub ranked: HashMap<String, RankedProfile>,
    /// Discord role position of each catalogued progression rank, by key.
    pub rank_positions: HashMap<String, i64>,
    /// When the backend built this snapshot. It keeps serving its last one, under the same
    /// stamp, while it cannot build another.
    pub generated_at: Option<DateTime<Utc>>,
    /// The oldest last full Discord sync among the feed's source guilds; `None` when any is
    /// missing or unreadable.
    pub synced_at: Option<DateTime<Utc>>,
    /// When this server received it.
    pub fetched_at: DateTime<Utc>,
}

/// A progression rank as the feed links it: the Discord account it is synced from, and the
/// rank's Discord role position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RankedProfile {
    pub discord_id: Option<String>,
    pub position: i64,
}

impl CachedRankRoles {
    /// Whether the progression rank the account (`uuid`, `discord_id`) holds is `floor` or
    /// above.
    ///
    /// Ranks compare by their Discord role positions, the hierarchy the feed itself uses to pick
    /// a member's rank. A UUID with no positioned rank is below every floor. `None` when that
    /// cannot be told: the catalog gives `floor` no position, or the feed links the UUID's rank
    /// to another Discord account, or to none.
    pub fn progression_at_least(&self, uuid: &str, discord_id: &str, floor: &str) -> Option<bool> {
        let floor = *self.rank_positions.get(floor)?;
        let Some(ranked) = self.ranked.get(uuid) else {
            return Some(false);
        };
        (ranked.discord_id.as_deref() == Some(discord_id)).then_some(ranked.position >= floor)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedGuildCatalogEntry {
    pub uuid: String,
    pub name: String,
    pub prefix: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedGuildCatalog {
    pub entries: Vec<CachedGuildCatalogEntry>,
    pub fetched_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CachedSeasonLeaderboardEntry {
    pub rank: u32,
    pub name: String,
    pub uuid: String,
    pub prefix: String,
    pub score: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedSeasonLeaderboard {
    pub season_id: i32,
    pub entries: Vec<CachedSeasonLeaderboardEntry>,
    pub fetched_at: DateTime<Utc>,
    /// When Wynncraft produced `entries`, which its CDN may have held before `fetched_at`.
    pub observed_at: DateTime<Utc>,
}

/// Wynncraft season definitions. Near-static, so this is cached to keep the
/// season endpoints off the upstream on every request; a failed refresh reuses
/// the last good value rather than dropping every API-sourced window.
#[derive(Debug, Clone)]
pub struct CachedGuildSeasons {
    pub seasons: HashMap<String, GuildSeasonDefinition>,
    pub fetched_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedMapIntel {
    pub summary: MapIntelSummary,
    pub overlay: MapIntelOverlay,
    pub fetched_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub struct CachedWarController {
    pub state: WarControllerState,
    pub json: Arc<Bytes>,
    /// When this server last saw the backend confirm this payload - not when the payload last
    /// changed, so a quiet feed does not age out. Deliberately not
    /// [`WarControllerState::timestamp`]: staleness has to be measured on a clock this process
    /// controls, or a backend running fast would keep a dead cache looking fresh.
    pub fetched_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredClaimLayout {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub title: Option<String>,
    pub document: ClaimDocumentV1,
}

#[derive(Debug, Default)]
pub struct ObservabilityCounters {
    live_state_requests_total: AtomicU64,
    persist_failures_total: AtomicU64,
    dropped_update_events_total: AtomicU64,
    dropped_archive_reports_total: AtomicU64,
    persisted_update_events_total: AtomicU64,
    guilds_online_requests_total: AtomicU64,
    guilds_online_cache_hits_total: AtomicU64,
    guilds_online_cache_misses_total: AtomicU64,
    guilds_online_upstream_errors_total: AtomicU64,
    ingest_reports_total: AtomicU64,
    ingest_reports_rejected_total: AtomicU64,
    ingest_reports_applied_total: AtomicU64,
    ingest_reports_degraded_total: AtomicU64,
}

#[derive(Debug, Clone, Copy)]
pub struct ObservabilitySnapshot {
    pub live_state_requests_total: u64,
    pub persist_failures_total: u64,
    pub dropped_update_events_total: u64,
    pub dropped_archive_reports_total: u64,
    pub persisted_update_events_total: u64,
    pub guilds_online_requests_total: u64,
    pub guilds_online_cache_hits_total: u64,
    pub guilds_online_cache_misses_total: u64,
    pub guilds_online_upstream_errors_total: u64,
    pub ingest_reports_total: u64,
    pub ingest_reports_rejected_total: u64,
    pub ingest_reports_applied_total: u64,
    pub ingest_reports_degraded_total: u64,
}

impl ObservabilityCounters {
    pub fn snapshot(&self) -> ObservabilitySnapshot {
        ObservabilitySnapshot {
            live_state_requests_total: self.live_state_requests_total.load(Ordering::Relaxed),
            persist_failures_total: self.persist_failures_total.load(Ordering::Relaxed),
            dropped_update_events_total: self.dropped_update_events_total.load(Ordering::Relaxed),
            dropped_archive_reports_total: self
                .dropped_archive_reports_total
                .load(Ordering::Relaxed),
            persisted_update_events_total: self
                .persisted_update_events_total
                .load(Ordering::Relaxed),
            guilds_online_requests_total: self.guilds_online_requests_total.load(Ordering::Relaxed),
            guilds_online_cache_hits_total: self
                .guilds_online_cache_hits_total
                .load(Ordering::Relaxed),
            guilds_online_cache_misses_total: self
                .guilds_online_cache_misses_total
                .load(Ordering::Relaxed),
            guilds_online_upstream_errors_total: self
                .guilds_online_upstream_errors_total
                .load(Ordering::Relaxed),
            ingest_reports_total: self.ingest_reports_total.load(Ordering::Relaxed),
            ingest_reports_rejected_total: self
                .ingest_reports_rejected_total
                .load(Ordering::Relaxed),
            ingest_reports_applied_total: self.ingest_reports_applied_total.load(Ordering::Relaxed),
            ingest_reports_degraded_total: self
                .ingest_reports_degraded_total
                .load(Ordering::Relaxed),
        }
    }

    pub fn record_live_state_request(&self) {
        self.live_state_requests_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_persist_failure(&self) {
        self.persist_failures_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_dropped_update_events(&self, count: u64) {
        self.dropped_update_events_total
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn record_dropped_archive_reports(&self, count: u64) {
        self.dropped_archive_reports_total
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn record_persisted_update_events(&self, count: u64) {
        self.persisted_update_events_total
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn record_guilds_online_request(&self) {
        self.guilds_online_requests_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_guilds_online_cache_hits(&self, count: u64) {
        self.guilds_online_cache_hits_total
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn record_guilds_online_cache_misses(&self, count: u64) {
        self.guilds_online_cache_misses_total
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn record_guilds_online_upstream_errors(&self, count: u64) {
        self.guilds_online_upstream_errors_total
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn record_ingest_reports(&self, count: u64) {
        self.ingest_reports_total
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn record_ingest_reports_rejected(&self, count: u64) {
        self.ingest_reports_rejected_total
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn record_ingest_reports_applied(&self, count: u64) {
        self.ingest_reports_applied_total
            .fetch_add(count, Ordering::Relaxed);
    }

    pub fn record_ingest_reports_degraded(&self, count: u64) {
        self.ingest_reports_degraded_total
            .fetch_add(count, Ordering::Relaxed);
    }
}

impl AppState {
    pub fn new(db: Option<PgPool>) -> Self {
        let (event_tx, _) = broadcast::channel(sse_broadcast_buffer());
        let request_timeout = upstream_http_timeout();
        let connect_timeout = upstream_connect_timeout();
        let internal_ingest_token = internal_ingest_token();
        let has_configured_internal_token = std::env::var("INTERNAL_INGEST_TOKEN")
            .or_else(|_| std::env::var("internal_ingest_token"))
            .ok()
            .is_some();
        if has_configured_internal_token && internal_ingest_token.is_none() {
            warn!(
                "internal ingest token is configured but invalid; token must be non-empty, sufficiently long, and not a known placeholder"
            );
        }
        let http_client = reqwest::Client::builder()
            .user_agent("sequoia-map/0.1")
            .timeout(request_timeout)
            .connect_timeout(connect_timeout)
            .build()
            .or_else(|e| {
                warn!(
                    error = %e,
                    "failed to build configured HTTP client, retrying without custom user-agent"
                );
                reqwest::Client::builder()
                    .timeout(request_timeout)
                    .connect_timeout(connect_timeout)
                    .build()
            })
            .unwrap_or_else(|e| {
                panic!("failed to build timeout-configured HTTP client: {e}");
            });
        Self {
            live_snapshot: Arc::new(RwLock::new(LiveSnapshot::default())),
            writer_gate: Default::default(),
            draining: Default::default(),
            next_poll: Default::default(),
            next_seq: Arc::new(AtomicU64::new(0)),
            history: Arc::new(HistoryWriter::default()),
            captures: Arc::default(),
            resource_metrics: Arc::default(),
            event_tx,
            guild_cache: Arc::new(DashMap::new()),
            guild_catalog_cache: Arc::new(RwLock::new(None)),
            season_leaderboard_cache: Arc::new(RwLock::new(None)),
            season_leaderboard_fetch_lock: Arc::new(Mutex::new(())),
            guild_seasons_cache: Arc::new(RwLock::new(None)),
            guild_seasons_fetch_lock: Arc::new(Mutex::new(())),
            map_intel_cache: Arc::new(RwLock::new(None)),
            map_intel_fetch_lock: Arc::new(Mutex::new(())),
            rank_roles_cache: Arc::new(RwLock::new(None)),
            rank_roles_fetch_lock: Arc::new(Mutex::new(None)),
            war_access: Arc::new(DashMap::new()),
            warcontroller_cache: Arc::new(RwLock::new(None)),
            extra_terr: Arc::new(RwLock::new(HashMap::new())),
            extra_data_dirty: Arc::new(AtomicBool::new(true)),
            guild_colors: Arc::new(RwLock::new(HashMap::new())),
            guild_colors_dirty: Arc::new(AtomicBool::new(true)),
            ingest_overrides: Arc::new(RwLock::new(HashMap::new())),
            latest_scalar_sample: Arc::new(RwLock::new(None)),
            http_client,
            db,
            seq_live_handoff_v1: seq_live_handoff_v1_enabled(),
            internal_ingest_token,
            max_ingest_updates_per_request: max_ingest_updates_per_request(),
            max_history_sr_sample_rows: max_history_sr_sample_rows(),
            next_claim_id: Arc::new(AtomicU64::new(initial_claim_id_seed())),
            guild_catalog_url: Arc::new(WYNNCRAFT_GUILD_LIST_URL.to_string()),
            observability: Arc::new(ObservabilityCounters::default()),
            map_images: MapImages::new(map_image_assets_dir()),
            map_boards: Boards::new(map_image_assets_dir()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{build_guild_color_lookup, lookup_guild_color, normalize_guild_color_key};

    #[test]
    fn normalize_guild_color_key_collapses_spaces_and_lowercases() {
        assert_eq!(
            normalize_guild_color_key("  AviCIA\t  Guild  "),
            Some("avicia guild".to_string())
        );
    }

    #[test]
    fn lookup_guild_color_uses_normalized_fallback() {
        let mut colors = HashMap::new();
        colors.insert("Avicia".to_string(), (16, 16, 254));
        let normalized = build_guild_color_lookup(&colors);

        assert_eq!(
            lookup_guild_color(&colors, &normalized, "  avicia  "),
            Some((16, 16, 254))
        );
        assert_eq!(
            lookup_guild_color(&colors, &normalized, "AVICIA"),
            Some((16, 16, 254))
        );
    }
}
