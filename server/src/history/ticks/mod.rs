mod clock;
mod metrics;
mod store;
mod timing;

pub use metrics::Metrics;
pub use store::{catch_up, run};

use std::collections::HashMap;
use std::time::Duration;

use chrono::Utc;
use sequoia_shared::TerritoryState;
use tokio::time::{Instant, MissedTickBehavior};

use crate::config::{territory_poll_interval, wynncraft_territory_url};
use crate::services::territory_poller::fetch_territories;
use crate::state::AppState;
use clock::{Clock, phase};
use timing::Feed;
pub use timing::{Headers, Poll, insert_polls};

pub async fn run_cli(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    match args {
        [action, seconds] if action == "watch" => {
            watch(Duration::from_secs(seconds.parse()?)).await
        }
        [action, id] if action == "changes" => {
            let pool = sqlx::PgPool::connect(&std::env::var("DATABASE_URL")?).await?;
            let events = super::read::tick_changes(&pool, id.parse()?).await?;
            println!("{}", serde_json::to_string(&events)?);
            Ok(())
        }
        _ => Err("usage: sequoia-server ticks watch SECONDS | ticks changes TICK_ID".into()),
    }
}

async fn watch(duration: Duration) -> Result<(), Box<dyn std::error::Error>> {
    let client = AppState::new(None).http_client;
    let url = wynncraft_territory_url();
    let mut previous = HashMap::<String, TerritoryState>::new();
    let mut clock = Clock::default();
    let mut feed = Feed::default();
    let mut interval =
        tokio::time::interval(territory_poll_interval().max(Duration::from_secs(10)));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let deadline = Instant::now() + duration;
    let mut interruption = None;
    for seq in 1.. {
        if interval.tick().await >= deadline {
            break;
        }
        let poll = match fetch_territories(&client, &url).await {
            Ok(poll) => poll,
            Err(error) => {
                eprintln!("{error}");
                interruption = Some("api_error");
                continue;
            }
        };
        let count = poll
            .states
            .iter()
            .filter(|(name, state)| {
                previous
                    .get(*name)
                    .is_none_or(|old| old.stored != state.stored)
            })
            .count() as i32;
        previous = poll.states;
        if let Some(publication) = feed.observe(poll.observed_at, Some(poll.headers), count > 0) {
            let sample = clock.observe(
                seq,
                poll.observed_at,
                count,
                publication,
                phase(previous.values()),
                interruption.take(),
            );
            println!(
                "{}",
                serde_json::json!({
                    "issued_at": Utc::now(), "forecast": clock.forecast(),
                    "sample": sample, "headers": poll.headers,
                })
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
