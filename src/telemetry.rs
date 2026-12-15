use crate::uptime::{UptimeState, UptimeStatus, snapshot_current_histories};
use axum::{
    extract::{Extension, Json, State},
    http::StatusCode,
    response::IntoResponse,
};
use opentelemetry::logs::{LogRecord, Logger, LoggerProvider};
use opentelemetry_sdk::logs::SdkLoggerProvider;
use prost::Message;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::warn;

#[derive(Clone, Default)]
pub struct UsageTelemetry(pub Option<SdkLoggerProvider>);

/// Configure OTLP only when a collector endpoint is explicitly provided.
pub fn usage_telemetry_from_env() -> UsageTelemetry {
    if ![
        "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
        "OTEL_EXPORTER_OTLP_ENDPOINT",
    ]
    .iter()
    .any(|key| std::env::var(key).is_ok_and(|value| !value.trim().is_empty()))
    {
        return UsageTelemetry::default();
    }
    match opentelemetry_otlp::LogExporter::builder()
        .with_http()
        .build()
    {
        Ok(exporter) => UsageTelemetry(Some(
            SdkLoggerProvider::builder()
                .with_batch_exporter(exporter)
                .build(),
        )),
        Err(error) => {
            warn!("Could not initialize OTLP usage telemetry: {error}");
            UsageTelemetry::default()
        }
    }
}

fn emit_site_opened(provider: &SdkLoggerProvider, dashboard_name: String, site_name: String) {
    let logger = provider.logger("iron_shield.usage");
    let mut record = logger.create_log_record();
    record.set_event_name("site_opened");
    record.set_timestamp(std::time::SystemTime::now());
    record.add_attribute("dashboard.name", dashboard_name);
    record.add_attribute("site.name", site_name);
    logger.emit(record);
}

#[derive(Deserialize, Serialize, Clone)]
pub struct SiteClickEvent {
    pub site_name: String,
}

/// Start one exporter. The existing bounded broadcast channel coalesces updates
/// when a slow collector cannot keep up; probes never wait on the collector.
#[must_use]
pub fn start_uptime_metrics(state: &Arc<UptimeState>) -> tokio::task::JoinHandle<()> {
    let state = Arc::clone(state);
    let mut updates = state.updates.subscribe();
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        let started = unix_time_nanos();
        let mut coalesced = 0_u64;
        loop {
            tokio::select! {
                () = state.shutdown_token.cancelled() => break,
                update = updates.recv() => {
                    let mut received = 0_u64;
                    let mut skipped = 0_u64;
                    match update {
                        Ok(_) => received += 1,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => skipped += count,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                    loop {
                        match updates.try_recv() {
                            Ok(_) => received = received.saturating_add(1),
                            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(count)) => skipped = skipped.saturating_add(count),
                            Err(tokio::sync::broadcast::error::TryRecvError::Empty | tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                        }
                    }
                    // One received signal is represented by the snapshot; the rest are coalesced.
                    let dropped = skipped.saturating_add(received.saturating_sub(1));
                    coalesced = coalesced.saturating_add(dropped);
                    if dropped > 0 {
                        warn!(dropped, coalesced, "Uptime metric updates coalesced");
                    }
                    let Some((endpoint, dashboard)) = telemetry_destination(&state) else { continue };
                    let Some(payload) = uptime_metrics_payload(&state, &dashboard, coalesced, started) else { continue };
                    let request = client.post(endpoint)
                        .header(reqwest::header::CONTENT_TYPE, "application/x-protobuf")
                        .timeout(std::time::Duration::from_secs(5))
                        .body(payload.encode_to_vec()).send();
                    tokio::select! {
                        () = state.shutdown_token.cancelled() => break,
                        result = request => match result.and_then(reqwest::Response::error_for_status) {
                            Ok(_) => {},
                            Err(err) => warn!("Failed to export uptime metrics: {err}"),
                        }
                    }
                }
            }
        }
    })
}

fn unix_time_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
        })
}

#[allow(clippy::too_many_lines)]
fn uptime_metrics_payload(
    state: &UptimeState,
    dashboard: &str,
    coalesced: u64,
    started: u64,
) -> Option<opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest> {
    use opentelemetry_proto::tonic::{
        collector::metrics::v1::ExportMetricsServiceRequest,
        common::v1::{AnyValue, KeyValue, any_value},
        metrics::v1::{
            AggregationTemporality, Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics,
            Sum, metric, number_data_point,
        },
    };
    let config = state.config.read().ok()?.clone();
    let now = unix_time_nanos();
    let mut availability = Vec::new();
    let mut latency = Vec::new();
    for history in snapshot_current_histories(state) {
        let Some(site) = config
            .sites
            .iter()
            .find(|site| site.id == history.site_id && !site.disabled)
        else {
            continue;
        };
        let value = match history.status {
            UptimeStatus::Up => 1,
            UptimeStatus::Down => 0,
            UptimeStatus::Loading
            | UptimeStatus::Disabled
            | UptimeStatus::Unknown
            | UptimeStatus::Stale => continue,
        };
        let attribute = |key: &str, value: &str| KeyValue {
            key: key.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.into())),
            }),
            ..Default::default()
        };
        let point = |value| NumberDataPoint {
            attributes: vec![
                attribute("dashboard.name", dashboard),
                attribute("site.name", &site.name),
                attribute("site.id", &site.id),
            ],
            time_unix_nano: now,
            value: Some(number_data_point::Value::AsInt(value)),
            ..Default::default()
        };
        availability.push(point(value));
        if let Some(ms) = history
            .response_time_ms
            .and_then(|ms| i64::try_from(ms).ok())
        {
            latency.push(point(ms));
        }
    }
    let metric = |name: &str, description: &str, unit: &str, data_points| Metric {
        name: name.into(),
        description: description.into(),
        unit: unit.into(),
        data: Some(metric::Data::Gauge(Gauge { data_points })),
        ..Default::default()
    };
    let mut metrics = Vec::new();
    if !availability.is_empty() {
        metrics.push(metric(
            "iron_shield.uptime",
            "Most recent service probe: 1 is up, 0 is down",
            "1",
            availability,
        ));
    }
    if !latency.is_empty() {
        metrics.push(metric(
            "iron_shield.probe.duration",
            "Most recent successful probe duration",
            "ms",
            latency,
        ));
    }
    metrics.push(Metric {
        name: "iron_shield.uptime.updates_coalesced".into(),
        description: "Monitoring update signals combined or skipped by the metrics exporter".into(),
        unit: "{update}".into(),
        data: Some(metric::Data::Sum(Sum {
            data_points: vec![NumberDataPoint {
                attributes: vec![KeyValue {
                    key: "dashboard.name".into(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue(dashboard.into())),
                    }),
                    ..Default::default()
                }],
                start_time_unix_nano: started,
                time_unix_nano: now,
                value: Some(number_data_point::Value::AsInt(
                    i64::try_from(coalesced).unwrap_or(i64::MAX),
                )),
                ..Default::default()
            }],
            aggregation_temporality: AggregationTemporality::Cumulative.into(),
            is_monotonic: true,
        })),
        ..Default::default()
    });
    Some(ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            scope_metrics: vec![ScopeMetrics {
                metrics,
                ..Default::default()
            }],
            ..Default::default()
        }],
    })
}

/// Receive click tracking events from the frontend and forward them to the telemetry collector.
pub async fn track_site_click(
    State(state): State<Arc<UptimeState>>,
    Extension(usage): Extension<UsageTelemetry>,
    Json(payload): Json<SiteClickEvent>,
) -> impl IntoResponse {
    let configured = state.config.read().is_ok_and(|config| {
        config
            .sites
            .iter()
            .any(|site| site.name == payload.site_name)
    });
    if !configured {
        return (StatusCode::BAD_REQUEST, "Unknown site").into_response();
    }

    if let Some(provider) = &usage.0
        && let Ok(config) = state.config.read()
    {
        emit_site_opened(
            provider,
            config.site_name.clone(),
            payload.site_name.clone(),
        );
    }

    StatusCode::ACCEPTED.into_response()
}

#[must_use]
pub fn telemetry_destination(state: &Arc<UptimeState>) -> Option<(String, String)> {
    let config_guard = state.config.read().ok()?;
    let endpoint = config_guard.opentelemetry_endpoint.clone()?;
    if endpoint.trim().is_empty() {
        return None;
    }
    Some((endpoint, config_guard.site_name.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::post};
    use std::{collections::HashMap, path::PathBuf, sync::RwLock, time::Duration};
    use tokio::sync::{broadcast, mpsc};
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn usage_event_is_exported_as_otlp_protobuf() {
        use opentelemetry_otlp::WithExportConfig;
        use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
        use prost::Message;

        let (sender, mut receiver) = mpsc::unbounded_channel();
        let collector = Router::new().route(
            "/v1/logs",
            post(move |body: axum::body::Bytes| {
                let sender = sender.clone();
                async move {
                    sender.send(body).unwrap();
                    StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, collector).await.unwrap() });
        tokio::task::spawn_blocking(move || {
            let exporter = opentelemetry_otlp::LogExporter::builder()
                .with_http()
                .with_endpoint(format!("http://{address}/v1/logs"))
                .build()
                .unwrap();
            let provider = SdkLoggerProvider::builder()
                .with_batch_exporter(exporter)
                .build();
            emit_site_opened(&provider, "Dashboard".into(), "Example".into());
            provider.force_flush().unwrap();
            provider.shutdown().unwrap();
        })
        .await
        .unwrap();

        let bytes = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        let request = ExportLogsServiceRequest::decode(bytes).unwrap();
        let records = &request.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].event_name, "site_opened");
        assert_ne!(records[0].time_unix_nano, 0);
        let attributes = &records[0].attributes;
        assert_eq!(attributes.len(), 2);
        assert!(
            attributes
                .iter()
                .any(|attribute| attribute.key == "site.name"
                    && format!("{:?}", attribute.value).contains("Example"))
        );
        assert!(
            attributes
                .iter()
                .any(|attribute| attribute.key == "dashboard.name"
                    && format!("{:?}", attribute.value).contains("Dashboard"))
        );
        server.abort();
    }
    fn metrics_state(endpoint: String) -> Arc<UptimeState> {
        use crate::uptime::HistoryEntry;
        use std::collections::VecDeque;
        let mut config: crate::config::Config = json5::from_str(
            r#"{
            site_name: "Test dashboard", sites: [
                { id: "Up", name: "Up", url: "https://example.com", tags: [] },
                { id: "Down", name: "Down", url: "https://example.org", tags: [] },
                { id: "Paused", name: "Paused", url: "https://example.net", tags: [], disabled: true }
            ]
        }"#,
        )
        .unwrap();
        config.opentelemetry_endpoint = Some(endpoint);
        let mut history = HashMap::new();
        for (name, status, response_time_ms) in [
            ("Up", UptimeStatus::Up, Some(42)),
            ("Down", UptimeStatus::Down, None),
            ("Paused", UptimeStatus::Up, Some(3)),
        ] {
            history.insert(
                name.to_string(),
                VecDeque::from([HistoryEntry {
                    timestamp: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs(),
                    failure: None,
                    status,
                    response_time_ms,
                }]),
            );
        }
        Arc::new(UptimeState {
            config: Arc::new(RwLock::new(config)),
            history: Arc::new(RwLock::new(history)),
            latest_results: std::sync::RwLock::new(std::collections::HashMap::new()),
            config_file_path: PathBuf::new(),
            shutdown_events: broadcast::channel(1).0,
            updates: broadcast::channel(2).0,
            shutdown_token: CancellationToken::new(),
        })
    }

    #[tokio::test]
    async fn uptime_is_exported_as_otlp_metrics_protobuf() {
        use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
        use opentelemetry_proto::tonic::metrics::v1::{metric::Data, number_data_point::Value};
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let collector = Router::new().route(
            "/v1/metrics",
            post(
                move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                    let sender = sender.clone();
                    async move {
                        sender.send((headers, body)).unwrap();
                        StatusCode::OK
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, collector).await.unwrap() });
        let state = metrics_state(format!("http://{address}/v1/metrics"));
        let worker = start_uptime_metrics(&state);
        state.updates.send(vec![]).unwrap();
        let (headers, bytes) = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            headers[axum::http::header::CONTENT_TYPE],
            "application/x-protobuf"
        );
        let request = ExportMetricsServiceRequest::decode(bytes).unwrap();
        let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics.len(), 3);
        let uptime = metrics
            .iter()
            .find(|m| m.name == "iron_shield.uptime")
            .unwrap();
        let Some(Data::Gauge(gauge)) = &uptime.data else {
            panic!("expected gauge")
        };
        assert_eq!(gauge.data_points.len(), 2);
        for point in &gauge.data_points {
            assert_ne!(point.time_unix_nano, 0);
            let name = point
                .attributes
                .iter()
                .find(|a| a.key == "site.name")
                .unwrap();
            let name = format!("{:?}", name.value);
            if name.contains("Up") {
                assert_eq!(point.value, Some(Value::AsInt(1)));
            } else {
                assert!(name.contains("Down"));
                assert_eq!(point.value, Some(Value::AsInt(0)));
            }
            assert!(format!("{:?}", point.attributes).contains("Test dashboard"));
        }
        let duration = metrics
            .iter()
            .find(|m| m.name == "iron_shield.probe.duration")
            .unwrap();
        assert_eq!(duration.unit, "ms");
        let Some(Data::Gauge(gauge)) = &duration.data else {
            panic!("expected gauge")
        };
        assert_eq!(gauge.data_points.len(), 1);
        assert_eq!(gauge.data_points[0].value, Some(Value::AsInt(42)));
        state.shutdown_token.cancel();
        worker.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn coalesced_updates_are_counted_after_collector_recovers() {
        use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
        use opentelemetry_proto::tonic::metrics::v1::{
            AggregationTemporality, metric::Data, number_data_point::Value,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let release = Arc::new(tokio::sync::Notify::new());
        let requests = Arc::new(AtomicUsize::new(0));
        let collector_release = Arc::clone(&release);
        let collector = Router::new().route(
            "/v1/metrics",
            post(move |body: axum::body::Bytes| {
                let sender = sender.clone();
                let release = Arc::clone(&collector_release);
                let requests = Arc::clone(&requests);
                async move {
                    let first = requests.fetch_add(1, Ordering::SeqCst) == 0;
                    sender.send(body).unwrap();
                    if first {
                        release.notified().await;
                    }
                    StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, collector).await.unwrap() });
        let state = metrics_state(format!("http://{address}/v1/metrics"));
        let worker = start_uptime_metrics(&state);
        state.updates.send(vec![]).unwrap();
        tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        for _ in 0..1000 {
            state.updates.send(vec![]).unwrap();
        }
        release.notify_one();
        let body = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        let request = ExportMetricsServiceRequest::decode(body).unwrap();
        let metrics = &request.resource_metrics[0].scope_metrics[0].metrics;
        let metric = metrics
            .iter()
            .find(|m| m.name == "iron_shield.uptime.updates_coalesced")
            .unwrap();
        let Some(Data::Sum(sum)) = &metric.data else {
            panic!("expected sum")
        };
        assert!(sum.is_monotonic);
        assert_eq!(
            sum.aggregation_temporality,
            AggregationTemporality::Cumulative as i32
        );
        assert_eq!(sum.data_points[0].value, Some(Value::AsInt(999)));
        assert_ne!(sum.data_points[0].start_time_unix_nano, 0);
        state.shutdown_token.cancel();
        worker.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn stalled_collector_does_not_block_updates_or_shutdown() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let collector = Router::new().route(
            "/v1/metrics",
            post(move || {
                let sender = sender.clone();
                async move {
                    sender.send(()).unwrap();
                    std::future::pending::<StatusCode>().await
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, collector).await.unwrap() });
        let state = metrics_state(format!("http://{address}/v1/metrics"));
        let worker = start_uptime_metrics(&state);
        state.updates.send(vec![]).unwrap();
        tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await
            .unwrap()
            .unwrap();
        for _ in 0..1000 {
            state.updates.send(vec![]).unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(100), receiver.recv())
                .await
                .is_err()
        );
        state.shutdown_token.cancel();
        tokio::time::timeout(Duration::from_secs(1), worker)
            .await
            .unwrap()
            .unwrap();
        server.abort();
    }
    #[tokio::test]
    async fn click_handler_rejects_unknown_sites() {
        let state = metrics_state(String::new());
        for (name, expected) in [
            ("Up", StatusCode::ACCEPTED),
            ("Unknown", StatusCode::BAD_REQUEST),
        ] {
            let response = track_site_click(
                State(Arc::clone(&state)),
                Extension(UsageTelemetry::default()),
                Json(SiteClickEvent {
                    site_name: name.into(),
                }),
            )
            .await
            .into_response();
            assert_eq!(response.status(), expected);
        }
    }
}
