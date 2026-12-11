use super::*;

fn engine(kind: EngineKind, url: &str) -> EngineConfig {
    EngineConfig {
        kind,
        url: url.into(),
    }
}

#[test]
fn default_is_bing_then_duckduckgo_and_is_not_written_back() {
    let names: Vec<_> = WebConfig::default()
        .engines
        .iter()
        .map(EngineConfig::name)
        .collect();
    assert_eq!(names, ["bing", "duckduckgo"]);
    let cfg: crate::config::Config = toml::from_str("").unwrap();
    assert!(cfg.web.is_default());
    assert!(!toml::to_string(&cfg).unwrap().contains("[web"));
}

#[test]
fn engines_parse_from_toml_in_order() {
    let toml_src = r#"
        [[web.engine]]
        kind = "openserp"
        url = "http://127.0.0.1:7000/mega/search"

        [[web.engine]]
        kind = "searxng"
        url = "http://127.0.0.1:8080/search"

        [[web.engine]]
        kind = "bing"
    "#;
    let cfg: crate::config::Config = toml::from_str(toml_src).unwrap();
    let names: Vec<_> = cfg.web.engines.iter().map(EngineConfig::name).collect();
    assert_eq!(names, ["openserp", "searxng", "bing"]);
    assert!(cfg.web.validate().is_ok());
    let back: crate::config::Config = toml::from_str(&toml::to_string(&cfg).unwrap()).unwrap();
    assert_eq!(back.web, cfg.web);
}

#[test]
fn unknown_kinds_and_fields_are_refused() {
    assert!(
        toml::from_str::<crate::config::Config>("[[web.engine]]\nkind = \"google\"\n").is_err()
    );
    let extra = "[[web.engine]]\nkind = \"bing\"\napi_key = \"x\"\n";
    assert!(toml::from_str::<crate::config::Config>(extra).is_err());
}

#[test]
fn validate_names_what_is_wrong() {
    let cases = [
        (vec![], "no search engine configured"),
        (
            vec![engine(EngineKind::Openserp, "")],
            "openserp needs a url",
        ),
        (vec![engine(EngineKind::Searxng, "")], "searxng needs a url"),
        (
            vec![engine(EngineKind::Openserp, "file:///etc/passwd")],
            "must be http(s)",
        ),
        (
            vec![engine(EngineKind::Bing, "not a url")],
            "must be http(s)",
        ),
    ];
    for (engines, want) in cases {
        let e = WebConfig { engines }.validate().unwrap_err();
        assert!(e.contains(want), "{e}");
    }
    assert!(
        WebConfig {
            engines: vec![engine(EngineKind::Bing, "")]
        }
        .validate()
        .is_ok()
    );
}

#[test]
fn request_urls() {
    let cases = [
        (
            engine(EngineKind::Bing, ""),
            "https://www.bing.com/search?q=a%20b",
        ),
        (
            engine(EngineKind::Duckduckgo, ""),
            "https://html.duckduckgo.com/html/?q=a%20b",
        ),
        (
            engine(EngineKind::Bing, "http://127.0.0.1:9/s"),
            "http://127.0.0.1:9/s?q=a%20b",
        ),
        (
            engine(EngineKind::Openserp, "http://127.0.0.1:7000/google/search"),
            "http://127.0.0.1:7000/google/search?text=a%20b&limit=7",
        ),
        (
            engine(EngineKind::Searxng, "http://127.0.0.1:8080/search?"),
            "http://127.0.0.1:8080/search?q=a%20b&format=json",
        ),
    ];
    for (e, want) in cases {
        assert_eq!(e.request_url("a%20b", 7), want);
    }
}

/// Shape from OpenSERP's README and OpenAPI spec (v2.1): ads are typed apart from organic.
const OPENSERP: &str = r#"{
  "query": {"text": "q", "engines_requested": ["google"]},
  "meta": {"took_ms": 10, "engines_failed": [], "version": "2.1"},
  "results": [
    {"rank": 1, "type": "ad", "engine": "google", "title": "Buy", "url": "https://ads.example/", "snippet": "ad"},
    {"rank": 1, "type": "organic", "engine": "google", "title": " MCP ", "url": "https://a.example/mcp",
     "domain": "a.example", "snippet": "An open standard"},
    {"rank": 2, "type": "organic", "engine": "bing", "title": "Two", "url": "https://b.example/"},
    {"rank": 3, "type": "organic", "title": "Script", "url": "javascript:alert(1)"}
  ]
}"#;

#[test]
fn openserp_results_keep_organic_http_links_only() {
    let r = engine(EngineKind::Openserp, "http://x/").parse(OPENSERP);
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!(
        (r[0].title.as_str(), r[0].url.as_str()),
        ("MCP", "https://a.example/mcp")
    );
    assert_eq!(r[0].snippet, "An open standard");
    assert_eq!(
        (r[1].url.as_str(), r[1].snippet.as_str()),
        ("https://b.example/", "")
    );
}

#[test]
fn searxng_results_use_content_as_snippet() {
    let body = r#"{"results": [{"title": "T", "url": "https://s.example/", "content": "C"}]}"#;
    let r = engine(EngineKind::Searxng, "http://x/").parse(body);
    assert_eq!(
        (r[0].url.as_str(), r[0].snippet.as_str()),
        ("https://s.example/", "C")
    );
}

#[test]
fn bad_json_is_no_results_not_a_panic() {
    for body in ["", "<html>", "{}", "{\"results\": 3}", "[1,2]"] {
        assert!(
            engine(EngineKind::Openserp, "http://x/")
                .parse(body)
                .is_empty(),
            "{body}"
        );
    }
}

#[test]
fn only_the_html_engines_see_challenges() {
    let page = "<form id=\"challenge-form\">";
    assert!(engine(EngineKind::Bing, "").challenged(page));
    assert!(!engine(EngineKind::Openserp, "http://x/").challenged(page));
}
