//! `library-bog`: the shared-shelf server, as `flop bog deploy` runs it.
//!
//! Deployed, the platform sets `PORT` (listen on every address) and
//! `BOG_DATA_DIR` (where data outlives deploys and restarts). Locally it
//! listens on 127.0.0.1:7877 and keeps its data in `./bog-data`; set
//! `LIBRARY_BOG_DEV_WRITES=1` to share into it without a bog key.

use std::sync::Arc;

use library_bog::api::{App, router};
use library_bog::schema::Shelf;

/// Resolves when the bog is told to stop: SIGTERM (a deploy, a restart),
/// or ctrl-c.
async fn stop() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                eprintln!("no SIGTERM handler ({e}); stopping on ctrl-c only");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let addr = match std::env::var("PORT") {
        Ok(port) => format!("0.0.0.0:{port}"),
        Err(_) => "127.0.0.1:7877".into(),
    };
    let dir = std::env::var("BOG_DATA_DIR").unwrap_or_else(|_| "./bog-data".into());
    let dev_writes = std::env::var("LIBRARY_BOG_DEV_WRITES").is_ok_and(|v| v == "1");
    let db = Shelf::open(&dir).build().map_err(std::io::Error::other)?;
    let app = Arc::new(App {
        db,
        model: library_core::embed::model_stamp(),
        dev_writes,
    });

    eprintln!(
        "library-bog on http://{addr}, data in {dir}, searching with {}{}",
        app.model,
        if dev_writes {
            " (dev: writes need no key)"
        } else {
            ""
        }
    );
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, router(app.clone()))
        .with_graceful_shutdown(stop())
        .await?;
    // stopped: write everything down, so the next start has nothing to replay
    tokio::task::spawn_blocking(move || app.db.checkpoint())
        .await
        .map_err(std::io::Error::other)?
        .map_err(std::io::Error::other)?;
    Ok(())
}
