mod api;
mod model;
mod planner;
mod spatial;
mod store;

use std::{env, path::PathBuf};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = env::var("WAYPOINT_PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse()?;
    let path =
        PathBuf::from(env::var("WAYPOINT_DATA").unwrap_or_else(|_| "data/waypoint.json".into()));
    let config = env::var("WAYPOINT_CONFIG").unwrap_or_else(|_| "local.json".into());
    let config = serde_json::from_slice(&std::fs::read(config)?)?;
    let now = env::var("WAYPOINT_NOW")
        .ok()
        .map(|t| model::parse_time(&t))
        .transpose()?;
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let app = api::router(path, config, now)?;
    println!(
        "Waypoint listening at http://{}/api/v1",
        listener.local_addr()?
    );
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
