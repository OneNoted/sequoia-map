use std::fmt::Write;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

use chrono::{DateTime, Utc};

use super::clock::Sample;
use crate::history::micros;

#[derive(Default)]
pub struct Metrics {
    samples: AtomicI64,
    ticks: AtomicI64,
    failures: AtomicI64,
    unknown: AtomicI64,
    missed: AtomicI64,
    period: AtomicI64,
    observed: AtomicI64,
    width: AtomicI64,
    forecasts: AtomicI64,
    covered: AtomicI64,
    absolute_error: AtomicI64,
}

impl Metrics {
    fn gauges(
        &self,
        period: Option<i64>,
        observed: DateTime<Utc>,
        earliest: Option<DateTime<Utc>>,
        latest: DateTime<Utc>,
    ) {
        self.period.store(period.unwrap_or(0), Relaxed);
        self.observed.store(observed.timestamp(), Relaxed);
        self.width.store(
            earliest.map_or(-1, |lo| micros(latest) - micros(lo)),
            Relaxed,
        );
    }

    pub async fn recover(&self, pool: &sqlx::PgPool) -> Result<(), sqlx::Error> {
        let last = sqlx::query_as(
            "SELECT period_us, observed_at, earliest_at, latest_at FROM resource_ticks \
             ORDER BY best_at DESC, tick_id DESC LIMIT 1",
        )
        .fetch_optional(pool)
        .await?;
        if let Some((period, observed, earliest, latest)) = last {
            self.gauges(period, observed, earliest, latest);
        }
        Ok(())
    }

    pub fn failed(&self) {
        self.failures.fetch_add(1, Relaxed);
    }

    pub fn record(&self, samples: &[Sample]) {
        for sample in samples {
            let tick = sample.tick;
            self.samples.fetch_add(1, Relaxed);
            if tick.id != sample.stream_seq {
                continue;
            }
            self.ticks.fetch_add(1, Relaxed);
            self.gauges(
                tick.period_us,
                sample.observed_at,
                tick.earliest,
                tick.latest,
            );
            if let Some(n) = tick.missed {
                self.missed.fetch_add(i64::from(n), Relaxed);
            } else {
                self.unknown.fetch_add(1, Relaxed);
            }
            if let (Some(predicted), Some(measured), Some(lo)) =
                (tick.predicted, sample.measured, tick.earliest)
                && matches!(tick.continuity, "continuous" | "phase_break")
                && sample.publication.source == "header"
            {
                self.forecasts.fetch_add(1, Relaxed);
                self.absolute_error
                    .fetch_add((micros(predicted) - micros(measured)).abs(), Relaxed);
                if (lo..=tick.latest).contains(&predicted) {
                    self.covered.fetch_add(1, Relaxed);
                }
            }
        }
    }

    pub fn render(&self, body: &mut String) {
        for (name, kind, help, value, divisor) in [
            (
                "samples_total",
                "counter",
                "Storage observations indexed, including repeats.",
                &self.samples,
                1.0,
            ),
            (
                "ticks_total",
                "counter",
                "Distinct traversal estimates indexed.",
                &self.ticks,
                1.0,
            ),
            (
                "index_errors_total",
                "counter",
                "Failed indexing attempts.",
                &self.failures,
                1.0,
            ),
            (
                "unknown_gaps_total",
                "counter",
                "Boundaries with unknown prior coverage.",
                &self.unknown,
                1.0,
            ),
            (
                "missed_ticks_total",
                "counter",
                "Estimated ticks missed in countable gaps.",
                &self.missed,
                1.0,
            ),
            (
                "period_seconds",
                "gauge",
                "Fitted traversal period, zero while learning.",
                &self.period,
                1e6,
            ),
            (
                "last_observation_timestamp_seconds",
                "gauge",
                "Receipt of the latest distinct tick.",
                &self.observed,
                1.0,
            ),
            (
                "window_seconds",
                "gauge",
                "Latest boundary window width, negative if unbounded.",
                &self.width,
                1e6,
            ),
            (
                "predictions_total",
                "counter",
                "One-step forecasts checked against timed publications.",
                &self.forecasts,
                1.0,
            ),
            (
                "predictions_inside_total",
                "counter",
                "Forecasts inside the measured window.",
                &self.covered,
                1.0,
            ),
            (
                "prediction_error_seconds_total",
                "counter",
                "Absolute forecast error against new production ages.",
                &self.absolute_error,
                1e6,
            ),
        ] {
            let _ = writeln!(
                body,
                "# HELP sequoia_resource_{name} {help}\n# TYPE sequoia_resource_{name} {kind}\nsequoia_resource_{name} {}",
                value.load(Relaxed) as f64 / divisor
            );
        }
    }
}
