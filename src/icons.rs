//! Bounded favicon lookup for configured services.

use crate::config::Config;
use axum::{
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{Arc, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Mutex, Semaphore};
use url::{Host, Url};

const MAX_ICON_BYTES: usize = 256 * 1024;
const MAX_CACHE_ENTRIES: usize = 128;
const TTL: u64 = 86400;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Icon {
    content_type: String,
    bytes: Vec<u8>,
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Entry {
    expires: u64,
    icon: Option<Icon>,
}

/// Per-server icon cache and concurrency limit.
pub struct IconState {
    config: Arc<RwLock<Config>>,
    cache: Mutex<HashMap<String, Entry>>,
    pending: Mutex<std::collections::HashSet<String>>,
    limit: Semaphore,
    cache_dir: Option<std::path::PathBuf>,
    disk_lock: Mutex<()>,
}
impl IconState {
    /// Create an icon service for the current configuration.
    pub fn new(config: Arc<RwLock<Config>>) -> Self {
        Self {
            config,
            cache: Mutex::new(HashMap::new()),
            pending: Mutex::new(std::collections::HashSet::new()),
            limit: Semaphore::new(4),
            cache_dir: std::env::var_os("IRON_SHIELD_ICON_CACHE_DIR").map(Into::into),
            disk_lock: Mutex::new(()),
        }
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn response(icon: &Icon) -> Response {
    (
        [
            (header::CONTENT_TYPE, icon.content_type.as_str()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        icon.bytes.clone(),
    )
        .into_response()
}
fn fallback_icon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        include_str!("../frontend/src/favicon.svg"),
    )
        .into_response()
}
/// Serve icons only for configured service IDs.
pub async fn icon(State(state): State<Arc<IconState>>, Path(id): Path<String>) -> Response {
    let site = state
        .config
        .read()
        .ok()
        .and_then(|config| config.sites.iter().find(|site| site.id == id).cloned());
    let Some(site) = site.filter(|site| crate::config::valid_site_id(&site.id)) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(path) = &site.icon_path {
        if let Ok(file) = std::fs::File::open(path) {
            use std::io::Read;
            let mut bytes = Vec::new();
            if file
                .take((MAX_ICON_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .is_ok()
                && bytes.len() <= MAX_ICON_BYTES
            {
                if let Some(content_type) = image_type(&bytes) {
                    return response(&Icon {
                        content_type: content_type.into(),
                        bytes,
                    });
                }
            }
        }
        return fallback_icon();
    }
    let Some(default_url) = favicon_url(&site.url) else {
        return fallback_icon();
    };
    let discovery = site
        .icon_url
        .as_ref()
        .and_then(|value| Url::parse(value).ok())
        .filter(|url| {
            url.origin() == default_url.origin()
                && url.username().is_empty()
                && url.password().is_none()
        });
    let key = format!(
        "{}|{}|{}",
        id,
        default_url,
        discovery.as_ref().map_or("", Url::as_str)
    );
    {
        let mut cache = state.cache.lock().await;
        if let Some(entry) = cache.get(&key).filter(|entry| entry.expires > now()) {
            return entry.icon.as_ref().map_or_else(fallback_icon, response);
        }
        cache.remove(&key);
    }
    let mut pending = state.pending.lock().await;
    if pending.len() >= MAX_CACHE_ENTRIES || !pending.insert(key.clone()) {
        return fallback_icon();
    }
    drop(pending);
    tokio::spawn(async move {
        let _permit = state.limit.acquire().await;
        let disk_path = state
            .cache_dir
            .as_ref()
            .map(|dir| dir.join(format!("icon-{id}.json")));
        let saved = if let Some(path) = &disk_path {
            let _disk_guard = state.disk_lock.lock().await;
            read_disk_entry(path, &key).await
        } else {
            None
        };
        let entry = if let Some(entry) = saved {
            entry
        } else {
            let mut found = None;
            if let Some(url) = discovery {
                found = fetch_icon(&url).await;
            }
            if found.is_none() {
                found = fetch_icon(&default_url).await;
            }
            let entry = Entry {
                expires: now() + TTL,
                icon: found,
            };
            if let Some(path) = &disk_path {
                let _disk_guard = state.disk_lock.lock().await;
                persist_entry(path, &key, &entry).await;
            }
            entry
        };
        let mut cache = state.cache.lock().await;
        if cache.len() >= MAX_CACHE_ENTRIES {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, value)| value.expires)
                .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(key.clone(), entry);
        drop(cache);
        state.pending.lock().await.remove(&key);
    });
    fallback_icon()
}

fn favicon_url(value: &str) -> Option<Url> {
    let mut url = Url::parse(value).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host().is_none()
    {
        return None;
    }
    url.set_path("/favicon.ico");
    url.set_query(None);
    url.set_fragment(None);
    Some(url)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && !ip.is_unspecified()
                && !ip.is_broadcast()
                && !ip.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 192 && b == 0 && c == 0)
                && !(a == 198 && (b == 18 || b == 19))
        }
        // shortcut: public IPv4 only; add validated IPv6 resolution when needed.
        IpAddr::V6(_) => false,
    }
}

async fn fetch_icon(url: &Url) -> Option<Icon> {
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    let literal = match url.host()? {
        Host::Ipv4(ip) => Some(IpAddr::V4(ip)),
        Host::Ipv6(ip) => Some(IpAddr::V6(ip)),
        Host::Domain(_) => None,
    };
    let addresses: Vec<SocketAddr> = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::net::lookup_host((host, port)),
    )
    .await
    .ok()?
    .ok()?
    .filter(|address| {
        if let Some(ip) = literal {
            address.ip() == ip && is_allowed_literal(ip)
        } else {
            is_public_ip(address.ip())
        }
    })
    .collect();
    if addresses.is_empty() {
        return None;
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(3))
        .resolve_to_addrs(host, &addresses)
        .build()
        .ok()?;
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ICON_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len().saturating_add(chunk.len()) > MAX_ICON_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    let content_type = image_type(&bytes)?;
    Some(Icon {
        content_type: content_type.into(),
        bytes,
    })
}

// A literal address is an explicit operator choice, but link-local and multicast
// targets are never useful here (notably cloud instance metadata endpoints).
fn is_allowed_literal(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !ip.is_link_local() && !ip.is_multicast() && !ip.is_unspecified() && !ip.is_broadcast()
        }
        IpAddr::V6(ip) => {
            !ip.is_unicast_link_local()
                && !ip.is_multicast()
                && !ip.is_unspecified()
                && ip
                    .to_ipv4_mapped()
                    .is_none_or(|v4| is_allowed_literal(IpAddr::V4(v4)))
        }
    }
}

fn image_type(bytes: &[u8]) -> Option<&'static str> {
    let format = image::guess_format(bytes).ok()?;
    let content_type = match format {
        image::ImageFormat::Ico => "image/x-icon",
        image::ImageFormat::Png => "image/png",
        image::ImageFormat::Jpeg => "image/jpeg",
        image::ImageFormat::Gif => "image/gif",
        image::ImageFormat::WebP => "image/webp",
        _ => return None,
    };
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    limits.max_alloc = Some(8 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().ok()?;
    Some(content_type)
}

const MAX_DISK_ENTRY_BYTES: u64 = (MAX_ICON_BYTES as u64) * 5 + 4096;

async fn read_disk_entry(path: &std::path::Path, key: &str) -> Option<Entry> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_DISK_ENTRY_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() as u64 > MAX_DISK_ENTRY_BYTES {
        return None;
    }
    let (saved_key, entry): (String, Entry) = serde_json::from_slice(&bytes).ok()?;
    (saved_key == key
        && entry.expires > now()
        && entry.icon.as_ref().is_none_or(|icon| {
            icon.bytes.len() <= MAX_ICON_BYTES
                && image_type(&icon.bytes) == Some(icon.content_type.as_str())
        }))
    .then_some(entry)
}

// Cache directories are dedicated to this service. Serialize writes and evictions,
// and only touch our .json files; at most 128 bounded entries remain on disk.
async fn persist_entry(path: &std::path::Path, key: &str, entry: &Entry) {
    let Some(parent) = path.parent() else {
        return;
    };
    if tokio::fs::create_dir_all(parent).await.is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(&(key, entry)) else {
        return;
    };
    if bytes.len() as u64 > MAX_DISK_ENTRY_BYTES {
        return;
    }
    let temp = path.with_extension("tmp");
    if tokio::fs::write(&temp, bytes).await.is_err() {
        return;
    }
    if tokio::fs::rename(&temp, path).await.is_err() {
        let _ = tokio::fs::remove_file(temp).await;
        return;
    }
    let Ok(mut dir) = tokio::fs::read_dir(parent).await else {
        return;
    };
    let mut files = Vec::new();
    while let Ok(Some(file)) = dir.next_entry().await {
        if file.file_name().to_string_lossy().starts_with("icon-")
            && file.path().extension().is_some_and(|ext| ext == "json")
        {
            if let Ok(metadata) = file.metadata().await {
                if metadata.is_file() && metadata.len() > MAX_DISK_ENTRY_BYTES {
                    let _ = tokio::fs::remove_file(file.path()).await;
                } else if metadata.is_file() {
                    files.push((
                        metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        file.path(),
                    ));
                }
            }
        }
    }
    files.sort_by_key(|(modified, _)| *modified);
    let excess = files.len().saturating_sub(MAX_CACHE_ENTRIES);
    for (_, old) in files.into_iter().take(excess) {
        let _ = tokio::fs::remove_file(old).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn unknown_service_returns_not_found() {
        let state = Arc::new(IconState::new(Arc::new(RwLock::new(Config::default()))));
        assert_eq!(
            icon(State(state), Path("missing".into())).await.status(),
            StatusCode::NOT_FOUND
        );
    }
    #[tokio::test]
    async fn local_override_is_served_without_scheduling_a_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("icon.png");
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(&path, bytes.into_inner()).unwrap();
        let mut config = Config::default();
        let mut site: crate::config::Site = serde_json::from_str(
            r#"{"id":"test","name":"Test","url":"https://example.com","tags":[]}"#,
        )
        .unwrap();
        site.icon_path = Some(path.to_string_lossy().into_owned());
        config.sites.push(site);
        let state = Arc::new(IconState::new(Arc::new(RwLock::new(config))));
        let result = icon(State(state.clone()), Path("test".into())).await;
        assert_eq!(result.headers()[header::CONTENT_TYPE], "image/png");
        assert!(state.pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn cached_miss_returns_shield_without_a_lookup() {
        let mut config = Config::default();
        config.sites.push(
            serde_json::from_str(
                r#"{"id":"test","name":"Test","url":"https://example.com","tags":[]}"#,
            )
            .unwrap(),
        );
        let state = Arc::new(IconState::new(Arc::new(RwLock::new(config))));
        state.cache.lock().await.insert(
            "test|https://example.com/favicon.ico|".into(),
            Entry {
                expires: now() + 60,
                icon: None,
            },
        );
        let result = icon(State(state.clone()), Path("test".into())).await;
        assert_eq!(result.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert!(state.pending.lock().await.is_empty());
    }

    #[tokio::test]
    async fn persisted_miss_is_loaded_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let key = "test|https://example.com/favicon.ico|";
        let entry = Entry {
            expires: now() + 60,
            icon: None,
        };
        std::fs::write(
            dir.path().join("icon-test.json"),
            serde_json::to_vec(&(key, entry)).unwrap(),
        )
        .unwrap();
        let mut config = Config::default();
        config.sites.push(
            serde_json::from_str(
                r#"{"id":"test","name":"Test","url":"https://example.com","tags":[]}"#,
            )
            .unwrap(),
        );
        let mut service = IconState::new(Arc::new(RwLock::new(config)));
        service.cache_dir = Some(dir.path().to_owned());
        let state = Arc::new(service);
        let _ = icon(State(state.clone()), Path("test".into())).await;
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if state.cache.lock().await.contains_key(key) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(state.cache.lock().await[key].icon.is_none());
    }

    #[tokio::test]
    async fn disk_cache_evicts_old_entries_and_preserves_unrelated_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("other.json"), b"keep").unwrap();
        let entry = Entry {
            expires: now() + 60,
            icon: None,
        };
        for i in 0..=MAX_CACHE_ENTRIES {
            persist_entry(&dir.path().join(format!("icon-{i}.json")), "key", &entry).await;
        }
        let count = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("icon-"))
            .count();
        assert_eq!(count, MAX_CACHE_ENTRIES);
        assert_eq!(
            std::fs::read(dir.path().join("other.json")).unwrap(),
            b"keep"
        );
    }

    #[tokio::test]
    async fn lookup_rejects_bad_responses_and_never_follows_redirects() {
        use axum::{Router, routing::get};
        let app = Router::new()
            .route("/large", get(|| async { vec![0_u8; MAX_ICON_BYTES + 1] }))
            .route(
                "/malformed",
                get(|| async { b"\x89PNG\r\n\x1a\ninvalid".to_vec() }),
            )
            .route(
                "/redirect",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, "http://169.254.169.254/")],
                        "",
                    )
                }),
            )
            .route(
                "/slow",
                get(|| async {
                    tokio::time::sleep(Duration::from_secs(4)).await;
                    "late"
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        for path in ["large", "malformed", "redirect", "slow"] {
            assert!(
                fetch_icon(&Url::parse(&format!("http://{addr}/{path}")).unwrap())
                    .await
                    .is_none(),
                "{path}"
            );
        }
        server.abort();
    }

    #[tokio::test]
    async fn discovery_success_is_cached_and_skips_favicon_fallback() {
        use axum::{Router, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let png = png.into_inner();
        let expected = png.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let app = Router::new()
            .route(
                "/discovery",
                get(move || {
                    let png = png.clone();
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        png
                    }
                }),
            )
            .fallback(get(|| async {
                panic!("favicon fallback should not be requested")
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut config = Config::default();
        config.sites.push(serde_json::from_value(serde_json::json!({"id":"test", "name":"Test", "url":format!("http://{addr}"), "tags":[], "icon_url":format!("http://{addr}/discovery")})).unwrap());
        let state = Arc::new(IconState::new(Arc::new(RwLock::new(config))));
        let first = icon(State(state.clone()), Path("test".into())).await;
        assert_eq!(first.headers()[header::CONTENT_TYPE], "image/svg+xml");
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !state.cache.lock().await.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let result = icon(State(state), Path("test".into())).await;
        assert_eq!(result.headers()[header::CONTENT_TYPE], "image/png");
        use http_body_util::BodyExt;
        assert_eq!(
            result
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            expected
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        server.abort();
    }

    #[tokio::test]
    async fn concurrent_misses_are_deduplicated_and_miss_survives_restart() {
        use axum::{Router, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let app = Router::new().fallback(get(move || {
            let counter = counter.clone();
            async move {
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(100)).await;
                StatusCode::NOT_FOUND
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut config = Config::default();
        config.sites.push(serde_json::from_value(serde_json::json!({"id":"test", "name":"Test", "url":format!("http://{addr}"), "tags":[], "icon_url":format!("http://{addr}/discovery")})).unwrap());
        let dir = tempfile::tempdir().unwrap();
        let config = Arc::new(RwLock::new(config));
        let mut service = IconState::new(config.clone());
        service.cache_dir = Some(dir.path().to_owned());
        let state = Arc::new(service);
        for _ in 0..10 {
            let result = tokio::time::timeout(
                Duration::from_millis(50),
                icon(State(state.clone()), Path("test".into())),
            )
            .await
            .unwrap();
            assert_eq!(result.headers()[header::CONTENT_TYPE], "image/svg+xml");
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !state.cache.lock().await.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        let mut service = IconState::new(config);
        service.cache_dir = Some(dir.path().to_owned());
        let restarted = Arc::new(service);
        let _ = icon(State(restarted.clone()), Path("test".into())).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !restarted.cache.lock().await.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        server.abort();
    }

    #[tokio::test]
    async fn concurrent_fetches_respect_global_limit() {
        use axum::{Router, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let app = Router::new().fallback(get({
            let active = active.clone();
            let maximum = maximum.clone();
            move || {
                let active = active.clone();
                let maximum = maximum.clone();
                async move {
                    let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                    maximum.fetch_max(current, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    StatusCode::NOT_FOUND
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let mut config = Config::default();
        for i in 0..8 {
            config.sites.push(serde_json::from_value(serde_json::json!({"id":format!("site{i}"), "name":"Test", "url":format!("http://{addr}"), "tags":[]})).unwrap());
        }
        let state = Arc::new(IconState::new(Arc::new(RwLock::new(config))));
        for i in 0..8 {
            let _ = icon(State(state.clone()), Path(format!("site{i}"))).await;
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if state.cache.lock().await.len() == 8 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(maximum.load(Ordering::SeqCst), 4);
        server.abort();
    }

    #[test]
    fn rejects_private_destinations_and_svg() {
        assert!(favicon_url("http://127.0.0.1/").is_some());
        assert!(!is_allowed_literal("169.254.169.254".parse().unwrap()));
        assert_eq!(image_type(b"\x89PNG\r\n\x1a\nexample"), None);
        assert!(!is_public_ip("169.254.169.254".parse().unwrap()));
        assert_eq!(image_type(b"<svg onload=alert(1)>"), None);
    }
}
