mod app;
mod asset_version;
mod client_release;
mod config;
mod db_migrations;
mod db_sqlx;
mod deploy;
#[path = "../../shared/handoff.rs"]
mod handoff;
mod history;
mod map_image;
mod routes;
mod services;
mod state;
#[cfg(test)]
mod test_support;

extern crate self as sqlx;
pub use crate::db_sqlx::{
    Error, PgPool, Postgres, QueryBuilder, Transaction, postgres, query, query_as, query_scalar,
};

use sqlx::postgres::PgPoolOptions;
use std::sync::atomic::Ordering;
use tokio::signal;
use tracing_subscriber::EnvFilter;

use crate::state::AppState;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some((command, rest)) = args.split_first()
        && command == "client-release"
    {
        std::process::exit(client_release::run_cli(rest));
    }

    if let Some((command, rest)) = args.split_first()
        && command == "ticks"
    {
        return history::ticks::run_cli(rest).await;
    }

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let database_url = std::env::var("DATABASE_URL")
        .map_err(|_| "DATABASE_URL is required to run sequoia-server")?;
    let db_max_connections = config::db_max_connections();
    tracing::info!(db_max_connections, "Connecting to PostgreSQL...");
    let instance = std::env::var("MAP_INSTANCE").ok();
    let options = database_url
        .parse::<sqlx_postgres::PgConnectOptions>()?
        .application_name(instance.as_deref().unwrap_or("map-unmanaged"));
    let db = PgPoolOptions::new()
        .max_connections(db_max_connections)
        .connect_with(options)
        .await?;
    if let [command, action, ..] = args.as_slice()
        && command == "history"
        && matches!(action.as_str(), "verify" | "archive")
    {
        return history::convert::run_cli(&db, &args[1..]).await;
    }
    let _writer = if instance.is_none() || args.first().is_some_and(|arg| arg == "history") {
        Some(deploy::writer(&db).await?)
    } else {
        None
    };
    db_migrations::run(&db).await?;
    tracing::info!("Database connected and migrations applied");

    if let Some((command, rest)) = args.split_first()
        && command == "history"
    {
        return history::convert::run_cli(&db, rest).await;
    }

    // Converts whatever the legacy tables gained since a pre-run conversion, before anything
    // new is recorded.
    if std::env::var_os("MAP_INSTANCE").is_none() {
        let converted = history::convert::convert_history(&db).await?;
        tracing::info!(
            ?converted,
            "history store is current with the legacy tables"
        );
    }
    let state = AppState::new(Some(db));
    if !state.seq_live_handoff_v1 {
        tracing::warn!("seq_live_handoff_v1 feature flag is disabled");
    }
    if instance.is_some() {
        handoff::Service::recover(&state).await?;
    } else if let Some(pool) = state.db.as_ref() {
        let seq = state.history.lock().await.recover(pool).await?;
        state.next_seq.store(seq, Ordering::Relaxed);
        tracing::info!("Stream sequence continues above {seq}");
    }

    for handle in handoff::listen(state.clone()).await? {
        watch_essential("writer handoff", handle);
    }
    services::season_scalar_estimator::warm_cache(&state).await;

    spawn_essential(
        "territory poller",
        services::territory_poller::run(state.clone()),
    );
    spawn_essential("resource history", history::ticks::run(state.clone()));
    spawn_essential("capture index", history::captures::run(state.clone()));
    if let Some(url) = config::warcontroller_url() {
        spawn_essential(
            "war controller",
            services::warcontroller_poller::run(state.clone(), url),
        );
    } else {
        tracing::info!("SEQUOIA_BACKEND_BASE_URL is unset; war controller poller disabled");
    }
    spawn_essential(
        "guild eviction",
        services::guild_evictor::run(state.clone()),
    );
    spawn_essential(
        "territory metadata",
        services::extra_data_loader::run(state.clone()),
    );
    spawn_essential(
        "guild colors",
        services::guild_color_loader::run(state.clone()),
    );
    spawn_essential(
        "season sampler",
        services::season_scalar_estimator::run(state.clone()),
    );
    spawn_essential("retention", services::retention_cleaner::run(state.clone()));

    let boards = state.map_boards.clone();
    tokio::spawn(async move { boards.warm().await });

    let app = app::build_app(state);

    let addr = config::server_bind();
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    socket2::SockRef::from(&listener).set_send_buffer_size(256 * 1024)?;
    tracing::info!("Sequoia Map server listening on {addr}");

    let (stopping, stopped) = tokio::sync::oneshot::channel::<()>();
    let server =
        axum::serve(listener, app.into_make_service()).with_graceful_shutdown(async move {
            shutdown_signal().await;
            let _ = stopping.send(());
        });
    // Live feeds never end by themselves. Requests get a moment, feeds reconnect to the next server.
    tokio::select! {
        result = server => result?,
        () = async {
            let _ = stopped.await;
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        } => {}
    }

    tracing::info!("Server stopped");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = signal::ctrl_c().await {
            tracing::error!(error = %e, "failed to install Ctrl+C handler");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        let mut sigterm = match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(sigterm) => sigterm,
            Err(e) => {
                tracing::error!(error = %e, "failed to install SIGTERM handler");
                return;
            }
        };
        sigterm.recv().await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    tracing::info!("Shutdown signal received");
}

fn spawn_essential(
    name: &'static str,
    task: impl Future<Output = ()> + Send + 'static,
) -> tokio::task::AbortHandle {
    watch_essential(name, tokio::spawn(task))
}

fn watch_essential(
    name: &'static str,
    task: tokio::task::JoinHandle<()>,
) -> tokio::task::AbortHandle {
    let abort = task.abort_handle();
    tokio::spawn(async move {
        match task.await {
            Err(error) if error.is_cancelled() => return,
            Err(error) => tracing::error!(name, %error, "essential task failed"),
            Ok(()) => tracing::error!(name, "essential task stopped unexpectedly"),
        }
        std::process::exit(1);
    });
    abort
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn losing_an_essential_task_stops_the_process() {
        const MODE: &str = "SEQUOIA_TEST_TASK_EXIT";
        if let Ok(mode) = std::env::var(MODE) {
            let state = AppState::new(None);
            spawn_essential("territory poller", async move {
                let _writer = state.history.lock().await;
                if mode == "panic" {
                    panic!("poller failed with the history lock");
                }
            });
            tokio::time::sleep(Duration::from_secs(2)).await;
            return;
        }
        for mode in ["panic", "return"] {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::losing_an_essential_task_stops_the_process",
                    "--nocapture",
                ])
                .env(MODE, mode)
                .output()
                .unwrap();
            assert_eq!(result.status.code(), Some(1), "{mode}: {result:?}");
        }
    }

    #[tokio::test]
    async fn a_panicking_request_does_not_stop_the_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = app::build_app(AppState::new(None)).route(
            "/panic",
            axum::routing::get(async || -> &'static str { panic!("request failed") }),
        );
        let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert!(client.get(format!("{base}/panic")).send().await.is_err());
        let reply = client
            .get(format!("{base}/api/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status(), reqwest::StatusCode::OK);
        serving.abort();
    }
}
