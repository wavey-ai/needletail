//! Background 1-second control-plane snapshot poller and periodic authoritative
//! edge usage reporter (enabled with the `sync` feature).

use crate::gate::EdgeAuthGate;
use crate::meter::TenantUsageDelta;
use crate::snapshot::{AuthControlSnapshot, AuthControlSnapshotWire};
use serde::Serialize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub struct SnapshotSyncConfig {
    pub url: String,
    pub bearer_token: Option<String>,
    pub poll_interval: Duration,
    pub request_timeout: Duration,
}

impl SnapshotSyncConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            bearer_token: None,
            poll_interval: Duration::from_secs(1),
            request_timeout: Duration::from_secs(3),
        }
    }
}

/// Spawns a background task that polls `GET <url>?since=<version>` every `poll_interval`
/// (default 1 s), atomically swapping new snapshots into `gate`.
pub fn spawn_snapshot_poller(
    gate: EdgeAuthGate,
    config: SnapshotSyncConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let client = match reqwest::Client::builder()
            .timeout(config.request_timeout)
            .build()
        {
            Ok(c) => c,
            Err(err) => {
                tracing::error!(error = %err, "failed to construct edge-auth snapshot HTTP client");
                return;
            }
        };
        let mut interval = tokio::time::interval(config.poll_interval);
        let mut prune_ticks: u64 = 0;
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                }
                _ = interval.tick() => {
                    prune_ticks = prune_ticks.wrapping_add(1);
                    if prune_ticks % 30 == 0 {
                        let now_sec = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        gate.prune_expired(now_sec);
                    }
                    let current_version = gate.snapshot().version;
                    let sep = if config.url.contains('?') { '&' } else { '?' };
                    let req_url = format!("{}{}since={}", config.url, sep, current_version);
                    let mut req = client.get(&req_url);
                    if let Some(ref tok) = config.bearer_token {
                        req = req.bearer_auth(tok);
                    }
                    match req.send().await {
                        Ok(resp) if resp.status() == reqwest::StatusCode::NOT_MODIFIED => {}
                        Ok(resp) if resp.status().is_success() => {
                            match resp.json::<AuthControlSnapshotWire>().await {
                                Ok(wire) => match AuthControlSnapshot::from_wire(&wire) {
                                    Ok(snap) => {
                                        let v = snap.version;
                                        if gate.apply_snapshot(snap) {
                                            tracing::debug!(version = v, "edge-auth snapshot updated");
                                        }
                                    }
                                    Err(err) => {
                                        tracing::warn!(error = %err, "edge-auth snapshot rejected");
                                    }
                                },
                                Err(err) => {
                                    tracing::warn!(error = %err, "edge-auth snapshot JSON parse failed");
                                }
                            }
                        }
                        Ok(resp) => {
                            tracing::warn!(status = %resp.status(), "edge-auth snapshot poll non-2xx");
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "edge-auth snapshot poll failed");
                        }
                    }
                }
            }
        }
    })
}

#[derive(Debug, Clone)]
pub struct UsageReportConfig {
    pub url: String,
    pub node_id: String,
    pub bearer_token: Option<String>,
    pub report_interval: Duration,
    pub request_timeout: Duration,
}

#[derive(Debug, Serialize)]
struct EdgeUsagePayload {
    node_id: String,
    reported_at_sec: u64,
    deltas: Vec<TenantUsageDelta>,
}

/// Spawns a background task that drains `gate.meter()` every `report_interval`
/// and POSTs authoritative per-tenant usage deltas to the control plane.
pub fn spawn_usage_reporter(
    gate: EdgeAuthGate,
    config: UsageReportConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let client = match reqwest::Client::builder()
            .timeout(config.request_timeout)
            .build()
        {
            Ok(c) => c,
            Err(err) => {
                tracing::error!(error = %err, "failed to construct edge-auth usage HTTP client");
                return;
            }
        };
        let mut interval = tokio::time::interval(config.report_interval);
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        return;
                    }
                }
                _ = interval.tick() => {
                    let deltas = gate.meter().drain_deltas();
                    if deltas.is_empty() {
                        continue;
                    }
                    let reported_at_sec = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let payload = EdgeUsagePayload {
                        node_id: config.node_id.clone(),
                        reported_at_sec,
                        deltas,
                    };
                    let mut req = client.post(&config.url).json(&payload);
                    if let Some(ref tok) = config.bearer_token {
                        req = req.bearer_auth(tok);
                    }
                    match req.send().await {
                        Ok(resp) if resp.status().is_success() => {}
                        Ok(resp) => {
                            tracing::warn!(status = %resp.status(), "edge-auth usage report non-2xx");
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "edge-auth usage report failed");
                        }
                    }
                }
            }
        }
    })
}
