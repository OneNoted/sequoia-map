use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::config;
use crate::services::season_components::{self, SeasonComponentPoint};
use crate::services::wynncraft_api;
use crate::state::AppState;

type SeasonMetadataRow = (i32, Option<String>, DateTime<Utc>, DateTime<Utc>, String);
type InferredSeasonRow = (i32, DateTime<Utc>, DateTime<Utc>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeasonDataError {
    Unavailable,
    BadRequest,
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SeasonWindowSource {
    Configured,
    WynncraftApi,
    Inferred,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SeasonWindow {
    pub season_id: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub start_at: String,
    pub end_at: String,
    pub source: SeasonWindowSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub territory_holding_sr_per_hour: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sr_per_war: Option<i32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SeasonWindowsResponse {
    pub seasons: Vec<SeasonWindow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SeasonSeriesPoint {
    pub sampled_at: String,
    pub season_rating: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SeasonSeriesEntry {
    pub guild_name: String,
    pub guild_prefix: String,
    pub current_sr: i64,
    pub current_rank: u32,
    pub sample_count: u32,
    pub last_sampled_at: String,
    pub series: Vec<SeasonSeriesPoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raid_sr_series: Vec<SeasonComponentPoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub passive_hold_sr_series: Vec<SeasonComponentPoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conquest_sr_series: Vec<SeasonComponentPoint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub daily_raid_count_series: Vec<SeasonComponentPoint>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SeasonSeriesResponse {
    pub season_id: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub start_at: String,
    pub end_at: String,
    pub source: SeasonWindowSource,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub territory_holding_sr_per_hour: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sr_per_war: Option<i32>,
    pub generated_at: String,
    pub entries: Vec<SeasonSeriesEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSeasonWindow {
    pub season_id: i32,
    pub label: Option<String>,
    pub start_at: DateTime<Utc>,
    pub end_at: DateTime<Utc>,
    pub source: SeasonWindowSource,
    pub territory_holding_sr_per_hour: Option<i32>,
    pub sr_per_war: Option<i32>,
}

pub async fn build_windows_response(
    state: &AppState,
) -> Result<SeasonWindowsResponse, SeasonDataError> {
    let seasons = list_resolved_windows(state)
        .await?
        .into_iter()
        .map(|window| window.into_response())
        .collect();
    Ok(SeasonWindowsResponse { seasons })
}

pub async fn build_series_response(
    state: &AppState,
    requested_season_id: Option<i32>,
    guild_names: &[String],
) -> Result<SeasonSeriesResponse, SeasonDataError> {
    let Some(pool) = state.db.as_ref() else {
        return Err(SeasonDataError::Unavailable);
    };

    let requested_names = normalize_requested_guild_names(guild_names);
    if requested_names.is_empty() {
        return Err(SeasonDataError::BadRequest);
    }

    let window = resolve_requested_window(state, requested_season_id)
        .await?
        .ok_or(SeasonDataError::Unavailable)?;
    let generated_at = Utc::now();
    let range_end = generated_at.min(window.end_at);
    let requested_lookup = build_requested_lookup(&requested_names);

    let guilds: Vec<(String, String)> = sqlx::query_as(
        "SELECT guild_name, COALESCE(guild_prefix, '') \
         FROM season_guild_latest \
         WHERE season_id = $1 \
           AND LOWER(guild_name) = ANY($2)",
    )
    .bind(window.season_id)
    .bind(&requested_names)
    .fetch_all(pool)
    .await
    .map_err(|_| SeasonDataError::Internal)?;
    let guild_names = guilds
        .iter()
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();
    let observations = season_components::load_observations(pool, &window, &guild_names, range_end)
        .await
        .map_err(|_| SeasonDataError::Internal)?;

    let mut latest_rows = guilds
        .into_iter()
        .filter_map(|(name, prefix)| {
            let latest = observations.get(&name)?.last()?;
            Some((name, prefix, latest.season_rating, latest.observed_at))
        })
        .collect::<Vec<_>>();
    latest_rows.sort_by(|left, right| right.2.cmp(&left.2).then_with(|| left.0.cmp(&right.0)));

    let total_guilds = u32::try_from(latest_rows.len()).unwrap_or(u32::MAX);
    let mut entries = Vec::with_capacity(latest_rows.len());
    let components_by_name =
        season_components::build_components(state, &window, &guild_names, &observations, range_end)
            .await
            .map_err(|_| SeasonDataError::Internal)?;
    for (idx, (guild_name, guild_prefix, season_rating, observed_at)) in
        latest_rows.into_iter().enumerate()
    {
        let normalized_name = guild_name.to_ascii_lowercase();
        let series = observations
            .get(&guild_name)
            .into_iter()
            .flat_map(|observations| season_components::hourly(observations))
            .map(|point| SeasonSeriesPoint {
                sampled_at: point.observed_at.to_rfc3339(),
                season_rating: point.season_rating,
            })
            .collect::<Vec<_>>();
        let components = components_by_name.get(&normalized_name);
        entries.push((
            requested_lookup
                .get(&normalized_name)
                .copied()
                .unwrap_or(usize::MAX),
            idx,
            SeasonSeriesEntry {
                guild_name,
                guild_prefix,
                current_sr: season_rating,
                current_rank: rank_from_sorted_index(idx, total_guilds),
                sample_count: u32::try_from(series.len()).unwrap_or(u32::MAX),
                last_sampled_at: observed_at.to_rfc3339(),
                series,
                raid_sr_series: components
                    .map(|components| components.cumulative_raid_sr_series.clone())
                    .unwrap_or_default(),
                passive_hold_sr_series: components
                    .map(|components| components.cumulative_passive_hold_sr_series.clone())
                    .unwrap_or_default(),
                conquest_sr_series: components
                    .map(|components| components.cumulative_conquest_sr_series.clone())
                    .unwrap_or_default(),
                daily_raid_count_series: components
                    .map(|components| components.daily_raid_count_series.clone())
                    .unwrap_or_default(),
            },
        ));
    }

    entries.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let entries = entries.into_iter().map(|(_, _, entry)| entry).collect();

    Ok(SeasonSeriesResponse {
        season_id: window.season_id,
        label: window.label.clone(),
        start_at: window.start_at.to_rfc3339(),
        end_at: window.end_at.to_rfc3339(),
        source: window.source,
        territory_holding_sr_per_hour: window.territory_holding_sr_per_hour,
        sr_per_war: window.sr_per_war,
        generated_at: generated_at.to_rfc3339(),
        entries,
    })
}

pub async fn resolve_requested_window(
    state: &AppState,
    requested_season_id: Option<i32>,
) -> Result<Option<ResolvedSeasonWindow>, SeasonDataError> {
    let windows = list_resolved_windows(state).await?;
    select_window(windows, requested_season_id, active_window_from_config()?)
}

/// Picks one window out of an already-resolved list.
///
/// Split out of `resolve_requested_window` so a caller that already holds the
/// window list - `season_race` does - can select from it instead of resolving a
/// second time, which cost another upstream fetch and two more DB queries.
pub(crate) fn select_window(
    windows: Vec<ResolvedSeasonWindow>,
    requested_season_id: Option<i32>,
    active: Option<ResolvedSeasonWindow>,
) -> Result<Option<ResolvedSeasonWindow>, SeasonDataError> {
    if windows.is_empty() {
        return Ok(None);
    }

    if let Some(season_id) = requested_season_id {
        let window = windows
            .into_iter()
            .find(|window| window.season_id == season_id);
        if window.is_none() {
            return Err(SeasonDataError::BadRequest);
        }
        return Ok(window);
    }

    Ok(select_default_window(windows, active))
}

pub async fn list_resolved_windows(
    state: &AppState,
) -> Result<Vec<ResolvedSeasonWindow>, SeasonDataError> {
    let active = active_window_from_config()?;
    let api_windows = api_season_windows(wynncraft_api::cached_guild_seasons(state).await);
    let Some(pool) = state.db.as_ref() else {
        return Ok(merge_windows(Vec::new(), Vec::new(), active, api_windows));
    };

    let metadata_rows: Vec<SeasonMetadataRow> = sqlx::query_as(
        "SELECT season_id, NULLIF(TRIM(label), ''), start_at, end_at, source \
         FROM season_metadata \
         ORDER BY season_id DESC",
    )
    .fetch_all(pool)
    .await
    .map_err(|_| SeasonDataError::Internal)?;

    let mut inferred_rows: Vec<InferredSeasonRow> = crate::history::read::season_windows(pool)
        .await
        .map_err(|_| SeasonDataError::Internal)?;
    inferred_rows.reverse();

    let windows = merge_windows(metadata_rows, inferred_rows, active, api_windows);
    Ok(windows)
}

pub(crate) fn active_window_from_config() -> Result<Option<ResolvedSeasonWindow>, SeasonDataError> {
    Ok(config::active_season_race_config()
        .map_err(|_| SeasonDataError::Internal)?
        .map(|active| ResolvedSeasonWindow {
            season_id: active.season_id,
            label: active.label,
            start_at: active.start_at,
            end_at: active.end_at,
            source: SeasonWindowSource::Configured,
            territory_holding_sr_per_hour: None,
            sr_per_war: None,
        }))
}

fn merge_windows(
    metadata_rows: Vec<SeasonMetadataRow>,
    inferred_rows: Vec<InferredSeasonRow>,
    active: Option<ResolvedSeasonWindow>,
    api_windows: Vec<ResolvedSeasonWindow>,
) -> Vec<ResolvedSeasonWindow> {
    let mut merged: HashMap<i32, ResolvedSeasonWindow> = HashMap::new();

    for (idx, (season_id, start_at, observed_last_at)) in inferred_rows.iter().enumerate() {
        let inferred_end = inferred_rows
            .get(idx + 1)
            .map(|(_, next_start_at, _)| *next_start_at)
            .unwrap_or(*observed_last_at);
        if inferred_end <= *start_at {
            continue;
        }
        merged.insert(
            *season_id,
            ResolvedSeasonWindow {
                season_id: *season_id,
                label: None,
                start_at: *start_at,
                end_at: inferred_end,
                source: SeasonWindowSource::Inferred,
                territory_holding_sr_per_hour: None,
                sr_per_war: None,
            },
        );
    }

    for window in api_windows {
        merged.insert(window.season_id, window);
    }

    for (season_id, label, start_at, end_at, _source) in metadata_rows {
        if end_at <= start_at {
            continue;
        }
        let mut window = ResolvedSeasonWindow {
            season_id,
            label,
            start_at,
            end_at,
            source: SeasonWindowSource::Configured,
            territory_holding_sr_per_hour: None,
            sr_per_war: None,
        };
        inherit_missing_sr_rates(&mut window, &merged);
        merged.insert(season_id, window);
    }

    if let Some(mut active) = active {
        inherit_missing_sr_rates(&mut active, &merged);
        merged.insert(active.season_id, active);
    }

    let mut windows: Vec<ResolvedSeasonWindow> = merged.into_values().collect();
    windows.sort_by_key(|window| std::cmp::Reverse(window.season_id));
    windows
}

fn select_default_window(
    windows: Vec<ResolvedSeasonWindow>,
    active: Option<ResolvedSeasonWindow>,
) -> Option<ResolvedSeasonWindow> {
    if let Some(active) = active {
        return windows
            .into_iter()
            .find(|window| window.season_id == active.season_id)
            .or(Some(active));
    }

    windows.into_iter().max_by_key(|window| window.season_id)
}

fn inherit_missing_sr_rates(
    window: &mut ResolvedSeasonWindow,
    merged: &HashMap<i32, ResolvedSeasonWindow>,
) {
    let Some(existing) = merged.get(&window.season_id) else {
        return;
    };
    if window.territory_holding_sr_per_hour.is_none() {
        window.territory_holding_sr_per_hour = existing.territory_holding_sr_per_hour;
    }
    if window.sr_per_war.is_none() {
        window.sr_per_war = existing.sr_per_war;
    }
}

fn api_season_windows(
    seasons: HashMap<String, wynncraft_api::GuildSeasonDefinition>,
) -> Vec<ResolvedSeasonWindow> {
    seasons
        .into_iter()
        .filter_map(|(season_id, season)| {
            let season_id = season_id.parse::<i32>().ok()?;
            let start_at = season.start_date?;
            let end_at = season.end_date?;
            if end_at <= start_at {
                return None;
            }
            Some(ResolvedSeasonWindow {
                season_id,
                label: Some(format!("Season {season_id}")),
                start_at,
                end_at,
                source: SeasonWindowSource::WynncraftApi,
                territory_holding_sr_per_hour: season.territory_holding_sr_per_hour,
                sr_per_war: season.sr_per_war,
            })
        })
        .collect()
}

fn normalize_requested_guild_names(guild_names: &[String]) -> Vec<String> {
    let mut normalized = Vec::new();
    let mut seen = HashSet::new();
    for guild_name in guild_names {
        let candidate = guild_name.trim().to_ascii_lowercase();
        if candidate.is_empty() || !seen.insert(candidate.clone()) {
            continue;
        }
        normalized.push(candidate);
    }
    normalized
}

fn build_requested_lookup(requested_names: &[String]) -> HashMap<String, usize> {
    requested_names
        .iter()
        .enumerate()
        .map(|(idx, name)| (name.clone(), idx))
        .collect()
}

fn rank_from_sorted_index(idx: usize, total: u32) -> u32 {
    let rank = u32::try_from(idx + 1).unwrap_or(u32::MAX);
    rank.min(total.max(1))
}

impl ResolvedSeasonWindow {
    pub fn into_response(self) -> SeasonWindow {
        SeasonWindow {
            season_id: self.season_id,
            label: self.label,
            start_at: self.start_at.to_rfc3339(),
            end_at: self.end_at.to_rfc3339(),
            source: self.source,
            territory_holding_sr_per_hour: self.territory_holding_sr_per_hour,
            sr_per_war: self.sr_per_war,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ResolvedSeasonWindow, SeasonDataError, SeasonWindowSource, merge_windows,
        normalize_requested_guild_names, select_default_window, select_window,
    };
    use crate::test_support::ts;

    #[test]
    fn merge_windows_uses_next_season_start_as_inferred_end() {
        let windows = merge_windows(
            Vec::new(),
            vec![
                (29, ts("2026-02-01T00:00:00Z"), ts("2026-02-27T23:00:00Z")),
                (30, ts("2026-03-01T00:00:00Z"), ts("2026-03-26T23:00:00Z")),
            ],
            None,
            Vec::new(),
        );

        assert_eq!(
            windows,
            vec![
                ResolvedSeasonWindow {
                    season_id: 30,
                    label: None,
                    start_at: ts("2026-03-01T00:00:00Z"),
                    end_at: ts("2026-03-26T23:00:00Z"),
                    source: SeasonWindowSource::Inferred,
                    territory_holding_sr_per_hour: None,
                    sr_per_war: None,
                },
                ResolvedSeasonWindow {
                    season_id: 29,
                    label: None,
                    start_at: ts("2026-02-01T00:00:00Z"),
                    end_at: ts("2026-03-01T00:00:00Z"),
                    source: SeasonWindowSource::Inferred,
                    territory_holding_sr_per_hour: None,
                    sr_per_war: None,
                },
            ]
        );
    }

    #[test]
    fn merge_windows_prefers_configured_window_over_inferred() {
        let windows = merge_windows(
            vec![(
                30,
                Some("Season 30".to_string()),
                ts("2026-03-26T03:53:21Z"),
                ts("2026-04-22T06:49:05Z"),
                "configured".to_string(),
            )],
            vec![(30, ts("2026-03-26T00:00:00Z"), ts("2026-03-27T00:00:00Z"))],
            None,
            Vec::new(),
        );

        assert_eq!(
            windows,
            vec![ResolvedSeasonWindow {
                season_id: 30,
                label: Some("Season 30".to_string()),
                start_at: ts("2026-03-26T03:53:21Z"),
                end_at: ts("2026-04-22T06:49:05Z"),
                source: SeasonWindowSource::Configured,
                territory_holding_sr_per_hour: None,
                sr_per_war: None,
            }]
        );
    }

    #[test]
    fn merge_windows_prefers_api_window_over_inferred() {
        let api_window = ResolvedSeasonWindow {
            season_id: 30,
            label: Some("Season 30".to_string()),
            start_at: ts("2026-03-26T03:53:21Z"),
            end_at: ts("2026-04-22T06:49:05Z"),
            source: SeasonWindowSource::WynncraftApi,
            territory_holding_sr_per_hour: Some(120),
            sr_per_war: Some(380),
        };
        let windows = merge_windows(
            Vec::new(),
            vec![(30, ts("2026-03-26T00:00:00Z"), ts("2026-03-27T00:00:00Z"))],
            None,
            vec![api_window.clone()],
        );

        assert_eq!(windows, vec![api_window]);
    }

    #[test]
    fn merge_windows_preserves_api_rates_when_metadata_overlays_window() {
        let windows = merge_windows(
            vec![(
                30,
                Some("Season Thirty".to_string()),
                ts("2026-03-27T00:00:00Z"),
                ts("2026-04-23T00:00:00Z"),
                "configured".to_string(),
            )],
            Vec::new(),
            None,
            vec![ResolvedSeasonWindow {
                season_id: 30,
                label: Some("Season 30".to_string()),
                start_at: ts("2026-03-26T03:53:21Z"),
                end_at: ts("2026-04-22T06:49:05Z"),
                source: SeasonWindowSource::WynncraftApi,
                territory_holding_sr_per_hour: Some(120),
                sr_per_war: Some(380),
            }],
        );

        assert_eq!(
            windows,
            vec![ResolvedSeasonWindow {
                season_id: 30,
                label: Some("Season Thirty".to_string()),
                start_at: ts("2026-03-27T00:00:00Z"),
                end_at: ts("2026-04-23T00:00:00Z"),
                source: SeasonWindowSource::Configured,
                territory_holding_sr_per_hour: Some(120),
                sr_per_war: Some(380),
            }]
        );
    }

    #[test]
    fn merge_windows_preserves_api_rates_when_active_window_overlays_api() {
        let windows = merge_windows(
            Vec::new(),
            Vec::new(),
            Some(ResolvedSeasonWindow {
                season_id: 30,
                label: Some("Active Season".to_string()),
                start_at: ts("2026-03-27T00:00:00Z"),
                end_at: ts("2026-04-23T00:00:00Z"),
                source: SeasonWindowSource::Configured,
                territory_holding_sr_per_hour: None,
                sr_per_war: None,
            }),
            vec![ResolvedSeasonWindow {
                season_id: 30,
                label: Some("Season 30".to_string()),
                start_at: ts("2026-03-26T03:53:21Z"),
                end_at: ts("2026-04-22T06:49:05Z"),
                source: SeasonWindowSource::WynncraftApi,
                territory_holding_sr_per_hour: Some(120),
                sr_per_war: Some(380),
            }],
        );

        assert_eq!(
            windows,
            vec![ResolvedSeasonWindow {
                season_id: 30,
                label: Some("Active Season".to_string()),
                start_at: ts("2026-03-27T00:00:00Z"),
                end_at: ts("2026-04-23T00:00:00Z"),
                source: SeasonWindowSource::Configured,
                territory_holding_sr_per_hour: Some(120),
                sr_per_war: Some(380),
            }]
        );
    }

    #[test]
    fn select_default_window_uses_api_enriched_active_window() {
        let active = ResolvedSeasonWindow {
            season_id: 30,
            label: Some("Active Season".to_string()),
            start_at: ts("2026-03-27T00:00:00Z"),
            end_at: ts("2026-04-23T00:00:00Z"),
            source: SeasonWindowSource::Configured,
            territory_holding_sr_per_hour: None,
            sr_per_war: None,
        };
        let windows = vec![
            ResolvedSeasonWindow {
                season_id: 31,
                label: Some("Future Season".to_string()),
                start_at: ts("2026-04-23T00:00:00Z"),
                end_at: ts("2026-05-20T00:00:00Z"),
                source: SeasonWindowSource::WynncraftApi,
                territory_holding_sr_per_hour: Some(110),
                sr_per_war: Some(360),
            },
            ResolvedSeasonWindow {
                territory_holding_sr_per_hour: Some(120),
                sr_per_war: Some(380),
                ..active.clone()
            },
        ];

        assert_eq!(
            select_default_window(windows, Some(active)),
            Some(ResolvedSeasonWindow {
                season_id: 30,
                label: Some("Active Season".to_string()),
                start_at: ts("2026-03-27T00:00:00Z"),
                end_at: ts("2026-04-23T00:00:00Z"),
                source: SeasonWindowSource::Configured,
                territory_holding_sr_per_hour: Some(120),
                sr_per_war: Some(380),
            })
        );
    }

    #[test]
    fn normalize_requested_guild_names_deduplicates_and_trims() {
        assert_eq!(
            normalize_requested_guild_names(&[
                " Sequoia ".to_string(),
                "sequoia".to_string(),
                "Aequitas".to_string(),
                "".to_string(),
            ]),
            vec!["sequoia".to_string(), "aequitas".to_string()]
        );
    }

    fn window(season_id: i32) -> ResolvedSeasonWindow {
        ResolvedSeasonWindow {
            season_id,
            label: None,
            start_at: ts("2026-03-01T00:00:00Z"),
            end_at: ts("2026-03-26T00:00:00Z"),
            source: SeasonWindowSource::Inferred,
            territory_holding_sr_per_hour: None,
            sr_per_war: None,
        }
    }

    #[test]
    fn select_window_returns_none_for_an_empty_list() {
        assert_eq!(select_window(Vec::new(), None, None), Ok(None));
        assert_eq!(select_window(Vec::new(), Some(30), None), Ok(None));
    }

    #[test]
    fn select_window_finds_the_requested_season() {
        assert_eq!(
            select_window(vec![window(29), window(30)], Some(29), None),
            Ok(Some(window(29)))
        );
    }

    #[test]
    fn select_window_rejects_an_unknown_requested_season() {
        assert_eq!(
            select_window(vec![window(29), window(30)], Some(99), None),
            Err(SeasonDataError::BadRequest)
        );
    }
}
