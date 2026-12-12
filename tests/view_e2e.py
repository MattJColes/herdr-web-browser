#!/usr/bin/env python3
"""Click every live-view control through a real pty and check its effect.

Runs `herdr-web-browser view` in a pseudo-terminal, sends SGR mouse clicks at each
button's cell, and verifies the result with the CLI. Fake `hc` / `herdr-app`
on PATH stand in for herdr desktop, so sends are logged instead of typed into
a real agent. The browser it drives is the real one (headless, own state dir).

    python3 -I tests/view_e2e.py [path/to/herdr-web-browser]
    E2E_WINDOW=1 python3 -I tests/view_e2e.py   # also the window button (opens Chrome)
    E2E_CONTROL=pipe python3 -I tests/view_e2e.py   # Chrome on the debugging pipe, no port
"""
import fcntl
import json
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "target/release/herdr-web-browser")
COLS, ROWS = 100, 40
OWNER = "t99"

tmp = tempfile.mkdtemp(prefix="hb-e2e-")
fake = os.path.join(tmp, "bin")
os.makedirs(fake)
log = os.path.join(tmp, "calls.log")
agents = {"spaces": [{"id": "sp1", "name": "e2e", "active": True, "tabs": [{"terminals": [
    {"terminal": OWNER, "pane": "pe2e", "status": "idle", "app": "claude-code"}]}]}]}
for name, body in {
    "hc": f'echo "hc $*" >> {log}\ncase "$1" in ls) echo \'{{"terminals":[{{"address":"{OWNER}","state":"live","status":"idle"}}]}}\';; *) echo \'{{}}\';; esac\n',
    "herdr-app": f"echo \"herdr-app $*\" >> {log}\ncase \"$1\" in ls) echo '{json.dumps(agents)}';; *) echo '{{}}';; esac\n",
}.items():
    path = os.path.join(fake, name)
    with open(path, "w") as f:
        f.write("#!/bin/sh\n" + body)
    os.chmod(path, 0o755)

env = {k: v for k, v in os.environ.items() if not k.startswith(("HC_", "HERDR_"))}
env.update(PATH=f"{fake}:{env['PATH']}", HERDR_PLUGIN_STATE_DIR=os.path.join(tmp, "state"),
           HERDR_PLUGIN_ROOT=ROOT, HERDR_PLUGIN_CONFIG_DIR=os.path.join(tmp, "cfg"))
if os.environ.get("E2E_CONTROL"):
    os.makedirs(os.path.join(tmp, "cfg"), exist_ok=True)
    with open(os.path.join(tmp, "cfg", "config.toml"), "w") as f:
        f.write(f'control = "{os.environ["E2E_CONTROL"]}"\n')


def cli(*args):
    r = subprocess.run([BIN, "--owner", OWNER, "--json", *args], env=env, capture_output=True, text=True, timeout=60, check=False)
    if r.returncode:
        raise SystemExit(f"cli {args}: {r.stderr}")
    return json.loads(r.stdout) if r.stdout.strip() else None


def cli_fails(*args):
    """A command's error (stderr), or None when it worked."""
    r = subprocess.run([BIN, "--owner", OWNER, *args], env=env, capture_output=True, text=True, timeout=60, check=False)
    return r.stderr if r.returncode else None


def state():
    with open(os.path.join(tmp, "state", "state.json")) as f:
        return json.load(f)


def url():
    return cli("eval", "location.href")


def calls():
    return open(log).read() if os.path.exists(log) else ""


failures = []


def check(name, ok, detail=""):
    print(("PASS " if ok else "FAIL ") + name + (f"  ({detail})" if detail and not ok else ""))
    if not ok:
        failures.append(name)


cli("start", "--headless")
cli("open", "data:text/html,<title>A</title><p id=p>page A text</p>")
cli("open", "data:text/html,<title>B</title><p>page B text</p>")

pid, fd = pty.fork()
if pid == 0:
    os.execve(BIN, [BIN, "--owner", OWNER, "view"], env)
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))


screen = bytearray()


def pump(seconds):
    end = time.time() + seconds
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                screen.extend(os.read(fd, 1 << 16))
            except OSError:
                return False
    return True


def last_status():
    """Text of the most recent toolbar status (messages contain these words)."""
    import re
    text = re.sub(rb"\x1b(\[[0-9;?<]*[a-zA-Z]|_G[^\x1b]*\x1b\\|\][^\x07]*\x07)", b"", bytes(screen)).decode("utf8", "replace")
    hits = re.findall(r"(error[^\u2715]{0,160}|\u2713 [^\u2715]{0,80}|view lost[^\u2715]{0,120})", text)
    return hits[-3:]


def last_status_text():
    """Everything the view has drawn, escapes stripped."""
    import re
    return re.sub(rb"\x1b(\[[0-9;?<]*[a-zA-Z]|_G[^\x1b]*\x1b\\|\][^\x07]*\x07)", b"", bytes(screen)).decode("utf8", "replace")


def click(col, row):
    os.write(fd, f"\x1b[<0;{col + 1};{row + 1}M".encode())
    os.write(fd, f"\x1b[<0;{col + 1};{row + 1}m".encode())
    pump(2.5)


pump(4)  # detection timeout, attach, first frames

click(2, 0)
check("back", url().startswith("data:text/html,<title>A"), url())
click(6, 0)
check("forward", url().startswith("data:text/html,<title>B"), url())
cli("eval", "window.__mark = 1")
click(10, 0)
check("reload", cli("eval", "window.__mark === undefined") is True)

click(30, 0)
os.write(fd, b"data:text/html,<title>C</title>typed\r")
pump(3)
check("address bar", url().startswith("data:text/html,<title>C"), url())

def key(b):
    os.write(fd, b)
    pump(2.5)


# Header, right of the address bar: screenshot, window, settings, 4 columns each, then a gap.
SHOT_COL, MODE_COL, SETTINGS_COL = COLS - 12, COLS - 8, COLS - 4

cli("eval", "getSelection().selectAllChildren(document.body)")
before = calls()
key(b"\x07")  # ctrl+g
check("send page", "hc send t99 [herdr-web-browser] page" in calls()[len(before):], calls()[len(before):][-200:])
before = calls()
key(b"\x13")  # ctrl+s
check("send selection", "hc send t99 [herdr-web-browser] selection" in calls()[len(before):])
before = calls()
click(SHOT_COL, 0)
check("screenshot", "hc send t99 [herdr-web-browser] screenshot" in calls()[len(before):])

before = calls()
click(SETTINGS_COL, 0)
check("settings", "herdr-app do mod.open --name herdr-web-browser-settings" in calls()[len(before):] or "install-agents" in last_status_text(), calls()[len(before):][-200:])

mine = state()["tabs"][OWNER]
key(b"\x0e")  # ctrl+n
check("next tab", state()["tabs"][OWNER] != mine)
key(b"\x10")  # ctrl+p
check("previous tab", state()["tabs"][OWNER] == mine)

# Editing: a paste arrives whole, ctrl chords edit instead of typing their letter (#72).
cli("open", "data:text/html,<form onsubmit='window.sent=(window.sent||0)+1;return false'>"
    "<textarea id=t></textarea><input id=i></form><p id=p>copy me</p>")
cli("eval", "t.focus()")
key(b"\x1b[200~one\ntwo\x1b[201~")
check("paste keeps line breaks", cli("eval", "t.value") == "one\ntwo", cli("eval", "t.value"))
cli("eval", "i.focus(); i.value = 'hello big world'")
key(b"\x17")  # ctrl+w
check("ctrl+w deletes a word", cli("eval", "i.value") == "hello big ", cli("eval", "i.value"))
key(b"\x15")  # ctrl+u
check("ctrl+u deletes to line start", cli("eval", "i.value") == "", cli("eval", "i.value"))
key(b"\x1b[200~line one\nline two\x1b[201~")
check("paste into an input doesn't submit", cli("eval", "!window.sent && i.value.startsWith('line one')"), cli("eval", "i.value"))
key(b"\x01x")  # ctrl+a, then type over it
check("ctrl+a selects all", cli("eval", "i.value") == "x", cli("eval", "i.value"))

cli("eval", "getSelection().selectAllChildren(p)")
mark = len(screen)
key(b"\x03")  # ctrl+c
import base64
check("ctrl+c copies the selection (OSC 52)", b"\x1b]52;c;" + base64.b64encode(b"copy me") in screen[mark:], bytes(screen[mark:])[-120:])


# Dialogs: shown in the address bar, answered with Enter / Esc; the page is frozen till then.
def strip(b):
    import re
    return re.sub(rb"\x1b(\[[0-9;?<]*[a-zA-Z]|_G[^\x1b]*\x1b\\|\][^\x07]*\x07)", b"", bytes(b)).decode("utf8", "replace")


def dialog_shows(text, wait=5):
    """Drawn since `mark`: frames are text too, so a tail of the screen can miss it."""
    end = time.time() + wait
    while text not in strip(screen[mark:]) and time.time() < end:
        pump(0.2)
    return text in strip(screen[mark:])


mark = len(screen)
cli("eval", "setTimeout(() => alert('hello there'), 0)")
pump(1.5)
check("alert shows", dialog_shows("hello there · Enter to close"))
key(b"\r")
check("alert answered", cli("eval", "1 + 1") == 2)
for answer, want in [(b"\r", True), (b"\x1b", False)]:
    mark = len(screen)
    cli("eval", "setTimeout(() => { window.r = confirm('sure?') }, 0)")
    pump(1.5)
    check("confirm shows", dialog_shows("sure? · Enter OK · Esc cancel"), strip(screen[mark:])[-300:])
    key(answer)
    check(f"confirm answered {want}", cli("eval", "window.r") is want, cli("eval", "window.r"))
cli("eval", "setTimeout(() => { window.r = prompt('name?', 'ad') }, 0)")
pump(1.5)
key(b"\x1b[Fa\r")  # end, type, enter
check("prompt answered", cli("eval", "window.r") == "ada", cli("eval", "window.r"))

# A key the page answers with alert(): the view mustn't wait on that key's reply.
cli("eval", "i.focus(); i.onkeydown = e => { if (e.key === 'q') alert('from a key') }")
mark = len(screen)
key(b"q")
check("alert from a key shows", dialog_shows("from a key"))
start = time.time()
key(b"\r")
check("alert from a key answered", cli("eval", "2 + 2") == 4 and time.time() - start < 10)

# Leaving a page that asks first: Esc stays, Enter leaves.
cli("open", "data:text/html,<title>D</title><input id=i autofocus><script>onbeforeunload = e => { e.preventDefault(); return '' }</script>")
pump(1)
key(b"x")  # pages may only ask after the user did something
for answer, stays in [(b"\x1b", True), (b"\r", False)]:
    mark = len(screen)
    key(b"\x0c")  # ctrl+l
    os.write(fd, b"data:text/html,<title>E</title>left\r")
    pump(2)
    check("leave check shows", dialog_shows("Leave this page?"))
    key(answer)
    pump(1)
    check("leave check stays" if stays else "leave check leaves", url().startswith("data:text/html,<title>D") == stays, url())

# An agent command the page answers with a dialog fails at once and names it (not a 30s
# timeout); `dialog` shows and answers it.
cli("open", "data:text/html,<title>F</title><button id=b onclick=\"window.r = confirm('go on?')\">b</button>")
pump(1)
start = time.time()
err = cli_fails("click", "#b") or ""
check("a click that opens a confirm says so", 'confirm "go on?"' in err and time.time() - start < 10, err)
start = time.time()
err = cli_fails("text") or ""
check("commands fail at once while it's open", "dialog accept" in err and time.time() - start < 5, err)
row = next((t for t in cli("tabs") if t["owner"] == OWNER), {})
check("tabs shows the open dialog", (row.get("dialog") or {}).get("message") == "go on?", row)
check("dialog shows it", (cli("dialog")["dialog"] or {}).get("type") == "confirm")
check("dialog dismiss answers it", cli("dialog", "dismiss")["accepted"] is False and cli("eval", "window.r") is False)
cli("eval", "setTimeout(() => { window.r = prompt('who?') }, 100)")
time.sleep(0.5)
cli("dialog", "accept", "grace")
check("dialog accept answers a prompt", cli("eval", "window.r") == "grace", cli("eval", "window.r"))

# A <select>: Chrome's own option list is a popup outside the page the view can't show, so
# the view draws one in the page. Big, at the top, so a cell near the top-left hits it.
cli("open", "data:text/html,<select id=s style='display:block;width:100vw;height:25vh;margin:0'>"
    "<option>apple</option><option disabled>banana</option><option>cherry</option></select>"
    "<script>window.changes = []; s.onchange = () => changes.push(s.value)</script>")
pump(1)
popover = "document.documentElement.lastElementChild.matches(':popover-open')"
click(10, 3)
check("select opens the in-page list", cli("eval", popover) is True and cli("eval", "s.matches(':open')") is False)
key(b"\x1b[B\r")  # down skips the disabled option, enter picks
check("select picks with keys", cli("eval", "changes.join()") == "cherry", cli("eval", "changes.join()"))
click(10, 3)
key(b"\x1b")
check("esc closes the list", cli("eval", popover) is False and cli("eval", "s.value") == "cherry")

# Pops a real Chrome window up over whatever you're doing, so only on request.
if os.environ.get("E2E_WINDOW"):
    click(MODE_COL, 0)
    pump(6)
    check("mode switch", state()["mode"] == "headed", state().get("mode"))
    click(MODE_COL, 0)
    pump(6)
    check("mode switch back", state()["mode"] == "headless", state().get("mode"))

os.write(fd, b"\x11")  # ctrl+q
done = 0
for _ in range(25):  # up to 5s: a loaded machine can take more than a second to quit
    pump(0.2)
    done, status = os.waitpid(pid, os.WNOHANG)
    if done == pid:
        break
check("close", done == pid)
if done != pid:
    os.kill(pid, 9)

# A dialog that opens while no view watches: a view opened later still shows and answers it
# (through the dialog keeper; the view's own session never heard of it).
cli("eval", "setTimeout(() => { window.r = prompt('later?', 'x') }, 100)")
time.sleep(0.5)
err = cli_fails("text") or ""
check("a dialog with no view open blocks commands at once", 'prompt "later?"' in err, err)
pid, fd = pty.fork()
if pid == 0:
    os.execve(BIN, [BIN, "--owner", OWNER, "view"], env)
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
mark = len(screen)
pump(3)
check("a view opened later shows it", dialog_shows("later?"), strip(screen[mark:])[-300:])
key(b"\x1b[Fy\r")  # end, type, enter
check("a view opened later answers it", cli("eval", "window.r") == "xy", cli("eval", "window.r"))
os.write(fd, b"\x11")
for _ in range(25):
    pump(0.2)
    if os.waitpid(pid, os.WNOHANG)[0] == pid:
        break
else:
    os.kill(pid, 9)

# Closing a tab closes the live view on it, rather than the view opening a fresh one.
pid, fd = pty.fork()
if pid == 0:
    os.execve(BIN, [BIN, "--owner", OWNER, "view"], env)
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
pump(4)
cli("close")
pump(3)
done, status = os.waitpid(pid, os.WNOHANG)
check("close command ends the view", done == pid and OWNER not in state()["tabs"], state()["tabs"])
if done != pid:
    os.kill(pid, 9)

# --close-on-exit: the last view out closes the page; a view still open keeps it.
def spawn_view(*args):
    vpid, vfd = pty.fork()
    if vpid == 0:
        os.execve(BIN, [BIN, "--owner", OWNER, "view", *args], env)
    fcntl.ioctl(vfd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    return vpid, vfd


def drain(fds, seconds):
    """Read every view's output: a view whose writes block can't quit."""
    end = time.time() + seconds
    while time.time() < end:
        r, _, _ = select.select(fds, [], [], 0.05)
        for f in r:
            try:
                os.read(f, 1 << 16)
            except OSError:
                pass


def gone(vpid, fds, wait=5):
    end = time.time() + wait
    while time.time() < end:
        if os.waitpid(vpid, os.WNOHANG)[0] == vpid:
            return True
        drain(fds, 0.2)
    os.kill(vpid, 9)
    os.waitpid(vpid, 0)
    return False


def owner_tab():
    return state()["tabs"].get(OWNER)


a, afd = spawn_view("--close-on-exit")
b, bfd = spawn_view()
drain([afd, bfd], 4)
tab = owner_tab()
row = next((t for t in cli("tabs") if t["owner"] == OWNER), {})
check("tabs counts the views on a tab", row.get("views") == 2, row)
os.write(afd, b"\x11")  # ctrl+q
check("close-on-exit view quits", gone(a, [afd, bfd]))
check("close-on-exit keeps a page another view shows", tab and owner_tab() == tab, state()["tabs"])
os.write(bfd, b"\x11")
check("a view without the flag quits", gone(b, [bfd]))
check("a view without the flag keeps the page", owner_tab() == tab, state()["tabs"])

c, cfd = spawn_view("--close-on-exit")
drain([cfd], 4)
os.write(cfd, b"\x11")
check("close-on-exit view quits alone", gone(c, [cfd]))
check("close-on-exit closes the page", owner_tab() is None, state()["tabs"])
check("tabs shows no views once they've gone", all(t["views"] == 0 for t in cli("tabs")), cli("tabs"))

# A pane closing (hangup) closes its tab, but not while another view still shows it.
d, dfd = spawn_view()
e, efd = spawn_view()
drain([dfd, efd], 4)
tab = owner_tab()
os.kill(d, signal.SIGHUP)
check("hangup ends the view", gone(d, [dfd, efd]))
check("hangup keeps a page another view shows", tab and owner_tab() == tab, state()["tabs"])
os.kill(e, signal.SIGHUP)
check("last view's hangup ends it", gone(e, [efd]))
check("last view's hangup closes the page", owner_tab() is None, state()["tabs"])

# A view killed outright leaves its lock file behind, unheld: it doesn't count as open.
x, xfd = spawn_view()
y, yfd = spawn_view("--close-on-exit")
drain([xfd, yfd], 4)
os.kill(x, signal.SIGKILL)
os.waitpid(x, 0)
os.write(yfd, b"\x11")
check("close-on-exit view quits after a crashed one", gone(y, [yfd]))
check("a crashed view doesn't keep the page", owner_tab() is None, state()["tabs"])
check("lock files are cleared", os.listdir(os.path.join(tmp, "state", "views")) == [], os.listdir(os.path.join(tmp, "state", "views")))

cli("stop")
def keeper_running():
    """The keeper holds its lock file for as long as it runs."""
    try:
        with open(os.path.join(tmp, "state", "dialogs", "keeper.lock"), "a") as f:
            fcntl.flock(f, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return False
    except BlockingIOError:
        return True


end = time.time() + 5
while keeper_running() and time.time() < end:
    time.sleep(0.2)
check("the dialog keeper goes with the browser", not keeper_running())
if failures:
    print("view said:", last_status())
print(f"\n{len(failures)} failed" if failures else "\nall passed")
sys.exit(1 if failures else 0)
