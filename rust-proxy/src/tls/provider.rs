//! Rustls crypto-provider helpers.
//!
//! `Cargo.toml` enables only rustls' `ring` feature. Starting with 0.23.48
//! rustls deprecates the ring provider because ring has no post-quantum key
//! exchange, and 0.23.49 deprecates the provider-less config builders for the
//! same reason. Keeping the single `allow(deprecated)` here avoids scattering
//! it across every TLS call site; migrating to another provider only needs to
//! change this module.

use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, ConfigBuilder, ServerConfig, SupportedProtocolVersion, WantsVerifier};

fn ring_provider() -> CryptoProvider {
    #[allow(
        deprecated,
        reason = "ring is the only rustls crypto provider enabled in Cargo.toml"
    )]
    rustls::crypto::ring::default_provider()
}

/// Installs the ring crypto provider as the process-wide rustls default.
pub(crate) fn install_default_provider() -> Result<(), Arc<CryptoProvider>> {
    ring_provider().install_default()
}

/// Builds a client config builder backed by the ring provider.
pub(crate) fn client_config_builder() -> ConfigBuilder<ClientConfig, WantsVerifier> {
    #[allow(
        deprecated,
        reason = "ring is the only rustls crypto provider enabled in Cargo.toml"
    )]
    ClientConfig::builder()
}

/// Builds a server config builder backed by the ring provider with the given
/// protocol versions.
pub(crate) fn server_config_builder(
    versions: &[&'static SupportedProtocolVersion],
) -> ConfigBuilder<ServerConfig, WantsVerifier> {
    #[allow(
        deprecated,
        reason = "ring is the only rustls crypto provider enabled in Cargo.toml"
    )]
    ServerConfig::builder_with_protocol_versions(versions)
}
