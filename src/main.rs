//! Entry point: `prophecy-companion-server` runs the server;
//! `prophecy-companion-server --healthcheck` probes a running one (exit 0 when
//! healthy) — what the Docker HEALTHCHECK calls, since the image has no curl.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Context;
use prophecy_companion_server::{Config, build_app, serve};
use tracing::level_filters::LevelFilter;

fn main() -> ExitCode {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(err) => {
            eprintln!("configuration error: {err:#}");
            return ExitCode::FAILURE;
        }
    };
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("--healthcheck") => healthcheck(&config),
        Some("--version") => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        None => run(config),
        Some(other) => {
            eprintln!("unknown argument {other:?} (expected --healthcheck or --version)");
            ExitCode::FAILURE
        }
    }
}

fn run(config: Config) -> ExitCode {
    init_logging(&config.log_level);
    // `#[tokio::main]` would hide this; building the runtime by hand keeps the
    // healthcheck path free of it.
    let runtime = tokio::runtime::Runtime::new().expect("cannot start the async runtime");
    match runtime.block_on(start(config)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn start(config: Config) -> anyhow::Result<()> {
    let addr = format!("{}:{}", config.host, config.port);
    let app = build_app(config).await?;
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .with_context(|| format!("cannot listen on {addr}"))?;
    tracing::info!(%addr, version = env!("CARGO_PKG_VERSION"), "server_started");
    serve(listener, app, shutdown_signal()).await?;
    tracing::info!("server_stopping");
    Ok(())
}

/// Ctrl+C, or SIGTERM (what `docker stop` sends) on Unix.
async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("cannot listen for SIGTERM");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

/// Plain single-line records to stdout (the container runtime owns rotation).
/// Fields render as `key=value`, so a grep still finds them.
fn init_logging(level: &str) {
    let filter = match level.to_ascii_uppercase().as_str() {
        "TRACE" => LevelFilter::TRACE,
        "DEBUG" => LevelFilter::DEBUG,
        "WARN" | "WARNING" => LevelFilter::WARN,
        "ERROR" | "CRITICAL" => LevelFilter::ERROR,
        _ => LevelFilter::INFO,
    };
    tracing_subscriber::fmt()
        .with_max_level(filter)
        .with_ansi(false)
        .init();
}

/// GET /healthz over a raw socket: no HTTP client needed for one request.
fn healthcheck(config: &Config) -> ExitCode {
    // A wildcard bind address is reachable on loopback.
    let host = match config.host.as_str() {
        "" | "0.0.0.0" => "127.0.0.1",
        "::" | "[::]" => "[::1]",
        host => host,
    };
    let probe = || -> std::io::Result<bool> {
        let addr = format!("{host}:{}", config.port);
        let mut stream = TcpStream::connect(&addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        // Status line: "HTTP/1.x 200 OK".
        Ok(response.split_whitespace().nth(1) == Some("200"))
    };
    match probe() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => {
            eprintln!("unhealthy: /healthz did not answer 200");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("unhealthy: {err}");
            ExitCode::FAILURE
        }
    }
}
