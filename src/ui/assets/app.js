(() => {
  "use strict";

  const VALID_VIEWS = ["sources", "browser", "changes", "sql"];
  const THEME_STORAGE_KEY = "citadel-theme";
  const HEALTH_PAGE_SIZE = 50;

  const SQL_PRESETS = [
    {
      label: "v_sources overview",
      sql: "SELECT id, name, kind, status, active_pages, stale_pages, error_pages, total_words, last_synced_at\nFROM v_sources\nORDER BY name",
    },
    {
      label: "FTS5 search sections",
      sql: "SELECT s.name AS source, p.uri, sec.heading_path, snippet(sections_fts, 1, '[', ']', '...', 18) AS excerpt\nFROM sections_fts\nJOIN sections sec ON sec.id = sections_fts.rowid\nJOIN pages p ON p.id = sec.page_id\nJOIN sources s ON s.id = p.source_id\nWHERE sections_fts MATCH 'vault OR doc OR guide'\nLIMIT 25",
    },
    {
      label: "Recent diffs",
      sql: "SELECT page_id, source_name, uri, title, changed_at\nFROM v_recent_changes\nLIMIT 25",
    },
    {
      label: "Stale & error pages",
      sql: "SELECT s.name AS source, p.uri, p.status, p.http_status, p.error_message, p.last_checked_at\nFROM pages p\nJOIN sources s ON s.id = p.source_id\nWHERE p.status IN ('stale', 'error')\nORDER BY p.last_checked_at DESC\nLIMIT 50",
    },
    {
      label: "Sync history",
      sql: "SELECT s.name AS source, r.status, r.pages_added, r.pages_updated, r.pages_unchanged, r.pages_stale, r.pages_failed, r.started_at\nFROM sync_runs r\nJOIN sources s ON s.id = r.source_id\nORDER BY r.started_at DESC\nLIMIT 25",
    },
  ];

  const state = {
    view: "sources",
    sources: [],
    pendingDeleteSource: null,
    browserPages: [],
    selectedPageId: null,
    currentPageDetail: null,
    detailMode: "sections",
    renderFormat: "rendered",
    changesRows: [],
    selectedChangePageId: null,
    currentDiffText: "",
    diffWrap: false,
    healthPages: [],
    healthTruncated: false,
    filteredHealthPages: [],
    healthPageIdx: 0,
    sqlHasRun: false,
    lastSqlResult: null,
    addSourceKind: "web",
    editingSource: null,
    browserSearchSeq: 0,
    totalsSeq: 0,
  };

  function el(id) {
    return document.getElementById(id);
  }

  function escapeHtml(value) {
    return String(value ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function formatNumber(n) {
    const num = Number(n || 0);
    return Number.isFinite(num) ? num.toLocaleString() : "0";
  }

  // Same rules as `ingest::format_bytes`: B, KB, MB, GB, base 1024, one decimal above bytes.
  function formatBytes(n) {
    const bytes = Math.max(0, Math.floor(Number(n || 0)));
    if (!Number.isFinite(bytes) || bytes < 1024) return `${Number.isFinite(bytes) ? bytes : 0} B`;
    const units = ["KB", "MB", "GB"];
    let value = bytes / 1024;
    let unit = 0;
    while (value >= 1023.95 && unit + 1 < units.length) {
      value /= 1024;
      unit += 1;
    }
    return `${value.toFixed(1)} ${units[unit]}`;
  }

  function formatTimestamp(iso) {
    if (!iso) return "Never";
    const parsed = new Date(iso);
    if (Number.isNaN(parsed.getTime())) return String(iso);
    return parsed.toISOString().replace("T", " ").slice(0, 16) + "Z";
  }

  function formatRelativeTime(iso) {
    if (!iso) return "Never";
    const parsed = new Date(iso);
    if (Number.isNaN(parsed.getTime())) return String(iso);
    const diffSecs = Math.max(0, Math.floor((Date.now() - parsed.getTime()) / 1000));
    if (diffSecs < 60) return "just now";
    const mins = Math.floor(diffSecs / 60);
    if (mins < 60) return `${mins}m ago`;
    const hours = Math.floor(mins / 60);
    if (hours < 24) return `${hours}h ago`;
    const days = Math.floor(hours / 24);
    if (days < 30) return `${days}d ago`;
    return parsed.toISOString().slice(0, 10);
  }

  function renderTimeCellContent(iso) {
    if (!iso) return '<span class="null-val">Never</span>';
    const exact = formatTimestamp(iso);
    const rel = formatRelativeTime(iso);
    return `<span class="mono time-cell" title="${escapeHtml(exact)}">${escapeHtml(rel)}</span>`;
  }

  async function copyTextToClipboard(text, okMessage) {
    try {
      await navigator.clipboard.writeText(String(text || ""));
      showToast(okMessage);
    } catch {
      showToast("Clipboard access unavailable in this browser context", true);
    }
  }

  function renderStatusBadge(status) {
    const clean = String(status || "idle").toLowerCase();
    const icons = {
      ok: '<svg class="badge-icon" viewBox="0 0 16 16" width="12" height="12" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2"><polyline points="3.5 8.5 6.5 11.5 12.5 4.5"></polyline></svg>',
      active: '<svg class="badge-icon" viewBox="0 0 16 16" width="12" height="12" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2"><polyline points="3.5 8.5 6.5 11.5 12.5 4.5"></polyline></svg>',
      stale: '<svg class="badge-icon" viewBox="0 0 16 16" width="12" height="12" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2"><circle cx="8" cy="8" r="6"></circle><line x1="8" y1="5" x2="8" y2="8.5"></line><circle cx="8" cy="11.2" r="0.6" fill="currentColor"></circle></svg>',
      error: '<svg class="badge-icon" viewBox="0 0 16 16" width="12" height="12" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2"><line x1="4.5" y1="4.5" x2="11.5" y2="11.5"></line><line x1="11.5" y1="4.5" x2="4.5" y2="11.5"></line></svg>',
      syncing: '<svg class="badge-icon" viewBox="0 0 16 16" width="12" height="12" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2"><path d="M13.5 8a5.5 5.5 0 1 1-1.6-3.9"></path><polyline points="13.5 2.5 13.5 5.5 10.5 5.5"></polyline></svg>',
      idle: '<svg class="badge-icon" viewBox="0 0 16 16" width="12" height="12" aria-hidden="true" fill="none" stroke="currentColor" stroke-width="2"><circle cx="8" cy="8" r="4"></circle></svg>',
    };
    const svg = icons[clean] || icons.idle;
    return `<span class="badge badge-${escapeHtml(clean)}">${svg}<span>${escapeHtml(clean)}</span></span>`;
  }

  function showToast(message, isError = false) {
    const region = el("toast-region");
    if (!region) return;
    const node = document.createElement("div");
    node.className = isError ? "toast toast-error" : "toast";
    node.textContent = message;
    region.appendChild(node);
    window.setTimeout(() => {
      node.remove();
    }, 3600);
  }

  async function apiRequest(path, options = {}) {
    const init = {
      method: options.method || "GET",
      headers: { Accept: "application/json", ...(options.headers || {}) },
    };
    if (options.body !== undefined) {
      init.headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(options.body);
    }
    const resp = await fetch(path, init);
    const text = await resp.text();
    let payload = null;
    if (text) {
      try {
        payload = JSON.parse(text);
      } catch {
        payload = { error: text };
      }
    }
    if (!resp.ok) {
      const msg =
        (payload && payload.error) ||
        `Request failed (${resp.status} ${resp.statusText})`;
      throw new Error(msg);
    }
    return options.withHeaders ? { payload, headers: resp.headers } : payload;
  }

  // GET a Page list. The server cuts a list at its limit (default 1000) and says so
  // in a header, so the count can read "1000+" instead of looking complete.
  async function fetchPageList(path) {
    const { payload, headers } = await apiRequest(path, { withHeaders: true });
    return {
      pages: Array.isArray(payload) ? payload : [],
      truncated: headers.get("X-Citadel-Truncated") === "true",
    };
  }

  function formatPageCount(list) {
    return list.truncated ? `${list.pages.length}+` : String(list.pages.length);
  }

  // Zero-dependency XSS-safe Markdown renderer
  function sanitizeHref(rawUrl) {
    const trimmed = String(rawUrl || "").trim();
    if (!trimmed) return "";
    // `//host` and `/\host` are protocol-relative: they leave this origin.
    if (trimmed.startsWith("//") || trimmed.startsWith("/\\")) return "";
    if (trimmed.startsWith("/") || trimmed.startsWith("#")) return trimmed;
    try {
      const parsed = new URL(trimmed);
      if (parsed.protocol === "https:" || parsed.protocol === "http:") {
        return parsed.toString();
      }
    } catch {
      return "";
    }
    return "";
  }

  function renderInlineMarkdown(raw) {
    // Page text may itself contain NUL bytes (possible at level none): neutralize them first,
    // so it can never forge a `\u0000TOK<n>\u0000` placeholder and pick rendered HTML.
    const text = String(raw || "").replace(/\u0000/g, "\uFFFD");
    const tokens = [];
    const stash = (html) => {
      const key = `\u0000TOK${tokens.length}\u0000`;
      tokens.push(html);
      return key;
    };

    let working = text.replace(/`([^`\n]+)`/g, (_, code) =>
      stash(`<code>${escapeHtml(code)}</code>`)
    );

    working = working.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, (_, label, url) => {
      const safeHref = escapeHtml(sanitizeHref(url));
      const safeLabel = escapeHtml(label);
      if (!safeHref) return safeLabel;
      const attrs = safeHref.startsWith("#")
        ? `href="${safeHref}"`
        : `target="_blank" rel="noopener noreferrer" href="${safeHref}"`;
      return stash(`<a ${attrs}>${safeLabel}</a>`);
    });

    let escaped = escapeHtml(working);
    escaped = escaped.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
    escaped = escaped.replace(/(^|[\s(])\*([^*\n]+)\*(?=[\s).,!?:;]|$)/g, "$1<em>$2</em>");

    return escaped.replace(/\u0000TOK(\d+)\u0000/g, (_, idx) => tokens[Number(idx)] || "");
  }

  function renderMarkdownBlocks(segment) {
    const lines = String(segment || "").split("\n");
    const out = [];
    let para = [];
    let listItems = [];
    let listTag = null;
    let quoteLines = [];

    const flushPara = () => {
      if (!para.length) return;
      out.push(`<p>${renderInlineMarkdown(para.join(" "))}</p>`);
      para = [];
    };

    const flushList = () => {
      if (!listItems.length || !listTag) return;
      out.push(`<${listTag}>${listItems.map((item) => `<li>${renderInlineMarkdown(item)}</li>`).join("")}</${listTag}>`);
      listItems = [];
      listTag = null;
    };

    const flushQuote = () => {
      if (!quoteLines.length) return;
      out.push(`<blockquote><p>${renderInlineMarkdown(quoteLines.join(" "))}</p></blockquote>`);
      quoteLines = [];
    };

    for (const rawLine of lines) {
      const line = rawLine.trimEnd();
      const trimmed = line.trim();

      if (!trimmed) {
        flushPara();
        flushList();
        flushQuote();
        continue;
      }

      const headingMatch = trimmed.match(/^(#{1,4})\s+(.+)$/);
      if (headingMatch) {
        flushPara();
        flushList();
        flushQuote();
        const level = Math.min(4, headingMatch[1].length);
        out.push(`<h${level}>${renderInlineMarkdown(headingMatch[2])}</h${level}>`);
        continue;
      }

      if (/^(?:---|\*\*\*|___)$/.test(trimmed)) {
        flushPara();
        flushList();
        flushQuote();
        out.push("<hr>");
        continue;
      }

      const quoteMatch = trimmed.match(/^(?:>|->)\s?(.*)$/);
      if (quoteMatch) {
        flushPara();
        flushList();
        quoteLines.push(quoteMatch[1]);
        continue;
      }
      flushQuote();

      const ulMatch = line.match(/^\s*[-*+]\s+(.+)$/);
      if (ulMatch) {
        flushPara();
        if (listTag && listTag !== "ul") flushList();
        listTag = "ul";
        listItems.push(ulMatch[1]);
        continue;
      }

      const olMatch = line.match(/^\s*\d+\.\s+(.+)$/);
      if (olMatch) {
        flushPara();
        if (listTag && listTag !== "ol") flushList();
        listTag = "ol";
        listItems.push(olMatch[1]);
        continue;
      }

      flushList();
      para.push(trimmed);
    }

    flushPara();
    flushList();
    flushQuote();
    return out.join("");
  }

  function renderMarkdown(md) {
    const normalized = String(md || "").replace(/\r\n?/g, "\n");
    if (!normalized.trim()) {
      return '<div class="empty-state">Empty section.</div>';
    }

    const parts = [];
    const fenceRe = /```([^\n`]*)\n([\s\S]*?)```/g;
    let lastIdx = 0;
    let match;

    while ((match = fenceRe.exec(normalized)) !== null) {
      if (match.index > lastIdx) {
        parts.push(renderMarkdownBlocks(normalized.slice(lastIdx, match.index)));
      }
      const lang = (match[1] || "").trim() || "code";
      const code = match[2].replace(/\n$/, "");
      parts.push(
        `<div class="md-code-wrap"><div class="md-code-header"><span>${escapeHtml(lang)}</span><button type="button" class="btn btn-ghost btn-xs" data-copy-code="1">Copy</button></div><pre class="md-code-pre"><code>${escapeHtml(code)}</code></pre></div>`
      );
      lastIdx = fenceRe.lastIndex;
    }

    if (lastIdx < normalized.length) {
      parts.push(renderMarkdownBlocks(normalized.slice(lastIdx)));
    }

    return `<div class="md-prose">${parts.join("")}</div>`;
  }

  // Theme management (supports automatic prefers-color-scheme + persisted override)
  function getEffectiveTheme() {
    const attr = document.documentElement.getAttribute("data-theme");
    if (attr === "light" || attr === "dark") return attr;
    const stored = window.localStorage.getItem(THEME_STORAGE_KEY);
    if (stored === "light" || stored === "dark") return stored;
    return window.matchMedia &&
      window.matchMedia("(prefers-color-scheme: dark)").matches
      ? "dark"
      : "light";
  }

  function applyTheme(theme, persist) {
    if (theme === "light" || theme === "dark") {
      document.documentElement.setAttribute("data-theme", theme);
      if (persist) {
        window.localStorage.setItem(THEME_STORAGE_KEY, theme);
      }
    } else {
      document.documentElement.removeAttribute("data-theme");
    }
    updateThemeButton();
  }

  function updateThemeButton() {
    const label = el("theme-label");
    const toggle = el("theme-toggle");
    const sun = el("theme-icon-sun");
    const moon = el("theme-icon-moon");
    const active = getEffectiveTheme();
    const isDark = active === "dark";
    const nextText = isDark ? "Light" : "Dark";
    const actionLabel = isDark ? "Switch to light mode" : "Switch to dark mode";
    if (label) label.textContent = nextText;
    if (toggle) {
      toggle.setAttribute("aria-label", actionLabel);
      toggle.setAttribute("title", actionLabel);
    }
    if (sun) sun.hidden = !isDark;
    if (moon) moon.hidden = isDark;
  }

  function initTheme() {
    const queryTheme = new URLSearchParams(window.location.search).get("theme");
    const stored =
      queryTheme === "light" || queryTheme === "dark"
        ? queryTheme
        : window.localStorage.getItem(THEME_STORAGE_KEY);
    if (stored === "light" || stored === "dark") {
      applyTheme(stored, false);
    } else {
      updateThemeButton();
    }
    const toggle = el("theme-toggle");
    if (toggle) {
      toggle.addEventListener("click", () => {
        const next = getEffectiveTheme() === "dark" ? "light" : "dark";
        applyTheme(next, true);
      });
    }
  }

  // Routing
  const VALID_PAGE_STATUSES = ["active", "stale", "error"];

  function parseHashView() {
    const raw = (window.location.hash || "").replace(/^#/, "").trim().toLowerCase();
    const view = raw.split("?")[0];
    return VALID_VIEWS.includes(view) ? view : "sources";
  }

  function parseHashParams() {
    const raw = (window.location.hash || "").replace(/^#/, "");
    const qIdx = raw.indexOf("?");
    return new URLSearchParams(qIdx >= 0 ? raw.slice(qIdx + 1) : "");
  }

  function navigateToBrowser(sourceId, status, pageId = null) {
    const cleanSource =
      sourceId !== null && sourceId !== undefined && sourceId !== ""
        ? String(sourceId)
        : "";
    const cleanStatus = VALID_PAGE_STATUSES.includes(status) ? status : "";

    if (pageId !== null && Number.isFinite(Number(pageId))) {
      state.selectedPageId = Number(pageId);
    }

    const sourceSelect = el("browser-source-select");
    const statusSelect = el("browser-status-select");
    const searchInput = el("browser-search-input");
    const clearBtn = el("btn-clear-browser-search");
    if (sourceSelect) sourceSelect.value = cleanSource;
    if (statusSelect) statusSelect.value = cleanStatus;
    if (searchInput) searchInput.value = "";
    if (clearBtn) clearBtn.hidden = true;

    const params = new URLSearchParams();
    if (cleanSource) params.set("source", cleanSource);
    if (cleanStatus) params.set("status", cleanStatus);
    const qs = params.toString();
    const targetHash = qs ? `#browser?${qs}` : "#browser";

    if (window.location.hash === targetHash) {
      void loadBrowserView();
    } else {
      window.location.hash = targetHash;
    }
  }

  function setActiveView(view, shouldLoad = true) {
    state.view = VALID_VIEWS.includes(view) ? view : "sources";
    if (state.view !== "sources") {
      hidePagesTooltip();
    }

    document.querySelectorAll(".view").forEach((sec) => {
      sec.hidden = sec.getAttribute("data-view") !== state.view;
    });

    document.querySelectorAll(".nav-tab").forEach((tab) => {
      const isMatch = tab.getAttribute("data-view") === state.view;
      tab.classList.toggle("active", isMatch);
      if (isMatch) {
        tab.setAttribute("aria-current", "page");
      } else {
        tab.removeAttribute("aria-current");
      }
    });

    if (shouldLoad) {
      void loadActiveView();
    }
  }

  async function loadActiveView() {
    if (state.view === "sources") {
      await loadSourcesView();
    } else if (state.view === "browser") {
      await loadBrowserView();
    } else if (state.view === "changes") {
      await loadChangesView();
    } else if (state.view === "sql") {
      await loadSqlView();
    }
  }

  // Version & Native Update Popover Fallback
  async function loadVersion() {
    try {
      const data = await apiRequest("/api/version");
      const versionEl = el("app-version");
      if (versionEl && data && data.current_version) {
        versionEl.textContent = `v${data.current_version}`;
      }
      const wrap = el("update-badge-wrap");
      const label = el("update-badge-label");
      const link = el("update-release-link");
      if (!wrap || !label) return;

      if (data && data.update_available && data.latest_version) {
        label.textContent = `Update v${data.latest_version} available`;
        if (link && typeof data.release_url === "string" && /^https?:\/\//i.test(data.release_url)) {
          link.href = data.release_url;
          link.hidden = false;
        } else if (link) {
          link.hidden = true;
        }
        wrap.hidden = false;
      } else {
        wrap.hidden = true;
      }
    } catch {
      // Fail silently if /api/version is unavailable.
    }
  }

  // View 1: Sources
  async function fetchSources() {
    const sources = await apiRequest("/api/sources");
    state.sources = Array.isArray(sources) ? sources : [];
    populateBrowserSourceSelect();
    return state.sources;
  }

  async function loadSourcesView() {
    const tbody = el("sources-tbody");
    try {
      const sources = await fetchSources();
      renderSourcesKpis(sources);
      renderSourcesTable(sources);
      void loadVaultTotals(sources);
    } catch (err) {
      hideVaultTotals();
      if (tbody) {
        tbody.innerHTML = `<tr><td colspan="9" class="empty-cell">Failed to load sources: ${escapeHtml(err.message)}</td></tr>`;
      }
    }
  }

  // Hide the total line and drop any /api/totals response still in flight.
  function hideVaultTotals() {
    state.totalsSeq += 1;
    const line = el("sources-totals");
    if (line) line.hidden = true;
  }

  // Vault total line under the Source table; hidden for an empty vault or a failed read.
  // The Sources' sum comes from the listed sizes, so it always matches the Size column;
  // /api/totals only adds the database file size. A slower, older response is dropped.
  async function loadVaultTotals(sources) {
    const line = el("sources-totals");
    if (!line) return;
    if (sources.length === 0) {
      hideVaultTotals();
      return;
    }
    const sourcesBytes = sources.reduce((acc, s) => acc + Number(s.size_bytes || 0), 0);
    const seq = ++state.totalsSeq;
    try {
      const { database_file_bytes: fileBytes } = await apiRequest("/api/totals");
      if (seq !== state.totalsSeq) return;
      line.textContent = `Sources: ${formatBytes(sourcesBytes)} · database file: ${formatBytes(fileBytes)}`;
      line.title = `${formatNumber(sourcesBytes)} bytes · ${formatNumber(fileBytes)} bytes`;
      line.hidden = false;
    } catch (_err) {
      if (seq !== state.totalsSeq) return;
      line.hidden = true;
    }
  }

  function renderSourcesKpis(sources) {
    const activePages = sources.reduce((acc, s) => acc + Number(s.active_pages || 0), 0);
    const problemPages = sources.reduce(
      (acc, s) => acc + Number(s.stale_pages || 0) + Number(s.error_pages || 0),
      0
    );
    const totalWords = sources.reduce((acc, s) => acc + Number(s.total_words || 0), 0);

    el("kpi-sources").textContent = formatNumber(sources.length);
    el("kpi-active-pages").textContent = formatNumber(activePages);
    el("kpi-problem-pages").textContent = formatNumber(problemPages);
    el("kpi-total-words").textContent = formatNumber(totalWords);

    const problemCard = el("kpi-problem-card");
    if (problemCard) {
      problemCard.classList.toggle("has-problems", problemPages > 0);
    }
  }

  function formatPagesBreakdown(source) {
    const active = Number(source.active_pages || 0);
    const stale = Number(source.stale_pages || 0);
    const errors = Number(source.error_pages || 0);
    const activeWord = active === 1 ? "page" : "pages";
    const errorWord = errors === 1 ? "error" : "errors";
    return `${formatNumber(active)} active ${activeWord} · ${formatNumber(stale)} stale (no longer fetched, last good copy kept) · ${formatNumber(errors)} ${errorWord} (last fetch failed)`;
  }

  function renderPagesCountButton(sourceId, status, label, descId) {
    return `<button type="button" class="pages-count-btn pages-count-${status}" data-action="browse-status" data-id="${sourceId}" data-status="${status}" aria-describedby="${descId}">${label}</button>`;
  }

  function renderPagesCell(s) {
    const active = Number(s.active_pages || 0);
    const stale = Number(s.stale_pages || 0);
    const errors = Number(s.error_pages || 0);
    const breakdown = formatPagesBreakdown(s);
    const descId = `pages-desc-${s.id}`;

    let activeHtml;
    if (active > 0) {
      activeHtml = renderPagesCountButton(s.id, "active", formatNumber(active), descId);
    } else if (stale + errors === 0) {
      activeHtml = `<span class="pages-zero-trigger" tabindex="0" aria-describedby="${descId}">0</span>`;
    } else {
      activeHtml = "<span>0</span>";
    }

    const staleHtml =
      stale > 0
        ? renderPagesCountButton(s.id, "stale", `${formatNumber(stale)} stale`, descId)
        : "";
    const errorHtml =
      errors > 0
        ? renderPagesCountButton(s.id, "error", `${formatNumber(errors)} err`, descId)
        : "";

    return `<td class="num pages-cell" data-label="Pages" data-pages-tooltip="${escapeHtml(breakdown)}"><span id="${descId}" class="sr-only">${escapeHtml(breakdown)}</span><span class="pages-inline-wrap">${activeHtml}${staleHtml}${errorHtml}</span></td>`;
  }

  let hidePagesTooltip = () => {};

  function positionPagesTooltip(tooltip, anchorEl) {
    const pad = 8;
    const gap = 8;
    tooltip.style.left = "0px";
    tooltip.style.top = "0px";
    const anchorRect = anchorEl.getBoundingClientRect();
    const tipRect = tooltip.getBoundingClientRect();

    let top = anchorRect.top - tipRect.height - gap;
    if (top < pad) {
      top = anchorRect.bottom + gap;
    }
    const maxTop = Math.max(pad, window.innerHeight - tipRect.height - pad);
    top = Math.min(Math.max(pad, top), maxTop);

    const idealLeft = anchorRect.left + anchorRect.width / 2 - tipRect.width / 2;
    const maxLeft = Math.max(pad, window.innerWidth - tipRect.width - pad);
    const left = Math.min(Math.max(pad, idealLeft), maxLeft);

    tooltip.style.top = `${Math.round(top)}px`;
    tooltip.style.left = `${Math.round(left)}px`;
  }

  function initPagesTooltip() {
    const tooltip = el("pages-tooltip");
    const tbody = el("sources-tbody");
    if (!tooltip || !tbody) return;

    if ("popover" in HTMLElement.prototype) {
      const probe = document.createElement("div");
      probe.popover = "hint";
      if (probe.popover !== "hint") {
        tooltip.setAttribute("popover", "manual");
      }
    } else {
      tooltip.hidden = true;
    }

    let activeCell = null;
    let hideTimer = null;

    const cancelHide = () => {
      if (hideTimer !== null) {
        window.clearTimeout(hideTimer);
        hideTimer = null;
      }
    };

    const hideNow = () => {
      cancelHide();
      activeCell = null;
      if (typeof tooltip.hidePopover === "function") {
        try {
          if (tooltip.matches(":popover-open")) {
            tooltip.hidePopover();
          }
        } catch {
          // Ignore if already closed.
        }
      } else {
        tooltip.hidden = true;
      }
    };

    hidePagesTooltip = hideNow;

    const scheduleHide = () => {
      cancelHide();
      hideTimer = window.setTimeout(hideNow, 120);
    };

    const showForCell = (cell) => {
      const text = cell.getAttribute("data-pages-tooltip");
      if (!text) return;
      cancelHide();
      activeCell = cell;
      tooltip.textContent = text;
      if (typeof tooltip.showPopover === "function") {
        try {
          if (!tooltip.matches(":popover-open")) {
            tooltip.showPopover();
          }
        } catch {
          // Ignore if already open.
        }
      } else {
        tooltip.hidden = false;
      }
      positionPagesTooltip(tooltip, cell);
    };

    const handleTriggerEnter = (event) => {
      const cell = event.target.closest("td[data-pages-tooltip]");
      if (cell) showForCell(cell);
    };

    const handleTriggerLeave = (event) => {
      const cell = event.target.closest("td[data-pages-tooltip]");
      if (!cell) return;
      const next = event.relatedTarget;
      if (next && (cell.contains(next) || tooltip.contains(next))) return;
      scheduleHide();
    };

    const hideIfActive = () => {
      if (activeCell) hideNow();
    };

    tbody.addEventListener("mouseover", handleTriggerEnter);
    tbody.addEventListener("focusin", handleTriggerEnter);
    tbody.addEventListener("mouseout", handleTriggerLeave);
    tbody.addEventListener("focusout", handleTriggerLeave);

    tooltip.addEventListener("mouseenter", cancelHide);
    tooltip.addEventListener("mouseleave", (event) => {
      const next = event.relatedTarget;
      if (activeCell && next && activeCell.contains(next)) return;
      scheduleHide();
    });

    document.addEventListener("keydown", (event) => {
      if (event.key === "Escape") hideIfActive();
    });
    window.addEventListener("scroll", hideIfActive, true);
    window.addEventListener("resize", hideIfActive);
  }

  function renderSourcesTable(sources) {
    hidePagesTooltip();
    const tbody = el("sources-tbody");
    if (!tbody) return;
    if (!sources.length) {
      tbody.innerHTML =
        '<tr><td colspan="9" class="empty-cell">No sources indexed yet. Click <strong>+ Add Source</strong> to index a website or local Markdown folder.</td></tr>';
      return;
    }

    tbody.innerHTML = sources
      .map((s) => {
        const tagsHtml =
          Array.isArray(s.tags) && s.tags.length
            ? `<div class="tag-list">${s.tags.map((t) => `<span class="tag">${escapeHtml(t)}</span>`).join("")}</div>`
            : "";

        return `<tr>
          <td class="cell-primary">
            <div class="source-name">${escapeHtml(s.name)}</div>
            <div class="source-origin">${escapeHtml(s.origin)}</div>
            ${tagsHtml}
          </td>
          <td data-label="Kind"><span class="badge badge-kind">${escapeHtml(s.kind)}</span></td>
          <td data-label="Status">${renderStatusBadge(s.status)}</td>
          <td data-label="Safety">${renderSafetyBadges(s)}</td>
          ${renderPagesCell(s)}
          <td class="num" data-label="Words">${formatNumber(s.total_words)}</td>
          <td class="num" data-label="Size"><button type="button" class="pages-count-btn pages-count-active" data-action="size" data-id="${s.id}" data-name="${escapeHtml(s.name)}" title="${formatNumber(s.size_bytes)} bytes. Show the breakdown">${formatBytes(s.size_bytes)}</button></td>
          <td data-label="Last Synced">${renderTimeCellContent(s.last_synced_at)}</td>
          <td class="actions-col" data-label="Actions">
            <div class="action-group">
              <button type="button" class="btn btn-secondary btn-sm" data-action="sync" data-id="${s.id}" data-name="${escapeHtml(s.name)}">Sync</button>
              <button type="button" class="btn btn-secondary btn-sm" data-action="browse" data-id="${s.id}">Browse</button>
              <button type="button" class="btn btn-secondary btn-sm" data-action="edit" data-id="${s.id}">Edit</button>
              <button type="button" class="btn btn-danger-ghost btn-sm" data-action="ask-delete" data-id="${s.id}" data-name="${escapeHtml(s.name)}">Remove</button>
            </div>
          </td>
        </tr>`;
      })
      .join("");
  }

  const SAFETY_LEVELS = ["none", "low", "medium", "high"];

  // The Source's safety level, plus a badge while stored pages wait for re-sanitization.
  function renderSafetyBadges(s) {
    const level = SAFETY_LEVELS.includes(s.safety_level) ? s.safety_level : "unknown";
    const strips = Number(s.pages_with_strips || 0);
    const pending = Number(s.pending_resync_pages || 0);
    const levelBadge = `<span class="badge badge-safety badge-safety-${level}" title="${formatNumber(strips)} pages had content stripped">${escapeHtml(level)}</span>`;
    const pendingBadge =
      pending > 0
        ? ` <span class="badge badge-pending" title="Stored pages sanitized under another level; a replay or Sync updates them">${formatNumber(pending)} pending</span>`
        : "";
    return `<div class="badge-group">${levelBadge}${pendingBadge}</div>`;
  }

  function openConfirmDeleteModal(id, name) {
    state.pendingDeleteSource = { id, name };
    const nameEl = el("confirm-delete-name");
    if (nameEl) nameEl.textContent = name;
    const dialog = el("confirm-delete-dialog");
    if (dialog && typeof dialog.showModal === "function") {
      dialog.showModal();
    }
  }

  function closeConfirmDeleteModal() {
    state.pendingDeleteSource = null;
    const dialog = el("confirm-delete-dialog");
    if (dialog && dialog.open) {
      dialog.close();
    }
  }

  async function executePendingDelete() {
    const target = state.pendingDeleteSource;
    if (!target) return;
    const confirmBtn = el("btn-confirm-delete-source");
    if (confirmBtn) confirmBtn.disabled = true;
    try {
      const removed = await apiRequest(`/api/sources/${target.id}`, { method: "DELETE" });
      closeConfirmDeleteModal();
      showToast(`Removed ${removed.name} (${removed.pages_deleted} pages)`);
      await loadSourcesView();
    } catch (err) {
      showToast(err.message, true);
    } finally {
      if (confirmBtn) confirmBtn.disabled = false;
    }
  }

  async function handleSourcesTableClick(event) {
    const btn = event.target.closest("button[data-action]");
    if (!btn) return;

    const action = btn.getAttribute("data-action");
    const id = Number(btn.getAttribute("data-id"));

    if (action === "browse") {
      navigateToBrowser(id, "");
      return;
    }

    if (action === "browse-status") {
      const status = btn.getAttribute("data-status") || "";
      navigateToBrowser(id, status);
      return;
    }

    if (action === "sync") {
      const name = btn.getAttribute("data-name") || String(id);
      btn.disabled = true;
      try {
        await apiRequest(`/api/sources/${id}/sync`, { method: "POST" });
        showToast(`Sync started for ${name}`);
        window.setTimeout(() => void loadSourcesView(), 600);
      } catch (err) {
        showToast(err.message, true);
      } finally {
        btn.disabled = false;
      }
      return;
    }

    if (action === "edit") {
      await openEditSourceModal(id);
      return;
    }

    if (action === "ask-delete") {
      const name = btn.getAttribute("data-name") || String(id);
      openConfirmDeleteModal(id, name);
      return;
    }

    if (action === "size") {
      await openSizeBreakdown(id, btn.getAttribute("data-name") || String(id));
    }
  }

  // Source detail: the Source's size split into its four parts.
  async function openSizeBreakdown(id, name) {
    try {
      const detail = await apiRequest(`/api/sources/${id}`);
      const size = detail.size || {};
      const parts = [
        ["Page text", size.page_text],
        ["Sections", size.sections],
        ["Search index", size.search_index],
        ["Last changes", size.last_changes],
      ];
      const row = (label, bytes, cls = "") =>
        `<tr class="${cls}"><th scope="row">${label}</th><td class="num" title="${formatNumber(bytes || 0)} bytes">${formatBytes(bytes || 0)}</td></tr>`;
      el("size-breakdown-name").textContent = detail.source?.name || name;
      el("size-breakdown-body").innerHTML =
        parts.map(([label, bytes]) => row(label, bytes)).join("") +
        row("Total", detail.source?.size_bytes, "size-breakdown-total");
      const dialog = el("size-breakdown-dialog");
      if (dialog && typeof dialog.showModal === "function") dialog.showModal();
    } catch (err) {
      showToast(err.message, true);
    }
  }

  // Add Source Modal
  function setAddSourceKind(kind) {
    state.addSourceKind = kind === "local" ? "local" : "web";
    document.querySelectorAll("#add-source-dialog .segmented-btn").forEach((b) => {
      const active = b.getAttribute("data-kind") === state.addSourceKind;
      b.classList.toggle("active", active);
      b.setAttribute("aria-pressed", String(active));
    });
    const label = el("add-origin-label");
    const input = el("add-origin");
    if (state.addSourceKind === "local") {
      label.textContent = "Local Markdown Folder Path";
      input.placeholder = "/path/to/markdown/folder";
    } else {
      label.textContent = "Documentation URL";
      input.placeholder = "docs.example.com/guide (include scheme)";
    }
    document.querySelectorAll("#add-source-dialog .web-only-field").forEach((node) => {
      const hide = state.addSourceKind === "local";
      node.hidden = hide;
      node.querySelectorAll("input, select, textarea").forEach((ctrl) => {
        ctrl.disabled = hide;
      });
    });
  }

  function openAddSourceModal() {
    const dialog = el("add-source-dialog");
    const errorBox = el("add-source-error");
    el("add-source-form").reset();
    if (errorBox) {
      errorBox.hidden = true;
      errorBox.textContent = "";
    }
    setAddSourceKind("web");
    if (dialog && typeof dialog.showModal === "function") {
      dialog.showModal();
    }
  }

  function closeAddSourceModal() {
    const dialog = el("add-source-dialog");
    if (dialog && dialog.open) {
      dialog.close();
    }
  }

  async function handleAddSourceSubmit(event) {
    event.preventDefault();
    const errorBox = el("add-source-error");
    const submitBtn = el("btn-submit-add-source");
    errorBox.hidden = true;

    const origin = el("add-origin").value.trim();
    const name = el("add-name").value.trim();
    const tagsRaw = el("add-tags").value.trim();
    const intervalVal = Number(el("add-interval").value);
    const maxPagesVal = Number(el("add-max-pages").value);
    const maxDepthVal = Number(el("add-max-depth").value);
    const safetyLevel = el("add-safety-level").value;
    const syncNow = !(event.submitter && event.submitter.value === "save");

    const payload = {
      origin,
      sync_now: syncNow,
    };
    if (name) payload.name = name;
    if (safetyLevel) payload.safety_level = safetyLevel;
    if (tagsRaw) {
      payload.tags = tagsRaw
        .split(",")
        .map((t) => t.trim())
        .filter(Boolean);
    }
    if (Number.isFinite(intervalVal) && intervalVal >= 0) {
      payload.refresh_interval_secs = intervalVal;
    }
    if (state.addSourceKind === "web") {
      if (Number.isFinite(maxPagesVal) && maxPagesVal > 0) {
        payload.max_pages = maxPagesVal;
      }
      if (Number.isFinite(maxDepthVal) && maxDepthVal > 0) {
        payload.max_depth = maxDepthVal;
      }
    }

    const saveBtn = el("btn-save-add-source");
    submitBtn.disabled = true;
    saveBtn.disabled = true;
    (syncNow ? submitBtn : saveBtn).textContent = syncNow ? "Adding…" : "Saving…";
    try {
      const created = await apiRequest("/api/sources", {
        method: "POST",
        body: payload,
      });
      closeAddSourceModal();
      showToast(`Added source ${created.source.name}`);
      await loadSourcesView();
    } catch (err) {
      errorBox.textContent = err.message;
      errorBox.hidden = false;
    } finally {
      submitBtn.disabled = false;
      saveBtn.disabled = false;
      submitBtn.textContent = "Save & Sync";
      saveBtn.textContent = "Save";
    }
  }

  // Edit Source Modal: PATCH /api/sources/{id} with only the fields that changed, so a tag
  // edit never waits on (or conflicts with) a running Sync.
  function splitLines(raw) {
    return String(raw || "")
      .split("\n")
      .map((line) => line.trim())
      .filter(Boolean);
  }

  function splitTags(raw) {
    return String(raw || "")
      .split(",")
      .map((t) => t.trim())
      .filter(Boolean);
  }

  function sameList(a, b) {
    return a.length === b.length && a.every((v, i) => v === b[i]);
  }

  async function openEditSourceModal(id) {
    const errorBox = el("edit-source-error");
    errorBox.hidden = true;
    errorBox.textContent = "";
    try {
      const detail = await apiRequest(`/api/sources/${id}`);
      const s = detail.source;
      state.editingSource = s;
      el("edit-source-name").textContent = s.name;
      el("edit-safety-level").value = s.safety_level;
      el("edit-tags").value = (s.tags || []).join(", ");
      el("edit-interval").value = String(s.refresh_interval_secs);
      el("edit-max-pages").value = String(s.max_pages);
      el("edit-max-depth").value = String(s.max_depth);
      el("edit-render-js").value = s.render_js ? "true" : "false";
      el("edit-include").value = (s.include_patterns || []).join("\n");
      el("edit-exclude").value = (s.exclude_patterns || []).join("\n");
      const isWeb = s.kind === "web";
      document.querySelectorAll("#edit-source-dialog .edit-web-only").forEach((node) => {
        node.hidden = !isWeb;
        node.querySelectorAll("input, select, textarea").forEach((ctrl) => {
          ctrl.disabled = !isWeb;
        });
      });
      const dialog = el("edit-source-dialog");
      if (dialog && typeof dialog.showModal === "function") dialog.showModal();
    } catch (err) {
      showToast(err.message, true);
    }
  }

  function closeEditSourceModal() {
    state.editingSource = null;
    const dialog = el("edit-source-dialog");
    if (dialog && dialog.open) dialog.close();
  }

  function editSourcePayload(s, syncNow) {
    const payload = {};
    const level = el("edit-safety-level").value;
    if (level !== s.safety_level) payload.safety_level = level;
    const tags = splitTags(el("edit-tags").value);
    if (!sameList(tags, s.tags || [])) payload.tags = tags;
    const interval = Number(el("edit-interval").value);
    if (Number.isFinite(interval) && interval >= 0 && interval !== s.refresh_interval_secs) {
      payload.refresh_interval_secs = interval;
    }
    if (s.kind === "web") {
      const maxPages = Number(el("edit-max-pages").value);
      if (Number.isFinite(maxPages) && maxPages > 0 && maxPages !== s.max_pages) {
        payload.max_pages = maxPages;
      }
      const maxDepth = Number(el("edit-max-depth").value);
      if (Number.isFinite(maxDepth) && maxDepth > 0 && maxDepth !== s.max_depth) {
        payload.max_depth = maxDepth;
      }
      const renderJs = el("edit-render-js").value === "true";
      if (renderJs !== s.render_js) payload.render_js = renderJs;
      const include = splitLines(el("edit-include").value);
      if (!sameList(include, s.include_patterns || [])) payload.include_patterns = include;
      const exclude = splitLines(el("edit-exclude").value);
      if (!sameList(exclude, s.exclude_patterns || [])) payload.exclude_patterns = exclude;
    }
    if (syncNow) payload.sync_now = true;
    return payload;
  }

  async function handleEditSourceSubmit(event) {
    event.preventDefault();
    const s = state.editingSource;
    if (!s) return;
    const errorBox = el("edit-source-error");
    errorBox.hidden = true;
    const syncNow = Boolean(event.submitter && event.submitter.value === "sync");
    const payload = editSourcePayload(s, syncNow);
    if (!Object.keys(payload).length) {
      closeEditSourceModal();
      return;
    }
    const buttons = [el("btn-save-edit-source"), el("btn-sync-edit-source")];
    buttons.forEach((b) => {
      b.disabled = true;
    });
    try {
      const result = await apiRequest(`/api/sources/${s.id}`, {
        method: "PATCH",
        body: payload,
      });
      closeEditSourceModal();
      if (result && result.status === "syncing") {
        showToast(`Saved ${s.name}; Sync started`);
      } else if (result && result.notice) {
        showToast(result.notice);
      } else if (result && result.replayed_pages > 0) {
        showToast(`Saved ${s.name}; re-sanitized ${formatNumber(result.replayed_pages)} pages`);
      } else {
        showToast(`Saved ${s.name}`);
      }
      await loadSourcesView();
    } catch (err) {
      errorBox.textContent = err.message;
      errorBox.hidden = false;
    } finally {
      buttons.forEach((b) => {
        b.disabled = false;
      });
    }
  }

  // View 2: Knowledge Browser
  function populateBrowserSourceSelect() {
    const select = el("browser-source-select");
    if (!select) return;
    const previous = select.value;
    const options = ['<option value="">All sources</option>'].concat(
      state.sources.map(
        (s) =>
          `<option value="${s.id}">${escapeHtml(s.name)} (${escapeHtml(s.kind)})</option>`
      )
    );
    select.innerHTML = options.join("");
    if (previous && state.sources.some((s) => String(s.id) === previous)) {
      select.value = previous;
    }
  }

  async function loadBrowserView() {
    if (!state.sources.length) {
      try {
        await fetchSources();
      } catch {
        // Handled below
      }
    }
    const params = parseHashParams();
    const sourceParam = params.get("source");
    const statusParam = params.get("status");
    const sourceSelect = el("browser-source-select");
    const statusSelect = el("browser-status-select");

    if (sourceParam && sourceSelect && state.sources.some((s) => String(s.id) === sourceParam)) {
      sourceSelect.value = sourceParam;
    }
    if (statusSelect) {
      if (statusParam && VALID_PAGE_STATUSES.includes(statusParam)) {
        statusSelect.value = statusParam;
      } else if (sourceParam && !params.has("status")) {
        statusSelect.value = "";
      }
    }
    await searchBrowserPages();
  }

  async function searchBrowserPages() {
    const sourceId = el("browser-source-select").value;
    const status = el("browser-status-select").value;
    const q = el("browser-search-input").value.trim();
    const listEl = el("browser-page-list");
    const countEl = el("browser-page-count");
    // Only the latest search may render: a slower, superseded response is dropped.
    const seq = ++state.browserSearchSeq;

    try {
      const params = new URLSearchParams();
      if (sourceId) params.set("source", sourceId);
      if (status) params.set("status", status);
      if (q) params.set("q", q);
      const qs = params.toString();
      const list = await fetchPageList(`/api/pages${qs ? `?${qs}` : ""}`);
      if (seq !== state.browserSearchSeq) return;

      state.browserPages = list.pages;
      countEl.textContent = formatPageCount(list);
      renderBrowserPageList();

      if (state.browserPages.length) {
        const keepCurrent = state.browserPages.some((p) => p.id === state.selectedPageId);
        const nextId = keepCurrent ? state.selectedPageId : state.browserPages[0].id;
        await loadPageDetail(nextId);
      } else {
        state.selectedPageId = null;
        state.currentPageDetail = null;
        el("browser-detail").innerHTML =
          '<div class="empty-state">No pages matched the current filter.</div>';
      }
    } catch (err) {
      if (seq !== state.browserSearchSeq) return;
      listEl.innerHTML = `<div class="empty-state">Failed to load pages: ${escapeHtml(err.message)}</div>`;
    }
  }

  function renderBrowserPageList() {
    const listEl = el("browser-page-list");
    if (!state.browserPages.length) {
      listEl.innerHTML = '<div class="empty-state">No pages found.</div>';
      return;
    }

    listEl.innerHTML = state.browserPages
      .map((p) => {
        const selectedClass = p.id === state.selectedPageId ? " selected" : "";
        const httpMeta =
          p.status === "error" && p.http_status !== null && p.http_status !== undefined
            ? `<span class="mono">HTTP ${escapeHtml(p.http_status)}</span>`
            : "";
        const titleText = p.title || p.uri;
        return `<button type="button" class="page-item${selectedClass}" data-page-id="${p.id}" role="option" aria-selected="${p.id === state.selectedPageId}">
          <span class="page-item-title" title="${escapeHtml(titleText)}">${escapeHtml(titleText)}</span>
          <span class="page-item-uri" title="${escapeHtml(p.uri)}">${escapeHtml(p.uri)}</span>
          <span class="page-item-meta">
            ${renderStatusBadge(p.status)}
            ${httpMeta}
            <span>${formatNumber(p.word_count)} words</span>
          </span>
        </button>`;
      })
      .join("");
  }

  async function loadPageDetail(pageId) {
    state.selectedPageId = pageId;
    renderBrowserPageList();
    const detailEl = el("browser-detail");

    try {
      const page = await apiRequest(`/api/pages/${pageId}`);
      state.currentPageDetail = page;
      renderPageDetail(page);
    } catch (err) {
      detailEl.innerHTML = `<div class="empty-state">Failed to load page: ${escapeHtml(err.message)}</div>`;
    }
  }

  // An Error page is one whose `pages.status` is "error", the same rule as the
  // server's counts and status filter.
  function renderPageStatusBanner(page) {
    const status = String(page.status || "").toLowerCase();
    const errMsg = typeof page.error_message === "string" ? page.error_message.trim() : "";
    const hasHttp = page.http_status !== null && page.http_status !== undefined;

    if (status === "error") {
      const parts = [];
      const httpPrefix = hasHttp ? `HTTP ${page.http_status}` : "";
      if (httpPrefix && !errMsg.startsWith(httpPrefix)) parts.push(httpPrefix);
      if (errMsg) parts.push(errMsg);
      const detail = parts.length ? parts.join(" — ") : "Last fetch failed.";
      return `<div class="alert alert-error detail-status-banner" role="alert"><strong>Fetch error:</strong> ${escapeHtml(detail)}</div>`;
    }

    if (status === "stale") {
      return '<div class="alert alert-warn detail-status-banner" role="status"><strong>Stale page:</strong> No longer fetched on the last sync; last good copy is kept.</div>';
    }

    return "";
  }

  function renderSectionBody(mdText) {
    if (state.renderFormat === "raw") {
      return `<pre class="md-block">${escapeHtml(mdText)}</pre>`;
    }
    return renderMarkdown(mdText);
  }

  function renderPageDetail(page) {
    const detailEl = el("browser-detail");
    const sections = Array.isArray(page.sections) ? page.sections : [];
    const mode = state.detailMode;
    const isRendered = state.renderFormat === "rendered";

    const sectionsHtml = sections.length
      ? sections
          .map((sec) => {
            const label = sec.heading_path || sec.heading || "Intro";
            const words = Number(sec.word_count || 0);
            const rawBody = String(sec.content_md || "");
            if (words === 0 && !rawBody.trim()) {
              return `<div class="section-divider">
                <span class="section-breadcrumb">${escapeHtml(label)}</span>
                <span class="muted-meta">Section group</span>
              </div>`;
            }
            return `<div class="section-card">
              <div class="section-card-header">
                <span class="section-breadcrumb">${escapeHtml(label)}</span>
                <span class="muted-meta">${formatNumber(words)} words</span>
              </div>
              ${renderSectionBody(rawBody)}
            </div>`;
          })
          .join("")
      : '<div class="empty-state">No heading sections extracted for this page.</div>';

    const contentHtml =
      mode === "full" ? renderSectionBody(page.content_md) : sectionsHtml;

    detailEl.innerHTML = `
      <div class="detail-header">
        <div class="detail-title-row">
          <h2 class="detail-title">${escapeHtml(page.title || page.uri)}</h2>
          <div class="detail-controls">
            <button type="button" class="btn btn-xs ${isRendered ? "btn-primary" : "btn-secondary"}" data-render-format="rendered" aria-pressed="${isRendered}">Rendered</button>
            <button type="button" class="btn btn-xs ${!isRendered ? "btn-primary" : "btn-secondary"}" data-render-format="raw" aria-pressed="${!isRendered}">Raw</button>
            <button type="button" class="btn btn-xs ${mode === "sections" ? "btn-primary" : "btn-secondary"}" data-detail-mode="sections" aria-pressed="${mode === "sections"}">Sections (${sections.length})</button>
            <button type="button" class="btn btn-xs ${mode === "full" ? "btn-primary" : "btn-secondary"}" data-detail-mode="full" aria-pressed="${mode === "full"}">Full Doc</button>
            <button type="button" class="btn btn-secondary btn-xs" data-action="copy-page-md">Copy MD</button>
          </div>
        </div>
        <div class="source-origin">${escapeHtml(page.uri)}</div>
        <div class="detail-meta-row">
          <span class="badge badge-kind">${escapeHtml(page.source_name)}</span>
          ${renderStatusBadge(page.status)}
          <span>${formatNumber(page.word_count)} words</span>
          <span class="mono" title="${escapeHtml(formatTimestamp(page.last_changed_at))}">Changed ${escapeHtml(formatRelativeTime(page.last_changed_at))}</span>
        </div>
        ${renderPageStatusBanner(page)}
        <div class="safety-panel" id="page-safety-panel" hidden></div>
      </div>
      <div class="detail-body">${contentHtml}</div>
    `;
    renderSafetyPanel(page);
  }

  // Per-page sanitizer summary, built with textContent only: rule ids come from the vault.
  function renderSafetyPanel(page) {
    const panel = el("page-safety-panel");
    if (!panel) return;
    panel.replaceChildren();
    const summary = document.createElement("div");
    summary.className = "safety-panel-summary";
    const levels = [`Markdown: ${page.applied_md_level || "none"}`];
    if (page.applied_html_level) levels.push(`HTML: ${page.applied_html_level}`);
    const count = Number(page.stripped_count || 0);
    summary.textContent = `Sanitized at ${levels.join(", ")} · ${formatNumber(count)} removed`;
    panel.appendChild(summary);

    const counts = page.safety_rule_counts || {};
    const rules = Object.keys(counts).sort();
    if (rules.length) {
      const list = document.createElement("ul");
      list.className = "safety-rule-list";
      rules.forEach((rule) => {
        const item = document.createElement("li");
        const id = document.createElement("span");
        id.className = "safety-rule-id";
        id.textContent = rule;
        const n = document.createElement("span");
        n.className = "safety-rule-count";
        n.textContent = formatNumber(Number(counts[rule]) || 0);
        item.append(id, n);
        list.appendChild(item);
      });
      panel.appendChild(list);
    }
    panel.hidden = false;
  }

  // View 3: Changes & Health
  async function loadChangesView() {
    if (!state.sources.length) {
      try {
        await fetchSources();
      } catch {
        // Ignore if unavailable
      }
    }
    await Promise.all([loadRecentChanges(), loadHealthPages()]);
  }

  async function loadRecentChanges() {
    const tbody = el("changes-tbody");
    const countEl = el("changes-count");
    const diffViewer = el("diff-viewer");
    const diffMeta = el("diff-meta");
    const copyBtn = el("btn-copy-diff");

    try {
      const res = await apiRequest("/api/query", {
        method: "POST",
        body: {
          sql: "SELECT page_id, source_name, uri, title, changed_at, unified_diff FROM v_recent_changes LIMIT 50",
          limit: 50,
        },
      });
      const rows = (res && Array.isArray(res.rows) ? res.rows : []).map((r) => ({
        page_id: r[0],
        source_name: r[1],
        uri: r[2],
        title: r[3],
        changed_at: r[4],
        unified_diff: r[5],
      }));

      state.changesRows = rows;
      countEl.textContent = String(rows.length);

      if (!rows.length) {
        state.currentDiffText = "";
        if (copyBtn) copyBtn.disabled = true;
        tbody.innerHTML =
          '<tr><td colspan="3" class="empty-cell">No page revisions recorded yet. Content diffs appear here after a page changes on sync.</td></tr>';
        diffMeta.textContent = "No revisions";
        diffMeta.title = "No revisions";
        diffViewer.innerHTML =
          '<div class="empty-state">No diffs available yet.</div>';
        return;
      }

      const keepSelected = rows.some((r) => r.page_id === state.selectedChangePageId);
      state.selectedChangePageId = keepSelected
        ? state.selectedChangePageId
        : rows[0].page_id;

      renderChangesTable();
      const selected = rows.find((r) => r.page_id === state.selectedChangePageId);
      if (selected) {
        renderUnifiedDiff(selected);
      }
    } catch (err) {
      tbody.innerHTML = `<tr><td colspan="3" class="empty-cell">Failed to query changes: ${escapeHtml(err.message)}</td></tr>`;
    }
  }

  function renderChangesTable() {
    const tbody = el("changes-tbody");
    tbody.innerHTML = state.changesRows
      .map((row) => {
        const selected = row.page_id === state.selectedChangePageId;
        const cls = selected ? "clickable row-selected" : "clickable";
        return `<tr class="${cls}" data-change-page-id="${row.page_id}" tabindex="0" aria-selected="${selected}">
          <td>
            <div class="source-name">${escapeHtml(row.title || row.uri)}</div>
            <div class="source-origin">${escapeHtml(row.uri)}</div>
          </td>
          <td><span class="badge badge-kind">${escapeHtml(row.source_name)}</span></td>
          <td class="nowrap">${renderTimeCellContent(row.changed_at)}</td>
        </tr>`;
      })
      .join("");
  }

  function renderUnifiedDiff(change) {
    const diffViewer = el("diff-viewer");
    const diffMeta = el("diff-meta");
    const copyBtn = el("btn-copy-diff");
    const metaLabel = `${change.source_name} · ${change.uri}`;
    diffMeta.textContent = metaLabel;
    diffMeta.title = metaLabel;

    const raw = String(change.unified_diff || "");
    state.currentDiffText = raw;
    if (copyBtn) copyBtn.disabled = !raw.trim();

    if (!raw.trim()) {
      diffViewer.innerHTML = '<div class="empty-state">Empty diff payload.</div>';
      return;
    }

    const lines = raw.split("\n");
    diffViewer.innerHTML = lines
      .map((line, idx) => {
        let cls = "diff-line";
        if (line.startsWith("+++") || line.startsWith("---")) {
          cls += " diff-meta-line";
        } else if (line.startsWith("@@")) {
          cls += " diff-hunk";
        } else if (line.startsWith("+")) {
          cls += " diff-add";
        } else if (line.startsWith("-")) {
          cls += " diff-del";
        }
        return `<div class="${cls}"><span class="diff-ln">${idx + 1}</span><span class="diff-code">${escapeHtml(line || " ")}</span></div>`;
      })
      .join("");
  }

  function populateHealthSourceSelect(rows) {
    const select = el("health-source-select");
    if (!select) return;
    const prev = select.value;
    const uniqueSources = Array.from(
      new Set(rows.map((r) => r.source_name).filter(Boolean))
    ).sort();
    select.innerHTML = ['<option value="">All sources</option>']
      .concat(
        uniqueSources.map(
          (name) => `<option value="${escapeHtml(name)}">${escapeHtml(name)}</option>`
        )
      )
      .join("");
    if (prev && uniqueSources.includes(prev)) {
      select.value = prev;
    }
  }

  function filterHealthPages(resetPage = true) {
    const sourceFilter = el("health-source-select")?.value || "";
    const statusFilter = el("health-status-select")?.value || "";
    const queryFilter = (el("health-search-input")?.value || "").trim().toLowerCase();

    state.filteredHealthPages = state.healthPages.filter((p) => {
      if (sourceFilter && p.source_name !== sourceFilter) return false;
      if (statusFilter && String(p.status || "").toLowerCase() !== statusFilter) return false;
      if (queryFilter) {
        const hay = `${p.uri || ""} ${p.error_message || ""} ${p.http_status || ""}`.toLowerCase();
        if (!hay.includes(queryFilter)) return false;
      }
      return true;
    });

    if (resetPage) {
      state.healthPageIdx = 0;
    }
    renderHealthTablePage();
  }

  function renderHealthTablePage() {
    const tbody = el("health-tbody");
    const pagination = el("health-pagination");
    const showingMeta = el("health-showing-meta");
    const prevBtn = el("btn-health-prev");
    const nextBtn = el("btn-health-next");
    if (!tbody) return;

    if (!state.healthPages.length) {
      if (pagination) pagination.hidden = true;
      tbody.innerHTML =
        '<tr><td colspan="7" class="empty-cell">All indexed pages are healthy and active.</td></tr>';
      return;
    }

    const total = state.filteredHealthPages.length;
    if (!total) {
      if (pagination) pagination.hidden = true;
      tbody.innerHTML =
        '<tr><td colspan="7" class="empty-cell">No stale or error pages match the active filter.</td></tr>';
      return;
    }

    const totalPages = Math.max(1, Math.ceil(total / HEALTH_PAGE_SIZE));
    state.healthPageIdx = Math.min(Math.max(0, state.healthPageIdx), totalPages - 1);
    const start = state.healthPageIdx * HEALTH_PAGE_SIZE;
    const slice = state.filteredHealthPages.slice(start, start + HEALTH_PAGE_SIZE);

    tbody.innerHTML = slice
      .map((p) => {
        const status = p.status || "stale";
        const httpStatus =
          p.http_status === null || p.http_status === undefined ? "—" : String(p.http_status);
        const errMsg = p.error_message
          ? escapeHtml(p.error_message)
          : '<span class="null-val">none</span>';
        return `<tr>
          <td data-label="Status">${renderStatusBadge(status)}</td>
          <td data-label="Source"><span class="badge badge-kind">${escapeHtml(p.source_name)}</span></td>
          <td class="cell-primary mono uri-cell">${escapeHtml(p.uri)}</td>
          <td class="mono" data-label="HTTP">${escapeHtml(httpStatus)}</td>
          <td data-label="Error">${errMsg}</td>
          <td data-label="Last Checked">${renderTimeCellContent(p.last_checked_at)}</td>
          <td class="actions-col" data-label="Inspect">
            <button type="button" class="btn btn-secondary btn-xs" data-action="inspect-health-page" data-source-id="${p.source_id}" data-source-name="${escapeHtml(p.source_name)}" data-status="${escapeHtml(status)}" data-page-id="${p.id}">Inspect</button>
          </td>
        </tr>`;
      })
      .join("");

    if (pagination && showingMeta && prevBtn && nextBtn) {
      pagination.hidden = total <= HEALTH_PAGE_SIZE;
      const suffix = state.healthTruncated && total === state.healthPages.length ? "+" : "";
      showingMeta.textContent = `Showing ${formatNumber(start + 1)}–${formatNumber(start + slice.length)} of ${formatNumber(total)}${suffix}`;
      prevBtn.disabled = state.healthPageIdx <= 0;
      nextBtn.disabled = state.healthPageIdx >= totalPages - 1;
    }
  }

  async function loadHealthPages() {
    const tbody = el("health-tbody");
    const countEl = el("health-count");
    try {
      // The server orders before it cuts, so a cut list keeps the newest checks.
      const list = await fetchPageList("/api/pages?status=stale,error&order=checked");
      state.healthPages = list.pages;
      state.healthTruncated = list.truncated;
      countEl.textContent = formatPageCount(list);
      populateHealthSourceSelect(list.pages);
      filterHealthPages(true);
    } catch (err) {
      tbody.innerHTML = `<tr><td colspan="7" class="empty-cell">Failed to query health: ${escapeHtml(err.message)}</td></tr>`;
    }
  }

  // View 4: SQL Explorer
  function initSqlPresets() {
    const bar = el("sql-presets");
    const input = el("sql-input");
    if (!bar || !input) return;

    bar.innerHTML = SQL_PRESETS.map(
      (preset, idx) =>
        `<button type="button" class="preset-chip" data-preset-idx="${idx}">${escapeHtml(preset.label)}</button>`
    ).join("");

    bar.addEventListener("click", (event) => {
      const btn = event.target.closest("button[data-preset-idx]");
      if (!btn) return;
      const idx = Number(btn.getAttribute("data-preset-idx"));
      const preset = SQL_PRESETS[idx];
      if (!preset) return;
      input.value = preset.sql;
      void runSqlQuery();
    });

    if (!input.value.trim()) {
      input.value = SQL_PRESETS[0].sql;
    }
  }

  async function loadSqlView() {
    if (!state.sqlHasRun) {
      state.sqlHasRun = true;
      await runSqlQuery();
    }
  }

  function setSqlExportButtonsEnabled(enabled) {
    const csvBtn = el("btn-copy-sql-csv");
    const jsonBtn = el("btn-download-sql-json");
    if (csvBtn) csvBtn.disabled = !enabled;
    if (jsonBtn) jsonBtn.disabled = !enabled;
  }

  async function runSqlQuery() {
    const sql = el("sql-input").value.trim();
    const limit = Number(el("sql-limit").value) || 50;
    const errorEl = el("sql-error");
    const truncEl = el("sql-truncation");
    const metaEl = el("sql-meta");
    const wrapEl = el("sql-results-wrap");

    errorEl.hidden = true;
    truncEl.hidden = true;

    if (!sql) {
      errorEl.textContent = "Enter a read-only SELECT query.";
      errorEl.hidden = false;
      return;
    }

    metaEl.textContent = "Running…";
    try {
      const res = await apiRequest("/api/query", {
        method: "POST",
        body: { sql, limit },
      });

      const columns = Array.isArray(res.columns) ? res.columns : [];
      const rows = Array.isArray(res.rows) ? res.rows : [];
      state.lastSqlResult = { columns, rows };
      setSqlExportButtonsEnabled(columns.length > 0 && rows.length > 0);

      metaEl.textContent = `${formatNumber(res.row_count)} rows · ${res.elapsed_ms} ms`;

      if (res.truncated && res.truncation_hint) {
        truncEl.textContent = res.truncation_hint;
        truncEl.hidden = false;
      }

      renderSqlResultsTable(columns, rows, wrapEl);
    } catch (err) {
      state.lastSqlResult = null;
      setSqlExportButtonsEnabled(false);
      metaEl.textContent = "Error";
      errorEl.textContent = err.message;
      errorEl.hidden = false;
      wrapEl.innerHTML = '<div class="empty-state">Query returned an error.</div>';
    }
  }

  function isUnformattedNumericColumn(colName) {
    const lower = String(colName || "").toLowerCase();
    return lower === "id" || lower.endsWith("_id") || lower.endsWith("status");
  }

  function renderSqlResultsTable(columns, rows, container) {
    if (!columns.length) {
      container.innerHTML = '<div class="empty-state">Query returned no columns.</div>';
      return;
    }
    if (!rows.length) {
      container.innerHTML = '<div class="empty-state">Query returned 0 rows.</div>';
      return;
    }

    const numericCols = columns.map((_, colIdx) =>
      rows.every((r) => r[colIdx] === null || r[colIdx] === undefined || typeof r[colIdx] === "number")
    );

    const headHtml = columns
      .map((c, idx) => `<th class="${numericCols[idx] ? "num" : ""}">${escapeHtml(c)}</th>`)
      .join("");

    const bodyHtml = rows
      .map((row) => {
        const cells = row
          .map((cell, idx) => {
            if (cell === null || cell === undefined) {
              return `<td class="${numericCols[idx] ? "num" : ""}"><span class="null-val">NULL</span></td>`;
            }
            if (typeof cell === "number") {
              const display = isUnformattedNumericColumn(columns[idx])
                ? String(cell)
                : formatNumber(cell);
              return `<td class="num">${escapeHtml(display)}</td>`;
            }
            const text =
              typeof cell === "object" ? JSON.stringify(cell) : String(cell);
            return `<td class="mono">${escapeHtml(text)}</td>`;
          })
          .join("");
        return `<tr>${cells}</tr>`;
      })
      .join("");

    container.innerHTML = `<table class="data-table"><thead><tr>${headHtml}</tr></thead><tbody>${bodyHtml}</tbody></table>`;
  }

  function exportSqlCsv() {
    if (!state.lastSqlResult || !state.lastSqlResult.rows.length) return;
    const { columns, rows } = state.lastSqlResult;
    const csvCell = (val) => {
      if (val === null || val === undefined) return "";
      const str = typeof val === "object" ? JSON.stringify(val) : String(val);
      if (/[",\n\r]/.test(str)) {
        return `"${str.replace(/"/g, '""')}"`;
      }
      return str;
    };
    const lines = [columns.map(csvCell).join(",")].concat(
      rows.map((r) => r.map(csvCell).join(","))
    );
    void copyTextToClipboard(
      lines.join("\n"),
      `Copied ${formatNumber(rows.length)} rows as CSV`
    );
  }

  function exportSqlJson() {
    if (!state.lastSqlResult || !state.lastSqlResult.rows.length) return;
    const { columns, rows } = state.lastSqlResult;
    const objects = rows.map((r) => {
      const obj = {};
      columns.forEach((col, i) => {
        obj[col] = r[i];
      });
      return obj;
    });
    const blob = new Blob([JSON.stringify(objects, null, 2)], {
      type: "application/json",
    });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = "citadel-query.json";
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
    showToast(`Exported ${formatNumber(rows.length)} rows as JSON`);
  }

  // Event Wiring
  function initEvents() {
    el("btn-refresh-sources").addEventListener("click", () => void loadSourcesView());
    el("btn-open-add-source").addEventListener("click", openAddSourceModal);
    el("btn-close-add-source").addEventListener("click", closeAddSourceModal);
    el("btn-cancel-add-source").addEventListener("click", closeAddSourceModal);
    el("add-source-form").addEventListener("submit", (e) => void handleAddSourceSubmit(e));
    el("btn-close-edit-source").addEventListener("click", closeEditSourceModal);
    el("btn-cancel-edit-source").addEventListener("click", closeEditSourceModal);
    el("edit-source-form").addEventListener("submit", (e) => void handleEditSourceSubmit(e));

    el("btn-close-confirm-delete").addEventListener("click", closeConfirmDeleteModal);
    el("btn-cancel-confirm-delete").addEventListener("click", closeConfirmDeleteModal);
    el("btn-confirm-delete-source").addEventListener("click", () => void executePendingDelete());

    el("btn-close-size-breakdown").addEventListener("click", () => el("size-breakdown-dialog").close());

    // Backdrop light-dismiss fallback for browsers without native `closedby="any"`
    [
      el("add-source-dialog"),
      el("edit-source-dialog"),
      el("confirm-delete-dialog"),
      el("size-breakdown-dialog"),
    ].forEach((dlg) => {
      if (!dlg) return;
      dlg.addEventListener("click", (event) => {
        if (event.target === dlg) {
          dlg.close();
        }
      });
    });

    document.querySelectorAll("#add-source-dialog .segmented-btn").forEach((btn) => {
      btn.addEventListener("click", () => {
        setAddSourceKind(btn.getAttribute("data-kind"));
      });
    });

    el("sources-tbody").addEventListener("click", (e) => void handleSourcesTableClick(e));

    // Knowledge Browser events & debounced live search
    let searchTimer = null;
    const searchInput = el("browser-search-input");
    const clearSearchBtn = el("btn-clear-browser-search");

    el("browser-filter-form").addEventListener("submit", (e) => {
      e.preventDefault();
      if (searchTimer !== null) window.clearTimeout(searchTimer);
      void searchBrowserPages();
    });
    el("browser-source-select").addEventListener("change", () => void searchBrowserPages());
    el("browser-status-select").addEventListener("change", () => void searchBrowserPages());

    if (searchInput && clearSearchBtn) {
      searchInput.addEventListener("input", () => {
        clearSearchBtn.hidden = !searchInput.value;
        if (searchTimer !== null) window.clearTimeout(searchTimer);
        searchTimer = window.setTimeout(() => {
          void searchBrowserPages();
        }, 220);
      });

      clearSearchBtn.addEventListener("click", () => {
        searchInput.value = "";
        clearSearchBtn.hidden = true;
        searchInput.focus();
        void searchBrowserPages();
      });
    }

    el("browser-page-list").addEventListener("click", (event) => {
      const item = event.target.closest("button[data-page-id]");
      if (!item) return;
      const pageId = Number(item.getAttribute("data-page-id"));
      if (Number.isFinite(pageId)) {
        void loadPageDetail(pageId);
      }
    });

    el("browser-detail").addEventListener("click", (event) => {
      const modeBtn = event.target.closest("button[data-detail-mode]");
      if (modeBtn && state.currentPageDetail) {
        state.detailMode = modeBtn.getAttribute("data-detail-mode") || "sections";
        renderPageDetail(state.currentPageDetail);
        return;
      }

      const fmtBtn = event.target.closest("button[data-render-format]");
      if (fmtBtn && state.currentPageDetail) {
        state.renderFormat = fmtBtn.getAttribute("data-render-format") || "rendered";
        renderPageDetail(state.currentPageDetail);
        return;
      }

      const copyPageBtn = event.target.closest("button[data-action='copy-page-md']");
      if (copyPageBtn && state.currentPageDetail) {
        void copyTextToClipboard(
          state.currentPageDetail.content_md || "",
          "Copied page Markdown"
        );
        return;
      }

      const copyCodeBtn = event.target.closest("button[data-copy-code]");
      if (copyCodeBtn) {
        const wrap = copyCodeBtn.closest(".md-code-wrap");
        const codeEl = wrap ? wrap.querySelector("code") : null;
        if (codeEl) {
          void copyTextToClipboard(codeEl.textContent || "", "Copied code snippet");
        }
      }
    });

    // Changes & Health events
    function selectChangeRow(row) {
      if (!row) return;
      const pageId = Number(row.getAttribute("data-change-page-id"));
      const found = state.changesRows.find((r) => r.page_id === pageId);
      if (found) {
        state.selectedChangePageId = found.page_id;
        renderChangesTable();
        renderUnifiedDiff(found);
      }
    }

    el("btn-refresh-changes").addEventListener("click", () => void loadChangesView());
    el("changes-tbody").addEventListener("click", (event) => {
      selectChangeRow(event.target.closest("tr[data-change-page-id]"));
    });
    el("changes-tbody").addEventListener("keydown", (event) => {
      if (event.key === "Enter" || event.key === " ") {
        const row = event.target.closest("tr[data-change-page-id]");
        if (row) {
          event.preventDefault();
          selectChangeRow(row);
        }
      }
    });

    const diffWrapBtn = el("btn-toggle-diff-wrap");
    if (diffWrapBtn) {
      diffWrapBtn.addEventListener("click", () => {
        state.diffWrap = !state.diffWrap;
        diffWrapBtn.setAttribute("aria-pressed", String(state.diffWrap));
        const viewer = el("diff-viewer");
        if (viewer) viewer.classList.toggle("wrap-lines", state.diffWrap);
      });
    }

    const copyDiffBtn = el("btn-copy-diff");
    if (copyDiffBtn) {
      copyDiffBtn.addEventListener("click", () => {
        if (state.currentDiffText) {
          void copyTextToClipboard(state.currentDiffText, "Copied unified diff");
        }
      });
    }

    el("health-source-select").addEventListener("change", () => filterHealthPages(true));
    el("health-status-select").addEventListener("change", () => filterHealthPages(true));
    el("health-search-input").addEventListener("input", () => filterHealthPages(true));

    el("btn-health-prev").addEventListener("click", () => {
      if (state.healthPageIdx > 0) {
        state.healthPageIdx -= 1;
        renderHealthTablePage();
      }
    });
    el("btn-health-next").addEventListener("click", () => {
      state.healthPageIdx += 1;
      renderHealthTablePage();
    });

    el("health-tbody").addEventListener("click", (event) => {
      const btn = event.target.closest("button[data-action='inspect-health-page']");
      if (!btn) return;
      const rawSourceId = Number(btn.getAttribute("data-source-id"));
      const sourceName = btn.getAttribute("data-source-name") || "";
      const matched = state.sources.find((s) => s.id === rawSourceId || s.name === sourceName);
      const sourceId = matched ? matched.id : rawSourceId || "";
      const status = btn.getAttribute("data-status") || "";
      const pageId = Number(btn.getAttribute("data-page-id"));
      navigateToBrowser(sourceId, status, pageId);
    });

    // SQL Explorer events
    el("sql-form").addEventListener("submit", (e) => {
      e.preventDefault();
      void runSqlQuery();
    });
    el("sql-input").addEventListener("keydown", (e) => {
      if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
        e.preventDefault();
        void runSqlQuery();
      }
    });
    el("btn-copy-sql-csv").addEventListener("click", exportSqlCsv);
    el("btn-download-sql-json").addEventListener("click", exportSqlJson);

    window.addEventListener("hashchange", () => {
      setActiveView(parseHashView(), true);
    });
  }

  function boot() {
    initTheme();
    initPagesTooltip();
    initSqlPresets();
    initEvents();
    void loadVersion();

    if (!window.location.hash) {
      window.history.replaceState(null, "", "#sources");
    }
    setActiveView(parseHashView(), true);
  }

  document.addEventListener("DOMContentLoaded", boot);
})();
