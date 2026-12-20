//! Server module for the Iron Shield dashboard application
//!
//! This module contains the main server functionality for the Iron Shield application.
//! It handles setting up and running the web server, configuring routes, serving static files,
//! and managing graceful shutdowns.
//!
//! The server uses Axum as the web framework and provides endpoints for:
//! - Main dashboard page
//! - Configuration API
//! - Uptime monitoring stream
//! - Static file serving

use crate::config::{CONFIG_FILE, ConfigWatcher};
use crate::error::Result;
use crate::icons::{IconState, icon};
use crate::index::dashboard;
use crate::settings::save_config;
use crate::telemetry::track_site_click;
use crate::uptime::{UptimeState, start_monitoring, uptime_stream};
use axum::{
    Router,
    routing::{get, post},
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use tokio::{signal, sync::broadcast};
use tokio_util::sync::CancellationToken;
use topcoat::router::tower::TowerService;
use tracing::info;

/// Run the web server on the specified port with graceful shutdown capabilities.
///
/// This function initializes the web server, sets up routes, configures static file serving,
/// and starts listening on the specified port. It handles configuration loading through
/// the `ConfigWatcher` which monitors the config file for changes.
///
/// The server serves the following endpoints:
/// - / - Main dashboard page
/// - /api/config - Settings API endpoint for updating configuration
/// - /uptime - Server-Sent Events endpoint for real-time uptime updates
/// - /static/\* - Static file serving for CSS, JS, and assets
///
/// # Arguments
///
/// * `port` - The TCP port number on which to bind the server
/// * `config_file_path_option` - Optional path to the configuration file
///   (uses default path if None is provided)
/// * `cancel_token` - A cancellation token for graceful shutdown signals
///
/// # Returns
///
/// Returns `Ok(())` when the server shuts down gracefully, or an `IronShieldError` if an error occurs
/// during startup, runtime, or shutdown.
///
/// # Errors
///
/// This function returns an error if:
/// - The configuration file cannot be loaded or watched
/// - The server cannot bind to the specified address
/// - The server encounters an error during serving
///
/// # Examples
///
/// ```
/// # use tokio_util::sync::CancellationToken;
/// # async fn example() -> Result<(), iron_shield::error::IronShieldError> {
/// use std::path::PathBuf;
///
/// let cancel_token = CancellationToken::new();
/// let config_path = Some(PathBuf::from("config.json5"));
///
/// iron_shield::server::run(3000, config_path, cancel_token).await?;
/// # Ok(())
/// # }
/// ```
pub async fn run(
    port: u16,
    config_file_path_option: Option<PathBuf>,
    cancel_token: CancellationToken,
) -> Result<()> {
    tracing::info!("Initializing server");

    // Determine the config file path to use
    let config_path =
        config_file_path_option.unwrap_or_else(|| std::path::Path::new(CONFIG_FILE).to_path_buf());

    // Create the config watcher which handles loading and watching the config file
    let config_watcher = ConfigWatcher::new(&config_path)?;
    let config_rwlock = config_watcher.get_config(); // Get the Arc<RwLock<Config>>

    info!("Configuration loaded and watcher initialized successfully");

    // Create uptime state with the config from ConfigWatcher
    let history_map = Arc::new(RwLock::new(HashMap::new()));
    let (shutdown_tx, _) = broadcast::channel(16);
    let (updates, _) = broadcast::channel(32);

    let uptime_state = Arc::new(UptimeState {
        config: config_rwlock,
        history: history_map,
        latest_results: std::sync::RwLock::new(std::collections::HashMap::new()),
        config_file_path: config_path.clone(), // Clone for UptimeState
        shutdown_events: shutdown_tx.clone(),
        updates,
        shutdown_token: cancel_token.clone(),
    });

    // Inventory is opt-in. Direct identity requires an explicit Nebula interface address.
    let nebula = match std::env::var("IRON_NEBULA_NETWORK_ID") {
        Ok(network) if !network.is_empty() => {
            let token = std::env::var("IRON_NEBULA_API_TOKEN").map_err(|_| {
                crate::error::IronShieldError::Generic("IRON_NEBULA_API_TOKEN is required".into())
            })?;
            let bind = std::env::var("IRON_NEBULA_BIND_IP")
                .map_err(|_| {
                    crate::error::IronShieldError::Generic("IRON_NEBULA_BIND_IP is required".into())
                })?
                .parse::<std::net::IpAddr>()
                .map_err(|_| {
                    crate::error::IronShieldError::Generic(
                        "IRON_NEBULA_BIND_IP must be an IP address".into(),
                    )
                })?;
            if bind.is_unspecified() || bind.is_loopback() || token.is_empty() {
                return Err(crate::error::IronShieldError::Generic(
                    "Nebula requires a nonempty token and a specific non-loopback bind IP".into(),
                ));
            }
            Some((network, token, bind))
        }
        Ok(_) => {
            return Err(crate::error::IronShieldError::Generic(
                "IRON_NEBULA_NETWORK_ID must not be empty".into(),
            ));
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => {
            return Err(crate::error::IronShieldError::Generic(
                "IRON_NEBULA_NETWORK_ID is invalid".into(),
            ));
        }
    };
    let freshness = match std::env::var("IRON_NEBULA_FRESHNESS_SECS") {
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                crate::error::IronShieldError::Generic(
                    "IRON_NEBULA_FRESHNESS_SECS must be a positive integer".into(),
                )
            })?,
        Err(std::env::VarError::NotPresent) => 900,
        Err(_) => {
            return Err(crate::error::IronShieldError::Generic(
                "IRON_NEBULA_FRESHNESS_SECS is invalid".into(),
            ));
        }
    };
    let inventory = Arc::new(crate::nebula::Inventory::new(
        std::time::Duration::from_secs(freshness),
    ));

    let icon_routes = Router::new()
        .route("/icons/{site_id}", get(icon))
        .with_state(Arc::new(IconState::new(Arc::clone(&uptime_state.config))));

    let usage = tokio::task::spawn_blocking(crate::telemetry::usage_telemetry_from_env)
        .await
        .unwrap_or_default();
    let app = Router::new()
        .route(
            "/static/topcoat.js",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/javascript")],
                    include_str!(env!("TOPCOAT_SCRIPT")),
                )
            }),
        )
        .route(
            "/favicon.svg",
            get(|| async {
                (
                    [
                        (axum::http::header::CONTENT_TYPE, "image/svg+xml"),
                        (axum::http::header::CACHE_CONTROL, "public, max-age=86400"),
                    ],
                    include_str!("../frontend/src/favicon.svg"),
                )
            }),
        )
        .route(
            "/static/favicon.svg",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "image/svg+xml")],
                    include_str!("../frontend/src/favicon.svg"),
                )
            }),
        )
        .route(
            "/static/main.css",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/css")],
                    concat!(
                        include_str!("../frontend/src/styles/base.css"),
                        include_str!("../frontend/src/styles/sites.css")
                    ),
                )
            }),
        )
        .route("/api/config", post(save_config))
        .route("/api/telemetry/click", post(track_site_click))
        .layer(axum::Extension(usage.clone()))
        .route("/uptime", get(uptime_stream))
        .fallback_service(TowerService::new(dashboard(Arc::clone(&uptime_state))))
        .with_state(uptime_state.clone())
        .merge(icon_routes)
        .layer(axum::Extension(Arc::clone(&inventory)));

    tracing::debug!("Routes configured");

    let addr = std::net::SocketAddr::new(
        nebula.as_ref().map_or(
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            |(_, _, ip)| *ip,
        ),
        port,
    )
    .to_string();
    let address = addr.parse::<std::net::SocketAddr>().map_err(|e| {
        crate::error::IronShieldError::Generic(format!("Failed to parse address: {e}"))
    })?;
    tracing::info!("Binding server to address: {address}");

    tracing::info!("Site launched on: http://{addr}");

    // Spawn the shutdown signal handler
    tokio::spawn(shutdown_signal(cancel_token.clone(), shutdown_tx.clone()));

    let listener = tokio::net::TcpListener::bind(address).await.map_err(|e| {
        crate::error::IronShieldError::Generic(format!("Failed to bind to address: {e}"))
    })?;
    let inventory_worker = nebula.map(|(network, token, _)| {
        crate::nebula::start(
            inventory,
            token,
            network,
            std::time::Duration::from_secs(300),
            cancel_token.clone(),
        )
    });
    let metrics = crate::telemetry::start_uptime_metrics(&uptime_state);
    let monitor = start_monitoring(&uptime_state);
    let shutdown = cancel_token.clone();
    let result = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        cancel_token.cancelled().await;
    })
    .await;
    shutdown.cancel();
    let _ = monitor.await;
    let _ = metrics.await;
    if let Some(worker) = inventory_worker {
        let _ = worker.await;
    }
    if let Some(provider) = usage.0 {
        let _ = tokio::task::spawn_blocking(move || provider.shutdown()).await;
    }
    if let Err(e) = result {
        return Err(crate::error::IronShieldError::Generic(format!(
            "Server error: {e}"
        )));
    }

    tracing::info!("Server shutdown complete");
    Ok(())
}

/// A helper function that awaits a shutdown signal to trigger graceful shutdown.
///
/// This function listens for termination signals (Ctrl+C on all platforms, SIGTERM on Unix systems)
/// and triggers the cancellation token when a signal is received. This allows the server to
/// perform a graceful shutdown, finishing ongoing requests before terminating.
///
/// # Arguments
///
/// * `cancel_token` - The cancellation token that will be cancelled when a shutdown signal is received
///
/// # Behavior
///
/// On Unix systems, the function handles both SIGTERM and Ctrl+C (SIGINT) signals.
/// On non-Unix systems, it only handles Ctrl+C.
/// When either signal is received, the function logs the event and cancels the provided token.
///
/// # Note
///
/// This function is designed to be spawned as a separate task using `tokio::spawn`.
async fn shutdown_signal(
    cancel_token: CancellationToken,
    shutdown_events: broadcast::Sender<String>,
) {
    // Handle Ctrl+C
    let ctrl_c = async {
        if let Err(e) = signal::ctrl_c().await {
            tracing::error!("Failed to install Ctrl+C handler: {e}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut terminate_signal) => {
                terminate_signal.recv().await;
            }
            Err(e) => {
                tracing::error!("Failed to install SIGTERM handler: {e}");
                // Continue with only Ctrl+C handler if SIGTERM fails
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    tracing::info!("Received shutdown signal, starting graceful shutdown");
    if let Err(err) = shutdown_events.send("Server is shutting down for maintenance".to_string()) {
        tracing::warn!("Failed to notify clients about shutdown: {err}");
    }
    cancel_token.cancel();
}
