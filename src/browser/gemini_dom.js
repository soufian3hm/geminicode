// Auto-Healing DOM Controller calibrated to the live December 2026 Gemini Web Interface.
// Never injected on accounts.google.com; only runs on https://gemini.google.com/*
(function () {
  if (window.__GEMINICODE_BRIDGE_V5__) return;

  const HEALED_CACHE = {};
  let LAST_APPLIED_THINKING = null;

  function isVisible(el) {
    if (!el) return false;
    const style = window.getComputedStyle(el);
    if (style.display === "none" || style.visibility === "hidden" || parseFloat(style.opacity) === 0) {
      return false;
    }
    const rect = el.getBoundingClientRect();
    return rect.width > 2 && rect.height > 2;
  }

  function queryFirstVisible(selectors, componentName) {
    if (componentName && HEALED_CACHE[componentName]) {
      try {
        const cached = document.querySelector(HEALED_CACHE[componentName]);
        if (isVisible(cached)) {
          return { el: cached, selector: HEALED_CACHE[componentName], tier: 0 };
        }
      } catch (_) {}
    }

    for (let i = 0; i < selectors.length; i++) {
      try {
        const nodes = document.querySelectorAll(selectors[i]);
        for (const node of nodes) {
          if (isVisible(node)) {
            if (componentName) HEALED_CACHE[componentName] = selectors[i];
            return { el: node, selector: selectors[i], tier: i + 1 };
          }
        }
      } catch (_) {}
    }
    return null;
  }

  function sleep(ms) {
    return new Promise(resolve => setTimeout(resolve, ms));
  }

  // Locate the rich-textarea composer ("Ask Gemini" OR "Enter a prompt for Gemini" OR "Type @ for connectors...")
  function findComposerInput() {
    if (!document.body) return null;
    const candidates = [
      'rich-textarea .ql-editor[contenteditable="true"]',
      'rich-textarea [contenteditable="true"]',
      'div[contenteditable="true"][role="textbox"]',
      '[aria-label*="Enter a prompt" i][contenteditable="true"]',
      '[aria-label*="Ask Gemini" i][contenteditable="true"]',
      '[aria-label*="connectors" i][contenteditable="true"]',
      '[aria-label*="prompt" i][contenteditable="true"]',
      'textarea[aria-label*="Ask Gemini" i]',
      'div[contenteditable="true"][data-placeholder]'
    ];
    const hit = queryFirstVisible(candidates, "composer_input");
    if (hit) return hit;

    // Tier-N Geometry Auto-Heal: locate visible contenteditable inside lower/center composer pill
    const allEditable = Array.from(document.querySelectorAll('[contenteditable="true"], textarea'));
    for (const el of allEditable) {
      if (!isVisible(el)) continue;
      if (el.closest("user-query")) continue; // Never mistake an inline message editor for main composer
      const r = el.getBoundingClientRect();
      if (r.width > 180 && r.top > window.innerHeight * 0.25) {
        return { el, selector: "geometry:composer_editable", tier: 99 };
      }
    }
    return null;
  }

  function findComposerContainer(inputEl) {
    let cur = inputEl;
    for (let depth = 0; depth < 8 && cur; depth++) {
      const r = cur.getBoundingClientRect();
      if (r.width > 320 && r.height >= 44 && r.height <= 320) {
        const btns = cur.querySelectorAll('button, [role="button"]');
        if (btns.length >= 2) return cur;
      }
      cur = cur.parentElement;
    }
    return inputEl ? inputEl.parentElement : document.body;
  }

  // Locate the Model Switcher Pill on the right side of the composer ("Carbon v", "Neon v", "Hydrogen v", "Auto v")
  function findModelPillButton() {
    if (!document.body) return null;
    const directSelectors = [
      '[data-test-id="bard-mode-menu-button"]',
      '[data-test-id*="bard-mode-menu-button"]',
      '[data-test-id*="model-selector"]',
      'button[aria-label*="mode picker" i]',
      'button[aria-label*="model" i]',
      'button[aria-label*="mode" i][aria-haspopup]'
    ];
    const hit = queryFirstVisible(directSelectors, "model_pill");
    if (hit) return hit.el;

    const comp = findComposerInput();
    if (!comp) return null;
    const bar = findComposerContainer(comp.el);
    if (!bar) return null;
    const inputRect = comp.el.getBoundingClientRect();

    const buttons = Array.from(bar.querySelectorAll('button, [role="button"]')).filter(isVisible);
    const knownModelWords = ["auto", "hydrogen", "neon", "carbon", "argon", "pro", "flash", "ultra", "thinking"];
    for (const btn of buttons) {
      const txt = (btn.innerText || btn.textContent || "").trim();
      if (!txt || txt.length > 28) continue;
      const lower = txt.toLowerCase();
      if (knownModelWords.some(w => lower.includes(w))) {
        return btn;
      }
    }

    for (const btn of buttons) {
      const r = btn.getBoundingClientRect();
      const txt = (btn.innerText || "").trim();
      if (r.left >= inputRect.left + inputRect.width * 0.45 && txt.length >= 2 && txt.length <= 24) {
        return btn;
      }
    }
    return null;
  }

  function findStopButton() {
    if (!document.body) return null;
    const selectors = [
      'button[aria-label*="Stop" i]',
      '[role="button"][aria-label*="Stop" i]',
      'button[mattooltip*="Stop" i]',
      'button.stop-button'
    ];
    const hit = queryFirstVisible(selectors, null);
    if (hit) return hit.el;

    const comp = findComposerInput();
    if (!comp) return null;
    const bar = findComposerContainer(comp.el);
    if (!bar) return null;
    const btns = Array.from(bar.querySelectorAll('button, [role="button"]')).filter(isVisible);
    if (btns.length === 0) return null;
    const rightmost = btns.sort((a, b) => b.getBoundingClientRect().left - a.getBoundingClientRect().left)[0];
    const aria = ((rightmost.getAttribute("aria-label") || "") + " " + (rightmost.innerText || "")).toLowerCase();
    if (aria.includes("stop") || rightmost.querySelector('rect[width][height], mat-icon[fonticon*="stop"], mat-icon[data-mat-icon-name*="stop"]')) {
      return rightmost;
    }
    return null;
  }

  function detectAccountEmail() {
    const emailRe = /[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}/;

    // 1. Google Wiz global metadata (instant & exact on gemini.google.com)
    try {
      const wiz = window.WIZ_global_data;
      if (wiz) {
        if (typeof wiz.oPEP7c === "string") {
          const m = wiz.oPEP7c.match(emailRe);
          if (m) return m[0].toLowerCase();
        }
        for (const k of Object.keys(wiz)) {
          const v = wiz[k];
          if (typeof v === "string" && v.includes("@") && v.length < 120) {
            const m = v.match(emailRe);
            if (m) return m[0].toLowerCase();
          }
        }
      }
    } catch (_) {}

    if (!document.body) return null;

    // 2. Google Account button / avatar aria-label
    const selectors = [
      'a[aria-label*="Google Account" i]',
      'button[aria-label*="Google Account" i]',
      'a[href*="SignOutOptions"]',
      '[data-email]',
      'img[aria-label*="@"]',
      '[aria-label*="@"]'
    ];
    for (const sel of selectors) {
      try {
        const nodes = document.querySelectorAll(sel);
        for (const n of nodes) {
          const raw =
            n.getAttribute("data-email") ||
            n.getAttribute("aria-label") ||
            n.getAttribute("title") ||
            "";
          const m = raw.match(emailRe);
          if (m) return m[0].toLowerCase();
        }
      } catch (_) {}
    }
    return null;
  }

  function detectPlanTier(discoveredModels) {
    if (Array.isArray(discoveredModels) && discoveredModels.length > 0) {
      const carbon = discoveredModels.find(m => /carbon/i.test(`${m.title} ${m.subtitle}`));
      if (carbon && !carbon.is_locked) return "Ultra";
      const neon = discoveredModels.find(m => /neon/i.test(`${m.title} ${m.subtitle}`));
      if (neon && !neon.is_locked) return "Pro";
    }
    if (!document.body) return null;
    const pill = (findModelPillButton()?.innerText || "").toLowerCase();
    if (pill.includes("carbon")) return "Ultra";
    const sidebarText = (document.querySelector("bard-sidenav, nav, aside")?.innerText || "");
    if (/\bUltra\b/.test(sidebarText)) return "Ultra";
    if (/\bPro\b/.test(sidebarText)) return "Pro";
    return null;
  }

  function checkAuthState() {
    if (location.hostname.includes("accounts.google.com")) {
      return { authenticated: false, url: location.href, reason: "On Google sign-in page", account_email: null, plan_tier: null };
    }
    if (!document.body) {
      return { authenticated: false, url: location.href, reason: "Document body still loading", account_email: null, plan_tier: null };
    }
    const signInBtn = Array.from(document.querySelectorAll('a[href*="ServiceLogin"], a[href*="accounts.google.com"], button'))
      .find(el => isVisible(el) && /^(sign in|log in)$/i.test((el.innerText || "").trim()));
    const composer = findComposerInput();
    if (signInBtn && !composer) {
      return { authenticated: false, url: location.href, reason: "Sign-in button visible without composer", account_email: null, plan_tier: null };
    }
    return {
      authenticated: Boolean(composer),
      url: location.href,
      active_pill: (findModelPillButton()?.innerText || "").trim(),
      account_email: detectAccountEmail(),
      plan_tier: detectPlanTier(null)
    };
  }

  function findVisibleMenuItems(root) {
    const scope = root || document;
    const seen = new Set();
    const out = [];
    const nodes = scope.querySelectorAll(
      '.cdk-overlay-pane [role="menuitem"], .cdk-overlay-pane [role="menuitemradio"], .cdk-overlay-pane [role="option"], .cdk-overlay-pane gem-menu-item, .cdk-overlay-pane button.mat-mdc-menu-item'
    );
    for (const el of nodes) {
      if (seen.has(el) || !isVisible(el)) continue;
      seen.add(el);
      out.push(el);
    }
    return out;
  }

  function hasLockIndicator(itemEl) {
    const testId = (itemEl.getAttribute("data-test-id") || "").toLowerCase();
    if (testId.includes("upsell") || testId.includes("locked")) {
      return { locked: true, reason: "Upgrade required on this Google account tier" };
    }
    if (itemEl.getAttribute("aria-disabled") === "true" || itemEl.hasAttribute("disabled")) {
      return { locked: true, reason: "Menu item disabled on account" };
    }
    if (itemEl.classList.contains("disabled") || itemEl.classList.contains("locked")) {
      return { locked: true, reason: "Locked CSS class" };
    }
    const icons = Array.from(itemEl.querySelectorAll('mat-icon, [class*="icon"], i, span'));
    for (const ic of icons) {
      const t = (
        ic.getAttribute("fonticon") ||
        ic.getAttribute("data-mat-icon-name") ||
        ic.getAttribute("aria-label") ||
        ic.innerText ||
        ""
      ).trim().toLowerCase();
      if (t === "lock" || t === "lock_outline" || t.includes("locked") || t.includes("upgrade")) {
        return { locked: true, reason: "Account upgrade required (lock icon)" };
      }
    }
    const itemAria = (itemEl.getAttribute("aria-label") || "").toLowerCase();
    if (itemAria.includes("lock") || itemAria.includes("upgrade") || itemAria.includes("unavailable")) {
      return { locked: true, reason: itemAria };
    }
    return { locked: false, reason: null };
  }

  function hasSelectedIndicator(itemEl) {
    if (
      itemEl.getAttribute("aria-checked") === "true" ||
      itemEl.getAttribute("aria-selected") === "true" ||
      itemEl.classList.contains("selected")
    ) {
      return true;
    }
    const icons = Array.from(itemEl.querySelectorAll("mat-icon"));
    for (const ic of icons) {
      const t = (
        ic.getAttribute("fonticon") ||
        ic.getAttribute("data-mat-icon-name") ||
        ic.innerText ||
        ""
      ).trim().toLowerCase();
      if (t === "check" || t === "done") return true;
    }
    return false;
  }

  async function closeMenus() {
    if (!document.body) return;
    document.body.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    const backdrop = document.querySelector(".cdk-overlay-backdrop");
    if (backdrop) backdrop.click();
    await sleep(100);
  }

  function modelQueryMatchesText(query, text) {
    if (!query || !text) return false;
    const q = query.toLowerCase().replace(/-/g, " ").trim();
    const t = text.toLowerCase();
    if (t.includes(q)) return true;
    const lastWord = q.split(/\s+/).pop();
    if (lastWord && lastWord.length >= 3 && t.includes(lastWord)) return true;
    return false;
  }

  // Opens model picker, discovers available & locked models + thinking levels on this account.
  // When skipIfMatched is true and pill+thinking already match, skips UI clicks (~800ms faster).
  async function scanModelsAndThinking(targetModelQuery, targetThinkingQuery, skipIfMatched) {
    const pill = findModelPillButton();
    if (!pill) {
      return { ok: false, error: "Model selector pill not found", models: [], thinking_levels: [], account_email: detectAccountEmail() };
    }

    const activePillText = (pill.innerText || "").trim();
    if (
      skipIfMatched &&
      targetModelQuery &&
      modelQueryMatchesText(targetModelQuery, activePillText) &&
      (!targetThinkingQuery || (LAST_APPLIED_THINKING && LAST_APPLIED_THINKING.toLowerCase() === targetThinkingQuery.toLowerCase()))
    ) {
      return {
        ok: true,
        fast_skipped: true,
        active_pill: activePillText,
        current_thinking: LAST_APPLIED_THINKING || targetThinkingQuery || "Low",
        thinking_levels: ["Low", "Medium", "High"],
        account_email: detectAccountEmail(),
        plan_tier: detectPlanTier(null),
        models: []
      };
    }

    // Ensure no stale overlay menu is already open before clicking the model pill
    if (findVisibleMenuItems().length > 0) {
      await closeMenus();
    }

    let rawItems = [];
    for (let openAttempt = 0; openAttempt < 3; openAttempt++) {
      pill.click();
      for (let w = 0; w < 14; w++) {
        await sleep(80);
        rawItems = findVisibleMenuItems();
        if (rawItems.length > 0) break;
      }
      if (rawItems.length > 0) break;
      pill.dispatchEvent(new MouseEvent("mousedown", { bubbles: true }));
      pill.dispatchEvent(new MouseEvent("mouseup", { bubbles: true }));
      await sleep(350);
      rawItems = findVisibleMenuItems();
      if (rawItems.length > 0) break;
      await closeMenus();
      await sleep(300);
    }

    const discovered = [];
    let thinkingTrigger = null;
    let currentThinking = LAST_APPLIED_THINKING || "Low";

    for (const item of rawItems) {
      const lines = (item.innerText || "")
        .split("\n")
        .map(s => s.trim())
        .filter(Boolean);
      if (lines.length === 0) continue;

      const joined = lines.join(" ");
      if (/thinking level/i.test(joined)) {
        thinkingTrigger = item;
        continue;
      }

      const isNew = lines.some(l => /^new$/i.test(l));
      const cleanLines = lines.filter(l => !/^new$/i.test(l) && l !== "check" && l !== "lock");
      const title = cleanLines[0] || lines[0];
      const subtitle = cleanLines.slice(1).join(" ");
      const lockInfo = hasLockIndicator(item);
      const isSelected = hasSelectedIndicator(item);

      discovered.push({
        el: item,
        title,
        subtitle,
        is_new: isNew,
        is_selected: isSelected,
        is_locked: lockInfo.locked,
        lock_reason: lockInfo.reason
      });
    }

    // 1. Switch model FIRST (only if target differs from currently selected)
    let switchedModel = null;
    if (targetModelQuery) {
      const match = discovered.find(d => modelQueryMatchesText(targetModelQuery, `${d.title} ${d.subtitle}`));
      if (match) {
        if (match.is_locked) {
          await closeMenus();
          return {
            ok: false,
            locked: true,
            error: `Model '${targetModelQuery}' is locked on this Google account`,
            account_email: detectAccountEmail(),
            plan_tier: detectPlanTier(discovered),
            models: discovered.map(({ el, ...rest }) => rest),
            thinking_levels: ["Low", "Medium", "High"],
            current_thinking: currentThinking
          };
        }
        if (!match.is_selected) {
          match.el.click();
          await sleep(220);
          switchedModel = (findModelPillButton()?.innerText || "").trim();
          // Re-open menu if we also need to inspect/apply thinking level
          if (targetThinkingQuery) {
            const p2 = findModelPillButton();
            if (p2) {
              p2.click();
              await sleep(240);
              const fresh = findVisibleMenuItems();
              thinkingTrigger = fresh.find(el => /thinking level/i.test(el.innerText || "")) || null;
            }
          }
        }
      }
    }

    // 2. Inspect & apply Thinking Level submenu
    let thinkingLevels = ["Low", "Medium", "High"];
    if (thinkingTrigger && isVisible(thinkingTrigger)) {
      thinkingTrigger.dispatchEvent(new MouseEvent("mouseenter", { bubbles: true }));
      thinkingTrigger.click();
      await sleep(220);

      const allItems = findVisibleMenuItems();
      const subItems = allItems.filter(c => {
        const txt = (c.innerText || "").trim();
        return /\b(low|medium|high)\b/i.test(txt) && !/thinking level/i.test(txt);
      });

      if (subItems.length > 0) {
        thinkingLevels = [];
        for (const s of subItems) {
          const firstLine = (s.innerText || "").split("\n").map(x => x.trim()).filter(Boolean)[0] || "";
          if (firstLine && !thinkingLevels.includes(firstLine)) thinkingLevels.push(firstLine);
          const sel = hasSelectedIndicator(s);
          if (sel) {
            currentThinking = firstLine;
            LAST_APPLIED_THINKING = firstLine;
          }

          if (targetThinkingQuery && firstLine.toLowerCase() === targetThinkingQuery.toLowerCase()) {
            if (!sel) {
              s.click();
              await sleep(160);
            }
            currentThinking = firstLine;
            LAST_APPLIED_THINKING = firstLine;
          }
        }
      }
    }

    await closeMenus();

    return {
      ok: true,
      switched_model: switchedModel,
      active_pill: (findModelPillButton()?.innerText || "").trim(),
      current_thinking: currentThinking,
      thinking_levels: thinkingLevels,
      account_email: detectAccountEmail(),
      plan_tier: detectPlanTier(discovered),
      models: discovered.map(({ el, ...rest }) => rest)
    };
  }

  function extractThinkingText(responseEl) {
    if (!responseEl) return null;
    const container = responseEl.closest("model-response") || responseEl;
    const thoughts = container.querySelector("model-thoughts .thoughts-content, model-thoughts .markdown, model-thoughts");
    if (!thoughts) return null;
    const raw = (thoughts.innerText || "")
      .replace(/^(show|hide)\s+thinking\s*/i, "")
      .trim();
    return raw.length > 0 ? raw : null;
  }

  // Convert a rendered Gemini response container into clean Markdown preserving code fences
  function domNodeToMarkdown(root) {
    if (!root) return "";

    function walk(node) {
      if (node.nodeType === Node.TEXT_NODE) {
        return node.nodeValue || "";
      }
      if (node.nodeType !== Node.ELEMENT_NODE) return "";

      const tag = node.tagName.toLowerCase();
      if (
        tag === "button" ||
        tag === "mat-icon" ||
        tag === "svg" ||
        tag === "model-thoughts" ||
        node.getAttribute("role") === "toolbar" ||
        node.classList.contains("code-block-decoration") ||
        node.classList.contains("response-footer") ||
        node.classList.contains("thoughts-container")
      ) {
        return "";
      }

      if (tag === "pre") {
        const codeEl = node.querySelector("code");
        let lang = "";
        const prev = node.previousElementSibling;
        if (prev && (prev.innerText || "").trim().length < 24) {
          const candidate = (prev.innerText || "").trim().split(/\s+/)[0].toLowerCase();
          if (/^[a-z0-9_+#.-]+$/.test(candidate) && candidate !== "copy") {
            lang = candidate;
          }
        }
        if (!lang && codeEl) {
          const cls = codeEl.className || "";
          const m = cls.match(/language-([a-z0-9_+-]+)/i);
          if (m) lang = m[1];
        }
        const rawCode = (codeEl ? codeEl.textContent : node.textContent) || "";
        return `\n\`\`\`${lang}\n${rawCode.replace(/\n$/, "")}\n\`\`\`\n\n`;
      }

      if (tag === "code") {
        return "`" + (node.textContent || "") + "`";
      }

      let childrenText = "";
      for (const child of node.childNodes) {
        childrenText += walk(child);
      }

      if (/^h[1-6]$/.test(tag)) {
        const level = parseInt(tag[1], 10);
        return `\n${"#".repeat(level)} ${childrenText.trim()}\n\n`;
      }
      if (tag === "p" || tag === "div") {
        if (
          node.nextElementSibling &&
          node.nextElementSibling.tagName.toLowerCase() === "pre" &&
          childrenText.trim().length < 24
        ) {
          return "";
        }
        return childrenText.trim() ? `${childrenText}\n\n` : "";
      }
      if (tag === "br") return "\n";
      if (tag === "strong" || tag === "b") return `**${childrenText}**`;
      if (tag === "em" || tag === "i") return `*${childrenText}*`;
      if (tag === "li") return `- ${childrenText.trim()}\n`;
      if (tag === "ul" || tag === "ol") return `\n${childrenText}\n`;

      return childrenText;
    }

    return walk(root)
      .replace(/\n{3,}/g, "\n\n")
      .trim();
  }

  function getResponseContainers() {
    if (!document.body) return [];
    const selectors = [
      "model-response message-content",
      "model-response .markdown",
      "[data-message-author-role='model']",
      ".model-response-text",
      "message-content"
    ];
    for (const sel of selectors) {
      const list = Array.from(document.querySelectorAll(sel)).filter(isVisible);
      if (list.length > 0) return list;
    }
    return [];
  }

  function detectRateLimitOrBanner() {
    if (!document.body) return null;
    const alertCandidates = Array.from(
      document.querySelectorAll(
        '[role="alert"], [role="status"], snack-bar-container, .mat-mdc-snack-bar-container, .error-message, .quota-banner'
      )
    ).filter(isVisible);

    for (const el of alertCandidates) {
      const txt = (el.innerText || "").trim();
      if (
        /reached (your|the) limit|try again (in|at|later)|too many requests|usage limit|quota|high demand/i.test(
          txt
        )
      ) {
        return txt;
      }
    }

    const bodyText = (document.body.innerText || "");
    const match = bodyText.match(
      /(You've reached your limit[^\n]*|Try again in \d+\s*(?:minutes?|hours?|seconds?)[^\n]*|Try again at \d{1,2}:\d{2}\s*(?:AM|PM)?[^\n]*)/i
    );
    return match ? match[1].trim() : null;
  }

  function detectErrorToast() {
    if (!document.body) return null;
    const alerts = Array.from(
      document.querySelectorAll('[role="alert"], snack-bar-container, .mat-mdc-snack-bar-container, [role="dialog"]')
    ).filter(isVisible);
    for (const el of alerts) {
      const txt = (el.innerText || "").trim();
      if (txt && /something went wrong|couldn't|cannot|unable|error|failed|try again/i.test(txt)) {
        return txt;
      }
    }
    return null;
  }

  function countStoppedMarkers() {
    if (!document.body) return 0;
    return Array.from(document.querySelectorAll("div, span, p")).filter(
      el => isVisible(el) && /^(you stopped this response)$/i.test((el.innerText || "").trim())
    ).length;
  }

  // Only a NEW "You stopped this response" (one that appeared after our prompt was sent) means this
  // turn was stopped. Old markers from earlier stopped replies in the same chat must not count.
  function wasResponseStopped() {
    const baseline = typeof window.__gcStoppedBaseline === "number" ? window.__gcStoppedBaseline : 0;
    return countStoppedMarkers() > baseline;
  }

  async function tryInterceptNativeMarkdownCopy(responseEl) {
    const mr = responseEl.closest("model-response") || responseEl.parentElement;
    if (!mr) return null;
    const candidates = Array.from(
      mr.querySelectorAll(
        'message-actions button[aria-label="Copy"], response-container-footer button[aria-label="Copy"], button[aria-label="Copy"]:not([aria-label*="code" i]):not([aria-label*="prompt" i]), [data-test-id*="copy-button"]'
      )
    ).filter(btn => isVisible(btn) && !btn.closest("code-block, pre"));

    const copyBtn = candidates.length > 0 ? candidates[candidates.length - 1] : null;
    if (!copyBtn) return null;

    let captured = null;
    const origWrite = navigator.clipboard && navigator.clipboard.writeText;
    try {
      if (navigator.clipboard) {
        navigator.clipboard.writeText = async function (text) {
          captured = text;
          return Promise.resolve();
        };
      }
      copyBtn.click();
      await sleep(120);
    } catch (_) {
    } finally {
      if (navigator.clipboard && origWrite) {
        navigator.clipboard.writeText = origWrite;
      }
    }
    return captured && captured.trim().length > 0 ? captured.trim() : null;
  }

  async function waitForAttachmentChips(expectedCount) {
    if (!expectedCount || expectedCount <= 0) return { ready: true, count: 0 };
    const deadline = Date.now() + 10000;
    while (Date.now() < deadline) {
      const comp = findComposerInput();
      const scope = comp ? (findComposerContainer(comp.el)?.parentElement || document) : document;
      const previews = Array.from(
        scope.querySelectorAll('uploader-file-preview, file-preview, [data-test-id*="file-preview"], button[aria-label*="Remove file" i], button[aria-label*="Remove image" i], .file-preview-chip, [class*="file-preview"]')
      ).filter(isVisible);
      const spinners = Array.from(
        scope.querySelectorAll('mat-spinner, mat-progress-spinner, [role="progressbar"]')
      ).filter(isVisible);
      if (previews.length >= expectedCount && spinners.length === 0) {
        await sleep(250);
        return { ready: true, count: previews.length };
      }
      await sleep(220);
    }
    await sleep(300);
    return { ready: true, count: expectedCount };
  }

  // TrustedTypes-safe multi-line population for Quill (.ql-editor) & textarea that NEVER truncates at `\n` in headless/unfocused Chrome!
  function populateQuillOrTextarea(el, text) {
    el.focus();
    const raw = String(text || "");
    if (el.tagName.toLowerCase() === "textarea") {
      const setter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value")?.set;
      if (setter) setter.call(el, raw);
      else el.value = raw;
      el.dispatchEvent(new Event("input", { bubbles: true }));
      return;
    }
    const frag = document.createDocumentFragment();
    const lines = raw.replace(/\r\n/g, "\n").split("\n");
    for (const line of lines) {
      const p = document.createElement("p");
      if (line.length === 0) {
        p.appendChild(document.createElement("br"));
      } else {
        p.textContent = line;
      }
      frag.appendChild(p);
    }
    el.replaceChildren(frag);
    el.classList.remove("ql-blank");
    el.dispatchEvent(new InputEvent("input", { bubbles: true, data: raw, inputType: "insertText" }));
  }

  async function submitPrompt(promptText) {
    window.__gcStoppedBaseline = countStoppedMarkers();
    if (!document.body) {
      return { ok: false, error: "Gemini page is still loading (document.body not ready)" };
    }
    const rateBanner = detectRateLimitOrBanner();
    if (rateBanner) {
      return { ok: false, rate_limit: rateBanner };
    }

    const hit = findComposerInput();
    if (!hit) {
      return { ok: false, error: "Gemini input box not found (check login state)" };
    }

    const beforeCount = getResponseContainers().length;
    const input = hit.el;
    populateQuillOrTextarea(input, promptText);

    await sleep(180);

    const bar = findComposerContainer(input);
    const sendBtn =
      (bar && bar.querySelector('button[aria-label*="Send" i], button[mattooltip*="Send" i], button.send-button')) ||
      document.querySelector('button[aria-label*="Send message" i], button.send-button');

    if (sendBtn && isVisible(sendBtn) && !sendBtn.disabled && sendBtn.getAttribute("aria-disabled") !== "true") {
      sendBtn.click();
    } else {
      input.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "Enter",
          code: "Enter",
          keyCode: 13,
          which: 13,
          bubbles: true
        })
      );
    }

    return {
      ok: true,
      before_count: beforeCount,
      healed_selector: hit.selector,
      healed_tier: hit.tier
    };
  }

  // Tier 1 Native Gemini Redo ("try_again" | "longer" | "shorter") on the latest model-response
  async function triggerNativeRedo(mode) {
    window.__gcStoppedBaseline = countStoppedMarkers();
    if (!document.body) return { ok: false, reason: "Document not ready" };
    const mrs = Array.from(document.querySelectorAll("model-response")).filter(isVisible);
    if (mrs.length === 0) return { ok: false, reason: "No model response on page to redo" };

    const lastMr = mrs[mrs.length - 1];
    const redoBtn =
      lastMr.querySelector('button[aria-label="Redo"]') ||
      lastMr.querySelector('button[aria-label*="Redo" i], button[aria-label*="Regenerate" i]') ||
      Array.from(lastMr.querySelectorAll("button")).find(b =>
        b.querySelector('mat-icon[fonticon="refresh"], mat-icon[data-mat-icon-name="refresh"]')
      );

    if (!redoBtn || !isVisible(redoBtn) || redoBtn.disabled) {
      return { ok: false, reason: "Native Redo button not available on latest response" };
    }

    const origCount = getResponseContainers().length;
    const beforeCount = Math.max(0, origCount - 1);
    const targetLabel =
      mode === "longer" ? "longer" : mode === "shorter" ? "shorter" : "try again";

    redoBtn.click();
    await sleep(320);

    // Check if Gemini opened the Redo popover menu ([data-test-id="regenerate-option"])
    const opts = Array.from(
      document.querySelectorAll('[data-test-id="regenerate-option"], .cdk-overlay-pane [role="menuitem"], .cdk-overlay-pane button')
    ).filter(isVisible);

    const optBtn = opts.find(el => (el.innerText || "").toLowerCase().includes(targetLabel));
    if (optBtn) {
      optBtn.click();
    } else if (opts.length > 0) {
      // Fallback to Try again if requested modifier not present
      const fallbackTry = opts.find(el => /try again/i.test(el.innerText || ""));
      if (fallbackTry) fallbackTry.click();
      else {
        await closeMenus();
        return { ok: false, reason: "Redo menu did not contain expected option" };
      }
    }

    // Verify Gemini actually began regenerating (Stop button appears or response count dropped)
    for (let i = 0; i < 16; i++) {
      await sleep(220);
      const rate = detectRateLimitOrBanner();
      if (rate) return { ok: false, rate_limit: rate, reason: rate };
      const errToast = detectErrorToast();
      if (errToast) return { ok: false, reason: errToast };
      const curCount = getResponseContainers().length;
      if (findStopButton() || curCount <= beforeCount) {
        return { ok: true, before_count: beforeCount, method: "native_redo" };
      }
    }

    await closeMenus();
    return { ok: false, reason: "Gemini Redo did not trigger generation within timeout" };
  }

  // Tier 2 Native Gemini In-Place Edit & Revert on any user turn (0-based index)
  async function triggerEditTurn(turnIndex, newPromptText) {
    window.__gcStoppedBaseline = countStoppedMarkers();
    if (!document.body) return { ok: false, reason: "Document not ready" };
    const uqs = Array.from(document.querySelectorAll("user-query")).filter(isVisible);
    if (turnIndex < 0 || turnIndex >= uqs.length) {
      return {
        ok: false,
        reason: `Turn index ${turnIndex} out of range (page has ${uqs.length} turns)`
      };
    }

    // Detect if any turn strictly AFTER turnIndex has an attachment (Gemini often refuses reverting past attachments)
    let laterHasAttachment = false;
    for (let i = turnIndex + 1; i < uqs.length; i++) {
      if (uqs[i].querySelector('img, file-preview, uploader-file-preview, [class*="file"], [class*="attachment"], button[aria-label*="." i]')) {
        laterHasAttachment = true;
        break;
      }
    }

    const uq = uqs[turnIndex];
    const editBtn =
      uq.querySelector('button[aria-label="Edit"]') ||
      uq.querySelector('button[aria-label*="Edit" i]') ||
      Array.from(uq.querySelectorAll("button")).find(b =>
        b.querySelector('mat-icon[fonticon="edit"], mat-icon[data-mat-icon-name="edit"]')
      );

    if (!editBtn || !isVisible(editBtn) || editBtn.disabled || editBtn.getAttribute("aria-disabled") === "true") {
      return {
        ok: false,
        blocked_by_attachment: laterHasAttachment,
        reason: laterHasAttachment
          ? "Cannot edit/revert before an attachment turn in Gemini"
          : "Edit button unavailable on this turn"
      };
    }

    editBtn.click();
    await sleep(320);

    const editor = uq.querySelector('.ql-editor[contenteditable="true"], [contenteditable="true"], textarea');
    if (!editor) {
      return { ok: false, blocked_by_attachment: laterHasAttachment, reason: "Inline turn editor did not open" };
    }

    const setEditorText = (txt) => {
      populateQuillOrTextarea(editor, txt);
    };

    const existingText = (editor.value !== undefined ? editor.value : editor.innerText || "").trim();
    let finalText = (newPromptText || "").trim();
    setEditorText(finalText);
    await sleep(220);

    const findUpdateBtn = () =>
      Array.from(uq.querySelectorAll("button")).find(b =>
        /^(update|save|send)$/i.test((b.innerText || b.getAttribute("aria-label") || "").trim())
      );

    let updBtn = findUpdateBtn();
    // If prompt text is unchanged, Gemini leaves Update disabled; toggle a harmless trailing space so Angular enables it
    if (updBtn && updBtn.disabled && finalText === existingText) {
      setEditorText(finalText + " ");
      await sleep(220);
      updBtn = findUpdateBtn();
    }

    if (!updBtn || updBtn.disabled) {
      const cancelBtn = Array.from(uq.querySelectorAll("button")).find(b =>
        /cancel/i.test((b.innerText || b.getAttribute("aria-label") || "").trim())
      );
      if (cancelBtn) cancelBtn.click();
      return {
        ok: false,
        blocked_by_attachment: laterHasAttachment,
        reason: "Update button remained disabled (Gemini blocked in-place edit)"
      };
    }

    const beforeCount = turnIndex; // Responses after reverting to turnIndex will start from count = turnIndex
    updBtn.click();

    // Verify Gemini actually accepted the revert & started streaming
    for (let i = 0; i < 16; i++) {
      await sleep(240);
      const rate = detectRateLimitOrBanner();
      if (rate) return { ok: false, rate_limit: rate, reason: rate };
      const errToast = detectErrorToast();
      if (errToast) {
        const cancelBtn = Array.from(uq.querySelectorAll("button")).find(b =>
          /cancel/i.test((b.innerText || "").trim())
        );
        if (cancelBtn) cancelBtn.click();
        return { ok: false, blocked_by_attachment: laterHasAttachment, reason: errToast };
      }
      const curUsers = document.querySelectorAll("user-query").length;
      const curResps = getResponseContainers().length;
      if (findStopButton() || curUsers <= turnIndex + 1 && curResps <= turnIndex) {
        return { ok: true, before_count: beforeCount, method: "edit_in_place" };
      }
    }

    const cancelBtn = Array.from(uq.querySelectorAll("button")).find(b =>
      /cancel/i.test((b.innerText || "").trim())
    );
    if (cancelBtn) cancelBtn.click();
    return {
      ok: false,
      blocked_by_attachment: laterHasAttachment,
      reason: "Gemini did not start regenerating after Update"
    };
  }

  function inspectThreadState() {
    if (!document.body) return { user_count: 0, model_count: 0, has_redo_on_last: false, attachment_turns: [], url: location.href };
    const uqs = Array.from(document.querySelectorAll("user-query"));
    const mrs = Array.from(document.querySelectorAll("model-response"));
    const lastMr = mrs.length > 0 ? mrs[mrs.length - 1] : null;
    const hasRedo = Boolean(lastMr && lastMr.querySelector('button[aria-label="Redo"], button[aria-label*="Regenerate" i]'));
    const attachmentTurns = [];
    uqs.forEach((uq, idx) => {
      if (uq.querySelector('img, file-preview, uploader-file-preview, button[aria-label*="." i]')) {
        attachmentTurns.push(idx);
      }
    });
    return {
      user_count: uqs.length,
      model_count: mrs.length,
      has_redo_on_last: hasRedo,
      attachment_turns: attachmentTurns,
      url: location.href
    };
  }

  function pollGenerationState(beforeCount) {
    if (!document.body) {
      return { status: "waiting", text: "", url: location.href };
    }
    const rateBanner = detectRateLimitOrBanner();
    if (rateBanner) {
      return { status: "rate_limited", rate_limit: rateBanner };
    }

    const stopBtn = findStopButton();
    const responses = getResponseContainers();
    const hasNewResponse = responses.length > beforeCount;
    const latestEl = hasNewResponse ? responses[responses.length - 1] : null;
    const currentMarkdown = latestEl ? domNodeToMarkdown(latestEl) : "";
    const thinkingText = latestEl ? extractThinkingText(latestEl) : null;

    if (!hasNewResponse && wasResponseStopped()) {
      return { status: "stopped", text: "" };
    }

    let hasCompletionToolbar = false;
    if (latestEl) {
      let parent = latestEl;
      for (let i = 0; i < 4 && parent && parent.parentElement; i++) {
        parent = parent.parentElement;
        const copyOrRedo = parent.querySelector(
          'button[aria-label="Copy"], button[aria-label="Redo"], button[aria-label*="Copy" i]:not([aria-label*="code" i]):not([aria-label*="prompt" i]), button[aria-label*="Good response" i], button[aria-label*="Regenerate" i]'
        );
        if (copyOrRedo && isVisible(copyOrRedo)) {
          hasCompletionToolbar = true;
          break;
        }
      }
    }

    if (stopBtn) {
      return {
        status: "streaming",
        text: currentMarkdown,
        thinking: thinkingText,
        url: location.href
      };
    }

    if (hasNewResponse && (hasCompletionToolbar || currentMarkdown.length > 0)) {
      return {
        status: "maybe_complete",
        has_toolbar: hasCompletionToolbar,
        text: currentMarkdown,
        thinking: thinkingText,
        url: location.href
      };
    }

    return { status: "waiting", text: "", url: location.href };
  }

  async function finalizeLatestResponse(beforeCount) {
    const responses = getResponseContainers();
    if (responses.length <= beforeCount) {
      return { text: "", thinking: null, url: location.href };
    }
    const latest = responses[responses.length - 1];
    const nativeCopied = await tryInterceptNativeMarkdownCopy(latest);
    const fallbackDom = domNodeToMarkdown(latest);
    const thinking = extractThinkingText(latest);
    return {
      text: nativeCopied || fallbackDom,
      thinking,
      source: nativeCopied ? "native_copy_buffer" : "dom_markdown_serializer",
      url: location.href
    };
  }

  function clickStopGeneration() {
    const stopBtn = findStopButton();
    if (stopBtn) {
      stopBtn.click();
      return { stopped: true };
    }
    return { stopped: false };
  }

  window.__GEMINICODE_BRIDGE_V5__ = true;
  window.__GEMINICODE_BRIDGE__ = {
    detectAccountEmail,
    checkAuthState,
    scanModelsAndThinking,
    waitForAttachmentChips,
    submitPrompt,
    triggerNativeRedo,
    triggerEditTurn,
    inspectThreadState,
    pollGenerationState,
    finalizeLatestResponse,
    clickStopGeneration
  };
})();
