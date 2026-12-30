use std::sync::Arc;

use axum::extract::{Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Json, http::HeaderMap};
use bytes::Bytes;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::http_util::json_bytes_response;
use crate::history::captures::{Captures, Cursor, Filter, Index, Per};
use crate::state::AppState;

const SETTLED: &str = "public, max-age=86400";
const RECENT: &str = "public, max-age=5";

#[derive(Deserialize)]
pub struct Scope {
    territory: Option<String>,
    guild: Option<String>,
    against: Option<String>,
    from: Option<DateTime<Utc>>,
    to: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
pub struct PageQuery {
    limit: Option<usize>,
    before: Option<String>,
}

#[derive(Deserialize)]
pub struct SummaryQuery {
    top: Option<usize>,
    per: Option<Per>,
}

struct Refusal(StatusCode, &'static str);

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let mut headers = HeaderMap::new();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if self.0 == StatusCode::SERVICE_UNAVAILABLE {
            headers.insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
        }
        (self.0, headers, Json(serde_json::json!({"error": self.1}))).into_response()
    }
}

impl Scope {
    fn filter(&self, index: &Index) -> Result<Filter, Refusal> {
        fn find<T>(
            wanted: &Option<String>,
            find: impl Fn(&str) -> Option<T>,
            error: &'static str,
        ) -> Result<Option<T>, Refusal> {
            let wanted = wanted.as_deref().map(str::trim).filter(|w| !w.is_empty());
            wanted
                .map(|wanted| find(wanted).ok_or(Refusal(StatusCode::NOT_FOUND, error)))
                .transpose()
        }
        let guild = find(&self.guild, |g| index.find_guild(g), "unknown_guild")?;
        let against = find(&self.against, |g| index.find_guild(g), "unknown_guild")?;
        if against.is_some() && guild.is_none() {
            return Err(Refusal(StatusCode::BAD_REQUEST, "against_needs_guild"));
        }
        let kept = Captures::cutoff();
        Ok(Filter {
            territory: find(
                &self.territory,
                |t| index.find_territory(t),
                "unknown_territory",
            )?,
            guild,
            against,
            from: self.from.max(kept),
            to: self.to,
        })
    }
}

fn loading() -> Response {
    Refusal(StatusCode::SERVICE_UNAVAILABLE, "history_loading").into_response()
}

pub async fn available(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if !state.captures.ready().await {
        return loading();
    }
    next.run(request).await
}

async fn answer<Q, F>(state: AppState, scope: Scope, query: Q, build: F) -> Response
where
    Q: Send + 'static,
    F: FnOnce(&Index, Filter, Q) -> serde_json::Result<Vec<u8>> + Send + 'static,
{
    let Some(pool) = state.db.as_ref() else {
        return loading();
    };
    state.captures.top_up(pool).await;
    let settled = scope
        .to
        .is_some_and(|to| to < Utc::now() - TimeDelta::hours(1));
    let captures = Arc::clone(&state.captures);
    let body = tokio::task::spawn_blocking(move || {
        captures.read(|index| {
            let filter = scope.filter(index)?;
            build(index, filter, query).map_err(|error| {
                tracing::error!(%error, "capture answer failed");
                if error.is_io() {
                    Refusal(StatusCode::SERVICE_UNAVAILABLE, "history_loading")
                } else {
                    Refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal")
                }
            })
        })
    })
    .await;
    match body {
        Ok(Some(Ok(body))) => json_bytes_response(
            Bytes::from(body),
            if settled { SETTLED } else { RECENT },
            None,
        ),
        Ok(Some(Err(refusal))) => {
            if refusal.0 == StatusCode::SERVICE_UNAVAILABLE {
                state.captures.invalidate();
            }
            refusal.into_response()
        }
        Ok(None) => loading(),
        Err(_) => Refusal(StatusCode::INTERNAL_SERVER_ERROR, "internal").into_response(),
    }
}

fn json(value: std::io::Result<impl Serialize>) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&value.map_err(serde_json::Error::io)?)
}

pub async fn captures(
    State(state): State<AppState>,
    Query(scope): Query<Scope>,
    Query(query): Query<PageQuery>,
) -> Response {
    let before = match query.before.as_deref().filter(|b| !b.is_empty()) {
        Some(before) => match before.parse::<Cursor>() {
            Ok(cursor) => Some(cursor),
            Err(()) => return Refusal(StatusCode::BAD_REQUEST, "invalid_cursor").into_response(),
        },
        None => None,
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    answer(
        state,
        scope,
        (before, limit),
        |index, filter, (before, limit)| json(index.page(filter, before, limit)),
    )
    .await
}

pub async fn captures_summary(
    State(state): State<AppState>,
    Query(scope): Query<Scope>,
    Query(query): Query<SummaryQuery>,
) -> Response {
    let top = query.top.unwrap_or(10).clamp(1, 100);
    answer(
        state,
        scope,
        (top, query.per),
        |index, filter, (top, per)| json(index.summary(filter, top, per)),
    )
    .await
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{HeaderMap, Request, StatusCode, header};
    use chrono::{DateTime, TimeDelta, Utc};
    use serde_json::{Value, json};
    use sqlx::postgres::PgPoolOptions;
    use tower::ServiceExt;

    use crate::state::AppState;

    const REAL_DB_TEST_LOCK: i64 = 73_019_001;

    async fn get(app: &axum::Router, query: &str) -> (StatusCode, HeaderMap, Value) {
        let request = Request::builder()
            .uri(format!("/api/history/captures{query}"))
            .body(Body::empty())
            .expect("request");
        let response = app.clone().oneshot(request).await.expect("response");
        let (parts, body) = response.into_parts();
        let body = to_bytes(body, usize::MAX).await.expect("body");
        let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
        (parts.status, parts.headers, body)
    }

    async fn insert(pool: &sqlx::PgPool, seq: i64, at: DateTime<Utc>, guild: i32, from: i32) {
        sqlx::query(
            "INSERT INTO history_fact (stream_seq, recorded_at, acquired_at, guild_id, \
                 prev_guild_id, ordinal, territory_id, source, take) \
             VALUES ($1, $2, $2, $3, nullif($4, 0), 0, 1, 1, $4 <> 0)",
        )
        .bind(seq)
        .bind(at)
        .bind(guild)
        .bind(from)
        .execute(pool)
        .await
        .expect("fact");
    }

    #[tokio::test]
    async fn a_failed_top_up_never_publishes_or_caches_a_partial_total() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            return;
        };
        let pool = PgPoolOptions::new().connect(&url).await.unwrap();
        let mut lock = pool.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(REAL_DB_TEST_LOCK)
            .execute(&mut *lock)
            .await
            .unwrap();
        crate::db_migrations::run(&pool).await.unwrap();
        crate::test_support::reset_history(&pool).await;
        sqlx::query("INSERT INTO history_territory (id, name) VALUES (1, 'Ragni')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO history_guild (id, uuid, name, prefix) VALUES (1, 'g1','One','ONE'), (2, 'g2','Two','TWO')")
            .execute(&pool).await.unwrap();
        let start = Utc::now() - TimeDelta::days(1);
        insert(&pool, 1, start, 1, 2).await;
        let state = AppState::new(Some(pool.clone()));
        let app = crate::app::build_app(state.clone());
        state.captures.extend(&pool).await.unwrap();
        state.captures.fail_next_write();
        sqlx::query("INSERT INTO history_fact (stream_seq, recorded_at, acquired_at, guild_id, prev_guild_id, ordinal, territory_id, source, take)
            SELECT n, $1::timestamptz + n * interval '1 second', $1, 1, 2, 0, 1, 1, true FROM generate_series(2, 872) n")
            .bind(start).execute(&pool).await.unwrap();
        state.captures.forget_check().await;
        let query = format!(
            "/summary?to={}",
            (start + TimeDelta::hours(2)).format("%Y-%m-%dT%H:%M:%SZ")
        );
        let (status, headers, _) = get(&app, &query).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(get(&app, "").await.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            crate::routes::api::health(axum::extract::State(state.clone()))
                .await
                .0["captures_available"],
            false
        );
        assert_eq!(state.captures.extend(&pool).await.unwrap(), 872);
        let (status, _, body) = get(&app, &query).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["total"], 872);
        assert_eq!(
            crate::routes::api::health(axum::extract::State(state))
                .await
                .0["captures_available"],
            true
        );
    }

    #[tokio::test]
    async fn captures_are_served_from_the_index_and_follow_the_database() {
        let Ok(database_url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("Skipping captures test: TEST_DATABASE_URL is not set");
            return;
        };
        let pool = PgPoolOptions::new()
            .max_connections(5)
            .connect(&database_url)
            .await
            .expect("connect real postgres");
        let mut lock_conn = pool.acquire().await.expect("acquire lock connection");
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(REAL_DB_TEST_LOCK)
            .execute(&mut *lock_conn)
            .await
            .expect("acquire history test db lock");
        crate::db_migrations::run(&pool)
            .await
            .expect("run migrations");
        crate::test_support::reset_history(&pool).await;
        for dictionary in [
            "INSERT INTO history_territory (id, name) VALUES (1, 'Durum’s Isles')",
            "INSERT INTO history_guild (id, uuid, name, prefix) \
             VALUES (1, 'g1', 'GuildOne', 'ONE'), (2, 'g2', 'GuildTwo', 'TWO')",
        ] {
            sqlx::query(dictionary)
                .execute(&pool)
                .await
                .expect("dictionary");
        }
        let start = Utc::now() - TimeDelta::hours(10);
        let hour = |n| start + TimeDelta::hours(n);
        insert(&pool, 1, hour(0), 1, 0).await;
        insert(&pool, 2, hour(1), 2, 1).await;
        insert(&pool, 3, hour(2), 1, 2).await;
        insert(&pool, 4, hour(3), 2, 1).await;

        let state = AppState::new(Some(pool.clone()));
        let app = crate::app::build_app(state.clone());
        let (status, headers, body) = get(&app, "?limit=1").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(headers[header::RETRY_AFTER], "5");
        assert_eq!(body, json!({"error": "history_loading"}));

        let twice = std::sync::Arc::new(crate::history::captures::Captures::default());
        let (one, two) = tokio::join!(twice.extend(&pool), twice.extend(&pool));
        assert_eq!((one.expect("load"), two.expect("load")), (3, 3));
        let page = twice.read(|index| {
            serde_json::to_value(index.page(Default::default(), None, 10).unwrap()).expect("page")
        });
        assert_eq!(page.expect("index")["total"], 3);

        assert_eq!(state.captures.extend(&pool).await.expect("load"), 3);
        let (status, headers, first) = get(&app, "?limit=1&guild=one&against=GUILDTWO").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=5");
        assert_eq!(first["total"], 3);
        let one = json!({"uuid": "g1", "name": "GuildOne", "prefix": "ONE"});
        assert_eq!(
            (&first["guild"], &first["against"]["name"]),
            (&one, &json!("GuildTwo"))
        );
        let newest = &first["captures"][0];
        assert_eq!(
            (&newest["previous"], &newest["held_seconds"]),
            (&one, &json!(3600))
        );
        assert_eq!(newest["territory"], "Durum’s Isles");
        let at: DateTime<Utc> = newest["at"].as_str().expect("at").parse().expect("time");
        assert_eq!(at.timestamp(), hour(3).timestamp());

        sqlx::query(
            "INSERT INTO history_guild (id, uuid, name, prefix) VALUES (3, 'g3', 'New', 'NEW')",
        )
        .execute(&pool)
        .await
        .expect("guild");
        insert(&pool, 5, hour(4), 3, 2).await;
        state.captures.forget_check().await;
        let mut leaving = Box::pin(state.captures.top_up(&pool));
        assert!(futures::poll!(&mut leaving).is_pending());
        drop(leaving);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while state
            .captures
            .read(|index| index.find_guild("new"))
            .flatten()
            .is_none()
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the top-up was lost"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        let next = first["next"].as_str().expect("cursor");
        let (_, _, second) =
            get(&app, &format!("?limit=5&guild=g1&against=g2&before={next}")).await;
        assert_eq!(second["captures"].as_array().expect("captures").len(), 2);
        assert_eq!(
            (&second["total"], &second["next"]),
            (&json!(3), &Value::Null)
        );

        let to = hour(2).format("%Y-%m-%dT%H:%M:%SZ");
        let (_, headers, summary) = get(
            &app,
            &format!("/summary?guild=two&per=day&territory=durum's%20ISLES&to={to}"),
        )
        .await;
        assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=86400");
        assert_eq!(
            (&summary["total"], &summary["taken"], &summary["lost"]),
            (&json!(1), &json!(1), &json!(0))
        );
        assert_eq!(summary["top_losers"][0]["guild"], one);
        assert_eq!(summary["buckets"].as_array().expect("buckets").len(), 1);

        for (query, status, error) in [
            ("?guild=nobody", 404, json!({"error": "unknown_guild"})),
            (
                "/summary?guild=one&against=nobody",
                404,
                json!({"error": "unknown_guild"}),
            ),
            (
                "?territory=nowhere",
                404,
                json!({"error": "unknown_territory"}),
            ),
            ("?against=one", 400, json!({"error": "against_needs_guild"})),
            ("?before=wat", 400, json!({"error": "invalid_cursor"})),
            ("?from=yesterday", 400, Value::Null),
            ("/summary?per=week", 400, Value::Null),
        ] {
            let (actual, _, body) = get(&app, query).await;
            assert_eq!((actual.as_u16(), body), (status, error), "{query}");
        }
    }
}
