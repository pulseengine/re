//! HTTP for `web_fetch`, in process: search engine pages and single-page fetches.
//!
//! No subprocess: the request is reqwest/rustls, so a missing or replaced `curl` on PATH cannot
//! change what runs, and a sandbox profile has no `curl` to allow. Limits per request: a browser
//! user agent, `WEB_FETCH_TIMEOUT_SECS` for the whole transfer, and `MAX_BODY_BYTES`.

use std::net::SocketAddr;
use std::time::Duration;

use futures_util::StreamExt;

use super::websearch::{is_public_ip, split_http_url};
use super::{WEB_FETCH_TIMEOUT_SECS, WEB_FETCH_UA};

/// Most bytes read from one response; the transfer stops there (curl used `--max-filesize`).
pub(super) const MAX_BODY_BYTES: usize = 5_000_000;
/// Most redirects followed, for search engines and page fetches alike.
const MAX_HOPS: usize = 5;

pub(super) struct Response {
    /// The URL that answered (after redirects).
    pub url: String,
    pub status: u16,
    pub content_type: String,
    pub body: String,
}

/// One GET without following redirects. `pin` makes the host resolve to that address only, so
/// DNS cannot change between the address check and the connection.
async fn get_once(
    url: &str,
    pin: Option<(&str, SocketAddr)>,
) -> Result<(Response, Option<String>), String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(WEB_FETCH_UA)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(WEB_FETCH_TIMEOUT_SECS));
    if let Some((host, addr)) = pin {
        builder = builder.resolve(host, addr);
    }
    let client = builder.build().map_err(|e| format!("http client: {e}"))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| request_error(&e))?;
    let status = resp.status().as_u16();
    let header = |name: reqwest::header::HeaderName| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    let location = header(reqwest::header::LOCATION);
    let content_type = header(reqwest::header::CONTENT_TYPE).unwrap_or_default();
    let mut body = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| request_error(&e))?;
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            return Err(format!("response larger than {MAX_BODY_BYTES} bytes"));
        }
        body.extend_from_slice(&chunk);
    }
    let body = String::from_utf8_lossy(&body).into_owned();
    Ok((
        Response {
            url: url.to_string(),
            status,
            content_type,
            body,
        },
        location,
    ))
}

fn request_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        format!("timed out after {WEB_FETCH_TIMEOUT_SECS}s")
    } else {
        format!("request failed: {e}")
    }
}

/// The absolute target of a redirect: `Location` may be relative to the URL that sent it.
fn redirect_target(from: &str, location: &str) -> Result<String, String> {
    let base = reqwest::Url::parse(from).map_err(|e| format!("bad URL {from}: {e}"))?;
    base.join(location)
        .map(String::from)
        .map_err(|e| format!("bad redirect {location}: {e}"))
}

/// GET a search engine page: redirects followed (DuckDuckGo answers 302), status not judged here.
/// The engine URLs come from code or config, so no address check is made on them.
pub(super) async fn get_engine(url: &str) -> Result<Response, String> {
    let mut url = url.to_string();
    for _ in 0..=MAX_HOPS {
        let (resp, location) = get_once(&url, None).await?;
        match location.filter(|_| (300..400).contains(&resp.status)) {
            Some(loc) => url = redirect_target(&url, &loc)?,
            None => return Ok(resp),
        }
    }
    Err(format!("too many redirects (max {MAX_HOPS})"))
}

/// Fetch a page the model named. Every hop must be http(s), resolve to public addresses only,
/// and is pinned to the address that was checked; a non-2xx answer is an error.
pub(super) async fn fetch_page(start: &str) -> Result<Response, String> {
    fetch_page_checked(start, is_public_ip).await
}

/// `fetch_page` with the address rule as a parameter, so tests can reach a loopback server.
pub(super) async fn fetch_page_checked(
    start: &str,
    allowed: impl Fn(&std::net::IpAddr) -> bool,
) -> Result<Response, String> {
    let mut url = start.to_string();
    for _ in 0..=MAX_HOPS {
        let (host, port) = split_http_url(&url)?;
        let addrs: Vec<std::net::IpAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| format!("cannot resolve {host}: {e}"))?
            .map(|a| a.ip())
            .collect();
        let first = *addrs.first().ok_or(format!("cannot resolve {host}"))?;
        if let Some(bad) = addrs.iter().find(|ip| !allowed(ip)) {
            return Err(format!(
                "refusing to fetch {host}: resolves to non-public address {bad}"
            ));
        }
        let pin_host = host.trim_start_matches('[').trim_end_matches(']');
        let (resp, location) =
            get_once(&url, Some((pin_host, SocketAddr::new(first, port)))).await?;
        if let Some(loc) = location.filter(|_| (300..400).contains(&resp.status)) {
            url = redirect_target(&url, &loc)?;
            continue;
        }
        if !(200..=299).contains(&resp.status) {
            return Err(format!("HTTP {} fetching {url}", resp.status));
        }
        return Ok(resp);
    }
    Err(format!("too many redirects (max {MAX_HOPS})"))
}

#[cfg(test)]
#[path = "web_tests.rs"]
mod tests;
