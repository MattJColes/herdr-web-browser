//! Tab resolution and page operations over CDP.

use crate::cdp::{Cdp, DEFAULT_TIMEOUT};
use crate::state::{self, Config};
use crate::{R, chrome, host};
use serde_json::{Value, json};
use std::thread::sleep;
use std::time::{Duration, Instant};

const COMMON_JS: &str = include_str!("js/common.js");
const SNAPSHOT_JS: &str = include_str!("js/snapshot.js");
const PICK_JS: &str = include_str!("js/pick.js");

/// Wrap a script so the shared helpers are scoped to this one evaluation.
fn script(prelude: &str, body: &str) -> String {
    format!("(() => {{ {prelude}\n{COMMON_JS}\nreturn (\n{body}\n); }})()")
}

#[derive(Debug, Clone)]
pub struct Tab {
    pub id: String,
    pub url: String,
    pub title: String,
}

pub fn page_targets(c: &mut Cdp) -> R<Vec<Tab>> {
    let r = c.call("Target.getTargets", json!({}), None)?;
    let infos = r["targetInfos"].as_array().cloned().unwrap_or_default();
    Ok(infos
        .iter()
        .filter(|t| t["type"] == "page")
        .filter(|t| !t["url"].as_str().unwrap_or("").starts_with("devtools://"))
        .map(|t| Tab {
            id: t["targetId"].as_str().unwrap_or_default().into(),
            url: t["url"].as_str().unwrap_or_default().into(),
            title: t["title"].as_str().unwrap_or_default().into(),
        })
        .collect())
}

pub fn create_tab(c: &mut Cdp, url: &str) -> R<String> {
    // Headless tabs sharing a window are hidden unless active, and hidden pages don't
    // paint, so live views would stay blank: give each its own window instead.
    let headless = state::load()?.mode == Some(state::Mode::Headless);
    let r = c.call("Target.createTarget", json!({ "url": url, "newWindow": headless }), None)?;
    r["targetId"].as_str().map(String::from).ok_or_else(|| "createTarget returned no id".into())
}

/// Set by `--owner`: act as if called from that pane/terminal (the live view, desktop mods).
pub static OWNER: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Who owns the caller's tab: `--owner`, a herdr TUI pane, or a herdr-core terminal.
pub fn caller_pane() -> Option<String> {
    let env = |v| std::env::var(v).ok().filter(|p: &String| !p.is_empty());
    OWNER.get().cloned().or_else(|| env("HERDR_PANE_ID")).or_else(|| env("HC_TERMINAL_ID"))
}

/// Close tabs owned by herdr-core terminals that no longer exist. TUI panes are
/// cleaned by the plugin's pane.closed hook; herdr desktop has no such hook.
pub fn gc(c: &mut Cdp) -> R<()> {
    let Some(live) = host::live_hc_terminals() else { return Ok(()) };
    let dead = state::update(|s| {
        let dead: Vec<(String, String)> =
            s.tabs.iter().filter(|(o, _)| host::is_hc_owner(o) && !live.contains(o)).map(|(o, t)| (o.clone(), t.clone())).collect();
        for (o, t) in &dead {
            s.tabs.remove(o);
            s.emulation.remove(t);
            s.zoom.remove(t);
        }
        dead
    })?;
    for (_, tab) in dead {
        let _ = c.call("Target.closeTarget", json!({ "targetId": tab }), None);
    }
    Ok(())
}

/// The tab a caller should act on; see `resolve`.
pub struct Page {
    pub cdp: Cdp,
    pub tab: Tab,
    pub session: String,
    pub search_url: String,
}

/// Which tab a command acts on:
/// `--tab n` (1-based, as listed by `tabs`) > the calling pane's own tab
/// (created on first use when `create`) > the tab the user is looking at.
/// Fails at once while the tab shows a JavaScript dialog, which would hold up every command.
pub fn resolve(cfg: &Config, tab: Option<usize>, create: bool) -> R<Page> {
    let (c, chosen) = choose(cfg, tab, create)?;
    attach(c, chosen, cfg, true)
}

/// `resolve` for the live view, which shows and answers dialogs itself.
pub fn resolve_for_view(cfg: &Config, tab: Option<usize>, create: bool) -> R<Page> {
    let (c, chosen) = choose(cfg, tab, create)?;
    attach(c, chosen, cfg, false)
}

/// The tab `resolve` would act on, not attached to.
pub fn choose(cfg: &Config, tab: Option<usize>, create: bool) -> R<(Cdp, Tab)> {
    let url = chrome::ensure(cfg)?;
    let mut c = Cdp::connect(&url)?;
    let tabs = page_targets(&mut c)?;
    let chosen = if let Some(n) = tab {
        tabs.get(n.wrapping_sub(1)).cloned().ok_or_else(|| format!("no tab {n}; run `herdr-web-browser tabs`"))?
    } else if let Some(pane) = caller_pane() {
        let owned = state::load()?.tabs.get(&pane).cloned();
        match owned.and_then(|id| tabs.iter().find(|t| t.id == id).cloned()) {
            Some(t) => t,
            None if create => {
                gc(&mut c)?;
                let id = create_tab(&mut c, "about:blank")?;
                state::update(|s| s.tabs.insert(pane.clone(), id.clone()))?;
                Tab { id, url: "about:blank".into(), title: String::new() }
            }
            None => focused_tab(&mut c, &tabs)?,
        }
    } else {
        focused_tab(&mut c, &tabs)?
    };
    Ok((c, chosen))
}

/// Tab `id` on a connection of its own, for work that mustn't hold up the caller's (the live
/// view's navigation, which a "leave this page?" check the view answers may hold up).
pub fn by_id(cfg: &Config, id: &str) -> R<Page> {
    let mut c = Cdp::connect(&chrome::ensure(cfg)?)?;
    let tab = page_targets(&mut c)?.into_iter().find(|t| t.id == id).ok_or("the tab was closed")?;
    attach(c, tab, cfg, false)
}

/// `watch`: fail now if the tab shows a dialog, and hear of one the page opens later (Page on),
/// so a call it holds up fails at once (`dialogs::Blocked`) instead of timing out.
fn attach(mut c: Cdp, chosen: Tab, cfg: &Config, watch: bool) -> R<Page> {
    let r = c.call("Target.attachToTarget", json!({ "targetId": chosen.id, "flatten": true }), None)?;
    let session = r["sessionId"].as_str().ok_or("attachToTarget returned no session")?.to_string();
    if watch {
        // The keeper's note can trail an answer from the live view by a moment: believe it
        // only if the page really is stuck.
        if crate::dialogs::open(&chosen.id).is_some() && c.eval(&session, "1", Duration::from_millis(500)).is_err() {
            crate::dialogs::check(&chosen.id)?;
        }
        c.send("Page.enable", json!({}), Some(&session))?;
    }
    if let Some(e) = state::load()?.emulation.get(&chosen.id)
        && !shows(&mut c, &session, e)
    {
        e.apply(&mut c, &session)?;
    }
    Ok(Page { cdp: c, tab: chosen, session, search_url: cfg.search_url().to_string() })
}

/// Whether the page already has `e`'s screen, because a live view holds the override. Then
/// leave it: Chrome drops the tab's emulation, the view's too, when a session that also set
/// one detaches, which squashed the live view after every command.
pub fn shows(c: &mut Cdp, session: &str, e: &crate::emulation::Emulation) -> bool {
    let r =
        c.call("Runtime.evaluate", json!({ "expression": "[screen.width, screen.height, devicePixelRatio]", "returnByValue": true }), Some(session));
    let Some(v) = r.ok().and_then(|r| r.pointer("/result/value").cloned()) else { return false };
    let n = |i: usize| v[i].as_f64().unwrap_or(-1.0);
    (n(0), n(1), n(2)) == (e.width as f64, e.height as f64, e.dpr)
}

/// The tab with focus, else a visible one, else the first.
fn focused_tab(c: &mut Cdp, tabs: &[Tab]) -> R<Tab> {
    if tabs.is_empty() {
        let id = create_tab(c, "about:blank")?;
        return Ok(Tab { id, url: "about:blank".into(), title: String::new() });
    }
    let mut visible = None;
    for t in tabs {
        let Ok(r) = c.call("Target.attachToTarget", json!({ "targetId": t.id, "flatten": true }), None) else {
            continue;
        };
        let sid = r["sessionId"].as_str().unwrap_or_default().to_string();
        let v = c.eval(&sid, "[document.visibilityState, document.hasFocus()]", Duration::from_secs(2));
        let _ = c.call("Target.detachFromTarget", json!({ "sessionId": sid }), None);
        match v {
            Ok(v) if v[1] == true => return Ok(t.clone()),
            Ok(v) if v[0] == "visible" && visible.is_none() => visible = Some(t.clone()),
            _ => {}
        }
    }
    Ok(visible.unwrap_or_else(|| tabs[0].clone()))
}

/// Chrome's largest texture, in device pixels: a taller capture repeats the top of the page
/// below this line, so full-page shots are scaled down to fit.
const MAX_CAPTURE_DEVICE_PX: f64 = 16_384.0;

fn decode(r: &Value, method: &str) -> R<Vec<u8>> {
    use base64::Engine;
    let data = r["data"].as_str().ok_or_else(|| format!("{method} returned no data"))?;
    Ok(base64::engine::general_purpose::STANDARD.decode(data)?)
}

fn search(search_url: &str, query: &str) -> String {
    let mut q = String::new();
    for b in query.trim().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => q.push(b as char),
            b' ' => q.push('+'),
            _ => q.push_str(&format!("%{b:02X}")),
        }
    }
    format!("{search_url}{q}")
}

/// Turns what someone typed into a URL. Only a leading `?` or text with whitespace is searched,
/// so a bare word like `devbox` or `go/doc` is opened as a host and fails loudly rather than
/// leaking intranet names to the search engine. An absolute path opens as a local file.
pub fn normalize_url(url: &str, search_url: &str) -> String {
    let url = url.trim();
    if let Some(q) = url.strip_prefix('?') {
        return search(search_url, q);
    }
    let has_scheme = url.contains("://") || ["about:", "data:", "file:", "chrome:", "javascript:"].iter().any(|p| url.starts_with(p));
    if has_scheme {
        return url.to_string();
    }
    if url.starts_with('/') {
        return format!("file://{url}");
    }
    if url.contains(char::is_whitespace) {
        return search(search_url, url);
    }
    // Local dev servers rarely have TLS: localhost, loopback, LAN and *.local get http.
    let host = url.split(['/', '?', '#']).next().unwrap_or("");
    let name = host.rsplit_once(':').filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit())).map_or(host, |(h, _)| h);
    let local = name == "localhost"
        || name.ends_with(".localhost")
        || name.ends_with(".local")
        || name == "[::1]"
        || name.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback() || ip.is_private() || ip.is_unspecified());
    format!("{}://{url}", if local { "http" } else { "https" })
}

impl Page {
    pub fn eval(&mut self, expr: &str) -> R<Value> {
        self.cdp.eval(&self.session, expr, DEFAULT_TIMEOUT)
    }

    fn call(&mut self, method: &str, params: Value) -> R<Value> {
        let sid = self.session.clone();
        self.cdp.call(method, params, Some(&sid))
    }

    /// Wait for `document.readyState == "complete"`, tolerating context swaps mid-navigation.
    /// Stops at a dialog the page opens meanwhile: nothing else answers until it's closed.
    pub fn wait_ready(&mut self) -> R<()> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            match self.cdp.eval(&self.session, "document.readyState", Duration::from_secs(2)) {
                Ok(v) if v == "complete" => return Ok(()),
                Err(e) if e.is::<crate::dialogs::Blocked>() => return Err(e),
                _ => {}
            }
            sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    pub fn info(&mut self) -> R<Value> {
        self.eval("({ url: location.href, title: document.title })")
    }

    pub fn navigate(&mut self, url: &str) -> R<Value> {
        let r = self.call("Page.navigate", json!({ "url": normalize_url(url, &self.search_url) }))?;
        if let Some(e) = r["errorText"].as_str().filter(|e| !e.is_empty()) {
            return Err(format!("navigation failed: {e}").into());
        }
        self.wait_ready()?;
        self.info()
    }

    pub fn back(&mut self) -> R<Value> {
        self.eval("history.back()")?;
        sleep(Duration::from_millis(300));
        self.wait_ready()?;
        self.info()
    }

    pub fn forward(&mut self) -> R<Value> {
        self.eval("history.forward()")?;
        sleep(Duration::from_millis(300));
        self.wait_ready()?;
        self.info()
    }

    /// Counts case-insensitive matches in the page text, then selects and scrolls to the next one
    /// (window.find carries on from the current selection, so repeating it steps through them).
    pub fn find(&mut self, text: &str) -> R<Value> {
        let q = serde_json::to_string(text)?;
        self.eval(&format!(
            "(() => {{ const q = {q}, n = q.toLowerCase(), hay = (document.body?.innerText || '').toLowerCase();\
             let matches = 0; for (let i = n ? hay.indexOf(n) : -1; i !== -1; i = hay.indexOf(n, i + n.length)) matches++;\
             const found = matches > 0 && window.find(q, false, false, true);\
             return {{ query: q, matches, found }}; }})()"
        ))
    }

    pub fn reload(&mut self) -> R<Value> {
        self.call("Page.reload", json!({}))?;
        sleep(Duration::from_millis(300));
        self.wait_ready()?;
        self.info()
    }

    pub fn activate(&mut self) -> R<()> {
        let id = self.tab.id.clone();
        self.cdp.call("Target.activateTarget", json!({ "targetId": id }), None)?;
        self.call("Page.bringToFront", json!({}))?;
        Ok(())
    }

    fn hidden(&mut self) -> bool {
        self.eval("document.visibilityState").is_ok_and(|v| v == "hidden")
    }

    /// Headed tabs share a window, so a pane's tab may be a hidden background tab:
    /// hidden pages don't paint and Chrome drops synthetic input to them. Raise it only
    /// then: raising Chrome over the terminal lets the user's keystrokes (passwords)
    /// land in the page. Headless tabs each have their own window and stay visible.
    /// Returns whether the browser is headed.
    fn front_if_hidden(&mut self) -> R<bool> {
        let headed = state::load()?.mode != Some(state::Mode::Headless);
        if headed && self.hidden() {
            let _ = self.activate(); // best-effort: still attempt the input
        }
        Ok(headed)
    }

    pub fn text(&mut self) -> R<String> {
        Ok(self.eval("document.body ? document.body.innerText : ''")?.as_str().unwrap_or_default().to_string())
    }

    pub fn selection(&mut self) -> R<String> {
        Ok(self.eval("String(getSelection())")?.as_str().unwrap_or_default().to_string())
    }

    pub fn snapshot(&mut self) -> R<Value> {
        self.eval(&script("", SNAPSHOT_JS))
    }

    /// Scroll the element into view and return its centre in viewport coordinates.
    fn locate(&mut self, target: &str) -> R<(f64, f64)> {
        let t = serde_json::to_string(target)?;
        let v = self.eval(&script(
            "",
            &format!(
                "(() => {{ const el = __hb.resolve({t}); el.scrollIntoView({{ block: 'center', inline: 'center' }});\
                 const r = el.getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; }})()"
            ),
        ))?;
        Ok((v[0].as_f64().unwrap_or(0.0), v[1].as_f64().unwrap_or(0.0)))
    }

    /// Real (trusted) mouse click at the element's centre.
    pub fn click(&mut self, target: &str) -> R<()> {
        let headed = self.front_if_hidden()?;
        let (x, y) = self.locate(target)?;
        for kind in ["mouseMoved", "mousePressed", "mouseReleased"] {
            self.call("Input.dispatchMouseEvent", json!({ "type": kind, "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1 }))?;
        }
        if headed && self.hidden() {
            return Err("click not delivered: the tab is hidden in Chrome and could not be raised".into());
        }
        sleep(Duration::from_millis(200));
        self.wait_ready()?;
        Ok(())
    }

    /// Replace the field's contents with `text` (fill semantics), optionally pressing Enter.
    pub fn type_text(&mut self, target: &str, text: &str, submit: bool) -> R<()> {
        self.front_if_hidden()?;
        let t = serde_json::to_string(target)?;
        self.eval(&script(
            "",
            &format!(
                "(() => {{ const el = __hb.resolve({t}); el.scrollIntoView({{ block: 'center' }}); el.focus();\
                 if ('value' in el) el.select ? el.select() : (el.value = '');\
                 else if (el.isContentEditable) document.execCommand('selectAll'); return true; }})()"
            ),
        ))?;
        self.call("Input.insertText", json!({ "text": text }))?;
        if submit {
            for kind in ["keyDown", "keyUp"] {
                self.call(
                    "Input.dispatchKeyEvent",
                    json!({ "type": kind, "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "text": "\r" }),
                )?;
            }
            sleep(Duration::from_millis(300));
            self.wait_ready()?;
        }
        Ok(())
    }

    pub fn screenshot(&mut self, full: bool) -> R<Vec<u8>> {
        self.front_if_hidden()?;
        let mut params = json!({ "format": "png" });
        if full {
            let m = self.call("Page.getLayoutMetrics", json!({}))?;
            let size = &m["cssContentSize"];
            let (w, h) = (size["width"].as_f64().unwrap_or(0.0), size["height"].as_f64().unwrap_or(0.0));
            if w > 0.0 && h > 0.0 {
                let dpr = self.eval("window.devicePixelRatio")?.as_f64().filter(|d| *d > 0.0).unwrap_or(1.0);
                let scale = (MAX_CAPTURE_DEVICE_PX / (h.max(w) * dpr)).min(1.0);
                params["captureBeyondViewport"] = json!(true);
                params["clip"] = json!({ "x": 0, "y": 0, "width": w, "height": h, "scale": scale });
            }
        }
        let r = self.call("Page.captureScreenshot", params)?;
        decode(&r, "captureScreenshot")
    }

    fn isolated_world(&mut self, name: &str) -> R<i64> {
        let tree = self.call("Page.getFrameTree", json!({}))?;
        let frame = tree.pointer("/frameTree/frame/id").and_then(Value::as_str).ok_or("no main frame")?.to_string();
        let r = self.call("Page.createIsolatedWorld", json!({ "frameId": frame, "worldName": name }))?;
        r["executionContextId"].as_i64().ok_or_else(|| "createIsolatedWorld returned no context".into())
    }

    /// A PNG of a region in page coordinates (CSS px), as `pick` reports an element's `rect`.
    pub fn region_shot(&mut self, rect: &Value) -> R<Vec<u8>> {
        let n = |k: &str| rect[k].as_f64().unwrap_or(0.0);
        let (w, h) = (n("width").min(MAX_CAPTURE_DEVICE_PX / 4.0), n("height").min(MAX_CAPTURE_DEVICE_PX / 4.0));
        if w < 1.0 || h < 1.0 {
            return Err("the element has no visible area".into());
        }
        let clip = json!({ "x": n("x"), "y": n("y"), "width": w, "height": h, "scale": 1 });
        let r = self.call("Page.captureScreenshot", json!({ "format": "png", "clip": clip, "captureBeyondViewport": true }))?;
        decode(&r, "captureScreenshot")
    }

    /// Chrome prints to PDF only when headless.
    pub fn pdf(&mut self) -> R<Vec<u8>> {
        let r = self.call("Page.printToPDF", json!({ "printBackground": true, "preferCSSPageSize": true })).map_err(|e| {
            if state::load().ok().and_then(|s| s.mode) == Some(state::Mode::Headless) {
                e
            } else {
                format!("{e} (Chrome prints PDFs only when headless: run `herdr-web-browser mode headless`)").into()
            }
        })?;
        decode(&r, "printToPDF")
    }

    pub fn wait_for(&mut self, css: &str, timeout: Duration) -> R<()> {
        let sel = serde_json::to_string(css)?;
        let ms = timeout.as_millis();
        let found = self.cdp.eval(
            &self.session,
            &script(
                "",
                &format!(
                    "new Promise((ok) => {{ const end = Date.now() + {ms}; (function poll() {{\
                     const el = document.querySelector({sel}); if (el && __hb.visible(el)) return ok(true);\
                     if (Date.now() > end) return ok(false); setTimeout(poll, 100); }})(); }})"
                ),
            ),
            timeout + Duration::from_secs(5),
        )?;
        if found == true { Ok(()) } else { Err(format!("timed out waiting for {css}").into()) }
    }

    pub fn pick(&mut self, prompt: &str, timeout: Duration) -> R<Value> {
        if state::load()?.mode == Some(state::Mode::Headless) {
            return Err("pick needs a visible browser: run `herdr-web-browser mode headed`".into());
        }
        self.pick_shown(prompt, timeout)
    }

    /// For a page the user can already see and click (headed, or a headless tab in the live view).
    pub fn pick_shown(&mut self, prompt: &str, timeout: Duration) -> R<Value> {
        self.activate()?;
        let prelude = format!("const PROMPT = {}; const TIMEOUT_MS = {};", serde_json::to_string(prompt)?, timeout.as_millis());
        // In the page's own world a script can patch addEventListener and hand the pick a forged
        // event; an isolated world shares the DOM but none of the page's JavaScript.
        let world = self.isolated_world("herdr-web-browser-pick")?;
        let v = self.cdp.eval_in(&self.session, Some(world), &script(&prelude, PICK_JS), timeout + Duration::from_secs(5))?;
        if v["cancelled"] == true {
            return Err("pick cancelled by the user".into());
        }
        if v["timeout"] == true {
            return Err(format!("pick timed out after {}s", timeout.as_secs()).into());
        }
        Ok(v)
    }
}

/// A pane closed: close the tab it owned, and with `stop_when_idle` stop the browser once no
/// pane owns one, so its control port isn't left open (#62). herdr runs this on pane.closed;
/// herdr desktop has no such event, so the view runs it when its terminal hangs up.
pub fn release(pane: &str) -> R<()> {
    match state::load()?.tabs.get(pane) {
        Some(tab) => close_tab(tab),
        None => Ok(()),
    }
}

/// Close tab `id` and forget it: who owned it, its emulation and zoom. A live view on it quits
/// rather than open a fresh tab for its owner. With `stop_when_idle`, stop the browser once no
/// pane owns a tab.
pub fn close_tab(id: &str) -> R<()> {
    // State first: the view checks it when its tab goes, to tell a close from a crash.
    let idle = state::update(|s| {
        s.tabs.retain(|_, t| t != id);
        s.emulation.remove(id);
        s.zoom.remove(id);
        s.tabs.is_empty()
    })?;
    if let Some(url) = chrome::endpoint() {
        Cdp::connect(&url)?.call("Target.closeTarget", json!({ "targetId": id }), None)?;
    }
    if idle && Config::load()?.stop_when_idle == Some(true) {
        chrome::stop()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::DEFAULT_SEARCH_URL;

    #[test]
    fn bare_hosts_get_https() {
        assert_eq!(normalize_url("example.com/x", DEFAULT_SEARCH_URL), "https://example.com/x");
    }

    #[test]
    fn local_dev_servers_get_http() {
        for u in ["localhost:3000", "127.0.0.1:8080/app", "192.168.1.20:5173", "myapp.local", "[::1]:4000"] {
            assert_eq!(normalize_url(u, DEFAULT_SEARCH_URL), format!("http://{u}"));
        }
        assert_eq!(normalize_url("example.com:8443/x", DEFAULT_SEARCH_URL), "https://example.com:8443/x");
    }

    #[test]
    fn text_with_spaces_or_a_leading_question_mark_is_searched() {
        assert_eq!(normalize_url("rust borrow checker", DEFAULT_SEARCH_URL), "https://duckduckgo.com/?q=rust+borrow+checker");
        assert_eq!(normalize_url("hello world", DEFAULT_SEARCH_URL), "https://duckduckgo.com/?q=hello+world");
        assert_eq!(normalize_url("?foo", DEFAULT_SEARCH_URL), "https://duckduckgo.com/?q=foo");
        assert_eq!(normalize_url("?example.com", DEFAULT_SEARCH_URL), "https://duckduckgo.com/?q=example.com");
        assert_eq!(normalize_url("c++ & rust", DEFAULT_SEARCH_URL), "https://duckduckgo.com/?q=c%2B%2B+%26+rust");
    }

    #[test]
    fn single_words_and_short_links_are_opened_not_searched() {
        for u in ["go/x", "devbox", "wiki/a/b", "tokio", "devbox:8080"] {
            assert_eq!(normalize_url(u, DEFAULT_SEARCH_URL), format!("https://{u}"));
        }
    }

    #[test]
    fn addresses_are_unchanged() {
        assert_eq!(normalize_url("localhost:3000", DEFAULT_SEARCH_URL), "http://localhost:3000");
        assert_eq!(normalize_url("  localhost:3000 ", DEFAULT_SEARCH_URL), "http://localhost:3000");
        assert_eq!(normalize_url("192.168.1.5", DEFAULT_SEARCH_URL), "http://192.168.1.5");
        assert_eq!(normalize_url("example.com", DEFAULT_SEARCH_URL), "https://example.com");
    }

    #[test]
    fn absolute_paths_open_as_files() {
        assert_eq!(normalize_url("/tmp/report.html", DEFAULT_SEARCH_URL), "file:///tmp/report.html");
        assert_eq!(normalize_url("/tmp/my report.html", DEFAULT_SEARCH_URL), "file:///tmp/my report.html");
    }

    #[test]
    fn explicit_schemes_are_kept() {
        for u in ["http://a.b", "about:blank", "data:text/html,hi", "file:///tmp/x"] {
            assert_eq!(normalize_url(u, DEFAULT_SEARCH_URL), u);
        }
    }
}
