//! Cargo sparse index lookups.

use std::time::Duration;

use semver::Version;
use serde::Deserialize;
use thiserror::Error;

use crate::rust::RustError;

/// Default crates.io registry URL.
pub const DEFAULT_URL: &str = "https://crates.io";

/// Error returned when querying a Cargo sparse index.
#[derive(Debug, Error)]
pub enum RegistryError {
    /// Registry returned an unexpected HTTP status.
    #[error("unexpected HTTP status {0}")]
    HttpStatus(u16),
    /// HTTP request or response body read failed.
    #[error(transparent)]
    Http(Box<ureq::Error>),
    /// Sparse index entry was not valid JSON.
    #[error("invalid sparse index JSON: {0}")]
    InvalidJson(#[source] serde_json::Error),
}

/// Resolve the sparse index base URL (with trailing slash) for a
/// registry URL.
///
/// # Examples
///
/// ```
/// use sendoff::rust::registry;
///
/// assert_eq!(
///     registry::sparse_index_base_url("https://crates.io"),
///     "https://index.crates.io/",
/// );
/// assert_eq!(
///     registry::sparse_index_base_url("https://staging.crates.io/"),
///     "https://index.staging.crates.io/",
/// );
/// ```
pub fn sparse_index_base_url(registry_url: &str) -> String {
    let trimmed = registry_url.trim().trim_end_matches('/');
    let without_sparse = trimmed.strip_prefix("sparse+").unwrap_or(trimmed);
    match without_sparse {
        "https://crates.io" => String::from("https://index.crates.io/"),
        "https://staging.crates.io" => String::from("https://index.staging.crates.io/"),
        other => format!("{other}/"),
    }
}

/// Return the Cargo sparse index relative path for crate `name`.
///
/// # Examples
///
/// ```
/// use sendoff::rust::registry;
///
/// assert_eq!(registry::sparse_index_crate_path("a"), "1/a");
/// assert_eq!(registry::sparse_index_crate_path("ab"), "2/ab");
/// assert_eq!(registry::sparse_index_crate_path("abc"), "3/a/abc");
/// assert_eq!(registry::sparse_index_crate_path("SendOff"), "se/nd/sendoff");
/// ```
pub fn sparse_index_crate_path(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    let chars: Vec<char> = lower.chars().collect();
    match chars.len() {
        0 => String::new(),
        1 => format!("1/{lower}"),
        2 => format!("2/{lower}"),
        3 => format!("3/{}/{}", chars[0], lower),
        _ => {
            let first_two: String = chars[..2].iter().collect();
            let next_two: String = chars[2..4].iter().collect();
            format!("{first_two}/{next_two}/{lower}")
        }
    }
}

#[derive(Debug, Deserialize)]
struct SparseIndexEntry {
    vers: String,
}

fn is_loopback_url(url: &str) -> bool {
    url.starts_with("http://127.0.0.1")
        || url.starts_with("http://localhost")
        || url.starts_with("http://[::1]")
}

/// Check whether `name` at `version` already exists in the Cargo
/// sparse index for `registry_url`.
///
/// Fails closed on HTTP errors other than 404, transport failures, or
/// malformed index entries.
pub fn version_exists(
    registry_url: &str,
    name: &str,
    version: &Version,
) -> Result<bool, RustError> {
    let base = sparse_index_base_url(registry_url);
    let path = sparse_index_crate_path(name);
    let url = format!("{base}{path}");

    let mut builder = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(30)));
    if is_loopback_url(&url) {
        builder = builder.proxy(None);
    }
    let agent: ureq::Agent = builder.build().into();

    let mut response = agent
        .get(&url)
        .header(
            "User-Agent",
            &format!("sendoff/{}", env!("CARGO_PKG_VERSION")),
        )
        .call()
        .map_err(|err| RustError::Registry {
            url: url.clone(),
            source: RegistryError::Http(Box::new(err)),
        })?;

    let status = response.status().as_u16();
    if status == 404 {
        return Ok(false);
    }
    if status != 200 {
        return Err(RustError::Registry {
            url,
            source: RegistryError::HttpStatus(status),
        });
    }

    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|err| RustError::Registry {
            url: url.clone(),
            source: RegistryError::Http(Box::new(err)),
        })?;

    let target = version.to_string();
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: SparseIndexEntry =
            serde_json::from_str(trimmed).map_err(|err| RustError::Registry {
                url: url.clone(),
                source: RegistryError::InvalidJson(err),
            })?;
        if entry.vers == target {
            return Ok(true);
        }
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    fn spawn_single_response_server(status_line: &str, body: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind tcp listener");
        let addr = listener.local_addr().expect("local addr");
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0_u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn queries_sparse_index_stub_and_fails_closed_on_errors() -> Result<(), RustError> {
        let base_404 = spawn_single_response_server("404 Not Found", "");
        assert!(!version_exists(
            &base_404,
            "sendoff",
            &Version::new(0, 1, 0)
        )?);

        let ndjson = textwrap::dedent(
            r#"
            {"name":"sendoff","vers":"0.0.1"}
            {"name":"sendoff","vers":"0.1.0"}
            "#,
        );
        let base_hit = spawn_single_response_server("200 OK", &ndjson);
        assert!(version_exists(
            &base_hit,
            "sendoff",
            &Version::new(0, 1, 0)
        )?);

        let base_miss = spawn_single_response_server("200 OK", &ndjson);
        assert!(!version_exists(
            &base_miss,
            "sendoff",
            &Version::new(0, 2, 0),
        )?);

        let base_500 = spawn_single_response_server("500 Internal Server Error", "oops");
        assert!(matches!(
            version_exists(&base_500, "sendoff", &Version::new(0, 1, 0)),
            Err(RustError::Registry {
                source: RegistryError::HttpStatus(500),
                ..
            })
        ));
        Ok(())
    }
}
