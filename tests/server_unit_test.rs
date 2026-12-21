use iron_shield::{
    config::{Config, Site},
    server::run,
};
use reqwest::StatusCode;
use std::{
    io::{self, Write},
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

// Helper function to find an available port
async fn find_available_port() -> Option<u16> {
    use tokio::net::TcpListener;
    for port in 8000..9000 {
        match TcpListener::bind(SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port)).await {
            Ok(listener) => {
                return Some(
                    listener
                        .local_addr()
                        .expect("Failed to get local address of listener")
                        .port(),
                );
            }
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                eprintln!(
                    "Skipping server integration test because binding to {port} failed: {err}"
                );
                return None;
            }
            Err(_) => {}
        }
    }
    panic!("No available port found");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn test_server_starts_and_serves_index() {
    // Create a temporary config file
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.json5");
    let mut config_file = std::fs::File::create(&config_path).unwrap();
    std::fs::write(directory.path().join("settings-token"), "test-token").unwrap();
    let test_config = Config {
        settings_token: None,
        site_name: "Test Site".to_string(),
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
            id: "example".to_string(),
            name: "example.com".to_string(),
            url: "http://example.com".to_string(),
            probe_url: None,
            category: "Test".to_string(),
            tags: vec!["test".to_string()],
            monitor_interval_secs: iron_shield::config::DEFAULT_MONITOR_INTERVAL_SECS,
            disabled: false,
            uptime_percentage: 0.0,
        }],
    };
    let config_content =
        serde_json::to_string_pretty(&test_config).expect("Failed to serialize test config");
    config_file
        .write_all(config_content.as_bytes())
        .expect("Failed to write to temp config file");

    let Some(port) = find_available_port().await else {
        return;
    };
    let server_address = format!("http://127.0.0.1:{port}");
    let cancel_token = CancellationToken::new();

    // Spawn the server in a background task
    let server_handle = tokio::spawn({
        let cancel_token = cancel_token.clone();
        async move {
            run(port, Some(config_path), cancel_token)
                .await
                .expect("Server failed to start");
        }
    });

    // Give the server a moment to start up
    sleep(Duration::from_secs(1)).await;

    // Make a request to the index page
    let client = reqwest::Client::new();
    for path in ["/health", "/ready", "/api/v1/openapi.json"] {
        assert_eq!(
            client
                .get(format!("{server_address}{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        client
            .get(format!("{server_address}/api/v1/services"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{server_address}/api/services"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let status = client
        .get(format!("{server_address}/api/v1/services/example/status"))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), StatusCode::OK);
    assert_eq!(
        status.json::<serde_json::Value>().await.unwrap()["site_id"],
        "example"
    );
    let inventory = client
        .get(format!("{server_address}/api/v1/nebula/inventory"))
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap();
    assert_eq!(
        inventory.json::<serde_json::Value>().await.unwrap()["enabled"],
        false
    );
    let invalid = client
        .post(format!("{server_address}/api/v1/validate/services"))
        .bearer_auth("test-token")
        .json(&serde_json::json!({"name":"", "url":"bad", "tags":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    assert_ne!(
        invalid.json::<serde_json::Value>().await.unwrap()["errors"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        client
            .post(format!("{server_address}/api/v1/services/example/check"))
            .bearer_auth("test-token")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    let response = client
        .get(&server_address)
        .send()
        .await
        .expect("Failed to send request to server");

    assert_eq!(response.status(), StatusCode::OK);
    let html = response.text().await.unwrap();
    assert!(html.contains("/icons/example"));
    assert!(html.contains("/favicon.svg"));
    assert!(html.contains(env!("CARGO_PKG_VERSION")));
    assert!(html.contains("https://github.com/gavdaly/iron-shield"));

    let favicon = client
        .head(format!("{server_address}/favicon.svg"))
        .send()
        .await
        .unwrap();
    assert_eq!(favicon.status(), StatusCode::OK);
    assert_eq!(favicon.headers()["content-type"], "image/svg+xml");
    assert!(favicon.headers().contains_key("cache-control"));
    let unknown = client
        .get(format!("{server_address}/icons/missing"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let icon = client
        .get(format!("{server_address}/icons/example"))
        .send()
        .await
        .unwrap();
    assert_eq!(icon.status(), StatusCode::OK);
    assert_eq!(icon.headers()["content-type"], "image/svg+xml");
    assert!(icon.text().await.unwrap().contains("<circle"));

    for asset in ["topcoat.js", "main.css", "favicon.svg"] {
        let response = client
            .get(format!("{server_address}/static/{asset}"))
            .send()
            .await
            .expect("Failed to request bundled asset");
        assert_eq!(response.status(), StatusCode::OK, "missing {asset}");
        assert!(
            !response
                .bytes()
                .await
                .expect("Failed to read asset")
                .is_empty()
        );
    }

    // Compare validation decisions with real writes against the running server.
    for (body, expected) in [
        (
            serde_json::json!({"id":"new", "name":"New", "url":"https://example.com", "tags":[]}),
            true,
        ),
        (
            serde_json::json!({"id":"bad", "name":"", "url":"invalid", "tags":[]}),
            false,
        ),
        (
            serde_json::json!({"id":"wrong-type", "name":5, "url":"https://example.com", "tags":[]}),
            false,
        ),
    ] {
        let validation = client
            .post(format!("{server_address}/api/v1/validate/services"))
            .bearer_auth("test-token")
            .json(&body)
            .send()
            .await
            .unwrap();
        let write = client
            .post(format!("{server_address}/api/v1/services"))
            .bearer_auth("test-token")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            validation.status().is_success(),
            expected,
            "validate create: {body}"
        );
        assert_eq!(write.status().is_success(), expected, "create: {body}");
    }
    for (body, expected) in [
        (serde_json::json!({"name":"Updated"}), true),
        (serde_json::json!({"url":"not a URL"}), false),
        (serde_json::json!({"name":true}), false),
        (serde_json::json!({"id":"renamed"}), false),
    ] {
        let validation = client
            .post(format!("{server_address}/api/v1/validate/services/example"))
            .bearer_auth("test-token")
            .json(&body)
            .send()
            .await
            .unwrap();
        let write = client
            .patch(format!("{server_address}/api/v1/services/example"))
            .bearer_auth("test-token")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            validation.status().is_success(),
            expected,
            "validate update: {body}"
        );
        assert_eq!(write.status().is_success(), expected, "update: {body}");
    }
    for (body, expected) in [
        (
            serde_json::json!({"site_name":"Replacement", "sites":[]}),
            true,
        ),
        (
            serde_json::json!({"site_name":"Replacement", "sites":[{"id":"example", "name":"Example", "url":"https://example.com", "category":"", "tags":[], "access_groups":42}]}),
            true,
        ),
        (serde_json::json!({"site_name":"", "sites":[]}), false),
        (serde_json::json!({"site_name":false, "sites":[]}), false),
    ] {
        let validation = client
            .post(format!("{server_address}/api/v1/validate/config"))
            .bearer_auth("test-token")
            .json(&body)
            .send()
            .await
            .unwrap();
        let write = client
            .post(format!("{server_address}/api/v1/config"))
            .bearer_auth("test-token")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            validation.status().is_success(),
            expected,
            "validate config: {body}"
        );
        assert_eq!(write.status().is_success(), expected, "save config: {body}");
    }
    for (validation_path, write_path, method) in [
        (
            "/api/v1/validate/services",
            "/api/v1/services",
            reqwest::Method::POST,
        ),
        (
            "/api/v1/validate/services/example",
            "/api/v1/services/example",
            reqwest::Method::PATCH,
        ),
        (
            "/api/v1/validate/config",
            "/api/v1/config",
            reqwest::Method::POST,
        ),
    ] {
        for (path, method) in [
            (validation_path, reqwest::Method::POST),
            (write_path, method),
        ] {
            let response = client
                .request(method, format!("{server_address}{path}"))
                .bearer_auth("test-token")
                .header("content-type", "application/json")
                .body("{")
                .send()
                .await
                .unwrap();
            assert!(
                response.status().is_client_error(),
                "malformed JSON: {path}"
            );
        }
    }

    // Trigger graceful shutdown
    cancel_token.cancel();

    // Wait for the server to shut down
    server_handle.await.expect("Server task failed");
}
