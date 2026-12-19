use chrono::{DateTime, TimeDelta, Utc};
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};

use super::clock::Publication;
use crate::config::DEFAULT_POLL_INTERVAL_SECS;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
pub struct Headers {
    pub date: Option<DateTime<Utc>>,
    pub age: Option<u32>,
    pub max_age: Option<u32>,
    pub expires: Option<DateTime<Utc>>,
    pub last_tick: Option<DateTime<Utc>>,
}

impl Headers {
    pub fn parse(headers: &HeaderMap) -> Self {
        let value = |key| headers.get::<&str>(key)?.to_str().ok();
        let http_date = |key| {
            DateTime::parse_from_rfc2822(value(key)?)
                .ok()
                .map(|t| t.to_utc())
        };
        Self {
            date: http_date("date"),
            age: value("age").and_then(|v| v.parse().ok()),
            max_age: value("cache-control").and_then(|v| {
                v.split(',').find_map(|directive| {
                    let (key, value) = directive.split_once('=')?;
                    key.trim()
                        .eq_ignore_ascii_case("max-age")
                        .then(|| value.trim().trim_matches('"').parse().ok())?
                })
            }),
            expires: http_date("expires"),
            last_tick: value("territorylasttick").and_then(|v| {
                DateTime::parse_from_str(v, "%Y-%m-%d %H:%M:%S%.f%:z")
                    .or_else(|_| DateTime::parse_from_rfc3339(v))
                    .ok()
                    .map(|t| t.to_utc())
            }),
        }
    }

    fn origin(&self, received: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
        let ttl = self.max_age.unwrap_or(DEFAULT_POLL_INTERVAL_SECS as u32);
        let seconds = |n: u32| TimeDelta::seconds(i64::from(n));
        let one = seconds(1);
        let fallback = (
            received - seconds(ttl.max(self.age.unwrap_or(0))) - one,
            received,
        );
        let Some(date) = self.date.filter(|t| (*t - received).abs() <= seconds(5)) else {
            return fallback;
        };
        let (mut lower, mut upper) = match self.age {
            Some(age) => (date - seconds(age) - one, date - seconds(age) + one),
            None => (date - seconds(ttl) - one, date + one),
        };
        if let (Some(expires), Some(max_age)) = (self.expires, self.max_age) {
            let origin = expires - seconds(max_age);
            if origin <= upper && origin + one >= lower {
                lower = lower.max(origin);
                upper = upper.min(origin + one);
            }
        }
        if lower > received {
            return fallback;
        }
        (lower, upper.min(received))
    }
}

#[derive(Default, Deserialize, Serialize)]
pub struct Feed {
    previous: Option<DateTime<Utc>>,
    last_publication: Option<DateTime<Utc>>,
}

impl Feed {
    pub fn observe(
        &mut self,
        received: DateTime<Utc>,
        headers: Option<Headers>,
        changed: bool,
    ) -> Option<Publication> {
        let fallback = TimeDelta::seconds(DEFAULT_POLL_INTERVAL_SECS as i64);
        let (lower, upper) =
            headers.map_or((received - fallback, received), |h| h.origin(received));
        let previous = self.previous.filter(|&t| t <= upper);
        self.previous = Some(lower);
        if !changed {
            return None;
        }
        let stamp = headers.and_then(|h| h.last_tick).filter(|&t| {
            t <= upper
                && previous.is_none_or(|p| t >= p)
                && self.last_publication.is_none_or(|p| t > p)
        });
        if let Some(t) = stamp {
            self.last_publication = Some(t);
            return Some(Publication {
                earliest: Some(t),
                best: t,
                latest: t,
                source: "header",
            });
        }
        let nominal = upper - fallback;
        let best = previous.map_or(nominal, |lo| {
            if headers.is_none() {
                nominal.max(lo)
            } else {
                lo + (upper - lo) / 2
            }
        });
        Some(Publication {
            earliest: previous,
            best,
            latest: upper,
            source: if headers.is_some() {
                "cache"
            } else {
                "archive"
            },
        })
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Poll {
    pub observed_at: DateTime<Utc>,
    pub restarted: bool,
    pub headers: Option<Headers>,
}

pub async fn insert_polls(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    mut polls: Vec<Poll>,
) -> Result<(), sqlx::Error> {
    for poll in &mut polls {
        poll.observed_at = crate::history::from_micros(poll.observed_at.timestamp_micros());
    }
    if !polls.is_empty() {
        sqlx::query(
            "INSERT INTO history_resource_poll (observed_at, restarted, headers) \
             SELECT * FROM jsonb_to_recordset($1) \
                 AS poll(observed_at timestamptz, restarted bool, headers jsonb) \
             ON CONFLICT DO NOTHING",
        )
        .bind(sqlx_core::types::Json(polls))
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}
