//! Read-only Managed Nebula inventory and direct-peer identity.
//!
//! Inventory entries are usable only while the last complete sync is fresh.
use serde::Deserialize;
use std::{
    collections::{HashMap, HashSet},
    net::{IpAddr, SocketAddr},
    sync::{Arc, RwLock},
    time::{Duration, Instant, SystemTime},
};
use tokio_util::sync::CancellationToken;

const API: &str = "https://api.defined.net/v2/hosts";

/// A host returned by Defined Networking.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Host {
    /// Managed Nebula host ID.
    pub id: String,
    /// Host name.
    pub name: String,
    /// Network containing this host.
    #[serde(rename = "networkID")]
    pub network_id: String,
    /// Assigned overlay addresses.
    pub ip_addresses: Vec<IpAddr>,
    /// Host tags, preserved exactly as returned.
    pub tags: Vec<String>,
    /// Blocked hosts cannot establish trusted identity.
    pub is_blocked: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageMetadata {
    has_next_page: bool,
    next_cursor: Option<String>,
}
#[derive(Deserialize)]
struct Page {
    data: Vec<Host>,
    metadata: PageMetadata,
}

#[derive(Default)]
struct Snapshot {
    hosts: HashMap<IpAddr, Host>,
    by_id: HashMap<String, Host>,
    synced: Option<(Instant, SystemTime)>,
    running: bool,
    last_attempt: Option<SystemTime>,
    last_error: Option<String>,
    last_outcome: Option<&'static str>,
}

/// Inventory result exposed to the future visibility policy.
#[derive(Debug, PartialEq, Eq)]
pub enum Resolution {
    /// No complete inventory has been obtained.
    Unavailable,
    /// The most recent complete inventory has expired.
    Stale,
    /// The peer is not a permitted host in the inventory.
    Unknown,
    /// The peer corresponds to a non-blocked host.
    Host(Host),
}

/// Shared inventory, updated only after every page has succeeded.
pub struct Inventory {
    snapshot: RwLock<Snapshot>,
    freshness: Duration,
}
impl Inventory {
    /// Create an initially unavailable inventory.
    #[must_use]
    pub fn new(freshness: Duration) -> Self {
        Self {
            snapshot: RwLock::new(Snapshot::default()),
            freshness,
        }
    }
    /// Resolve an actual socket peer. HTTP forwarding headers are never read.
    #[must_use]
    pub fn resolve_peer(&self, peer: SocketAddr) -> Resolution {
        let Ok(snapshot) = self.snapshot.read() else {
            return Resolution::Unavailable;
        };
        let Some((instant, _)) = snapshot.synced else {
            return Resolution::Unavailable;
        };
        if instant.elapsed() >= self.freshness {
            return Resolution::Stale;
        }
        snapshot
            .hosts
            .get(&peer.ip())
            .cloned()
            .map_or(Resolution::Unknown, Resolution::Host)
    }
    /// Time at which the last complete sync succeeded.
    #[must_use]
    pub fn last_success(&self) -> Option<SystemTime> {
        self.snapshot.read().ok()?.synced.map(|(_, time)| time)
    }
    pub fn status(&self) -> serde_json::Value {
        let Ok(s) = self.snapshot.read() else {
            return serde_json::json!({"error":"inventory unavailable"});
        };
        let timestamp = |time: SystemTime| {
            time.duration_since(SystemTime::UNIX_EPOCH)
                .ok()
                .map(|v| v.as_secs())
        };
        serde_json::json!({"running":s.running,"fresh":s.synced.is_some_and(|(t,_)| t.elapsed() < self.freshness),"last_success":s.synced.and_then(|(_,t)| timestamp(t)),"last_attempt":s.last_attempt.and_then(timestamp),"last_outcome":s.last_outcome,"last_error":s.last_error})
    }
    /// Look up a host in the current inventory.
    ///
    /// # Errors
    /// Returns an error if the inventory is unavailable or stale.
    pub fn host(&self, id: &str) -> Result<Option<Host>, &'static str> {
        let s = self.snapshot.read().map_err(|_| "inventory unavailable")?;
        let (at, _) = s.synced.ok_or("inventory unavailable")?;
        if at.elapsed() >= self.freshness {
            return Err("inventory stale");
        }
        Ok(s.by_id.get(id).cloned())
    }
    pub(crate) fn replace(&self, hosts: Vec<Host>) -> Result<(), &'static str> {
        let mut map = HashMap::new();
        let mut addresses = HashSet::new();
        let mut by_id = HashMap::new();
        for host in hosts {
            if by_id.insert(host.id.clone(), host.clone()).is_some() {
                return Err("duplicate host ID");
            }
            for ip in &host.ip_addresses {
                if !addresses.insert(*ip) {
                    return Err("duplicate overlay IP");
                }
                if !host.is_blocked {
                    map.insert(*ip, host.clone());
                }
            }
        }
        let mut snapshot = self
            .snapshot
            .write()
            .map_err(|_| "inventory lock poisoned")?;
        snapshot.hosts = map;
        snapshot.by_id = by_id;
        snapshot.synced = Some((Instant::now(), SystemTime::now()));
        Ok(())
    }
}

async fn fetch(
    client: &reqwest::Client,
    token: &str,
    network: &str,
    api: &str,
) -> Result<Vec<Host>, String> {
    let mut cursor = None::<String>;
    let mut seen = HashSet::new();
    let mut hosts = Vec::new();
    loop {
        let mut url = url::Url::parse(api).map_err(|_| "invalid inventory URL")?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("pageSize", "500")
                .append_pair("filter.networkID", network);
            if let Some(value) = &cursor {
                query.append_pair("cursor", value);
            }
        }
        let req = client.get(url).bearer_auth(token);
        let page: Page = req
            .send()
            .await
            .map_err(|_| "inventory request failed")?
            .error_for_status()
            .map_err(|_| "inventory request rejected")?
            .json()
            .await
            .map_err(|_| "invalid inventory response")?;
        if page.data.iter().any(|host| host.network_id != network) {
            return Err("inventory contained a different network".into());
        }
        hosts.extend(page.data);
        if !page.metadata.has_next_page {
            return Ok(hosts);
        }
        let next = page
            .metadata
            .next_cursor
            .filter(|s| !s.is_empty())
            .ok_or("missing inventory cursor")?;
        if !seen.insert(next.clone()) {
            return Err("repeated inventory cursor".into());
        }
        cursor = Some(next);
    }
}

/// Filter services for a recognized device. Unidentified peers see all services.
#[must_use]
pub fn visible_sites<'a>(
    resolution: &Resolution,
    sites: &'a [crate::config::Site],
) -> Vec<&'a crate::config::Site> {
    let Resolution::Host(host) = resolution else {
        return sites.iter().collect();
    };
    let all = host.tags.iter().any(|tag| tag == "iron:all");
    sites
        .iter()
        .filter(|site| {
            all || site.access_groups.is_empty()
                || site.access_groups.iter().any(|group| {
                    !group.is_empty()
                        && host
                            .tags
                            .iter()
                            .any(|tag| tag.strip_prefix("iron:") == Some(group.as_str()))
                })
        })
        .collect()
}

/// Start refreshing a single explicitly selected network until shutdown.
#[must_use]
pub fn start(
    inventory: Arc<Inventory>,
    token: String,
    network: String,
    interval: Duration,
    shutdown: CancellationToken,
    refresh: tokio::sync::mpsc::Receiver<()>,
) -> tokio::task::JoinHandle<()> {
    start_with_api(
        inventory,
        token,
        network,
        interval,
        shutdown,
        refresh,
        API.to_owned(),
    )
}

// The endpoint is injected by local tests; production always uses the fixed API.
pub(crate) fn start_with_api(
    inventory: Arc<Inventory>,
    token: String,
    network: String,
    interval: Duration,
    shutdown: CancellationToken,
    mut refresh: tokio::sync::mpsc::Receiver<()>,
    api: String,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(client) = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            tracing::error!("failed to initialize inventory client");
            return;
        };
        loop {
            if let Ok(mut s) = inventory.snapshot.write() {
                s.running = true;
                s.last_attempt = Some(SystemTime::now());
            }
            let result = tokio::select! { () = shutdown.cancelled() => break, result = fetch(&client, &token, &network, &api) => result };
            let result = result.and_then(|hosts| inventory.replace(hosts).map_err(str::to_owned));
            if let Ok(mut s) = inventory.snapshot.write() {
                s.running = false;
                s.last_error = result.as_ref().err().cloned();
                s.last_outcome = Some(if result.is_ok() { "success" } else { "failure" });
            }
            match result {
                Ok(()) => tracing::debug!("Nebula inventory refreshed"),
                Err(error) => tracing::warn!(%error, "Nebula inventory refresh failed"),
            }
            tokio::select! { () = shutdown.cancelled() => break, () = tokio::time::sleep(interval) => {}, Some(()) = refresh.recv() => {} }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn inventory_supports_blocked_host_preview_and_rejects_duplicate_ids() {
        let inventory = Inventory::new(Duration::from_secs(60));
        let host = Host {
            id: "blocked".into(),
            name: "Blocked".into(),
            network_id: "n".into(),
            ip_addresses: vec!["100.64.0.10".parse().unwrap()],
            tags: vec!["iron:admin".into()],
            is_blocked: true,
        };
        inventory.replace(vec![host.clone()]).unwrap();
        assert_eq!(inventory.host("blocked").unwrap(), Some(host.clone()));
        assert_eq!(
            inventory.resolve_peer("100.64.0.10:1234".parse().unwrap()),
            Resolution::Unknown
        );
        assert!(inventory.replace(vec![host.clone(), host]).is_err());
        assert!(inventory.host("blocked").unwrap().is_some());
    }
    #[tokio::test]
    async fn inventory_fetch_follows_pages_and_rejects_repeated_cursors() {
        use axum::{Json, Router, extract::Query, routing::get};
        use std::sync::atomic::{AtomicBool, Ordering};

        let repeat = Arc::new(AtomicBool::new(false));
        let app = Router::new().route(
            "/v2/hosts",
            get({
                let repeat = Arc::clone(&repeat);
                move |Query(query): Query<HashMap<String, String>>| {
                    let repeat = Arc::clone(&repeat);
                    async move {
                        assert_eq!(query.get("filter.networkID").map(String::as_str), Some("network-test"));
                        let second = query.contains_key("cursor");
                        Json(serde_json::json!({
                            "data": [{"id": if second {"two"} else {"one"}, "name":"host",
                                "networkID":"network-test", "ipAddresses":[], "tags":[], "isBlocked":false}],
                            "metadata": {"hasNextPage": !second || repeat.load(Ordering::SeqCst), "nextCursor":"next"}
                        }))
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v2/hosts", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let hosts = fetch(&client, "token", "network-test", &url).await.unwrap();
        assert_eq!(
            hosts
                .iter()
                .map(|host| host.id.as_str())
                .collect::<Vec<_>>(),
            ["one", "two"]
        );
        repeat.store(true, Ordering::SeqCst);
        assert_eq!(
            fetch(&client, "token", "network-test", &url)
                .await
                .unwrap_err(),
            "repeated inventory cursor"
        );
        server.abort();
    }
    #[test]
    fn resolution_fails_closed_and_excludes_blocked_hosts() {
        let inventory = Inventory::new(Duration::from_secs(60));
        let peer: SocketAddr = "100.64.0.1:1234".parse().unwrap();
        assert_eq!(inventory.resolve_peer(peer), Resolution::Unavailable);
        let host: Host = serde_json::from_str(r#"{"id":"host-1","name":"test","networkID":"network-1","ipAddresses":["100.64.0.1"],"tags":["iron:sure"],"isBlocked":false}"#).unwrap();
        inventory.replace(vec![host.clone()]).unwrap();
        assert_eq!(inventory.resolve_peer(peer), Resolution::Host(host.clone()));
        let mut blocked = host;
        blocked.is_blocked = true;
        inventory.replace(vec![blocked]).unwrap();
        assert_eq!(inventory.resolve_peer(peer), Resolution::Unknown);
    }
    #[test]
    fn expired_and_duplicate_inventory_never_resolves() {
        let inventory = Inventory::new(Duration::ZERO);
        inventory.replace(vec![]).unwrap();
        assert_eq!(
            inventory.resolve_peer("127.0.0.1:1".parse().unwrap()),
            Resolution::Stale
        );
        let host: Host = serde_json::from_str(r#"{"id":"h","name":"n","networkID":"n","ipAddresses":["10.0.0.1"],"tags":[],"isBlocked":false}"#).unwrap();
        assert!(inventory.replace(vec![host.clone(), host]).is_err());
    }
    #[tokio::test]
    async fn mocked_inventory_filters_sites_and_retains_last_success_on_failure() {
        use axum::{Router, routing::get};
        use std::sync::atomic::{AtomicBool, Ordering};
        let failing = Arc::new(AtomicBool::new(false));
        let app = Router::new().route(
            "/v2/hosts",
            get({
                let failing = failing.clone();
                move || {
                    let failing = failing.clone();
                    async move {
                        if failing.load(Ordering::SeqCst) {
                            (axum::http::StatusCode::SERVICE_UNAVAILABLE, "unavailable")
                        } else {
                            (
                                axum::http::StatusCode::OK,
                                include_str!("../tests/fixtures/nebula-hosts.json"),
                            )
                        }
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v2/hosts", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = reqwest::Client::new();
        let inventory = Inventory::new(Duration::from_secs(60));
        let hosts = fetch(&client, "test-token", "network-test", &url)
            .await
            .unwrap();
        inventory.replace(hosts).unwrap();
        let config: crate::config::Config = serde_json::from_str(r#"{"sites":[
            {"id":"public","name":"Public","url":"https://example.com","tags":[],"access_groups":["public"]},
            {"id":"family","name":"Family","url":"https://example.com","tags":[],"access_groups":["family"]},
            {"id":"admin","name":"Admin","url":"https://example.com","tags":[],"access_groups":["admin"]},
            {"id":"private","name":"Private","url":"https://example.com","tags":[],"access_groups":[]}
        ]}"#).unwrap();
        let ids = |ip: &str| {
            let peer = format!("{ip}:1234").parse().unwrap();
            visible_sites(&inventory.resolve_peer(peer), &config.sites)
                .iter()
                .map(|site| site.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("100.64.0.1"), ["family", "private"]);
        assert_eq!(ids("100.64.0.2"), ["admin", "private"]);
        assert_eq!(ids("100.64.0.3"), ["public", "family", "admin", "private"]);
        assert_eq!(ids("100.64.0.4"), ["private"]);
        assert_eq!(ids("100.64.0.5"), ["public", "family", "admin", "private"]);
        assert_eq!(ids("100.64.0.6"), ["public", "family", "admin", "private"]);
        let last_success = inventory.last_success();
        failing.store(true, Ordering::SeqCst);
        assert!(
            fetch(&client, "test-token", "network-test", &url)
                .await
                .is_err()
        );
        assert_eq!(inventory.last_success(), last_success);
        assert_eq!(ids("100.64.0.1"), ["family", "private"]);
        let stale = Inventory::new(Duration::ZERO);
        stale.replace(vec![]).unwrap();
        assert_eq!(
            visible_sites(
                &stale.resolve_peer("100.64.0.1:1234".parse().unwrap()),
                &config.sites
            )
            .len(),
            4
        );
        server.abort();
    }
}
