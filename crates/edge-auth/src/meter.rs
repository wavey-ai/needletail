//! Lock-free authoritative per-tenant / per-stream edge egress and session metering.

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Number of cache-line-aligned per-stream stripes used to eliminate cross-core
/// false sharing on hot single-stream metering (`[P2-05]`).
const METER_STRIPES: usize = 16;

static NEXT_THREAD_STRIPE: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static THREAD_STRIPE: usize =
        NEXT_THREAD_STRIPE.fetch_add(1, Ordering::Relaxed) & (METER_STRIPES - 1);
}

#[inline]
fn current_stripe() -> usize {
    THREAD_STRIPE.with(|&s| s)
}

#[repr(align(64))]
#[derive(Debug, Default)]
struct MeterStripe {
    bytes_out: AtomicU64,
    requests: AtomicU64,
    listener_ms: AtomicU64,
}

#[derive(Debug, Default)]
struct TenantStreamCounter {
    stripes: [MeterStripe; METER_STRIPES],
    active_sessions: AtomicU64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantUsageDelta {
    /// Decimal string u64 for JS/JSON precision safety.
    pub tenant_id: String,
    pub stream_id: String,
    pub bytes_out: u64,
    pub requests: u64,
    pub active_sessions: u64,
    pub listener_ms: u64,
}

#[derive(Debug, Default)]
pub struct TenantMeter {
    counters: DashMap<(u64, u64), TenantStreamCounter>,
}

impl TenantMeter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Combined hot-path metering for HTTP part GETs: performs a single
    /// `DashMap` lookup and updates the calling thread's cache-line-aligned
    /// stripe with zero cross-core false sharing (`[P2-05]`).
    #[inline]
    pub fn record_request_and_bytes(&self, tenant_id: u64, stream_id: u64, bytes: u64) {
        let idx = current_stripe();
        if let Some(entry) = self.counters.get(&(tenant_id, stream_id)) {
            let stripe = &entry.stripes[idx];
            stripe.requests.fetch_add(1, Ordering::Relaxed);
            if bytes > 0 {
                stripe.bytes_out.fetch_add(bytes, Ordering::Relaxed);
            }
            return;
        }
        let entry = self.counters.entry((tenant_id, stream_id)).or_default();
        let stripe = &entry.stripes[idx];
        stripe.requests.fetch_add(1, Ordering::Relaxed);
        if bytes > 0 {
            stripe.bytes_out.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_egress_bytes(&self, tenant_id: u64, stream_id: u64, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let idx = current_stripe();
        if let Some(entry) = self.counters.get(&(tenant_id, stream_id)) {
            entry.stripes[idx].bytes_out.fetch_add(bytes, Ordering::Relaxed);
            return;
        }
        let entry = self.counters.entry((tenant_id, stream_id)).or_default();
        entry.stripes[idx].bytes_out.fetch_add(bytes, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_request(&self, tenant_id: u64, stream_id: u64) {
        let idx = current_stripe();
        if let Some(entry) = self.counters.get(&(tenant_id, stream_id)) {
            entry.stripes[idx].requests.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let entry = self.counters.entry((tenant_id, stream_id)).or_default();
        entry.stripes[idx].requests.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_listener_ms(&self, tenant_id: u64, stream_id: u64, ms: u64) {
        if ms == 0 {
            return;
        }
        let idx = current_stripe();
        if let Some(entry) = self.counters.get(&(tenant_id, stream_id)) {
            entry.stripes[idx].listener_ms.fetch_add(ms, Ordering::Relaxed);
            return;
        }
        let entry = self.counters.entry((tenant_id, stream_id)).or_default();
        entry.stripes[idx].listener_ms.fetch_add(ms, Ordering::Relaxed);
    }

    #[inline]
    pub fn session_started(&self, tenant_id: u64, stream_id: u64) {
        if let Some(entry) = self.counters.get(&(tenant_id, stream_id)) {
            entry.active_sessions.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let entry = self.counters.entry((tenant_id, stream_id)).or_default();
        entry.active_sessions.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn session_ended(&self, tenant_id: u64, stream_id: u64) {
        if let Some(entry) = self.counters.get(&(tenant_id, stream_id)) {
            let _ = entry.active_sessions.fetch_update(
                Ordering::Relaxed,
                Ordering::Relaxed,
                |cur| Some(cur.saturating_sub(1)),
            );
        }
    }

    /// Atomically drains accumulated `bytes_out`, `requests`, and `listener_ms`
    /// while snapshotting current `active_sessions`. Zero entries are omitted.
    pub fn drain_deltas(&self) -> Vec<TenantUsageDelta> {
        let mut out = Vec::new();
        for item in self.counters.iter() {
            let &(tenant_id, stream_id) = item.key();
            let c = item.value();
            let mut bytes_out = 0u64;
            let mut requests = 0u64;
            let mut listener_ms = 0u64;
            for stripe in &c.stripes {
                bytes_out = bytes_out.saturating_add(stripe.bytes_out.swap(0, Ordering::Relaxed));
                requests = requests.saturating_add(stripe.requests.swap(0, Ordering::Relaxed));
                listener_ms =
                    listener_ms.saturating_add(stripe.listener_ms.swap(0, Ordering::Relaxed));
            }
            let active_sessions = c.active_sessions.load(Ordering::Relaxed);
            if bytes_out > 0 || requests > 0 || listener_ms > 0 || active_sessions > 0 {
                out.push(TenantUsageDelta {
                    tenant_id: tenant_id.to_string(),
                    stream_id: stream_id.to_string(),
                    bytes_out,
                    requests,
                    active_sessions,
                    listener_ms,
                });
            }
        }
        out
    }

    /// Non-destructive peek for local `/api/status` or `/metrics` inspection.
    pub fn snapshot(&self) -> Vec<TenantUsageDelta> {
        let mut out = Vec::new();
        for item in self.counters.iter() {
            let &(tenant_id, stream_id) = item.key();
            let c = item.value();
            let mut bytes_out = 0u64;
            let mut requests = 0u64;
            let mut listener_ms = 0u64;
            for stripe in &c.stripes {
                bytes_out = bytes_out.saturating_add(stripe.bytes_out.load(Ordering::Relaxed));
                requests = requests.saturating_add(stripe.requests.load(Ordering::Relaxed));
                listener_ms =
                    listener_ms.saturating_add(stripe.listener_ms.load(Ordering::Relaxed));
            }
            out.push(TenantUsageDelta {
                tenant_id: tenant_id.to_string(),
                stream_id: stream_id.to_string(),
                bytes_out,
                requests,
                active_sessions: c.active_sessions.load(Ordering::Relaxed),
                listener_ms,
            });
        }
        out
    }
}
