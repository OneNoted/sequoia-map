use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use tokio::sync::Semaphore;
use tokio::time::Instant;

const KEPT_BYTES: usize = 8 * 1024 * 1024;
const KEPT_ANSWER_BYTES: usize = 4 * 1024 * 1024;
const KEPT_ANSWERS: usize = 1024;

type Key = (Method, String, Option<HeaderValue>);
type Pending = Shared<BoxFuture<'static, Option<Arc<Answer>>>>;

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    made: Instant,
}

impl Answer {
    fn reusable_for(&self) -> Option<Duration> {
        let cacheable = self.status.is_success() || self.status == StatusCode::NOT_MODIFIED;
        if !cacheable || self.body.len() > KEPT_ANSWER_BYTES {
            return None;
        }
        let control = self.headers.get(header::CACHE_CONTROL)?.to_str().ok()?;
        let seconds = control.strip_prefix("public, max-age=")?;
        seconds.parse().ok().map(Duration::from_secs)
    }

    fn response(&self) -> Response {
        let mut response = Response::new(Body::from(self.body.clone()));
        *response.status_mut() = self.status;
        *response.headers_mut() = self.headers.clone();
        let age = self.made.elapsed().as_secs();
        if age > 0 {
            response.headers_mut().insert(header::AGE, age.into());
        }
        response
    }
}

struct Entry {
    answer: Pending,
    kept: Option<Kept>,
}

struct Kept {
    made: Instant,
    until: Instant,
    bytes: usize,
}

#[derive(Clone, Default)]
pub struct Guard {
    answers: Arc<Mutex<HashMap<Key, Entry>>>,
}

#[derive(Clone)]
pub struct Lane {
    guard: Guard,
    admitted: Arc<Semaphore>,
    running: Arc<Semaphore>,
}

impl Guard {
    pub fn lane(&self, running: usize, waiting: usize) -> Lane {
        Lane {
            guard: self.clone(),
            admitted: Arc::new(Semaphore::new(running + waiting)),
            running: Arc::new(Semaphore::new(running)),
        }
    }

    fn answers(&self) -> MutexGuard<'_, HashMap<Key, Entry>> {
        self.answers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn settle(&self, key: &Key, answer: &Answer) {
        let mut answers = self.answers();
        let now = Instant::now();
        answers.retain(|_, entry| entry.kept.as_ref().is_none_or(|kept| kept.until > now));
        match (answer.reusable_for(), answers.get_mut(key)) {
            (Some(reuse), Some(entry)) => {
                entry.kept = Some(Kept {
                    made: answer.made,
                    until: answer.made + reuse,
                    bytes: answer.body.len(),
                });
            }
            _ => {
                answers.remove(key);
            }
        }
        loop {
            let kept = || {
                answers
                    .iter()
                    .filter_map(|(key, entry)| Some((key, entry.kept.as_ref()?)))
            };
            if kept().count() <= KEPT_ANSWERS
                && kept().map(|(_, kept)| kept.bytes).sum::<usize>() <= KEPT_BYTES
            {
                return;
            }
            let oldest = kept()
                .min_by_key(|(_, kept)| kept.made)
                .map(|(key, _)| key.clone());
            let Some(oldest) = oldest else { return };
            answers.remove(&oldest);
        }
    }
}

fn busy() -> Response {
    let headers = [
        (header::CACHE_CONTROL, "no-store"),
        (header::RETRY_AFTER, "2"),
    ];
    let body = r#"{"error":"busy"}"#;
    (
        StatusCode::SERVICE_UNAVAILABLE,
        headers,
        [(header::CONTENT_TYPE, "application/json")],
        body,
    )
        .into_response()
}

pub async fn share(State(lane): State<Lane>, request: Request, next: Next) -> Response {
    let key = (
        request.method().clone(),
        request.uri().to_string(),
        request.headers().get(header::IF_NONE_MATCH).cloned(),
    );
    let pending = {
        let mut answers = lane.guard.answers();
        let shared = answers.get(&key).filter(|entry| {
            let kept = entry.kept.as_ref();
            kept.is_none_or(|kept| kept.until > Instant::now())
        });
        match shared {
            Some(entry) => entry.answer.clone(),
            None => {
                let Ok(admitted) = Arc::clone(&lane.admitted).try_acquire_owned() else {
                    return busy();
                };
                let (guard, running, key_of) =
                    (lane.guard.clone(), Arc::clone(&lane.running), key.clone());
                let work = tokio::spawn(async move {
                    let _admitted = admitted;
                    let _running = running.acquire_owned().await.ok()?;
                    let (parts, body) = next.run(request).await.into_parts();
                    let mut answer = Answer {
                        status: parts.status,
                        headers: parts.headers,
                        body: to_bytes(body, usize::MAX).await.ok()?,
                        made: Instant::now(),
                    };
                    if answer.body.is_unique() && answer.reusable_for().is_some() {
                        answer.body = Bytes::from(Vec::from(answer.body).into_boxed_slice());
                    }
                    guard.settle(&key_of, &answer);
                    Some(Arc::new(answer))
                });
                let pending = work.map(|answer| answer.ok().flatten()).boxed().shared();
                let entry = Entry {
                    answer: pending.clone(),
                    kept: None,
                };
                answers.insert(key.clone(), entry);
                pending
            }
        }
    };
    match pending.await {
        Some(answer) => answer.response(),
        None => {
            lane.guard.answers().remove(&key);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Router;
    use axum::middleware::from_fn_with_state;
    use axum::routing::get;
    use tower::ServiceExt;

    use super::*;

    struct Probe {
        app: Router,
        runs: Arc<AtomicUsize>,
        most: Arc<AtomicUsize>,
        open: Arc<Semaphore>,
    }

    impl Probe {
        fn new(running: usize, waiting: usize, status: u16, cache: &'static str) -> Self {
            let (runs, now, most) = (
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
            );
            let open = Arc::new(Semaphore::new(0));
            let (counted, highest, gate) = (runs.clone(), most.clone(), open.clone());
            let handler = move || async move {
                let run = counted.fetch_add(1, Ordering::SeqCst);
                highest.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                let _pass = gate.acquire().await;
                now.fetch_sub(1, Ordering::SeqCst);
                let status = StatusCode::from_u16(status).expect("status");
                (status, [(header::CACHE_CONTROL, cache)], run.to_string())
            };
            let lane = Guard::default().lane(running, waiting);
            let app = Router::new()
                .route("/{*path}", get(handler))
                .route_layer(from_fn_with_state(lane, share));
            Self {
                app,
                runs,
                most,
                open,
            }
        }

        fn get(&self, uri: &str) -> tokio::task::JoinHandle<(Response<()>, String)> {
            let request = Request::builder().uri(uri).body(Body::empty());
            let answer = self.app.clone().oneshot(request.expect("request"));
            tokio::spawn(async move {
                let (parts, body) = answer.await.expect("answer").into_parts();
                let body = to_bytes(body, usize::MAX).await.expect("body");
                let body = String::from_utf8(body.to_vec()).expect("text");
                (Response::from_parts(parts, ()), body)
            })
        }

        fn release(&self) {
            self.open.add_permits(Semaphore::MAX_PERMITS / 2);
        }
    }

    async fn settle() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn identical_requests_share_one_run_and_its_answer_for_its_max_age() {
        let probe = Probe::new(1, 0, 200, "public, max-age=5");
        let burst: Vec<_> = (0..200).map(|_| probe.get("/a?x=1")).collect();
        settle().await;
        probe.release();
        for answer in burst {
            let (parts, body) = answer.await.expect("joined");
            assert_eq!((parts.status(), body.as_str()), (StatusCode::OK, "0"));
            assert_eq!(parts.headers().get(header::AGE), None);
        }
        tokio::time::advance(Duration::from_secs(4)).await;
        let (parts, body) = probe.get("/a?x=1").await.expect("joined");
        assert_eq!(
            (body.as_str(), &parts.headers()[header::AGE]),
            ("0", &4.into())
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(probe.get("/a?x=1").await.expect("joined").1, "1");
        assert_eq!(probe.get("/a?x=2").await.expect("joined").1, "2");
    }

    #[tokio::test]
    async fn answers_without_a_public_max_age_and_failures_are_not_reused() {
        for (status, cache) in [
            (200, "private, no-store"),
            (200, "private, max-age=60"),
            (503, "public, max-age=60"),
        ] {
            let probe = Probe::new(1, 0, status, cache);
            probe.release();
            assert_eq!(probe.get("/a").await.expect("joined").1, "0");
            assert_eq!(probe.get("/a").await.expect("joined").1, "1", "{cache}");
        }
    }

    #[tokio::test]
    async fn work_beyond_the_queue_is_refused_and_few_run_at_once() {
        let probe = Probe::new(2, 3, 200, "no-store");
        let burst: Vec<_> = (0..8).map(|n| probe.get(&format!("/{n}"))).collect();
        settle().await;
        probe.release();
        let mut refused = 0;
        for answer in burst {
            let (parts, body) = answer.await.expect("joined");
            if parts.status() == StatusCode::SERVICE_UNAVAILABLE {
                refused += 1;
                assert_eq!(parts.headers()[header::RETRY_AFTER], "2");
                assert_eq!(body, r#"{"error":"busy"}"#);
            }
        }
        assert_eq!((refused, probe.runs.load(Ordering::SeqCst)), (3, 5));
        assert_eq!(probe.most.load(Ordering::SeqCst), 2);
        let (parts, _) = probe.get("/later").await.expect("joined");
        assert_eq!(parts.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_client_that_leaves_does_not_stop_the_work() {
        let probe = Probe::new(1, 0, 200, "public, max-age=60");
        let left = probe.get("/a");
        settle().await;
        left.abort();
        let _ = left.await;
        probe.release();
        assert_eq!(probe.get("/a").await.expect("joined").1, "0");
        assert_eq!(probe.runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn kept_answers_stay_within_their_bounds() {
        let guard = Guard::default();
        let answer = |bytes| Answer {
            status: StatusCode::OK,
            headers: HeaderMap::from_iter([(
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=60"),
            )]),
            body: Bytes::from(vec![0; bytes]),
            made: Instant::now(),
        };
        let keep = |name: usize, bytes| {
            let key = (Method::GET, name.to_string(), None);
            let entry = Entry {
                answer: std::future::ready(None).boxed().shared(),
                kept: None,
            };
            guard.answers().insert(key.clone(), entry);
            guard.settle(&key, &answer(bytes));
            guard.answers().contains_key(&key)
        };
        assert!(!keep(0, KEPT_ANSWER_BYTES + 1));
        assert!((0..20).all(|name| keep(name, KEPT_ANSWER_BYTES)));
        assert_eq!(guard.answers().len(), KEPT_BYTES / KEPT_ANSWER_BYTES);
        assert!((100..100 + KEPT_ANSWERS + 50).all(|name| keep(name, 1)));
        assert!(guard.answers().len() <= KEPT_ANSWERS);
    }
}
