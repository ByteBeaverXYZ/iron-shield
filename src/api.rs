//! Agent-friendly configuration API.
use crate::{
    config::{Config, Site},
    uptime::UptimeState,
};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

static WRITES: Mutex<()> = Mutex::new(());
const SITE_FIELDS: &[&str] = &[
    "id",
    "name",
    "url",
    "access_groups",
    "icon_path",
    "icon_url",
    "probe_url",
    "launcher_only",
    "section",
    "pinned",
    "order",
    "short_label",
    "aliases",
    "category",
    "tags",
    "monitor_interval_secs",
    "disabled",
];
const SETTINGS_FIELDS: &[&str] = &["site_name", "opentelemetry_endpoint"];

fn error(status: StatusCode, message: &'static str) -> Response {
    (status, Json(json!({"error": message}))).into_response()
}
fn bad() -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"valid":false,"error":"Invalid configuration", "errors":[{"field":"body","message":"Invalid or unsupported input"}]}))).into_response()
}
fn invalid_json(error: &serde_json::Error) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"valid":false,"error":"Invalid configuration", "errors":[{"field":"body","message":error.to_string()}]}))).into_response()
}
fn internal() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Could not save configuration",
    )
}
fn settings(config: &Config) -> Value {
    json!({"site_name":config.site_name, "opentelemetry_endpoint":config.opentelemetry_endpoint})
}
fn valid(config: &Config) -> bool {
    let mut ids = HashSet::new();
    !config.site_name.trim().is_empty()
        && config
            .opentelemetry_endpoint
            .as_ref()
            .is_none_or(|s| !s.trim().is_empty() && url::Url::parse(s).is_ok())
        && config.sites.iter().all(|site| {
            crate::config::valid_site_id(&site.id)
                && ids.insert(&site.id)
                && !site.name.trim().is_empty()
                && url::Url::parse(&site.url).is_ok()
                && site
                    .probe_url
                    .as_deref()
                    .is_none_or(crate::config::valid_probe_url)
                && site.monitor_interval_secs >= crate::config::MIN_MONITOR_INTERVAL_SECS
        })
}
fn validation_errors(config: &Config) -> Vec<Value> {
    let mut errors = Vec::new();
    let mut add =
        |field: String, message: &str| errors.push(json!({"field":field,"message":message}));
    if config.site_name.trim().is_empty() {
        add("site_name".into(), "must not be empty");
    }
    if config
        .opentelemetry_endpoint
        .as_ref()
        .is_some_and(|s| s.trim().is_empty() || url::Url::parse(s).is_err())
    {
        add(
            "opentelemetry_endpoint".into(),
            "must be a valid URL or null",
        );
    }
    let mut ids = HashSet::new();
    for (i, site) in config.sites.iter().enumerate() {
        let field = |name: &str| format!("sites[{i}].{name}");
        if !crate::config::valid_site_id(&site.id) {
            add(field("id"), "invalid service ID");
        }
        if !ids.insert(&site.id) {
            add(field("id"), "duplicate service ID");
        }
        if site.name.trim().is_empty() {
            add(field("name"), "must not be empty");
        }
        if url::Url::parse(&site.url).is_err() {
            add(field("url"), "must be a valid URL");
        }
        if site
            .probe_url
            .as_deref()
            .is_some_and(|s| !crate::config::valid_probe_url(s))
        {
            add(field("probe_url"), "must be a valid probe URL");
        }
        if site.monitor_interval_secs < crate::config::MIN_MONITOR_INTERVAL_SECS {
            add(
                field("monitor_interval_secs"),
                "must be at least 11 seconds",
            );
        }
    }
    errors
}
fn validation_response(config: &Config) -> Response {
    let errors = validation_errors(config);
    let status = if errors.is_empty() {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (
        status,
        Json(json!({"valid":errors.is_empty(), "errors":errors})),
    )
        .into_response()
}
pub async fn validate_config(
    body: Result<Json<crate::settings::ConfigUpdate>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(update) = match body {
        Ok(value) => value,
        Err(axum::extract::rejection::JsonRejection::JsonDataError(error)) => {
            return (StatusCode::BAD_REQUEST, Json(json!({"valid":false,"error":"Invalid configuration", "errors":[{"field":"body","message":error.body_text()}]}))).into_response();
        }
        Err(_) => return bad(),
    };
    // Mirror the fields accepted by the whole-configuration save handler.
    // Requests are body-size limited by Axum. Keep the initial allocation small
    // even when a valid request contains many services; the vector can grow.
    let mut sites = Vec::with_capacity(update.sites.len().min(256));
    for site in &update.sites {
        let id = if site.id.is_empty() {
            let Ok(id) = crate::config::new_site_id() else {
                return internal();
            };
            id
        } else {
            site.id.clone()
        };
        sites.push(Site {
            id,
            name: site.name.clone(),
            url: site.url.clone(),
            probe_url: site.probe_url.clone(),
            launcher_only: site.launcher_only,
            section: site.section.clone(),
            pinned: site.pinned,
            order: site.order,
            short_label: site.short_label.clone(),
            aliases: site.aliases.clone(),
            category: site.category.clone(),
            tags: site.tags.clone(),
            monitor_interval_secs: site.monitor_interval_secs,
            disabled: site.disabled,
            access_groups: Vec::new(),
            icon_path: None,
            icon_url: None,
            uptime_percentage: 0.0,
        });
    }
    let config = Config {
        settings_token: None,
        site_name: update.site_name.clone(),
        opentelemetry_endpoint: update.opentelemetry_endpoint.clone(),
        sites,
    };
    if !validation_errors(&config).is_empty() {
        return validation_response(&config);
    }
    if let Err(error) = update.validate() {
        return (StatusCode::BAD_REQUEST, Json(json!({"valid":false,"errors":[{"field":"configuration","message":error.to_string()}]}))).into_response();
    }
    validation_response(&config)
}
pub async fn validate_create(
    State(state): State<Arc<UptimeState>>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else { return bad() };
    let Ok(mut body) = body_object(body, SITE_FIELDS) else {
        return bad();
    };
    if !body.contains_key("id") {
        let Ok(id) = crate::config::new_site_id() else {
            return internal();
        };
        body.insert("id".into(), json!(id));
    }
    let site = match serde_json::from_value::<Site>(Value::Object(body)) {
        Ok(site) => site,
        Err(error) => return invalid_json(&error),
    };
    let Ok(config) = state.config.read() else {
        return internal();
    };
    if config.sites.iter().any(|existing| existing.id == site.id) {
        return (StatusCode::CONFLICT, Json(json!({"valid":false,"error":"Service ID already exists", "errors":[{"field":"id","message":"already exists"}]}))).into_response();
    }
    let mut config = config.clone();
    config.sites.push(site);
    validation_response(&config)
}
pub async fn validate_update(
    State(state): State<Arc<UptimeState>>,
    Path(id): Path<String>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else { return bad() };
    let Ok(patch) = body_object(body, SITE_FIELDS) else {
        return bad();
    };
    if patch.contains_key("id") {
        return bad();
    }
    let Ok(config) = state.config.read() else {
        return internal();
    };
    let mut config = config.clone();
    let Some(site) = config.sites.iter_mut().find(|site| site.id == id) else {
        return error(StatusCode::NOT_FOUND, "Service not found");
    };
    let Ok(mut value) = serde_json::to_value(&*site) else {
        return internal();
    };
    let Some(object) = value.as_object_mut() else {
        return internal();
    };
    object.extend(patch);
    let updated = match serde_json::from_value::<Site>(value) {
        Ok(site) => site,
        Err(error) => return invalid_json(&error),
    };
    *site = updated;
    validation_response(&config)
}
fn body_object(
    body: Value,
    fields: &[&str],
) -> Result<serde_json::Map<String, Value>, Box<Response>> {
    let Value::Object(body) = body else {
        return Err(Box::new(bad()));
    };
    if body.keys().any(|key| !fields.contains(&key.as_str())) {
        return Err(Box::new(bad()));
    }
    Ok(body)
}
fn persist(state: &UptimeState, config: &Config) -> Result<(), Box<Response>> {
    if !valid(config) {
        return Err(Box::new(validation_response(config)));
    }
    let path = &state.config_file_path;
    let contents = if path.extension().is_some_and(|ext| ext == "toml") {
        toml::to_string_pretty(config).map_err(|_| internal())?
    } else {
        json5::to_string(config).map_err(|_| internal())?
    };
    let suffix = crate::config::new_site_id().map_err(|_| internal())?;
    let temp = path.with_extension(format!("iron-shield-{suffix}.tmp"));
    let result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        if let Ok(metadata) = std::fs::metadata(path) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
        return Err(Box::new(internal()));
    }
    Ok(())
}
fn mutate<F>(state: &UptimeState, f: F) -> Response
where
    F: FnOnce(&mut Config) -> Result<(StatusCode, Value), Box<Response>>,
{
    let Ok(_lock) = WRITES.lock() else {
        return internal();
    };
    let Ok(mut config) = state.config.write() else {
        return internal();
    };
    let mut next = config.clone();
    let (status, body) = match f(&mut next) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    if let Err(response) = persist(state, &next) {
        return *response;
    }
    *config = next;
    drop(config);
    let _ = state
        .updates
        .send(crate::uptime::snapshot_current_histories(state));
    if status == StatusCode::NO_CONTENT {
        status.into_response()
    } else {
        (status, Json(body)).into_response()
    }
}

pub async fn get_settings(State(state): State<Arc<UptimeState>>) -> Response {
    state
        .config
        .read()
        .map_or_else(|_| internal(), |c| Json(settings(&c)).into_response())
}
pub async fn patch_settings(
    State(state): State<Arc<UptimeState>>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else { return bad() };
    let patch = match body_object(body, SETTINGS_FIELDS) {
        Ok(patch) => patch,
        Err(err) => return *err,
    };
    mutate(&state, |config| {
        let mut data = settings(config);
        let obj = data.as_object_mut().ok_or_else(internal)?;
        obj.extend(patch);
        config.site_name = serde_json::from_value(obj["site_name"].clone()).map_err(|_| bad())?;
        config.opentelemetry_endpoint =
            serde_json::from_value(obj["opentelemetry_endpoint"].clone()).map_err(|_| bad())?;
        Ok((StatusCode::OK, settings(config)))
    })
}
pub async fn list_services(State(state): State<Arc<UptimeState>>) -> Response {
    state
        .config
        .read()
        .map_or_else(|_| internal(), |c| Json(&c.sites).into_response())
}
pub async fn get_service(
    State(state): State<Arc<UptimeState>>,
    Path(id): Path<String>,
) -> Response {
    state.config.read().map_or_else(
        |_| internal(),
        |c| {
            c.sites.iter().find(|s| s.id == id).map_or_else(
                || error(StatusCode::NOT_FOUND, "Service not found"),
                |s| Json(s).into_response(),
            )
        },
    )
}
pub async fn create_service(
    State(state): State<Arc<UptimeState>>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else { return bad() };
    let mut body = match body_object(body, SITE_FIELDS) {
        Ok(body) => body,
        Err(err) => return *err,
    };
    if !body.contains_key("id") {
        let Ok(id) = crate::config::new_site_id() else {
            return internal();
        };
        body.insert("id".into(), json!(id));
    }
    let site = match serde_json::from_value::<Site>(Value::Object(body)) {
        Ok(site) => site,
        Err(error) => return invalid_json(&error),
    };
    mutate(&state, |config| {
        if config.sites.iter().any(|s| s.id == site.id) {
            return Err(Box::new((StatusCode::CONFLICT, Json(json!({"error":"Service ID already exists", "errors":[{"field":"id","message":"already exists"}]}))).into_response()));
        }
        let value = serde_json::to_value(&site).map_err(|_| internal())?;
        config.sites.push(site);
        Ok((StatusCode::CREATED, value))
    })
}
pub async fn patch_service(
    State(state): State<Arc<UptimeState>>,
    Path(id): Path<String>,
    body: Result<Json<Value>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Ok(Json(body)) = body else { return bad() };
    let patch = match body_object(body, SITE_FIELDS) {
        Ok(patch) => patch,
        Err(err) => return *err,
    };
    if patch.contains_key("id") {
        return bad();
    }
    mutate(&state, |config| {
        let site = config
            .sites
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "Service not found"))?;
        let mut value = serde_json::to_value(&*site).map_err(|_| internal())?;
        value.as_object_mut().ok_or_else(internal)?.extend(patch);
        *site = serde_json::from_value(value).map_err(|error| invalid_json(&error))?;
        Ok((
            StatusCode::OK,
            serde_json::to_value(&*site).map_err(|_| internal())?,
        ))
    })
}
pub async fn delete_service(
    State(state): State<Arc<UptimeState>>,
    Path(id): Path<String>,
) -> Response {
    mutate(&state, |config| {
        let before = config.sites.len();
        config.sites.retain(|s| s.id != id);
        if before == config.sites.len() {
            return Err(Box::new(error(StatusCode::NOT_FOUND, "Service not found")));
        }
        Ok((StatusCode::NO_CONTENT, Value::Null))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_identifies_fields_and_duplicate_ids() {
        let site: Site = serde_json::from_value(
            json!({"id":"same","name":" ","url":"bad","tags":[],"monitor_interval_secs":1}),
        )
        .unwrap();
        let config = Config {
            sites: vec![site.clone(), site],
            ..Config::default()
        };
        let errors = validation_errors(&config);
        let fields: Vec<_> = errors.iter().filter_map(|e| e["field"].as_str()).collect();
        assert!(fields.contains(&"sites[0].name"));
        assert!(fields.contains(&"sites[0].url"));
        assert!(fields.contains(&"sites[0].monitor_interval_secs"));
        assert!(fields.contains(&"sites[1].id"));
    }

    #[tokio::test]
    async fn whole_config_validation_accepts_generated_ids_and_rejects_invalid_fields() {
        use http_body_util::BodyExt;
        let input = json!({"site_name":"Dashboard","sites":[{"name":"One","url":"https://example.com","category":"Other","tags":[]} ]});
        let response =
            validate_config(Ok(Json(serde_json::from_value(input.clone()).unwrap()))).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut invalid = input;
        invalid["sites"][0]["url"] = json!("not a url");
        let response = validate_config(Ok(Json(serde_json::from_value(invalid).unwrap()))).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["errors"][0]["field"], "sites[0].url");
    }

    #[tokio::test]
    async fn whole_config_validation_accepts_more_services_than_initial_capacity() {
        let sites: Vec<_> = (0..300)
            .map(|i| json!({"id":format!("service-{i}"),"name":"Service","url":"https://example.com","category":"","tags":[]}))
            .collect();
        let update =
            serde_json::from_value(json!({"site_name":"Dashboard","sites":sites})).unwrap();
        assert_eq!(
            validate_config(Ok(Json(update))).await.status(),
            StatusCode::OK
        );
    }
    use axum::{Router, routing::get};
    use std::{collections::HashMap, sync::RwLock};
    use tokio::sync::broadcast;
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn validation_matches_service_writes_for_conflicts_and_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json5");
        std::fs::write(
            &path,
            "{site_name:'test',sites:[{id:'one',name:'One',url:'https://example.com',tags:[]}]}",
        )
        .unwrap();
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(Config::load(&path).unwrap())),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: path,
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(1).0,
            shutdown_token: CancellationToken::new(),
        });
        for body in [
            json!({"id":"one","name":"One","url":"https://example.com","tags":[]}),
            json!({"id":"two","name":12,"url":"https://example.com","tags":[]}),
            json!({"unknown":true}),
            json!([]),
        ] {
            let validated = validate_create(State(state.clone()), Ok(Json(body.clone())))
                .await
                .status();
            let written = create_service(State(state.clone()), Ok(Json(body)))
                .await
                .status();
            assert_eq!(validated, written);
        }
        for (id, body) in [
            ("missing", json!({"name":"Test"})),
            ("one", json!({"id":"new"})),
            ("one", json!({"url":12})),
            ("one", json!({"name":""})),
        ] {
            let validated = validate_update(
                State(state.clone()),
                Path(id.into()),
                Ok(Json(body.clone())),
            )
            .await
            .status();
            let written = patch_service(State(state.clone()), Path(id.into()), Ok(Json(body)))
                .await
                .status();
            assert_eq!(validated, written);
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn service_crud_preserves_fields_and_rejects_invalid_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json5");
        std::fs::write(&path, "{site_name: 'test', sites: []}").unwrap();
        let state = Arc::new(UptimeState {
            config: Arc::new(RwLock::new(Config::load(&path).unwrap())),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: path.clone(),
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(4).0,
            shutdown_token: CancellationToken::new(),
        });
        let app = Router::new()
            .route("/api/services", get(list_services).post(create_service))
            .route(
                "/api/services/{id}",
                get(get_service).patch(patch_service).delete(delete_service),
            )
            .route("/api/settings", get(get_settings).patch(patch_settings))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let response = client.post(format!("{url}/api/services")).json(&json!({"id":"google","name":"Google","url":"https://google.com","tags":[],"access_groups":["search"],"probe_url":"https://google.com/health"})).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let response = client
            .patch(format!("{url}/api/services/google"))
            .json(&json!({"probe_url":null,"short_label":"Search"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let site: Value = response.json().await.unwrap();
        assert_eq!(site["access_groups"], json!(["search"]));
        assert!(site["probe_url"].is_null());
        assert_eq!(site["short_label"], "Search");
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            client
                .patch(format!("{url}/api/services/google"))
                .json(&json!({"id":"changed"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            client
                .patch(format!("{url}/api/services/google"))
                .json(&json!({"name":""}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        let settings_response: Value = client
            .get(format!("{url}/api/settings"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(settings_response.get("clock").is_none());
        assert_eq!(
            client
                .patch(format!("{url}/api/settings"))
                .json(&json!({"clock":"Hour24"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
        assert_eq!(
            client
                .patch(format!("{url}/api/settings"))
                .json(&json!({"site_name":"Updated"}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(Config::load(&path).unwrap().site_name, "Updated");
        assert_eq!(
            client
                .delete(format!("{url}/api/services/google"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            client
                .get(format!("{url}/api/services/google"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        server.abort();
    }

    #[test]
    fn discovery_spec_is_valid_json_and_excludes_instance_secrets() {
        let spec: Value = serde_json::from_str(include_str!("../docs/api/openapi.json")).unwrap();
        assert_eq!(spec["openapi"], "3.1.0");
        assert!(spec["paths"]["/api/v1/services/{id}"]["patch"].is_object());
        assert!(
            spec["components"]["schemas"]["Settings"]["properties"]
                .get("clock")
                .is_none()
        );
        assert!(
            spec["components"]["schemas"]["LegacyConfigUpdate"]["properties"]
                .get("clock")
                .is_none()
        );
        assert!(!include_str!("../docs/api/llms.txt").contains("settings_token"));
    }

    #[test]
    fn writes_preserve_toml_and_failure_preserves_running_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "site_name = 'Before'\n").unwrap();
        let state = UptimeState {
            config: Arc::new(RwLock::new(Config::load(&path).unwrap())),
            history: Arc::new(RwLock::new(HashMap::new())),
            latest_results: RwLock::new(HashMap::new()),
            config_file_path: path.clone(),
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(1).0,
            shutdown_token: CancellationToken::new(),
        };
        let response = mutate(&state, |config| {
            config.site_name = "After".into();
            Ok((StatusCode::OK, Value::Null))
        });
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(Config::load(&path).unwrap().site_name, "After");
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(dir.path()).unwrap();
        let response = mutate(&state, |config| {
            config.site_name = "Lost".into();
            Ok((StatusCode::OK, Value::Null))
        });
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(state.config.read().unwrap().site_name, "After");
    }
}
