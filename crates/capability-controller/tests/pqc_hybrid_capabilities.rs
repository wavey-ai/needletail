use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use capability_controller::{Ed25519CapabilityIssuer, HybridPqcCapabilityIssuer};
use media_capability::{
    CapabilityVerifierErrorCode, CurrentMediaAuthorizationContextV1, MediaCapabilityVerifier,
    ReplayAdmissionGuard, ReplayAdmissionRejection, ReplayAdmissionV1, VerificationKeyState,
    HYBRID_PQC_SIGNATURE_BYTES,
};
use media_object::{
    CapabilityId, ContributorId, EdgeId, EndpointId, MediaCapabilityClaimsV1,
    MediaCapabilityClaimsV1Params, MediaClass, Operation, ParticipantId, SessionId, SourceId,
    TenantId,
};

const NOW: i64 = 1_784_131_220;
const ISSUER: &str = "https://control.needletail.test";
const AUDIENCE: &str = "av-contrib";
const PQC_KID: &str = "key_pqc_hybrid_01";

struct AcceptOnceGuard {
    admitted: bool,
}

impl ReplayAdmissionGuard for AcceptOnceGuard {
    fn check_and_admit(
        &mut self,
        _admission: ReplayAdmissionV1<'_>,
    ) -> Result<(), ReplayAdmissionRejection> {
        if self.admitted {
            return Err(ReplayAdmissionRejection::Replay);
        }
        self.admitted = true;
        Ok(())
    }
}

fn sample_claims() -> MediaCapabilityClaimsV1 {
    MediaCapabilityClaimsV1::new(MediaCapabilityClaimsV1Params {
        issuer: ISSUER.to_owned(),
        audience: AUDIENCE.to_owned(),
        capability_id: CapabilityId::new("cap_pqc_publish_01").unwrap(),
        tenant_id: TenantId::new("ten_wavey").unwrap(),
        session_id: SessionId::new("ses_pqc").unwrap(),
        session_epoch: 1,
        media_authorization_epoch: 2,
        subject_grant_epoch: 1,
        media_policy_version: 1,
        class_authorization_epoch: Some(1),
        binding_generation: 1,
        participant_id: ParticipantId::new("par_producer").unwrap(),
        endpoint_id: EndpointId::new("ep_studio").unwrap(),
        contributor_id: Some(ContributorId::new("con_studio").unwrap()),
        operation: Operation::Publish,
        media_class: MediaClass::Program,
        source_ids: vec![SourceId::new("src_mix").unwrap()],
        audience_ids: Vec::new(),
        take_id: None,
        topology_generation: 10,
        edge_ids: vec![EdgeId::new("edge_lon").unwrap()],
        max_channels: 2,
        max_bitrate: 512_000,
        max_datagram_bytes: 1_200,
        client_key_thumbprint: Some("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".to_owned()),
        issued_at: NOW - 10,
        not_before: NOW - 10,
        expires_at: NOW + 50,
    })
    .unwrap()
}

#[test]
fn hybrid_ed25519_mldsa65_capability_round_trips_and_blocks_tamper_and_downgrade() {
    let seed = [0x42_u8; 32];
    let pqc_issuer = HybridPqcCapabilityIssuer::generate(PQC_KID, seed).expect("pqc issuer");
    let claims = sample_claims();
    let token = pqc_issuer.sign(&claims).expect("sign hybrid pqc token");

    let keyring = pqc_issuer.verification_keyring().expect("keyring");
    let verifier = MediaCapabilityVerifier::new(keyring, ISSUER, AUDIENCE).expect("verifier");

    let tenant_id = TenantId::new("ten_wavey").unwrap();
    let session_id = SessionId::new("ses_pqc").unwrap();
    let participant_id = ParticipantId::new("par_producer").unwrap();
    let endpoint_id = EndpointId::new("ep_studio").unwrap();
    let contributor_id = ContributorId::new("con_studio").unwrap();
    let source_id = SourceId::new("src_mix").unwrap();
    let edge_id = EdgeId::new("edge_lon").unwrap();
    let ctx = CurrentMediaAuthorizationContextV1 {
        tenant_id: &tenant_id,
        session_id: &session_id,
        session_epoch: 1,
        media_authorization_epoch: 2,
        subject_grant_epoch: 1,
        media_policy_version: 1,
        class_authorization_epoch: Some(1),
        binding_generation: 1,
        topology_generation: 10,
        participant_id: &participant_id,
        endpoint_id: &endpoint_id,
        contributor_id: Some(&contributor_id),
        operation: Operation::Publish,
        media_class: MediaClass::Program,
        source_id: Some(&source_id),
        audience_id: None,
        take_id: None,
        edge_id: &edge_id,
        now: NOW,
        clock_skew_seconds: 5,
    };

    // 1. Authentic hybrid token verifies both Ed25519 + ML-DSA-65 and admits
    let mut guard = AcceptOnceGuard { admitted: false };
    let authorized = verifier
        .authorize(&token, &ctx, &mut guard)
        .expect("hybrid PQC capability must authorize");
    assert_eq!(authorized.key_id().as_str(), PQC_KID);
    assert_eq!(authorized.key_state(), VerificationKeyState::Active);

    // 2. Flip 1 bit in the Ed25519 signature half -> rejected
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3);
    let mut sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
    assert_eq!(sig_bytes.len(), HYBRID_PQC_SIGNATURE_BYTES);
    sig_bytes[0] ^= 0x01;
    let bad_ed = format!(
        "{}.{}.{}",
        parts[0],
        parts[1],
        URL_SAFE_NO_PAD.encode(&sig_bytes)
    );
    let mut guard2 = AcceptOnceGuard { admitted: false };
    assert_eq!(
        verifier.authorize(&bad_ed, &ctx, &mut guard2).unwrap_err().code(),
        CapabilityVerifierErrorCode::InvalidSignature
    );

    // 3. Flip 1 bit in the FIPS 204 ML-DSA-65 signature half -> rejected
    sig_bytes[0] ^= 0x01; // restore Ed25519 half
    sig_bytes[64 + 100] ^= 0x01; // corrupt ML-DSA-65 half
    let bad_pq = format!(
        "{}.{}.{}",
        parts[0],
        parts[1],
        URL_SAFE_NO_PAD.encode(&sig_bytes)
    );
    let mut guard3 = AcceptOnceGuard { admitted: false };
    assert_eq!(
        verifier.authorize(&bad_pq, &ctx, &mut guard3).unwrap_err().code(),
        CapabilityVerifierErrorCode::InvalidSignature
    );

    // 4. Downgrade attack: a valid classical EdDSA token signed with the EXACT
    // same Ed25519 key + kid MUST be rejected by the hybrid PQC keyring!
    let classical_issuer = Ed25519CapabilityIssuer::new(
        PQC_KID,
        ed25519_dalek::SigningKey::from_bytes(&seed),
        Vec::new(),
    )
    .expect("classical issuer");
    let classical_token = classical_issuer.sign(&claims).expect("sign classical");
    let mut guard4 = AcceptOnceGuard { admitted: false };
    assert_eq!(
        verifier
            .authorize(&classical_token, &ctx, &mut guard4)
            .unwrap_err()
            .code(),
        CapabilityVerifierErrorCode::InvalidProtectedHeader
    );
}
