use axum::extract::{Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde::Deserialize;

use crate::map_image::MapImageError;
use crate::map_image::board::{Subject, World};
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct BoardQuery {
    around: Option<String>,
}

pub async fn get_board(State(state): State<AppState>, Query(query): Query<BoardQuery>) -> Response {
    let world = {
        let snapshot = state.live_snapshot.read().await;
        World::new(&snapshot.territories, Utc::now())
    };
    if world.is_empty() {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "The map is still loading.");
    }
    let subject = match query.around.as_deref().map(|name| world.find(name)) {
        None => Subject::Everything,
        Some(Some(land)) => Subject::Around(land),
        Some(None) => return refuse(StatusCode::NOT_FOUND, "No territory has that name."),
    };
    match state.map_boards.draw(world, subject).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg")),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("public, max-age=5"),
                ),
            ],
            bytes,
        )
            .into_response(),
        Err(MapImageError::Busy) => refuse(
            StatusCode::SERVICE_UNAVAILABLE,
            "The map is busy. Try again shortly.",
        ),
        Err(error) => {
            tracing::error!(%error, "map board failed");
            refuse(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The map could not be drawn.",
            )
        }
    }
}

fn refuse(status: StatusCode, reason: &'static str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        reason,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::util::ServiceExt;

    use crate::map_image::board::Boards;
    use crate::state::AppState;

    const ASSETS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../client/public");

    async fn status(state: &AppState, uri: &str) -> (StatusCode, usize) {
        let request = Request::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("request");
        let response = crate::app::build_app(state.clone())
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (status, body.len())
    }

    #[tokio::test]
    async fn board_answers_for_the_world_and_one_territory() {
        let mut state = AppState::new(None);
        state.map_boards = Boards::new(ASSETS);
        let address = "/api/live/board.jpg";
        assert_eq!(
            status(&state, address).await.0,
            StatusCode::SERVICE_UNAVAILABLE
        );

        let land: sequoia_shared::Territory = serde_json::from_value(serde_json::json!({
            "guild": {"uuid": "u", "name": "Sequoia", "prefix": "SEQ"},
            "acquired": "2027-01-01T10:00:00Z",
            "location": {"start": [-900, -1700], "end": [-700, -1500]}
        }))
        .expect("territory");
        state.live_snapshot.write().await.territories =
            sequoia_shared::TerritoryMap::from([("Ragni".to_string(), land)]);

        let (world, size) = status(&state, address).await;
        assert!(world == StatusCode::OK && size > 50_000, "{world} {size}");
        let (close, size) = status(&state, &format!("{address}?around=ragni")).await;
        assert!(close == StatusCode::OK && size > 10_000, "{close} {size}");
        let (missing, _) = status(&state, &format!("{address}?around=Nowhere")).await;
        assert_eq!(missing, StatusCode::NOT_FOUND);
    }
}
