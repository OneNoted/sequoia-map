use std::fmt::Write;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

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
            self.period.store(tick.period_us.unwrap_or(0), Relaxed);
            self.observed.store(sample.observed_at.timestamp(), Relaxed);
            self.width.store(
                tick.earliest
                    .map_or(-1, |lo| micros(tick.latest) - micros(lo)),
                Relaxed,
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
