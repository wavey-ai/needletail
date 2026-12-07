# Needletail Post-Quantum Cryptography (PQC) Architecture

This document records Needletail's cryptographic posture across all transport,
media, ingest, backbone, control-plane, and identity layers — engineered to
maximize post-quantum security (FIPS 203 ML-KEM + FIPS 204 ML-DSA + 256-bit
AEAD) with **zero added steady-state latency** on ultra-low-latency media lanes.

---

## 1. Layer-by-Layer Cryptography Matrix

| Layer | Implementation | Key Exchange / Auth | Symmetric Data Plane | Steady-State Latency Impact |
|---|---|---|---|---|
| **Edge HTTP/1.1, HTTP/2, QUIC HTTP/3 (Quinn), WebTransport, Raw TCP+TLS** | `web-services/web-service` (`src/tls.rs`, `h2.rs`, `h3.rs`, `raw_tcp.rs`, `quic_relay.rs`), `tls-helpers`, `av-mesh/src/pqc_tls.rs` | **`X25519MLKEM768`** (FIPS 203 hybrid, preferred first), `SECP256R1MLKEM768`, `MLKEM1024`, `MLKEM768`, classical fallbacks (`aws-lc-rs`) | **`TLS13_AES_256_GCM_SHA384`** → `TLS13_CHACHA20_POLY1305_SHA256` → `TLS13_AES_128_GCM_SHA256` (`TlsProfile::PqcStrict` default; optional `TlsProfile::LowCpu`) | **0 ns** for ML-KEM (runs once at handshake, ~20–35 µs); **~30–80 ns** per 1,200 B packet for AES-256 vs AES-128 on AES-NI/VAES |
| **Edge HTTP/3 (`tokio-quiche` / BoringSSL)** | `web-services/web-service/src/h3_tokio_quiche.rs` (`PqcBoringHook`) | **`X25519MLKEM768`** (`boring` `pq-experimental` curve list `X25519MLKEM768:X25519:P-256:P-384`, TLS 1.3 min) | BoringSSL TLS 1.3 AEAD | **0 ns** steady-state; 0 extra RTTs |
| **Ultra-Low-Latency UDP (`NTU/1`) & WebRTC Media Payloads** | `av-mesh/src/media_aead.rs` (`NTE1`) & `soundkit/src/audio_content_crypto.rs` (`ACE1`) | 256-bit stream-epoch key delivered over PQC TLS 1.3 (0 extra RTTs) | **`AES-256-GCM`** (default via `aws-lc-rs`, ~150–250 ns/1200 B) or **`ChaCha20-Poly1305`**; **single-encrypt broadcast** (0 ns per-listener fanout via `sendmmsg`/GSO/WebRTC `broadcast`) | **0 ns per listener**; 32 B wire overhead (fits under 1,280 B IPv6 min MTU with `DEFAULT_SYMBOL_SIZE = 1200`) |
| **Inter-Region Mesh Backbone (`RLS1` + Cache Mesh UDP)** | `needletail/scripts/pqc_backbone.py` + `deploy/pqc-backbone/needletail-rosenpass.service` | **WireGuard Curve25519 + per-link 256-bit PQ-PSK** + **Rosenpass** (`Classic McEliece + ML-KEM` rotating PSK every ~2 min) | Kernel **ChaCha20-Poly1305** (256-bit, multi-queue, `MTU = 1420`) | **~5–15 µs** in Linux kernel; **0 lines** added to `av-mesh` fast-plane OS threads |
| **WebRTC WHEP Transport** | `web-services/webrtc` (`webrtc 0.21` + `crypto-aws-lc-rs`) | Classical DTLS 1.2 (upstream `rtc-dtls` ecosystem limit) — **protected against HNDL by E2E `NTE1`/`ACE1` 256-bit AEAD** | SRTP/DTLS (`aws-lc-rs`) + optional `NTE1`/`ACE1` 256-bit AEAD | **0 ns per listener** for `NTE1` |
| **Ingest: RTMPS / SRT / RIST / TCP+TLS** | `rtmp-ingress/src/upload.rs`, `web-services/upload-response/src/{tcp,srt}.rs`, `rist-rs/rist-core/src/crypto.rs` | RTMPS & TCP+TLS: **`X25519MLKEM768`** (`aws-lc-rs`). SRT: `EnforceSrtEncryption` (≥32 B passphrase, AES-256). RIST: Main Profile PSK AES-256-CTR | `AES-256-GCM` (RTMPS/TCP+TLS), `AES-256` (SRT/RIST) | Hardware AES-NI/VAES |
| **Cloud Control Plane & Sealed Secrets (`wls2`)** | `needletail-cloud/packages/protocol/src/sealed-token.ts`, `agent/src/seal-key.ts`, `apps/api/src/services/linode.ts` | **`wls2` hybrid `X25519 + ML-KEM-768`** (FIPS 203 via `@noble/post-quantum`) + HKDF-SHA256; Cloudflare Workers frontend uses `X25519MLKEM768` | **`AES-256-GCM`**, `NTL1` 256-bit HMAC-SHA256, `HS256` JWTs | Offline / enrollment-only |
| **Media Capabilities (Tier 3 PQC Signatures)** | `needletail/crates/media-capability`, `needletail/crates/capability-controller` (`HybridPqcCapabilityIssuer`) | **Hybrid `Ed25519+ML-DSA-65`** (NIST FIPS 204 via `aws-lc-rs`); strict dual verification + anti-downgrade pinning alongside v1 `EdDSA` | Signed canonical claims (`needletail-media-capability+jwt`) | Verified once at session admission (hot path uses 56 B `NTL1` HMAC-SHA256) |
| **Control Plane `etcd` & Operations Collector** | `needletail/src/pqc_tls.rs`, `needletail-controller-agent`, `needletail-operations-collector` | **`X25519MLKEM768`** mTLS (`aws-lc-rs` + Go 1.24+ `etcd`) | **`TLS13_AES_256_GCM_SHA384`** | Control plane only |

---

## 2. TLS Profiles (`PqcStrict` vs `LowCpu`)

Both profiles negotiate hybrid **`X25519MLKEM768`** first (with `SECP256R1MLKEM768`,
classical `X25519`/`P-256`/`P-384` fallbacks, and pure `MLKEM1024`/`MLKEM768`):

- **`TlsProfile::PqcStrict` (default)**: Prefers `TLS13_AES_256_GCM_SHA384`, then
  `TLS13_CHACHA20_POLY1305_SHA256`, then `TLS13_AES_128_GCM_SHA256`. Meets 256-bit
  symmetric post-quantum requirements (CNSA 2.0 / BSI / ANSSI) with < 80 ns per
  1,200 B packet overhead vs AES-128-GCM on AES-NI/VAES.
- **`TlsProfile::LowCpu`**: Keeps `X25519MLKEM768` key exchange first while
  preferring 10-round `TLS13_AES_128_GCM_SHA256` ahead of `TLS13_AES_256_GCM_SHA384`
  for maximum aggregate 4K fanout CPU headroom.

---

## 3. Accurate Public Claims Boundaries

- **With Tier 1 + Tier 2 enabled in production**:
  > *"End-to-end Post-Quantum encrypted media delivery using NIST FIPS 203 hybrid
  > `X25519MLKEM768` / `ML-KEM-1024` key exchange and 256-bit AEAD (`AES-256-GCM` /
  > `ChaCha20-Poly1305`) across TLS 1.3, QUIC/HTTP/3, WebTransport, inter-region
  > WireGuard+Rosenpass backbone, sealed secrets (`wls2`), and ultra-low-latency
  > `NTE1`/`ACE1` media datagrams — resistant to Harvest-Now-Decrypt-Later."*
- **With Tier 3 hybrid capabilities enabled (`HybridPqcCapabilityIssuer`)**:
  > *"Post-quantum hybrid `Ed25519+ML-DSA-65` (FIPS 204) capability token
  > authentication with anti-downgrade verification."*
- **Ecosystem caveats to state transparently**:
  1. **Public WebPKI certificates** (`*.ntc.wavey.io`, `wavey.io`) remain Let's
     Encrypt ECDSA P-256/P-384 until browsers and public CAs roll out ML-DSA /
     Merkle Tree Certificates. Certificate authentication does *not* weaken
     Harvest-Now-Decrypt-Later confidentiality, which is protected by `X25519MLKEM768`.
  2. **WebRTC DTLS transport** remains classical DTLS 1.2 until browsers and
     `rtc-dtls` ship DTLS 1.3 + ML-KEM; WebRTC media confidentiality is still
     HNDL-protected when wrapped in `NTE1` or `ACE1` 256-bit E2E encryption.
     Prefer **WebTransport** over WebRTC for native transport-layer PQC in browsers.

---

## 4. Verification Commands

```sh
# 1. tls-helpers PQC TLS 1.3 handshake (verifies X25519MLKEM768 + AES-256-GCM)
cargo test --manifest-path tls-helpers/Cargo.toml

# 2. web-services H2, Quinn H3/WebTransport, and TokioQuiche/BoringSSL PQC tests
cargo test --manifest-path web-services/Cargo.toml -p av-web-service \
  --features h3-tokio-quiche --lib --test pqc_handshake --test tokio_quiche_backend_smoke

# 3. av-mesh PQC TLS provider + NTE1 256-bit AEAD tests
cargo test --manifest-path av-mesh/Cargo.toml --lib pqc_tls
cargo test --manifest-path av-mesh/Cargo.toml --lib media_aead

# 4. needletail workspace (control-plane PQC TLS + FIPS 204 ML-DSA-65 hybrid capabilities)
cargo test --manifest-path needletail/Cargo.toml --workspace

# 5. WireGuard + Rosenpass PQ-PSK backbone generator tests
python3 -m unittest discover -s needletail/scripts -p "test_pqc_backbone.py" -v

# 6. needletail-cloud wls2 (X25519 + ML-KEM-768) sealed token tests
(cd needletail-cloud && npx vitest run packages/protocol/test/sealed-token.test.ts \
  agent/test/managed.test.ts apps/api/test/linode-connections.test.ts)

# 7. Live edge endpoint probe with OpenSSL 3.5+ / 4.x
openssl s_client -connect <edge-host>:19444 -tls1_3 -groups X25519MLKEM768 </dev/null \
  | grep -E "Negotiated TLS1.3 group|Cipher is|Protocol"
```
