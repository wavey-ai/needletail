#![forbid(unsafe_code)]

pub mod gate;
pub mod meter;
pub mod snapshot;
#[cfg(feature = "sync")]
pub mod sync;
pub mod ticket;

pub use gate::{
    extract_ticket_from_http, extract_ticket_from_http_or_cookie, AuthMetricsSnapshot,
    AuthorizedSession, EdgeAuthGate, DEFAULT_CLOCK_SKEW_SEC, DEFAULT_MAX_CACHED_SESSIONS,
    DEFAULT_PRUNE_INTERVAL_SEC,
};
pub use meter::{TenantMeter, TenantUsageDelta};
pub use snapshot::{
    AuthControlSnapshot, AuthControlSnapshotWire, SnapshotParseError, TenantCaps,
};
pub use ticket::{
    decode_ticket_b64, encode_ticket_b64, parse_ticket_unverified, sign_ticket, sign_ticket_b64,
    tenant_id_from_str, verify_ticket_mac, AuthError, EdgeTicketClaims, FLAG_WILDCARD_STREAM,
    PERM_ADMIN, PERM_LISTEN, PERM_PUBLISH, TICKET_B64_LEN, TICKET_BODY_BYTES, TICKET_BYTES,
    TICKET_MAC_BYTES, TICKET_VERSION,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    const TEST_KEY: [u8; 32] = [
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e,
        0x1f, 0x20,
    ];

    #[test]
    fn ticket_round_trip_and_cross_language_vector() {
        let tenant_id = tenant_id_from_str("prj_demo_01");
        let claims = EdgeTicketClaims {
            version: TICKET_VERSION,
            perms: PERM_LISTEN,
            kid: 1,
            flags: 0,
            tenant_id,
            stream_id: 2001,
            session_id: 0x0123_4567_89ab_cdef,
            exp_sec: 1_800_000_000,
            grant_epoch: 7,
        };
        let raw = sign_ticket(&claims, &TEST_KEY);
        let b64 = encode_ticket_b64(&raw);
        assert_eq!(b64.len(), TICKET_B64_LEN);
        let decoded = decode_ticket_b64(&b64).expect("decode b64");
        assert_eq!(decoded, raw);
        let verified = verify_ticket_mac(&decoded, &TEST_KEY).expect("verify mac");
        assert_eq!(verified, claims);

        // Print deterministic cross-language vector for TypeScript parity test.
        eprintln!("VECTOR tenant_id={tenant_id} b64={b64}");

        // Tampering any single bit fails MAC verification.
        let mut tampered = raw;
        tampered[20] ^= 0x01;
        assert_eq!(verify_ticket_mac(&tampered, &TEST_KEY), Err(AuthError::InvalidMac));
    }

    #[test]
    fn gate_caches_and_enforces_1s_revocations_and_epochs() {
        let snap = AuthControlSnapshot::with_single_key(1, TEST_KEY);
        let gate = EdgeAuthGate::new(snap);
        let tenant_id = tenant_id_from_str("prj_acme");
        let claims = EdgeTicketClaims {
            version: TICKET_VERSION,
            perms: PERM_LISTEN,
            kid: 1,
            flags: 0,
            tenant_id,
            stream_id: 3001,
            session_id: 42,
            exp_sec: 2_000_000_000,
            grant_epoch: 5,
        };
        let tok = sign_ticket_b64(&claims, &TEST_KEY);

        // Cold verification
        let s1 = gate
            .authorize_b64(&tok, PERM_LISTEN, 3001, 1_900_000_000)
            .expect("first verify");
        assert_eq!(s1.tenant_id, tenant_id);
        assert_eq!(gate.metrics_snapshot().mac_verifications, 1);
        assert_eq!(gate.metrics_snapshot().cache_hits, 0);

        // Warm fast-path cache hit
        let s2 = gate
            .authorize_b64(&tok, PERM_LISTEN, 3001, 1_900_000_001)
            .expect("cached verify");
        assert_eq!(s2, s1);
        assert_eq!(gate.metrics_snapshot().mac_verifications, 1);
        assert_eq!(gate.metrics_snapshot().cache_hits, 1);

        // Wrong stream or permission rejected even on cache hit
        assert_eq!(
            gate.authorize_b64(&tok, PERM_LISTEN, 3002, 1_900_000_001),
            Err(AuthError::StreamMismatch)
        );
        assert_eq!(
            gate.authorize_b64(&tok, PERM_PUBLISH, 3001, 1_900_000_001),
            Err(AuthError::MissingPermission)
        );

        // 1-second snapshot bump revokes tenant epoch immediately for BOTH cached & live sessions
        let mut next = AuthControlSnapshot::with_single_key(1, TEST_KEY);
        next.version = 2;
        next.tenant_min_epoch.insert(tenant_id, 6);
        assert!(gate.apply_snapshot(next));
        assert_eq!(
            gate.authorize_b64(&tok, PERM_LISTEN, 3001, 1_900_000_002),
            Err(AuthError::TenantEpochRevoked)
        );
        assert_eq!(
            gate.is_session_alive(&s1, 1_900_000_002),
            Err(AuthError::TenantEpochRevoked)
        );

        // Stale snapshot version is ignored
        let stale = AuthControlSnapshot::with_single_key(1, TEST_KEY);
        assert!(!gate.apply_snapshot(stale));
    }

    #[test]
    fn snapshot_wire_round_trip() {
        let mut snap = AuthControlSnapshot::with_single_key(2, TEST_KEY);
        snap.version = 99;
        snap.generated_at_sec = 1_796_000_000;
        snap.tenant_min_epoch.insert(u64::MAX - 5, 12);
        snap.stream_min_epoch.insert(2001, 3);
        snap.revoked_sessions.insert(987_654_321_012_345);
        snap.tenant_caps.insert(
            u64::MAX - 5,
            TenantCaps {
                max_egress_bps: Some(500_000_000),
                max_concurrent_listeners: Some(1000),
                suspended: false,
            },
        );
        let wire = snap.to_wire();
        let json = serde_json::to_string(&wire).expect("serialize wire");
        let parsed_wire: AuthControlSnapshotWire = serde_json::from_str(&json).expect("parse wire");
        let parsed = AuthControlSnapshot::from_wire(&parsed_wire).expect("convert wire");
        assert_eq!(parsed, snap);
    }

    #[test]
    fn tenant_meter_drains_deltas_and_preserves_active_sessions() {
        let meter = TenantMeter::new();
        meter.session_started(10, 2001);
        meter.record_request(10, 2001);
        meter.record_egress_bytes(10, 2001, 65_536);
        meter.record_listener_ms(10, 2001, 1_000);

        let d1 = meter.drain_deltas();
        assert_eq!(d1.len(), 1);
        assert_eq!(d1[0].bytes_out, 65_536);
        assert_eq!(d1[0].requests, 1);
        assert_eq!(d1[0].active_sessions, 1);
        assert_eq!(d1[0].listener_ms, 1_000);

        let d2 = meter.drain_deltas();
        assert_eq!(d2.len(), 1);
        assert_eq!(d2[0].bytes_out, 0);
        assert_eq!(d2[0].active_sessions, 1);

        meter.session_ended(10, 2001);
        assert!(meter.drain_deltas().is_empty());
    }

    #[test]
    fn http_ticket_extraction() {
        assert_eq!(
            extract_ticket_from_http(Some("Bearer abc123"), Some("t=other")),
            Some("abc123")
        );
        assert_eq!(
            extract_ticket_from_http(None, Some("sid=1&t=xyz789&_HLS_msn=5")),
            Some("xyz789")
        );
        assert_eq!(
            extract_ticket_from_http(None, Some("token=tok456")),
            Some("tok456")
        );
        assert_eq!(extract_ticket_from_http(None, Some("sid=1")), None);
        // Cookie ntl1=<ticket> support with Bearer precedence and query fallback.
        assert_eq!(
            extract_ticket_from_http_or_cookie(
                None,
                Some("session=abc; ntl1=cookie_tok_123; theme=dark"),
                Some("t=query_tok")
            ),
            Some("cookie_tok_123")
        );
        assert_eq!(
            extract_ticket_from_http_or_cookie(
                Some("Bearer bearer_tok"),
                Some("ntl1=cookie_tok_123"),
                Some("t=query_tok")
            ),
            Some("bearer_tok")
        );
        assert_eq!(
            extract_ticket_from_http_or_cookie(None, Some("other=1; ntl1="), Some("t=query_tok")),
            Some("query_tok")
        );
    }

    #[test]
    fn tenant_meter_sharded_concurrent_record_request_and_bytes_is_exact() {
        use std::sync::Arc;
        let meter = Arc::new(TenantMeter::new());
        let threads = 8usize;
        let iters = 10_000u64;
        let bytes_per_req = 4_096u64;
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let meter = Arc::clone(&meter);
            handles.push(std::thread::spawn(move || {
                for _ in 0..iters {
                    meter.record_request_and_bytes(42, 3001, bytes_per_req);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let snap = meter.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].requests, threads as u64 * iters);
        assert_eq!(snap[0].bytes_out, threads as u64 * iters * bytes_per_req);

        let deltas = meter.drain_deltas();
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].requests, threads as u64 * iters);
        assert_eq!(deltas[0].bytes_out, threads as u64 * iters * bytes_per_req);
        assert!(meter.drain_deltas().is_empty());
    }

    #[test]
    fn rate_limited_prune_avoids_per_request_stop_the_world_sweeps() {
        let snap = AuthControlSnapshot::with_single_key(1, TEST_KEY);
        let gate = EdgeAuthGate::with_limits(snap, 64, 0);
        let tenant_id = tenant_id_from_str("prj_sat");
        for sid in 1..=64u64 {
            let claims = EdgeTicketClaims {
                version: TICKET_VERSION,
                perms: PERM_LISTEN,
                kid: 1,
                flags: 0,
                tenant_id,
                stream_id: 3001,
                session_id: sid,
                exp_sec: 1_000,
                grant_epoch: 1,
            };
            let raw = sign_ticket(&claims, &TEST_KEY);
            gate.authorize_raw(&raw, PERM_LISTEN, 3001, 900).unwrap();
        }
        assert_eq!(gate.metrics_snapshot().cached_sessions, 64);
        // Trigger one prune at t = 950 (nothing expired yet -> sets last_prune_sec = 950).
        assert_eq!(gate.prune_expired_if_due(950, DEFAULT_PRUNE_INTERVAL_SEC), 0);
        // Even if now advances within the interval, rate-limited prune skips scanning.
        assert_eq!(
            gate.prune_expired_if_due(955, DEFAULT_PRUNE_INTERVAL_SEC),
            0
        );
        // Once the interval elapses after expiry (t = 1_005), expired sessions are swept.
        assert_eq!(
            gate.prune_expired_if_due(1_005, DEFAULT_PRUNE_INTERVAL_SEC),
            64
        );
        assert_eq!(gate.metrics_snapshot().cached_sessions, 0);
    }

    #[test]
    fn session_and_suspension_checks() {
        let mut snap = AuthControlSnapshot::with_single_key(1, TEST_KEY);
        snap.version = 3;
        snap.tenant_caps = HashMap::from([(
            77,
            TenantCaps {
                suspended: true,
                ..Default::default()
            },
        )]);
        snap.revoked_sessions = HashSet::from([555]);
        assert_eq!(
            snap.is_session_allowed(77, 1, 1, 100),
            Err(AuthError::TenantSuspended)
        );
        assert_eq!(
            snap.is_session_allowed(78, 1, 555, 100),
            Err(AuthError::SessionRevoked)
        );
        assert_eq!(snap.is_session_allowed(78, 1, 556, 100), Ok(()));
    }
}
