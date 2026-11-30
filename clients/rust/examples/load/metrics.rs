use std::time::Duration;

use opentelemetry::{
    global,
    metrics::{Counter, Histogram},
    KeyValue,
};
use opentelemetry_otlp::{MetricExporter, Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::{metrics::SdkMeterProvider, Resource};

use crate::Mode;

pub fn init() -> Result<Option<SdkMeterProvider>, &'static str> {
    if std::env::var("OTEL_SDK_DISABLED").is_ok_and(|value| value.eq_ignore_ascii_case("true"))
        || std::env::var("OTEL_METRICS_EXPORTER").as_deref() == Ok("none")
        || ![
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        ]
        .iter()
        .any(|key| std::env::var(key).is_ok_and(|value| !value.is_empty()))
    {
        return Ok(None);
    }
    let protocol = match std::env::var("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL")
        .or_else(|_| std::env::var("OTEL_EXPORTER_OTLP_PROTOCOL"))
        .as_deref()
    {
        Ok("http/json") => Protocol::HttpJson,
        Ok("http/protobuf" | "") | Err(_) => Protocol::HttpBinary,
        _ => return Err("metrics protocol must be http/protobuf or http/json"),
    };
    let exporter = MetricExporter::builder()
        .with_http()
        .with_protocol(protocol)
        // The next periodic export retries delivery without delaying shutdown.
        .with_retry_policy(opentelemetry_otlp::RetryPolicy::default().with_max_retries(0))
        .build()
        .map_err(|_| "cannot configure OTLP/HTTP metrics; check OTEL_* settings")?;
    let provider = SdkMeterProvider::builder()
        .with_resource(Resource::builder().build())
        .with_periodic_exporter(exporter)
        .build();
    global::set_meter_provider(provider.clone());
    Ok(Some(provider))
}

pub struct Metrics {
    operations: Counter<u64>,
    verified_bytes: Counter<u64>,
    duration: Histogram<f64>,
}

impl Default for Metrics {
    fn default() -> Self {
        let meter = global::meter("fibre-load");
        Self {
            operations: meter.u64_counter("fibre_load_operations").build(),
            verified_bytes: meter
                .u64_counter("fibre_load_verified_bytes")
                .with_unit("By")
                .build(),
            duration: meter
                .f64_histogram("fibre_load_operation_duration")
                .with_unit("s")
                .with_boundaries(vec![
                    0.1, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0, 180.0, 330.0,
                ])
                .build(),
        }
    }
}

impl Metrics {
    pub fn record(&self, mode: Mode, outcome: &'static str, elapsed: Duration, bytes: usize) {
        let attributes = [
            KeyValue::new(
                "operation",
                match mode {
                    Mode::Put => "put",
                    Mode::E2e => "e2e",
                },
            ),
            KeyValue::new("outcome", outcome),
        ];
        self.operations.add(1, &attributes);
        self.duration.record(elapsed.as_secs_f64(), &attributes);
        if outcome == "success" {
            self.verified_bytes.add(bytes as u64, &attributes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{common, Stats};
    use fibre_gateway_client::{ApiError, HttpError, Receipt};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::process::{Child, Command, Stdio};
    use std::thread;
    use std::time::Instant;

    fn child() -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "metrics::tests::export_child", "--nocapture"]);
        for (key, _) in std::env::vars().filter(|(key, _)| key.starts_with("OTEL_")) {
            command.env_remove(key);
        }
        command
    }

    #[test]
    fn export_child() {
        let Ok(case) = std::env::var("FIBRE_LOAD_METRICS_TEST") else {
            return;
        };
        if case == "disabled" {
            assert!(init().unwrap().is_none());
            return;
        }
        if case == "invalid" {
            assert!(init().is_err());
            return;
        }
        let provider = init().unwrap().unwrap();
        let mut stats = Stats::default();
        for mode in [Mode::Put, Mode::E2e] {
            for result in [
                Ok(Receipt {
                    chain_id: "secret".into(),
                    tx_hash: "secret".into(),
                    blob_id: "secret".into(),
                    promise_height: 1,
                }),
                Err(common::Error::ReadMismatch),
                Err(common::Error::Put(HttpError::Status(ApiError {
                    status: 502,
                    code: None,
                    message: Some("secret".into()),
                    retry_after: None,
                }))),
            ] {
                stats
                    .record(
                        Ok((1, Duration::from_secs(2), result)),
                        mode,
                        1024,
                        &mut Vec::new(),
                    )
                    .unwrap();
            }
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut tasks = tokio::task::JoinSet::new();
            let task = tasks.spawn(async {
                panic!("fixture panic");
            });
            stats.in_flight.insert(
                task.id(),
                tokio::time::Instant::now() - Duration::from_secs(3),
            );
            stats
                .complete(
                    tasks.join_next_with_id().await.unwrap(),
                    Mode::Put,
                    1024,
                    &mut Vec::new(),
                )
                .unwrap();
            let task = tasks.spawn(std::future::pending());
            stats.in_flight.insert(
                task.id(),
                tokio::time::Instant::now() - Duration::from_secs(3),
            );
            stats.abandon(Mode::E2e);
            tasks.abort_all();
        });
        assert_eq!((stats.verified, stats.errors, stats.unknown), (2, 6, 4));
        let json = serde_json::to_value(&stats).unwrap();
        assert!(json.get("metrics").is_none() && json.get("in_flight").is_none());
        // The parent releases us only after a periodic export fails.
        std::io::stdin().read_exact(&mut [0]).unwrap();
        stats
            .metrics
            .record(Mode::Put, "success", Duration::from_secs(1), 1024);
        provider.shutdown().unwrap();
    }

    #[test]
    fn optional_export_and_invalid_configuration() {
        for (key, value, case) in [
            ("OTEL_METRICS_EXPORTER", "none", "disabled"),
            ("OTEL_SDK_DISABLED", "true", "disabled"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "", "disabled"),
            ("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", "grpc", "invalid"),
        ] {
            let output = child()
                .env("FIBRE_LOAD_METRICS_TEST", case)
                .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1")
                .env(key, value)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn exports_periodically_survives_failure_and_flushes_on_shutdown() {
        for protocol in ["http/json", "http/protobuf"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let mut process = ChildGuard(
                child()
                    .env("FIBRE_LOAD_METRICS_TEST", "export")
                    .env(
                        "OTEL_EXPORTER_OTLP_ENDPOINT",
                        format!("http://{}", listener.local_addr().unwrap()),
                    )
                    .env("OTEL_EXPORTER_OTLP_METRICS_PROTOCOL", protocol)
                    .env("OTEL_METRIC_EXPORT_INTERVAL", "200")
                    .env("OTEL_EXPORTER_OTLP_TIMEOUT", "1000")
                    .env("OTEL_SERVICE_NAME", "fibre-load-test")
                    .env("OTEL_RESOURCE_ATTRIBUTES", "network=fixture")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            for export in 0..2 {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(10))
                        }
                        Err(error) => panic!("missing export: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("POST /v1/metrics "));
                let mut length = 0;
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let text = String::from_utf8_lossy(&body);
                for name in [
                    "fibre_load_operations",
                    "fibre_load_verified_bytes",
                    "fibre_load_operation_duration",
                    "fibre-load-test",
                    "fixture",
                ] {
                    assert!(text.contains(name), "missing {name}");
                }
                assert!(!text.contains("secret"));
                if protocol == "http/json" {
                    check_measurements(&serde_json::from_slice(&body).unwrap(), export);
                }
                let status = if export == 0 {
                    "503 Service Unavailable"
                } else {
                    "200 OK"
                };
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                if export == 0 {
                    process.0.stdin.as_mut().unwrap().write_all(b"x").unwrap();
                }
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Some(status) = process.0.try_wait().unwrap() {
                    assert!(status.success());
                    break;
                }
                assert!(Instant::now() < deadline, "exporter did not shut down");
                thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn check_measurements(body: &serde_json::Value, export: u64) {
        let metrics = body["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
            .as_array()
            .unwrap();
        assert_eq!(metrics.len(), 3);
        for metric in metrics {
            let name = metric["name"].as_str().unwrap();
            let histogram = name == "fibre_load_operation_duration";
            let points = metric[if histogram { "histogram" } else { "sum" }]["dataPoints"]
                .as_array()
                .unwrap();
            assert_eq!(
                points.len(),
                if name == "fibre_load_verified_bytes" {
                    2
                } else {
                    6
                }
            );
            for point in points {
                let attributes = point["attributes"].as_array().unwrap();
                assert_eq!(attributes.len(), 2);
                let attribute = |key| {
                    attributes.iter().find(|a| a["key"] == key).unwrap()["value"]["stringValue"]
                        .as_str()
                        .unwrap()
                };
                let operation = attribute("operation");
                let outcome = attribute("outcome");
                assert!(["put", "e2e"].contains(&operation));
                assert!(["success", "error", "unknown"].contains(&outcome));
                let count = if outcome == "unknown" {
                    2
                } else {
                    1 + u64::from(operation == "put" && outcome == "success") * export
                };
                let value = point[if histogram { "count" } else { "asInt" }]
                    .as_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                assert_eq!(
                    value,
                    count
                        * if name == "fibre_load_verified_bytes" {
                            1024
                        } else {
                            1
                        }
                );
                if histogram {
                    let sum = point["sum"].as_f64().unwrap();
                    if outcome == "unknown" {
                        assert!((5.0..6.0).contains(&sum));
                    } else {
                        assert_eq!(sum, 2.0 + (count - 1) as f64);
                    }
                }
            }
        }
    }
}
