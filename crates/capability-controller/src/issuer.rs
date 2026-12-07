use std::collections::BTreeSet;
use std::fmt;

use aws_lc_rs::signature::{KeyPair as PqKeyPair, PqdsaKeyPair, ML_DSA_65_SIGNING};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use media_capability::{
    KeyId, VerificationKeyring, HYBRID_PQC_SIGNATURE_BYTES, HYBRID_PQC_SIGNATURE_SEGMENT_BYTES,
    ML_DSA_65_SIGNATURE_BYTES, PROTECTED_ALGORITHM, PROTECTED_HYBRID_PQC_ALGORITHM,
    PROTECTED_TOKEN_TYPE,
};
use media_object::MediaCapabilityClaimsV1;
use serde::ser::SerializeStruct;
use serde::{Serialize, Serializer};

use crate::error::{ControllerError, ControllerErrorCode, ControllerStage, Result};

#[derive(Serialize)]
struct ProtectedHeader<'a> {
    alg: &'static str,
    kid: &'a KeyId,
    typ: &'static str,
}

const MAX_PUBLISHED_KEYS: usize = 8;
const MINIMUM_ROTATION_OVERLAP_SECONDS: i64 = 95;
const ED25519_SIGNATURE_SEGMENT_BYTES: usize = 86;
const REDACTED: &str = "[REDACTED]";

/// One old public key retained through the capability lifetime plus clock skew.
pub struct RetiringPublicKey {
    key_id: KeyId,
    public_key: VerifyingKey,
    accept_until: i64,
}

impl RetiringPublicKey {
    /// Validate an overlapping old public key.
    ///
    /// # Errors
    ///
    /// Returns an error unless the overlap is at least 90 seconds plus five
    /// seconds of permitted verifier skew.
    pub fn new(
        key_id: impl Into<String>,
        public_key: [u8; 32],
        rotation_started_at: i64,
        accept_until: i64,
    ) -> Result<Self> {
        if accept_until.saturating_sub(rotation_started_at) < MINIMUM_ROTATION_OVERLAP_SECONDS {
            return Err(ControllerError::new(
                ControllerErrorCode::InvalidControllerState,
                ControllerStage::CapabilityIssuance,
                "retiring key overlap is shorter than capability lifetime plus clock skew",
            ));
        }
        let key_id = KeyId::new(key_id).map_err(|_error| {
            ControllerError::new(
                ControllerErrorCode::InvalidControllerState,
                ControllerStage::CapabilityIssuance,
                "retiring key ID is invalid",
            )
        })?;
        let public_key = VerifyingKey::from_bytes(&public_key).map_err(|_error| {
            ControllerError::new(
                ControllerErrorCode::InvalidControllerState,
                ControllerStage::CapabilityIssuance,
                "retiring Ed25519 public key is invalid",
            )
        })?;
        Ok(Self {
            key_id,
            public_key,
            accept_until,
        })
    }

    /// Return the public key overlap deadline.
    #[must_use]
    pub const fn accept_until(&self) -> i64 {
        self.accept_until
    }
}

impl fmt::Debug for RetiringPublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RetiringPublicKey")
            .field("key_id", &REDACTED)
            .field("public_key", &REDACTED)
            .field("accept_until", &self.accept_until)
            .finish()
    }
}

/// Standard public Ed25519 JWK. Serialization is an intentional public boundary.
#[derive(Clone, Eq, PartialEq)]
pub struct JwkPublicKey {
    key_type: &'static str,
    curve: &'static str,
    key_use: &'static str,
    algorithm: &'static str,
    key_id: String,
    public_x: String,
}

impl JwkPublicKey {
    fn new(key_id: &KeyId, public_key: &VerifyingKey) -> Self {
        Self {
            key_type: "OKP",
            curve: "Ed25519",
            key_use: "sig",
            algorithm: PROTECTED_ALGORITHM,
            key_id: key_id.as_str().to_owned(),
            public_x: URL_SAFE_NO_PAD.encode(public_key.to_bytes()),
        }
    }

    /// Return the explicit public key ID for JWKS/verification configuration.
    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Return the unpadded base64url Ed25519 public key coordinate.
    #[must_use]
    pub fn public_x(&self) -> &str {
        &self.public_x
    }
}

impl Serialize for JwkPublicKey {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("JwkPublicKey", 6)?;
        state.serialize_field("kty", self.key_type)?;
        state.serialize_field("crv", self.curve)?;
        state.serialize_field("use", self.key_use)?;
        state.serialize_field("alg", self.algorithm)?;
        state.serialize_field("kid", &self.key_id)?;
        state.serialize_field("x", &self.public_x)?;
        state.end()
    }
}

impl fmt::Debug for JwkPublicKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JwkPublicKey")
            .field("kty", &self.key_type)
            .field("crv", &self.curve)
            .field("use", &self.key_use)
            .field("alg", &self.algorithm)
            .field("key_id", &REDACTED)
            .field("public_x", &REDACTED)
            .finish()
    }
}

/// Deterministically ordered public-only JWKS rotation view.
#[derive(Clone, Eq, PartialEq, Serialize)]
pub struct JwksView {
    keys: Vec<JwkPublicKey>,
}

impl JwksView {
    /// Return the currently published public keys.
    #[must_use]
    pub fn keys(&self) -> &[JwkPublicKey] {
        &self.keys
    }
}

impl fmt::Debug for JwksView {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("JwksView")
            .field("public_key_count", &self.keys.len())
            .finish()
    }
}

/// Online Ed25519 issuer with one active private key and public-only overlap keys.
pub struct Ed25519CapabilityIssuer {
    active_key_id: KeyId,
    encoded_protected_header: String,
    signing_key: SigningKey,
    retiring_keys: Vec<RetiringPublicKey>,
}

impl Ed25519CapabilityIssuer {
    /// Construct an issuer from externally loaded key material.
    ///
    /// This crate deliberately has no environment/file key loader.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid or duplicate key IDs or too many overlap keys.
    pub fn new(
        active_key_id: impl Into<String>,
        signing_key: SigningKey,
        mut retiring_keys: Vec<RetiringPublicKey>,
    ) -> Result<Self> {
        let active_key_id = KeyId::new(active_key_id).map_err(|_error| {
            ControllerError::new(
                ControllerErrorCode::InvalidControllerState,
                ControllerStage::CapabilityIssuance,
                "active signing key ID is invalid",
            )
        })?;
        if retiring_keys.len().saturating_add(1) > MAX_PUBLISHED_KEYS {
            return Err(ControllerError::new(
                ControllerErrorCode::InvalidControllerState,
                ControllerStage::CapabilityIssuance,
                "public verification key set exceeds its fixed bound",
            ));
        }
        retiring_keys.sort_by(|left, right| left.key_id.cmp(&right.key_id));
        let mut seen = BTreeSet::new();
        seen.insert(active_key_id.as_str());
        for key in &retiring_keys {
            if !seen.insert(key.key_id.as_str()) {
                return Err(ControllerError::new(
                    ControllerErrorCode::InvalidControllerState,
                    ControllerStage::CapabilityIssuance,
                    "public verification key IDs must be unique",
                ));
            }
        }
        let header = serde_json::to_vec(&ProtectedHeader {
            alg: PROTECTED_ALGORITHM,
            kid: &active_key_id,
            typ: PROTECTED_TOKEN_TYPE,
        })
        .map_err(|_error| signing_error())?;
        let encoded_protected_header = URL_SAFE_NO_PAD.encode(header);
        Ok(Self {
            active_key_id,
            encoded_protected_header,
            signing_key,
            retiring_keys,
        })
    }

    /// Sign canonical P00 claims using the exact protected header accepted by
    /// `media-capability`.
    ///
    /// # Errors
    ///
    /// Returns a stable error if canonical claims/header serialization fails.
    pub fn sign(&self, claims: &MediaCapabilityClaimsV1) -> Result<String> {
        let claims = claims
            .to_canonical_json_vec()
            .map_err(|_error| signing_error())?;
        let claims_encoded_len =
            base64::encoded_len(claims.len(), false).ok_or_else(signing_error)?;
        let total_len = self.encoded_protected_header.len()
            + 1
            + claims_encoded_len
            + 1
            + ED25519_SIGNATURE_SEGMENT_BYTES;
        let mut compact = String::with_capacity(total_len);
        compact.push_str(&self.encoded_protected_header);
        compact.push('.');
        URL_SAFE_NO_PAD.encode_string(&claims, &mut compact);
        let signature = self.signing_key.sign(compact.as_bytes());
        compact.push('.');
        URL_SAFE_NO_PAD.encode_string(signature.to_bytes(), &mut compact);
        Ok(compact)
    }

    /// Publish the active public key and still-valid overlap keys.
    #[must_use]
    pub fn jwks(&self, now: i64) -> JwksView {
        let mut keys = vec![JwkPublicKey::new(
            &self.active_key_id,
            &self.signing_key.verifying_key(),
        )];
        keys.extend(
            self.retiring_keys
                .iter()
                .filter(|key| now < key.accept_until)
                .map(|key| JwkPublicKey::new(&key.key_id, &key.public_key)),
        );
        keys.sort_by(|left, right| left.key_id.cmp(&right.key_id));
        JwksView { keys }
    }

    /// Build the public verifier keyring matching the current rotation view.
    ///
    /// # Errors
    ///
    /// Returns a stable error if public-key configuration cannot be represented.
    pub fn verification_keyring(&self, now: i64) -> Result<VerificationKeyring> {
        let mut keyring = VerificationKeyring::new();
        keyring
            .insert_active(
                self.active_key_id.as_str(),
                self.signing_key.verifying_key().to_bytes(),
            )
            .map_err(|_error| signing_error())?;
        for key in &self.retiring_keys {
            if now < key.accept_until {
                keyring
                    .insert_retiring(
                        key.key_id.as_str(),
                        key.public_key.to_bytes(),
                        key.accept_until,
                    )
                    .map_err(|_error| signing_error())?;
            }
        }
        Ok(keyring)
    }
}

impl fmt::Debug for Ed25519CapabilityIssuer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Ed25519CapabilityIssuer")
            .field("active_key_id", &REDACTED)
            .field("encoded_protected_header", &REDACTED)
            .field("signing_key", &REDACTED)
            .field("retiring_key_count", &self.retiring_keys.len())
            .finish()
    }
}

fn signing_error() -> ControllerError {
    ControllerError::new(
        ControllerErrorCode::SigningFailed,
        ControllerStage::CapabilityIssuance,
        "capability could not be signed with the configured issuer",
    )
}

/// Post-quantum hybrid capability issuer signing canonical claims with BOTH
/// Ed25519 and NIST FIPS 204 ML-DSA-65 (`alg: "Ed25519+ML-DSA-65"`).
pub struct HybridPqcCapabilityIssuer {
    active_key_id: KeyId,
    encoded_protected_header: String,
    ed25519_key: SigningKey,
    ml_dsa_65_key: PqdsaKeyPair,
}

impl HybridPqcCapabilityIssuer {
    /// Generate a fresh FIPS 204 ML-DSA-65 key pair paired with an Ed25519
    /// signing key.
    ///
    /// # Errors
    ///
    /// Returns an error if the key ID is invalid or key generation fails.
    pub fn generate(active_key_id: impl Into<String>, ed25519_seed: [u8; 32]) -> Result<Self> {
        let active_key_id = KeyId::new(active_key_id).map_err(|_error| {
            ControllerError::new(
                ControllerErrorCode::InvalidControllerState,
                ControllerStage::CapabilityIssuance,
                "active key ID is invalid",
            )
        })?;
        let ed25519_key = SigningKey::from_bytes(&ed25519_seed);
        let ml_dsa_65_key = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING).map_err(|_error| signing_error())?;
        let header = serde_json::to_vec(&ProtectedHeader {
            alg: PROTECTED_HYBRID_PQC_ALGORITHM,
            kid: &active_key_id,
            typ: PROTECTED_TOKEN_TYPE,
        })
        .map_err(|_error| signing_error())?;
        let encoded_protected_header = URL_SAFE_NO_PAD.encode(header);
        Ok(Self {
            active_key_id,
            encoded_protected_header,
            ed25519_key,
            ml_dsa_65_key,
        })
    }

    /// Return the 32-byte Ed25519 public verifying key.
    #[must_use]
    pub fn ed25519_public_key(&self) -> [u8; 32] {
        self.ed25519_key.verifying_key().to_bytes()
    }

    /// Return the 1,952-byte FIPS 204 ML-DSA-65 public key.
    #[must_use]
    pub fn ml_dsa_65_public_key(&self) -> Vec<u8> {
        self.ml_dsa_65_key.public_key().as_ref().to_vec()
    }

    /// Sign canonical media-capability claims with BOTH Ed25519 and ML-DSA-65.
    ///
    /// # Errors
    ///
    /// Returns a stable error if serialization or signing fails.
    pub fn sign(&self, claims: &MediaCapabilityClaimsV1) -> Result<String> {
        let claims = claims
            .to_canonical_json_vec()
            .map_err(|_error| signing_error())?;
        let claims_encoded_len =
            base64::encoded_len(claims.len(), false).ok_or_else(signing_error)?;
        let total_len = self.encoded_protected_header.len()
            + 1
            + claims_encoded_len
            + 1
            + HYBRID_PQC_SIGNATURE_SEGMENT_BYTES;
        let mut compact = String::with_capacity(total_len);
        compact.push_str(&self.encoded_protected_header);
        compact.push('.');
        URL_SAFE_NO_PAD.encode_string(&claims, &mut compact);

        let ed_sig = self.ed25519_key.sign(compact.as_bytes());
        let mut pq_sig = vec![0_u8; ML_DSA_65_SIGNATURE_BYTES];
        let written = self
            .ml_dsa_65_key
            .sign(compact.as_bytes(), &mut pq_sig)
            .map_err(|_error| signing_error())?;
        if written != ML_DSA_65_SIGNATURE_BYTES {
            return Err(signing_error());
        }

        let mut combined = Vec::with_capacity(HYBRID_PQC_SIGNATURE_BYTES);
        combined.extend_from_slice(&ed_sig.to_bytes());
        combined.extend_from_slice(&pq_sig);

        compact.push('.');
        URL_SAFE_NO_PAD.encode_string(&combined, &mut compact);
        Ok(compact)
    }

    /// Build a [`VerificationKeyring`] pinned to this hybrid PQC key.
    ///
    /// # Errors
    ///
    /// Returns an error if the public key material cannot be registered.
    pub fn verification_keyring(&self) -> Result<VerificationKeyring> {
        let mut keyring = VerificationKeyring::new();
        keyring
            .insert_active_hybrid_pqc(
                self.active_key_id.as_str(),
                self.ed25519_public_key(),
                self.ml_dsa_65_public_key(),
            )
            .map_err(|_error| signing_error())?;
        Ok(keyring)
    }
}

impl fmt::Debug for HybridPqcCapabilityIssuer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HybridPqcCapabilityIssuer")
            .field("active_key_id", &REDACTED)
            .field("encoded_protected_header", &REDACTED)
            .finish_non_exhaustive()
    }
}
