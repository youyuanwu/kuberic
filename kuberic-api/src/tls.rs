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
