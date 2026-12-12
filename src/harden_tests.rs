/// The helper runs in its own process (the test binary run again): it plants a token in its
/// environment, turns non-dumpable, and lets a child shell try to read its environ and mem.
#[cfg(target_os = "linux")]
#[test]
fn a_child_shell_cannot_read_a_non_dumpable_parents_environment() {
    let exe = std::env::current_exe().unwrap();
    let out = std::process::Command::new(exe)
        .args([
            "--exact",
            "harden::tests::helper_tries_to_read_its_parent",
            "--ignored",
        ])
        .args(["--nocapture", "--test-threads=1"])
        .env("RE_HARDEN_HELPER", "1")
        .env("RE_API_TOKEN", "planted-token-0451")
        .output()
        .unwrap();
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}");
    assert!(text.contains("1 passed"), "the helper did not run: {text}");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "run by a_child_shell_cannot_read_a_non_dumpable_parents_environment"]
fn helper_tries_to_read_its_parent() {
    if std::env::var_os("RE_HARDEN_HELPER").is_none() {
        return;
    }
    let read = |what: &str| {
        let script = format!("cat /proc/$PPID/{what} | tr '\\0' '\\n'");
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // The control: dumpable, the child reads the planted token.
    assert!(read("environ").contains("planted-token-0451"), "control");
    assert!(super::not_dumpable());
    let environ = read("environ");
    assert!(!environ.contains("planted-token-0451"), "{environ}");
    let mem = std::process::Command::new("/bin/sh")
        .args(["-c", "head -c 1 /proc/$PPID/mem"])
        .status()
        .unwrap();
    assert!(!mem.success(), "mem was readable");
}

#[cfg(not(target_os = "linux"))]
#[test]
fn elsewhere_it_reports_that_it_did_nothing() {
    assert!(!super::not_dumpable());
}
