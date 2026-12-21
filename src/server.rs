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
use crate::settings::save_config;
use crate::telemetry::track_site_click;
use crate::uptime::UptimeState;
use axum::{
    Router,
    extract::{Request, State},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use subtle::ConstantTimeEq;
use tokio::{signal, sync::broadcast};
use tokio_util::sync::CancellationToken;
use topcoat::router::tower::TowerService;
use tracing::info;

async fn settings_auth(
    State(state): State<Arc<UptimeState>>,
    request: Request,
    next: Next,
) -> Response {
    let token = crate::settings::settings_token(&state.config_file_path);
    let provided = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let allowed = token
        .as_deref()
        .zip(provided)
        .is_some_and(|(token, value)| bool::from(token.as_bytes().ct_eq(value.as_bytes())));
    if allowed {
        next.run(request).await
    } else {
        (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({"error":"Unauthorized"})),
        )
            .into_response()
    }
}

async fn refresh_nebula_inventory(
    axum::Extension(refresh): axum::Extension<Option<tokio::sync::mpsc::Sender<()>>>,
) -> Response {
    let Some(refresh) = refresh else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error":"Nebula inventory is not enabled"})),
        )
            .into_response();
    };
    match refresh.try_send(()) {
        Ok(()) | Err(tokio::sync::mpsc::error::TrySendError::Full(())) => {
            axum::http::StatusCode::ACCEPTED.into_response()
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error":"Nebula inventory worker is unavailable"})),
        )
            .into_response(),
    }
}

async fn inventory_status(
    axum::Extension(inventory): axum::Extension<Option<Arc<crate::nebula::Inventory>>>,
) -> Response {
    axum::Json(inventory.map_or_else(
        || serde_json::json!({"enabled":false}),
        |i| {
            let mut value = i.status();
            value["enabled"] = true.into();
            value
        },
    ))
    .into_response()
}

async fn visibility_preview(
    State(state): State<Arc<UptimeState>>,
    axum::Extension(inventory): axum::Extension<Option<Arc<crate::nebula::Inventory>>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let Some(inventory) = inventory else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "Inventory disabled",
        )
            .into_response();
    };
    let host = match inventory.host(&id) {
        Ok(Some(host)) => host,
        Ok(None) => return (axum::http::StatusCode::NOT_FOUND, "Host not found").into_response(),
        Err(error) => return (axum::http::StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
    };
    let Ok(config) = state.config.read() else {
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let resolution = if host.is_blocked {
        crate::nebula::Resolution::Unknown
    } else {
        crate::nebula::Resolution::Host(host.clone())
    };
    let visible = crate::nebula::visible_sites(&resolution, &config.sites);
    let services: Vec<_> = config.sites.iter().map(|site| {
        let matching: Vec<_> = site.access_groups.iter().filter(|group| !group.is_empty() && host.tags.iter().any(|tag| tag.strip_prefix("iron:") == Some(group.as_str()))).collect();
        let reason = if host.is_blocked { "blocked host is treated as unrecognized" } else if host.tags.iter().any(|tag| tag == "iron:all") { "host has iron:all" } else if site.access_groups.is_empty() { "service has no access groups" } else if !matching.is_empty() { "host tag matches access group" } else { "no matching access group" };
        serde_json::json!({"id":site.id,"name":site.name,"visible":visible.iter().any(|s| s.id == site.id),"reason":reason,"matching_groups":matching})
    }).collect();
    axum::Json(serde_json::json!({"host_id":host.id,"blocked":host.is_blocked,"tags":host.tags,"services":services})).into_response()
}

async fn service_status(
    State(state): State<Arc<UptimeState>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if !state
        .config
        .read()
        .is_ok_and(|c| c.sites.iter().any(|s| s.id == id))
    {
        return axum::http::StatusCode::NOT_FOUND.into_response();
    }
    match crate::uptime::snapshot_current_histories(&state)
        .into_iter()
        .find(|s| s.site_id == id)
    {
        Some(status) => axum::Json(status).into_response(),
        None => axum::Json(serde_json::json!({"site_id":id,"status":"not_monitored","history":[]}))
            .into_response(),
    }
}

async fn check_service(
    State(state): State<Arc<UptimeState>>,
    axum::Extension(requests): axum::Extension<Arc<crate::uptime::ManualChecks>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    if !requests.running.load(std::sync::atomic::Ordering::Acquire) {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "Monitoring worker unavailable",
        )
            .into_response();
    }
    let Ok(config) = state.config.read() else {
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Some(site) = config.sites.iter().find(|site| site.id == id) else {
        return (axum::http::StatusCode::NOT_FOUND, "Service not found").into_response();
    };
    if site.disabled || site.launcher_only {
        return (
            axum::http::StatusCode::CONFLICT,
            "Service is disabled or launcher-only",
        )
            .into_response();
    }
    let Ok(active) = requests.active.lock() else {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let Ok(mut pending) = requests.pending.lock() else {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if state.shutdown_token.is_cancelled()
        || !requests.running.load(std::sync::atomic::Ordering::Acquire)
    {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if !active.contains(&id) {
        pending.insert(id);
    }
    axum::http::StatusCode::ACCEPTED.into_response()
}

async fn topcoat_peer(mut request: Request, next: Next) -> Response {
    if let Some(axum::extract::ConnectInfo(peer)) = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .copied()
    {
        request
            .extensions_mut()
            .insert(topcoat::router::RemoteAddr(peer));
    }
    next.run(request).await
}

/// Run the web server on the specified port with graceful shutdown capabilities.
///
/// This function initializes the web server, sets up routes, configures static file serving,
/// and starts listening on the specified port. It handles configuration loading through
/// the `ConfigWatcher` which monitors the config file for changes.
///
/// The server serves the following endpoints:
/// - / - Main dashboard page
/// - /api/v1/config - Settings API endpoint for updating configuration
/// - /api/v1/uptime - Server-Sent Events endpoint for real-time uptime updates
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
#[allow(clippy::too_many_lines)]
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

    if config_rwlock
        .read()
        .is_ok_and(|config| config.settings_token.is_some())
    {
        tracing::warn!(
            "settings_token in the main configuration is no longer used; move it to the settings token file"
        );
    }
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
    let nebula = match std::env::var("IRON_NEBULA_API_TOKEN") {
        Ok(token) if !token.is_empty() => {
            let network = std::env::var("IRON_NEBULA_NETWORK_ID")
                .ok()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    crate::error::IronShieldError::Generic(
                        "IRON_NEBULA_NETWORK_ID is required".into(),
                    )
                })?;
            let bind = std::env::var("IRON_NEBULA_BIND_IP")
                .ok()
                .map(|value| {
                    value.parse::<std::net::IpAddr>().map_err(|_| {
                        crate::error::IronShieldError::Generic(
                            "IRON_NEBULA_BIND_IP must be an IP address".into(),
                        )
                    })
                })
                .transpose()?;
            if bind.is_some_and(|bind| bind.is_unspecified() || bind.is_loopback()) {
                return Err(crate::error::IronShieldError::Generic(
                    "Nebula requires a nonempty token and a specific non-loopback bind IP".into(),
                ));
            }
            Some((network, token, bind))
        }
        Ok(_) => {
            return Err(crate::error::IronShieldError::Generic(
                "IRON_NEBULA_API_TOKEN must not be empty".into(),
            ));
        }
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => {
            return Err(crate::error::IronShieldError::Generic(
                "IRON_NEBULA_API_TOKEN is invalid".into(),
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
    let (refresh_sender, refresh_receiver) = tokio::sync::mpsc::channel(1);
    let refresh_sender = nebula.as_ref().map(|_| refresh_sender);
    let checks = Arc::new(crate::uptime::ManualChecks::default());

    let icon_routes = Router::new()
        .route("/icons/{site_id}", get(icon))
        .with_state(Arc::new(IconState::new(Arc::clone(&uptime_state.config))));

    let usage = tokio::task::spawn_blocking(crate::telemetry::usage_telemetry_from_env)
        .await
        .unwrap_or_default();
    let app = Router::new()
        .route(
            "/llms.txt",
            get(|| async {
                (
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "text/plain; charset=utf-8",
                    )],
                    include_str!("../docs/api/llms.txt"),
                )
            }),
        )
        .route(
            "/api/v1/docs",
            get(|| async {
                (
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "text/plain; charset=utf-8",
                    )],
                    include_str!("../docs/api/guide.md"),
                )
            }),
        )
        .route(
            "/api/v1/openapi.json",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    include_str!("../docs/api/openapi.json"),
                )
            }),
        )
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
            "/static/bytebeaver-wordmark.svg",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "image/svg+xml")],
                    include_str!("../frontend/src/bytebeaver-wordmark.svg"),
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
        .route(
            "/api/v1/services",
            get(crate::api::list_services)
                .post(crate::api::create_service)
                .route_layer(middleware::from_fn_with_state(
                    Arc::clone(&uptime_state),
                    settings_auth,
                )),
        )
        .route(
            "/api/v1/services/{id}",
            get(crate::api::get_service)
                .patch(crate::api::patch_service)
                .delete(crate::api::delete_service)
                .route_layer(middleware::from_fn_with_state(
                    Arc::clone(&uptime_state),
                    settings_auth,
                )),
        )
        .route(
            "/api/v1/settings",
            get(crate::api::get_settings)
                .patch(crate::api::patch_settings)
                .route_layer(middleware::from_fn_with_state(
                    Arc::clone(&uptime_state),
                    settings_auth,
                )),
        )
        .route(
            "/api/v1/nebula/inventory/refresh",
            post(refresh_nebula_inventory).route_layer(middleware::from_fn_with_state(
                Arc::clone(&uptime_state),
                settings_auth,
            )),
        )
        .route(
            "/api/v1/config",
            post(save_config).route_layer(middleware::from_fn_with_state(
                Arc::clone(&uptime_state),
                settings_auth,
            )),
        )
        .route("/api/v1/telemetry/click", post(track_site_click))
        .route("/health", get(|| async { axum::http::StatusCode::OK }))
        .route("/ready", get(|| async { axum::http::StatusCode::OK }))
        .route(
            "/api/v1/nebula/inventory",
            get(inventory_status).route_layer(middleware::from_fn_with_state(
                Arc::clone(&uptime_state),
                settings_auth,
            )),
        )
        .route(
            "/api/v1/nebula/hosts/{id}/visibility",
            get(visibility_preview).route_layer(middleware::from_fn_with_state(
                Arc::clone(&uptime_state),
                settings_auth,
            )),
        )
        .route(
            "/api/v1/services/{id}/status",
            get(service_status).route_layer(middleware::from_fn_with_state(
                Arc::clone(&uptime_state),
                settings_auth,
            )),
        )
        .route(
            "/api/v1/services/{id}/check",
            post(check_service).route_layer(middleware::from_fn_with_state(
                Arc::clone(&uptime_state),
                settings_auth,
            )),
        )
        .route(
            "/api/v1/validate/config",
            post(crate::api::validate_config).route_layer(middleware::from_fn_with_state(
                Arc::clone(&uptime_state),
                settings_auth,
            )),
        )
        .route(
            "/api/v1/validate/services",
            post(crate::api::validate_create).route_layer(middleware::from_fn_with_state(
                Arc::clone(&uptime_state),
                settings_auth,
            )),
        )
        .route(
            "/api/v1/validate/services/{id}",
            post(crate::api::validate_update).route_layer(middleware::from_fn_with_state(
                Arc::clone(&uptime_state),
                settings_auth,
            )),
        )
        .layer(axum::Extension(usage.clone()))
        .layer(axum::Extension(refresh_sender))
        .layer(axum::Extension(Arc::clone(&checks)))
        .route("/api/v1/uptime", get(crate::uptime::filtered_uptime_stream))
        .fallback_service(TowerService::new(crate::index::dashboard_with_inventory(
            Arc::clone(&uptime_state),
            nebula.as_ref().map(|_| Arc::clone(&inventory)),
        )))
        .with_state(uptime_state.clone())
        .merge(icon_routes)
        .layer(axum::Extension(
            nebula.as_ref().map(|_| Arc::clone(&inventory)),
        ))
        .layer(middleware::from_fn(topcoat_peer));

    tracing::debug!("Routes configured");

    let addr = std::net::SocketAddr::new(
        nebula.as_ref().map_or(
            std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            |(_, _, ip)| ip.unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)),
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
            refresh_receiver,
        )
    });
    let metrics = crate::telemetry::start_uptime_metrics(&uptime_state);
    let monitor = crate::uptime::start_monitoring_with_requests(&uptime_state, checks);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn mocked_defined_networking_covers_inventory_refresh_and_previews() {
        use axum::{
            extract::Query,
            http::{HeaderMap, StatusCode},
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::Duration;

        let failures = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let mock = Router::new().route(
            "/v2/hosts",
            get({
                let failures = Arc::clone(&failures);
                let calls = Arc::clone(&calls);
                move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
                    let failures = Arc::clone(&failures);
                    let calls = Arc::clone(&calls);
                    async move {
                        assert_eq!(
                            headers.get("authorization").unwrap(),
                            "Bearer mock-read-token"
                        );
                        assert_eq!(
                            query.get("filter.networkID").map(String::as_str),
                            Some("network-test")
                        );
                        assert_eq!(query.get("pageSize").map(String::as_str), Some("500"));
                        calls.fetch_add(1, Ordering::SeqCst);
                        if failures.load(Ordering::SeqCst) {
                            (StatusCode::SERVICE_UNAVAILABLE, "upstream private details")
                        } else {
                            (
                                StatusCode::OK,
                                include_str!("../tests/fixtures/nebula-hosts.json"),
                            )
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_url = format!("http://{}/v2/hosts", listener.local_addr().unwrap());
        let mock_server = tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });

        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("settings-token"), "management-token").unwrap();
        let config = crate::config::Config { sites: vec![serde_json::from_value(serde_json::json!({"id":"family-service", "name":"Family", "url":"https://example.com", "tags":[], "access_groups":["family"]})).unwrap()], ..Default::default() };
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(config)),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: directory.path().join("config.json5"),
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(1).0,
            shutdown_token: CancellationToken::new(),
        });
        let inventory = Arc::new(crate::nebula::Inventory::new(Duration::from_secs(2)));
        let (sender, receiver) = tokio::sync::mpsc::channel(1);
        let shutdown = CancellationToken::new();
        let worker = crate::nebula::start_with_api(
            Arc::clone(&inventory),
            "mock-read-token".into(),
            "network-test".into(),
            Duration::from_secs(300),
            shutdown.clone(),
            receiver,
            mock_url,
        );
        let app = Router::new()
            .route("/api/v1/nebula/inventory", get(inventory_status))
            .route(
                "/api/v1/nebula/inventory/refresh",
                post(refresh_nebula_inventory),
            )
            .route(
                "/api/v1/nebula/hosts/{id}/visibility",
                get(visibility_preview),
            )
            .route_layer(middleware::from_fn_with_state(
                Arc::clone(&state),
                settings_auth,
            ))
            .layer(axum::Extension(Some(sender)))
            .layer(axum::Extension(Some(Arc::clone(&inventory))))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let inventory_url = format!("{base}/api/v1/nebula/inventory");
        let refresh_url = format!("{inventory_url}/refresh");
        let wait_for_outcome = |outcome: &'static str| {
            let client = &client;
            let inventory_url = &inventory_url;
            async move {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let status = client
                            .get(inventory_url)
                            .bearer_auth("management-token")
                            .send()
                            .await
                            .unwrap()
                            .json::<serde_json::Value>()
                            .await
                            .unwrap();
                        if status["last_outcome"] == outcome && status["running"] == false {
                            break status;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap()
            }
        };
        let status = wait_for_outcome("success").await;
        assert_eq!(status["enabled"], true);
        assert_eq!(status["fresh"], true);
        assert!(status["last_success"].is_number());
        assert_eq!(
            client.post(&refresh_url).send().await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        for (host, blocked, visible) in [
            ("family", false, true),
            ("admin", false, false),
            ("blocked", true, true),
        ] {
            let response = client
                .get(format!("{base}/api/v1/nebula/hosts/{host}/visibility"))
                .bearer_auth("management-token")
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let preview: serde_json::Value = response.json().await.unwrap();
            assert_eq!(preview["blocked"], blocked);
            assert_eq!(preview["services"][0]["visible"], visible);
        }
        assert_eq!(
            client
                .get(format!("{base}/api/v1/nebula/hosts/missing/visibility"))
                .bearer_auth("management-token")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert!(matches!(
            inventory.resolve_peer("100.64.0.1:1234".parse().unwrap()),
            crate::nebula::Resolution::Host(_)
        ));
        assert_eq!(
            inventory.resolve_peer("100.64.0.5:1234".parse().unwrap()),
            crate::nebula::Resolution::Unknown
        );

        failures.store(true, Ordering::SeqCst);
        assert_eq!(
            client
                .post(&refresh_url)
                .bearer_auth("management-token")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let failed = wait_for_outcome("failure").await;
        assert_eq!(failed["fresh"], true);
        assert_eq!(failed["last_success"], status["last_success"]);
        assert_eq!(failed["last_error"], "inventory request rejected");
        assert!(inventory.host("family").unwrap().is_some());
        tokio::time::timeout(Duration::from_secs(4), async {
            while inventory.status()["fresh"] == true {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            client
                .get(format!("{base}/api/v1/nebula/hosts/family/visibility"))
                .bearer_auth("management-token")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            inventory.resolve_peer("100.64.0.1:1234".parse().unwrap()),
            crate::nebula::Resolution::Stale
        );

        failures.store(false, Ordering::SeqCst);
        assert_eq!(
            client
                .post(&refresh_url)
                .bearer_auth("management-token")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::ACCEPTED
        );
        let recovered = wait_for_outcome("success").await;
        assert_eq!(recovered["fresh"], true);
        assert_eq!(recovered["last_error"], serde_json::Value::Null);
        assert!(calls.load(Ordering::SeqCst) >= 3);
        shutdown.cancel();
        worker.await.unwrap();
        server.abort();
        mock_server.abort();
    }

    #[tokio::test]
    async fn manual_check_requests_coalesce_and_reject_when_worker_stops() {
        use std::sync::atomic::Ordering;
        let config = crate::config::Config { sites: vec![serde_json::from_value(serde_json::json!({"id":"service","name":"Service","url":"https://example.com","tags":[]})).unwrap()], ..Default::default() };
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(config)),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: PathBuf::new(),
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(1).0,
            shutdown_token: CancellationToken::new(),
        });
        let requests = Arc::new(crate::uptime::ManualChecks::default());
        requests.running.store(true, Ordering::Release);
        for _ in 0..2 {
            let response = check_service(
                State(Arc::clone(&state)),
                axum::Extension(Arc::clone(&requests)),
                axum::extract::Path("service".into()),
            )
            .await;
            assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
        }
        assert_eq!(requests.pending.lock().unwrap().len(), 1);
        requests.pending.lock().unwrap().clear();
        requests.active.lock().unwrap().insert("service".into());
        let response = check_service(
            State(Arc::clone(&state)),
            axum::Extension(Arc::clone(&requests)),
            axum::extract::Path("service".into()),
        )
        .await;
        assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
        assert!(requests.pending.lock().unwrap().is_empty());
        requests.running.store(false, Ordering::Release);
        let response = check_service(
            State(state),
            axum::Extension(requests),
            axum::extract::Path("service".into()),
        )
        .await;
        assert_eq!(
            response.status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn manual_check_requests_coalesce_concurrently_and_shutdown_clears_queue() {
        use std::sync::atomic::Ordering;
        let config = crate::config::Config { sites: vec![serde_json::from_value(serde_json::json!({"id":"service","name":"Service","url":"https://example.com","tags":[]})).unwrap()], ..Default::default() };
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(config)),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: PathBuf::new(),
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(1).0,
            shutdown_token: CancellationToken::new(),
        });
        let requests = Arc::new(crate::uptime::ManualChecks::default());
        requests.running.store(true, Ordering::Release);
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..32 {
            let state = state.clone();
            let requests = requests.clone();
            tasks.spawn(async move {
                check_service(
                    State(state),
                    axum::Extension(requests),
                    axum::extract::Path("service".into()),
                )
                .await
                .status()
            });
        }
        while let Some(result) = tasks.join_next().await {
            assert_eq!(result.unwrap(), axum::http::StatusCode::ACCEPTED);
        }
        assert_eq!(requests.pending.lock().unwrap().len(), 1);
        let worker = crate::uptime::start_monitoring_with_requests(&state, requests.clone());
        state.shutdown_token.cancel();
        worker.await.unwrap();
        assert!(requests.pending.lock().unwrap().is_empty());
        assert!(requests.active.lock().unwrap().is_empty());
        assert!(!requests.running.load(Ordering::Acquire));
        assert_eq!(
            check_service(
                State(state),
                axum::Extension(requests),
                axum::extract::Path("service".into())
            )
            .await
            .status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn preview_uses_current_visibility_policy_for_blocked_and_known_hosts() {
        use http_body_util::BodyExt;
        let config = crate::config::Config { sites: vec![serde_json::from_value(serde_json::json!({"id":"private","name":"Private","url":"https://example.com","tags":[],"access_groups":["admin"]})).unwrap()], ..Default::default() };
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(config)),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: PathBuf::new(),
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(1).0,
            shutdown_token: CancellationToken::new(),
        });
        let inventory = Arc::new(crate::nebula::Inventory::new(
            std::time::Duration::from_secs(60),
        ));
        let host = crate::nebula::Host {
            id: "host".into(),
            name: "Host".into(),
            network_id: "n".into(),
            ip_addresses: vec![],
            tags: vec!["iron:family".into()],
            is_blocked: false,
        };
        inventory.replace(vec![host.clone()]).unwrap();
        let response = visibility_preview(
            State(Arc::clone(&state)),
            axum::Extension(Some(Arc::clone(&inventory))),
            axum::extract::Path("host".into()),
        )
        .await;
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["services"][0]["visible"], false);
        inventory
            .replace(vec![crate::nebula::Host {
                is_blocked: true,
                ..host
            }])
            .unwrap();
        let response = visibility_preview(
            State(state),
            axum::Extension(Some(inventory)),
            axum::extract::Path("host".into()),
        )
        .await;
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["blocked"], true);
        assert_eq!(value["services"][0]["visible"], true);
    }

    #[tokio::test]
    async fn inventory_refresh_requires_auth_and_coalesces_requests() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("settings-token"), "secret").unwrap();
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(crate::config::Config::default())),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: directory.path().join("config.json5"),
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(1).0,
            shutdown_token: CancellationToken::new(),
        });
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let app = Router::new()
            .route(
                "/api/nebula/inventory/refresh",
                post(refresh_nebula_inventory),
            )
            .route_layer(middleware::from_fn_with_state(state, settings_auth))
            .layer(axum::Extension(Some(sender)));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/api/nebula/inventory/refresh",
            listener.local_addr().unwrap()
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        assert_eq!(
            client.post(&url).send().await.unwrap().status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        assert!(receiver.try_recv().is_err());
        for _ in 0..2 {
            assert_eq!(
                client
                    .post(&url)
                    .bearer_auth("secret")
                    .send()
                    .await
                    .unwrap()
                    .status(),
                axum::http::StatusCode::ACCEPTED
            );
        }
        assert_eq!(receiver.try_recv(), Ok(()));
        assert!(receiver.try_recv().is_err());
        drop(receiver);
        assert_eq!(
            client
                .post(&url)
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
        server.abort();
    }

    #[tokio::test]
    async fn settings_auth_follows_token_changes() {
        let directory = tempfile::tempdir().unwrap();
        let token_path = directory.path().join("settings-token");
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(crate::config::Config::default())),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: directory.path().join("config.json5"),
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(1).0,
            shutdown_token: CancellationToken::new(),
        });
        let app = Router::new()
            .route("/api/config", post(|| async { "ok" }))
            .route_layer(middleware::from_fn_with_state(
                Arc::clone(&state),
                settings_auth,
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/config", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        assert_eq!(
            client.post(&url).send().await.unwrap().status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        std::fs::write(&token_path, "first\n").unwrap();
        assert_eq!(
            client
                .post(&url)
                .bearer_auth("wrong")
                .send()
                .await
                .unwrap()
                .status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            client
                .post(&url)
                .bearer_auth("first")
                .send()
                .await
                .unwrap()
                .status(),
            axum::http::StatusCode::OK
        );
        std::fs::write(&token_path, "second").unwrap();
        assert_eq!(
            client
                .post(&url)
                .bearer_auth("first")
                .send()
                .await
                .unwrap()
                .status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            client
                .post(&url)
                .bearer_auth("second")
                .send()
                .await
                .unwrap()
                .status(),
            axum::http::StatusCode::OK
        );
        std::fs::write(&token_path, "  \n").unwrap();
        assert_eq!(
            client
                .post(&url)
                .bearer_auth("second")
                .send()
                .await
                .unwrap()
                .status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        std::fs::remove_file(&token_path).unwrap();
        assert_eq!(
            client
                .post(&url)
                .bearer_auth("second")
                .send()
                .await
                .unwrap()
                .status(),
            axum::http::StatusCode::UNAUTHORIZED
        );
        server.abort();
    }
}
