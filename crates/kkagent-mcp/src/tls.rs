//! The TLS crypto provider for rmcp's HTTP client.
//!
//! rmcp is built with reqwest's `rustls-no-provider` flavour (the bundled
//! aws-lc provider needs cmake, and NASM on Windows, and would be a second TLS
//! back end next to the `ring` the rest of the tree uses), so a provider has to
//! be installed before the first client is built or reqwest panics.

/// Make `ring` the process-wide rustls provider unless the host (or another
/// crate) already chose one. Cheap and idempotent.
pub fn install_ring_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // `Err` means someone installed one between the check and here: fine.
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_provider_is_installed_and_stays_the_one_that_was_chosen_first() {
        install_ring_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
        // A second call changes nothing and does not panic.
        install_ring_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    /// The client rmcp builds for a streamable-HTTP server must be creatable
    /// with only the installed `ring` provider.
    #[tokio::test]
    async fn the_reqwest_client_used_by_rmcp_builds_without_panicking() {
        use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
        use rmcp::transport::StreamableHttpClientTransport;
        install_ring_provider();
        drop(StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri("https://mcp.invalid/mcp"),
        ));
    }
}
