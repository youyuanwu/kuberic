//! Shared ring-backed TLS configuration.
//! Ring supports classical cryptography only, not post-quantum key exchange.

use rustls::crypto::CryptoProvider;

/// Return rustls's ring provider, keeping its deprecation allowance in one place.
///
/// Call `install_default()` on the returned provider before creating Kubernetes clients.
#[allow(deprecated)]
pub fn ring_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rustls::{pki_types::PrivatePkcs8KeyDer, SignatureScheme};

    use super::*;

    #[test]
    fn provider_preserves_ring_algorithms() {
        let provider = ring_provider();
        assert_eq!(
            provider
                .cipher_suites
                .iter()
                .map(|suite| suite.suite())
                .collect::<Vec<_>>(),
            rustls::crypto::ring::DEFAULT_CIPHER_SUITES
                .iter()
                .map(|suite| suite.suite())
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            provider
                .kx_groups
                .iter()
                .map(|group| group.name())
                .collect::<Vec<_>>(),
            rustls::crypto::ring::DEFAULT_KX_GROUPS
                .iter()
                .map(|group| group.name())
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            provider
                .signature_verification_algorithms
                .supported_schemes(),
            [
                SignatureScheme::ECDSA_NISTP384_SHA384,
                SignatureScheme::ECDSA_NISTP256_SHA256,
                SignatureScheme::ED25519,
                SignatureScheme::RSA_PSS_SHA512,
                SignatureScheme::RSA_PSS_SHA384,
                SignatureScheme::RSA_PSS_SHA256,
                SignatureScheme::RSA_PKCS1_SHA512,
                SignatureScheme::RSA_PKCS1_SHA384,
                SignatureScheme::RSA_PKCS1_SHA256,
            ],
        );
        assert_eq!(provider.signature_verification_algorithms.all.len(), 14);
        assert_eq!(
            provider.signature_verification_algorithms.mapping[0]
                .1
                .len(),
            2
        );
        assert_eq!(
            provider.signature_verification_algorithms.mapping[1]
                .1
                .len(),
            2
        );
        assert!(!provider.fips());
    }

    #[test]
    fn provider_rejects_invalid_keys_and_supports_key_exchange() {
        let provider = ring_provider();
        assert!(provider
            .key_provider
            .load_private_key(PrivatePkcs8KeyDer::from(vec![0; 32]).into())
            .is_err());
        let mut random = [0; 32];
        provider.secure_random.fill(&mut random).unwrap();
        provider.secure_random.fill(&mut []).unwrap();
        for group in provider.kx_groups {
            let first = group.start().unwrap();
            let second = group.start().unwrap();
            let public_key = first.pub_key().to_vec();
            let first_secret = first.complete(second.pub_key()).unwrap();
            let second_secret = second.complete(&public_key).unwrap();
            assert_eq!(first_secret.secret_bytes(), second_secret.secret_bytes());
        }
    }

    #[test]
    fn explicit_installation_is_used_by_client_builders_and_cannot_be_replaced() {
        ring_provider().install_default().unwrap();
        let installed = CryptoProvider::get_default().unwrap();
        assert!(ring_provider().install_default().is_err());
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        assert!(Arc::ptr_eq(installed, config.crypto_provider()));
    }
}
