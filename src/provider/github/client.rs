//! GitHub over HTTP, through `skipper-forge`. This module only translates
//! its error into [`CliError`], so the rest of skipper reads one error type.

use serde::Serialize;
use serde::de::DeserializeOwned;
use skipper_forge::github;

use crate::error::Result;

pub use github::{ApiResponse, rest_url};

/// GET `url` (see [`rest_url`]), conditional on `etag` when given.
pub async fn get(host: &str, url: &str, etag: Option<&str>) -> Result<ApiResponse> {
    Ok(github::get(host, url, etag).await?)
}

/// PUT `url` with a JSON body. Not retried.
pub async fn put<B: Serialize + Sync + ?Sized>(
    host: &str,
    url: &str,
    body: &B,
) -> Result<ApiResponse> {
    Ok(github::put(host, url, body).await?)
}

/// Run a GraphQL `query`.
pub async fn graphql<T: DeserializeOwned, V: Serialize + Sync + ?Sized>(
    host: &str,
    query: &str,
    variables: &V,
) -> Result<T> {
    Ok(github::graphql(host, query, variables).await?)
}
