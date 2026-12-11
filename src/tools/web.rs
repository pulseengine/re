//! HTTP for `web_fetch`, in process: search engine pages and single-page fetches.
//!
//! No subprocess: the request is reqwest/rustls, so a missing or replaced `curl` on PATH cannot
//! change what runs, and a sandbox profile has no `curl` to allow. Limits per request: a browser
//! user agent, `WEB_FETCH_TIMEOUT_SECS` for the whole transfer, and `MAX_BODY_BYTES`.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;

use super::websearch::is_public_ip;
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

/// Which addresses a page fetch may connect to (`is_public_ip` outside tests).
pub(super) type AddressRule = fn(&IpAddr) -> bool;

/// DNS for page fetches: every address a name resolves to must pass the rule, or the
/// connection fails. reqwest asks this resolver for the very name it connects to, so the
/// check and the connection cannot disagree about the host, whatever the URL's spelling.
struct CheckedResolver {
    rule: AddressRule,
}

impl reqwest::dns::Resolve for CheckedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let (rule, host) = (self.rule, name.as_str().to_string());
        Box::pin(async move {
            let addrs = checked_addrs(&host, rule).await?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// Resolve `host`; every address must pass `rule`.
async fn checked_addrs(host: &str, rule: AddressRule) -> Result<Vec<SocketAddr>, String> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|e| format!("cannot resolve {host}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("cannot resolve {host}"));
    }
    match addrs.iter().find(|a| !rule(&a.ip())) {
        Some(bad) => Err(format!(
            "refusing to fetch {host}: resolves to non-public address {}",
            bad.ip()
        )),
        None => Ok(addrs),
    }
}

/// One GET without following redirects. With `rule`, every resolved address is checked by
/// `CheckedResolver` before the connection is made.
async fn get_once(
    url: &str,
    rule: Option<AddressRule>,
) -> Result<(Response, Option<String>), String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(WEB_FETCH_UA)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(WEB_FETCH_TIMEOUT_SECS));
    if let Some(rule) = rule {
        builder = builder.dns_resolver(Arc::new(CheckedResolver { rule }));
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
        // The cause (a refused address, a DNS error) sits in the source chain.
        let mut msg = format!("request failed: {e}");
        let mut source = std::error::Error::source(e);
        while let Some(s) = source {
            msg.push_str(&format!(": {s}"));
            source = s.source();
        }
        msg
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

/// Fetch a page the model named. Every hop must be http(s) without credentials, and every
/// address it connects to must be public; a non-2xx answer is an error.
pub(super) async fn fetch_page(start: &str) -> Result<Response, String> {
    fetch_page_checked(start, is_public_ip).await
}

/// `fetch_page` with the address rule as a parameter, so tests can reach a loopback server.
pub(super) async fn fetch_page_checked(start: &str, rule: AddressRule) -> Result<Response, String> {
    let mut url = start.to_string();
    for _ in 0..=MAX_HOPS {
        check_target(&url, rule).await?;
        let (resp, location) = get_once(&url, Some(rule)).await?;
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

/// Checked before connecting, on the URL as reqwest parses it: the scheme, no credentials,
/// and the host against the rule: an IP literal directly (no resolver sees it), a name by
/// resolving it here. The name check matters when a proxy is configured (`HTTPS_PROXY`, as
/// zwinger's egress proxy is): the proxy resolves the name and `CheckedResolver` never runs.
/// Without a proxy the resolver checks the connection's own resolution as well.
async fn check_target(url: &str, rule: AddressRule) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("invalid URL {url}: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("only http:// and https:// URLs are supported".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("invalid URL (userinfo not allowed)".into());
    }
    let host = parsed.host_str().ok_or("invalid URL (empty host)")?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<IpAddr>() {
        Ok(ip) if !rule(&ip) => Err(format!("refusing to fetch {host}: non-public address {ip}")),
        Ok(_) => Ok(()),
        Err(_) => checked_addrs(bare, rule).await.map(|_| ()),
    }
}

#[cfg(test)]
#[path = "web_tests.rs"]
mod tests;
