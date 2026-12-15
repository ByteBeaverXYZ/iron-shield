//! Server-rendered dashboard with one connected render per browser tab.
use crate::config::Site;
use crate::uptime::{UptimeHistory, UptimeState, UptimeStatus, snapshot_current_histories};
use std::{collections::HashMap, sync::Arc, time::Duration};
use topcoat::{
    Result,
    context::{Cx, context},
    router::{Router, page},
    runtime::{RuntimeLayer, connected},
    view::{View, component, emit, live, view},
};

pub fn dashboard(state: Arc<UptimeState>) -> Router {
    Router::builder()
        .with(state)
        .page(home)
        .page(settings_page)
        .route(update_settings)
        .layer(RuntimeLayer::new())
        .build()
}

#[page("/")]
async fn home(cx: &Cx) -> Result<impl View> {
    let state = context::<Arc<UptimeState>>(cx);
    let config = state
        .config
        .read()
        .map_err(|_| std::io::Error::other("config lock"))?
        .clone();
    let mut sites = config.sites;
    sites.sort_by(|a, b| {
        a.section
            .cmp(&b.section)
            .then_with(|| b.pinned.cmp(&a.pinned))
            .then_with(|| a.order.cmp(&b.order))
    });
    let query = topcoat::runtime::signal(cx, String::new);
    Ok(view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                <link rel="icon" href="/static/favicon.svg">
                <link rel="stylesheet" href="/static/main.css">
                <script type="module" src="/static/topcoat.js" data-topcoat-usize-bits=(usize::BITS)></script>
                <title>(config.site_name)</title>
            </head>
            <body>
                <main id="main-content">
                    <header class="controls">
                        <input type="search" aria-label="Search services and tags" placeholder="Search services and tags"
                            @input=$(|e: topcoat::runtime::Event| query.set(e.target.value))>
                        <a href="/settings">"Settings"</a>
                    </header>
                    <div id="sites" role="list" aria-label="Monitored sites">
                        (live! {
                            let mut updates = state.updates.subscribe();
                            loop {
                                let snapshot: HashMap<_, _> = snapshot_current_histories(state)
                                    .into_iter().map(|item| (item.site_id.clone(), item)).collect();
                                let token = emit! {
                                    for (i, site) in sites.iter().enumerate() {
                                        if !site.section.is_empty() && (i == 0 || sites[i-1].section != site.section) {
                                            <h2>(site.section.as_str())</h2>
                                        }
                                        site_card(site: site, info: snapshot.get(&site.id), query: &query)
                                    }
                                }?;
                                if !connected(cx) { break Ok(token); }
                                tokio::select! {
                                    () = state.shutdown_token.cancelled() => break Ok(token),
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
    let icon = url::form_urlencoded::Serializer::new("/api/icon?".to_string())
        .append_pair("site", &site.name)
        .finish();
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

#[page("/settings")]
async fn settings_page(cx: &Cx) -> Result<impl View> {
    let state = context::<Arc<UptimeState>>(cx);
    let config = state
        .config
        .read()
        .map_err(|_| std::io::Error::other("config lock"))?
        .clone();
    let mut payload = serde_json::to_value(&config)?;
    payload["clock"] = config.clock.to_string().into();
    let settings = serde_json::to_string_pretty(&payload)?;
    Ok(view! {
        <!DOCTYPE html>
        <html lang="en">
            <head>
                <meta charset="utf-8">
                <meta name="viewport" content="width=device-width, initial-scale=1">
                <title>"Settings"</title>
                <link rel="stylesheet" href="/static/main.css">
            </head>
            <body>
                <main>
                    <form method="post" action="/settings" class="config-editor">
                        <label for="settings">"Dashboard settings (JSON5)"</label>
                        <textarea id="settings" name="settings" rows="26" spellcheck="false">(settings)</textarea>
                        <div class="controls"><a href="/">"Cancel"</a><button type="submit">"Save settings"</button></div>
                    </form>
                </main>
            </body>
        </html>
    })
}

#[derive(serde::Deserialize)]
struct Editor {
    settings: String,
}

#[topcoat::router::route(POST "/settings")]
async fn update_settings(
    cx: &Cx,
    form: topcoat::router::content::Form<Editor>,
) -> Result<(topcoat::router::StatusCode, String)> {
    use axum::response::IntoResponse;
    use topcoat::router::{StatusCode, error::see_other};
    let payload: crate::settings::ConfigUpdate = match json5::from_str(&form.0.settings) {
        Ok(value) => value,
        Err(err) => return Ok((StatusCode::BAD_REQUEST, err.to_string())),
    };
    if let Err(err) = payload.validate() {
        return Ok((StatusCode::BAD_REQUEST, err.to_string()));
    }
    let state = context::<Arc<UptimeState>>(cx);
    let response =
        crate::settings::save_config(axum::extract::State(Arc::clone(state)), axum::Json(payload))
            .await
            .into_response();
    if response.status().is_success() {
        return Err(see_other("/").into());
    }
    Ok((
        response.status(),
        "Could not save the configuration".to_string(),
    ))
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
            site_name: site_name.to_string(),
            clock,
            opentelemetry_endpoint: None,
            sites: vec![Site {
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
    async fn settings_form_saves_and_redirects_to_dashboard() {
        use topcoat::router::Body;
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut state = build_state(build_config("Original", Clock::Hour24));
        Arc::get_mut(&mut state).unwrap().config_file_path = file.path().into();
        let app = dashboard(Arc::clone(&state));
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "settings",
                r#"{site_name: "Changed", clock: "24hour", sites: []}"#,
            )
            .finish();
        let request = axum::http::Request::post("/settings")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        let response = app.handle(request).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(response.headers()["location"], "/");
        assert_eq!(state.config.read().unwrap().site_name, "Changed");
    }
}
