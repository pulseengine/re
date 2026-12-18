//! The process's TLS provider. Every HTTPS client in re (the providers, llmster, Copilot, the
//! worker host's upstream) is a reqwest client on rustls, and reqwest takes the process-wide
//! rustls provider when one is installed. Installing aws-lc-rs at start pins it: its default
//! key-exchange groups offer the post-quantum hybrid X25519MLKEM768 first, so a server that
//! supports it negotiates it, whatever else in the dependency graph might prefer.

/// Install aws-lc-rs as the process's rustls provider. Call once at start, before any client is
/// built; a later call keeps the provider already installed.
pub fn install_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[cfg(test)]
#[path = "tls_tests.rs"]
mod tests;
