use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use sequoia_shared::{TerritoryState, TerritoryStateField};
use serde::{Deserialize, Serialize};
use sqlx_core::types::Json;
use tracing::warn;

use super::Metrics;
use super::clock::{Clock, Sample, phase};
use super::timing::{Feed, Headers, Poll};
use crate::config::territory_poll_interval;
use crate::history::{beginning, state};
use crate::state::AppState;

const PAGE: i64 = 512;

#[derive(Default, Deserialize, Serialize)]
struct Cursor {
    feed: Feed,
    clock: Clock,
    stocks: HashMap<i16, TerritoryState>,
    observed: Option<DateTime<Utc>>,
    restarted: bool,
    failed: bool,
    skipped: bool,
}

impl Cursor {
    fn poll(&mut self, poll: Poll, changed: bool) -> Option<super::clock::Publication> {
        self.restarted |= poll.restarted;
        self.failed |= poll.headers.is_none();
        if let Some(last) = self.observed {
            self.skipped |= (poll.observed_at - last).as_seconds_f64()
                > 2.0 * territory_poll_interval().as_secs_f64();
        }
        self.observed = Some(poll.observed_at);
        self.feed
            .observe(poll.observed_at, Some(poll.headers?), changed)
    }

    fn apply(&mut self, changes: state::Changes) -> i32 {
        let mut count = 0;
        for (id, fields) in changes {
            let stock = self.stocks.entry(id).or_default();
            for field in fields {
                match &field {
                    TerritoryStateField::Stored(_) => count += 1,
                    TerritoryStateField::Headquarters(_)
                    | TerritoryStateField::Generation(_)
                    | TerritoryStateField::Capacity(_) => {}
                    _ => continue,
                }
                stock.apply(field);
            }
        }
        count
    }

    fn interruption(&mut self) -> Option<&'static str> {
        let restarted = std::mem::take(&mut self.restarted);
        let failed = std::mem::take(&mut self.failed);
        let skipped = std::mem::take(&mut self.skipped);
        if restarted {
            Some("restart")
        } else if failed {
            Some("api_error")
        } else if skipped {
            Some("poll_gap")
        } else {
            None
        }
    }
}

fn protocol(error: impl std::fmt::Display) -> sqlx::Error {
    sqlx::Error::Protocol(format!("resource clock: {error}"))
}

type StateRow = (i64, DateTime<Utc>, Vec<u8>);
type PollRow = (DateTime<Utc>, bool, Option<Json<Headers>>);

async fn page(pool: &sqlx::PgPool, metrics: &Metrics) -> Result<usize, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let (after, bytes): (i64, Option<Vec<u8>>) =
        sqlx::query_as("SELECT through_seq, checkpoint FROM history_resource_cursor FOR UPDATE")
            .fetch_one(&mut *tx)
            .await?;
    let states: Vec<StateRow> = sqlx::query_as(
        "SELECT stream_seq, observed_at, changes FROM history_api_state \
         WHERE stream_seq > $1 ORDER BY stream_seq LIMIT $2",
    )
    .bind(after)
    .bind(PAGE)
    .fetch_all(&mut *tx)
    .await?;
    let Some(&(through, end, _)) = states.last() else {
        tx.commit().await?;
        return Ok(0);
    };
    let mut cursor: Cursor = match bytes {
        Some(bytes) => postcard::from_bytes(&bytes).map_err(protocol)?,
        None => Cursor::default(),
    };
    let mut polls = sqlx::query_as::<_, PollRow>(
        "SELECT observed_at, restarted, headers FROM history_resource_poll \
         WHERE observed_at > $1 AND observed_at <= $2 ORDER BY observed_at",
    )
    .bind(cursor.observed.unwrap_or_else(beginning))
    .bind(end)
    .fetch(&mut *tx)
    .map_ok(|(observed_at, restarted, headers)| Poll {
        observed_at,
        restarted,
        headers: headers.map(|h| h.0),
    });
    let mut next = polls.try_next().await?;
    let count = states.len();
    let mut samples = Vec::new();
    for (seq, observed_at, changes) in states {
        let moved = cursor.apply(state::decode(&changes).map_err(protocol)?);
        while let Some(poll) = next.filter(|p| p.observed_at < observed_at) {
            cursor.poll(poll, false);
            next = polls.try_next().await?;
        }
        let publication = if let Some(poll) = next.filter(|p| p.observed_at == observed_at) {
            next = polls.try_next().await?;
            cursor.poll(poll, moved > 0)
        } else {
            cursor.observed = Some(observed_at);
            cursor.feed.observe(observed_at, None, moved > 0)
        };
        if let Some(publication) = publication {
            let interruption = cursor.interruption();
            samples.push(cursor.clock.observe(
                seq,
                observed_at,
                moved,
                publication,
                phase(cursor.stocks.values()),
                interruption,
            ));
        }
    }
    drop(polls);
    insert(&mut tx, &samples).await?;
    sqlx::query("UPDATE history_resource_cursor SET through_seq = $1, checkpoint = $2")
        .bind(through)
        .bind(postcard::to_allocvec(&cursor).map_err(protocol)?)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    metrics.record(&samples);
    Ok(count)
}

async fn insert(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    samples: &[Sample],
) -> Result<(), sqlx::Error> {
    if samples.is_empty() {
        return Ok(());
    }
    let mut query = sqlx::QueryBuilder::<sqlx::Postgres>::new(
        "INSERT INTO resource_samples (stream_seq, observed_at, stored_changes, published_at, \
         publication_source, production_age_us, agreeing, eligible, measured_at, tick_id, best_at, \
         earliest_at, latest_at, period_us, predicted_at, missed, continuity, interruption) ",
    );
    query.push_values(samples, |mut row, s| {
        let t = s.tick;
        row.push_bind(s.stream_seq)
            .push_bind(s.observed_at)
            .push_bind(s.stored_changes)
            .push_bind(s.publication.best)
            .push_bind(s.publication.source)
            .push_bind(s.phase.map(|p| p.age_us))
            .push_bind(s.phase.map(|p| p.agreeing))
            .push_bind(s.phase.map(|p| p.eligible))
            .push_bind(s.measured)
            .push_bind(t.id)
            .push_bind(t.best)
            .push_bind(t.earliest)
            .push_bind(t.latest)
            .push_bind(t.period_us)
            .push_bind(t.predicted)
            .push_bind(t.missed)
            .push_bind(t.continuity)
            .push_bind(t.interruption);
    });
    query.build().persistent(false).execute(&mut **tx).await?;
    Ok(())
}

pub async fn catch_up(pool: &sqlx::PgPool, metrics: &Metrics) -> Result<usize, sqlx::Error> {
    let mut total = 0;
    loop {
        let n = page(pool, metrics).await?;
        total += n;
        if n < PAGE as usize {
            return Ok(total);
        }
        tokio::task::yield_now().await;
    }
}

pub async fn run(state: AppState) {
    let Some(pool) = &state.db else { return };
    loop {
        let result = {
            let _active = state.writer_gate.read().await;
            page(pool, &state.resource_metrics).await
        };
        match result {
            Err(error) => {
                state.resource_metrics.failed();
                warn!(%error, "resource history indexing failed");
            }
            Ok(rows) if rows == PAGE as usize => {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}
