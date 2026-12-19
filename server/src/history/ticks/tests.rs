use chrono::{DateTime, TimeDelta, Utc};
use sequoia_shared::{Resources, TerritoryState};

use super::clock::{Clock, Publication, phase};
use super::timing::{Feed, Headers, Poll};
use super::{Metrics, catch_up};
use crate::history::writer::{Commit, StateChanges, WriterState};
use crate::history::{FactSource, read};

fn time(ms: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(1_790_000_000_000 + ms).unwrap()
}

fn producer(age: i32) -> TerritoryState {
    let stock = |emeralds| {
        Some(Resources {
            emeralds,
            ..Resources::default()
        })
    };
    TerritoryState {
        generation: stock(9000),
        stored: stock(age * 5 / 2),
        capacity: stock(3000),
        headquarters: Some(false),
        ..TerritoryState::default()
    }
}

#[test]
fn learns_traversals_from_cached_snapshots_with_jitter_repeats_and_outages() {
    for period in [57_340, 64_710] {
        let mut clock = Clock::default();
        let mut feed = Feed::default();
        let mut last_publication = -1;
        let mut last_tick = None;
        let mut verified = 0;
        let mut repeats = 0;
        let mut unknown = 0;
        let mut counted = 0;
        let mut truth = vec![0];
        for i in 1..160 {
            truth.push(truth[i - 1] + period + (i as i64 * 433 % 591) - 295);
        }
        let mut publications = vec![0];
        for i in 1..200 {
            publications.push(publications[i - 1] + if i % 3 == 0 { 59_000 } else { 49_000 });
        }
        for poll in 1_i64..750 {
            if (90..103).contains(&poll) || (300..386).contains(&poll) {
                continue;
            }
            if poll == 200 {
                let saved = postcard::to_allocvec(&(clock, feed)).unwrap();
                (clock, feed) = postcard::from_bytes(&saved).unwrap();
            }
            let sent = poll * 10_000 + (poll * 439 % 1300);
            let origin = sent - (sent - 3750).rem_euclid(10_000);
            let published = publications[publications.partition_point(|&t| t <= origin) - 1];
            let tick = truth.partition_point(|&t| t <= published) - 1;
            let headers = Headers {
                date: Some(time(sent / 1000 * 1000)),
                age: Some(((sent - origin) / 1000) as u32),
                expires: Some(time(origin / 1000 * 1000 + 10_000)),
                max_age: Some(10),
                last_tick: (poll % 7 != 0).then(|| time(published)),
            };
            let received = time(sent + 40 + poll * 721 % 370);
            let Some(window) = feed.observe(received, Some(headers), published != last_publication)
            else {
                continue;
            };
            last_publication = published;
            let age = published - truth[tick];
            let states: Vec<_> = (0..100)
                .map(|i| {
                    if i < 32 {
                        return producer(100 + i * 5);
                    }
                    producer(((age + i64::from(i) * 157 % 4000) / 4000 * 4) as i32)
                })
                .collect();
            let sample = clock.observe(poll, received, 100, window, phase(states.iter()), None);
            let boundary = sample.tick;
            assert!(
                boundary.earliest.unwrap() <= time(truth[tick])
                    && time(truth[tick]) <= boundary.latest,
                "{poll} {sample:?}"
            );
            assert!(
                boundary.earliest.unwrap() <= boundary.best && boundary.best <= boundary.latest
            );
            if let Some((prev, id)) = last_tick {
                assert_eq!(tick == prev, boundary.id == id, "{poll} {sample:?}");
                if tick == prev {
                    repeats += 1;
                } else if tick > prev + 1 {
                    if let Some(missed) = boundary.missed {
                        assert_eq!(missed as usize, tick - prev - 1);
                        counted += 1;
                    } else {
                        unknown += 1;
                    }
                }
            }
            last_tick = Some((tick, boundary.id));
            verified += 1;
        }
        assert!(
            verified > 115 && repeats > 4 && unknown > 0 && counted > 0,
            "{verified} {repeats} {unknown} {counted}"
        );
        let fitted = clock.forecast().unwrap();
        let next = truth[last_tick.unwrap().0 + 1];
        assert!((fitted - time(next)).abs() < TimeDelta::seconds(3));
    }
}

#[test]
fn relearns_after_a_phase_jump_and_does_not_invent_storage_evidence() {
    let mut clock = Clock::default();
    let states: Vec<TerritoryState> = Vec::new();
    assert!(phase(states.iter()).is_none());
    let stocks = vec![producer(12); 50];
    let mut sample = |id, tick| {
        let t = time(tick + 12_000);
        let publication = Publication {
            earliest: Some(t),
            best: t,
            latest: t,
            source: "header",
        };
        clock.observe(id, t, 50, publication, phase(stocks.iter()), None)
    };
    for i in 0..15 {
        sample(i, i * 58_000);
    }
    let jumped = sample(15, 15 * 58_000 + 21_000);
    assert_eq!(jumped.tick.continuity, "phase_break");
    assert_eq!(jumped.tick.missed, None);
    for i in 1..12 {
        sample(15 + i, 15 * 58_000 + 21_000 + i * 63_000);
    }
    assert_eq!(
        clock.forecast(),
        Some(time(15 * 58_000 + 21_000 + 12 * 63_000))
    );
}

#[test]
fn a_delayed_poll_cannot_skip_past_its_publication_window() {
    let mut clock = Clock::default();
    let stocks = vec![producer(20); 20];
    let mut observe = |seq, lo, best, hi| {
        let publication = Publication {
            earliest: Some(time(lo)),
            best: time(best),
            latest: time(hi),
            source: "archive",
        };
        clock
            .observe(seq, time(hi), 20, publication, phase(stocks.iter()), None)
            .tick
    };
    for i in 0..10 {
        let t = i * 60_000 + 20_000;
        observe(i, t - 10_000, t, t + 10_000);
    }
    let delayed = observe(10, 601_000, 660_000, 670_000);
    let next = observe(11, 660_000, 675_000, 685_000);
    assert_eq!(delayed.best, time(600_000));
    assert_eq!(delayed.interruption, Some("delayed"));
    assert_ne!(delayed.id, next.id);
    assert_eq!(next.missed, Some(0));
}

#[test]
fn cache_evidence_rejects_stale_stamps_and_bounds_an_undated_change() {
    let headers: reqwest::header::HeaderMap = [
        ("date", "Sat, 19 Dec 2026 12:00:24 GMT"),
        ("age", "7"),
        ("cache-control", "public, max-age=10"),
        ("expires", "Sat, 19 Dec 2026 12:00:27 GMT"),
        ("territorylasttick", "2026-12-19 12:00:16.055233+00:00"),
    ]
    .into_iter()
    .map(|(k, v)| {
        (
            reqwest::header::HeaderName::from_static(k),
            v.parse().unwrap(),
        )
    })
    .collect();
    let headers = Headers::parse(&headers);
    let at = headers.date.unwrap();
    let mut feed = Feed::default();
    let first = feed.observe(at, Some(headers), true).unwrap();
    assert_eq!(first.best.timestamp_subsec_micros(), 55233);
    let later = at + TimeDelta::seconds(10);
    let changed = feed
        .observe(
            later,
            Some(Headers {
                date: Some(later),
                expires: None,
                ..headers
            }),
            true,
        )
        .unwrap();
    assert_eq!(changed.source, "cache");
    assert_eq!(changed.earliest, Some(at - TimeDelta::seconds(7)));
    assert_eq!(changed.latest, later - TimeDelta::seconds(6));
}

#[tokio::test]
async fn postgres_keeps_every_storage_position_across_backfill_retries_and_restarts() {
    let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
        return;
    };
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    let mut lock = pool.acquire().await.unwrap();
    sqlx::query("SELECT pg_advisory_lock(73019001)")
        .execute(&mut *lock)
        .await
        .unwrap();
    crate::db_migrations::run(&pool).await.unwrap();
    crate::test_support::reset_history(&pool).await;
    let mut writer = WriterState::default();
    writer.recover(&pool).await.unwrap();
    let metrics = Metrics::default();

    for i in 1..=23 {
        let observed_at = time(i * 10_000 + 5000) + TimeDelta::nanoseconds(912);
        let poll = Poll {
            observed_at,
            restarted: i == 6,
            headers: (i != 15).then(|| Headers {
                last_tick: Some(time(i * 10_000)),
                ..Headers::default()
            }),
        };
        writer.stage_poll(poll);
    }
    for (seq, seconds, age) in [
        (1, 0, 0),
        (2, 60, 0),
        (3, 110, 50),
        (4, 160, 40),
        (5, 220, 40),
    ] {
        let changes = (0..16)
            .map(|i| (format!("field {i}"), producer(age).fields()))
            .collect();
        let observed_at = time(seconds * 1000 + 5000) + TimeDelta::nanoseconds(912);
        writer
            .commit(
                Some(&pool),
                Commit {
                    source: FactSource::Poller,
                    changes: vec![],
                    reports: vec![],
                    states: Some(StateChanges {
                        seq,
                        observed_at,
                        changes,
                    }),
                    live: &Default::default(),
                    needs_checkpoint: false,
                },
            )
            .await;
        assert_eq!(catch_up(&pool, &metrics).await.unwrap(), 1);
        if seq == 3 {
            let at_repeat: i64 = sqlx::query_scalar("SELECT tick_id FROM resource_tick_at($1)")
                .bind(time(90_000))
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(at_repeat, 2);
        }
    }
    assert_eq!(catch_up(&pool, &metrics).await.unwrap(), 0);
    let rows: Vec<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT tick_id, publication_source, interruption FROM resource_samples ORDER BY stream_seq",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows.iter().map(|r| r.0).collect::<Vec<_>>(),
        [1, 2, 2, 4, 5]
    );
    assert_eq!(rows[0].1, "archive");
    assert_eq!(rows[1].1, "header");
    assert_eq!(rows[1].2.as_deref(), Some("restart"));
    assert_eq!(rows[3].2.as_deref(), Some("api_error"));
    let changes = read::tick_changes(&pool, 2).await.unwrap();
    assert_eq!(changes.len(), 2);
    assert_eq!(changes[1].changes.len(), 16);
    let placed: (i64, String) =
        sqlx::query_as("SELECT tick_id, placement FROM resource_tick_at($1)")
            .bind(time(140_000))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(placed, (4, "bounded".to_string()));
}
