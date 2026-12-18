//! Forge HTTP clients, shared by skipper and anything that reads forges.
//!
//! One process-wide HTTP client, one error type, one module per forge.
//! Credentials come from the forge's own CLI and live in memory only.

pub mod error;
pub mod github;

pub use error::{Error, Result};

/// The one HTTP client of the process: its connection pool and TLS config
/// are built once, so forge calls reuse connections instead of handshaking
/// per request.
pub fn http_client() -> &'static rama::http::client::DefaultHttpWebClient {
    static CLIENT: std::sync::LazyLock<rama::http::client::DefaultHttpWebClient> =
        std::sync::LazyLock::new(Default::default);
    &CLIENT
}
