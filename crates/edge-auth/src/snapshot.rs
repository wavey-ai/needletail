//! Compact 1-second control-plane snapshot stored in `ArcSwap` for lock-free
//! O(1) revocation, epoch gating, key rotation, and per-tenant caps.

use crate::ticket::AuthError;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantCaps {
    #[serde(default)]
    pub max_egress_bps: Option<u64>,
    #[serde(default)]
    pub max_concurrent_listeners: Option<u32>,
    #[serde(default)]
    pub suspended: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthControlSnapshot {
    pub version: u64,
    pub generated_at_sec: u64,
    pub keys: HashMap<u16, [u8; 32]>,
    pub tenant_min_epoch: HashMap<u64, u32>,
    pub stream_min_epoch: HashMap<u64, u32>,
    pub revoked_sessions: HashSet<u64>,
    pub tenant_caps: HashMap<u64, TenantCaps>,
}

impl AuthControlSnapshot {
    /// Construct a single-key snapshot (convenient for static-key dev or CLI bootstrap).
    pub fn with_single_key(kid: u16, key: [u8; 32]) -> Self {
        let mut keys = HashMap::with_capacity(1);
        keys.insert(kid, key);
        Self {
            version: 1,
            generated_at_sec: 0,
            keys,
            ..Self::default()
        }
    }

    /// Lock-free O(1) revocation and suspension check.
    #[inline]
    pub fn is_session_allowed(
        &self,
        tenant_id: u64,
        stream_id: u64,
        session_id: u64,
        grant_epoch: u32,
    ) -> Result<(), AuthError> {
        if let Some(caps) = self.tenant_caps.get(&tenant_id) {
            if caps.suspended {
                return Err(AuthError::TenantSuspended);
            }
        }
        if let Some(&min_epoch) = self.tenant_min_epoch.get(&tenant_id) {
            if grant_epoch < min_epoch {
                return Err(AuthError::TenantEpochRevoked);
            }
        }
        if stream_id != 0 {
            if let Some(&min_epoch) = self.stream_min_epoch.get(&stream_id) {
                if grant_epoch < min_epoch {
                    return Err(AuthError::StreamEpochRevoked);
                }
            }
        }
        if self.revoked_sessions.contains(&session_id) {
            return Err(AuthError::SessionRevoked);
        }
        Ok(())
    }

    pub fn to_wire(&self) -> AuthControlSnapshotWire {
        AuthControlSnapshotWire {
            version: self.version,
            generated_at_sec: self.generated_at_sec,
            keys: self
                .keys
                .iter()
                .map(|(k, v)| (k.to_string(), URL_SAFE_NO_PAD.encode(v)))
                .collect(),
            tenant_min_epoch: self
                .tenant_min_epoch
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect(),
            stream_min_epoch: self
                .stream_min_epoch
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect(),
            revoked_sessions: self
                .revoked_sessions
                .iter()
                .map(|s| s.to_string())
                .collect(),
            tenant_caps: self
                .tenant_caps
                .iter()
                .map(|(k, v)| (k.to_string(), *v))
                .collect(),
        }
    }

    pub fn from_wire(wire: &AuthControlSnapshotWire) -> Result<Self, SnapshotParseError> {
        let mut keys = HashMap::with_capacity(wire.keys.len());
        for (kid_str, key_b64) in &wire.keys {
            let kid: u16 = kid_str
                .parse()
                .map_err(|_| SnapshotParseError::InvalidKeyId(kid_str.clone()))?;
            let decoded = URL_SAFE_NO_PAD
                .decode(key_b64.as_bytes())
                .map_err(|_| SnapshotParseError::InvalidKeyMaterial(kid))?;
            let arr: [u8; 32] = decoded
                .try_into()
                .map_err(|_| SnapshotParseError::InvalidKeyMaterial(kid))?;
            keys.insert(kid, arr);
        }
        if keys.is_empty() {
            return Err(SnapshotParseError::EmptyKeySet);
        }

        let mut tenant_min_epoch = HashMap::with_capacity(wire.tenant_min_epoch.len());
        for (k, &v) in &wire.tenant_min_epoch {
            let id: u64 = k
                .parse()
                .map_err(|_| SnapshotParseError::InvalidNumericKey(k.clone()))?;
            tenant_min_epoch.insert(id, v);
        }

        let mut stream_min_epoch = HashMap::with_capacity(wire.stream_min_epoch.len());
        for (k, &v) in &wire.stream_min_epoch {
            let id: u64 = k
                .parse()
                .map_err(|_| SnapshotParseError::InvalidNumericKey(k.clone()))?;
            stream_min_epoch.insert(id, v);
        }

        let mut revoked_sessions = HashSet::with_capacity(wire.revoked_sessions.len());
        for s in &wire.revoked_sessions {
            let id: u64 = s
                .parse()
                .map_err(|_| SnapshotParseError::InvalidNumericKey(s.clone()))?;
            revoked_sessions.insert(id);
        }

        let mut tenant_caps = HashMap::with_capacity(wire.tenant_caps.len());
        for (k, &v) in &wire.tenant_caps {
            let id: u64 = k
                .parse()
                .map_err(|_| SnapshotParseError::InvalidNumericKey(k.clone()))?;
            tenant_caps.insert(id, v);
        }

        Ok(Self {
            version: wire.version,
            generated_at_sec: wire.generated_at_sec,
            keys,
            tenant_min_epoch,
            stream_min_epoch,
            revoked_sessions,
            tenant_caps,
        })
    }
}

/// JSON-safe wire representation (u64 map keys encoded as decimal strings so
/// JavaScript / Cloudflare Workers do not lose precision above 2^53).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthControlSnapshotWire {
    pub version: u64,
    pub generated_at_sec: u64,
    #[serde(default)]
    pub keys: HashMap<String, String>,
    #[serde(default)]
    pub tenant_min_epoch: HashMap<String, u32>,
    #[serde(default)]
    pub stream_min_epoch: HashMap<String, u32>,
    #[serde(default)]
    pub revoked_sessions: Vec<String>,
    #[serde(default)]
    pub tenant_caps: HashMap<String, TenantCaps>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotParseError {
    EmptyKeySet,
    InvalidKeyId(String),
    InvalidKeyMaterial(u16),
    InvalidNumericKey(String),
}

impl std::fmt::Display for SnapshotParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyKeySet => f.write_str("auth snapshot contains no signing keys"),
            Self::InvalidKeyId(s) => write!(f, "invalid key id in auth snapshot: {s}"),
            Self::InvalidKeyMaterial(k) => write!(f, "invalid 32-byte base64url key for kid {k}"),
            Self::InvalidNumericKey(s) => write!(f, "invalid u64 key in auth snapshot: {s}"),
        }
    }
}

impl std::error::Error for SnapshotParseError {}
