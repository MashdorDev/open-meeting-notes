//! omn-sync: the sync server for Open Meeting Notes. See docs/sync-server.md.
//!
//!   omn-sync serve                 listen on OMN_SYNC_ADDR (default 0.0.0.0:8787)
//!   omn-sync token add <device>    create a device and print its token once
//!   omn-sync token list
//!   omn-sync token remove <device>
//!
//! Data lives in OMN_SYNC_DATA (default ./data).

mod api;
mod files;
mod store;

use anyhow::{bail, Result};
use std::path::PathBuf;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Ctrl-C, or SIGTERM from `docker stop`: as PID 1 in a container the
/// process gets no default handler, and pushes in flight should finish.
async fn shutdown() {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    log::info!("omn-sync stopping");
}

#[tokio::main]
async fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let data = PathBuf::from(std::env::var("OMN_SYNC_DATA").unwrap_or_else(|_| "data".into()));
    let pool = store::open(&data).await?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["serve"] => {
            let addr = std::env::var("OMN_SYNC_ADDR").unwrap_or_else(|_| "0.0.0.0:8787".into());
            let listener = tokio::net::TcpListener::bind(&addr).await?;
            log::info!("omn-sync listening on {addr}, data in {}", data.display());
            let files = files::Files::new(data.clone());
            tokio::spawn(files::sweep_abandoned(files.clone()));
            axum::serve(listener, api::router(pool, files)).with_graceful_shutdown(shutdown()).await?;
        }
        ["token", "add", name] => println!("{}", store::add_device(&pool, name, now_ms()).await?),
        ["token", "list"] => {
            for (name, created_at) in store::list_devices(&pool).await? {
                println!("{name}\t{created_at}");
            }
        }
        ["token", "remove", name] => {
            if !store::remove_device(&pool, name).await? {
                bail!("no device named {name}");
            }
        }
        _ => bail!("usage: omn-sync serve | token add <device> | token list | token remove <device>"),
    }
    Ok(())
}
