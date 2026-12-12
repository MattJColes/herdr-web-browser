//! Minimal synchronous Chrome DevTools Protocol client (flattened sessions).

use crate::R;
use serde_json::{Value, json};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Cdp {
    conn: Conn,
    next_id: u64,
    /// A session whose page is showing a dialog (heard with Page on), and the dialog: calls on
    /// it fail at once until it closes, as Chrome would hold their replies.
    blocked: Option<(String, Value)>,
}

enum Conn {
    Ws(Box<WebSocket<TcpStream>>),
    /// `unix:<path>`: the broker's socket (`control = "pipe"`), NUL-delimited JSON.
    #[cfg(unix)]
    Pipe {
        stream: std::os::unix::net::UnixStream,
        buf: Vec<u8>,
    },
}

impl Cdp {
    pub fn connect(url: &str) -> R<Cdp> {
        #[cfg(unix)]
        if let Some(path) = url.strip_prefix("unix:") {
            let stream = std::os::unix::net::UnixStream::connect(path)?;
            stream.set_write_timeout(Some(Duration::from_secs(10)))?;
            return Ok(Cdp { conn: Conn::Pipe { stream, buf: Vec::new() }, next_id: 0, blocked: None });
        }
        let host = url.strip_prefix("ws://").and_then(|r| r.split('/').next()).ok_or_else(|| format!("bad CDP url: {url}"))?;
        let addr = host.to_socket_addrs()?.next().ok_or("CDP host did not resolve")?;
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let (ws, _) = tungstenite::client(url, stream).map_err(|e| format!("CDP handshake: {e}"))?;
        Ok(Cdp { conn: Conn::Ws(Box::new(ws)), next_id: 0, blocked: None })
    }

    pub fn call(&mut self, method: &str, params: Value, session: Option<&str>) -> R<Value> {
        self.call_timeout(method, params, session, DEFAULT_TIMEOUT)
    }

    /// Send without waiting; the reply is skipped by later reads.
    pub fn send(&mut self, method: &str, params: Value, session: Option<&str>) -> R<u64> {
        self.next_id += 1;
        let mut msg = json!({ "id": self.next_id, "method": method, "params": params });
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        match &mut self.conn {
            Conn::Ws(ws) => ws.send(Message::text(msg.to_string()))?,
            #[cfg(unix)]
            Conn::Pipe { stream, .. } => {
                use std::io::Write;
                let mut b = msg.to_string().into_bytes();
                b.push(0);
                stream.write_all(&b)?;
            }
        }
        Ok(self.next_id)
    }

    /// Next message (reply or event); `None` if nothing arrives within `timeout`.
    pub fn next_message(&mut self, timeout: Duration) -> R<Option<Value>> {
        let timeout = Some(timeout.max(Duration::from_millis(1)));
        // On Windows there's only the WebSocket, so this match can't fail there.
        #[allow(clippy::infallible_destructuring_match)]
        let ws = match &mut self.conn {
            Conn::Ws(ws) => ws,
            #[cfg(unix)]
            Conn::Pipe { stream, buf } => return next_frame(stream, buf, timeout),
        };
        ws.get_mut().set_read_timeout(timeout)?;
        loop {
            return match ws.read() {
                Ok(Message::Text(t)) => Ok(Some(serde_json::from_str(t.as_str())?)),
                Ok(Message::Close(_)) => Err("browser closed the CDP connection".into()),
                Ok(_) => continue,
                Err(tungstenite::Error::Io(e)) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Ok(None),
                Err(e) => Err(e.into()),
            };
        }
    }

    pub fn call_timeout(&mut self, method: &str, params: Value, session: Option<&str>, timeout: Duration) -> R<Value> {
        if let Some((s, d)) = &self.blocked
            && Some(s.as_str()) == session
        {
            return Err(Box::new(crate::dialogs::Blocked(d.clone())));
        }
        let id = self.send(method, params, session)?;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(format!("timed out waiting for {method}").into());
            }
            let Some(v) = self.next_message(left)? else { continue };
            if v.get("id").and_then(Value::as_u64) != Some(id) {
                // A dialog holds this reply until it's answered (a session with Page on hears of
                // it): say so now rather than time out.
                if let Some(s) = session.filter(|s| v["sessionId"].as_str() == Some(s)) {
                    match v["method"].as_str() {
                        Some("Page.javascriptDialogOpening") => {
                            self.blocked = Some((s.to_string(), v["params"].clone()));
                            return Err(Box::new(crate::dialogs::Blocked(v["params"].clone())));
                        }
                        Some("Page.javascriptDialogClosed") => self.blocked = None,
                        _ => {}
                    }
                }
                continue; // an event or another reply
            }
            if let Some(err) = v.get("error") {
                let m = err.get("message").and_then(Value::as_str).unwrap_or("CDP error");
                return Err(format!("{method}: {m}").into());
            }
            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Evaluate JS in a page session; awaits promises and returns the value by value.
    pub fn eval(&mut self, session: &str, expr: &str, timeout: Duration) -> R<Value> {
        self.eval_in(session, None, expr, timeout)
    }

    /// `context`: an execution context such as an isolated world; None is the page's main world.
    pub fn eval_in(&mut self, session: &str, context: Option<i64>, expr: &str, timeout: Duration) -> R<Value> {
        let mut params = json!({
            "expression": expr,
            "returnByValue": true,
            "awaitPromise": true,
            "userGesture": true,
        });
        if let Some(id) = context {
            params["contextId"] = json!(id);
        }
        let r = self.call_timeout("Runtime.evaluate", params, Some(session), timeout)?;
        if let Some(ex) = r.get("exceptionDetails") {
            let m = ex.pointer("/exception/description").or_else(|| ex.get("text")).and_then(Value::as_str).unwrap_or("JS exception");
            return Err(m.lines().next().unwrap_or(m).to_string().into());
        }
        Ok(r.pointer("/result/value").cloned().unwrap_or(Value::Null))
    }
}

#[cfg(unix)]
fn next_frame(stream: &mut std::os::unix::net::UnixStream, buf: &mut Vec<u8>, timeout: Option<Duration>) -> R<Option<Value>> {
    use std::io::Read;
    stream.set_read_timeout(timeout)?;
    loop {
        if let Some(end) = buf.iter().position(|&b| b == 0) {
            let msg: Vec<u8> = buf.drain(..=end).collect();
            return Ok(Some(serde_json::from_slice(&msg[..end])?));
        }
        let mut chunk = [0u8; 64 * 1024];
        match stream.read(&mut chunk) {
            Ok(0) => return Err("browser closed the CDP connection".into()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
    }
}
