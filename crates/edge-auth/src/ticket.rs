//! Fixed 56-byte binary capability ticket (`NTL1`) verified with domain-separated
//! 128-bit truncated HMAC-SHA256.
//!
//! Wire layout (big-endian, 56 bytes total -> 75-char unpadded base64url):
//! - `0..2`   : magic `b"NT"`
//! - `2`      : version (`1`)
//! - `3`      : perms bitmask (`PERM_LISTEN | PERM_PUBLISH | PERM_ADMIN`)
//! - `4..6`   : `kid` (`u16be`) — active signing key ID
//! - `6..8`   : `flags` (`u16be`, bit 0 = `FLAG_WILDCARD_STREAM`)
//! - `8..16`  : `tenant_id` (`u64be`)
//! - `16..24` : `stream_id` (`u64be`, 0 when `FLAG_WILDCARD_STREAM` is set)
//! - `24..32` : `session_id` (`u64be`)
//! - `32..36` : `exp_sec` (`u32be`, Unix timestamp seconds)
//! - `36..40` : `grant_epoch` (`u32be`)
//! - `40..56` : 128-bit truncated HMAC-SHA256 over `"needletail-edge-ticket-v1\0" || body[0..40]`

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

pub const TICKET_MAGIC: [u8; 2] = *b"NT";
pub const TICKET_VERSION: u8 = 1;
pub const TICKET_BODY_BYTES: usize = 40;
pub const TICKET_MAC_BYTES: usize = 16;
pub const TICKET_BYTES: usize = TICKET_BODY_BYTES + TICKET_MAC_BYTES;
pub const TICKET_B64_LEN: usize = 75;

pub const TICKET_MAC_DOMAIN: &[u8] = b"needletail-edge-ticket-v1\0";
pub const TENANT_ID_DOMAIN: &[u8] = b"needletail-tenant-id-v1\0";

pub const PERM_LISTEN: u8 = 0x01;
pub const PERM_PUBLISH: u8 = 0x02;
pub const PERM_ADMIN: u8 = 0x04;

pub const FLAG_WILDCARD_STREAM: u16 = 0x0001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeTicketClaims {
    pub version: u8,
    pub perms: u8,
    pub kid: u16,
    pub flags: u16,
    pub tenant_id: u64,
    pub stream_id: u64,
    pub session_id: u64,
    pub exp_sec: u32,
    pub grant_epoch: u32,
}

impl EdgeTicketClaims {
    #[inline]
    pub fn has_perm(&self, perm: u8) -> bool {
        (self.perms & perm) == perm
    }

    #[inline]
    pub fn allows_stream(&self, stream_id: u64) -> bool {
        (self.flags & FLAG_WILDCARD_STREAM) != 0 || self.stream_id == stream_id
    }

    pub fn encode_body(&self) -> [u8; TICKET_BODY_BYTES] {
        let mut body = [0u8; TICKET_BODY_BYTES];
        body[0..2].copy_from_slice(&TICKET_MAGIC);
        body[2] = self.version;
        body[3] = self.perms;
        body[4..6].copy_from_slice(&self.kid.to_be_bytes());
        body[6..8].copy_from_slice(&self.flags.to_be_bytes());
        body[8..16].copy_from_slice(&self.tenant_id.to_be_bytes());
        body[16..24].copy_from_slice(&self.stream_id.to_be_bytes());
        body[24..32].copy_from_slice(&self.session_id.to_be_bytes());
        body[32..36].copy_from_slice(&self.exp_sec.to_be_bytes());
        body[36..40].copy_from_slice(&self.grant_epoch.to_be_bytes());
        body
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    MissingToken,
    MalformedEncoding,
    InvalidMagic,
    UnsupportedVersion(u8),
    UnknownKey(u16),
    InvalidMac,
    Expired,
    MissingPermission,
    StreamMismatch,
    TenantSuspended,
    TenantEpochRevoked,
    StreamEpochRevoked,
    SessionRevoked,
    TenantCapExceeded,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingToken => f.write_str("missing edge auth ticket"),
            Self::MalformedEncoding => f.write_str("malformed edge auth ticket"),
            Self::InvalidMagic => f.write_str("invalid edge auth ticket magic"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported edge auth ticket version {v}"),
            Self::UnknownKey(k) => write!(f, "unknown edge auth key id {k}"),
            Self::InvalidMac => f.write_str("invalid edge auth ticket MAC"),
            Self::Expired => f.write_str("edge auth ticket expired"),
            Self::MissingPermission => f.write_str("edge auth ticket lacks required permission"),
            Self::StreamMismatch => f.write_str("edge auth ticket does not cover requested stream"),
            Self::TenantSuspended => f.write_str("tenant is suspended"),
            Self::TenantEpochRevoked => f.write_str("tenant grant epoch revoked"),
            Self::StreamEpochRevoked => f.write_str("stream grant epoch revoked"),
            Self::SessionRevoked => f.write_str("session revoked"),
            Self::TenantCapExceeded => f.write_str("tenant capacity limit exceeded"),
        }
    }
}

impl std::error::Error for AuthError {}

/// Deterministically derives a 64-bit numeric `tenant_id` from a project or org ID
/// (SHA-256 of `"needletail-tenant-id-v1\0" || id`, first 8 bytes big-endian).
/// Matches the TypeScript helper `tenantIdFromString` in `needletail-cloud`.
pub fn tenant_id_from_str(id: &str) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(TENANT_ID_DOMAIN);
    hasher.update(id.as_bytes());
    let digest = hasher.finalize();
    u64::from_be_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ])
}

pub fn compute_mac(body: &[u8; TICKET_BODY_BYTES], key: &[u8; 32]) -> [u8; TICKET_MAC_BYTES] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC-SHA256 accepts any 32-byte key");
    mac.update(TICKET_MAC_DOMAIN);
    mac.update(body);
    let full = mac.finalize().into_bytes();
    let mut truncated = [0u8; TICKET_MAC_BYTES];
    truncated.copy_from_slice(&full[..TICKET_MAC_BYTES]);
    truncated
}

pub fn sign_ticket(claims: &EdgeTicketClaims, key: &[u8; 32]) -> [u8; TICKET_BYTES] {
    let body = claims.encode_body();
    let tag = compute_mac(&body, key);
    let mut out = [0u8; TICKET_BYTES];
    out[..TICKET_BODY_BYTES].copy_from_slice(&body);
    out[TICKET_BODY_BYTES..].copy_from_slice(&tag);
    out
}

pub fn encode_ticket_b64(raw: &[u8; TICKET_BYTES]) -> String {
    URL_SAFE_NO_PAD.encode(raw)
}

pub fn sign_ticket_b64(claims: &EdgeTicketClaims, key: &[u8; 32]) -> String {
    encode_ticket_b64(&sign_ticket(claims, key))
}

pub fn decode_ticket_b64(encoded: &str) -> Result<[u8; TICKET_BYTES], AuthError> {
    if encoded.len() != TICKET_B64_LEN {
        return Err(AuthError::MalformedEncoding);
    }
    let mut out = [0u8; TICKET_BYTES];
    let n = URL_SAFE_NO_PAD
        .decode_slice(encoded.as_bytes(), &mut out)
        .map_err(|_| AuthError::MalformedEncoding)?;
    if n != TICKET_BYTES {
        return Err(AuthError::MalformedEncoding);
    }
    Ok(out)
}

pub fn parse_ticket_unverified(
    raw: &[u8; TICKET_BYTES],
) -> Result<(EdgeTicketClaims, [u8; TICKET_MAC_BYTES]), AuthError> {
    if raw[0..2] != TICKET_MAGIC {
        return Err(AuthError::InvalidMagic);
    }
    let version = raw[2];
    if version != TICKET_VERSION {
        return Err(AuthError::UnsupportedVersion(version));
    }
    let claims = EdgeTicketClaims {
        version,
        perms: raw[3],
        kid: u16::from_be_bytes([raw[4], raw[5]]),
        flags: u16::from_be_bytes([raw[6], raw[7]]),
        tenant_id: u64::from_be_bytes(raw[8..16].try_into().unwrap()),
        stream_id: u64::from_be_bytes(raw[16..24].try_into().unwrap()),
        session_id: u64::from_be_bytes(raw[24..32].try_into().unwrap()),
        exp_sec: u32::from_be_bytes(raw[32..36].try_into().unwrap()),
        grant_epoch: u32::from_be_bytes(raw[36..40].try_into().unwrap()),
    };
    let mut mac = [0u8; TICKET_MAC_BYTES];
    mac.copy_from_slice(&raw[TICKET_BODY_BYTES..]);
    Ok((claims, mac))
}

pub fn verify_ticket_mac(
    raw: &[u8; TICKET_BYTES],
    key: &[u8; 32],
) -> Result<EdgeTicketClaims, AuthError> {
    let (claims, provided_mac) = parse_ticket_unverified(raw)?;
    let mut body = [0u8; TICKET_BODY_BYTES];
    body.copy_from_slice(&raw[..TICKET_BODY_BYTES]);
    let expected = compute_mac(&body, key);
    if expected.ct_eq(&provided_mac).unwrap_u8() != 1 {
        return Err(AuthError::InvalidMac);
    }
    Ok(claims)
}
