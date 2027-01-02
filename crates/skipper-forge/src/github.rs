//! GitHub over HTTP: REST and GraphQL through rama.
//!
//! Authenticated with the token `gh auth token` hands out (it honours
//! `GH_TOKEN`). Tokens live in memory only, one per host, and are fetched
//! again after a 401.

use std::collections::HashMap;
use std::fmt::{self, Display, Write as _};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use rama::bytes::Bytes;
use rama::http::body::util::BodyExt as _;
use rama::http::header::{ACCEPT, AUTHORIZATION, IF_NONE_MATCH, USER_AGENT};
use rama::http::service::client::HttpClientExt;
use rama::http::{HeaderName, HeaderValue};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

const API: &str = "github";

const TIMEOUT: Duration = Duration::from_secs(20);
const GH_TIMEOUT: Duration = Duration::from_secs(10);

/// `Authorization` values by host, built once from `gh auth token`.
static TOKENS: LazyLock<Mutex<HashMap<String, HeaderValue>>> = LazyLock::new(Mutex::default);

/// A REST or GraphQL response. 304 means the `ETag` still matches: nothing
/// changed, and GitHub did not count the request against the rate limit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiResponse {
    pub status: u16,
    pub etag: Option<String>,
    /// As received; decoded straight from the bytes, never copied into a `String`.
    pub body: Bytes,
    pub rate_remaining: Option<u64>,
    /// Epoch seconds when the rate window resets.
    pub rate_reset: Option<u64>,
    pub retry_after: Option<u64>,
}

impl ApiResponse {
    pub fn json<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_slice(&self.body).map_err(|source| Error::Json { api: API, source })
    }

    /// The body as `T` on 200, else an error carrying GitHub's reason.
    pub fn ok_json<T: DeserializeOwned>(&self, what: impl Display) -> Result<T> {
        match self.status {
            200 | 201 => self.json(),
            _ => Err(self.error(what)),
        }
    }

    pub fn error(&self, what: impl Display) -> Error {
        #[derive(Deserialize)]
        struct Message {
            message: String,
        }
        let reason = serde_json::from_slice::<Message>(&self.body).map(|m| m.message);
        match (self.status, reason) {
            (401, _) => Error::AuthRequired,
            (status, reason) => {
                let message = match reason {
                    Ok(reason) => format!("{what}: {reason}"),
                    Err(_) => format!("{what}: HTTP {status}"),
                };
                Error::Status { api: API, status, message }
            }
        }
    }
}

/// The REST URL of `path` (`repos/o/r/...`, no leading slash) on `host`.
///
/// api.github.com, or `/api/v3` on a GitHub Enterprise host. Written in one
/// buffer, so callers hand over the path as `format_args!` instead of a
/// `String` of their own.
pub fn rest_url(host: &str, path: impl Display) -> String {
    // Leave room for a repository path and pagination parameters.
    let mut url = String::with_capacity(96);
    if host == "github.com" {
        url.push_str("https://api.github.com/");
    } else {
        url.push_str("https://");
        url.push_str(host);
        url.push_str("/api/v3/");
    }
    write!(url, "{path}").expect("writing to a String cannot fail");
    url
}

fn graphql_url(host: &str) -> std::borrow::Cow<'static, str> {
    if host == "github.com" {
        "https://api.github.com/graphql".into()
    } else {
        format!("https://{host}/api/graphql").into()
    }
}

/// `gh auth token` for `host`: its stdout, trimmed.
async fn gh_token(host: &str) -> Result<String> {
    let child = tokio::process::Command::new("gh")
        .args(["auth", "token", "--hostname", host])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Error::GhNotInstalled,
            _ => Error::GhIo(e),
        })?;
    let output = tokio::time::timeout(GH_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| Error::GhTimeout(GH_TIMEOUT))?
        .map_err(Error::GhIo)?;
    if !output.status.success() {
        return Err(Error::AuthRequired);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// `Authorization` for `host` from `gh auth token`, once per host and process.
async fn token(host: &str) -> Result<HeaderValue> {
    if let Some(token) = TOKENS.lock().expect("token cache lock").get(host) {
        return Ok(token.clone());
    }
    let token = gh_token(host).await?;
    if token.is_empty() {
        return Err(Error::AuthRequired);
    }
    let mut value = HeaderValue::try_from(format!("Bearer {token}"))
        .map_err(|e| Error::BadToken(e.to_string()))?;
    value.set_sensitive(true);
    TOKENS.lock().expect("token cache lock").insert(host.to_owned(), value.clone());
    Ok(value)
}

fn forget_token(host: &str) {
    TOKENS.lock().expect("token cache lock").remove(host);
}

enum Method {
    Get,
    Post,
    Put,
}

fn transport(e: impl Display) -> Error {
    Error::Transport { api: API, reason: e.to_string() }
}

/// One request. Any HTTP status comes back as `Ok`; only a failure to get a
/// response is an `Err`. A 401 drops the cached token and tries once more, in
/// case it was revoked or rotated since.
async fn send<B: Serialize + Sync + ?Sized>(
    host: &str,
    method: &Method,
    url: &str,
    etag: Option<&str>,
    body: Option<&B>,
) -> Result<ApiResponse> {
    let response = send_once(host, method, url, etag, body).await?;
    if response.status != 401 {
        return Ok(response);
    }
    forget_token(host);
    send_once(host, method, url, etag, body).await
}

async fn send_once<B: Serialize + Sync + ?Sized>(
    host: &str,
    method: &Method,
    url: &str,
    etag: Option<&str>,
    body: Option<&B>,
) -> Result<ApiResponse> {
    let token = token(host).await?;
    let client = crate::http_client();
    let mut request = match method {
        Method::Get => client.get(url),
        Method::Post => client.post(url),
        Method::Put => client.put(url),
    }
    .header(AUTHORIZATION, token)
    .header(ACCEPT, HeaderValue::from_static("application/vnd.github+json"))
    .header(HeaderName::from_static("x-github-api-version"), HeaderValue::from_static("2022-11-28"))
    .header(
        USER_AGENT,
        HeaderValue::from_static(concat!("skipper-forge/", env!("CARGO_PKG_VERSION"))),
    );
    if let Some(etag) = etag {
        request = request.header(IF_NONE_MATCH, etag);
    }
    if let Some(body) = body {
        request = request.json(body);
    }

    let response = Box::pin(request.send_with_timeout(TIMEOUT)).await.map_err(transport)?;

    let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok());
    let number = |name: &str| header(name).and_then(|v| v.parse().ok());
    let status = response.status().as_u16();
    let etag = header("etag").map(str::to_owned);
    let (rate_remaining, rate_reset, retry_after) =
        (number("x-ratelimit-remaining"), number("x-ratelimit-reset"), number("retry-after"));
    let body = response.into_body().collect().await.map_err(transport)?.to_bytes();
    Ok(ApiResponse { status, etag, body, rate_remaining, rate_reset, retry_after })
}

/// GET `url` (see [`rest_url`]), conditional on `etag` when given.
pub async fn get(host: &str, url: &str, etag: Option<&str>) -> Result<ApiResponse> {
    send::<()>(host, &Method::Get, url, etag, None).await
}

/// PUT `url` with a JSON body. Not retried: a write is not repeated on a
/// guess that it did not land.
pub async fn put<B: Serialize + Sync + ?Sized>(
    host: &str,
    url: &str,
    body: &B,
) -> Result<ApiResponse> {
    send(host, &Method::Put, url, None, Some(body)).await
}

/// Run a GraphQL `query`; GraphQL reports its failures in `errors` with a 200.
/// `variables` is serialized straight into the request body.
pub async fn graphql<T: DeserializeOwned, V: Serialize + Sync + ?Sized>(
    host: &str,
    query: &str,
    variables: &V,
) -> Result<T> {
    #[derive(Serialize)]
    struct Request<'a, V: ?Sized> {
        query: &'a str,
        variables: &'a V,
    }
    #[derive(Deserialize)]
    struct Envelope<T> {
        data: Option<T>,
        #[serde(default)]
        errors: Vec<GraphqlError>,
    }
    #[derive(Deserialize)]
    struct GraphqlError {
        message: String,
    }

    let body = Request { query, variables };
    let response = send(host, &Method::Post, &graphql_url(host), None, Some(&body)).await?;
    if response.status != 200 {
        return Err(response.error("graphql"));
    }
    let envelope: Envelope<T> = response.json()?;
    if !envelope.errors.is_empty() {
        let messages = fmt::from_fn(|f| {
            for (i, e) in envelope.errors.iter().enumerate() {
                if i > 0 {
                    f.write_str("; ")?;
                }
                f.write_str(&e.message)?;
            }
            Ok(())
        });
        return Err(Error::Status { api: API, status: 200, message: messages.to_string() });
    }
    envelope
        .data
        .ok_or_else(|| Error::Shape { api: API, reason: "graphql answered without data".into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(status: u16, body: &str) -> ApiResponse {
        ApiResponse { status, body: Bytes::from(body.to_owned()), ..ApiResponse::default() }
    }

    #[test]
    fn rest_url_targets_api_host_or_enterprise_prefix() {
        assert_eq!(rest_url("github.com", "user"), "https://api.github.com/user");
        assert_eq!(rest_url("ghe.example", "user"), "https://ghe.example/api/v3/user");
        let number = 345;
        let path = format_args!("repos/seuros/skipper/pulls/{number}/commits?per_page=100");
        assert_eq!(
            rest_url("ghe.example", path),
            "https://ghe.example/api/v3/repos/seuros/skipper/pulls/345/commits?per_page=100"
        );
    }

    #[test]
    fn error_carries_the_forge_reason_and_401_means_auth() {
        let e = response(422, r#"{"message":"Validation Failed"}"#).error("PUT x");
        assert!(
            matches!(e, Error::Status { status: 422, ref message, .. } if message == "PUT x: Validation Failed")
        );
        assert!(matches!(response(401, "{}").error("x"), Error::AuthRequired));
        let e = response(502, "<html>").error("GET y");
        assert!(
            matches!(e, Error::Status { status: 502, ref message, .. } if message == "GET y: HTTP 502")
        );
    }
}
