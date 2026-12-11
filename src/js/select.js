// The live view's stand-in for a <select>'s popup (#72). Chrome draws the native option list
// in a popup of its own, outside the page, so the screencast never shows it and the control
// can't be used from the view. This blocks the native popup and draws the list in the page.
// Runs in an isolated world (the page's scripts can't see or patch it) in every frame.
(() => {
  const TAKEOVER = "herdr-web-browser-select";
  // A view that reattaches injects this again; the newest copy takes over.
  document.dispatchEvent(new CustomEvent(TAKEOVER));
  const isMac = /^Mac/.test(navigator.platform);
  let picker = null;

  const selectIn = (e) => e.composedPath().find((n) => n instanceof HTMLSelectElement);
  // Lists and multi-selects draw inline: only drop-downs have a popup.
  const dropDown = (s) => s && !s.multiple && s.size <= 1 && !s.disabled;

  function open(s) {
    close();
    const cs = getComputedStyle(s);
    const host = document.createElement("div");
    const root = host.attachShadow({ mode: "closed" });
    // Inline !important beats any page rule (popover UA styles, `div { ... }` resets).
    host.setAttribute("style", "position:fixed!important;inset:auto!important;margin:0!important;padding:0!important;" +
      "border:0!important;background:transparent!important;overflow:visible!important;z-index:2147483647!important;" +
      "display:block!important;width:auto!important;height:auto!important;max-width:none!important");
    const style = document.createElement("style");
    style.textContent = `
      .list { color-scheme: ${cs.colorScheme === "normal" ? "light dark" : cs.colorScheme}; background: Canvas; color: CanvasText;
        border: 1px solid GrayText; border-radius: 4px; box-shadow: 0 4px 12px rgb(0 0 0 / 25%); overflow-y: auto;
        box-sizing: border-box; padding: 2px 0; font-family: ${cs.fontFamily}; font-size: ${cs.fontSize}; line-height: 1.4; }
      .row { padding: 1px 10px 1px 22px; white-space: pre; cursor: default; position: relative; }
      .row.on { background: Highlight; color: HighlightText; }
      .row.sel::before { content: "✓"; position: absolute; left: 6px; }
      .row.off { color: GrayText; }
      .group { padding: 1px 10px; font-weight: bold; white-space: pre; }
      .group ~ .row.in { padding-left: 32px; }
      .group ~ .row.in.sel::before { left: 16px; }`;
    const list = document.createElement("div");
    list.className = "list";
    const rows = [];
    for (const child of s.children) {
      const opts = child instanceof HTMLOptGroupElement ? child.children : [child];
      if (child instanceof HTMLOptGroupElement) {
        const g = document.createElement("div");
        g.className = "group";
        g.textContent = child.label;
        list.append(g);
      }
      for (const o of opts) {
        if (!(o instanceof HTMLOptionElement) || o.hidden) continue;
        const row = document.createElement("div");
        const off = o.disabled || (child instanceof HTMLOptGroupElement && child.disabled);
        row.className = "row" + (off ? " off" : "") + (o.selected ? " sel" : "") + (child !== o ? " in" : "");
        row.textContent = o.label || o.text || " ";
        rows.push({ row, option: o, off });
        list.append(row);
      }
    }
    // On the list itself: listeners outside a closed shadow root can't see which row was hit.
    list.addEventListener("mousemove", onMove);
    list.addEventListener("click", onClick);
    root.append(style, list);
    document.documentElement.append(host);
    if (host.showPopover) {
      host.popover = "manual";
      host.showPopover(); // the top layer: above modals and every z-index
    }
    // Under the select, or above it when there's more room there; at least as wide.
    const r = s.getBoundingClientRect();
    const below = innerHeight - r.bottom - 4, above = r.top - 4;
    list.style.minWidth = r.width + "px";
    list.style.maxHeight = Math.max(below, above, 80) + "px";
    const h = list.offsetHeight;
    host.style.setProperty("left", Math.max(0, Math.min(r.left, innerWidth - list.offsetWidth)) + "px", "important");
    host.style.setProperty("top", (h <= below || below >= above ? r.bottom : Math.max(0, r.top - h)) + "px", "important");
    picker = { s, host, list, rows, at: -1, typed: "", typedAt: 0 };
    move(rows.findIndex((x) => x.option.selected), 0);
  }

  function close() {
    if (!picker) return;
    picker.host.remove();
    picker = null;
  }

  // Highlight a row: `from` then `step` until one that can be chosen.
  function move(from, step) {
    const { rows } = picker;
    for (let i = from; i >= 0 && i < rows.length; i += step || 1) {
      if (!rows[i].off) {
        if (picker.at >= 0) rows[picker.at].row.classList.remove("on");
        picker.at = i;
        rows[i].row.classList.add("on");
        rows[i].row.scrollIntoView({ block: "nearest" });
        return;
      }
      if (!step) return;
    }
  }

  function choose(i) {
    const { s, rows } = picker;
    close();
    const o = rows[i]?.option;
    if (!o || rows[i].off || o.selected) return;
    o.selected = true;
    // What the native popup fires, in its order.
    s.dispatchEvent(new Event("input", { bubbles: true, composed: true }));
    s.dispatchEvent(new Event("change", { bubbles: true }));
  }

  const rowAt = (e) => picker.rows.findIndex((x) => x.row.contains(e.target));

  function onMouseDown(e) {
    if (!e.isTrusted || e.button !== 0) return;
    if (picker && e.composedPath().includes(picker.host)) {
      e.preventDefault(); // keep focus on the select
      return;
    }
    const s = selectIn(e);
    if (picker) {
      const same = s === picker.s;
      close();
      if (same) {
        e.preventDefault();
        return;
      }
    }
    if (!dropDown(s)) return;
    e.preventDefault(); // no native popup (it would also take every key, unseen)
    s.focus();
    open(s);
  }

  function onClick(e) {
    if (!picker || !e.isTrusted) return;
    const i = rowAt(e);
    if (i >= 0 && !picker.rows[i].off) choose(i);
  }

  function onMove(e) {
    if (!picker) return;
    const i = rowAt(e);
    if (i >= 0 && i !== picker.at && !picker.rows[i].off) move(i, 0);
  }

  function onKeyDown(e) {
    if (!e.isTrusted) return;
    const k = e.key;
    if (!picker) {
      const s = selectIn(e);
      const opens = k === " " || k === "F4" || (e.altKey && (k === "ArrowDown" || k === "ArrowUp")) ||
        (isMac && !e.altKey && (k === "ArrowDown" || k === "ArrowUp"));
      if (dropDown(s) && opens) {
        e.preventDefault();
        e.stopImmediatePropagation();
        open(s);
      }
      return;
    }
    const n = picker.rows.length;
    const page = Math.max(1, Math.floor(picker.list.clientHeight / (picker.rows[0]?.row.offsetHeight || 20)) - 1);
    const keys = {
      ArrowDown: () => move(picker.at + 1, 1),
      ArrowUp: () => move(picker.at - 1, -1),
      Home: () => move(0, 1),
      End: () => move(n - 1, -1),
      PageDown: () => move(Math.min(n - 1, picker.at + page), 1),
      PageUp: () => move(Math.max(0, picker.at - page), -1),
      Enter: () => choose(picker.at),
      " ": () => (picker.typed && Date.now() - picker.typedAt < 1000 ? typeahead(" ") : choose(picker.at)),
      Escape: close,
    };
    if (k === "Tab") return close(); // and let focus move on
    let act = keys[k];
    if (!act && k.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey) act = () => typeahead(k);
    if (!act) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    act();
  }

  // Typing jumps to the next option starting with what was typed in the last second.
  function typeahead(ch) {
    const now = Date.now();
    picker.typed = (now - picker.typedAt < 1000 ? picker.typed : "") + ch.toLowerCase();
    picker.typedAt = now;
    const { rows, typed } = picker;
    const start = typed.length === 1 ? picker.at + 1 : picker.at;
    for (let j = 0; j < rows.length; j++) {
      const i = (start + j) % rows.length;
      if (!rows[i].off && rows[i].row.textContent.trim().toLowerCase().startsWith(typed)) return move(i, 0);
    }
  }

  const onScroll = (e) => {
    if (picker && !e.composedPath().includes(picker.host)) close();
  };
  const listeners = [
    [window, "mousedown", onMouseDown],
    [window, "keydown", onKeyDown],
    [document, "scroll", onScroll],
    [window, "resize", close],
    [window, "blur", close],
  ];
  for (const [t, type, f] of listeners) t.addEventListener(type, f, true);
  document.addEventListener(TAKEOVER, () => {
    close();
    for (const [t, type, f] of listeners) t.removeEventListener(type, f, true);
  }, { once: true });
})();
