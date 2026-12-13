mod api;
mod auth;
mod model;
mod planner;
mod spatial;
mod store;

use auth::{Account, Auth};
use serde::Deserialize;
use std::{collections::BTreeMap, env, path::PathBuf};
use tokio::net::TcpListener;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    accounts: BTreeMap<String, Account>,
    #[serde(default)]
    conditions: Vec<spatial::Condition>,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Load only this directory's .env, before starting the runtime's threads.
    if let Err(e) = dotenvy::from_path(".env")
        && !e.not_found()
    {
        return Err("Could not read the backend .env file.".into());
    }
    run()
}

fn setting(name: &str) -> Result<Option<String>, env::VarError> {
    match env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(e),
    }
}

#[tokio::main]
async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let port: u16 = env::var("WAYPOINT_PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse()?;
    let config = env::var("WAYPOINT_CONFIG").unwrap_or_else(|_| "local.json".into());
    let config: Config = serde_json::from_slice(&std::fs::read(config)?)?;
    let auth = Auth::new(
        config.accounts,
        setting("SUPABASE_URL")?.as_deref(),
        setting("SUPABASE_PUBLISHABLE_KEY")?.as_deref(),
    )?;
    let (mode, default_data) = match auth {
        Auth::Demo(_) => ("local demo", "data/waypoint.json"),
        Auth::Supabase(_) => ("Supabase", "data/supabase.json"),
    };
    let path = PathBuf::from(setting("WAYPOINT_DATA")?.as_deref().unwrap_or(default_data));
    let now = env::var("WAYPOINT_NOW")
        .ok()
        .map(|t| model::parse_time(&t))
        .transpose()?;
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let app = api::router(path, config.conditions, now, auth)?;
    println!(
        "Waypoint listening at http://{}/api/v1 ({mode} auth)",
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
