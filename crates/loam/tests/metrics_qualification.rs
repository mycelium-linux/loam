//! End-to-end qualification for `soil:metrics@0.2.0`.
//!
//! A real `wasi:http` Spore (the committed `examples/metrics-qual` module) runs
//! through the same `HttpService` and `HttpGateway` the host uses. The test
//! scrapes `/metrics`, checks the trusted identity label, the counter, the
//! histogram buckets, and that two Spores never share a registry.

#![cfg(feature = "wasi")]

use std::sync::Arc;
use std::time::Duration;

use http::Method;
use soil::{GatewayRoute, HttpGateway, HttpService, WasiHostBuilder, WasiHostPolicy};
use tokio::net::TcpListener;

fn service(name: &str) -> Arc<HttpService> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/metrics-qual");
    let module = std::fs::read(root.join("module.wasm")).expect("metrics-qual module");
    let builder = WasiHostBuilder::new(WasiHostPolicy::default()).metrics_granted(true);
    Arc::new(HttpService::from_bytes_named(name, &module, builder).expect("compile metrics-qual"))
}

fn scrape(url: &str, host: &str, path: &str) -> ureq::Response {
    ureq::get(&format!("{url}{path}"))
        .set("Host", host)
        .timeout(Duration::from_secs(10))
        .call()
        .expect("request")
}

#[test]
fn a_real_spore_builds_installs_launches_and_scrapes() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let listener = runtime
        .block_on(TcpListener::bind("127.0.0.1:0"))
        .expect("bind");
    let address = listener.local_addr().expect("address");
    let base = format!("http://{address}");

    let primary = service("metrics-qual");
    let other = service("metrics-qual-other");
    let restarted = service("metrics-qual-restarted");
    let gateway = HttpGateway::builder()
        .vhost(
            "metrics-qual.local",
            "metrics-qual",
            Arc::clone(&primary),
            [GatewayRoute::new([Method::GET], "/").expect("route")],
        )
        .expect("vhost")
        .vhost(
            "metrics-qual-other.local",
            "metrics-qual-other",
            Arc::clone(&other),
            [GatewayRoute::new([Method::GET], "/").expect("route")],
        )
        .expect("other vhost")
        .vhost(
            "metrics-qual-restarted.local",
            "metrics-qual-restarted",
            Arc::clone(&restarted),
            [GatewayRoute::new([Method::GET], "/").expect("route")],
        )
        .expect("restarted vhost")
        .build()
        .expect("gateway");
    let gateway = Arc::new(gateway);
    runtime.spawn(async move {
        let _ = gateway.serve(listener).await;
    });

    // Two requests: the counter is the guest's work, not the host's probes.
    assert_eq!(scrape(&base, "metrics-qual.local", "/").status(), 200);
    assert_eq!(scrape(&base, "metrics-qual.local", "/").status(), 200);
    // One request on the second app, to prove the registries are separate.
    assert_eq!(scrape(&base, "metrics-qual-other.local", "/").status(), 200);

    let response = scrape(&base, "metrics-qual.local", "/metrics");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.header("content-type"),
        Some("application/openmetrics-text; version=1.0.0; charset=utf-8")
    );
    let text = response.into_string().expect("metrics body");
    assert!(
        text.contains("# TYPE metrics_qual_requests_total counter"),
        "{text}"
    );
    assert!(
        text.contains("# UNIT metrics_qual_inflight_requests requests"),
        "{text}"
    );
    assert!(
        !text.contains("# UNIT metrics_qual_requests_total"),
        "{text}"
    );
    assert!(
        text.contains("metrics_qual_requests_total{spore=\"metrics-qual\",route=\"root\"} 2"),
        "{text}"
    );
    assert!(
        text.contains("metrics_qual_request_seconds_bucket{spore=\"metrics-qual\",le=\"0.01\"} 0"),
        "{text}"
    );
    assert!(
        text.contains("metrics_qual_request_seconds_bucket{spore=\"metrics-qual\",le=\"0.1\"} 2"),
        "{text}"
    );
    assert!(
        text.contains("metrics_qual_request_seconds_bucket{spore=\"metrics-qual\",le=\"+Inf\"} 2"),
        "{text}"
    );
    assert!(
        text.contains("metrics_qual_request_seconds_count{spore=\"metrics-qual\"} 2"),
        "{text}"
    );
    assert!(text.ends_with("# EOF\n"), "{text}");

    let other_text = scrape(&base, "metrics-qual-other.local", "/metrics")
        .into_string()
        .expect("other metrics body");
    assert!(
        other_text
            .contains("metrics_qual_requests_total{spore=\"metrics-qual-other\",route=\"root\"} 1"),
        "{other_text}"
    );
    assert!(
        !other_text.contains("spore=\"metrics-qual\""),
        "{other_text}"
    );

    // A restart is a fresh registry: a newly constructed service has written
    // nothing yet, so its scrape is empty even though the same module is live.
    let restarted = scrape(&base, "metrics-qual-restarted.local", "/metrics")
        .into_string()
        .expect("restarted metrics body");
    assert!(
        !restarted.contains("metrics_qual_requests_total"),
        "{restarted}"
    );
}
