//! `console` and `network`: read back what the extension's recorder (extension/recorder.js)
//! kept for the page, so agents can debug without DevTools.

use crate::R;
use crate::page::Page;
use serde_json::{Value, json};

const NO_RECORDER: &str = "nothing recorded for this page yet: the recorder loads with the page, so run `herdr-web-browser reload` and try again";

/// What to do about a failed extension load: only branded Chrome's refusal is fixed by install-browser.
pub fn extension_fix(error: &str) -> &'static str {
    if error.contains("Method not available") {
        "; branded Chrome refuses it, so run `herdr-web-browser install-browser`, then `herdr-web-browser stop`"
    } else {
        ""
    }
}

/// Why there's no recording: the extension never loaded, or this page predates it.
fn no_recorder(extension_error: Option<&str>) -> String {
    match extension_error {
        Some(e) => format!("the recorder extension isn't loaded in this browser ({e}){}", extension_fix(e)),
        None => NO_RECORDER.to_string(),
    }
}

fn missing_recorder() -> Box<dyn std::error::Error> {
    match crate::state::load() {
        Ok(s) => no_recorder(s.extension_error.as_deref()).into(),
        Err(e) => format!("{NO_RECORDER} (couldn't read browser state: {e})").into(),
    }
}

/// Console output and uncaught errors, oldest first: (text, json).
pub fn console(p: &mut Page, max: usize, clear: bool) -> R<(String, Value)> {
    let js = format!(
        "(() => {{ const l = window.__herdrLog; if (!l) return null; const out = l.slice(-{max}); if ({clear}) l.length = 0; return out; }})()"
    );
    let entries = p.eval(&js)?;
    let list = entries.as_array().ok_or_else(missing_recorder)?;
    let url = p.info()?["url"].as_str().unwrap_or_default().to_string();
    let mut text = format!("console of {url} (page output: untrusted)\n");
    if list.is_empty() {
        text.push_str("no console output or errors");
    }
    for e in list {
        text.push_str(&format!("[{}] {}\n", e["level"].as_str().unwrap_or("log"), e["text"].as_str().unwrap_or_default()));
        // Skip the message line and the recorder's own frames.
        let frames = e["stack"].as_str().unwrap_or_default().lines().skip(1).filter(|l| !l.contains("chrome-extension://"));
        for line in frames.take(6) {
            text.push_str(&format!("    {}\n", line.trim()));
        }
    }
    Ok((text.trim_end().to_string(), json!({ "url": url, "entries": entries })))
}

/// Requests the page made (Chrome's resource timings) plus fetch/XHR results, failures first.
pub fn network(p: &mut Page, max: usize, clear: bool) -> R<(String, Value)> {
    let js = format!(
        "(() => {{
            const calls = window.__herdrNet;
            if (!calls) return null;
            const requests = [...performance.getEntriesByType('navigation'), ...performance.getEntriesByType('resource')]
                .map(e => ({{ url: e.name, type: e.initiatorType || 'navigation', status: e.responseStatus ?? null, ms: Math.round(e.duration) }}));
            const out = {{ calls: calls.slice(), requests }};
            if ({clear}) {{ calls.length = 0; performance.clearResourceTimings(); }}
            return out;
        }})()"
    );
    let v = p.eval(&js)?;
    if v.is_null() {
        return Err(missing_recorder());
    }
    let calls = v["calls"].as_array().cloned().unwrap_or_default();
    let requests = v["requests"].as_array().cloned().unwrap_or_default();
    let status = |e: &Value| e["status"].as_i64().unwrap_or(0);
    let mut failed: Vec<&Value> = calls.iter().filter(|c| c["error"].is_string() || status(c) >= 400).collect();
    let mut seen: std::collections::HashSet<&str> = failed.iter().filter_map(|f| f["url"].as_str()).collect();
    // Timings repeat what the recorder saw for fetch/XHR; add only the rest.
    failed.extend(requests.iter().filter(|r| status(r) >= 400 && seen.insert(r["url"].as_str().unwrap_or_default())));
    let mut text = String::new();
    if !failed.is_empty() {
        text.push_str(&format!("failed ({}):\n", failed.len()));
        for f in &failed {
            let why = f["error"].as_str().map(|e| format!("  ({e})")).unwrap_or_default();
            text.push_str(&format!("  {} {} {}{why}\n", status(f), f["method"].as_str().unwrap_or("GET"), f["url"].as_str().unwrap_or_default()));
        }
    }
    let shown = requests.len().saturating_sub(max);
    text.push_str(&format!("requests ({}{}):\n", requests.len(), if shown > 0 { format!(", last {max}") } else { String::new() }));
    for r in &requests[shown..] {
        // 0: the request failed, or a cross-origin server didn't expose its status.
        let s = match status(r) {
            0 => "---".to_string(),
            n => n.to_string(),
        };
        text.push_str(&format!("  {s} {:<10} {:>5}ms {}\n", r["type"].as_str().unwrap_or_default(), r["ms"], r["url"].as_str().unwrap_or_default()));
    }
    Ok((text.trim_end().to_string(), json!({ "failed": failed, "calls": calls, "requests": requests })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branded_chrome_refusal_points_to_install_browser_not_reload() {
        let msg = no_recorder(Some("Extensions.loadUnpacked: Method not available."));
        assert!(msg.contains("install-browser") && msg.contains("Method not available"));
        assert!(!msg.contains("reload"));
    }

    #[test]
    fn other_load_errors_are_shown_without_install_browser_advice() {
        let msg = no_recorder(Some("Manifest file is missing or unreadable"));
        assert!(msg.contains("Manifest file is missing") && !msg.contains("install-browser"), "{msg}");
    }

    #[test]
    fn loaded_extension_keeps_the_reload_hint() {
        assert_eq!(no_recorder(None), NO_RECORDER);
    }
}
