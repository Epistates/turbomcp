//! The server the conformance suite scores, as a standalone process.
//!
//! `tests/conformance_server.rs` runs the same [`Everything`] server
//! in-process on an ephemeral port. Tools that need the URL of a server
//! that is already running, such as the harness's `tier-check`, start this
//! binary instead:
//!
//! ```text
//! conformance-server [port]      # default 3101; serves http://127.0.0.1:<port>/mcp
//! ```
//!
//! It serves until interrupted (Ctrl-C or SIGTERM).
//!
//! [`Everything`]: turbomcp_conformance::everything::Everything

use std::net::Ipv4Addr;
use std::process::ExitCode;

use turbomcp::CancellationToken;
use turbomcp_conformance::everything;

const DEFAULT_PORT: u16 = 3101;

#[tokio::main]
async fn main() -> ExitCode {
    let port = match std::env::args().nth(1) {
        None => DEFAULT_PORT,
        Some(arg) => match arg.parse() {
            Ok(port) => port,
            Err(_) => {
                eprintln!("usage: conformance-server [port] (got {arg:?})");
                return ExitCode::from(2);
            }
        },
    };
    let listener = match tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("conformance-server: can't bind 127.0.0.1:{port}: {error}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("conformance-server: serving http://127.0.0.1:{port}/mcp");

    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    tokio::spawn(async move {
        wait_for_signal().await;
        stop.cancel();
    });
    match everything::serve(listener, shutdown).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("conformance-server: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn wait_for_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
