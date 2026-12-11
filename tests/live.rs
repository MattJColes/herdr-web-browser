//! Drives a real headless Chromium. Needs Chrome/Chromium installed:
//! `cargo test -- --ignored`
use std::process::Command;

fn hb(state: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_herdr-web-browser"))
        .args(args)
        .env("HERDR_PLUGIN_STATE_DIR", state)
        .env("HERDR_PLUGIN_ROOT", env!("CARGO_MANIFEST_DIR"))
        .env_remove("HERDR_PANE_ID")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
#[ignore]
fn snapshot_type_click_round_trip() {
    let state = std::env::temp_dir().join(format!("hb-live-{}", std::process::id()));
    hb(&state, &["start", "--headless"]);
    let page = r#"data:text/html,<input placeholder=Name><button onclick="document.title='hi '+document.querySelector('input').value">Go</button>"#;
    hb(&state, &["open", page]);
    let snap = hb(&state, &["snapshot"]);
    assert!(snap.contains(r#"[1] textbox "Name""#) && snap.contains(r#"[2] button "Go""#), "{snap}");
    hb(&state, &["type", "1", "ada"]);
    hb(&state, &["click", "2"]);
    let title = hb(&state, &["eval", "document.title"]);
    hb(&state, &["stop"]);
    let _ = std::fs::remove_dir_all(&state);
    assert_eq!(title.trim(), "hi ada");
}

#[test]
#[ignore]
fn pages_do_not_see_webdriver() {
    let state = std::env::temp_dir().join(format!("hb-live-webdriver-{}", std::process::id()));
    hb(&state, &["start", "--headless"]);
    hb(&state, &["open", "data:text/html,hi"]);
    let webdriver = hb(&state, &["eval", "navigator.webdriver"]);
    hb(&state, &["stop"]);
    let _ = std::fs::remove_dir_all(&state);
    assert_eq!(webdriver.trim(), "false");
}

#[test]
#[ignore]
fn console_reports_why_the_extension_did_not_load() {
    let state = std::env::temp_dir().join(format!("hb-live-ext-{}", std::process::id()));
    // A plugin root with no extension/ dir, so loadUnpacked fails for a reason install-browser can't fix.
    let root = state.join("empty-root");
    std::fs::create_dir_all(&root).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_herdr-web-browser"))
            .args(args)
            .env("HERDR_PLUGIN_STATE_DIR", &state)
            .env("HERDR_PLUGIN_ROOT", &root)
            .env_remove("HERDR_PANE_ID")
            .output()
            .unwrap()
    };
    run(&["start", "--headless"]);
    run(&["open", "data:text/html,hi"]);
    let out = run(&["console"]);
    run(&["stop"]);
    let _ = std::fs::remove_dir_all(&state);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("recorder extension isn't loaded") && !err.contains("install-browser"), "{err}");
}

/// Runs a command that must fail, outside any herdr pane; returns its stderr.
fn hb_fails(state: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_herdr-web-browser"))
        .args(args)
        .env("HERDR_PLUGIN_STATE_DIR", state)
        .env("HERDR_PLUGIN_ROOT", env!("CARGO_MANIFEST_DIR"))
        .env_remove("HERDR_PANE_ID")
        .env_remove("HC_TERMINAL_ID")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{args:?} should fail");
    String::from_utf8(out.stderr).unwrap()
}

#[test]
#[ignore]
fn close_takes_one_tab_by_owner_or_number() {
    let state = std::env::temp_dir().join(format!("hb-live-close-{}", std::process::id()));
    hb(&state, &["start", "--headless"]);
    hb(&state, &["--owner", "myapp:a", "open", "data:text/html,<title>A</title>a"]);
    hb(&state, &["--owner", "myapp:b", "open", "data:text/html,<title>B</title>b"]);
    let closed = hb(&state, &["--owner", "myapp:a", "close"]);
    let tabs = hb(&state, &["tabs"]);
    // Without an owner or a tab number it refuses rather than close whatever has focus.
    let bare = hb_fails(&state, &["close"]);
    let n = tabs.lines().find(|l| l.contains("myapp:b")).and_then(|l| l.split_whitespace().next()).unwrap().to_string();
    hb(&state, &["--tab", &n, "close"]);
    let after = hb(&state, &["--json", "tabs"]);
    let again = hb_fails(&state, &["--owner", "myapp:a", "close"]);
    hb(&state, &["stop"]);
    let _ = std::fs::remove_dir_all(&state);
    assert!(closed.starts_with("closed myapp:a's tab: A"), "{closed}");
    assert!(!tabs.contains("myapp:a") && tabs.contains("myapp:b"), "{tabs}");
    assert!(bare.contains("which tab?"), "{bare}");
    assert!(!after.contains("myapp:"), "{after}");
    assert!(again.contains("has no tab"), "{again}");
}
