//! Live browser view in a terminal pane (herdr desktop and the herdr TUI): CDP
//! screencast frames drawn by `render`, an address bar with clickable buttons, and
//! mouse and keys forwarded to the page.

use crate::agent::{self, SendKind};
use crate::cdp::Cdp;
use crate::emulation::Emulation;
use crate::icons::{self, Icon, Rgb};
use crate::render::{self, Cells, IMAGE_ID, Renderer, SYNC_OFF, SYNC_ON};
use crate::state::{self, Config, Mode};
use crate::{R, chrome, page};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use crossterm::{cursor, execute, queue, terminal};
use serde_json::{Value, json};
use std::io::{Write, stdout};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

const SELECT_JS: &str = include_str!("js/select.js");

enum Msg {
    Frame {
        data: String,
        w: f64,
        h: f64,
    },
    Gone(String),
    Said(String),
    /// The page opened `alert`, `confirm`, `prompt` or a "leave this page?" check.
    Dialog(Dialog),
    /// It closed: answered here, in Chrome's window, or by the page navigating away.
    DialogClosed,
    /// A background navigation finished: show the new address and title.
    Navigated,
}

/// An open JavaScript dialog. The page is frozen until it's answered: Chrome holds every
/// script, and every input or navigation call, behind it.
#[derive(Debug, Clone, PartialEq)]
struct Dialog {
    kind: String,
    message: String,
    /// `prompt`'s answer, edited in the address field.
    input: Option<UrlEdit>,
}

impl Dialog {
    fn from_event(p: &Value) -> Dialog {
        let kind = p["type"].as_str().unwrap_or("alert").to_string();
        let message = one_line(p["message"].as_str().unwrap_or(""));
        let input = (kind == "prompt").then(|| UrlEdit::new(p["defaultPrompt"].as_str().unwrap_or("")));
        Dialog { kind, message, input }
    }

    /// What the address field shows: the question, then the keys that answer it.
    fn label(&self) -> String {
        let m = &self.message;
        match self.kind.as_str() {
            "beforeunload" => "Leave this page? Changes may not be saved · Enter leave · Esc stay".into(),
            "confirm" => format!("{m} · Enter OK · Esc cancel"),
            "prompt" if m.is_empty() => "Enter OK · Esc cancel: ".into(),
            "prompt" => format!("{m}: "),
            _ => format!("{m} · Enter to close"),
        }
    }

    /// Enter accepts (with `prompt`'s text), Esc declines, anything else is typing.
    fn key(&mut self, k: KeyEvent) -> Option<(bool, String)> {
        match &mut self.input {
            Some(e) => match e.key(k) {
                Edit::Go(text) => Some((true, text)),
                Edit::Cancel => Some((false, String::new())),
                Edit::Editing => None,
            },
            None => match k.code {
                KeyCode::Enter => Some((true, String::new())),
                KeyCode::Esc => Some((false, String::new())),
                _ => None,
            },
        }
    }
}

/// Text for a one-line field: line breaks become spaces, other control characters go.
fn one_line(s: &str) -> String {
    let joined = s.split(['\r', '\n']).map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    joined.chars().filter(|c| !c.is_control()).collect()
}

/// What a stream shows: the page's emulated viewport (CSS px, headless only) and the
/// largest frame wanted (device px; small for half blocks, which can't use more).
#[derive(Debug, Clone, PartialEq)]
struct StreamSize {
    viewport: (u32, u32),
    dpr: f64,
    max_frame: (u32, u32),
    /// JPEG frames for `KittyStream` (cheap for Chrome to encode); else PNG.
    jpeg: bool,
    /// The tab's own emulated viewport or device, which replaces the pane's size, headed too.
    emu: Option<Emulation>,
    /// Browser-style zoom: the page lays out in fewer, larger CSS px. Headed too when not 1.
    zoom: f64,
}

impl StreamSize {
    fn zoomed(self, z: f64) -> StreamSize {
        let viewport = ((self.viewport.0 as f64 / z).round() as u32, (self.viewport.1 as f64 / z).round() as u32);
        StreamSize { viewport, dpr: self.dpr * z, zoom: z, ..self }
    }

    /// The emulated screen, shrunk to fit the frames this pane can show.
    fn emulating(self, e: Emulation) -> StreamSize {
        let full = (e.width as f64 * e.dpr, e.height as f64 * e.dpr);
        let fit = (self.max_frame.0 as f64 / full.0).min(self.max_frame.1 as f64 / full.1).min(1.0);
        StreamSize {
            viewport: (e.width, e.height),
            dpr: e.dpr,
            max_frame: ((full.0 * fit).round() as u32, (full.1 * fit).round() as u32),
            jpeg: self.jpeg,
            emu: Some(e),
            zoom: 1.0,
        }
    }
}

/// Narrowest page layout for the octant view: below this, sites switch to phone layouts.
const OCTANT_MIN_CSS_W: f64 = 640.0;

/// Octants show 2x4 square pixels a cell (cells are about twice as tall as wide), so lay the
/// page out at 2 CSS px a pixel: body text is ~8 pixels tall and stays legible, where a
/// screen-sized layout squeezed into the pane makes it 2. Narrow panes keep a 640 px layout.
fn octant_stream_size(cols: u16, rows: u16, jpeg: bool) -> StreamSize {
    let (pw, ph) = (cols.max(1) as f64 * 2.0, rows.max(1) as f64 * 4.0);
    let css_per_px = (OCTANT_MIN_CSS_W / pw).max(2.0);
    let viewport = ((pw * css_per_px).round() as u32, (ph * css_per_px).round() as u32);
    StreamSize { viewport, dpr: 1.0, max_frame: viewport, jpeg, emu: None, zoom: 1.0 }
}

/// Screencast `target` on its own connection until `stop`; acks every frame. Also watches for
/// JavaScript dialogs and answers them from `answers`: Chrome only takes the answer from a
/// session that had the Page domain on when the dialog opened, and the view's own connection
/// may be the one stuck waiting behind it.
fn stream(url: String, target: String, size: StreamSize, headless: bool, tx: Sender<Msg>, answers: Receiver<(bool, String)>, stop: Arc<AtomicBool>) {
    let run = || -> R<()> {
        let mut c = Cdp::connect(&url)?;
        let r = c.call("Target.attachToTarget", json!({ "targetId": target, "flatten": true }), None)?;
        let sid = r["sessionId"].as_str().ok_or("no session")?.to_string();
        // A dialog that opened while no view watched this tab holds up Page.enable and the
        // rest, and only the dialog keeper can answer it: show it from the keeper's note.
        let mut shown = false;
        while let Some(d) = crate::dialogs::open(&target) {
            if !shown && tx.send(Msg::Dialog(Dialog::from_event(&d))).is_err() {
                return Ok(());
            }
            shown = true;
            if stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            if let Ok((accept, text)) = answers.recv_timeout(Duration::from_millis(100))
                && let Err(e) = crate::dialogs::answer(&target, accept, &text)
            {
                let _ = tx.send(Msg::Said(format!("error: {e}")));
            }
        }
        if shown {
            let _ = tx.send(Msg::DialogClosed);
        }
        let overrides = size.emu.is_some() || headless || size.zoom != 1.0;
        let apply = |c: &mut Cdp| -> R<()> {
            if let Some(e) = &size.emu {
                e.apply(c, &sid)?;
            } else if overrides {
                // Session-scoped: the page gets the pane's size only while this view watches it.
                c.call(
                    "Emulation.setDeviceMetricsOverride",
                    json!({ "width": size.viewport.0, "height": size.viewport.1, "deviceScaleFactor": size.dpr, "mobile": false }),
                    Some(&sid),
                )?;
            }
            Ok(())
        };
        let screencast = |c: &mut Cdp| -> R<Value> {
            c.call(
                "Page.startScreencast",
                json!({
                    "format": if size.jpeg { "jpeg" } else { "png" },
                    "quality": 90,
                    "maxWidth": size.max_frame.0,
                    "maxHeight": size.max_frame.1,
                    "everyNthFrame": 1,
                }),
                Some(&sid),
            )
        };
        apply(&mut c)?;
        // Before the screencast: a frame read past while waiting for a reply goes unacked,
        // and Chrome sends no more until it is.
        c.call("Page.enable", json!({}), Some(&sid))?;
        // Native <select> popups draw outside the page, so the view would never show them: a
        // stand-in list drawn in the page. Old Chrome without runImmediately still streams.
        let _ = c.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": SELECT_JS, "worldName": "herdr-web-browser-select", "runImmediately": true }),
            Some(&sid),
        );
        screencast(&mut c)?;
        let mut reapplied = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            while let Ok((accept, text)) = answers.try_recv() {
                // Not `call`: the reply can trail frames that need acking.
                c.send("Page.handleJavaScriptDialog", json!({ "accept": accept, "promptText": text }), Some(&sid))?;
            }
            let Some(m) = c.next_message(Duration::from_millis(50))? else { continue };
            match m["method"].as_str() {
                Some("Page.javascriptDialogOpening") => {
                    if tx.send(Msg::Dialog(Dialog::from_event(&m["params"]))).is_err() {
                        return Ok(());
                    }
                }
                Some("Page.javascriptDialogClosed") => {
                    let _ = tx.send(Msg::DialogClosed);
                }
                Some("Page.screencastFrame") => {
                    let p = &m["params"];
                    c.send("Page.screencastFrameAck", json!({ "sessionId": p["sessionId"] }), Some(&sid))?;
                    let msg = Msg::Frame {
                        data: p["data"].as_str().unwrap_or_default().to_string(),
                        w: p.pointer("/metadata/deviceWidth").and_then(Value::as_f64).unwrap_or(size.viewport.0 as f64),
                        h: p.pointer("/metadata/deviceHeight").and_then(Value::as_f64).unwrap_or(size.viewport.1 as f64),
                    };
                    // If something else drops the override (another client's session ending),
                    // frames come at the bare headless window's size: put it back, at most once
                    // a second. Frame metadata is the page's real size; `screen` and `outerWidth`
                    // clamp to the window, so sizes bigger than it looked lost. Chrome ignores a
                    // repeat of a session's own values, hence the clear first.
                    if let Msg::Frame { w, h, .. } = &msg
                        && overrides
                        && (w.round() as u32, h.round() as u32) != size.viewport
                        && reapplied.elapsed() > Duration::from_secs(1)
                    {
                        reapplied = Instant::now();
                        c.call("Emulation.clearDeviceMetricsOverride", json!({}), Some(&sid))?;
                        apply(&mut c)?;
                        // A static page paints nothing new after the fix, so ask for a fresh frame.
                        c.call("Page.stopScreencast", json!({}), Some(&sid))?;
                        screencast(&mut c)?;
                    }
                    if tx.send(msg).is_err() {
                        return Ok(());
                    }
                }
                Some("Target.detachedFromTarget" | "Inspector.detached") => return Err("tab closed".into()),
                _ => {}
            }
        }
        Ok(())
    };
    if let Err(e) = run() {
        let _ = tx.send(Msg::Gone(e.to_string()));
    }
}

/// Address-bar editing. Starts with the whole URL selected, like a browser:
/// typing replaces the selection, an arrow key or click drops it; shift+arrows,
/// drag, double-click (word) and triple-click (all) select.
#[derive(Debug, Clone, PartialEq)]
pub struct UrlEdit {
    buf: Vec<char>,
    cur: usize,
    /// Selection runs from here to `cur`.
    anchor: Option<usize>,
}

/// URL separators: word boundaries for double-click and ctrl+w.
const URL_SEPS: &str = "/ .?&=#:";

#[derive(Debug, PartialEq)]
pub enum Edit {
    Editing,
    Go(String),
    Cancel,
}

impl UrlEdit {
    pub fn new(url: &str) -> UrlEdit {
        let buf: Vec<char> = url.chars().collect();
        UrlEdit { cur: buf.len(), anchor: (!buf.is_empty()).then_some(0), buf }
    }

    fn selection(&self) -> Option<std::ops::Range<usize>> {
        let a = self.anchor.filter(|&a| a != self.cur)?;
        Some(a.min(self.cur)..a.max(self.cur))
    }

    /// Delete the selection, if any; true when something was selected.
    fn take_selection(&mut self) -> bool {
        let sel = self.selection();
        self.anchor = None;
        let Some(r) = sel else { return false };
        self.cur = r.start;
        self.buf.drain(r);
        true
    }

    /// Move the cursor; shift extends the selection, otherwise it's dropped.
    fn move_to(&mut self, to: usize, shift: bool) {
        self.anchor = if shift { self.anchor.or(Some(self.cur)) } else { None };
        self.cur = to.min(self.buf.len());
    }

    pub fn key(&mut self, k: KeyEvent) -> Edit {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        match k.code {
            KeyCode::Esc => return Edit::Cancel,
            KeyCode::Enter => return Edit::Go(self.text()),
            KeyCode::Char('a') if ctrl => self.move_to(0, false),
            KeyCode::Char('e') if ctrl => self.move_to(self.buf.len(), false),
            KeyCode::Char('u') if ctrl => {
                if !self.take_selection() {
                    self.buf.drain(..self.cur);
                    self.cur = 0;
                }
            }
            KeyCode::Char('w') if ctrl => {
                if !self.take_selection() {
                    let end = self.cur;
                    while self.cur > 0 && self.buf[self.cur - 1] == ' ' {
                        self.cur -= 1;
                    }
                    while self.cur > 0 && !URL_SEPS.contains(self.buf[self.cur - 1]) {
                        self.cur -= 1;
                    }
                    self.buf.drain(self.cur..end);
                }
            }
            KeyCode::Char(c) if !ctrl => {
                self.take_selection();
                self.buf.insert(self.cur, c);
                self.cur += 1;
            }
            KeyCode::Backspace => {
                if !self.take_selection() && self.cur > 0 {
                    self.cur -= 1;
                    self.buf.remove(self.cur);
                }
            }
            KeyCode::Delete => {
                if !self.take_selection() && self.cur < self.buf.len() {
                    self.buf.remove(self.cur);
                }
            }
            KeyCode::Left => self.move_to(self.cur.saturating_sub(1), shift),
            KeyCode::Right => self.move_to(self.cur + 1, shift),
            KeyCode::Home => self.move_to(0, shift),
            KeyCode::End => self.move_to(self.buf.len(), shift),
            _ => {}
        }
        Edit::Editing
    }

    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }

    /// Pasted text replaces the selection, like a typed character.
    pub fn insert(&mut self, s: &str) {
        self.take_selection();
        for c in s.chars() {
            self.buf.insert(self.cur, c);
            self.cur += 1;
        }
    }

    fn selected_text(&self) -> Option<String> {
        self.selection().map(|r| self.buf[r].iter().collect())
    }

    /// First visible char so the cursor stays inside a `width`-wide field.
    fn scroll(&self, width: usize) -> usize {
        (self.cur + 1).saturating_sub(width.max(1))
    }

    /// Click at field column `col`: 1 places the cursor, 2 selects the word, 3 everything.
    pub fn click(&mut self, col: usize, width: usize, clicks: u8) {
        let at = (self.scroll(width) + col).min(self.buf.len());
        match clicks {
            1 => self.move_to(at, false),
            2 => {
                let sep = |i: usize| URL_SEPS.contains(self.buf[i]);
                let (mut a, mut b) = (at, at);
                if at < self.buf.len() && sep(at) {
                    b += 1; // on a separator: just that character
                } else {
                    while a > 0 && !sep(a - 1) {
                        a -= 1;
                    }
                    while b < self.buf.len() && !sep(b) {
                        b += 1;
                    }
                }
                (self.anchor, self.cur) = (Some(a), b);
            }
            _ => (self.anchor, self.cur) = (Some(0), self.buf.len()),
        }
    }

    /// Drag to field column `col`, extending the selection from where it started.
    pub fn drag(&mut self, col: usize, width: usize) {
        let at = self.scroll(width) + col;
        self.move_to(at, true);
    }
}

/// Output for the writer thread. Frames are large (hundreds of KB), so writing them
/// on the main loop would make keys, clicks and scrolling wait behind every frame.
enum Out {
    Bytes(Vec<u8>),
    /// `raw`: draw with `KittyStream` (only the changed box); `full`: a whole frame, the screen was cleared.
    Frame {
        pre: Vec<u8>,
        b64: String,
        cols: u16,
        img_cols: u16,
        rows: u16,
        /// First column: frames narrower than the pane are centred.
        left: u16,
        renderer: Renderer,
        raw: bool,
        full: bool,
    },
}

/// Write output in order, but when frames pile up show only the newest. Owns the Kitty
/// double-buffer flip so a dropped frame can't make the next one replace the visible image.
fn spawn_writer() -> (Sender<Out>, std::thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::channel::<Out>();
    let handle = std::thread::spawn(move || {
        let mut flip = false;
        let mut raw_frames = render::KittyStream::default();
        while let Ok(first) = rx.recv() {
            let mut batch = vec![first];
            batch.extend(rx.try_iter());
            let newest = batch.iter().rposition(|o| matches!(o, Out::Frame { .. }));
            // A skipped frame may have been the whole one the screen needed after a clear.
            let any_full = batch.iter().any(|o| matches!(o, Out::Frame { full: true, .. }));
            let mut buf = Vec::new();
            for (i, item) in batch.into_iter().enumerate() {
                match item {
                    Out::Bytes(b) => buf.extend_from_slice(&b),
                    Out::Frame { pre, b64, cols, img_cols, rows, left, renderer, raw, full } if Some(i) == newest => {
                        buf.extend_from_slice(SYNC_ON.as_bytes());
                        buf.extend_from_slice(&pre);
                        let drawn = match renderer {
                            Renderer::Kitty if raw => raw_frames.draw(&mut buf, &b64, img_cols, rows, full || any_full),
                            Renderer::Kitty => {
                                let (id, old) = if flip { (IMAGE_ID + 1, IMAGE_ID) } else { (IMAGE_ID, IMAGE_ID + 1) };
                                flip = !flip;
                                render::kitty_swap(&mut buf, &b64, id, old, img_cols, rows)
                            }
                            Renderer::Blocks => render::blocks(&mut buf, &b64, (left, PAGE_TOP), cols, rows),
                            Renderer::Octants => render::octants(&mut buf, &b64, (left, PAGE_TOP), cols, rows),
                        };
                        if drawn.is_err() {
                            buf.extend_from_slice(b"\x1b[0m");
                        }
                        buf.extend_from_slice(SYNC_OFF.as_bytes());
                    }
                    Out::Frame { .. } => {} // superseded by a newer frame
                }
            }
            let mut so = stdout().lock();
            if so.write_all(&buf).and_then(|_| so.flush()).is_err() {
                return;
            }
        }
    });
    (tx, handle)
}

struct Term;

impl Term {
    fn enter() -> R<Term> {
        terminal::enable_raw_mode()?;
        execute!(stdout(), terminal::EnterAlternateScreen, cursor::Hide, event::EnableMouseCapture)?;
        // A paste then arrives whole (Event::Paste), not as keys: a line break in it would be
        // Enter, submitting the form. The old Windows console can't, and keeps the keys.
        let _ = execute!(stdout(), event::EnableBracketedPaste);
        Ok(Term)
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        let mut out = stdout();
        render::kitty_clear(&mut out);
        for id in chrome_ids() {
            let _ = write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
        }
        let _ = execute!(out, event::DisableBracketedPaste);
        let _ = execute!(out, event::DisableMouseCapture, cursor::Show, terminal::LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

/// Chrome colors. On herdr desktop they come from its live theme (synced by the
/// `herdr-web-browser-theme` mod), so the view matches the panes around it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Palette {
    bar: Rgb,
    hover: Rgb,
    fg: Rgb,
    muted: Rgb,
    dim: Rgb,
    field: Rgb,
    field_fg: Rgb,
    selection: Rgb,
    ok: Rgb,
    err: Rgb,
}

impl Palette {
    /// herdr desktop's default dark look, for terminals without a synced theme.
    const DEFAULT: Palette = Palette {
        bar: (33, 37, 43),
        hover: (53, 57, 62),
        fg: (238, 238, 239),
        muted: (156, 158, 161),
        dim: (111, 113, 117),
        field: (52, 56, 61),
        field_fg: (238, 238, 239),
        selection: (50, 56, 68),
        ok: (97, 175, 239),
        err: (224, 108, 117),
    };

    fn from_theme(t: &Value) -> Palette {
        let d = Palette::DEFAULT;
        // The terminal's own background, so the bars blend into the pane's padding
        // instead of showing as darker strips; the field and hover sit slightly raised.
        let bar = color(t, "background", (0, 0, 0)).unwrap_or(d.bar);
        let field = color(t, "selected", bar).unwrap_or(d.field);
        Palette {
            bar,
            hover: color(t, "raised", bar).unwrap_or(d.hover),
            fg: color(t, "foreground", bar).unwrap_or(d.fg),
            muted: color(t, "muted", bar).unwrap_or(d.muted),
            dim: color(t, "dim", bar).unwrap_or(d.dim),
            field,
            field_fg: color(t, "foreground", field).unwrap_or(d.field_fg),
            selection: color(t, "selection", field).unwrap_or(d.selection),
            ok: color(t, "done", bar).unwrap_or(d.ok),
            err: color(t, "blocked", bar).unwrap_or(d.err),
        }
    }
}

/// `#rrggbb`, or `#rrggbbaa` blended over `base` (herdr's hover/border are translucent).
fn parse_hex(s: &str, base: Rgb) -> Option<Rgb> {
    let h = s.strip_prefix('#')?;
    let byte = |i: usize| u8::from_str_radix(h.get(i..i + 2)?, 16).ok();
    let (r, g, b) = (byte(0)?, byte(2)?, byte(4)?);
    let a = if h.len() == 8 { byte(6)? as f32 / 255.0 } else { 1.0 };
    let mix = |c: u8, b: u8| (c as f32 * a + b as f32 * (1.0 - a)).round() as u8;
    Some((mix(r, base.0), mix(g, base.1), mix(b, base.2)))
}

fn color(t: &Value, key: &str, base: Rgb) -> Option<Rgb> {
    parse_hex(t[key].as_str()?, base)
}

const ICON_BASE: u32 = 6000;
const ICON_HOVER_BASE: u32 = 6100;
const PILL_BASE: u32 = 6200;
const CAP_LEFT: u32 = 6300;
const CAP_RIGHT: u32 = 6301;

fn icon_index(icon: Icon) -> u32 {
    icons::ALL.iter().position(|x| *x == icon).unwrap_or(0) as u32
}

fn icon_id(icon: Icon, hovered: bool) -> u32 {
    if hovered { ICON_HOVER_BASE + icon_index(icon) } else { ICON_BASE + icon_index(icon) }
}

/// Every chrome image id, for deleting placements and cleanup.
fn chrome_ids() -> Vec<u32> {
    let mut ids: Vec<u32> = icons::ALL.iter().flat_map(|i| [icon_id(*i, false), icon_id(*i, true), PILL_BASE + icon_index(*i)]).collect();
    ids.extend([CAP_LEFT, CAP_RIGHT]);
    ids
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    Back,
    Forward,
    Reload,
    Field,
    TabPrev,
    TabNext,
    SendPage,
    SendSelection,
    SendElement,
    Screenshot,
    Mode,
    Settings,
    Quit,
}

#[derive(Debug, Clone, Copy)]
struct Hit {
    row: u16,
    x0: u16,
    x1: u16,
    act: Act,
}

/// A chrome image slot: (col, row, image id, width in text columns).
type Slot = (u16, u16, u32, u16);

/// One chrome row being painted, with its clickable spans and icon slots.
struct Line {
    buf: Vec<u8>,
    row: u16,
    col: u16,
    hover: Option<(u16, u16)>,
    hits: Vec<Hit>,
    pal: Palette,
    /// Draw icons as Kitty images (else glyphs).
    images: bool,
    /// (col, row, icon, hovered) for each image slot.
    icons: Vec<Slot>,
}

impl Line {
    fn new(row: u16, hover: Option<(u16, u16)>, pal: Palette, images: bool) -> Line {
        let mut buf = Vec::new();
        let _ = queue!(buf, cursor::MoveTo(0, row));
        Line { buf, row, col: 0, hover, hits: Vec::new(), pal, images, icons: Vec::new() }
    }

    fn text(&mut self, s: &str, fg: Rgb, bg: Rgb) {
        let _ = write!(self.buf, "\x1b[38;2;{};{};{}m\x1b[48;2;{};{};{}m{s}", fg.0, fg.1, fg.2, bg.0, bg.1, bg.2);
        self.col += s.chars().count() as u16;
    }

    fn hovered(&self, x0: u16, x1: u16) -> bool {
        self.hover.is_some_and(|(c, r)| r == self.row && (x0..x1).contains(&c))
    }

    /// A borderless herdr-style icon button (4 columns) with a hover highlight;
    /// its name shows in the address bar while hovered.
    fn button(&mut self, icon: Icon, act: Act) {
        let x0 = self.col;
        let hot = self.hovered(x0, x0 + 4);
        if self.images {
            // Hovered: one rounded pill image over all 4 cells; else the bare icon.
            if hot {
                self.icons.push((x0, self.row, PILL_BASE + icon_index(icon), 4));
            } else {
                self.icons.push((x0 + 1, self.row, icon_id(icon, false), 2));
            }
            self.text("    ", self.pal.fg, self.pal.bar);
            self.hits.push(Hit { row: self.row, x0, x1: self.col, act });
            return;
        }
        let (fg, bg) = if hot { (self.pal.fg, self.pal.hover) } else { (self.pal.muted, self.pal.bar) };
        self.text(" ", fg, bg);
        {
            self.text(&format!("{} ", icon.glyph()), fg, bg);
        }
        self.text(" ", fg, bg);
        self.hits.push(Hit { row: self.row, x0, x1: self.col, act });
    }

    fn gap(&mut self) {
        self.text(" ", self.pal.fg, self.pal.bar);
    }

    fn fill(&mut self, to: u16) {
        if to > self.col {
            self.text(&" ".repeat((to - self.col) as usize), self.pal.fg, self.pal.bar);
        }
    }

    fn finish(mut self) -> (Vec<u8>, Vec<Hit>, Vec<Slot>) {
        self.buf.extend_from_slice(b"\x1b[0m");
        (self.buf, self.hits, self.icons)
    }
}

fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// A running screencast; stopping joins it so its session's emulation can't
/// clear the next stream's (Chrome resets overrides when a session detaches).
struct Stream {
    target: String,
    size: StreamSize,
    /// Answers to the open dialog, for the stream thread to give Chrome.
    answers: Sender<(bool, String)>,
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl Stream {
    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.join();
    }
}

/// Header: a gap, back/forward/reload (4 columns each), a gap, then the address field.
const FIELD_START: u16 = 14;
/// First row of the page: the address bar, then an empty row so the site doesn't butt
/// against it (herdr places images on whole rows and ignores Kitty's pixel offsets).
const PAGE_TOP: u16 = 2;

struct View {
    cfg: Config,
    cells: Cells,
    renderer: Renderer,
    /// Frames as raw RGBA with only the changed box resent (render::KittyStream).
    /// ponytail: herdr desktop only, the one terminal where Kitty frame edits are verified;
    /// probe with `a=q` before enabling it for kitty/Ghostty/WezTerm.
    raw_frames: bool,
    owner: Option<String>,
    /// Tab shown when there is no owner.
    tab: Option<String>,
    page: Option<page::Page>,
    streaming: Option<Stream>,
    tx: Sender<Msg>,
    out: Sender<Out>,
    frame: Option<(f64, f64, u16, u16)>,
    /// Last frame received, redrawn after the screen is cleared.
    last_frame: Option<(String, f64, f64)>,
    /// Raw-frames path: when the last frame came in, and when a burst armed a heal (#63).
    frame_at: Option<Instant>,
    heal_armed: Option<Instant>,
    healed_at: Option<Instant>,
    /// Pane size the screen was last laid out for.
    laid_out: (u16, u16),
    /// Which of the two Kitty image ids holds the frame on screen.
    pal: Palette,
    /// Icons uploaded as Kitty images for the current palette.
    icons_ready: bool,
    /// Modification time of the synced theme file in use.
    theme_at: Option<std::time::SystemTime>,
    /// Chrome bytes as last written; redraw only on change.
    drawn: Vec<u8>,
    hits: Vec<Hit>,
    hover: Option<(u16, u16)>,
    /// Wheel events gathered from one input batch: (x, y, deltaY).
    wheel: Option<(f64, f64, f64)>,
    url: String,
    title: String,
    tabs: (usize, usize),
    mode: Mode,
    message: String,
    message_at: Instant,
    url_input: Option<UrlEdit>,
    /// A JavaScript dialog waiting for an answer; the page is frozen until then.
    dialog: Option<Dialog>,
    /// When, where, and the click count (1-3) of the last left press.
    last_click: (Instant, u16, u16, u8),
}

impl View {
    fn size() -> (u16, u16) {
        terminal::size().unwrap_or((80, 24))
    }

    fn area() -> (u16, u16) {
        let (c, r) = Self::size();
        // herdr desktop pads terminals on the left only (~14px); the right gets just the
        // leftover sliver. Leaving the last column empty roughly balances the page.
        // ponytail: ±4px of balance, exact centering needs the pane's pixel width.
        let inset = u16::from(std::env::var_os("HC_TERMINAL_ID").is_some());
        (c.saturating_sub(inset).max(1), r.saturating_sub(PAGE_TOP).max(1))
    }

    /// First column of a frame `c` columns wide, centring it when narrower than the pane.
    fn frame_left(c: u16) -> u16 {
        Self::area().0.saturating_sub(c) / 2
    }

    fn say(&mut self, msg: impl Into<String>) {
        self.message = msg.into();
        self.message_at = Instant::now();
    }

    /// (Re)attach to the tab this view shows: the owner's tab, else the chosen or focused one.
    fn attach(&mut self) -> R<()> {
        let tab_n = match (&self.owner, &self.tab) {
            (None, Some(id)) => {
                let mut c = Cdp::connect(&chrome::ensure(&self.cfg)?)?;
                page::page_targets(&mut c)?.iter().position(|t| &t.id == id).map(|i| i + 1)
            }
            _ => None,
        };
        let p = page::resolve_for_view(&self.cfg, tab_n, self.owner.is_some())?;
        self.tab = Some(p.tab.id.clone());
        self.page = Some(p);
        Ok(())
    }

    fn stream_size(&self) -> StreamSize {
        let pane = self.pane_stream_size();
        let tab = self.page.as_ref().map(|p| p.tab.id.as_str()).unwrap_or_default();
        let Ok(mut s) = state::load() else { return pane };
        match (s.emulation.remove(tab), s.zoom.remove(tab)) {
            (Some(e), _) => pane.emulating(e),
            (None, Some(z)) => pane.zoomed(z),
            (None, None) => pane,
        }
    }

    fn pane_stream_size(&self) -> StreamSize {
        let (c, r) = Self::area();
        if self.renderer == Renderer::Octants {
            return octant_stream_size(c, r, self.raw_frames);
        }
        let viewport = ((c as f64 * self.cells.w / self.cells.dpr) as u32, (r as f64 * self.cells.h / self.cells.dpr) as u32);
        let max_frame = match self.renderer {
            Renderer::Kitty => ((viewport.0 as f64 * self.cells.dpr) as u32, (viewport.1 as f64 * self.cells.dpr) as u32),
            // Two pixels per cell; 4x that leaves room for box-averaging.
            _ => (c as u32 * 4, r as u32 * 8),
        };
        StreamSize { viewport, dpr: self.cells.dpr, max_frame, jpeg: self.raw_frames, emu: None, zoom: 1.0 }
    }

    fn ensure_stream(&mut self) -> R<()> {
        if self.page.is_none() {
            self.attach()?;
        }
        // A new stream's session wouldn't know about the open dialog, and couldn't answer it.
        if self.dialog.is_some() && self.streaming.is_some() {
            return Ok(());
        }
        let target = self.page.as_ref().map(|p| p.tab.id.clone()).unwrap_or_default();
        let size = self.stream_size();
        if let Some(st) = &self.streaming
            && st.target == target
            && st.size == size
        {
            return Ok(());
        }
        let emulation_changed = self.streaming.as_ref().is_some_and(|st| st.size.emu != size.emu);
        if let Some(st) = self.streaming.take() {
            st.stop();
        }
        if emulation_changed && let Some(p) = self.page.as_mut() {
            match &size.emu {
                Some(e) => e.apply(&mut p.cdp, &p.session)?,
                None => crate::emulation::clear(&mut p.cdp, &p.session)?,
            }
        }
        let headless = state::load()?.mode == Some(Mode::Headless);
        // Hidden (background) tabs don't paint, so no frames. Headed, activating also
        // raises Chrome's window over herdr on every reattach, so leave it be there.
        if headless && let Some(p) = self.page.as_mut() {
            let _ = p.activate();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let (answers, answers_rx) = mpsc::channel();
        let (url, tx, s2, t2, sz) = (chrome::ensure(&self.cfg)?, self.tx.clone(), stop.clone(), target.clone(), size.clone());
        let thread = std::thread::spawn(move || stream(url, t2, sz, headless, tx, answers_rx, s2));
        self.streaming = Some(Stream { target, size, answers, stop, thread });
        Ok(())
    }

    fn reset(&mut self) {
        if let Some(st) = self.streaming.take() {
            st.stop();
        }
        self.page = None;
        self.dialog = None;
    }

    fn answer_dialog(&mut self, accept: bool, text: String) {
        if let Some(st) = &self.streaming {
            let _ = st.answers.send((accept, text));
        }
        self.dialog = None;
    }

    /// The owner's mapping can change underneath us (`herdr-web-browser tab n`).
    fn owner_moved(&self) -> bool {
        let (Some(o), Some(p)) = (&self.owner, &self.page) else { return false };
        state::load().ok().and_then(|s| s.tabs.get(o).cloned()).is_some_and(|id| id != p.tab.id)
    }

    fn refresh_header(&mut self) {
        // Scripts wait on an open dialog, so reading the title would too.
        if self.dialog.is_some() {
            return;
        }
        let Some(p) = self.page.as_mut() else { return };
        // Short, so a dialog that opens just now holds up the view briefly, not for 30s.
        let Ok(info) = p.cdp.eval(&p.session, "({ url: location.href, title: document.title })", Duration::from_secs(2)) else { return };
        let tabs = page::page_targets(&mut p.cdp).unwrap_or_default();
        self.tabs = (tabs.iter().position(|t| t.id == p.tab.id).map_or(0, |i| i + 1), tabs.len());
        self.mode = state::load().ok().and_then(|s| s.mode).unwrap_or_default();
        self.url = info["url"].as_str().unwrap_or("").to_string();
        let title = info["title"].as_str().unwrap_or("").to_string();
        if title != self.title {
            // The pane header (herdr desktop and TUI) shows the terminal title.
            let clean: String = title.chars().filter(|c| !c.is_control()).take(80).collect();
            let name = if clean.is_empty() { "Browser".to_string() } else { format!("Browser · {clean}") };
            self.write(format!("\x1b]2;{name}\x07").into_bytes());
        }
        self.title = title;
    }

    /// Right of the address bar: only the non-obvious state, Chrome popped out into a window.
    fn tag(&self) -> &'static str {
        if self.mode == Mode::Headed { " window " } else { "" }
    }

    fn images(&self) -> bool {
        self.renderer == Renderer::Kitty && self.icons_ready
    }

    /// Address field: (first inner column, inner width).
    fn field(&self) -> (u16, usize) {
        let cols = Self::size().0 as usize;
        let tag = self.tag().chars().count();
        // Caps (2), gap, tag, screenshot + window + settings buttons (12), trailing gap.
        (FIELD_START + 1, cols.saturating_sub(FIELD_START as usize + tag + 16).max(1))
    }

    fn header(&self) -> (Vec<u8>, Vec<Hit>, Vec<Slot>) {
        let cols = Self::size().0;
        let p = self.pal;
        let mut l = Line::new(0, self.hover, p, self.images());
        l.gap();
        l.button(Icon::Back, Act::Back);
        l.button(Icon::Forward, Act::Forward);
        l.button(Icon::Reload, Act::Reload);
        l.gap();
        let (start, width) = self.field();
        let x0 = l.col;
        let rounded = l.images;
        if rounded {
            l.icons.push((l.col, 0, CAP_LEFT, 1));
            l.text(" ", p.field_fg, p.bar);
        } else {
            l.text(" ", p.field_fg, p.field);
        }
        let editor = |l: &mut Line, e: &UrlEdit, width: usize| {
            let first = e.scroll(width);
            for i in 0..width {
                let idx = first + i;
                let ch = e.buf.get(idx).copied().unwrap_or(' ');
                let (fg, bg) = if idx == e.cur {
                    (p.field, p.field_fg) // block cursor
                } else if e.selection().is_some_and(|r| r.contains(&idx)) {
                    (p.field_fg, p.selection)
                } else {
                    (p.field_fg, p.field)
                };
                l.text(&ch.to_string(), fg, bg);
            }
        };
        match (&self.dialog, &self.url_input) {
            // A dialog has the field until it's answered: its question, then prompt's answer.
            (Some(d), _) => {
                let room = if d.input.is_some() { width / 2 } else { width };
                let label = clip(&d.label(), room);
                let used = label.chars().count();
                l.text(&label, p.fg, p.field);
                match &d.input {
                    Some(e) => editor(&mut l, e, width - used),
                    None => l.text(&" ".repeat(width - used), p.fg, p.field),
                }
            }
            (None, Some(e)) => editor(&mut l, e, width),
            (None, None) => {
                let (text, fg) = self.field_text(start, width);
                let shown = clip(&text, width);
                let pad = width - shown.chars().count();
                l.text(&format!("{shown}{}", " ".repeat(pad)), fg, p.field);
            }
        }
        if rounded {
            l.icons.push((l.col, 0, CAP_RIGHT, 1));
            l.text(" ", p.field_fg, p.bar);
        } else {
            l.text(" ", p.field_fg, p.field);
        }
        l.hits.push(Hit { row: 0, x0, x1: l.col, act: Act::Field });
        l.gap();
        l.text(self.tag(), p.dim, p.bar);
        // Send screenshot, plus the window button: the only way to pop Chrome out.
        // Tabs, page/selection sends and quit stay on their ctrl+ keys.
        l.button(Icon::Camera, Act::Screenshot);
        l.button(Icon::Window, Act::Mode);
        l.button(Icon::Settings, Act::Settings);
        l.fill(cols);
        l.finish()
    }

    /// The idle address field doubles as the status line: a hovered button's name,
    /// else the latest message for a few seconds, else the URL.
    fn field_text(&self, start: u16, width: usize) -> (String, Rgb) {
        let p = self.pal;
        let hovered = self.hover.and_then(|(c, r)| self.hits.iter().find(|h| h.row == r && (h.x0..h.x1).contains(&c)));
        if let Some(h) = hovered.filter(|h| h.act != Act::Field) {
            return (self.describe(h.act).to_string(), p.fg);
        }
        if !self.message.is_empty() && self.message_at.elapsed() < Duration::from_secs(6) {
            let bad = self.message.starts_with("error") || self.message.starts_with("view lost");
            return (self.message.clone(), if bad { p.err } else { p.ok });
        }
        (self.url.clone(), if self.hovered_field(start, width) { p.fg } else { p.muted })
    }

    fn hovered_field(&self, start: u16, width: usize) -> bool {
        self.hover.is_some_and(|(c, r)| r == 0 && c >= start && ((c - start) as usize) < width)
    }

    /// What a control does, shown while it's hovered.
    fn describe(&self, act: Act) -> &'static str {
        match act {
            Act::Back => "Back",
            Act::Forward => "Forward",
            Act::Reload => "Reload",
            Act::Field => "Edit address",
            Act::TabPrev => "Previous tab",
            Act::TabNext => "Next tab",
            Act::SendPage => "Send page to agent",
            Act::SendSelection => "Send selection to agent",
            Act::SendElement => "Pick an element to send to agent",
            Act::Screenshot => "Send screenshot to agent",
            Act::Mode if self.mode == Mode::Headed => "Run headless",
            Act::Mode => "Open in a window",
            Act::Settings => "Settings: set up agents, import Chrome sign-ins",
            Act::Quit => "Close view",
        }
    }

    /// Upload every icon, plain and hovered, once per palette.
    fn upload_icons(&mut self) -> R<()> {
        if self.renderer != Renderer::Kitty {
            return Ok(());
        }
        use base64::Engine;
        let (w, h) = ((2.0 * self.cells.w * 2.0).round() as u32, (self.cells.h * 2.0).round() as u32);
        let mut out = Vec::new();
        let b64 = |png: Vec<u8>| base64::engine::general_purpose::STANDARD.encode(png);
        let cell_w = (self.cells.w * 2.0).round() as u32;
        for icon in icons::ALL {
            for hot in [false, true] {
                let png = icon.png(if hot { self.pal.fg } else { self.pal.muted }, w, h, 0.62)?;
                render::kitty_upload(&mut out, &b64(png), icon_id(icon, hot))?;
            }
            let pill = icons::pill_png(icon, self.pal.fg, self.pal.hover, cell_w * 4, h)?;
            render::kitty_upload(&mut out, &b64(pill), PILL_BASE + icon_index(icon))?;
        }
        render::kitty_upload(&mut out, &b64(icons::cap_png(true, self.pal.field, cell_w, h)?), CAP_LEFT)?;
        render::kitty_upload(&mut out, &b64(icons::cap_png(false, self.pal.field, cell_w, h)?), CAP_RIGHT)?;
        self.write(out);
        self.icons_ready = true;
        self.drawn.clear();
        Ok(())
    }

    fn draw_chrome(&mut self) -> R<()> {
        let (h, hits, slots) = self.header();
        self.hits = hits;
        let mut out = Vec::with_capacity(h.len() + 64 * slots.len() + 16);
        out.extend_from_slice(SYNC_ON.as_bytes());
        out.extend_from_slice(&h);
        if !slots.is_empty() {
            // Re-place every icon: drop old placements (keeping the images), put new ones.
            for id in chrome_ids() {
                write!(out, "\x1b_Ga=d,d=i,i={id},q=2\x1b\\")?;
            }
            for (n, (col, row, id, cols)) in slots.iter().enumerate() {
                queue!(out, cursor::MoveTo(*col, *row))?;
                write!(out, "\x1b_Ga=p,i={id},p={},c={},r=1,C=1,q=2\x1b\\", n + 1, self.cells.img_cols(*cols))?;
            }
        }
        out.extend_from_slice(SYNC_OFF.as_bytes());
        if out == self.drawn {
            return Ok(());
        }
        self.write(out.clone());
        self.drawn = out;
        Ok(())
    }

    /// Pick up a changed herdr desktop theme (light/dark switch, theme change).
    fn reload_theme(&mut self) -> R<()> {
        let path = state::state_dir().join("theme.json");
        let Ok(modified) = std::fs::metadata(&path).and_then(|m| m.modified()) else { return Ok(()) };
        if self.theme_at == Some(modified) {
            return Ok(());
        }
        self.theme_at = Some(modified);
        let t: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        let pal = Palette::from_theme(&t);
        if pal != self.pal || !self.icons_ready {
            self.pal = pal;
            self.upload_icons()?;
        }
        Ok(())
    }

    /// Re-lay everything out when the pane size changed. Panes are often resized right
    /// after they open, sometimes before a Resize event can be read, so poll for it.
    fn relayout_if_resized(&mut self) -> R<()> {
        let size = Self::size();
        if size == self.laid_out {
            return Ok(());
        }
        self.laid_out = size;
        let mut clear = Vec::new();
        render::kitty_clear(&mut clear);
        queue!(clear, terminal::Clear(terminal::ClearType::All))?;
        self.write(clear);
        self.repaint()
    }

    /// Send the toolbar icons and the last frame whole again. Clearing the screen frees
    /// images nothing shows, and herdr desktop can drop them too (#63).
    fn repaint(&mut self) -> R<()> {
        self.frame = None;
        self.drawn.clear();
        if self.icons_ready {
            self.upload_icons()?;
        }
        self.draw_chrome()?;
        if let Some((data, w, h)) = self.last_frame.clone() {
            self.draw_frame(&data, w, h)?;
        }
        Ok(())
    }

    /// Raw frames are edits on an image the terminal may have lost, with replies off, so
    /// nothing tells us. Once a burst of edits goes quiet (or runs long), send it all whole.
    // ponytail: an animated page still gets a whole frame every HEAL_COOLDOWN; q=1 + ENOENT
    // replies would heal only when the image is really gone, within a frame.
    fn heal_if_due(&mut self) -> R<()> {
        let (Some(at), Some(armed)) = (self.frame_at, self.heal_armed) else { return Ok(()) };
        if heal_due(at.elapsed(), armed.elapsed(), self.healed_at.map(|t| t.elapsed())) {
            self.heal_armed = None;
            self.healed_at = Some(Instant::now());
            self.repaint()?;
        }
        Ok(())
    }

    fn write(&self, bytes: Vec<u8>) {
        let _ = self.out.send(Out::Bytes(bytes));
    }

    fn draw_frame(&mut self, data: &str, w: f64, h: f64) -> R<()> {
        let (cols, rows) = Self::area();
        let (c, r) = render::fit(w, h, cols, rows, self.cells.aspect());
        let mut pre = Vec::new();
        if self.frame.is_some_and(|(_, _, pc, pr)| (pc, pr) != (c, r)) {
            for row in PAGE_TOP..PAGE_TOP + rows {
                queue!(pre, cursor::MoveTo(0, row), terminal::Clear(terminal::ClearType::CurrentLine))?;
            }
        }
        let left = Self::frame_left(c);
        queue!(pre, cursor::MoveTo(left, PAGE_TOP))?;
        let (raw, full) = (self.raw_frames, self.frame.is_none());
        if raw {
            let now = Instant::now();
            if self.frame_at.is_some_and(|t| arms(now - t, full)) {
                self.heal_armed.get_or_insert(now);
            }
            self.frame_at = Some(now);
        }
        let frame =
            Out::Frame { pre, b64: data.to_string(), cols: c, img_cols: self.cells.img_cols(c), rows: r, left, renderer: self.renderer, raw, full };
        let _ = self.out.send(frame);
        self.frame = Some((w, h, c, r));
        if self.last_frame.as_ref().is_none_or(|(d, _, _)| d != data) {
            self.last_frame = Some((data.to_string(), w, h));
        }
        Ok(())
    }

    /// Terminal cell -> page CSS px, if the cell is on the frame.
    fn to_page(&self, col: u16, row: u16) -> Option<(f64, f64)> {
        let (w, h, c, r) = self.frame?;
        let (col, y) = (col.checked_sub(Self::frame_left(c))?, row.checked_sub(PAGE_TOP)?);
        (col < c && y < r).then_some(((col as f64 + 0.5) / c as f64 * w, (y as f64 + 0.5) / r as f64 * h))
    }

    /// Navigation runs off the main loop, on a connection of its own: a page's "leave this
    /// page?" check holds it until answered, and the answer has to come from this loop.
    fn in_background(&mut self, go: impl FnOnce(&mut page::Page) -> R<Value> + Send + 'static) {
        let Some(id) = self.page.as_ref().map(|p| p.tab.id.clone()) else { return };
        let tx = self.tx.clone();
        self.message.clear();
        std::thread::spawn(move || {
            let msg = match Config::load().and_then(|cfg| page::by_id(&cfg, &id)).and_then(|mut p| go(&mut p)) {
                Ok(_) => Msg::Navigated,
                // Staying on the page cancels the navigation; that's no error.
                Err(e) if e.to_string().contains("ERR_ABORTED") => Msg::Navigated,
                Err(e) => Msg::Said(format!("error: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn navigate(&mut self, url: &str) {
        let url = url.to_string();
        self.in_background(move |p| p.navigate(&url));
    }

    /// The next tick restarts the stream at the new size.
    fn zoom(&mut self, step: &str) -> R<bool> {
        let Some(id) = self.page.as_ref().map(|p| p.tab.id.clone()) else { return Ok(true) };
        let z = state::update(|s| -> R<f64> {
            if s.emulation.contains_key(&id) {
                return Err("zoom has no effect while this tab emulates a device; run `viewport reset` first".into());
            }
            let z = crate::emulation::zoom(s.zoom.get(&id).copied().unwrap_or(1.0), step)?;
            if (z - 1.0).abs() < 1e-6 {
                s.zoom.remove(&id);
            } else {
                s.zoom.insert(id.clone(), z);
            }
            Ok(z)
        })??;
        self.say(format!("zoom {}%", (z * 100.0).round()));
        Ok(true)
    }

    /// `/text` in the address bar, unless it names a file on disk (that opens as `file://`).
    fn find(&mut self, q: &str) {
        let Some(p) = self.page.as_mut() else { return };
        match p.find(q) {
            Ok(v) => match v["matches"].as_u64().unwrap_or(0) {
                0 => self.say(format!("no match for {q}")),
                n => self.say(format!("{n} match(es) for {q}; /{q} again for the next")),
            },
            Err(e) => self.say(format!("error: {e}")),
        }
    }

    fn history(&mut self, delta: i32) {
        self.in_background(move |p| match delta {
            0 => p.reload(),
            d if d < 0 => p.back(),
            _ => p.forward(),
        });
    }

    fn mouse(&mut self, kind: &str, x: f64, y: f64, buttons: u8, clicks: u8, wheel: f64) -> R<()> {
        let Some(p) = self.page.as_mut() else { return Ok(()) };
        let mut params = json!({ "type": kind, "x": x, "y": y, "button": if buttons > 0 || kind != "mouseMoved" { "left" } else { "none" }, "buttons": buttons, "clickCount": clicks });
        if kind == "mouseWheel" {
            params = json!({ "type": kind, "x": x, "y": y, "deltaX": 0, "deltaY": wheel });
        }
        let sid = p.session.clone();
        // Sent, not called: a click that opens a dialog gets no reply until it's answered.
        p.cdp.send("Input.dispatchMouseEvent", params, Some(&sid))?;
        Ok(())
    }

    fn key(&mut self, k: KeyEvent) -> R<()> {
        let Some(p) = self.page.as_mut() else { return Ok(()) };
        let sid = p.session.clone();
        for ev in key_events(k) {
            // Sent, not called: a key that opens a dialog gets no reply until it's answered.
            p.cdp.send("Input.dispatchKeyEvent", ev, Some(&sid))?;
        }
        Ok(())
    }

    /// A paste goes in whole, line breaks and all, as `type` does: typed out key by key, a
    /// line break would be Enter and submit the form, and a stray letter could hit a shortcut.
    fn paste(&mut self, text: &str) -> R<()> {
        if let Some(e) = self.dialog.as_mut().and_then(|d| d.input.as_mut()).or(self.url_input.as_mut()) {
            e.insert(&one_line(text));
            return Ok(());
        }
        if self.dialog.is_some() {
            return Ok(());
        }
        let Some(p) = self.page.as_mut() else { return Ok(()) };
        let sid = p.session.clone();
        p.cdp.send("Input.insertText", json!({ "text": text.replace("\r\n", "\n").replace('\r', "\n") }), Some(&sid))?;
        Ok(())
    }

    /// Ctrl-C: the address bar's selection, else the page's, onto the clipboard. With nothing
    /// selected the page gets the key, for web apps that use it (terminals, editors).
    fn copy(&mut self, k: KeyEvent) -> R<()> {
        let text = match (&self.url_input, self.page.as_mut()) {
            (Some(e), _) => e.selected_text().unwrap_or_default(),
            (None, Some(p)) => p.selection().unwrap_or_default(),
            (None, None) => String::new(),
        };
        if text.is_empty() {
            return if self.url_input.is_some() { Ok(()) } else { self.key(k) };
        }
        self.write(osc52(&text));
        local_clipboard(text.clone());
        let n = text.chars().count();
        self.say(format!("✓ copied {n} character{}", if n == 1 { "" } else { "s" }));
        Ok(())
    }

    fn switch_tab(&mut self, delta: isize) -> R<()> {
        let mut c = Cdp::connect(&chrome::ensure(&self.cfg)?)?;
        let tabs = page::page_targets(&mut c)?;
        if tabs.is_empty() {
            return Ok(());
        }
        let cur = self.page.as_ref().and_then(|p| tabs.iter().position(|t| t.id == p.tab.id)).unwrap_or(0) as isize;
        let next = tabs[(cur + delta).rem_euclid(tabs.len() as isize) as usize].id.clone();
        match &self.owner {
            Some(o) => state::update(|s| s.tabs.insert(o.clone(), next.clone())).map(drop)?,
            None => self.tab = Some(next),
        }
        self.reset();
        Ok(())
    }

    fn send(&mut self, kind: SendKind) {
        let label = match kind {
            SendKind::Page => "page",
            SendKind::Selection => "selection",
            SendKind::Screenshot => "screenshot",
            SendKind::Element => "element",
        };
        self.say(format!("sending {label}…"));
        let _ = self.draw_chrome();
        // A view opened beside an agent sends to that agent (never to a plain shell).
        let host = crate::host::host();
        let agent =
            self.owner.clone().filter(|o| crate::host::agents(host).is_ok_and(|(list, _)| list.iter().any(|a| &a.id == o || &a.pane_id == o)));
        // Without an owner the view may show any tab; send that one.
        let tab = match (&self.owner, &self.tab) {
            (None, Some(id)) => Cdp::connect(&chrome::ensure(&self.cfg).unwrap_or_default())
                .and_then(|mut c| page::page_targets(&mut c))
                .ok()
                .and_then(|tabs| tabs.iter().position(|t| &t.id == id).map(|i| i + 1)),
            _ => None,
        };
        let result = move |r: R<String>| match r {
            Ok(t) => format!("✓ sent {label} to {t}"),
            Err(e) => format!("error: {e}"),
        };
        if let SendKind::Element = kind {
            // The pick waits for a click this loop must forward to the page.
            self.say("click the element to send (Esc cancels)");
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let r = Config::load().and_then(|cfg| agent::send_from_browser(kind, tab, agent.as_deref(), &cfg));
                let _ = tx.send(Msg::Said(result(r)));
            });
            return;
        }
        let msg = result(agent::send_from_browser(kind, tab, agent.as_deref(), &self.cfg));
        self.say(msg);
    }

    /// The settings dialog is a herdr desktop mod; elsewhere, point at the commands.
    fn open_settings(&mut self) {
        let opened = std::env::var_os("HC_TERMINAL_ID").is_some()
            && crate::host::run("herdr-app", &["do", "mod.open", "--name", "herdr-web-browser-settings"]).is_ok();
        if !opened {
            self.say("settings: run `herdr-web-browser install-agents` or `import-logins --list`");
        }
    }

    fn toggle_mode(&mut self) -> R<()> {
        self.say("switching mode…");
        self.draw_chrome()?;
        self.reset();
        let next = match state::load()?.mode.unwrap_or_default() {
            Mode::Headed => Mode::Headless,
            Mode::Headless => Mode::Headed,
        };
        match chrome::switch_mode(next, &self.cfg) {
            Ok(()) => self.say(format!("✓ now {}", if next == Mode::Headless { "headless" } else { "in a window" })),
            Err(e) => self.say(format!("error: {e}")),
        }
        Ok(())
    }

    /// Returns false to quit.
    fn act(&mut self, act: Act, col: u16) -> R<bool> {
        match act {
            Act::Back => self.history(-1),
            Act::Forward => self.history(1),
            Act::Reload => self.history(0),
            Act::Field => {
                let (start, width) = self.field();
                match self.url_input.as_mut() {
                    Some(e) => e.click(col.saturating_sub(start) as usize, width, 1),
                    None => self.url_input = Some(UrlEdit::new(&self.url)),
                }
            }
            Act::TabPrev => self.switch_tab(-1)?,
            Act::TabNext => self.switch_tab(1)?,
            Act::SendPage => self.send(SendKind::Page),
            Act::SendSelection => self.send(SendKind::Selection),
            Act::SendElement => self.send(SendKind::Element),
            Act::Screenshot => self.send(SendKind::Screenshot),
            Act::Mode => self.toggle_mode()?,
            Act::Settings => self.open_settings(),
            Act::Quit => return Ok(false),
        }
        Ok(true)
    }

    /// Returns false to quit.
    fn on_key(&mut self, k: KeyEvent) -> R<bool> {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(d) = self.dialog.as_mut() {
            // The page can take nothing else until it's answered; quitting still works.
            if ctrl && k.code == KeyCode::Char('q') {
                return Ok(false);
            }
            if let Some((accept, text)) = d.key(k) {
                self.answer_dialog(accept, text);
            }
            return Ok(true);
        }
        if ctrl && k.code == KeyCode::Char('c') {
            self.copy(k)?;
            return Ok(true);
        }
        if let Some(edit) = self.url_input.as_mut() {
            match edit.key(k) {
                Edit::Editing => {}
                Edit::Cancel => self.url_input = None,
                Edit::Go(url) => {
                    self.url_input = None;
                    match url.trim().strip_prefix('/') {
                        Some(q) if !q.trim().is_empty() && !std::path::Path::new(url.trim()).exists() => self.find(q.trim()),
                        _ if !url.trim().is_empty() => self.navigate(url.trim()),
                        _ => {}
                    }
                }
            }
            return Ok(true);
        }
        if k.modifiers.contains(KeyModifiers::CONTROL)
            && let KeyCode::Char(c) = k.code
        {
            let act = match c {
                'q' => Act::Quit,
                'l' => Act::Field,
                'r' => Act::Reload,
                'b' => Act::Back,
                'f' => Act::Forward,
                'n' => Act::TabNext,
                'p' => Act::TabPrev,
                'g' => Act::SendPage,
                's' => Act::SendSelection,
                'x' => Act::Screenshot,
                'k' => Act::SendElement,
                'e' => Act::Mode,
                '=' | '+' => return self.zoom("in"),
                '-' => return self.zoom("out"),
                '0' => return self.zoom("reset"),
                _ => {
                    self.key(k)?;
                    return Ok(true);
                }
            };
            return self.act(act, 0);
        }
        self.key(k)?;
        Ok(true)
    }

    /// Returns false to quit.
    fn on_mouse(&mut self, m: event::MouseEvent) -> R<bool> {
        // The spacer row under the address bar belongs to the chrome too.
        let on_chrome = m.row < PAGE_TOP;
        if matches!(m.kind, MouseEventKind::Moved | MouseEventKind::Drag(_)) {
            self.hover = on_chrome.then_some((m.column, m.row));
        }
        let mut clicks = 1;
        if m.kind == MouseEventKind::Down(MouseButton::Left) {
            let (t, c, r, n) = self.last_click;
            let again = t.elapsed() < Duration::from_millis(400) && (c, r) == (m.column, m.row);
            clicks = if again { n % 3 + 1 } else { 1 };
            self.last_click = (Instant::now(), m.column, m.row, clicks);
        }
        if on_chrome && self.dialog.is_some() {
            return Ok(true);
        }
        if on_chrome {
            let (start, width) = self.field();
            let col = m.column.saturating_sub(start) as usize;
            if m.kind == MouseEventKind::Drag(MouseButton::Left)
                && m.row == 0
                && let Some(e) = self.url_input.as_mut()
            {
                e.drag(col, width);
            }
            if m.kind == MouseEventKind::Down(MouseButton::Left)
                && let Some(h) = self.hits.iter().find(|h| h.row == m.row && (h.x0..h.x1).contains(&m.column)).copied()
            {
                if let (Act::Field, Some(e)) = (h.act, self.url_input.as_mut()) {
                    e.click(col, width, clicks);
                    return Ok(true);
                }
                return self.act(h.act, m.column);
            }
            return Ok(true);
        }
        // Clicks wait behind an open dialog; Enter or Esc answers it.
        if self.dialog.is_some() {
            return Ok(true);
        }
        if matches!(m.kind, MouseEventKind::Down(_)) {
            self.url_input = None; // clicking the page leaves the address bar
        }
        let Some((x, y)) = self.to_page(m.column, m.row) else { return Ok(true) };
        match m.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.mouse("mouseMoved", x, y, 0, 0, 0.0)?;
                self.mouse("mousePressed", x, y, 1, clicks, 0.0)?;
            }
            MouseEventKind::Up(MouseButton::Left) => self.mouse("mouseReleased", x, y, 0, 1, 0.0)?,
            MouseEventKind::Drag(MouseButton::Left) => self.mouse("mouseMoved", x, y, 1, 0, 0.0)?,
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let d = if m.kind == MouseEventKind::ScrollDown { 120.0 } else { -120.0 };
                let sum = self.wheel.map_or(0.0, |w| w.2);
                self.wheel = Some((x, y, sum + d));
            }
            _ => {}
        }
        Ok(true)
    }
}

/// The editing command for a chord, named outright: Chrome only maps keys to commands itself
/// on Linux and Windows, and a synthetic event skips macOS's text key bindings. Given commands,
/// Chrome runs those in place of its own mapping, so nothing happens twice.
fn edit_command(k: &KeyEvent) -> Option<&'static str> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    match k.code {
        KeyCode::Char('a') if ctrl => Some("selectAll"),
        KeyCode::Char('u') if ctrl => Some("deleteToBeginningOfLine"),
        KeyCode::Char('w') if ctrl => Some("deleteWordBackward"),
        KeyCode::Char('z') if ctrl => Some("undo"),
        KeyCode::Char('y') if ctrl => Some("redo"),
        KeyCode::Backspace if ctrl || alt => Some("deleteWordBackward"),
        _ => None,
    }
}

/// `Input.dispatchKeyEvent` params for a key: its keyDown, then its keyUp.
fn key_events(k: KeyEvent) -> Vec<Value> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let named = |key: &str, code: &str, vk: u32| json!({ "key": key, "code": code, "windowsVirtualKeyCode": vk });
    let base = match k.code {
        KeyCode::Enter => json!({ "key": "Enter", "code": "Enter", "windowsVirtualKeyCode": 13, "text": "\r" }),
        KeyCode::Backspace => named("Backspace", "Backspace", 8),
        KeyCode::Tab => named("Tab", "Tab", 9),
        KeyCode::Esc => named("Escape", "Escape", 27),
        KeyCode::Left => named("ArrowLeft", "ArrowLeft", 37),
        KeyCode::Up => named("ArrowUp", "ArrowUp", 38),
        KeyCode::Right => named("ArrowRight", "ArrowRight", 39),
        KeyCode::Down => named("ArrowDown", "ArrowDown", 40),
        KeyCode::Delete => named("Delete", "Delete", 46),
        KeyCode::Home => named("Home", "Home", 36),
        KeyCode::End => named("End", "End", 35),
        KeyCode::PageUp => named("PageUp", "PageUp", 33),
        KeyCode::PageDown => named("PageDown", "PageDown", 34),
        // A chord types nothing: the bare letter would land in the field (ctrl-u typed `u`).
        KeyCode::Char(c) if ctrl => {
            let up = c.to_ascii_uppercase();
            match up {
                'A'..='Z' => named(&c.to_string(), &format!("Key{up}"), up as u32),
                '0'..='9' => named(&c.to_string(), &format!("Digit{up}"), up as u32),
                _ => json!({ "key": c.to_string() }),
            }
        }
        KeyCode::Char(c) => {
            let s = c.to_string();
            json!({ "key": s, "text": s, "unmodifiedText": s })
        }
        _ => return Vec::new(),
    };
    let mut mods = 0;
    if k.modifiers.contains(KeyModifiers::ALT) {
        mods |= 1;
    }
    if ctrl {
        mods |= 2;
    }
    if k.modifiers.contains(KeyModifiers::SHIFT) {
        mods |= 8;
    }
    let command = edit_command(&k);
    ["keyDown", "keyUp"]
        .into_iter()
        .map(|kind| {
            let mut ev = base.clone();
            ev["type"] = json!(kind);
            ev["modifiers"] = json!(mods);
            if kind == "keyUp" {
                ev.as_object_mut().map(|o| o.remove("text"));
            } else if let Some(c) = command {
                ev["commands"] = json!([c]);
            }
            ev
        })
        .collect()
}

/// OSC 52: the terminal puts `text` on the clipboard, over SSH too, where it supports it.
fn osc52(text: &str) -> Vec<u8> {
    use base64::Engine;
    format!("\x1b]52;c;{}\x07", base64::engine::general_purpose::STANDARD.encode(text)).into_bytes()
}

/// The local clipboard too, for terminals without OSC 52. Skipped over SSH, where it
/// would be the remote machine's.
fn local_clipboard(text: String) {
    use std::process::{Command, Stdio};
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return;
    }
    let has = |v| std::env::var_os(v).is_some();
    let tools: Vec<(&str, &[&str])> = if cfg!(target_os = "macos") {
        vec![("pbcopy", &[])]
    } else if cfg!(unix) {
        let mut t: Vec<(&str, &[&str])> = Vec::new();
        if has("WAYLAND_DISPLAY") {
            t.push(("wl-copy", &[]));
        }
        if has("DISPLAY") {
            t.push(("xclip", &["-selection", "clipboard"]));
            t.push(("xsel", &["--clipboard", "--input"]));
        }
        t
    } else {
        Vec::new() // ponytail: Windows Terminal takes OSC 52; clip.exe mangles non-ASCII
    };
    std::thread::spawn(move || {
        for (cmd, args) in tools {
            let Ok(mut child) = Command::new(cmd).args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
                continue;
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return;
        }
    });
}

const BURST_GAP: Duration = Duration::from_millis(150);
const HEAL_QUIET: Duration = Duration::from_millis(350);
const HEAL_MAX: Duration = Duration::from_secs(4);
/// Pages that animate (a pulsing badge) end a "burst" every few hundred ms; without this
/// they'd get a whole frame and the icons sent again every pause.
const HEAL_COOLDOWN: Duration = Duration::from_secs(10);

/// A frame edit hot on the heels of another is a burst; a lone edit (a caret blink) isn't.
fn arms(since_prev_frame: Duration, whole: bool) -> bool {
    !whole && since_prev_frame < BURST_GAP
}

fn heal_due(since_frame: Duration, since_armed: Duration, since_heal: Option<Duration>) -> bool {
    since_heal.is_none_or(|d| d >= HEAL_COOLDOWN) && (since_frame >= HEAL_QUIET || since_armed >= HEAL_MAX)
}

/// `close_on_exit`: close the owner's tab when this view exits and no other view shows it.
pub fn run(cfg: Config, close_on_exit: bool) -> R<()> {
    if let Some(owner) = page::OWNER.get() {
        *PRESENCE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Presence::join(owner)?);
    }
    let (tx, rx): (Sender<Msg>, Receiver<Msg>) = mpsc::channel();
    let _term = Term::enter()?;
    let (cells, renderer) = render::detect(&cfg);
    let (out, writer) = spawn_writer();
    let mut v = View {
        cfg,
        cells,
        renderer,
        raw_frames: renderer == Renderer::Kitty && std::env::var_os("HC_TERMINAL_ID").is_some(),
        // Only an explicit --owner: the view's own terminal isn't an agent worth a tab.
        owner: page::OWNER.get().cloned(),
        tab: None,
        page: None,
        streaming: None,
        tx,
        out,
        frame: None,
        last_frame: None,
        frame_at: None,
        heal_armed: None,
        healed_at: None,
        laid_out: (0, 0),
        pal: Palette::DEFAULT,
        icons_ready: false,
        theme_at: None,
        drawn: Vec::new(),
        hits: Vec::new(),
        hover: None,
        wheel: None,
        url: String::new(),
        title: "starting browser…".into(),
        tabs: (0, 0),
        mode: state::load().ok().and_then(|s| s.mode).unwrap_or_default(),
        message: String::new(),
        message_at: Instant::now(),
        url_input: None,
        dialog: None,
        last_click: (Instant::now(), u16::MAX, u16::MAX, 0),
    };
    if v.renderer == Renderer::Kitty {
        let _ = v.upload_icons();
    }
    on_hangup();
    let result = event_loop(&mut v, &rx);
    // Let the writer finish before the terminal is restored, so output doesn't interleave.
    drop(v);
    let _ = writer.join();
    if let Some(owner) = page::OWNER.get()
        && leave(owner)
        && close_on_exit
        && let Err(e) = page::release(owner)
    {
        eprintln!("herdr-web-browser: closing the tab: {e}");
    }
    result
}

/// This view's lock file, while it shows an owner's tab.
static PRESENCE: std::sync::Mutex<Option<Presence>> = std::sync::Mutex::new(None);

/// A view showing `owner`'s tab holds a lock on `views/<owner>.<pid>.lock` while it runs, so the
/// last view out can tell that no other still shows the page. A lock nobody holds is a view
/// that's gone, crashed included: no pids to outlive their process or be reused.
struct Presence {
    path: std::path::PathBuf,
    file: std::fs::File,
}

fn views_dir() -> std::path::PathBuf {
    state::state_dir().join("views")
}

/// Owners hold `:` and `/` (`w1:p2`, `devdesk/t1`): hex makes them a file name.
fn owner_key(owner: &str) -> String {
    owner.bytes().map(|b| format!("{b:02x}")).collect()
}

impl Presence {
    fn join(owner: &str) -> R<Presence> {
        std::fs::create_dir_all(views_dir())?;
        let path = views_dir().join(format!("{}.{}.lock", owner_key(owner), std::process::id()));
        let file = std::fs::File::create(&path)?;
        file.lock()?;
        Ok(Presence { path, file })
    }
}

/// Stop showing `owner`'s tab; true when no other view of it is still running.
fn leave(owner: &str) -> bool {
    if let Some(p) = PRESENCE.lock().unwrap_or_else(|e| e.into_inner()).take() {
        drop(p.file); // Windows won't delete a file that's still open
        let _ = std::fs::remove_file(&p.path);
    }
    views_open(owner) == 0
}

/// Live views of `owner`'s tab (any process, this one included); clears the files of views
/// that are gone. Views without an owner, which show whichever tab has focus, aren't counted.
pub fn views_open(owner: &str) -> usize {
    let prefix = format!("{}.", owner_key(owner));
    let Ok(dir) = std::fs::read_dir(views_dir()) else { return 0 };
    let mut alive = 0;
    for e in dir.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        // `<key>.<pid>.lock`: the key is hex, so a dot ends it and no owner prefixes another.
        if !name.starts_with(&prefix) || !name.ends_with(".lock") {
            continue;
        }
        let Ok(f) = std::fs::File::options().write(true).open(e.path()) else { continue };
        match f.try_lock() {
            Ok(()) => {
                drop(f);
                let _ = std::fs::remove_file(e.path());
            }
            Err(_) => alive += 1,
        }
    }
    alive
}

/// Set when the view's terminal hangs up: herdr desktop closing its tab sends SIGHUP.
#[cfg(unix)]
static HUNG_UP: AtomicBool = AtomicBool::new(false);

/// On hangup, release this pane's tab (see `page::release`) and exit. A watcher thread does
/// it, not the event loop: once the terminal is gone the loop is stuck reading it.
#[cfg(unix)]
fn on_hangup() {
    extern "C" fn hup(_: libc::c_int) {
        HUNG_UP.store(true, Ordering::Relaxed);
    }
    unsafe {
        libc::signal(libc::SIGHUP, hup as *const () as libc::sighandler_t);
    }
    std::thread::spawn(|| {
        while !HUNG_UP.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
        // The pane is gone: its tab goes too, unless another view still shows it.
        if let Some(pane) = page::caller_pane()
            && leave(&pane)
        {
            // The terminal is gone, so there's nowhere to show an error.
            let _ = page::release(&pane);
        }
        std::process::exit(0);
    });
}

// ponytail: Windows has no SIGHUP; a closed tab there leaves its browser tab until `stop`.
#[cfg(not(unix))]
fn on_hangup() {}

fn event_loop(v: &mut View, rx: &Receiver<Msg>) -> R<()> {
    if std::env::var_os("HC_TERMINAL_ID").is_some() {
        // Ask herdr desktop for its theme; the mod writes theme.json, picked up below.
        std::thread::spawn(|| drop(crate::host::run("herdr-app", &["do", "mod.open", "--name", "herdr-web-browser-theme"])));
    }
    let mut last_tick = Instant::now() - Duration::from_secs(10);
    let mut last_gc = Instant::now();
    loop {
        v.relayout_if_resized()?;
        v.heal_if_due()?;
        if last_tick.elapsed() >= Duration::from_secs(1) {
            last_tick = Instant::now();
            if let Err(e) = v.reload_theme() {
                v.say(format!("error: theme: {e}"));
            }
            if v.owner_moved() {
                v.reset();
            }
            match v.ensure_stream() {
                Ok(()) => v.refresh_header(),
                Err(e) => {
                    v.reset();
                    v.say(format!("view lost: {e}; reconnecting"));
                }
            }
            if last_gc.elapsed() >= Duration::from_secs(15) {
                last_gc = Instant::now();
                if let Some(p) = v.page.as_mut() {
                    let _ = page::gc(&mut p.cdp);
                }
            }
            v.draw_chrome()?;
        }
        let mut latest = None;
        // Anything but a frame changes the address bar: show it now, not at the next tick.
        let mut chrome_changed = false;
        while let Ok(m) = rx.try_recv() {
            chrome_changed |= !matches!(m, Msg::Frame { .. });
            match m {
                Msg::Frame { data, w, h } => latest = Some((data, w, h)),
                Msg::Gone(e) => {
                    // `close` (or a hangup) forgot the owner's tab: it was closed on purpose, so
                    // the view goes with it rather than open a fresh tab for the owner.
                    if v.owner.as_ref().is_some_and(|o| state::load().is_ok_and(|s| !s.tabs.contains_key(o))) {
                        return Ok(());
                    }
                    v.reset();
                    v.say(format!("view lost: {e}; reattaching"));
                }
                Msg::Said(s) => v.say(s),
                Msg::Dialog(d) => {
                    v.url_input = None;
                    v.dialog = Some(d);
                }
                Msg::DialogClosed => v.dialog = None,
                Msg::Navigated => v.refresh_header(),
            }
        }
        if let Some((data, w, h)) = latest
            && let Err(e) = v.draw_frame(&data, w, h)
        {
            v.say(format!("error: {e}"));
        }
        if chrome_changed {
            v.draw_chrome()?;
        }
        if !event::poll(Duration::from_millis(30))? {
            continue;
        }
        // Take everything already queued, so a fast scroll becomes one wheel event.
        loop {
            let res = match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => v.on_key(k),
                Event::Mouse(m) => v.on_mouse(m),
                Event::Paste(text) => v.paste(&text).map(|()| true),
                Event::Resize(..) => {
                    // relayout_if_resized repaints; the tick restarts the stream at the new size.
                    last_tick = Instant::now() - Duration::from_secs(10);
                    Ok(true)
                }
                _ => Ok(true),
            };
            match res {
                Ok(false) => return Ok(()),
                Ok(true) => {}
                Err(e) => {
                    v.say(format!("error: {e}"));
                    v.reset();
                }
            }
            if !event::poll(Duration::ZERO)? {
                break;
            }
        }
        if let Some((x, y, d)) = v.wheel.take()
            && let Err(e) = v.mouse("mouseWheel", x, y, 0, 0, d)
        {
            v.say(format!("error: {e}"));
        }
        v.draw_chrome()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_keys_are_file_names_and_never_prefix_each_other() {
        assert_eq!(owner_key("w1:p2"), "77313a7032");
        assert!(!owner_key("devdesk/t1").contains(['/', ':', '.']));
        // `t1.` can't start `t10.`'s files: hex has no dot.
        assert!(!format!("{}.1.lock", owner_key("t10")).starts_with(&format!("{}.", owner_key("t1"))));
    }

    #[test]
    fn a_ctrl_chord_types_nothing_and_names_its_editing_command() {
        let evs = key_events(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0]["type"], "keyDown");
        assert_eq!(evs[0]["modifiers"], 2);
        assert_eq!(evs[0]["code"], "KeyU");
        assert!(evs[0].get("text").is_none());
        assert_eq!(evs[0]["commands"], json!(["deleteToBeginningOfLine"]));
        assert!(evs[1].get("commands").is_none());
        // Chords without a command still carry ctrl, for the page's own shortcuts.
        let evs = key_events(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        assert!(evs[0].get("text").is_none() && evs[0].get("commands").is_none());
        let evs = key_events(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert_eq!(evs[0]["commands"], json!(["deleteWordBackward"]));
    }

    #[test]
    fn a_plain_key_still_types_its_text() {
        let evs = key_events(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(evs[0]["text"], "u");
        assert_eq!(evs[0]["modifiers"], 0);
        assert!(evs[1].get("text").is_none());
    }

    #[test]
    fn one_line_joins_lines_with_spaces() {
        assert_eq!(one_line("  https://a.example/x\r\n"), "https://a.example/x");
        assert_eq!(one_line("one\ntwo\n\nthree\t"), "one two three");
    }

    #[test]
    fn a_paste_replaces_the_address_bar_selection() {
        let mut e = UrlEdit::new("old.example");
        e.insert("new.example");
        assert_eq!(e.text(), "new.example");
        e.insert("/a");
        assert_eq!(e.text(), "new.example/a");
    }

    #[test]
    fn dialogs_answer_with_enter_and_esc() {
        let press = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut d = Dialog::from_event(&json!({ "type": "confirm", "message": "Delete\nit?" }));
        assert_eq!(d.label(), "Delete it? · Enter OK · Esc cancel");
        assert_eq!(d.key(press(KeyCode::Char('y'))), None);
        assert_eq!(d.key(press(KeyCode::Esc)), Some((false, String::new())));
        assert_eq!(d.key(press(KeyCode::Enter)), Some((true, String::new())));
        let mut d = Dialog::from_event(&json!({ "type": "prompt", "message": "Name?", "defaultPrompt": "ad" }));
        d.key(press(KeyCode::End));
        d.key(press(KeyCode::Char('a')));
        assert_eq!(d.key(press(KeyCode::Enter)), Some((true, "ada".into())));
    }

    #[test]
    fn copy_uses_osc_52() {
        assert_eq!(osc52("hi"), b"\x1b]52;c;aGk=\x07");
    }

    #[test]
    fn a_burst_of_edits_arms_a_heal_but_a_lone_edit_or_whole_frame_does_not() {
        assert!(arms(Duration::from_millis(16), false));
        assert!(!arms(Duration::from_millis(16), true));
        assert!(!arms(Duration::from_millis(500), false));
    }

    #[test]
    fn a_heal_fires_once_frames_go_quiet_or_the_burst_runs_long() {
        assert!(!heal_due(Duration::from_millis(16), Duration::from_secs(1), None));
        assert!(heal_due(Duration::from_millis(350), Duration::from_millis(400), None));
        assert!(heal_due(Duration::from_millis(16), Duration::from_secs(4), None));
    }

    #[test]
    fn heals_are_at_least_a_cooldown_apart() {
        assert!(!heal_due(Duration::from_millis(400), Duration::from_secs(1), Some(Duration::from_secs(3))));
        assert!(heal_due(Duration::from_millis(400), Duration::from_secs(1), Some(HEAL_COOLDOWN)));
    }

    #[test]
    fn an_emulated_device_replaces_the_pane_size_and_fits_its_frames() {
        let pane = StreamSize { viewport: (600, 400), dpr: 2.0, max_frame: (1200, 800), jpeg: true, emu: None, zoom: 1.0 };
        let iphone = crate::emulation::parse("iphone", None, false, 1.0).unwrap();
        let s = pane.clone().emulating(iphone.clone());
        assert_eq!((s.viewport, s.dpr, s.jpeg), ((393, 852), 3.0, true));
        assert_eq!(s.max_frame, (369, 800));
        assert_eq!(s.emu, Some(iphone));
        let small = crate::emulation::parse("400x300", None, false, 1.0).unwrap();
        assert_eq!(pane.emulating(small).max_frame, (400, 300));
    }

    #[test]
    fn zoom_lays_the_page_out_in_larger_css_px_on_the_same_frame() {
        let pane = StreamSize { viewport: (600, 400), dpr: 2.0, max_frame: (1200, 800), jpeg: false, emu: None, zoom: 1.0 };
        let z = pane.zoomed(1.5);
        assert_eq!((z.viewport, z.dpr, z.max_frame, z.zoom), ((400, 267), 3.0, (1200, 800), 1.5));
    }

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn typing_replaces_the_selected_url() {
        let mut e = UrlEdit::new("https://example.com/");
        e.key(k(KeyCode::Char('x')));
        assert_eq!(e.key(k(KeyCode::Enter)), Edit::Go("x".into()));
    }

    #[test]
    fn arrows_drop_the_selection_and_edit_in_place() {
        let mut e = UrlEdit::new("https://a.com/");
        e.key(k(KeyCode::Left));
        e.key(k(KeyCode::Backspace));
        e.key(k(KeyCode::Char('x')));
        assert_eq!(e.text(), "https://a.cox/");
    }

    #[test]
    fn double_click_selects_the_word_under_it() {
        let mut e = UrlEdit::new("https://example.com/path");
        e.click(10, 80, 2); // inside "example"
        e.key(k(KeyCode::Char('x')));
        assert_eq!(e.text(), "https://x.com/path");
    }

    #[test]
    fn triple_click_selects_everything() {
        let mut e = UrlEdit::new("https://a.com/");
        e.click(3, 80, 1);
        e.click(3, 80, 3);
        e.key(k(KeyCode::Char('x')));
        assert_eq!(e.text(), "x");
    }

    #[test]
    fn drag_and_shift_arrows_extend_the_selection() {
        let mut e = UrlEdit::new("https://a.com/");
        e.click(8, 80, 1);
        e.drag(10, 80); // "a."
        e.key(KeyEvent::new(KeyCode::Right, KeyModifiers::SHIFT)); // "a.c"
        e.key(k(KeyCode::Backspace));
        assert_eq!(e.text(), "https://om/");
    }

    #[test]
    fn ctrl_w_deletes_one_url_segment() {
        let mut e = UrlEdit::new("https://a.com/path");
        e.key(k(KeyCode::End));
        e.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(e.text(), "https://a.com/");
    }

    #[test]
    fn long_urls_scroll_to_keep_the_cursor_visible() {
        let mut e = UrlEdit::new("abcdefghij");
        e.key(k(KeyCode::End));
        assert_eq!(e.scroll(4), 7); // shows "hij" plus the cursor cell
        e.click(0, 4, 1);
        assert_eq!(e.cur, 7);
    }

    #[test]
    fn buttons_record_their_click_spans() {
        let mut l = Line::new(0, None, Palette::DEFAULT, true);
        l.gap();
        l.button(Icon::Back, Act::Back);
        l.button(Icon::Camera, Act::Screenshot);
        let (_, hits, slots) = l.finish();
        assert_eq!((hits[0].x0, hits[0].x1, hits[0].act), (1, 5, Act::Back));
        assert_eq!((hits[1].x0, hits[1].x1), (5, 9));
        assert_eq!(slots.iter().map(|s| (s.0, s.3)).collect::<Vec<_>>(), [(2, 2), (6, 2)]);
    }

    #[test]
    fn translucent_theme_colors_blend_over_their_base() {
        assert_eq!(parse_hex("#ffffff00", (10, 20, 30)), Some((10, 20, 30)));
        assert_eq!(parse_hex("#ff0000", (0, 0, 0)), Some((255, 0, 0)));
        assert_eq!(parse_hex("#ffffff80", (0, 0, 0)), Some((128, 128, 128)));
    }

    #[test]
    fn clip_marks_truncation() {
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(clip("abc", 4), "abc");
    }

    #[test]
    fn octant_pages_are_laid_out_at_two_css_px_a_pixel() {
        // 200x50 cells = 400x200 octant pixels.
        let s = octant_stream_size(200, 50, false);
        assert_eq!((s.viewport, s.max_frame, s.dpr), ((800, 400), (800, 400), 1.0));
    }

    #[test]
    fn narrow_octant_panes_keep_a_desktop_width_layout() {
        // 40 cols would be a 160 px phone layout; keep 640 px at the pane's shape.
        let s = octant_stream_size(40, 30, false);
        assert_eq!(s.viewport, (640, 960));
    }
}
