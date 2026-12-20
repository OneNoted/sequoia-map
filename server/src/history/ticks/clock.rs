use chrono::{DateTime, Utc};
use sequoia_shared::TerritoryState;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};

use crate::history::{from_micros, micros};

const SECOND: i64 = 1_000_000;
const PRODUCTION_STEP: i64 = 4 * SECOND;
const FIT_LENGTH: usize = 21;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Phase {
    pub age_us: i64,
    pub agreeing: i32,
    pub eligible: i32,
}

pub fn phase<'a>(territories: impl Iterator<Item = &'a TerritoryState>) -> Option<Phase> {
    let mut ages = BTreeMap::<i64, i32>::new();
    let mut eligible = 0;
    for state in territories {
        let (Some(rate), Some(stored), Some(limit)) =
            (&state.generation, &state.stored, &state.capacity)
        else {
            continue;
        };
        if state.headquarters == Some(true)
            || rate.emeralds <= 0
            || stored.emeralds < 0
            || stored.emeralds >= limit.emeralds
        {
            continue;
        }
        let rate = i64::from(rate.emeralds);
        let seconds = (i64::from(stored.emeralds) * 3600 + rate / 2) / rate;
        *ages.entry(seconds).or_default() += 1;
        eligible += 1;
    }
    let (&mode, _) = ages.iter().max_by_key(|(_, n)| *n)?;
    let radius = PRODUCTION_STEP / SECOND;
    let mut agreeing = 0;
    let mut sum = 0;
    for (&age, &n) in ages.range(mode - radius..=mode + radius) {
        agreeing += n;
        sum += age * i64::from(n);
    }
    if agreeing < 8 || agreeing * 3 < eligible {
        return None;
    }
    Some(Phase {
        age_us: sum.checked_mul(SECOND)? / i64::from(agreeing),
        agreeing,
        eligible,
    })
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Publication {
    pub earliest: Option<DateTime<Utc>>,
    pub best: DateTime<Utc>,
    pub latest: DateTime<Utc>,
    pub source: &'static str,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Tick {
    pub id: i64,
    pub best: DateTime<Utc>,
    pub earliest: Option<DateTime<Utc>>,
    pub latest: DateTime<Utc>,
    pub period_us: Option<i64>,
    pub predicted: Option<DateTime<Utc>>,
    pub missed: Option<i32>,
    pub continuity: &'static str,
    pub interruption: Option<&'static str>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Sample {
    pub stream_seq: i64,
    pub observed_at: DateTime<Utc>,
    pub stored_changes: i32,
    pub publication: Publication,
    pub phase: Option<Phase>,
    pub measured: Option<DateTime<Utc>>,
    pub tick: Tick,
}

#[derive(Default, Deserialize, Serialize)]
pub struct Clock {
    points: VecDeque<Option<i64>>,
    last_id: i64,
    last_best: i64,
    period: Option<i64>,
    issued: Option<i64>,
}

fn median(values: &mut [i64]) -> i64 {
    values.sort_unstable();
    (values[(values.len() - 1) / 2] + values[values.len() / 2]) / 2
}

impl Clock {
    fn fit(&mut self, measured: i64, delayed: bool) -> i64 {
        if self.points.len() == FIT_LENGTH {
            self.points.pop_front();
        }
        self.points.push_back((!delayed).then_some(measured));
        let points: Vec<_> = self
            .points
            .iter()
            .rev()
            .enumerate()
            .filter_map(|(i, time)| time.map(|t| (i as i64, t)))
            .collect();
        if points.len() < 2 {
            return if delayed {
                self.last_best + self.period.unwrap_or_default()
            } else {
                measured
            };
        }
        let mut slopes = Vec::new();
        for (i, &(later, end)) in points.iter().enumerate() {
            for &(earlier, start) in &points[i + 1..] {
                slopes.push((end - start) / (earlier - later));
            }
        }
        let slope = median(&mut slopes);
        let period = match self.period {
            Some(p) if points.len() < 5 => p,
            Some(p) if (slope - p).abs() > PRODUCTION_STEP && points.len() < FIT_LENGTH / 2 => p,
            _ => slope,
        };
        self.period = Some(period).filter(|p| *p > 0);
        let mut times: Vec<_> = points.iter().map(|(i, time)| time + i * period).collect();
        median(&mut times)
    }

    pub fn forecast(&self) -> Option<DateTime<Utc>> {
        Some(from_micros(self.last_best + self.period?))
    }

    pub fn observe(
        &mut self,
        stream_seq: i64,
        observed_at: DateTime<Utc>,
        stored_changes: i32,
        publication: Publication,
        phase: Option<Phase>,
        interruption: Option<&'static str>,
    ) -> Sample {
        let age = phase.map_or(0, |p| p.age_us);
        let measured = micros(publication.best) - age;
        let earliest = publication
            .earliest
            .filter(|_| phase.is_some())
            .map(|t| micros(t) - age - PRODUCTION_STEP);
        let latest = micros(publication.latest) - (age - PRODUCTION_STEP).max(0);
        let mut tick = Tick {
            id: stream_seq,
            best: from_micros(measured),
            earliest: earliest.map(from_micros),
            latest: from_micros(latest),
            period_us: self.period,
            predicted: self.forecast().filter(|t| {
                self.issued
                    .zip(earliest)
                    .is_some_and(|(issued, lo)| issued < lo.min(micros(*t)))
            }),
            missed: None,
            continuity: "start",
            interruption,
        };
        let delta = measured - self.last_best;
        let same = self
            .period
            .map_or(2 * PRODUCTION_STEP + 10 * SECOND, |p| p / 2);
        if phase.is_none() {
            tick.continuity = "no_consensus";
            self.points.clear();
            self.period = None;
            tick.period_us = None;
            tick.predicted = None;
        } else if !self.points.is_empty() && delta < same {
            tick.id = self.last_id;
            tick.predicted = None;
            if delta < -same {
                tick.continuity = "regression";
            } else {
                tick.continuity = "repeat";
                tick.missed = Some(0);
            }
        } else {
            let mut delayed = false;
            if let Some(period) = self.period {
                let expected = self.last_best + period;
                let compatible = earliest.is_some_and(|lo| (lo..=latest).contains(&expected));
                let steps = ((delta + period / 2) / period).max(1);
                let residual = (delta - steps * period).abs();
                delayed = steps > 1 && compatible && latest < expected + period;
                if delayed || (steps == 1 && (residual <= period / 4 || compatible)) {
                    if delayed {
                        tick.interruption.get_or_insert("delayed");
                    }
                    tick.continuity = "continuous";
                    tick.missed = Some(0);
                } else {
                    if steps > 4 || (self.points.len() == 1 && publication.source == "header") {
                        self.period = None;
                    }
                    self.points.clear();
                    tick.continuity = if steps == 1 { "phase_break" } else { "gap" };
                    if steps > 1
                        && steps <= 4
                        && residual <= period / 4
                        && earliest.is_some_and(|lo| {
                            lo > self.last_best + steps * period - period / 2
                                && latest < self.last_best + steps * period + period / 2
                        })
                    {
                        tick.missed = Some((steps - 1) as i32);
                    }
                }
            } else if !self.points.is_empty() && interruption.is_some() {
                self.points.clear();
            }
            let best = self
                .fit(measured, delayed)
                .clamp(earliest.unwrap_or(i64::MIN), latest);
            self.last_best = best;
            self.last_id = stream_seq;
            self.issued = Some(micros(observed_at));
            tick.best = from_micros(best);
            tick.period_us = self.period;
        }
        Sample {
            stream_seq,
            observed_at,
            stored_changes,
            publication,
            phase,
            measured: phase.map(|_| from_micros(measured)),
            tick,
        }
    }
}
