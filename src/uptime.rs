use crate::config::Config;
use axum::{extract::State, response::Sse};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_stream::{StreamExt, wrappers::BroadcastStream};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

/// Maximum number of historical uptime entries retained per site.
pub const MAX_HISTORY_ENTRIES: usize = 50;
/// Retain at most seven days of in-memory check history.
pub const MAX_HISTORY_AGE_SECS: u64 = 7 * 24 * 60 * 60;

/// Represents the uptime status of a monitored website
///
/// This enum is used to track the current status of a website during uptime monitoring.
/// It supports serialization and deserialization for API communication.
///
/// # Variants
///
/// * `Up` - The site is responding successfully to requests
/// * `Down` - The site is not responding or returning error status codes
/// * `Loading` - The site status is currently being checked (intermediate state)
///
/// # Examples
///
/// ```
/// use iron_shield::uptime::UptimeStatus;
///
/// let status = UptimeStatus::Up;
/// match status {
///     UptimeStatus::Up => println!("Site is up"),
///     UptimeStatus::Down => println!("Site is down"),
///     UptimeStatus::Loading => println!("Checking site status..."),
///     UptimeStatus::Disabled => println!("Monitoring paused"),
///     UptimeStatus::Unknown => println!("Awaiting first result"),
///     UptimeStatus::Stale => println!("Result is stale"),
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UptimeStatus {
    /// No completed probe is available.
    Unknown,
    /// The most recent result is older than the freshness limit.
    Stale,
    /// The site is responding successfully
    Up,
    /// The site is not responding or returning error status codes
    Down,
    /// The site status is currently being checked
    Loading,
    /// Monitoring for the site is temporarily disabled
    Disabled,
}

/// Contains the historical uptime data for a single monitored site
///
/// This struct stores current status information along with historical data for a monitored site.
/// It's designed for serialization to be sent via Server-Sent Events (SSE) to clients for real-time
/// status updates.
///
/// # Fields
///
/// * `site_id` - Persistent identifier for the site
/// * `status` - Current status of the site (Up, Down, or Loading)
/// * `timestamp` - Unix timestamp when this record was created
/// * `history` - A collection of the last `MAX_HISTORY_ENTRIES` status checks for trend analysis
/// * `uptime_percentage` - Calculated percentage of "up" time in the history (excluding Loading statuses)
/// * `max_history_entries` - Maximum number of history samples retained (mirrors `MAX_HISTORY_ENTRIES`)
///
/// # Examples
///
/// ```
/// use iron_shield::uptime::{HistoryEntry, UptimeHistory, UptimeStatus};
/// use std::collections::VecDeque;
///
/// let history = UptimeHistory {
///     site_id: "example.com".to_string(),
///     status: UptimeStatus::Up,
///     timestamp: 1234567890,
///     history: vec![
///         HistoryEntry {
///             timestamp: 1234567890,
///             failure: None,
///             status: UptimeStatus::Up,
///             response_time_ms: Some(150),
///         },
///         HistoryEntry {
///             timestamp: 1234567890,
///             failure: None,
///             status: UptimeStatus::Up,
///             response_time_ms: Some(160),
///         },
///         HistoryEntry {
///             timestamp: 1234567890,
///             failure: None,
///             status: UptimeStatus::Down,
///             response_time_ms: None,
///         },
///     ],
///     uptime_percentage: 66.67,
///     response_time_ms: Some(180),
///     max_history_entries: iron_shield::uptime::MAX_HISTORY_ENTRIES,
/// };
///
/// println!("Site {} has {}% uptime", history.site_id, history.uptime_percentage);
/// ```
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProbeFailure {
    Timeout,
    Connection,
    HttpStatus,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HistoryEntry {
    /// Unix timestamp when the check completed (or the state changed).
    pub timestamp: u64,
    /// Bounded failure category, when the check failed.
    pub failure: Option<ProbeFailure>,
    /// Recorded status for this check
    pub status: UptimeStatus,
    /// Optional response time in milliseconds (only present for completed checks)
    pub response_time_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UptimeHistory {
    /// Persistent identifier for the site
    pub site_id: String,
    /// Current status of the site (Up, Down, or Loading)
    pub status: UptimeStatus,
    /// Unix timestamp when this record was created
    pub timestamp: u64,
    /// A collection of the last `MAX_HISTORY_ENTRIES` status checks for trend analysis
    pub history: Vec<HistoryEntry>, // Last MAX_HISTORY_ENTRIES status checks
    /// Calculated percentage of "up" time in the history (excluding Loading statuses)
    pub uptime_percentage: f64, // Percentage of "up" time in the history
    /// The response time (in milliseconds) for the latest check, if available
    pub response_time_ms: Option<u64>,
    /// Maximum number of history entries retained for this site
    pub max_history_entries: usize,
}

/// Result of a single uptime probe with the measured response time.
#[derive(Debug, Clone, Copy)]
struct SiteCheckResult {
    failure: Option<ProbeFailure>,
    status: UptimeStatus,
    response_time_ms: Option<u64>,
    http_status: Option<u16>,
}

/// Shared state for the uptime monitoring service with historical data
///
/// This struct contains the shared state used by the uptime monitoring service. It provides
/// thread-safe access to configuration and historical uptime data for all monitored sites.
///
/// # Fields
///
/// * `config` - Thread-safe access to the application configuration
/// * `history` - Thread-safe map of site histories (`site_id` -> `VecDeque` of `UptimeStatus`)
/// * `config_file_path` - Path to the configuration file for reloading purposes
///
/// # Examples
///
/// ```
/// use iron_shield::uptime::UptimeState;
/// use iron_shield::config::Config;
/// use std::collections::HashMap;
/// use std::sync::{Arc, RwLock};
/// use std::path::PathBuf;
/// use tokio::sync::broadcast;
/// use tokio_util::sync::CancellationToken;
///
/// let config = Arc::new(RwLock::new(Config {
///     settings_token: None,
///     site_name: "Test Site".to_string(),
///     opentelemetry_endpoint: None,
///     sites: vec![],
/// }));
/// let history = Arc::new(RwLock::new(HashMap::new()));
/// let (shutdown_events, _) = broadcast::channel(1);
/// let (updates, _) = broadcast::channel(32);
/// let shutdown_token = CancellationToken::new();
/// let uptime_state = UptimeState {
///     config,
///     history,
///     latest_results: RwLock::new(HashMap::new()),
///     config_file_path: PathBuf::from("config.json5"),
///     shutdown_events,
///     updates,
///     shutdown_token,
/// };
/// ```
pub struct UptimeState {
    /// Thread-safe access to the application configuration
    pub config: Arc<RwLock<Config>>,
    /// Thread-safe map of site histories (`site_id` -> `VecDeque` of `UptimeStatus`)
    pub history: Arc<RwLock<HashMap<String, VecDeque<HistoryEntry>>>>,
    /// Most recent completed result, retained separately from the history window.
    pub latest_results: RwLock<HashMap<String, HistoryEntry>>,
    /// Path to the configuration file for reloading purposes
    pub config_file_path: std::path::PathBuf,
    /// Broadcast channel used to notify connected SSE clients about shutdowns
    pub shutdown_events: tokio::sync::broadcast::Sender<String>,
    /// Bounded broadcast of monitoring updates to connected clients.
    pub updates: tokio::sync::broadcast::Sender<Vec<UptimeHistory>>,
    /// Cancellation token to gracefully stop background uptime tasks
    pub shutdown_token: CancellationToken,
}

/// Snapshot the current uptime histories for all tracked sites.
///
/// This helper clones the per-site history map so other tasks are not blocked while
/// telemetry payloads are being built.
pub fn snapshot_current_histories(state: &UptimeState) -> Vec<UptimeHistory> {
    let Ok(config_guard) = state.config.read() else {
        return Vec::new();
    };
    let mut history_guard = match state.history.write() {
        Ok(guard) => guard,
        Err(err) => {
            error!("Failed to acquire history read lock for snapshot: {err}");
            return Vec::new();
        }
    };

    let Ok(mut latest_results) = state.latest_results.write() else {
        return Vec::new();
    };
    latest_results.retain(|name, _| config_guard.sites.iter().any(|site| site.id == *name));
    history_guard.retain(|id, _| {
        config_guard
            .sites
            .iter()
            .any(|site| site.id == *id && !site.launcher_only)
    });
    history_guard
        .iter_mut()
        .map(|(site_name, history)| {
            if let Some(last) = history
                .iter()
                .rev()
                .find(|entry| matches!(entry.status, UptimeStatus::Up | UptimeStatus::Down))
            {
                latest_results.insert(site_name.clone(), last.clone());
            }
            trim_history(history, unix_now());
            let uptime_percentage = calculate_uptime_percentage(history);
            let (status, response_time_ms) = history
                .back()
                .map_or((UptimeStatus::Unknown, None), |entry| {
                    (entry.status, entry.response_time_ms)
                });
            let status = config_guard
                .sites
                .iter()
                .find(|site| site.id == *site_name)
                .map_or(status, |site| {
                    if site.disabled {
                        UptimeStatus::Disabled
                    } else if let Some(last) = latest_results.get(site_name) {
                        let limit = site
                            .monitor_interval_secs
                            .max(crate::config::MIN_MONITOR_INTERVAL_SECS)
                            .saturating_mul(2)
                            .saturating_add(10);
                        if unix_now().saturating_sub(last.timestamp) > limit {
                            UptimeStatus::Stale
                        } else {
                            last.status
                        }
                    } else {
                        UptimeStatus::Unknown
                    }
                });
            create_uptime_history(
                site_name,
                status,
                history,
                uptime_percentage,
                response_time_ms,
            )
        })
        .collect()
}

/// Start the server's monitoring service, independent of connected clients.
#[allow(clippy::too_many_lines)]
#[derive(Default)]
pub struct ManualChecks {
    pub pending: std::sync::Mutex<std::collections::HashSet<String>>,
    pub active: std::sync::Mutex<std::collections::HashSet<String>>,
    pub running: std::sync::atomic::AtomicBool,
}

struct RunningGuard(Arc<ManualChecks>);
impl Drop for RunningGuard {
    fn drop(&mut self) {
        let active = self.0.active.lock();
        let pending = self.0.pending.lock();
        self.0
            .running
            .store(false, std::sync::atomic::Ordering::Release);
        if let Ok(mut active) = active {
            active.clear();
        }
        if let Ok(mut pending) = pending {
            pending.clear();
        }
    }
}

pub fn start_monitoring(state: &Arc<UptimeState>) -> tokio::task::JoinHandle<()> {
    start_monitoring_with_requests(state, Arc::new(ManualChecks::default()))
}

#[allow(clippy::too_many_lines)]
pub fn start_monitoring_with_requests(
    state: &Arc<UptimeState>,
    requests: Arc<ManualChecks>,
) -> tokio::task::JoinHandle<()> {
    requests
        .running
        .store(true, std::sync::atomic::Ordering::Release);
    // Clone the config and history for use in the stream
    let config = state.config.clone();
    let history_map = state.history.clone();
    let client = reqwest::Client::new();

    // Create a semaphore to limit concurrent site checks
    let semaphore = Arc::new(Semaphore::new(10)); // Limit to 10 concurrent checks

    // Create a channel to send updates from the checker task
    let tx = state.updates.clone();
    let shutdown_token = state.shutdown_token.clone();
    let snapshot_state = Arc::clone(state);

    {
        if let Ok(config_guard) = config.read() {
            let sites_to_initialize = config_guard.sites.clone();
            drop(config_guard); // Release the read lock immediately

            for site in sites_to_initialize
                .iter()
                .filter(|site| !site.launcher_only)
            {
                if let Ok(mut history_guard) = history_map.write() {
                    history_guard
                        .entry(site.id.clone())
                        .or_insert_with(VecDeque::new);
                } else {
                    error!(
                        "Failed to acquire history write lock for initialization of site: {}",
                        site.name
                    );
                }
            }
        } else {
            error!("Failed to acquire config read lock for initial history setup");
        }
    }

    // Spawn a task to periodically check sites and send updates
    let shutdown_token_for_task = shutdown_token.clone();
    let guard = RunningGuard(Arc::clone(&requests));
    tokio::spawn(async move {
        let _guard = guard;
        info!("Starting uptime monitoring service");

        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        let mut last_check_times: HashMap<String, (String, Instant)> = HashMap::new();
        let mut tasks = tokio::task::JoinSet::new();
        let mut in_flight = HashMap::new();
        let mut last_visible = HashMap::new();

        loop {
            tokio::select! {
                () = shutdown_token_for_task.cancelled() => {
                    info!("Stopping uptime monitoring service due to shutdown signal");
                    break;
                }
                Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                    let id = match result {
                        Ok((id, ())) => id,
                        Err(err) => {
                            warn!("Uptime check task failed: {err}");
                            err.id()
                        }
                    };
                    if let Some(site) = in_flight.remove(&id)
                        && let Ok(mut active) = requests.active.lock() { active.remove(&site); }
                    continue;
                }
                _ = ticker.tick() => {}
            }

            let snapshot = snapshot_current_histories(&snapshot_state);
            let changed: Vec<_> = snapshot
                .into_iter()
                .filter(|item| {
                    last_visible.insert(item.site_id.clone(), (item.status, item.history.len()))
                        != Some((item.status, item.history.len()))
                })
                .collect();
            if !changed.is_empty() {
                let _ = tx.send(changed);
            }
            let now = Instant::now();
            let config_guard = match config.read() {
                Ok(guard) => guard,
                Err(e) => {
                    error!("Failed to acquire config read lock: {e}");
                    continue;
                }
            };
            let sites_snapshot = config_guard.sites.clone();

            last_check_times
                .retain(|site_name, _| sites_snapshot.iter().any(|site| site.id == *site_name));

            let disabled_updates = {
                let mut history_guard = match history_map.write() {
                    Ok(guard) => guard,
                    Err(e) => {
                        error!("Failed to acquire history write lock: {e}");
                        continue;
                    }
                };

                let mut updates = Vec::new();
                for site in &sites_snapshot {
                    if site.launcher_only {
                        last_check_times.remove(&site.id);
                        continue;
                    }
                    let site_history = history_guard
                        .entry(site.id.clone())
                        .or_insert_with(VecDeque::new);

                    if site.disabled {
                        last_check_times.remove(&site.id);
                        let last_status = site_history.back().map(|entry| entry.status);
                        if last_status != Some(UptimeStatus::Disabled) {
                            apply_final_status(site_history, UptimeStatus::Disabled, None, None);
                            let uptime_percentage = calculate_uptime_percentage(site_history);
                            updates.push(create_uptime_history(
                                &site.id,
                                UptimeStatus::Disabled,
                                site_history,
                                uptime_percentage,
                                None,
                            ));
                        }
                    }
                }
                updates
            };

            if !disabled_updates.is_empty() {
                let _ = tx.send(disabled_updates);
            }

            let mut sites_due = Vec::new();
            let (Ok(mut active), Ok(mut pending)) =
                (requests.active.lock(), requests.pending.lock())
            else {
                continue;
            };
            let requested = std::mem::take(&mut *pending);
            for site in &sites_snapshot {
                if site.launcher_only
                    || site.disabled
                    || in_flight.values().any(|name| name == &site.id)
                {
                    continue;
                }

                let interval_secs = site
                    .monitor_interval_secs
                    .max(crate::config::MIN_MONITOR_INTERVAL_SECS);
                let required_interval = Duration::from_secs(interval_secs);

                let should_check = requested.contains(&site.id)
                    || match last_check_times.get(&site.id) {
                        Some((target, last_time)) => {
                            target != site.probe_target()
                                || now.duration_since(*last_time) >= required_interval
                        }
                        None => true,
                    };

                if should_check {
                    active.insert(site.id.clone());
                    last_check_times
                        .insert(site.id.clone(), (site.probe_target().to_string(), now));
                    sites_due.push(site.clone());
                }
            }
            drop(pending);
            drop(active);
            drop(config_guard);

            if sites_due.is_empty() {
                continue;
            }

            let loading_updates = {
                let mut history_guard = match history_map.write() {
                    Ok(guard) => guard,
                    Err(e) => {
                        error!("Failed to acquire history write lock: {e}");
                        continue;
                    }
                };

                let mut updates = Vec::new();
                for site in &sites_due {
                    let site_history = history_guard
                        .entry(site.id.clone())
                        .or_insert_with(VecDeque::new);
                    site_history.push_back(HistoryEntry {
                        timestamp: unix_now(),
                        failure: None,
                        status: UptimeStatus::Loading,
                        response_time_ms: None,
                    });
                    if site_history.len() > MAX_HISTORY_ENTRIES {
                        site_history.pop_front();
                    }

                    let uptime_percentage = calculate_uptime_percentage(site_history);
                    updates.push(create_uptime_history(
                        &site.id,
                        UptimeStatus::Loading,
                        site_history,
                        uptime_percentage,
                        None,
                    ));
                }

                updates
            };

            let _ = tx.send(loading_updates);

            for site in sites_due {
                let client = client.clone();
                let url = site.probe_target().to_string();
                let tx = tx.clone();
                let history_map = history_map.clone();
                let config = config.clone();
                let site_name = site.id.clone();
                let semaphore = semaphore.clone();

                let task_name = site_name.clone();
                let task = tasks.spawn(async move {
                    let Ok(_permit) = semaphore.acquire().await else {
                        return;
                    };
                    debug!("Starting uptime check for site: {site_name}");

                    let SiteCheckResult {
                        status,
                        response_time_ms,
                        failure,
                        http_status,
                    } = check_site_status(&client, &url).await;
                    info!(site = %site_name, ?status, ?http_status, ?failure, ?response_time_ms, "Uptime probe completed");
                    {
                        let Ok(config_guard) = config.read() else { return; };
                        if !config_guard.sites.iter().any(|site| {
                            site.id == site_name && site.probe_target() == url && !site.disabled && !site.launcher_only
                        }) {
                            return;
                        }
                        let mut history_guard = match history_map.write() {
                            Ok(guard) => guard,
                            Err(e) => {
                                error!("Failed to acquire history write lock: {e}");
                                return;
                            }
                        };
                        let site_history = history_guard
                            .entry(site_name.clone())
                            .or_insert_with(VecDeque::new);
                        apply_final_status(site_history, status, response_time_ms, failure);
                    }

                    {
                        let history_guard = match history_map.read() {
                            Ok(guard) => guard,
                            Err(e) => {
                                error!("Failed to acquire history read lock: {e}");
                                return;
                            }
                        };
                        if let Some(site_history) = history_guard.get(&site_name) {
                            let latest_response_time =
                                site_history.back().and_then(|entry| entry.response_time_ms);
                            let uptime_percentage = calculate_uptime_percentage(site_history);

                            debug!(
                                "Updated uptime stats: site={site_name}, status={status:?}, percentage={uptime_percentage:.2}%"
                            );

                            let data = create_uptime_history(
                                &site_name,
                                status,
                                site_history,
                                uptime_percentage,
                                latest_response_time,
                            );

                            if let Err(err) = tx.send(vec![data]) {
                                info!(
                                    site = %site_name,
                                    error = %err,
                                    "SSE client disconnected before receiving uptime update; skipping send"
                                );
                            }
                        }
                    }
                });

                in_flight.insert(task.id(), task_name);
            }
        }
    })
}

/// Subscribe to monitoring updates, beginning with the current snapshot.
#[allow(clippy::unused_async)] // Kept async for compatibility with existing callers.
pub async fn uptime_stream(
    State(state): State<Arc<UptimeState>>,
) -> Sse<impl tokio_stream::Stream<Item = Result<axum::response::sse::Event, Infallible>>> {
    let updates = state.updates.subscribe();
    let shutdown_receiver = state.shutdown_events.subscribe();
    let snapshot = snapshot_current_histories(&state);

    info!("Client connected to uptime SSE stream");

    // Convert the receiving end of the channel into a stream
    let initial = tokio_stream::once(snapshot);
    let uptime_stream = initial
        .map(|data| ("snapshot", data))
        .chain(BroadcastStream::new(updates).map(move |item| match item {
            Ok(data) => {
                let current = snapshot_current_histories(&state);
                (
                    "delta",
                    current
                        .into_iter()
                        .filter(|entry| data.iter().any(|update| update.site_id == entry.site_id))
                        .collect(),
                )
            }
            Err(_) => ("snapshot", snapshot_current_histories(&state)),
        }))
        .map(|(kind, uptime_data)| {
            if let Ok(event) = axum::response::sse::Event::default()
                .event(kind)
                .json_data(&uptime_data)
            {
                Ok(event)
            } else {
                error!("Failed to serialize uptime data for SSE");
                Ok(axum::response::sse::Event::default().data("Error"))
            }
        });

    let maintenance_stream =
        BroadcastStream::new(shutdown_receiver).filter_map(|result| match result {
            Ok(message) => Some(Ok(axum::response::sse::Event::default()
                .event("maintenance")
                .data(message))),
            Err(e) => {
                error!("Failed to read shutdown notification for SSE: {e}");
                None
            }
        });

    let stream = uptime_stream.merge(maintenance_stream);

    Sse::new(stream)
}

/// Stream caller-specific snapshots, refreshing even when inventory changes independently of probes.
pub async fn filtered_uptime_stream(
    State(state): State<Arc<UptimeState>>,
    axum::Extension(inventory): axum::Extension<Option<Arc<crate::nebula::Inventory>>>,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
) -> Sse<impl tokio_stream::Stream<Item = Result<axum::response::sse::Event, Infallible>>> {
    let maintenance =
        BroadcastStream::new(state.shutdown_events.subscribe()).filter_map(|result| {
            result.ok().map(|message| {
                Ok(axum::response::sse::Event::default()
                    .event("maintenance")
                    .data(message))
            })
        });
    let updates = BroadcastStream::new(state.updates.subscribe()).map(|_| ());
    let ticks =
        tokio_stream::wrappers::IntervalStream::new(tokio::time::interval(Duration::from_secs(1)))
            .map(|_| ());
    let peer = peer.map(|axum::Extension(axum::extract::ConnectInfo(peer))| peer);
    let snapshots = ticks.merge(updates).map(move |()| {
        let allowed = state
            .config
            .read()
            .ok()
            .map_or_default(|config| match (&inventory, peer) {
                (Some(inventory), Some(peer)) => {
                    crate::nebula::visible_sites(&inventory.resolve_peer(peer), &config.sites)
                        .into_iter()
                        .map(|site| site.id.clone())
                        .collect::<std::collections::HashSet<_>>()
                }
                _ => config.sites.iter().map(|site| site.id.clone()).collect(),
            });
        let snapshot: Vec<_> = snapshot_current_histories(&state)
            .into_iter()
            .filter(|item| allowed.contains(&item.site_id))
            .collect();
        Ok(axum::response::sse::Event::default()
            .event("snapshot")
            .json_data(snapshot)
            .unwrap_or_else(|_| axum::response::sse::Event::default().data("Error")))
    });
    Sse::new(snapshots.merge(maintenance))
}

/// Helper function to calculate the uptime percentage based on site history
///
/// This function calculates the percentage of time a site has been up based on its history,
/// excluding `Loading` or `Disabled` statuses from the calculation to avoid artificially
/// reducing the percentage during initialization or when monitoring is paused.
///
/// # Arguments
///
/// * `site_history` - A reference to a `VecDeque` containing the history of uptime statuses
///
/// # Returns
///
/// The uptime percentage as a floating-point number between 0.0 and 100.0
///
/// # Note
///
/// The calculation excludes `Loading` statuses to provide a more accurate representation
/// of actual uptime, since Loading is an intermediate state during checks rather than
/// an indicator of site availability.
#[must_use]
pub fn calculate_uptime_percentage(site_history: &VecDeque<HistoryEntry>) -> f64 {
    let mut up_count: u32 = 0;
    let mut completed_checks: u32 = 0;

    for entry in site_history {
        match entry.status {
            UptimeStatus::Up => {
                up_count += 1;
                completed_checks += 1;
            }
            UptimeStatus::Down => {
                completed_checks += 1;
            }
            UptimeStatus::Loading
            | UptimeStatus::Disabled
            | UptimeStatus::Unknown
            | UptimeStatus::Stale => {}
        }
    }

    if completed_checks == 0 {
        0.0
    } else {
        // This cast is necessary for percentage calculation and precision loss is acceptable
        // for our use case (uptime monitoring doesn't require exact precision)
        #[allow(clippy::cast_precision_loss)]
        {
            f64::from(up_count) / f64::from(completed_checks) * 100.0
        }
    }
}

/// Helper function to create a `UptimeHistory` instance with current data
///
/// This function creates a new `UptimeHistory` struct populated with the current status,
/// timestamp, historical data, and calculated uptime percentage for a specific site.
///
/// # Arguments
///
/// * `site_name` - The unique identifier for the site
/// * `current_status` - The current uptime status to record
/// * `site_history` - The historical uptime data for this site
/// * `uptime_percentage` - The calculated uptime percentage
///
/// # Returns
///
/// A new `UptimeHistory` instance with the provided data and the current timestamp
///
pub(crate) fn create_uptime_history(
    site_name: &str,
    current_status: UptimeStatus,
    site_history: &VecDeque<HistoryEntry>,
    uptime_percentage: f64,
    response_time_ms: Option<u64>,
) -> UptimeHistory {
    UptimeHistory {
        site_id: site_name.to_string(),
        status: current_status,
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_else(|_| std::time::Duration::from_secs(0))
            .as_secs(),
        history: site_history.iter().cloned().collect(),
        uptime_percentage,
        response_time_ms,
        max_history_entries: MAX_HISTORY_ENTRIES,
    }
}

/// Replace the most recent `Loading` entry (if present) with the final status and metadata.
///
/// This ensures that loading markers act like a transient state. If no loading entry is found,
/// the final status is appended while enforcing the history length limit.
fn apply_final_status(
    site_history: &mut VecDeque<HistoryEntry>,
    final_status: UptimeStatus,
    response_time_ms: Option<u64>,
    failure: Option<ProbeFailure>,
) {
    let mut replaced = false;

    if let Some(last) = site_history.back_mut()
        && last.status == UptimeStatus::Loading
    {
        *last = HistoryEntry {
            timestamp: unix_now(),
            failure,
            status: final_status,
            response_time_ms,
        };
        replaced = true;
    }

    if !replaced {
        site_history.push_back(HistoryEntry {
            timestamp: unix_now(),
            failure,
            status: final_status,
            response_time_ms,
        });
        if site_history.len() > MAX_HISTORY_ENTRIES {
            site_history.pop_front();
        }
    }
    trim_history(site_history, unix_now());
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn trim_history(history: &mut VecDeque<HistoryEntry>, now: u64) {
    while history
        .front()
        .is_some_and(|entry| now.saturating_sub(entry.timestamp) > MAX_HISTORY_AGE_SECS)
        || history.len() > MAX_HISTORY_ENTRIES
    {
        history.pop_front();
    }
}

/// Helper function to check the status of a website
///
/// This function performs an HTTP GET request to the specified URL and determines
/// the uptime status based on the response. It handles timeouts and connection errors,
/// returning `UptimeStatus::Down` for any failure condition.
///
/// # Arguments
///
/// * `client` - A reqwest HTTP client to use for the request
/// * `url` - The URL of the site to check
///
/// # Returns
///
/// A `SiteCheckResult` containing the status and measured response time
///
/// # Note
///
/// The function uses a timeout of 10 seconds for the request. It returns `UptimeStatus::Down`
/// for any request failure, including timeouts, connection errors, or non-success HTTP status codes.
async fn check_site_status(client: &reqwest::Client, url: &str) -> SiteCheckResult {
    debug!("Checking site status: {url}");
    let start = Instant::now();
    let (status, failure, http_status) = match client
        .get(url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
    {
        Ok(response) => {
            let status = response.status();
            if status.is_success() {
                debug!("Site {url} is UP: status {status}");
                (UptimeStatus::Up, None, Some(status.as_u16()))
            } else {
                debug!("Site {url} is DOWN: status {status}");
                (
                    UptimeStatus::Down,
                    Some(ProbeFailure::HttpStatus),
                    Some(status.as_u16()),
                )
            }
        }
        Err(e) => {
            debug!("Site {url} is DOWN: error {e}");
            let failure = if e.is_timeout() {
                ProbeFailure::Timeout
            } else if e.is_connect() {
                ProbeFailure::Connection
            } else {
                ProbeFailure::Other
            };
            (UptimeStatus::Down, Some(failure), None)
        }
    };

    let response_time_ms = (status == UptimeStatus::Up)
        .then(|| start.elapsed().as_millis().try_into().unwrap_or(u64::MAX));

    SiteCheckResult {
        failure,
        status,
        response_time_ms,
        http_status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::collections::VecDeque;
    use std::sync::{Arc, RwLock};

    #[test]
    fn freshness_and_history_retention_are_bounded() {
        let now = unix_now();
        let entry = |timestamp| HistoryEntry {
            timestamp,
            failure: None,
            status: UptimeStatus::Up,
            response_time_ms: Some(1),
        };
        let site = crate::config::Site {
            access_groups: vec![],
            icon_path: None,
            icon_url: None,
            launcher_only: false,
            section: String::new(),
            pinned: false,
            order: 0,
            short_label: None,
            aliases: vec![],
            id: "site".into(),
            name: "site".into(),
            url: "http://localhost".into(),
            probe_url: None,
            category: String::new(),
            tags: vec![],
            monitor_interval_secs: 900,
            disabled: false,
            uptime_percentage: 0.0,
        };
        let state = UptimeState {
            config: Arc::new(RwLock::new(Config {
                sites: vec![site],
                ..Config::default()
            })),
            history: Arc::new(RwLock::new(HashMap::from([(
                "site".into(),
                VecDeque::new(),
            )]))),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: std::path::PathBuf::new(),
            shutdown_events: tokio::sync::broadcast::channel(1).0,
            updates: tokio::sync::broadcast::channel(1).0,
            shutdown_token: CancellationToken::new(),
        };
        assert_eq!(
            snapshot_current_histories(&state)[0].status,
            UptimeStatus::Unknown
        );
        state.config.write().unwrap().sites[0].name = "renamed".into();
        assert_eq!(snapshot_current_histories(&state)[0].site_id, "site");
        state
            .history
            .write()
            .unwrap()
            .get_mut("site")
            .unwrap()
            .push_back(entry(now - 1811));
        assert_eq!(
            snapshot_current_histories(&state)[0].status,
            UptimeStatus::Stale
        );
        state
            .history
            .write()
            .unwrap()
            .get_mut("site")
            .unwrap()
            .push_back(entry(now));
        assert_eq!(
            snapshot_current_histories(&state)[0].status,
            UptimeStatus::Up
        );
        let mut samples = VecDeque::from(vec![entry(now); MAX_HISTORY_ENTRIES + 1]);
        samples.push_front(entry(now - MAX_HISTORY_AGE_SECS - 1));
        trim_history(&mut samples, now);
        assert_eq!(samples.len(), MAX_HISTORY_ENTRIES);
        assert!(samples.iter().all(|sample| sample.timestamp == now));
        state.history.write().unwrap().insert(
            "site".into(),
            VecDeque::from([entry(now - MAX_HISTORY_AGE_SECS - 1)]),
        );
        let snapshot = snapshot_current_histories(&state);
        assert_eq!(snapshot[0].history.len(), 0);
        assert_eq!(snapshot[0].status, UptimeStatus::Stale);
        assert_eq!(
            snapshot_current_histories(&state)[0].status,
            UptimeStatus::Stale
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn monitoring_continues_without_clients_and_clients_do_not_start_probes() {
        use axum::response::IntoResponse;
        use axum::{Router, routing::get};
        use http_body_util::BodyExt;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let count = Arc::new(AtomicUsize::new(0));
        let probe_count = Arc::clone(&count);
        let slow_active = Arc::new(AtomicUsize::new(0));
        let slow_probe = Arc::clone(&slow_active);
        let app = Router::new()
            .route(
                "/",
                get(move || {
                    let probe_count = Arc::clone(&probe_count);
                    async move {
                        probe_count.fetch_add(1, Ordering::SeqCst);
                    }
                }),
            )
            .route(
                "/slow",
                get(move || {
                    let slow_probe = Arc::clone(&slow_probe);
                    async move {
                        slow_probe.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        slow_probe.fetch_sub(1, Ordering::SeqCst);
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mock = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(Config {
                sites: vec![crate::config::Site {
                    access_groups: vec![],
                    icon_path: None,
                    icon_url: None,
                    launcher_only: false,
                    section: String::new(),
                    pinned: false,
                    order: 0,
                    short_label: None,
                    aliases: vec![],
                    id: "local".into(),
                    name: "local".into(),
                    url: format!("http://{address}"),
                    probe_url: None,
                    category: String::new(),
                    tags: vec![],
                    monitor_interval_secs: 5,
                    disabled: false,
                    uptime_percentage: 0.0,
                }],
                ..Config::default()
            })),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: std::path::PathBuf::new(),
            shutdown_events: tokio::sync::broadcast::channel(1).0,
            updates: tokio::sync::broadcast::channel(32).0,
            shutdown_token: CancellationToken::new(),
        });
        {
            let mut config = state.config.write().unwrap();
            let mut launcher = config.sites[0].clone();
            launcher.id = "launcher".into();
            launcher.launcher_only = true;
            config.sites.push(launcher);
        }
        let requests = Arc::new(ManualChecks::default());
        let monitor = start_monitoring_with_requests(&state, Arc::clone(&requests));
        tokio::time::timeout(Duration::from_secs(3), async {
            while count.load(Ordering::SeqCst) < 1
                || snapshot_current_histories(&state)[0].status != UptimeStatus::Up
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let first = uptime_stream(State(Arc::clone(&state))).await;
        let mut body = first.into_response().into_body();
        let frame = tokio::time::timeout(Duration::from_secs(1), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        let event = String::from_utf8(frame.to_vec()).unwrap();
        assert!(event.contains("\"site_id\":\"local\""));
        assert!(event.contains("\"status\":\"up\""));
        assert!(event.contains("event: snapshot"));
        for _ in 0..40 {
            state
                .updates
                .send(snapshot_current_histories(&state))
                .unwrap();
        }
        let recovered = tokio::time::timeout(Duration::from_secs(1), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        let recovered = String::from_utf8(recovered.to_vec()).unwrap();
        assert!(recovered.contains("event: snapshot"));
        assert!(recovered.contains("\"site_id\":\"local\""));
        let second = uptime_stream(State(Arc::clone(&state))).await;
        drop((body, second));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        requests.pending.lock().unwrap().insert("local".into());
        requests.pending.lock().unwrap().insert("local".into());
        tokio::time::timeout(Duration::from_secs(3), async {
            while count.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            snapshot_current_histories(&state)
                .iter()
                .all(|entry| entry.site_id != "launcher")
        );
        // Start a slow check after the first fast one, so it is still running
        // when the fast service is due again.
        tokio::time::sleep(Duration::from_secs(3)).await;
        state
            .config
            .write()
            .unwrap()
            .sites
            .push(crate::config::Site {
                access_groups: vec![],
                icon_path: None,
                icon_url: None,
                launcher_only: false,
                section: String::new(),
                pinned: false,
                order: 0,
                short_label: None,
                aliases: vec![],
                id: "slow".into(),
                name: "slow".into(),
                url: format!("http://{address}/slow"),
                probe_url: None,
                category: String::new(),
                tags: vec![],
                monitor_interval_secs: 11,
                disabled: false,
                uptime_percentage: 0.0,
            });
        tokio::time::timeout(Duration::from_secs(13), async {
            while count.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(slow_active.load(Ordering::SeqCst), 1);
        state.shutdown_token.cancel();
        monitor.await.unwrap();
        mock.abort();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn probe_targets_fallback_and_paused_services_are_respected() {
        use axum::{Router, extract::Path, routing::get};
        use tokio::sync::{Semaphore, mpsc};

        let (started, mut starts) = mpsc::unbounded_channel();
        let release = Arc::new(Semaphore::new(0));
        let app = Router::new().route(
            "/{path}",
            get({
                let release = Arc::clone(&release);
                move |Path(path): Path<String>| {
                    let started = started.clone();
                    let release = Arc::clone(&release);
                    async move {
                        started.send(path.clone()).unwrap();
                        if path == "probe" {
                            release.acquire().await.unwrap().forget();
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let site =
            |id: &str, url: &str, probe_url: Option<String>, disabled: bool| crate::config::Site {
                access_groups: vec![],
                icon_path: None,
                icon_url: None,
                launcher_only: false,
                section: String::new(),
                pinned: false,
                order: 0,
                short_label: None,
                aliases: vec![],
                id: id.into(),
                name: id.into(),
                url: url.into(),
                probe_url,
                category: String::new(),
                tags: vec![],
                monitor_interval_secs: 900,
                disabled,
                uptime_percentage: 0.0,
            };
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(Config {
                sites: vec![
                    site(
                        "separate",
                        &format!("http://{address}/launch"),
                        Some(format!("http://{address}/probe")),
                        false,
                    ),
                    site(
                        "fallback",
                        &format!("http://{address}/fallback"),
                        None,
                        false,
                    ),
                    site("paused", &format!("http://{address}/paused"), None, true),
                ],
                ..Config::default()
            })),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: std::path::PathBuf::new(),
            shutdown_events: tokio::sync::broadcast::channel(1).0,
            updates: tokio::sync::broadcast::channel(32).0,
            shutdown_token: CancellationToken::new(),
        });
        let monitor = start_monitoring(&state);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..2 {
            seen.insert(
                tokio::time::timeout(Duration::from_secs(3), starts.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        assert_eq!(
            seen,
            std::collections::HashSet::from(["probe".to_string(), "fallback".to_string()])
        );
        assert_eq!(
            state.config.read().unwrap().sites[0].url,
            format!("http://{address}/launch")
        );
        state.config.write().unwrap().sites[0].disabled = true;
        release.add_permits(1);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let snapshot = snapshot_current_histories(&state);
                if snapshot
                    .iter()
                    .find(|x| x.site_id == "separate")
                    .is_some_and(|x| x.status == UptimeStatus::Disabled)
                    && snapshot
                        .iter()
                        .find(|x| x.site_id == "fallback")
                        .is_some_and(|x| x.status == UptimeStatus::Up)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(
            !state.history.read().unwrap()["separate"]
                .iter()
                .any(|entry| entry.status == UptimeStatus::Up)
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), starts.recv())
                .await
                .is_err()
        );
        state.config.write().unwrap().sites[1].probe_url =
            Some(format!("http://{address}/new-target"));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), starts.recv())
                .await
                .unwrap()
                .unwrap(),
            "new-target"
        );
        state.config.write().unwrap().sites[2].disabled = false;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(3), starts.recv())
                .await
                .unwrap()
                .unwrap(),
            "paused"
        );
        state.shutdown_token.cancel();
        monitor.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn scheduling_limits_concurrency_and_finishes_queued_sites() {
        use axum::{Router, extract::Path, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::{Semaphore, mpsc};

        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(Semaphore::new(0));
        let (started, mut starts) = mpsc::unbounded_channel();
        let app = Router::new().route(
            "/{site}",
            get({
                let active = Arc::clone(&active);
                let peak = Arc::clone(&peak);
                let release = Arc::clone(&release);
                move |Path(site): Path<String>| {
                    let active = Arc::clone(&active);
                    let peak = Arc::clone(&peak);
                    let release = Arc::clone(&release);
                    let started = started.clone();
                    async move {
                        let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(count, Ordering::SeqCst);
                        started.send(site).unwrap();
                        release.acquire().await.unwrap().forget();
                        active.fetch_sub(1, Ordering::SeqCst);
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let sites = (0..12)
            .map(|i| crate::config::Site {
                access_groups: vec![],
                icon_path: None,
                icon_url: None,
                launcher_only: false,
                section: String::new(),
                pinned: false,
                order: 0,
                short_label: None,
                aliases: vec![],
                id: format!("site-{i}"),
                name: format!("site-{i}"),
                url: format!("http://{address}/{i}"),
                probe_url: None,
                category: String::new(),
                tags: vec![],
                monitor_interval_secs: 900,
                disabled: false,
                uptime_percentage: 0.0,
            })
            .collect();
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(Config {
                sites,
                ..Config::default()
            })),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: std::path::PathBuf::new(),
            shutdown_events: tokio::sync::broadcast::channel(1).0,
            updates: tokio::sync::broadcast::channel(32).0,
            shutdown_token: CancellationToken::new(),
        });
        let monitor = start_monitoring(&state);
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10 {
            let site = tokio::time::timeout(Duration::from_secs(3), starts.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(seen.insert(site));
        }
        assert_eq!(active.load(Ordering::SeqCst), 10);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), starts.recv())
                .await
                .is_err()
        );
        release.add_permits(10);
        for _ in 0..2 {
            let site = tokio::time::timeout(Duration::from_secs(3), starts.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(seen.insert(site));
        }
        release.add_permits(2);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let snapshot = snapshot_current_histories(&state);
                if snapshot.len() == 12
                    && snapshot.iter().all(|site| site.status == UptimeStatus::Up)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(peak.load(Ordering::SeqCst), 10);
        assert_eq!(seen.len(), 12);
        state.shutdown_token.cancel();
        monitor.await.unwrap();
        server.abort();
    }

    fn make_history(statuses: &[UptimeStatus]) -> VecDeque<HistoryEntry> {
        statuses
            .iter()
            .map(|status| HistoryEntry {
                timestamp: unix_now(),
                failure: None,
                status: *status,
                response_time_ms: None,
            })
            .collect()
    }

    #[test]
    fn test_uptime_status_enum() {
        assert_eq!(format!("{:?}", UptimeStatus::Up), "Up");
        assert_eq!(format!("{:?}", UptimeStatus::Down), "Down");
        assert_eq!(format!("{:?}", UptimeStatus::Loading), "Loading");
        assert_eq!(format!("{:?}", UptimeStatus::Disabled), "Disabled");

        // Test PartialEq implementation
        assert_eq!(UptimeStatus::Up, UptimeStatus::Up);
        assert_ne!(UptimeStatus::Up, UptimeStatus::Down);
        assert_ne!(UptimeStatus::Disabled, UptimeStatus::Up);
    }

    #[test]
    fn test_calculate_uptime_percentage_empty_history() {
        let history: VecDeque<HistoryEntry> = VecDeque::new();
        let percentage = calculate_uptime_percentage(&history);
        assert!((percentage - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_uptime_percentage_all_up() {
        let history = make_history(&[UptimeStatus::Up, UptimeStatus::Up, UptimeStatus::Up]);

        let percentage = calculate_uptime_percentage(&history);
        assert!((percentage - 100.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_uptime_percentage_all_down() {
        let history = make_history(&[UptimeStatus::Down, UptimeStatus::Down, UptimeStatus::Down]);

        let percentage = calculate_uptime_percentage(&history);
        assert!((percentage - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_uptime_percentage_mixed_no_loading() {
        let history = make_history(&[
            UptimeStatus::Up,
            UptimeStatus::Down,
            UptimeStatus::Up,
            UptimeStatus::Down,
        ]);

        let percentage = calculate_uptime_percentage(&history);
        assert!((percentage - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_uptime_percentage_with_loading() {
        let history = make_history(&[
            UptimeStatus::Up,
            UptimeStatus::Loading,
            UptimeStatus::Down,
            UptimeStatus::Loading,
            UptimeStatus::Up,
        ]);

        // 2 Up out of 3 non-Loading statuses = 66.67%
        let percentage = calculate_uptime_percentage(&history);
        assert!((percentage - 66.67).abs() < 0.01);
    }

    #[test]
    fn test_calculate_uptime_percentage_ignores_disabled() {
        let history = make_history(&[UptimeStatus::Up, UptimeStatus::Disabled, UptimeStatus::Down]);

        let percentage = calculate_uptime_percentage(&history);
        assert!((percentage - 50.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_uptime_percentage_all_loading() {
        let history = make_history(&[
            UptimeStatus::Loading,
            UptimeStatus::Loading,
            UptimeStatus::Loading,
        ]);

        let percentage = calculate_uptime_percentage(&history);
        assert!((percentage - 0.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_create_uptime_history() {
        let history = VecDeque::from([
            HistoryEntry {
                timestamp: unix_now(),
                failure: None,
                status: UptimeStatus::Up,
                response_time_ms: Some(100),
            },
            HistoryEntry {
                timestamp: unix_now(),
                failure: None,
                status: UptimeStatus::Down,
                response_time_ms: None,
            },
            HistoryEntry {
                timestamp: unix_now(),
                failure: None,
                status: UptimeStatus::Loading,
                response_time_ms: None,
            },
        ]);

        let uptime_history =
            create_uptime_history("test-site", UptimeStatus::Up, &history, 50.0, Some(120));

        assert_eq!(uptime_history.site_id, "test-site");
        assert_eq!(uptime_history.status, UptimeStatus::Up);
        assert!((uptime_history.uptime_percentage - 50.0).abs() < f64::EPSILON);
        assert_eq!(
            uptime_history.history,
            vec![
                HistoryEntry {
                    timestamp: unix_now(),
                    failure: None,
                    status: UptimeStatus::Up,
                    response_time_ms: Some(100),
                },
                HistoryEntry {
                    timestamp: unix_now(),
                    failure: None,
                    status: UptimeStatus::Down,
                    response_time_ms: None,
                },
                HistoryEntry {
                    timestamp: unix_now(),
                    failure: None,
                    status: UptimeStatus::Loading,
                    response_time_ms: None,
                }
            ]
        );
        assert_eq!(uptime_history.response_time_ms, Some(120));
        assert_eq!(uptime_history.max_history_entries, MAX_HISTORY_ENTRIES);

        // Check that timestamp is reasonable (within a few seconds of now)
        let current_time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(uptime_history.timestamp <= current_time);
        assert!(uptime_history.timestamp >= current_time - 10); // Allow some buffer
    }

    #[test]
    fn test_apply_final_status_replaces_loading() {
        let mut history = VecDeque::from([
            HistoryEntry {
                timestamp: unix_now(),
                failure: None,
                status: UptimeStatus::Up,
                response_time_ms: Some(80),
            },
            HistoryEntry {
                timestamp: unix_now(),
                failure: None,
                status: UptimeStatus::Loading,
                response_time_ms: None,
            },
        ]);

        apply_final_status(&mut history, UptimeStatus::Down, Some(150), None);

        assert_eq!(
            history,
            VecDeque::from([
                HistoryEntry {
                    timestamp: unix_now(),
                    failure: None,
                    status: UptimeStatus::Up,
                    response_time_ms: Some(80),
                },
                HistoryEntry {
                    timestamp: unix_now(),
                    failure: None,
                    status: UptimeStatus::Down,
                    response_time_ms: Some(150),
                }
            ])
        );
    }

    #[test]
    fn test_apply_final_status_enforces_capacity() {
        let mut history = VecDeque::from(vec![
            HistoryEntry {
                timestamp: unix_now(),
                failure: None,
                status: UptimeStatus::Up,
                response_time_ms: None,
            };
            MAX_HISTORY_ENTRIES
        ]);

        apply_final_status(&mut history, UptimeStatus::Down, Some(200), None);

        assert_eq!(history.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(
            history.back(),
            Some(&HistoryEntry {
                timestamp: unix_now(),
                failure: None,
                status: UptimeStatus::Down,
                response_time_ms: Some(200),
            })
        );
    }

    #[test]
    fn test_uptime_state_creation() {
        // Create a mock config
        let config = Arc::new(RwLock::new(Config {
            settings_token: None,
            site_name: "Test Site".to_string(),
            opentelemetry_endpoint: None,
            sites: vec![],
        }));

        let history = Arc::new(RwLock::new(HashMap::new()));

        let config_file_path = std::path::PathBuf::from("config.json5");

        let (shutdown_events, _) = tokio::sync::broadcast::channel(1);
        let shutdown_token = CancellationToken::new();

        let uptime_state = UptimeState {
            config,
            history,
            latest_results: RwLock::new(HashMap::new()),
            config_file_path,
            shutdown_events,
            updates: tokio::sync::broadcast::channel(32).0,
            shutdown_token,
        };

        // Verify that the state can be created without issues
        assert!(uptime_state.config.read().is_ok());
        assert!(uptime_state.history.read().is_ok());
    }

    #[tokio::test]
    async fn response_time_is_only_recorded_for_successful_probes() {
        use axum::{Router, http::StatusCode, routing::get};

        let app = Router::new()
            .route("/up", get(|| async { StatusCode::OK }))
            .route("/down", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();

        let up = check_site_status(&client, &format!("http://{address}/up")).await;
        assert_eq!(up.status, UptimeStatus::Up);
        assert_eq!(up.failure, None);
        assert!(up.response_time_ms.is_some());

        let down = check_site_status(&client, &format!("http://{address}/down")).await;
        assert_eq!(down.status, UptimeStatus::Down);
        assert_eq!(down.failure, Some(ProbeFailure::HttpStatus));
        assert_eq!(down.response_time_ms, None);
        let mut history = VecDeque::new();
        apply_final_status(
            &mut history,
            down.status,
            down.response_time_ms,
            down.failure,
        );
        assert_eq!(
            history.back().unwrap().failure,
            Some(ProbeFailure::HttpStatus)
        );
        server.abort();
    }

    #[tokio::test]
    async fn probes_use_get_and_follow_redirects_to_get_only_endpoints() {
        use axum::{Router, http::StatusCode, response::Redirect, routing::get};

        let app = Router::new()
            .route(
                "/home",
                get(|| async { StatusCode::OK }).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .route(
                "/hermes",
                get(|| async { Redirect::temporary("/login?next=%2F") }),
            )
            .route(
                "/login",
                get(|| async { StatusCode::OK }).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .route(
                "/unavailable",
                get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();

        for path in ["home", "hermes"] {
            let result = check_site_status(&client, &format!("http://{address}/{path}")).await;
            assert_eq!(result.status, UptimeStatus::Up, "{path}");
            assert_eq!(result.http_status, Some(200));
        }
        let result = check_site_status(&client, &format!("http://{address}/unavailable")).await;
        assert_eq!(result.status, UptimeStatus::Down);
        assert_eq!(result.http_status, Some(503));
        server.abort();
    }

    // Test the data structures
    #[test]
    fn test_uptime_history_serialization() {
        let uptime_history = UptimeHistory {
            site_id: "test-site".to_string(),
            status: UptimeStatus::Up,
            timestamp: 1_234_567_890, // Using underscores for readability
            history: vec![
                HistoryEntry {
                    timestamp: unix_now(),
                    failure: None,
                    status: UptimeStatus::Up,
                    response_time_ms: Some(80),
                },
                HistoryEntry {
                    timestamp: unix_now(),
                    failure: None,
                    status: UptimeStatus::Down,
                    response_time_ms: None,
                },
                HistoryEntry {
                    timestamp: unix_now(),
                    failure: None,
                    status: UptimeStatus::Loading,
                    response_time_ms: None,
                },
            ],
            uptime_percentage: 50.0,
            response_time_ms: Some(250),
            max_history_entries: MAX_HISTORY_ENTRIES,
        };

        // Test serialization/deserialization
        let serialized = serde_json::to_string(&uptime_history).unwrap();
        let deserialized: UptimeHistory = serde_json::from_str(&serialized).unwrap();

        assert_eq!(uptime_history.site_id, deserialized.site_id);
        assert_eq!(uptime_history.status, deserialized.status);
        assert_eq!(uptime_history.timestamp, deserialized.timestamp);
        assert_eq!(uptime_history.history, deserialized.history);
        assert!(
            (uptime_history.uptime_percentage - deserialized.uptime_percentage).abs()
                < f64::EPSILON
        );
        assert_eq!(
            uptime_history.response_time_ms,
            deserialized.response_time_ms
        );
        assert_eq!(
            uptime_history.max_history_entries,
            deserialized.max_history_entries
        );
    }

    #[tokio::test]
    async fn stalled_local_probe_times_out_with_timeout_category() {
        use axum::{Router, routing::get};
        let (started, received) = tokio::sync::oneshot::channel();
        let started = Arc::new(std::sync::Mutex::new(Some(started)));
        let app = Router::new().route(
            "/",
            get(move || {
                let started = Arc::clone(&started);
                async move {
                    if let Some(sender) = started.lock().unwrap().take() {
                        let _ = sender.send(());
                    }
                    std::future::pending::<()>().await;
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let probe =
            tokio::spawn(
                async move { check_site_status(&client, &format!("http://{address}")).await },
            );
        tokio::time::timeout(Duration::from_secs(3), received)
            .await
            .unwrap()
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(12), probe)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.status, UptimeStatus::Down);
        assert_eq!(result.failure, Some(ProbeFailure::Timeout));
        assert_eq!(result.response_time_ms, None);
        server.abort();
    }

    #[tokio::test]
    async fn invalid_probe_url_has_bounded_other_failure() {
        let result = check_site_status(&reqwest::Client::new(), ":invalid").await;
        assert_eq!(result.status, UptimeStatus::Down);
        assert_eq!(result.failure, Some(ProbeFailure::Other));
    }

    #[test]
    fn test_calculate_uptime_percentage_accuracy() {
        // Test with a known percentage (75% uptime)
        let history = make_history(&[
            UptimeStatus::Up,
            UptimeStatus::Up,
            UptimeStatus::Up,
            UptimeStatus::Down,
        ]);

        let percentage = calculate_uptime_percentage(&history);
        assert!((percentage - 75.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_calculate_uptime_percentage_with_mixed_loading() {
        // Test that loading statuses are excluded from calculation
        let history = make_history(&[
            UptimeStatus::Up,
            UptimeStatus::Loading,
            UptimeStatus::Down,
            UptimeStatus::Loading,
            UptimeStatus::Up,
            UptimeStatus::Up,
        ]);

        // Should be 3 up / 4 total non-loading = 75%
        let percentage = calculate_uptime_percentage(&history);
        assert!((percentage - 75.0).abs() < f64::EPSILON);
    }
}
