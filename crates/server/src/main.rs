//! `singlepage-server`: configuration from the environment, listen, serve until
//! SIGTERM (Kamal's stop signal) or SIGINT.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::ExitCode;

use singlepage_server::{AppState, Config, serve};

#[tokio::main]
async fn main() -> ExitCode {
    let config = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };

    // All interfaces, dual-stack where the host has IPv6 (containers may not).
    let v6 = SocketAddr::from((Ipv6Addr::UNSPECIFIED, config.port));
    let v4 = SocketAddr::from((Ipv4Addr::UNSPECIFIED, config.port));
    let bound = match tokio::net::TcpListener::bind(v6).await {
        Ok(l) => Ok(l),
        Err(_) => tokio::net::TcpListener::bind(v4).await,
    };
    let listener = match bound {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to listen on port {}: {e}", config.port);
            return ExitCode::FAILURE;
        }
    };
    let port = listener.local_addr().map_or(config.port, |a| a.port());

    println!("Serving sites from {}", config.sites_dir.display());
    println!("Listening on http://{}:{port}", config.base_domain);
    println!("Try http://test-site.{}:{port}/", config.base_domain);
    println!("{}", config.max_contexts);

    let state = AppState::new(config);
    match serve(listener, state, shutdown_signal()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("server error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Resolves on the first SIGTERM or SIGINT.
async fn shutdown_signal() {
    let interrupt = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            eprintln!("cannot listen for SIGINT: {e}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                eprintln!("cannot listen for SIGTERM: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
    println!("Shutting down");
}
