//! Search engines for `web_fetch` queries, configurable and tried in order.
//!
//! ```toml
//! [[web.engine]]          # no [web] section: Bing, then DuckDuckGo (the built-in default)
//! kind = "openserp"       # self-hosted, https://github.com/karust/openserp
//! url = "http://127.0.0.1:7000/mega/search"
//!
//! [[web.engine]]
//! kind = "bing"           # keyless HTML page; `url` overrides https://www.bing.com/search
//! ```
//!
//! `bing` and `duckduckgo` scrape the engines' HTML result pages; `openserp` and `searxng`
//! read the JSON of a search service the user runs. The first engine that answers with
//! results wins; one that fails or answers with a bot challenge passes to the next.

use serde_json::Value;

use super::websearch::{WebResult, parse_bing_results, parse_ddg_results};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    Bing,
    Duckduckgo,
    /// OpenSERP JSON: `GET {url}?text=Q&limit=N` (`url` like `http://host:7000/google/search`).
    Openserp,
    /// SearXNG JSON: `GET {url}?q=Q&format=json` (`url` like `http://host:8080/search`).
    Searxng,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EngineConfig {
    pub kind: EngineKind,
    /// Endpoint; required for `openserp` and `searxng`, optional for the built-in engines.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
}

/// `[web]`: the search engines, in the order they are tried.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebConfig {
    #[serde(rename = "engine")]
    pub engines: Vec<EngineConfig>,
}

impl Default for WebConfig {
    /// Bing, then DuckDuckGo: what `web_fetch` has always done.
    fn default() -> Self {
        let builtin = |kind| EngineConfig {
            kind,
            url: String::new(),
        };
        Self {
            engines: vec![builtin(EngineKind::Bing), builtin(EngineKind::Duckduckgo)],
        }
    }
}

impl WebConfig {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// At least one engine; the services need a URL; every URL is http(s).
    pub fn validate(&self) -> Result<(), String> {
        if self.engines.is_empty() {
            return Err("[web]: no search engine configured".into());
        }
        for e in &self.engines {
            let needs_url = matches!(e.kind, EngineKind::Openserp | EngineKind::Searxng);
            if needs_url && e.url.is_empty() {
                return Err(format!("[web]: engine {} needs a url", e.name()));
            }
            let parsed = (!e.url.is_empty()).then(|| reqwest::Url::parse(&e.url));
            if let Some(p) = parsed {
                let ok = p
                    .as_ref()
                    .is_ok_and(|u| matches!(u.scheme(), "http" | "https"));
                if !ok {
                    return Err(format!(
                        "[web]: engine {} url must be http(s): {}",
                        e.name(),
                        e.url
                    ));
                }
            }
        }
        Ok(())
    }
}

impl EngineConfig {
    pub fn name(&self) -> &'static str {
        match self.kind {
            EngineKind::Bing => "bing",
            EngineKind::Duckduckgo => "duckduckgo",
            EngineKind::Openserp => "openserp",
            EngineKind::Searxng => "searxng",
        }
    }

    fn base(&self, default: &str) -> String {
        let url = if self.url.is_empty() {
            default
        } else {
            &self.url
        };
        url.trim_end_matches('?').to_string()
    }

    /// The request for `q` (already percent-encoded) asking for up to `limit` results.
    pub fn request_url(&self, q: &str, limit: usize) -> String {
        match self.kind {
            EngineKind::Bing => format!("{}?q={q}", self.base("https://www.bing.com/search")),
            EngineKind::Duckduckgo => {
                format!("{}?q={q}", self.base("https://html.duckduckgo.com/html/"))
            }
            EngineKind::Openserp => format!("{}?text={q}&limit={limit}", self.base("")),
            EngineKind::Searxng => format!("{}?q={q}&format=json", self.base("")),
        }
    }

    pub(super) fn parse(&self, body: &str) -> Vec<WebResult> {
        match self.kind {
            EngineKind::Bing => parse_bing_results(body),
            EngineKind::Duckduckgo => parse_ddg_results(body),
            EngineKind::Openserp => parse_json(body, "snippet", true),
            EngineKind::Searxng => parse_json(body, "content", false),
        }
    }

    /// A bot challenge instead of results: counts as blocked, not as "no results".
    pub(super) fn challenged(&self, body: &str) -> bool {
        matches!(self.kind, EngineKind::Bing | EngineKind::Duckduckgo)
            && (body.contains("challenge-form") || body.contains("anomaly.js"))
    }
}

/// `{"results": [{"title", "url", <snippet_key>, "type"?}]}`. With `organic_only`, results
/// typed as anything but organic (OpenSERP types ads separately) are left out.
fn parse_json(body: &str, snippet_key: &str, organic_only: bool) -> Vec<WebResult> {
    let Ok(v) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let field = |r: &Value, k: &str| {
        r.get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    };
    v.get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| {
            !organic_only
                || r.get("type")
                    .and_then(Value::as_str)
                    .is_none_or(|t| t == "organic")
        })
        .map(|r| WebResult {
            title: field(r, "title"),
            url: field(r, "url"),
            snippet: field(r, snippet_key),
        })
        .filter(|r| r.url.starts_with("http://") || r.url.starts_with("https://"))
        .collect()
}

#[cfg(test)]
#[path = "engines_tests.rs"]
mod tests;
