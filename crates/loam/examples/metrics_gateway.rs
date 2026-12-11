//! Serve any installed `wasi:http` Spore through the host's own gateway.
//!
//! This is a qualification harness, not a second host: it uses the same
//! `WasiHostBuilder`, `HttpService` and `HttpGateway` the library exposes, reads
//! the Spore's manifest for its vhost and routes, and grants `soil:metrics` only
//! when the manifest declares it. Point a scraper at `GET /metrics` on the
//! loopback listener.
//!
//!     cargo run -p loam --example metrics_gateway -- \
//!       examples/metrics-qual --listen 127.0.0.1:39090

#![cfg(feature = "wasi")]

use std::{path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use http::Method;
use soil::{GatewayRoute, HttpGateway, HttpService, WasiHostBuilder, WasiHostPolicy};
use tokio::net::TcpListener;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first().map(PathBuf::from) else {
        bail!("usage: metrics_gateway <spore-dir> --listen ADDR [--host HOST]");
    };
    let mut listen = "127.0.0.1:39090".to_owned();
    let mut host_override = None;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--listen" => {
                listen = args.get(index + 1).context("--listen ADDR")?.clone();
                index += 2;
            }
            "--host" => {
                host_override = Some(args.get(index + 1).context("--host HOST")?.clone());
                index += 2;
            }
            other => bail!("unknown option {other}"),
        }
    }
    let manifest = soil::spore::load_source(&path)?;
    let http = manifest
        .http
        .as_ref()
        .context("Spore manifest has no [http] section")?;
    let host = host_override
        .or_else(|| http.hosts.first().cloned())
        .context("Spore manifest declares no HTTP host")?;
    let module = http
        .module
        .as_deref()
        .or_else(|| manifest.module.as_ref().map(|module| module.path.as_str()))
        .context("Spore manifest has no HTTP module")?;
    let bytes = std::fs::read(path.join(module)).with_context(|| format!("read {module}"))?;
    let granted = manifest.grants.contains_key("soil:metrics");
    let builder = WasiHostBuilder::new(WasiHostPolicy::default()).metrics_granted(granted);
    let service = Arc::new(HttpService::from_bytes_named(
        manifest.spore.name.clone(),
        &bytes,
        builder,
    )?);
    let routes = http
        .routes
        .iter()
        .map(|route| {
            let methods = route.methods.iter().map(|method| {
                method
                    .parse::<Method>()
                    .with_context(|| format!("route method {method}"))
            });
            let methods = methods.collect::<Result<Vec<_>>>()?;
            GatewayRoute::new(methods, route.path.clone())
        })
        .collect::<Result<Vec<_>>>()?;
    let gateway = HttpGateway::builder()
        .vhost(host.clone(), manifest.spore.name.clone(), service, routes)?
        .build()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let listener = runtime.block_on(TcpListener::bind(&listen))?;
    println!(
        "metrics_gateway: {} at http://{}/ (Host: {})",
        manifest.spore.id,
        listener.local_addr()?,
        host
    );
    println!(
        "metrics_gateway: scrape http://{}/metrics (Host: {host})",
        listener.local_addr()?
    );
    runtime.block_on(Arc::new(gateway).serve(listener))
}
