//! `shepherd [serve] [--port N]` runs the server; `shepherd healthcheck [--port N]` asks a
//! running one whether it is up.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{bail, Context};
use shepherd::api::{self, AppState};
use shepherd::config::Config;
use shepherd::db;
use shepherd::feeds::{self, Kind};
use tokio::signal::unix::{signal, SignalKind};

const DEFAULT_PORT: u16 = 8080;
const USAGE: &str = "usage: shepherd [serve | healthcheck] [--port N]";
/// How long requests and alerts in flight get to finish after SIGTERM.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(5);

enum Command {
    Serve,
    Healthcheck,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> anyhow::Result<(Command, u16)> {
    let mut command = Command::Serve;
    let mut port = DEFAULT_PORT;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "serve" => command = Command::Serve,
            "healthcheck" => command = Command::Healthcheck,
            "--port" => {
                let value = args.next().context(USAGE)?;
                port = value
                    .parse()
                    .with_context(|| format!("bad port: {value}"))?;
            }
            _ => bail!("unknown argument: {arg}\n{USAGE}"),
        }
    }
    Ok((command, port))
}

fn main() -> anyhow::Result<()> {
    let (command, port) = parse_args(std::env::args().skip(1))?;
    match command {
        Command::Healthcheck => healthcheck(port),
        Command::Serve => {
            tracing_subscriber::fmt().init();
            let cfg = Config::from_env()?;
            if cfg.admin_key.is_empty() {
                bail!("Set SHEPHERD_ADMIN_KEY before starting the server");
            }
            cfg.check_mcp_token()?;
            db::init(&cfg)?;
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(serve(AppState::new(cfg), port))
        }
    }
}

/// A plain socket, so no proxy setting can get in the way.
fn healthcheck(port: u16) -> anyhow::Result<()> {
    let timeout = Duration::from_secs(5);
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .with_context(|| format!("cannot connect to {addr}"))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
    )?;
    let mut status = [0u8; 12];
    stream.read_exact(&mut status).context("no response")?;
    if !status.ends_with(b" 200") {
        bail!("unhealthy: {}", String::from_utf8_lossy(&status));
    }
    Ok(())
}

async fn serve(state: AppState, port: u16) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
        .await
        .with_context(|| format!("cannot listen on port {port}"))?;
    // The binary is PID 1 in the container, so it has to handle these itself.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    tokio::spawn(watch_devices(state.clone()));
    tokio::spawn(watch_feeds(state.clone()));
    tracing::info!("listening on port {port}");

    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
            tracing::info!("shutting down");
            // A hard limit: a hung connection or download must not keep the process alive.
            std::thread::spawn(|| {
                std::thread::sleep(SHUTDOWN_LIMIT);
                std::process::exit(0);
            });
        })
        .await?;
    Ok(())
}

async fn watch_devices(state: AppState) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let alerts = state.alerts.clone();
        match tokio::task::spawn_blocking(move || alerts.check_offline()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::error!("offline check failed: {e:#}"),
            Err(e) => tracing::error!("offline check failed: {e}"),
        }
    }
}

/// Refresh each published list when it is older than the feed age setting (checked hourly).
async fn watch_feeds(state: AppState) {
    loop {
        for kind in Kind::ALL {
            let st = state.clone();
            let task = tokio::task::spawn_blocking(move || refresh_if_stale(&st, kind));
            if let Err(e) = task.await {
                tracing::error!("{} feed refresh failed: {e}", kind.name());
            }
        }
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}

fn refresh_if_stale(state: &AppState, kind: Kind) {
    let result = feeds::is_stale(&state.cfg, kind).and_then(|stale| {
        if stale {
            feeds::refresh(&state.cfg, kind, &state.fetch)?;
        }
        Ok(())
    });
    if let Err(e) = result {
        tracing::error!("{} feed refresh failed: {e:#}", kind.name());
        if let Err(e) = feeds::record_error(&state.cfg, kind, &format!("{e:#}")) {
            tracing::error!("could not record the {} feed error: {e:#}", kind.name());
        }
    }
}
