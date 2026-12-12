//! JavaScript dialogs (alert, confirm, prompt, "leave this page?") stop a page's scripts,
//! screenshots and input until they're answered, and Chrome only takes the answer from a session
//! that had the Page domain on when the dialog opened. A command that attaches later can't even
//! turn it on (Page.enable waits behind the dialog), so without help the tab is stuck for good.
//!
//! The keeper is that help: one process per browser, attached to every page with Page on. It
//! writes each open dialog to `state/dialogs/<tab>.json` and answers it when a command (`dialog
//! accept`, the live view) leaves `<tab>.answer` beside it. It exits with the browser.

use crate::cdp::Cdp;
use crate::{R, chrome, state};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

fn dir() -> PathBuf {
    state::state_dir().join("dialogs")
}

fn lock_path() -> PathBuf {
    dir().join("keeper.lock")
}

/// Holds the keeper's pid once it has Page on in every tab.
fn ready_path() -> PathBuf {
    dir().join("keeper.ready")
}

/// Chrome's target ids are hex; anything else never names a file.
fn tab_file(tab: &str, ext: &str) -> Option<PathBuf> {
    (!tab.is_empty() && tab.chars().all(|c| c.is_ascii_alphanumeric())).then(|| dir().join(format!("{tab}.{ext}")))
}

/// Write via a temporary file, so a reader never sees half of it.
fn write_whole(path: &PathBuf, v: &Value) -> R<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, v.to_string())?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// The dialog open on tab `tab`, as Chrome announced it (`type`, `message`, `defaultPrompt`, `url`).
pub fn open(tab: &str) -> Option<Value> {
    serde_json::from_slice(&fs::read(tab_file(tab, "json")?).ok()?).ok()
}

/// A command ran into a dialog: it was open already, or the page opened it meanwhile.
#[derive(Debug)]
pub struct Blocked(pub Value);

impl std::error::Error for Blocked {}

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = self.0["type"].as_str().unwrap_or("alert");
        let how = match kind {
            "alert" => "`herdr-web-browser dialog accept`",
            "prompt" => "`herdr-web-browser dialog accept [TEXT]` or `dialog dismiss`",
            "beforeunload" => "`herdr-web-browser dialog accept` (leave) or `dialog dismiss` (stay)",
            _ => "`herdr-web-browser dialog accept` or `dialog dismiss`",
        };
        write!(f, "the page is showing {}; nothing else works on it until it's answered: {how}", describe(&self.0))
    }
}

/// `confirm "Delete it?"`, or what a "leave this page?" check is.
pub fn describe(d: &Value) -> String {
    match d["type"].as_str().unwrap_or("alert") {
        "beforeunload" => "a \"leave this page?\" check".into(),
        kind => format!("{kind} {}", json!(d["message"].as_str().unwrap_or(""))),
    }
}

/// Err(Blocked) when tab `tab` has a dialog open.
pub fn check(tab: &str) -> R<()> {
    match open(tab) {
        Some(d) => Err(Box::new(Blocked(d))),
        None => Ok(()),
    }
}

/// The lock file, opened (and created) for `try_lock`.
fn lock_file() -> Option<fs::File> {
    fs::create_dir_all(dir()).ok()?;
    fs::File::options().read(true).write(true).create(true).truncate(false).open(lock_path()).ok()
}

fn keeper_pid() -> Option<String> {
    let f = lock_file()?;
    // The keeper holds the lock for as long as it runs.
    matches!(f.try_lock(), Err(fs::TryLockError::WouldBlock)).then(|| fs::read_to_string(lock_path()).ok()).flatten()
}

/// Start the keeper unless one runs, and wait (briefly) until it has Page on in every tab, so a
/// dialog the caller is about to cause can still be answered. Best-effort: never fails a command.
pub fn ensure() {
    if keeper_pid().is_some() {
        return;
    }
    let Ok(exe) = state::own_exe() else { return };
    let mut cmd = Command::new(exe);
    cmd.arg("dialog-keeper").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    chrome::detach(&mut cmd);
    if cmd.spawn().is_err() {
        return;
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        // Ready means this keeper's pid in the ready file: a dead keeper's file doesn't count.
        if let Some(pid) = keeper_pid().filter(|p| !p.is_empty())
            && fs::read_to_string(ready_path()).is_ok_and(|r| r == pid)
        {
            return;
        }
        sleep(Duration::from_millis(30));
    }
}

/// Answer tab `tab`'s dialog through the keeper (`text` for a prompt). Returns the dialog.
pub fn answer(tab: &str, accept: bool, text: &str) -> R<Value> {
    // One the caller has just caused may take the keeper a moment to note down.
    let deadline = Instant::now() + Duration::from_secs(1);
    let d = loop {
        if let Some(d) = open(tab) {
            break d;
        }
        if Instant::now() > deadline || keeper_pid().is_none() {
            return Err("no dialog is open on this tab".into());
        }
        sleep(Duration::from_millis(50));
    };
    if keeper_pid().is_none() {
        return Err("nothing is left that can answer this dialog; `close` the tab and open the page again".into());
    }
    let path = tab_file(tab, "answer").ok_or("bad tab id")?;
    write_whole(&path, &json!({ "accept": accept, "text": text }))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if open(tab).is_none() {
            return Ok(d);
        }
        sleep(Duration::from_millis(30));
    }
    let _ = fs::remove_file(&path);
    Err(format!("{} didn't close", describe(&d)).into())
}

/// Remove every dialog and answer file: no keeper is answering them.
fn clear() {
    for e in fs::read_dir(dir()).into_iter().flatten().flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "json" || x == "answer" || x == "tmp") {
            let _ = fs::remove_file(p);
        }
    }
}

/// `dialog-keeper`: run until the browser goes. Exits at once when another keeper runs.
pub fn keep() -> R<()> {
    let mut lock = lock_file().ok_or("can't open the dialog keeper's lock")?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    lock.set_len(0)?;
    write!(lock, "{}", std::process::id())?;
    let _ = fs::remove_file(ready_path());
    clear();
    let r = watch();
    clear();
    let _ = fs::remove_file(ready_path());
    r
}

fn watch() -> R<()> {
    let url = chrome::endpoint().ok_or("the browser isn't running")?;
    let mut c = Cdp::connect(&url)?;
    // Attaches to every page there is, and to each new one as it opens.
    c.call("Target.setAutoAttach", json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }), None)?;
    let mut pages: HashMap<String, String> = HashMap::new(); // session -> tab
    // tab -> the session that heard its dialog open: the one Chrome takes the answer from. Over
    // the pipe broker every client shares Chrome's root, so other clients' sessions show up in
    // `pages` too, and may be gone by the time the answer comes.
    let mut open_on: HashMap<String, String> = HashMap::new();
    let mut enabling: Vec<u64> = Vec::new();
    let started = Instant::now();
    let mut ready = false;
    let forget = |tab: &str| {
        for ext in ["json", "answer"] {
            tab_file(tab, ext).map(fs::remove_file);
        }
    };
    loop {
        if let Some(m) = c.next_message(Duration::from_millis(100))? {
            let p = &m["params"];
            let sid = m["sessionId"].as_str().unwrap_or_default().to_string();
            match m["method"].as_str() {
                Some("Target.attachedToTarget") => {
                    let sid = p["sessionId"].as_str().unwrap_or_default().to_string();
                    if p.pointer("/targetInfo/type") == Some(&json!("page")) {
                        enabling.push(c.send("Page.enable", json!({}), Some(&sid))?);
                        pages.insert(sid, p.pointer("/targetInfo/targetId").and_then(Value::as_str).unwrap_or_default().to_string());
                    } else {
                        c.send("Target.detachFromTarget", json!({ "sessionId": sid }), None)?;
                    }
                }
                Some("Target.detachedFromTarget") => {
                    let gone = p["sessionId"].as_str().unwrap_or_default();
                    if let Some(tab) = pages.remove(gone)
                        && open_on.get(&tab).is_some_and(|s| s == gone)
                    {
                        open_on.remove(&tab);
                        forget(&tab);
                    }
                }
                Some("Page.javascriptDialogOpening") => {
                    if let Some(tab) = pages.get(&sid)
                        && let Some(path) = tab_file(tab, "json")
                    {
                        write_whole(&path, p)?;
                        open_on.insert(tab.clone(), sid);
                    }
                }
                Some("Page.javascriptDialogClosed") => {
                    if let Some(tab) = pages.get(&sid) {
                        open_on.remove(tab);
                        forget(tab);
                    }
                }
                None => enabling.retain(|id| m["id"].as_u64() != Some(*id)),
                _ => {}
            }
        }
        // A tab already showing a dialog never answers Page.enable, so don't wait on it for long.
        if !ready && (enabling.is_empty() || started.elapsed() > Duration::from_secs(2)) {
            fs::write(ready_path(), std::process::id().to_string())?;
            ready = true;
        }
        for (tab, sid) in &open_on {
            let Some(path) = tab_file(tab, "answer") else { continue };
            let Ok(raw) = fs::read(&path) else { continue };
            let _ = fs::remove_file(&path);
            let a: Value = serde_json::from_slice(&raw).unwrap_or_default();
            let params = json!({ "accept": a["accept"] == true, "promptText": a["text"].as_str().unwrap_or("") });
            c.send("Page.handleJavaScriptDialog", params, Some(sid))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_says_what_is_open_and_how_to_answer() {
        let e = Blocked(json!({ "type": "confirm", "message": "Delete \"a\"?" })).to_string();
        assert!(e.starts_with(r#"the page is showing confirm "Delete \"a\"?";"#), "{e}");
        assert!(e.contains("dialog accept") && e.contains("dialog dismiss"), "{e}");
        let e = Blocked(json!({ "type": "alert", "message": "hi" })).to_string();
        assert!(!e.contains("dismiss"), "{e}");
        let e = Blocked(json!({ "type": "beforeunload", "message": "" })).to_string();
        assert!(e.contains("\"leave this page?\" check") && e.contains("(stay)"), "{e}");
    }

    #[test]
    fn only_hex_tab_ids_name_files() {
        assert!(tab_file("ABC123", "json").is_some());
        assert!(tab_file("../x", "json").is_none() && tab_file("", "json").is_none());
    }
}
