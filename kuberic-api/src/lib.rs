//! Shared schema and checked authority; no Kubernetes or native effects.

mod authority;
mod crd;
pub mod tls;

pub use authority::{healthy_recovery, restart_recovery, successor_of, validate_authority};
pub use crd::*;

pub fn component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 63
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
}
