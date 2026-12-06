//! Explicit ring-backed TLS configuration using rustls's public provider interfaces.
//! Ring supports classical cryptography only, not post-quantum key exchange.

use std::sync::Arc;

use rustls::{
    crypto::{
        CryptoProvider, GetRandomFailed, KeyProvider, SecureRandom, WebPkiSupportedAlgorithms,
    },
    pki_types::PrivateKeyDer,
    sign::SigningKey,
    Error, SignatureScheme,
};
use webpki::ring as verification;
use zeroize::Zeroizing;

/// Construct a ring provider without the deprecated rustls convenience constructor.
///
/// Call `install_default()` on the returned provider before creating Kubernetes clients.
/// Cipher suites, key exchange groups, and signature preferences match rustls's ring defaults.
pub fn ring_provider() -> CryptoProvider {
    CryptoProvider {
        cipher_suites: rustls::crypto::ring::DEFAULT_CIPHER_SUITES.to_vec(),
        kx_groups: rustls::crypto::ring::DEFAULT_KX_GROUPS.to_vec(),
        signature_verification_algorithms: WebPkiSupportedAlgorithms {
            all: &[
                verification::ECDSA_P256_SHA256,
                verification::ECDSA_P256_SHA384,
                verification::ECDSA_P384_SHA256,
                verification::ECDSA_P384_SHA384,
                verification::ED25519,
                verification::RSA_PSS_2048_8192_SHA256_LEGACY_KEY,
                verification::RSA_PSS_2048_8192_SHA384_LEGACY_KEY,
                verification::RSA_PSS_2048_8192_SHA512_LEGACY_KEY,
                verification::RSA_PKCS1_2048_8192_SHA256,
                verification::RSA_PKCS1_2048_8192_SHA384,
                verification::RSA_PKCS1_2048_8192_SHA512,
                verification::RSA_PKCS1_2048_8192_SHA256_ABSENT_PARAMS,
                verification::RSA_PKCS1_2048_8192_SHA384_ABSENT_PARAMS,
                verification::RSA_PKCS1_2048_8192_SHA512_ABSENT_PARAMS,
            ],
            mapping: &[
                // TLS 1.3 uses the first algorithm; TLS 1.2 also permits the other curve.
                (
                    SignatureScheme::ECDSA_NISTP384_SHA384,
                    &[
                        verification::ECDSA_P384_SHA384,
                        verification::ECDSA_P256_SHA384,
                    ],
                ),
                (
                    SignatureScheme::ECDSA_NISTP256_SHA256,
                    &[
                        verification::ECDSA_P256_SHA256,
                        verification::ECDSA_P384_SHA256,
                    ],
                ),
                (SignatureScheme::ED25519, &[verification::ED25519]),
                (
                    SignatureScheme::RSA_PSS_SHA512,
                    &[verification::RSA_PSS_2048_8192_SHA512_LEGACY_KEY],
                ),
                (
                    SignatureScheme::RSA_PSS_SHA384,
                    &[verification::RSA_PSS_2048_8192_SHA384_LEGACY_KEY],
                ),
                (
                    SignatureScheme::RSA_PSS_SHA256,
                    &[verification::RSA_PSS_2048_8192_SHA256_LEGACY_KEY],
                ),
                (
                    SignatureScheme::RSA_PKCS1_SHA512,
                    &[verification::RSA_PKCS1_2048_8192_SHA512],
                ),
                (
                    SignatureScheme::RSA_PKCS1_SHA384,
                    &[verification::RSA_PKCS1_2048_8192_SHA384],
                ),
                (
                    SignatureScheme::RSA_PKCS1_SHA256,
                    &[verification::RSA_PKCS1_2048_8192_SHA256],
                ),
            ],
        },
        secure_random: &Ring,
        key_provider: &Ring,
    }
}

#[derive(Debug)]
struct Ring;

impl SecureRandom for Ring {
    fn fill(&self, buffer: &mut [u8]) -> Result<(), GetRandomFailed> {
        use ring::rand::SecureRandom;

        ring::rand::SystemRandom::new()
            .fill(buffer)
            .map_err(|_| GetRandomFailed)
    }
}

impl KeyProvider for Ring {
    fn load_private_key(&self, key: PrivateKeyDer<'static>) -> Result<Arc<dyn SigningKey>, Error> {
        rustls::crypto::ring::sign::any_supported_type(&Zeroizing::new(key))
    }
}

#[cfg(test)]
mod tests {
    use ring::{
        rand::SystemRandom,
        signature::{self, EcdsaKeyPair, Ed25519KeyPair, KeyPair},
    };
    use rustls::pki_types::PrivatePkcs8KeyDer;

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
    fn key_loading_and_signature_verification_agree() {
        let random = SystemRandom::new();
        for (algorithm, scheme) in [
            (
                &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
                SignatureScheme::ECDSA_NISTP256_SHA256,
            ),
            (
                &signature::ECDSA_P384_SHA384_ASN1_SIGNING,
                SignatureScheme::ECDSA_NISTP384_SHA384,
            ),
        ] {
            let key = EcdsaKeyPair::generate_pkcs8(algorithm, &random).unwrap();
            let pair = EcdsaKeyPair::from_pkcs8(algorithm, key.as_ref(), &random).unwrap();
            check_signature(key.as_ref(), pair.public_key().as_ref(), scheme);
        }
        let key = Ed25519KeyPair::generate_pkcs8(&random).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(key.as_ref()).unwrap();
        check_signature(
            key.as_ref(),
            pair.public_key().as_ref(),
            SignatureScheme::ED25519,
        );
    }

    fn check_signature(der: &[u8], public_key: &[u8], scheme: SignatureScheme) {
        let provider = ring_provider();
        let key = provider
            .key_provider
            .load_private_key(PrivatePkcs8KeyDer::from(der.to_vec()).into())
            .unwrap();
        let signer = key.choose_scheme(&[scheme]).unwrap();
        assert_eq!(signer.scheme(), scheme);
        let signature = signer.sign(b"provider regression").unwrap();
        let (_, algorithms) = provider
            .signature_verification_algorithms
            .mapping
            .iter()
            .find(|(candidate, _)| *candidate == scheme)
            .unwrap();
        algorithms[0]
            .verify_signature(public_key, b"provider regression", &signature)
            .unwrap();
        assert!(algorithms[0]
            .verify_signature(public_key, b"modified message", &signature)
            .is_err());
        assert!(key
            .choose_scheme(&[SignatureScheme::RSA_PKCS1_SHA256])
            .is_none());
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
