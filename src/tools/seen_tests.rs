use super::*;

#[test]
fn urls_in_a_prompt_are_allowed_and_nothing_else() {
    let seen = SeenUrls::from_text(
        "Summarize https://docs.example/guide, then compare (see http://b.example/x?y=1). \
         Not this: ftp://c.example/ nor <https://d.example/in-brackets>.",
    );
    assert!(seen.allows("https://docs.example/guide"));
    assert!(seen.allows("http://b.example/x?y=1"));
    assert!(seen.allows("https://d.example/in-brackets"));
    assert!(!seen.allows("ftp://c.example/"));
    assert!(!seen.allows("https://docs.example/guide?leak=secret"));
    assert!(!seen.allows("https://attacker.example/"));
}

#[test]
fn spelling_and_fragments_do_not_matter_but_paths_and_queries_do() {
    let seen = SeenUrls::from_text("read HTTPS://Docs.Example:443/Guide#intro");
    assert!(seen.allows("https://docs.example/Guide"));
    assert!(seen.allows("https://docs.example/Guide#other"));
    assert!(!seen.allows("https://docs.example/guide")); // paths are case-sensitive
    assert!(!seen.allows("https://docs.example/Guide?x=1"));
}

#[test]
fn search_results_add_urls() {
    let seen = SeenUrls::from_text("no links here");
    assert!(!seen.allows("https://r.example/page"));
    seen.add("https://r.example/page");
    assert!(seen.allows("https://r.example/page"));
    seen.add("javascript:alert(1)");
    assert!(!seen.allows("javascript:alert(1)"));
}

#[test]
fn garbage_never_matches() {
    let seen = SeenUrls::from_text("http:// https://");
    for u in ["", "http://", "https://", "not a url"] {
        assert!(!seen.allows(u), "{u}");
    }
}
