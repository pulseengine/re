use super::*;

fn parse(toml_src: &str) -> crate::config::Config {
    toml::from_str(toml_src).expect("config parses")
}

#[test]
fn providers_parse_with_defaults_and_flags() {
    let cfg = parse(
        "[[provider]]\nname = \"mistral\"\nurl = \"https://api.mistral.ai\"\n\
         model = \"m\"\ntoken_env = \"MISTRAL_API_KEY\"\ntop_k = false\n\n\
         [[provider]]\nname = \"local\"\nurl = \"http://127.0.0.1:1234\"\n",
    );
    assert_eq!(cfg.providers.len(), 2);
    let m = &cfg.providers[0];
    assert_eq!(m.chat_path, "/v1/chat/completions");
    assert_eq!(
        m.caps(),
        Caps {
            stream_usage: true,
            top_k: false,
            reasoning_effort: true
        }
    );
    assert!(m.tools);
    assert_eq!(cfg.providers[1].caps(), Caps::default());
    assert!(
        parse("").providers.is_empty(),
        "no providers: the old [server] path"
    );
}

#[test]
fn a_token_in_the_config_is_rejected() {
    let err = toml::from_str::<crate::config::Config>(
        "[[provider]]\nname = \"x\"\nurl = \"https://h\"\ntoken = \"sk-123\"\n",
    )
    .unwrap_err();
    assert!(err.to_string().contains("unknown field `token`"), "{err}");
}

#[test]
fn find_and_validate() {
    let cfg =
        parse("[[provider]]\nname = \"a\"\nurl = \"u\"\n[[provider]]\nname = \"b\"\nurl = \"u\"\n");
    assert_eq!(find(&cfg.providers, "b").unwrap().name, "b");
    let err = find(&cfg.providers, "c").unwrap_err().to_string();
    assert_eq!(err, "no provider named c (configured: a, b)");
    assert!(validate(&cfg.providers).is_ok());
    let dup = parse("[[provider]]\nname = \"a\"\n[[provider]]\nname = \"a\"\n");
    assert_eq!(
        validate(&dup.providers).unwrap_err().to_string(),
        "provider a is defined twice"
    );
    let unnamed = parse("[[provider]]\nurl = \"u\"\n");
    assert_eq!(
        validate(&unnamed.providers).unwrap_err().to_string(),
        "provider #1 has no name"
    );
}

#[test]
fn the_token_comes_from_the_named_variable_only() {
    let mut p = ProviderConfig {
        name: "p".into(),
        url: "http://127.0.0.1:1".into(),
        ..Default::default()
    };
    assert_eq!(p.token().unwrap(), "", "no token_env: no token");
    p.token_env = "RE_TEST_UNSET_TOKEN_17".into();
    let err = p.token().unwrap_err().to_string();
    assert_eq!(err, "provider p: $RE_TEST_UNSET_TOKEN_17 is not set");
    assert!(p.client(None).is_err(), "a missing token stops the client");
    p.token_env = "PATH".into(); // set in every test environment
    assert_eq!(p.token().unwrap(), std::env::var("PATH").unwrap().trim());
    p.url.clear();
    let err = p.client(None).err().expect("no url is an error");
    assert_eq!(err.to_string(), "provider p: no url");
}
