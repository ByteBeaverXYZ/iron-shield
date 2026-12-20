//! Server-rendered dashboard with one connected render per browser tab.
use crate::config::Site;
use crate::uptime::{UptimeHistory, UptimeState, UptimeStatus, snapshot_current_histories};
use std::{collections::HashMap, sync::Arc, time::Duration};
use topcoat::{
    Result,
    context::{Cx, context},
    router::{Router, content::Form, header, page, response::response_headers},
    runtime::{RuntimeLayer, connected},
    view::{View, component, emit, live, view},
};

pub fn dashboard(state: Arc<UptimeState>) -> Router {
    dashboard_with_inventory(state, None)
}

pub fn dashboard_with_inventory(
    state: Arc<UptimeState>,
    inventory: Option<Arc<crate::nebula::Inventory>>,
) -> Router {
    Router::builder()
        .with(state)
        .with(inventory)
        .page(home)
        .route(change_theme)
        .layer(RuntimeLayer::new())
        .build()
}

#[page("/")]
async fn home(cx: &Cx, filters: Form<HashMap<String, String>>) -> Result<impl View> {
    let theme = selected_theme(cx);
    response_headers(cx).append(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("private, no-store"),
    );
    let state = context::<Arc<UptimeState>>(cx);
    let inventory = context::<Option<Arc<crate::nebula::Inventory>>>(cx);
    let peer = topcoat::router::request::remote_addr(cx);
    let config = state
        .config
        .read()
        .map_err(|_| std::io::Error::other("config lock"))?
        .clone();
    let show_warning = crate::settings::settings_token(&state.config_file_path).is_none()
        && std::env::var("IRON_HIDE_SETTINGS_TOKEN_WARNING").as_deref() != Ok("true");
    let mut sites: Vec<Site> = match (inventory.as_ref(), peer) {
        (Some(inventory), Some(peer)) => {
            crate::nebula::visible_sites(&inventory.resolve_peer(peer), &config.sites)
                .into_iter()
                .cloned()
                .collect()
        }
        _ => config.sites.clone(),
    };
    sites.sort_by(|a, b| {
        a.section
            .cmp(&b.section)
            .then_with(|| b.pinned.cmp(&a.pinned))
            .then_with(|| a.order.cmp(&b.order))
    });
    let tags: std::collections::BTreeSet<_> = sites
        .iter()
        .flat_map(|site| site.tags.iter().cloned())
        .collect();
    let active_tag = filters.get("tag").cloned().unwrap_or_default();
    if !active_tag.is_empty() {
        sites.retain(|site| site.tags.contains(&active_tag));
    }
    let query = topcoat::runtime::signal(cx, || filters.get("q").cloned().unwrap_or_default());
    let card_query = query.clone();
    let card_tag = active_tag.clone();
    // Native popover handles focus, Escape and outside clicks. HTML access keys require modifiers.
    let shortcut = "if(event.key==='/' && !event.repeat && !event.isComposing && !event.ctrlKey && !event.metaKey && !event.altKey && !event.target.closest('input,textarea,select,[contenteditable]')){event.preventDefault();document.getElementById('filters').showPopover();document.getElementById('search').focus()}";
    Ok(view! {
        <!DOCTYPE html>
        <html lang="en" data-theme=(theme)>
            <head>
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                <link rel="icon" type="image/svg+xml" href="/favicon.svg">
                <link rel="stylesheet" href="/static/main.css">
                <script type="module" src="/static/topcoat.js" data-topcoat-usize-bits=(usize::BITS)></script>
                <title>(config.site_name)</title>
            </head>
            <body onkeydown=(shortcut)>
                <main id="main-content">
                    if show_warning { <p role="status">"No settings token is configured, so changes are disabled"</p> }
                    <div id="sites" role="list" aria-label="Monitored sites">
                        (live! {
                            let mut updates = state.updates.subscribe();
                            loop {
                                let current_sites = state.config.read().map_err(|_| std::io::Error::other("config lock"))?.sites.clone();
                                let mut sites: Vec<Site> = match (inventory.as_ref(), peer) {
                                    (Some(inventory), Some(peer)) => crate::nebula::visible_sites(&inventory.resolve_peer(peer), &current_sites).into_iter().cloned().collect(),
                                    _ => current_sites,
                                };
                                sites.sort_by(|a, b| a.section.cmp(&b.section).then_with(|| b.pinned.cmp(&a.pinned)).then_with(|| a.order.cmp(&b.order)));
                                if !card_tag.is_empty() { sites.retain(|site| site.tags.contains(&card_tag)); }
                                let snapshot: HashMap<_, _> = snapshot_current_histories(state)
                                    .into_iter().map(|item| (item.site_id.clone(), item)).collect();
                                let token = emit! {
                                    for (i, site) in sites.iter().enumerate() {
                                        if !site.section.is_empty() && (i == 0 || sites[i-1].section != site.section) {
                                            <h2>(site.section.as_str())</h2>
                                        }
                                        site_card(site: site, info: snapshot.get(&site.id), query: &card_query)
                                    }
                                }?;
                                if !connected(cx) { break Ok(token); }
                                tokio::select! {
                                    () = state.shutdown_token.cancelled() => break Ok(token),
                                    () = tokio::time::sleep(Duration::from_secs(1)) => {},
                                    event = updates.recv() => {
                                        if matches!(event, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                                            break Ok(token);
                                        }
                                    }
                                }
                                // Collapse simultaneous probes. Subscribe before reading the
                                // next snapshot so even lagging tabs resume at current state.
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                updates = updates.resubscribe();
                            }
                        })
                    </div>
                    <p class="empty-search" role="status">"No matching services. " <a href="/">"Clear filters"</a></p>
                    <footer class="dashboard-footer" aria-label="Dashboard controls">
                        <button class="footer-action" type="button" popovertarget="filters" aria-keyshortcuts="/">
                            <svg aria-hidden="true" viewBox="0 0 24 24" width="18" height="18">
                                <path d="M4 6h16M7 12h10m-7 6h4" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round"></path>
                            </svg>
                            "Search & filter"
                            <kbd aria-hidden="true">"/"</kbd>
                        </button>
                        <form method="post" action="/theme" class="theme-switch" aria-label="Color theme">
                            <input type="hidden" name="q" :value=$(query.get())>
                            <input type="hidden" name="tag" value=(active_tag.as_str())>
                            for (mode, name, path) in [
                                ("dark","Dark","M20.5 14a9 9 0 0 1-10.5-10.5A9 9 0 1 0 20.5 14Z"),
                                ("system","System","M4 4h16a2 2 0 0 1 2 2v9a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2ZM12 17v4m-4 0h8"),
                                ("light","Light","M16 12a4 4 0 1 1-8 0 4 4 0 1 1 8 0ZM12 2v2m0 16v2M2 12h2m16 0h2M5 5l1.5 1.5m11 11L19 19M5 19l1.5-1.5m11-11L19 5")
                            ] {
                                <button name="theme" value=(mode) type="submit" title=(name) aria-label=(name)
                                    aria-pressed=(if theme == mode { "true" } else { "false" })>
                                    <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor"
                                        stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                                        <path d=(path)></path>
                                    </svg>
                                </button>
                            }
                        </form>
                        <span class="dashboard-version">"v" (env!("CARGO_PKG_VERSION")) " · " <a href="https://github.com/gavdaly/iron-shield">"GitHub"</a> " · " (env!("IRON_SHIELD_REVISION"))</span>
                    </footer>
                    <section id="filters" popover="auto" aria-label="Search and filter">
                        <form action="/" method="get" role="search">
                            <div class="filter-heading">
                                <label for="search">"Search & filter"</label>
                                <button type="button" popovertarget="filters" popovertargetaction="hide" aria-label="Close search">"×"</button>
                            </div>
                            <input id="search" type="search" name="q" placeholder="Search services and tags" autocomplete="off" autofocus=(true)
                                :value=$(query.get()) @input=$(|e: topcoat::runtime::Event| query.set(e.target.value))>
                            if !tags.is_empty() {
                                <label for="tag">"Tag"</label>
                                <select name="tag" id="tag">
                                    <option value="">"All tags"</option>
                                    for tag in &tags {
                                        <option value=(tag.as_str()) selected=(tag.as_str()==active_tag)>(tag.as_str())</option>
                                    }
                                </select>
                            }
                            <div class="filter-actions">
                                <a href="/">"Clear filters"</a>
                                <button class="primary" type="submit">"Apply"</button>
                            </div>
                        </form>
                    </section>
                </main>
            </body>
        </html>
    })
}

fn label(status: UptimeStatus) -> &'static str {
    match status {
        UptimeStatus::Up => "Up",
        UptimeStatus::Down => "Down",
        UptimeStatus::Disabled => "Paused",
        UptimeStatus::Loading => "Checking",
        UptimeStatus::Unknown => "Unknown",
        UptimeStatus::Stale => "Stale",
    }
}

#[component]
async fn site_card(
    cx: &Cx,
    site: &Site,
    info: Option<&UptimeHistory>,
    query: &topcoat::runtime::Signal<String>,
) -> Result<impl View> {
    let status = info.map_or(UptimeStatus::Unknown, |v| v.status);
    let slug = format!("{status:?}").to_lowercase();
    let search = format!(
        "{} {} {} {}",
        site.name,
        site.short_label.as_deref().unwrap_or_default(),
        site.aliases.join(" "),
        site.tags.join(" ")
    );
    let search = format!("{search} {}", search.to_lowercase());
    let icon = format!("/icons/{}", site.id);
    let history = info.map_or(&[][..], |v| v.history.as_slice());
    let average = history
        .iter()
        .filter_map(|v| v.response_time_ms)
        .fold((0u128, 0u128), |(sum, n), v| (sum + u128::from(v), n + 1));
    let percent = info
        .filter(|_| {
            history
                .iter()
                .any(|v| matches!(v.status, UptimeStatus::Up | UptimeStatus::Down))
        })
        .map_or_else(
            || "--".to_string(),
            |v| format!("{:.1}%", v.uptime_percentage),
        );
    Ok(view! {
        <div class="site-card" role="listitem" data-site-id=(site.id.as_str()) data-status=(slug.as_str())
             :hidden=$(!search.contains(query.get().trim()))>
            <a class="site-name" href=(site.url.as_str())>
                <span class="site-icon"><img class="site-favicon" src=(icon) alt=""></span>
                <span class="site-name-label">(site.short_label.as_deref().unwrap_or(&site.name))</span>
            </a>
            <ul class="tags tags-inline">
                for tag in &site.tags { <li class="tag">(tag.as_str())</li> }
            </ul>
            if !site.launcher_only {
                <div class="uptime-history" role="img" aria-label=(format!("Last {} checks for {}", history.len(),site.name))>
                    if history.is_empty() { <span class="uptime-history-placeholder">"No history yet"</span> }
                    for entry in history {
                        <span class="history-bar-wrapper">
                            <span class=(format!("history-bar {:?}",entry.status).to_lowercase())
                                title=(sample_title(entry))></span>
                        </span>
                    }
                </div>
                <div class=(format!("uptime {slug}")) role="status">
                    <span class="status-text">(label(status))</span>
                    <div class="uptime-details">
                        <span class="uptime-percentage">"Uptime " (percent)</span>
                        <span class="avg-response-time">"Avg " (average.0.checked_div(average.1).map_or_else(||"--".to_owned(),|v|v.to_string())) " ms"</span>
                    </div>
                </div>
            }
        </div>
    })
}

fn sample_title(entry: &crate::uptime::HistoryEntry) -> String {
    use crate::uptime::ProbeFailure;
    let reason = match entry.failure {
        Some(ProbeFailure::Timeout) => "Timed out",
        Some(ProbeFailure::Connection) => "Connection failed",
        Some(ProbeFailure::HttpStatus) => "HTTP error",
        Some(ProbeFailure::Other) => "Request failed",
        None => label(entry.status),
    };
    let latency = entry
        .response_time_ms
        .map_or_else(String::new, |v| format!(" · {v} ms"));
    let time = chrono::DateTime::from_timestamp(entry.timestamp.try_into().unwrap_or_default(), 0)
        .map_or_else(String::new, |time| time.to_rfc2822());
    format!("{reason}{latency} · {time}")
}

fn selected_theme(cx: &Cx) -> &'static str {
    topcoat::router::request::headers(cx)
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .find_map(|cookie| match cookie.trim() {
            "iron_theme=light" => Some("light"),
            "iron_theme=system" => Some("system"),
            "iron_theme=dark" => Some("dark"),
            _ => None,
        })
        .unwrap_or("dark")
}

#[topcoat::router::route(POST "/theme")]
async fn change_theme(
    cx: &Cx,
    fields: Form<HashMap<String, String>>,
) -> Result<topcoat::router::error::SeeOther> {
    let mode = match fields.get("theme").map(String::as_str) {
        Some(mode @ ("dark" | "system" | "light")) => mode,
        _ => return Err(topcoat::router::error::bad_request("Unknown theme").into()),
    };
    response_headers(cx).append(
        header::SET_COOKIE,
        format!("iron_theme={mode}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax").parse()?,
    );
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    for key in ["q", "tag"] {
        if let Some(value) = fields.get(key).filter(|v| !v.is_empty()) {
            params.append_pair(key, value);
        }
    }
    let query = params.finish();
    Ok(topcoat::router::error::see_other(if query.is_empty() {
        "/".to_string()
    } else {
        format!("/?{query}")
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Clock, Config, Site};
    use axum::http::StatusCode;
    use http_body_util::BodyExt;
    use std::collections::HashMap;
    use std::sync::RwLock;
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    /// Helper function to build a configuration for testing
    ///
    /// Creates a simple configuration with a given site name and clock format,
    /// including a single example site for testing purposes.
    ///
    /// # Arguments
    ///
    /// * `site_name` - The name to use for the test site
    /// * `clock` - The clock format to use in the test configuration
    ///
    /// # Returns
    ///
    /// Returns a `Config` instance suitable for testing
    fn build_config(site_name: &str, clock: Clock) -> Config {
        Config {
            settings_token: None,
            site_name: site_name.to_string(),
            clock,
            opentelemetry_endpoint: None,
            sites: vec![Site {
                access_groups: vec![],
                icon_path: None,
                icon_url: None,
                launcher_only: false,
                section: String::new(),
                pinned: false,
                order: 0,
                short_label: None,
                aliases: vec![],
                id: "Docs".to_string(),
                name: "Docs".to_string(),
                url: "https://docs.example.com".to_string(),
                probe_url: None,
                category: "Reference".to_string(),
                tags: vec!["docs".to_string()],
                monitor_interval_secs: crate::config::DEFAULT_MONITOR_INTERVAL_SECS,
                disabled: false,
                uptime_percentage: 99.9,
            }],
        }
    }

    /// Helper function to build an uptime state for testing
    ///
    /// Creates an uptime state containing the given configuration wrapped in
    /// the necessary Arc and `RwLock` structures for sharing between threads.
    ///
    /// # Arguments
    ///
    /// * `config` - The configuration to wrap in the uptime state
    ///
    /// # Returns
    ///
    /// Returns an `Arc<UptimeState>` instance suitable for testing
    fn build_state(config: Config) -> Arc<UptimeState> {
        let (shutdown_events, _) = broadcast::channel(1);
        Arc::new(UptimeState {
            config: Arc::new(RwLock::new(config)),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: std::sync::RwLock::new(std::collections::HashMap::new()),
            config_file_path: std::path::PathBuf::from("test-config.json5"),
            shutdown_events,
            updates: broadcast::channel(32).0,
            shutdown_token: CancellationToken::new(),
        })
    }

    async fn render(config: Config) -> String {
        let response = dashboard(build_state(config))
            .handle(
                axum::http::Request::builder()
                    .uri("/")
                    .body(topcoat::router::Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        String::from_utf8(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn renders_site_name_icons_and_runtime() {
        let rendered = render(build_config("Test Dashboard", Clock::Hour12)).await;
        assert!(rendered.contains("<title>Test Dashboard</title>"));
        assert!(rendered.contains("https://docs.example.com"));
        assert!(rendered.contains("site-icon"));
        assert!(rendered.contains("site-favicon"));
        assert!(rendered.contains("/static/topcoat.js"));
        assert!(rendered.contains("::topcoat::connect"));
    }

    #[tokio::test]
    async fn dashboard_filters_recognized_peers_and_leaves_unknown_peers_unfiltered() {
        let mut config = build_config("Dashboard", Clock::None);
        config.sites[0].access_groups = vec!["family".into()];
        let mut other = config.sites[0].clone();
        other.id = "private".into();
        other.url = "https://private.example.com".into();
        other.access_groups = vec!["admin".into()];
        config.sites.push(other);
        let inventory = Arc::new(crate::nebula::Inventory::new(Duration::from_secs(60)));
        let host: crate::nebula::Host = serde_json::from_str(r#"{"id":"h","name":"host","networkID":"n","ipAddresses":["100.64.0.1"],"tags":["iron:family"],"isBlocked":false}"#).unwrap();
        inventory.replace(vec![host]).unwrap();
        let app = dashboard_with_inventory(build_state(config), Some(inventory));
        for (ip, visible) in [("100.64.0.1:1234", false), ("100.64.0.9:1234", true)] {
            let request = axum::http::Request::get("/")
                .extension(topcoat::router::RemoteAddr(ip.parse().unwrap()))
                .body(topcoat::router::Body::empty())
                .unwrap();
            let bytes = app
                .handle(request)
                .await
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes();
            let html = std::str::from_utf8(&bytes).unwrap();
            assert!(html.contains("https://docs.example.com"));
            assert_eq!(html.contains("https://private.example.com"), visible);
        }
    }

    #[tokio::test]
    async fn uptime_stream_updates_when_peer_tags_change() {
        use axum::response::IntoResponse;
        let mut config = build_config("Dashboard", Clock::None);
        config.sites[0].access_groups = vec!["family".into()];
        let state = build_state(config);
        state
            .history
            .write()
            .unwrap()
            .insert("Docs".into(), std::collections::VecDeque::new());
        let inventory = Arc::new(crate::nebula::Inventory::new(Duration::from_secs(60)));
        let mut host: crate::nebula::Host = serde_json::from_str(r#"{"id":"h","name":"host","networkID":"n","ipAddresses":["100.64.0.1"],"tags":["iron:family"],"isBlocked":false}"#).unwrap();
        inventory.replace(vec![host.clone()]).unwrap();
        let stream = crate::uptime::filtered_uptime_stream(
            axum::extract::State(state),
            axum::Extension(Some(Arc::clone(&inventory))),
            Some(axum::Extension(axum::extract::ConnectInfo(
                "100.64.0.1:1234".parse().unwrap(),
            ))),
        )
        .await;
        let mut body = stream.into_response().into_body();
        let first = body.frame().await.unwrap().unwrap().into_data().unwrap();
        assert!(std::str::from_utf8(&first).unwrap().contains("Docs"));
        host.tags.clear();
        inventory.replace(vec![host]).unwrap();
        let second = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        assert!(!std::str::from_utf8(&second).unwrap().contains("Docs"));
    }

    #[tokio::test]
    async fn escapes_site_names() {
        let mut config = build_config("Dashboard", Clock::None);
        config.sites[0].name = r#"Docs " <sample>"#.into();
        let html = render(config).await;
        assert!(html.contains(r#"<span class="site-name-label">Docs " &lt;sample&gt;</span>"#));
        // Attribute values escape the delimiter, while text nodes escape angle brackets.
        assert!(html.contains("Last 0 checks for Docs &quot; <sample>"));
        assert!(!html.contains(r#"Last 0 checks for Docs " <sample>"#));
    }

    #[tokio::test]
    async fn launcher_only_renders_link_without_monitoring_controls() {
        let mut config = build_config("Dashboard", Clock::None);
        config.sites[0].launcher_only = true;
        config.sites[0].section = "Work".into();
        config.sites[0].aliases = vec!["manual".into()];
        let html = render(config).await;
        assert!(html.contains("https://docs.example.com"));
        assert!(html.contains("manual"));
        assert!(html.contains("<h2>Work</h2>"));
        assert!(!html.contains("uptime-history"));
    }

    #[tokio::test]
    async fn theme_is_saved_for_this_browser_and_keeps_filters() {
        use topcoat::router::Body;
        let app = dashboard(build_state(build_config("Dashboard", Clock::None)));
        let request = axum::http::Request::post("/theme")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("theme=system&q=docs&tag=work"))
            .unwrap();
        let response = app.handle(request).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], "/?q=docs&tag=work");
        assert!(
            response.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .starts_with("iron_theme=system;")
        );
        let request = axum::http::Request::get("/")
            .header("cookie", "iron_theme=system")
            .body(Body::empty())
            .unwrap();
        let body = app
            .handle(request)
            .await
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let html = std::str::from_utf8(&body).unwrap();
        assert!(html.contains(r#"data-theme="system""#));
        assert!(html.contains(r#"popovertarget="filters""#));
        assert!(!html.contains("/settings"));
    }
}
