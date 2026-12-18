use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No usable token: `gh` is logged out, or the forge answered 401.
    #[error("gh requires authentication - run `gh auth login`")]
    AuthRequired,

    #[error("gh is not installed or not in PATH")]
    GhNotInstalled,

    #[error("gh timed out after {0:?}")]
    GhTimeout(Duration),

    #[error("gh IO error: {0}")]
    GhIo(#[source] std::io::Error),

    /// The token `gh` printed cannot be sent as a header.
    #[error("gh printed a token that is not a valid header value: {0}")]
    BadToken(String),

    /// The request got no response: connect, TLS, timeout or a dropped body.
    #[error("{api} request failed: {reason}")]
    Transport { api: &'static str, reason: String },

    /// The forge answered with a status the caller did not accept.
    #[error("{api} answered {status}: {message}")]
    Status { api: &'static str, status: u16, message: String },

    #[error("{api} JSON error: {source}")]
    Json {
        api: &'static str,
        #[source]
        source: serde_json::Error,
    },

    /// The answer had a shape the client does not understand.
    #[error("{api} answer not understood: {reason}")]
    Shape { api: &'static str, reason: String },
}

pub type Result<T> = std::result::Result<T, Error>;
