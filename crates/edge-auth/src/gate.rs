//! Lock-free hot-path verifier combining verified-session `DashMap` caching with
//! 1-second `ArcSwap<AuthControlSnapshot>` revocation/epoch enforcement.

use crate::meter::TenantMeter;
use crate::snapshot::AuthControlSnapshot;
use crate::ticket::{
    decode_ticket_b64, verify_ticket_mac, AuthError, EdgeTicketClaims, TICKET_BODY_BYTES,
    TICKET_BYTES, TICKET_MAC_BYTES,
};
use arc_swap::ArcSwap;
use dashmap::DashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use subtle::ConstantTimeEq;

pub const DEFAULT_MAX_CACHED_SESSIONS: usize = 262_144;
pub const DEFAULT_CLOCK_SKEW_SEC: u64 = 5;
/// Minimum interval (seconds) between opportunistic inline cache prunes under
/// session-cache saturation so `authorize_raw` never runs stop-the-world
/// `DashMap::retain` on every request (`[P2-05]`).
pub const DEFAULT_PRUNE_INTERVAL_SEC: u64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthorizedSession {
    pub tenant_id: u64,
    pub stream_id: u64,
    pub session_id: u64,
    pub perms: u8,
    pub flags: u16,
    pub exp_sec: u32,
    pub grant_epoch: u32,
}

impl From<EdgeTicketClaims> for AuthorizedSession {
    #[inline]
    fn from(c: EdgeTicketClaims) -> Self {
        Self {
            tenant_id: c.tenant_id,
            stream_id: c.stream_id,
            session_id: c.session_id,
            perms: c.perms,
            flags: c.flags,
            exp_sec: c.exp_sec,
            grant_epoch: c.grant_epoch,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedTicket {
    mac: [u8; TICKET_MAC_BYTES],
    session: AuthorizedSession,
}

#[derive(Debug, Default)]
pub struct AuthMetrics {
    pub cache_hits: AtomicU64,
    pub mac_verifications: AtomicU64,
    pub rejections: AtomicU64,
    pub snapshot_updates: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct AuthMetricsSnapshot {
    pub cache_hits: u64,
    pub mac_verifications: u64,
    pub rejections: u64,
    pub snapshot_updates: u64,
    pub cached_sessions: usize,
    pub snapshot_version: u64,
}

struct EdgeAuthGateInner {
    snapshot: ArcSwap<AuthControlSnapshot>,
    cache: DashMap<u64, CachedTicket>,
    max_cached_sessions: usize,
    clock_skew_sec: u64,
    last_prune_sec: AtomicU64,
    meter: TenantMeter,
    metrics: AuthMetrics,
}

#[derive(Clone)]
pub struct EdgeAuthGate {
    inner: Arc<EdgeAuthGateInner>,
}

impl EdgeAuthGate {
    pub fn new(initial: AuthControlSnapshot) -> Self {
        Self::with_limits(initial, DEFAULT_MAX_CACHED_SESSIONS, DEFAULT_CLOCK_SKEW_SEC)
    }

    pub fn with_limits(
        initial: AuthControlSnapshot,
        max_cached_sessions: usize,
        clock_skew_sec: u64,
    ) -> Self {
        Self {
            inner: Arc::new(EdgeAuthGateInner {
                snapshot: ArcSwap::from_pointee(initial),
                cache: DashMap::new(),
                max_cached_sessions: max_cached_sessions.max(64),
                clock_skew_sec,
                last_prune_sec: AtomicU64::new(0),
                meter: TenantMeter::new(),
                metrics: AuthMetrics::default(),
            }),
        }
    }

    #[inline]
    pub fn meter(&self) -> &TenantMeter {
        &self.inner.meter
    }

    #[inline]
    pub fn snapshot(&self) -> Arc<AuthControlSnapshot> {
        self.inner.snapshot.load_full()
    }

    pub fn metrics_snapshot(&self) -> AuthMetricsSnapshot {
        AuthMetricsSnapshot {
            cache_hits: self.inner.metrics.cache_hits.load(Ordering::Relaxed),
            mac_verifications: self.inner.metrics.mac_verifications.load(Ordering::Relaxed),
            rejections: self.inner.metrics.rejections.load(Ordering::Relaxed),
            snapshot_updates: self.inner.metrics.snapshot_updates.load(Ordering::Relaxed),
            cached_sessions: self.inner.cache.len(),
            snapshot_version: self.inner.snapshot.load().version,
        }
    }

    /// Atomically swaps in a newer control snapshot (ignoring stale versions).
    /// Also prunes any revoked sessions from the local session cache.
    pub fn apply_snapshot(&self, next: AuthControlSnapshot) -> bool {
        let current = self.inner.snapshot.load();
        if next.version < current.version {
            return false;
        }
        for &revoked_sid in &next.revoked_sessions {
            self.inner.cache.remove(&revoked_sid);
        }
        self.inner.snapshot.store(Arc::new(next));
        self.inner
            .metrics
            .snapshot_updates
            .fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Evicts expired entries from the session cache (call periodically, e.g. every 30s).
    pub fn prune_expired(&self, now_sec: u64) -> usize {
        self.inner.last_prune_sec.store(now_sec, Ordering::Relaxed);
        let before = self.inner.cache.len();
        let skew = self.inner.clock_skew_sec;
        self.inner
            .cache
            .retain(|_, v| u64::from(v.session.exp_sec).saturating_add(skew) >= now_sec);
        before.saturating_sub(self.inner.cache.len())
    }

    /// Rate-limited prune guard so saturated caches never trigger a
    /// stop-the-world `DashMap::retain` on every request (`[P2-05]`).
    /// Only one caller per `min_interval_sec` wins the CAS and runs the sweep.
    pub fn prune_expired_if_due(&self, now_sec: u64, min_interval_sec: u64) -> usize {
        let last = self.inner.last_prune_sec.load(Ordering::Relaxed);
        if last != 0 && now_sec.saturating_sub(last) < min_interval_sec {
            return 0;
        }
        if self
            .inner
            .last_prune_sec
            .compare_exchange(last, now_sec.max(1), Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return 0;
        }
        self.prune_expired(now_sec)
    }

    #[inline]
    pub fn authorize_b64(
        &self,
        token: &str,
        required_perm: u8,
        stream_id: u64,
        now_sec: u64,
    ) -> Result<AuthorizedSession, AuthError> {
        let raw = match decode_ticket_b64(token) {
            Ok(raw) => raw,
            Err(err) => {
                self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };
        self.authorize_raw(&raw, required_perm, stream_id, now_sec)
    }

    /// Ultra-low-latency authorization:
    /// - Fast path (~25 ns): cache hit on `session_id` + 16-byte constant-time MAC equality
    ///   + lock-free `ArcSwap` epoch/revocation check.
    /// - Cold path (~180 ns): verifies 128-bit HMAC-SHA256 against active `kid` key and caches.
    pub fn authorize_raw(
        &self,
        raw: &[u8; TICKET_BYTES],
        required_perm: u8,
        stream_id: u64,
        now_sec: u64,
    ) -> Result<AuthorizedSession, AuthError> {
        let snap = self.inner.snapshot.load();
        let skew = self.inner.clock_skew_sec;

        // Fast-path: check verified session cache by session_id + exact 16-byte MAC match.
        let session_id = u64::from_be_bytes(raw[24..32].try_into().unwrap());
        let provided_mac = &raw[TICKET_BODY_BYTES..];
        if let Some(cached) = self.inner.cache.get(&session_id) {
            if cached.mac.ct_eq(provided_mac).unwrap_u8() == 1 {
                let s = cached.session;
                drop(cached);
                if u64::from(s.exp_sec).saturating_add(skew) < now_sec {
                    self.inner.cache.remove(&session_id);
                    self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
                    return Err(AuthError::Expired);
                }
                if (s.perms & required_perm) != required_perm {
                    self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
                    return Err(AuthError::MissingPermission);
                }
                if (s.flags & crate::ticket::FLAG_WILDCARD_STREAM) == 0 && s.stream_id != stream_id
                {
                    self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
                    return Err(AuthError::StreamMismatch);
                }
                if let Err(err) =
                    snap.is_session_allowed(s.tenant_id, stream_id, s.session_id, s.grant_epoch)
                {
                    self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
                    return Err(err);
                }
                self.inner.metrics.cache_hits.fetch_add(1, Ordering::Relaxed);
                return Ok(s);
            }
        }

        // Cold path: verify HMAC-SHA256 using kid from header.
        let kid = u16::from_be_bytes([raw[4], raw[5]]);
        let Some(key) = snap.keys.get(&kid) else {
            self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
            return Err(AuthError::UnknownKey(kid));
        };
        let claims = match verify_ticket_mac(raw, key) {
            Ok(c) => c,
            Err(err) => {
                self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };
        self.inner
            .metrics
            .mac_verifications
            .fetch_add(1, Ordering::Relaxed);

        if u64::from(claims.exp_sec).saturating_add(skew) < now_sec {
            self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
            return Err(AuthError::Expired);
        }
        if !claims.has_perm(required_perm) {
            self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
            return Err(AuthError::MissingPermission);
        }
        if !claims.allows_stream(stream_id) {
            self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
            return Err(AuthError::StreamMismatch);
        }
        if let Err(err) = snap.is_session_allowed(
            claims.tenant_id,
            stream_id,
            claims.session_id,
            claims.grant_epoch,
        ) {
            self.inner.metrics.rejections.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }

        let session = AuthorizedSession::from(claims);
        if self.inner.cache.len() >= self.inner.max_cached_sessions {
            self.prune_expired_if_due(now_sec, DEFAULT_PRUNE_INTERVAL_SEC);
        }
        if self.inner.cache.len() < self.inner.max_cached_sessions {
            let mut mac = [0u8; TICKET_MAC_BYTES];
            mac.copy_from_slice(provided_mac);
            self.inner
                .cache
                .insert(session.session_id, CachedTicket { mac, session });
        }

        Ok(session)
    }

    /// Zero-crypto (~15 ns) liveness check for already-admitted long-lived sessions
    /// (WebTransport, Client-UDP, AEP1 UDP, RIST, SRT, RTMP).
    #[inline]
    pub fn is_session_alive(
        &self,
        session: &AuthorizedSession,
        now_sec: u64,
    ) -> Result<(), AuthError> {
        if u64::from(session.exp_sec).saturating_add(self.inner.clock_skew_sec) < now_sec {
            return Err(AuthError::Expired);
        }
        let snap = self.inner.snapshot.load();
        snap.is_session_allowed(
            session.tenant_id,
            session.stream_id,
            session.session_id,
            session.grant_epoch,
        )
    }
}

/// Extract a ticket from an `Authorization: Bearer <ticket>` header or `?t=<ticket>` query string.
pub fn extract_ticket_from_http<'a>(
    auth_header: Option<&'a str>,
    query: Option<&'a str>,
) -> Option<&'a str> {
    extract_ticket_from_http_or_cookie(auth_header, None, query)
}

/// Extract a ticket from an `Authorization: Bearer <ticket>` header, a
/// `Cookie: ... ntl1=<ticket>` header (`[P0-06]` so `.m3u8` bodies do not need
/// per-viewer `?t=` rewriting), or `?t=<ticket>` / `?token=<ticket>` query params.
pub fn extract_ticket_from_http_or_cookie<'a>(
    auth_header: Option<&'a str>,
    cookie_header: Option<&'a str>,
    query: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(h) = auth_header {
        let trimmed = h.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Bearer ")
            .or_else(|| trimmed.strip_prefix("bearer "))
        {
            let tok = rest.trim();
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    if let Some(cookies) = cookie_header {
        for pair in cookies.split(';') {
            let trimmed = pair.trim();
            if let Some(raw_val) = trimmed.strip_prefix("ntl1=") {
                let tok = raw_val.trim().trim_matches('"');
                if !tok.is_empty() {
                    return Some(tok);
                }
            }
        }
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some(val) = pair
                .strip_prefix("t=")
                .or_else(|| pair.strip_prefix("token="))
            {
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
    }
    None
}
