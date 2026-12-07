//! Process-wide post-quantum TLS 1.3 provider for Needletail control-plane
//! agents (`etcd-client` mTLS, Operations collector, and HTTPS clients).

use rustls::crypto::{aws_lc_rs, CryptoProvider};
use std::sync::Once;

/// Builds an `aws-lc-rs`-backed `rustls` crypto provider preferring FIPS 203
/// hybrid `X25519MLKEM768` and 256-bit AEAD (`AES-256-GCM`, `ChaCha20-Poly1305`).
pub fn pqc_crypto_provider() -> CryptoProvider {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![
        aws_lc_rs::kx_group::X25519MLKEM768,
        aws_lc_rs::kx_group::SECP256R1MLKEM768,
        aws_lc_rs::kx_group::X25519,
        aws_lc_rs::kx_group::SECP256R1,
        aws_lc_rs::kx_group::SECP384R1,
        aws_lc_rs::kx_group::MLKEM1024,
        aws_lc_rs::kx_group::MLKEM768,
    ];
    for (idx, target) in [
        aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384,
        aws_lc_rs::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
        aws_lc_rs::cipher_suite::TLS13_AES_128_GCM_SHA256,
    ]
    .into_iter()
    .enumerate()
    {
        if let Some(pos) = provider.cipher_suites.iter().position(|s| *s == target) {
            let suite = provider.cipher_suites.remove(pos);
            provider.cipher_suites.insert(idx, suite);
        }
    }
    provider
}

/// Installs [`pqc_crypto_provider`] as the process-wide `rustls` default.
pub fn install_pqc_crypto_provider() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let _ = pqc_crypto_provider().install_default();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::NamedGroup;

    #[test]
    fn control_plane_tls_prefers_x25519mlkem768_and_aes_256_gcm() {
        let provider = pqc_crypto_provider();
        assert_eq!(provider.kx_groups[0].name(), NamedGroup::X25519MLKEM768);
        assert_eq!(
            provider.cipher_suites[0],
            aws_lc_rs::cipher_suite::TLS13_AES_256_GCM_SHA384
        );
    }
}
