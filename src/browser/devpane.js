// GeminiCode Dev Browser helper. Injected into every page of the in-window Dev Browser pane
// (as an initialization script, and again before each agent call in case a page loaded without it).
// Gives the agent a small, Playwright-like surface: snapshot, click, type, press, scroll, logs.
(() => {
  if (window.__gc && window.__gc.version === 1) return;

  const MAX_LOGS = 200;
  const logs = [];
  let logSeq = 0;

  const fmt = (v) => {
    if (v instanceof Error) return `${v.name}: ${v.message}`;
    if (typeof v === "string") return v;
    try {
      return JSON.stringify(v);
    } catch (_) {
      return String(v);
    }
  };

  const pushLog = (level, text) => {
    logSeq += 1;
    logs.push({ seq: logSeq, level, text: String(text).slice(0, 1200), t: Date.now() });
    if (logs.length > MAX_LOGS) logs.shift();
  };

  for (const level of ["log", "info", "warn", "error", "debug"]) {
    const orig = console[level];
    console[level] = function (...args) {
      try {
        pushLog(level, args.map(fmt).join(" "));
      } catch (_) {}
      return orig.apply(this, args);
    };
  }

  window.addEventListener("error", (e) => {
    if (e.target && e.target !== window && (e.target.src || e.target.href)) {
      pushLog("error", `Failed to load resource: ${e.target.src || e.target.href}`);
      return;
    }
    const loc = e.filename ? ` (${e.filename}:${e.lineno}:${e.colno})` : "";
    pushLog("error", `Uncaught ${e.error ? fmt(e.error) : e.message}${loc}`);
  }, true);

  window.addEventListener("unhandledrejection", (e) => {
    pushLog("error", `Unhandled promise rejection: ${fmt(e.reason)}`);
  });

  const INTERACTIVE =
    'a[href], button, input, select, textarea, summary, [contenteditable=""], [contenteditable="true"], ' +
    '[role="button"], [role="link"], [role="tab"], [role="checkbox"], [role="radio"], [role="menuitem"], ' +
    '[role="switch"], [role="option"], [role="textbox"], [role="combobox"], [onclick], [tabindex]:not([tabindex="-1"])';

  const isVisible = (el) => {
    const r = el.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) return false;
    const cs = getComputedStyle(el);
    return cs.visibility !== "hidden" && cs.display !== "none" && Number(cs.opacity) > 0.02;
  };

  const clean = (s, n = 80) => (s || "").replace(/\s+/g, " ").trim().slice(0, n);

  const nameOf = (el) =>
    clean(
      el.getAttribute("aria-label") ||
        (el.labels && el.labels[0] && el.labels[0].innerText) ||
        el.innerText ||
        el.value ||
        el.getAttribute("placeholder") ||
        el.getAttribute("title") ||
        el.getAttribute("alt") ||
        (el.querySelector && el.querySelector("img[alt]") && el.querySelector("img[alt]").alt) ||
        ""
    );

  const roleOf = (el) => {
    const r = el.getAttribute("role");
    if (r) return r;
    const tag = el.tagName.toLowerCase();
    if (tag === "a") return "link";
    if (tag === "input") return `input[${(el.getAttribute("type") || "text").toLowerCase()}]`;
    if (el.isContentEditable) return "textbox";
    return tag;
  };

  const describe = (el) => {
    const parts = [roleOf(el)];
    const name = nameOf(el);
    if (name) parts.push(JSON.stringify(name));
    const tag = el.tagName.toLowerCase();
    if ((tag === "input" || tag === "textarea") && el.type !== "password") {
      if (el.type === "checkbox" || el.type === "radio") parts.push(el.checked ? "checked" : "unchecked");
      else if (el.value) parts.push(`value=${JSON.stringify(clean(el.value, 60))}`);
      if (el.placeholder && !name.includes(el.placeholder)) parts.push(`placeholder=${JSON.stringify(clean(el.placeholder, 40))}`);
    }
    if (tag === "select" && el.selectedOptions && el.selectedOptions[0]) {
      parts.push(`selected=${JSON.stringify(clean(el.selectedOptions[0].text, 40))}`);
    }
    if (tag === "a" && el.getAttribute("href")) parts.push(`href=${clean(el.getAttribute("href"), 80)}`);
    if (el.disabled) parts.push("disabled");
    return parts.join(" ");
  };

  const snapshot = (maxText = 3500) => {
    for (const old of document.querySelectorAll("[data-gc-ref]")) old.removeAttribute("data-gc-ref");
    const lines = [];
    let n = 0;
    for (const el of document.querySelectorAll(INTERACTIVE)) {
      if (n >= 160) break;
      if (!isVisible(el)) continue;
      n += 1;
      const ref = `e${n}`;
      el.setAttribute("data-gc-ref", ref);
      lines.push(`[${ref}] ${describe(el)}`);
    }
    const text = document.body ? clean(document.body.innerText, maxText * 4) : "";
    return {
      url: location.href,
      title: document.title,
      readyState: document.readyState,
      scroll: { y: Math.round(scrollY), height: document.documentElement.scrollHeight, viewport: innerHeight },
      text: text.slice(0, maxText),
      textTruncated: text.length > maxText,
      elements: lines,
    };
  };

  const resolve = (target) => {
    if (!target) throw new Error("No target given: pass ref, selector or text.");
    if (target.ref) {
      const el = document.querySelector(`[data-gc-ref="${CSS.escape(target.ref)}"]`);
      if (!el) throw new Error(`Ref ${target.ref} not found. Refs reset on every snapshot and page load; take a new browser_snapshot.`);
      return el;
    }
    if (target.selector) {
      const el = document.querySelector(target.selector);
      if (!el) throw new Error(`No element matches selector ${target.selector}`);
      return el;
    }
    if (target.text) {
      const want = target.text.toLowerCase().trim();
      const candidates = [...document.querySelectorAll(INTERACTIVE)].filter(isVisible);
      const exact = candidates.find((el) => nameOf(el).toLowerCase() === want);
      if (exact) return exact;
      const partial = candidates.find((el) => nameOf(el).toLowerCase().includes(want));
      if (partial) return partial;
      throw new Error(`No visible interactive element with text "${target.text}"`);
    }
    throw new Error("Target needs one of: ref, selector, text.");
  };

  const flash = (el) => {
    try {
      const r = el.getBoundingClientRect();
      const box = document.createElement("div");
      box.style.cssText =
        `position:fixed;left:${r.left - 3}px;top:${r.top - 3}px;width:${r.width + 6}px;height:${r.height + 6}px;` +
        "border:2px solid #7aa8ff;border-radius:6px;background:rgba(122,168,255,0.12);" +
        "pointer-events:none;z-index:2147483647;transition:opacity 500ms ease;";
      document.documentElement.appendChild(box);
      setTimeout(() => (box.style.opacity = "0"), 450);
      setTimeout(() => box.remove(), 1000);
    } catch (_) {}
  };

  const click = (target) => {
    const el = resolve(target);
    el.scrollIntoView({ block: "center", inline: "center" });
    flash(el);
    const r = el.getBoundingClientRect();
    const opts = { bubbles: true, cancelable: true, view: window, clientX: r.left + r.width / 2, clientY: r.top + r.height / 2, button: 0 };
    el.dispatchEvent(new PointerEvent("pointerdown", opts));
    el.dispatchEvent(new MouseEvent("mousedown", opts));
    if (typeof el.focus === "function") el.focus({ preventScroll: true });
    el.dispatchEvent(new PointerEvent("pointerup", opts));
    el.dispatchEvent(new MouseEvent("mouseup", opts));
    el.click();
    return `Clicked ${describe(el)}`;
  };

  const setNativeValue = (el, value) => {
    const proto = el.tagName === "TEXTAREA" ? HTMLTextAreaElement.prototype : el.tagName === "SELECT" ? HTMLSelectElement.prototype : HTMLInputElement.prototype;
    const setter = Object.getOwnPropertyDescriptor(proto, "value").set;
    setter.call(el, value);
    el.dispatchEvent(new Event("input", { bubbles: true }));
    el.dispatchEvent(new Event("change", { bubbles: true }));
  };

  const keyEvent = (el, type, key) =>
    el.dispatchEvent(new KeyboardEvent(type, { key, code: key.length === 1 ? `Key${key.toUpperCase()}` : key, bubbles: true, cancelable: true }));

  const press = (key, el) => {
    const t = el || document.activeElement || document.body;
    const downOk = keyEvent(t, "keydown", key);
    if (key.length === 1) keyEvent(t, "keypress", key);
    keyEvent(t, "keyup", key);
    if (key === "Enter" && downOk && t.form && t.tagName === "INPUT") {
      t.form.requestSubmit ? t.form.requestSubmit() : t.form.submit();
    }
    return `Pressed ${key} on ${t === document.body ? "page" : describe(t)}`;
  };

  const type = (target, text, opts = {}) => {
    const el = resolve(target);
    el.scrollIntoView({ block: "center" });
    flash(el);
    el.focus({ preventScroll: true });
    if (el.isContentEditable) {
      if (opts.clear !== false) document.execCommand("selectAll", false);
      document.execCommand("insertText", false, text);
    } else if (el.tagName === "SELECT") {
      const opt = [...el.options].find((o) => o.value === text || o.text.trim() === text);
      if (!opt) throw new Error(`Option "${text}" not found in select`);
      setNativeValue(el, opt.value);
    } else if ("value" in el) {
      setNativeValue(el, opts.clear === false ? el.value + text : text);
    } else {
      throw new Error(`Element is not typeable: ${describe(el)}`);
    }
    let msg = `Typed into ${describe(el)}`;
    if (opts.submit) msg += `; ${press("Enter", el)}`;
    return msg;
  };

  const scroll = (opts = {}) => {
    if (opts.target) {
      const el = resolve(opts.target);
      el.scrollIntoView({ block: "center" });
      flash(el);
      return `Scrolled to ${describe(el)}`;
    }
    const dy = typeof opts.dy === "number" ? opts.dy : innerHeight * 0.85;
    scrollBy({ top: dy, behavior: "instant" });
    return `Scrolled to y=${Math.round(scrollY)} of ${document.documentElement.scrollHeight}`;
  };

  const logsSince = (seq = 0) => logs.filter((l) => l.seq > seq);

  // Network log: every fetch / XHR with method, status and timing (bodies of failures kept short).
  const net = [];
  const pushNet = (e) => {
    net.push(e);
    if (net.length > 300) net.shift();
  };
  const origFetch = window.fetch;
  if (origFetch) {
    window.fetch = async function (input, init) {
      const t0 = performance.now();
      const method = (init && init.method) || (input && input.method) || "GET";
      const url = typeof input === "string" ? input : (input && input.url) || String(input);
      try {
        const res = await origFetch.apply(this, arguments);
        const e = { kind: "fetch", method, url, status: res.status, ms: Math.round(performance.now() - t0) };
        if (!res.ok) res.clone().text().then((b) => (e.body = b.slice(0, 500))).catch(() => {});
        pushNet(e);
        return res;
      } catch (err) {
        pushNet({ kind: "fetch", method, url, status: 0, error: String(err), ms: Math.round(performance.now() - t0) });
        throw err;
      }
    };
  }
  const XO = XMLHttpRequest.prototype.open;
  const XS = XMLHttpRequest.prototype.send;
  XMLHttpRequest.prototype.open = function (m, u) {
    this.__gcReq = { kind: "xhr", method: m, url: String(u) };
    return XO.apply(this, arguments);
  };
  XMLHttpRequest.prototype.send = function () {
    const r = this.__gcReq;
    if (r) {
      const t0 = performance.now();
      this.addEventListener("loadend", () => {
        r.status = this.status;
        r.ms = Math.round(performance.now() - t0);
        if (this.status >= 400 || this.status === 0) r.body = String(this.responseText || "").slice(0, 500);
        pushNet(r);
      });
    }
    return XS.apply(this, arguments);
  };

  window.__gc = {
    version: 1,
    network: (filter) => {
      const f = (filter || "").toLowerCase();
      const res = performance
        .getEntriesByType("resource")
        .filter((r) => r.initiatorType !== "fetch" && r.initiatorType !== "xmlhttprequest")
        .map((r) => ({ kind: r.initiatorType, method: "GET", url: r.name, status: r.responseStatus || "", ms: Math.round(r.duration) }));
      return [...res, ...net].filter((e) => !f || e.url.toLowerCase().includes(f) || String(e.status).startsWith(f));
    },
    snapshot,
    click,
    type,
    press,
    scroll,
    logsSince,
    lastSeq: () => logSeq,
  };
})();
