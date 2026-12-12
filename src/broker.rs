//! `control = "pipe"` (#62): Chrome talks CDP over `--remote-debugging-pipe` instead of a
//! TCP port any local program can reach. The pipe has one end, so this process holds it and
//! shares it with every CLI call and view through a Unix socket only this user can open.

use crate::{R, state};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

pub fn sock_path() -> PathBuf {
    state::state_dir().join("cdp.sock")
}

/// Where a message from Chrome goes.
#[derive(Debug, PartialEq)]
pub enum Route {
    To(u64, Value),
    All(Value),
    Drop,
}

/// Gives each client's request ids a range of their own on the one pipe, and sends session
/// events to the client that attached the session.
#[derive(Default)]
pub struct Router {
    next: u64,
    /// broker id -> (client, the client's own id, the target it attaches a session to)
    pending: HashMap<u64, (u64, Value, Option<String>)>,
    sessions: HashMap<String, u64>,
    /// The client that turned on auto-attach for the whole browser (the dialog keeper): the
    /// sessions Chrome then attaches are its own, and their events go to it alone. Sent to
    /// everyone, they'd fill the socket of a client that reads little, and stall the broker.
    auto_attach: Option<u64>,
}

impl Router {
    pub fn outgoing(&mut self, client: u64, mut msg: Value) -> Value {
        if msg["method"] == "Target.setAutoAttach" && msg.get("sessionId").is_none() {
            self.auto_attach = Some(client);
        }
        if let Some(id) = msg.get("id").cloned() {
            self.next += 1;
            let attach = (msg["method"] == "Target.attachToTarget")
                .then(|| msg.pointer("/params/targetId").and_then(Value::as_str).unwrap_or_default().to_string());
            self.pending.insert(self.next, (client, id, attach));
            msg["id"] = json!(self.next);
        }
        msg
    }

    pub fn incoming(&mut self, mut msg: Value) -> Route {
        if let Some(id) = msg.get("id").and_then(Value::as_u64) {
            let Some((client, own, attach)) = self.pending.remove(&id) else { return Route::Drop };
            if attach.is_some()
                && let Some(s) = msg.pointer("/result/sessionId").and_then(Value::as_str)
            {
                self.sessions.insert(s.to_string(), client);
            }
            msg["id"] = own;
            return Route::To(client, msg);
        }
        if msg["method"] == "Target.attachedToTarget" && msg.get("sessionId").is_none() {
            // Over the shared root Chrome also tells of each session a client attaches itself:
            // that one is the attaching client's, never the auto-attacher's to take over.
            let session = msg.pointer("/params/sessionId").and_then(Value::as_str);
            if let Some(&owner) = session.and_then(|s| self.sessions.get(s)) {
                return Route::To(owner, msg);
            }
            let target = msg.pointer("/params/targetInfo/targetId").and_then(Value::as_str);
            let attacher = self.pending.values().find(|(_, _, t)| t.is_some() && t.as_deref() == target).map(|(c, _, _)| *c);
            if let Some(client) = attacher.or(self.auto_attach) {
                if let Some(s) = session {
                    self.sessions.insert(s.to_string(), client);
                }
                return Route::To(client, msg);
            }
        }
        // Only the session's owner hears that it ended, as over its own WebSocket. Another
        // client (the live view) would take it for its own tab closing.
        if msg["method"] == "Target.detachedFromTarget"
            && let Some(s) = msg.pointer("/params/sessionId").and_then(Value::as_str)
        {
            return self.sessions.remove(s).map_or(Route::Drop, |c| Route::To(c, msg));
        }
        match msg.get("sessionId").and_then(Value::as_str).and_then(|s| self.sessions.get(s)) {
            Some(&client) => Route::To(client, msg),
            None => Route::All(msg),
        }
    }

    /// Forget a client that went away; returns the detach commands for its sessions, which
    /// Chrome would otherwise keep (a WebSocket's close does that, a pipe client's can't).
    /// The sessions stay ours until Chrome says they're detached, so that news goes nowhere.
    pub fn drop_client(&mut self, client: u64) -> Vec<Value> {
        self.pending.retain(|_, (c, _, _)| *c != client);
        if self.auto_attach == Some(client) {
            self.auto_attach = None;
        }
        let gone: Vec<String> = self.sessions.iter().filter(|(_, c)| **c == client).map(|(s, _)| s.clone()).collect();
        gone.into_iter()
            .map(|s| {
                self.next += 1;
                json!({ "id": self.next, "method": "Target.detachFromTarget", "params": { "sessionId": s } })
            })
            .collect()
    }
}

type Clients = Arc<Mutex<HashMap<u64, UnixStream>>>;

fn frame(msg: &Value) -> Vec<u8> {
    let mut b = msg.to_string().into_bytes();
    b.push(0);
    b
}

/// `herdr-web-browser broker <chrome> <args...>`: start Chrome on the pipe, print its pid,
/// then serve the socket until Chrome exits.
pub fn run(argv: &[String]) -> R<()> {
    let (exe, args) = argv.split_first().ok_or("broker: no browser to run")?;
    let (to_chrome, chrome_reads) = pipe()?; // Chrome reads commands on fd 3
    let (chrome_writes, from_chrome) = pipe()?; // and writes replies on fd 4
    let mut cmd = Command::new(exe);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        let (r, w) = (chrome_reads, chrome_writes);
        // Safety: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                // Up out of the way first, so dup2 onto 3 and 4 can't clobber either end.
                let (r, w) = (libc::fcntl(r, libc::F_DUPFD_CLOEXEC, 10), libc::fcntl(w, libc::F_DUPFD_CLOEXEC, 10));
                if r < 0 || w < 0 || libc::dup2(r, 3) < 0 || libc::dup2(w, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = cmd.spawn().map_err(|e| format!("launch {exe}: {e}"))?;
    // Our copies of Chrome's ends must go, or we'd never see EOF when it exits.
    unsafe {
        libc::close(chrome_reads);
        libc::close(chrome_writes);
    }
    println!("{}", child.id());
    std::io::stdout().flush()?;

    let path = sock_path();
    let _ = std::fs::remove_file(&path);
    // 0600 from the start: no window where another user could connect.
    let old = unsafe { libc::umask(0o077) };
    let listener = UnixListener::bind(&path);
    unsafe { libc::umask(old) };
    let listener = listener?;

    let to_chrome: Arc<Mutex<std::fs::File>> = Arc::new(Mutex::new(file(to_chrome)));
    let router = Arc::new(Mutex::new(Router::default()));
    let clients: Clients = Arc::default();

    {
        let (router, clients, path) = (router.clone(), clients.clone(), path.clone());
        std::thread::spawn(move || {
            for msg in BufReader::new(file(from_chrome)).split(0).map_while(Result::ok) {
                let Ok(v) = serde_json::from_slice::<Value>(&msg) else { continue };
                let route = router.lock().unwrap().incoming(v);
                let mut cs = clients.lock().unwrap();
                match route {
                    Route::To(c, v) => {
                        if let Some(s) = cs.get_mut(&c) {
                            let _ = s.write_all(&frame(&v));
                        }
                    }
                    Route::All(v) => {
                        let f = frame(&v);
                        for s in cs.values_mut() {
                            let _ = s.write_all(&f);
                        }
                    }
                    Route::Drop => {}
                }
            }
            // Chrome closed its end: it has exited.
            let _ = std::fs::remove_file(&path);
            std::process::exit(0);
        });
    }

    for (n, conn) in listener.incoming().enumerate() {
        let Ok(conn) = conn else { continue };
        let client = n as u64;
        let Ok(writer) = conn.try_clone() else { continue };
        clients.lock().unwrap().insert(client, writer);
        let (router, clients, to_chrome) = (router.clone(), clients.clone(), to_chrome.clone());
        std::thread::spawn(move || {
            for msg in BufReader::new(conn).split(0).map_while(Result::ok) {
                let Ok(v) = serde_json::from_slice::<Value>(&msg) else { continue };
                let v = router.lock().unwrap().outgoing(client, v);
                if to_chrome.lock().unwrap().write_all(&frame(&v)).is_err() {
                    break;
                }
            }
            clients.lock().unwrap().remove(&client);
            let detach = router.lock().unwrap().drop_client(client);
            let mut w = to_chrome.lock().unwrap();
            for d in detach {
                let _ = w.write_all(&frame(&d));
            }
        });
    }
    Ok(())
}

/// (write end, read end)
fn pipe() -> R<(i32, i32)> {
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // Close-on-exec, so only the dup2'd copies reach Chrome.
    for fd in fds {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok((fds[1], fds[0]))
}

fn file(fd: i32) -> std::fs::File {
    use std::os::fd::FromRawFd;
    unsafe { std::fs::File::from_raw_fd(fd) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_clients_with_the_same_id_get_their_own_replies() {
        let mut r = Router::default();
        let a = r.outgoing(1, json!({ "id": 1, "method": "Browser.getVersion" }));
        let b = r.outgoing(2, json!({ "id": 1, "method": "Browser.getVersion" }));
        assert_ne!(a["id"], b["id"]);
        assert_eq!(r.incoming(json!({ "id": b["id"], "result": {} })), Route::To(2, json!({ "id": 1, "result": {} })));
        assert_eq!(r.incoming(json!({ "id": a["id"], "result": {} })), Route::To(1, json!({ "id": 1, "result": {} })));
    }

    #[test]
    fn session_events_go_to_the_client_that_attached() {
        let mut r = Router::default();
        let m = r.outgoing(7, json!({ "id": 3, "method": "Target.attachToTarget", "params": { "targetId": "T" } }));
        r.incoming(json!({ "id": m["id"], "result": { "sessionId": "S" } }));
        let ev = json!({ "method": "Page.screencastFrame", "sessionId": "S", "params": {} });
        assert_eq!(r.incoming(ev.clone()), Route::To(7, ev));
        let browser_ev = json!({ "method": "Target.targetCreated", "params": {} });
        assert_eq!(r.incoming(browser_ev.clone()), Route::All(browser_ev));
    }

    #[test]
    fn a_client_that_leaves_has_its_sessions_detached() {
        let mut r = Router::default();
        let m = r.outgoing(7, json!({ "id": 1, "method": "Target.attachToTarget", "params": {} }));
        r.incoming(json!({ "id": m["id"], "result": { "sessionId": "S" } }));
        let detach = r.drop_client(7);
        assert_eq!(detach.len(), 1);
        assert_eq!(detach[0]["params"]["sessionId"], "S");
        // Chrome's reply to our own detach has no client to go to.
        assert_eq!(r.incoming(json!({ "id": detach[0]["id"], "result": {} })), Route::Drop);
    }

    #[test]
    fn a_session_ending_is_told_only_to_its_owner() {
        let mut r = Router::default();
        let m = r.outgoing(7, json!({ "id": 1, "method": "Target.attachToTarget", "params": {} }));
        r.incoming(json!({ "id": m["id"], "result": { "sessionId": "S" } }));
        let ev = json!({ "method": "Target.detachedFromTarget", "params": { "sessionId": "S" } });
        assert_eq!(r.incoming(ev.clone()), Route::To(7, ev.clone()));
        // Once it's gone, a repeat goes nowhere rather than to everyone.
        assert_eq!(r.incoming(ev), Route::Drop);
    }

    #[test]
    fn auto_attached_sessions_belong_to_the_client_that_asked() {
        let mut r = Router::default();
        r.outgoing(4, json!({ "id": 1, "method": "Target.setAutoAttach", "params": { "autoAttach": true, "flatten": true } }));
        let att = json!({ "method": "Target.attachedToTarget", "params": { "sessionId": "K", "targetInfo": { "type": "page" } } });
        assert_eq!(r.incoming(att.clone()), Route::To(4, att));
        let ev = json!({ "method": "Page.frameNavigated", "sessionId": "K", "params": {} });
        assert_eq!(r.incoming(ev.clone()), Route::To(4, ev));
        // A session another client attached stays that client's, whichever news comes first,
        // and the auto-attacher never hears of it.
        let m = r.outgoing(9, json!({ "id": 1, "method": "Target.attachToTarget", "params": { "targetId": "T" } }));
        r.incoming(json!({ "id": m["id"], "result": { "sessionId": "C" } }));
        let att = json!({ "method": "Target.attachedToTarget", "params": { "sessionId": "C", "targetInfo": { "targetId": "T" } } });
        assert_eq!(r.incoming(att.clone()), Route::To(9, att));
        let m = r.outgoing(9, json!({ "id": 2, "method": "Target.attachToTarget", "params": { "targetId": "T" } }));
        let att = json!({ "method": "Target.attachedToTarget", "params": { "sessionId": "D", "targetInfo": { "targetId": "T" } } });
        assert_eq!(r.incoming(att.clone()), Route::To(9, att));
        r.incoming(json!({ "id": m["id"], "result": { "sessionId": "D" } }));
        for s in ["C", "D"] {
            let ev = json!({ "method": "Page.javascriptDialogOpening", "sessionId": s, "params": {} });
            assert_eq!(r.incoming(ev.clone()), Route::To(9, ev));
        }
        assert_eq!(r.drop_client(4).len(), 1);
        // With that client gone, a new one is everyone's news again.
        let att = json!({ "method": "Target.attachedToTarget", "params": { "sessionId": "L" } });
        assert_eq!(r.incoming(att.clone()), Route::All(att));
    }

    #[test]
    fn replies_for_a_client_that_left_are_dropped() {
        let mut r = Router::default();
        let m = r.outgoing(1, json!({ "id": 1, "method": "Runtime.evaluate" }));
        r.drop_client(1);
        assert_eq!(r.incoming(json!({ "id": m["id"], "result": {} })), Route::Drop);
    }
}
