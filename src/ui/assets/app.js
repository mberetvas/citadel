(() => {
  "use strict";

  const VALID_VIEWS = ["sources", "browser", "changes", "sql"];
  const THEME_STORAGE_KEY = "citadel-theme";
  const SQL_DRAFT_KEY = "citadel-sql-draft";
  const HEALTH_PAGE_SIZE = 50;
  // Only while a Source is syncing: an idle UI sends no requests.
  const POLL_MS = 2000;
  const MAX_POLL_MS = 15000;
  // "Sync all" starts this many Syncs at a time, so a large vault does not crawl every site at once.
  const MAX_PARALLEL_SYNCS = 3;
  // "Sync all" polls faster: each Sync that ends makes room for the next one.
  const BATCH_POLL_MS = 600;
  // A crash leaves a Source on "syncing": after this long, ask the server to sync it again.
  const RECHECK_SYNC_MS = 60000;
  const MAX_CHANGES = 200;
  const MAX_MATCHES = 1000;
  const { render: renderMarkdownText, newBudget, escapeHtml, slugify } = globalThis.CitadelMarkdown;

  const SQL_PRESETS = [
    {
      label: "Sources overview",
      sql: "SELECT id, name, kind, status, active_pages, stale_pages, error_pages, total_words, last_synced_at\nFROM v_sources\nORDER BY name",
    },
    {
      label: "Search sections",
      sql: "SELECT s.name AS source, p.uri, sec.heading_path, snippet(sections_fts, 1, '[', ']', '...', 18) AS excerpt\nFROM sections_fts\nJOIN sections sec ON sec.id = sections_fts.rowid\nJOIN pages p ON p.id = sec.page_id\nJOIN sources s ON s.id = p.source_id\nWHERE sections_fts MATCH 'vault OR doc OR guide'\nLIMIT 25",
    },
    {
      label: "Recent changes",
      sql: "SELECT page_id, source_name, uri, title, changed_at\nFROM v_recent_changes\nLIMIT 25",
    },
    {
      label: "Stale and Error Pages",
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
    sourcesLoaded: false,
    sourcesSeq: 0,
    sourceRows: null,
    pollTimer: null,
    syncQueue: [],
    // The "Sync all" in progress: the Sources not done yet, how many there were and failed.
    syncBatch: null,
    onlyFailing: false,
    failingHtml: "",
    queueBusy: false,
    // Syncs started here: a short one can end before the first poll sees it running.
    // By Source id, with the time the server last confirmed it.
    syncsStarted: new Map(),
    connectionLost: false,
    // Sources whose last Sync failed; one stays here while its next Sync runs.
    failingIds: new Set(),
    browserFilter: null,
    searchTimer: null,
    lastBrowserHash: "#browser",
    // Pages of local Sources by address, dropped when the Browser is entered again.
    localPages: new Map(),
    // Scroll position to go back to, from the history entry the user returned to.
    restoreY: null,
    pollDelay: 0,
    matches: [],
    matchIdx: -1,
    detailSeq: 0,
    sqlSeq: 0,
    addSeq: 0,
    returnToHealthPage: null,
    returnToChange: false,
    pendingDeleteSource: null,
    browserPages: [],
    browserTruncated: false,
    selectedPageId: null,
    currentPageDetail: null,
    detailMode: "sections",
    renderFormat: "rendered",
    changesRows: [],
    selectedChangePageId: null,
    changeSeq: 0,
    currentDiffText: "",
    // Long lines wrap by default where sideways scrolling is awkward.
    diffWrap: window.matchMedia("(max-width: 767px)").matches,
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
    return `<span class="time-cell" title="${escapeHtml(exact)}">${escapeHtml(rel)}</span>`;
  }

  async function copyTextToClipboard(text, okMessage) {
    try {
      await navigator.clipboard.writeText(String(text || ""));
      showToast(okMessage);
    } catch {
      showToast("Clipboard access unavailable in this browser context", true);
    }
  }

  const STATUS_LABELS = {
    ok: "OK",
    active: "Active",
    stale: "Stale",
    error: "Error",
    syncing: "Syncing",
    idle: "Not synced",
  };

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
    return `<span class="badge badge-${escapeHtml(clean)}">${svg}<span>${escapeHtml(STATUS_LABELS[clean] || clean)}</span></span>`;
  }

  // Success messages fade; an error stays until it is dismissed.
  function showToast(message, isError = false, about = null) {
    const region = el(isError ? "toast-region-errors" : "toast-region");
    if (!region) return;
    const node = document.createElement("div");
    node.className = isError ? "toast toast-error" : "toast";
    // News about a Source replaces what was said about it before.
    if (about !== null) {
      document.querySelectorAll(`.toast[data-about="${about}"]`).forEach((old) => old.remove());
      node.dataset.about = String(about);
    }
    const text = document.createElement("span");
    text.textContent = message;
    const close = document.createElement("button");
    close.type = "button";
    close.className = "toast-close";
    close.setAttribute("aria-label", "Dismiss message");
    close.textContent = "×";
    close.addEventListener("click", () => node.remove());
    node.append(text, close);
    region.appendChild(node);
    while (region.children.length > 3) region.firstElementChild.remove();
    if (!isError) window.setTimeout(() => node.remove(), 6000);
  }

  // One look for every failed load: what happened, and a way to try again.
  function errorBlock(message, retry) {
    return `<div class="load-error" role="alert"><p>${escapeHtml(message)}</p><button type="button" class="btn btn-secondary btn-sm" data-retry="${retry}">Try again</button></div>`;
  }

  // Server errors start with their Rust variant and may end in an OS error: say what they mean.
  function plainMessage(raw) {
    const text = String(raw)
      .replace(/^(?:validation error|invalid query|already running|not found): /i, "")
      .replace(/ ?\(os error \d+\)/, "");
    if (/^local origin directory .*No such file or directory/i.test(text)) return "This folder does not exist.";
    if (/^local origin directory .*Permission denied/i.test(text)) return "Citadel is not allowed to read this folder.";
    if (/^invalid origin URL/i.test(text)) return "This is not a valid web address.";
    return text.charAt(0).toUpperCase() + text.slice(1);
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
    let resp;
    let text;
    try {
      resp = await fetch(path, init);
      text = await resp.text();
    } catch {
      state.connectionLost = true;
      throw new Error("Can’t reach Citadel. Check that it is still running, then try again.");
    }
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
      const error = new Error(plainMessage(msg));
      error.status = resp.status;
      throw error;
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

  // Rendering lives in markdown.js; a web Page resolves its relative links against its own URL.
  function renderMarkdown(md, page) {
    if (isWebPage(page)) return renderMarkdownText(md, { baseUrl: page.uri, context: page.content_md, budget: state.renderBudget });
    return renderMarkdownText(md, {
      context: page.content_md,
      budget: state.renderBudget,
      resolveLink: (target) => localPageHash(page, target),
    });
  }

  const isWebPage = (page) => /^https?:\/\//i.test(page.uri);

  // A relative link of a local file opens the stored Page it points at, "" when there is none.
  function localPageHash(page, target) {
    const pages = state.localPages.get(page.source_id);
    if (!pages) return "";
    try {
      const url = new URL(target, `http://vault/${page.uri.split("/").map(encodeURIComponent).join("/")}`);
      if (url.host !== "vault") return "";
      const id = pages.get(decodeURIComponent(url.pathname.slice(1)));
      return id ? browserHash({ source: page.source_id, page: id, at: slugify(decodeURIComponent(url.hash.slice(1))) }) : "";
    } catch {
      return "";
    }
  }

  // The addresses of a local Source's Pages, read once per Source and only for a Page with
  // relative links. A failed read leaves those links as text.
  async function loadLocalPages(page) {
    if (isWebPage(page) || state.localPages.has(page.source_id)) return;
    if (!/\]\((?!https?:|#)|\]:\s/i.test(page.content_md || "")) return;
    try {
      const { pages } = await fetchPageList(`/api/sources/${page.source_id}/pages?limit=10000`);
      state.localPages.set(page.source_id, new Map(pages.map((p) => [p.uri, p.id])));
    } catch {
      // Only these links are lost; the Page itself still shows.
    }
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
    // SVG elements have no `hidden` property, only the attribute.
    if (sun) sun.toggleAttribute("hidden", !isDark);
    if (moon) moon.toggleAttribute("hidden", isDark);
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
    window.matchMedia("(prefers-color-scheme: dark)").addEventListener("change", updateThemeButton);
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
    if (VALID_VIEWS.includes(view)) return view;
    // An unknown hash is not a route: stay where the user is.
    return state.view;
  }

  function parseHashParams() {
    const raw = (window.location.hash || "").replace(/^#/, "");
    const qIdx = raw.indexOf("?");
    return new URLSearchParams(qIdx >= 0 ? raw.slice(qIdx + 1) : "");
  }

  // The Browser's whole state is in the hash, so Back, reload and a copied link restore it.
  function browserHash({ source = "", status = "", q = "", page = null, at = "" }) {
    const params = new URLSearchParams();
    if (source) params.set("source", String(source));
    if (VALID_PAGE_STATUSES.includes(status)) params.set("status", status);
    if (q) params.set("q", q);
    if (page) params.set("page", String(page));
    if (page && at) params.set("at", at);
    const qs = params.toString();
    return qs ? `#browser?${qs}` : "#browser";
  }

  function readBrowserParams() {
    const params = parseHashParams();
    const status = params.get("status") || "";
    const page = Number(params.get("page"));
    return {
      source: params.get("source") || "",
      status: VALID_PAGE_STATUSES.includes(status) ? status : "",
      q: (params.get("q") || "").trim(),
      page: Number.isInteger(page) && page > 0 ? page : null,
      at: params.get("at") || "",
    };
  }

  function navigateToBrowser(source, status, page = null) {
    window.location.hash = browserHash({ source, status, page });
  }

  // Give a returning user their reading position back once the content is there.
  function restoreScroll() {
    if (state.restoreY === null) return false;
    window.scrollTo(0, state.restoreY);
    state.restoreY = null;
    return true;
  }

  function setActiveView(view, shouldLoad = true) {
    const changed = view !== state.view;
    if (changed && state.restoreY === null) window.scrollTo(0, 0);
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
      // The Browser tab leads back to where the user was reading; inside it, to a fresh start.
      if (tab.getAttribute("data-view") === "browser") {
        tab.href = state.view === "browser" ? "#browser" : state.lastBrowserHash;
      }
      if (isMatch) {
        tab.setAttribute("aria-current", "page");
      } else {
        tab.removeAttribute("aria-current");
      }
    });

    updateDocumentTitle();
    if (shouldLoad) {
      void loadActiveView(changed);
    }
  }

  const VIEW_TITLES = {
    sources: "Sources",
    browser: "Knowledge Browser",
    changes: "Changes & Health",
    sql: "SQL Explorer",
  };

  function updateDocumentTitle(detail = "") {
    document.title = `${detail || VIEW_TITLES[state.view]} · Citadel`;
  }

  async function loadActiveView(entering) {
    if (state.view === "sources") {
      await loadSourcesView();
      restoreScroll();
    } else if (state.view === "browser") {
      // A Sync or a removal may have changed the Pages since the last visit.
      await loadBrowserView({ refresh: entering });
    } else if (state.view === "changes") {
      await loadChangesView();
    } else if (state.view === "sql") {
      await loadSqlView();
      restoreScroll();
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
        label.replaceChildren("Update");
        const version = document.createElement("span");
        version.className = "update-long";
        version.textContent = ` to v${data.latest_version}`;
        label.append(version);
        el("update-badge-btn").setAttribute("aria-label", `Update to v${data.latest_version}: how to install it`);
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
    setSources(await apiRequest("/api/sources"));
    return state.sources;
  }

  function setSources(sources) {
    state.sources = Array.isArray(sources) ? sources : [];
    state.sourcesLoaded = true;
    const failing = state.sources.filter((s) => s.status === "error" || (isSyncing(s) && state.failingIds.has(s.id)));
    state.failingIds = new Set(failing.map((s) => s.id));
    // Nothing fails any more: neither should the last summary say so.
    if (!failing.length) document.querySelector('.toast-error[data-about="batch"]')?.remove();
    populateBrowserSourceSelect();
  }

  async function loadSourcesView() {
    const seq = ++state.sourcesSeq;
    try {
      const before = state.sources;
      const sources = await apiRequest("/api/sources");
      if (seq !== state.sourcesSeq) return;
      setSources(sources);
      renderSourcesView();
      void reportFinishedSyncs(before, state.sources);
      return true;
    } catch (err) {
      if (seq !== state.sourcesSeq) return;
      hideVaultTotals();
      ["sources", "active-pages", "problem-pages", "total-words"].forEach((id) => {
        el(`kpi-${id}`).textContent = "–";
      });
      // A repeated failure leaves the message alone: its button may have focus.
      const shown = el("sources-tbody").querySelector(".load-error p");
      if (shown?.textContent !== err.message) {
        state.sourceRows = null;
        el("sources-tbody").innerHTML = `<tr><td colspan="9" class="empty-cell">${errorBlock(err.message, "sources")}</td></tr>`;
      }
      showSourcesPanels(true);
      return false;
    } finally {
      schedulePoll();
    }
  }

  function renderSourcesView() {
    renderSourcesKpis(state.sources);
    renderSourcesTable(state.sources);
    showSourcesPanels(state.sources.length > 0);
    updateSyncAll();
    void loadVaultTotals(state.sources);
  }

  // An empty vault shows how to start instead of four zeros and an empty table.
  function showSourcesPanels(hasContent) {
    el("sources-kpis").hidden = !hasContent;
    el("sources-panel").hidden = !hasContent;
    el("sources-first-run").hidden = hasContent;
  }

  // Sync progress: re-read the Sources while one is syncing, whoever started it.
  function isSyncing(source) {
    return source.status === "syncing";
  }

  // Slows down while nothing changes: a cut-off Sync can keep saying "syncing" for long.
  function schedulePoll() {
    window.clearTimeout(state.pollTimer);
    const queued = state.syncQueue.length > 0;
    if (!queued && !state.sources.some(isSyncing)) {
      state.pollDelay = 0;
      return;
    }
    // A queue goes on in a hidden tab, or "Sync all" would stop half-way.
    if (document.hidden && !queued) return;
    state.pollDelay = queued && !state.connectionLost ? BATCH_POLL_MS : Math.min(MAX_POLL_MS, Math.max(POLL_MS, state.pollDelay * 1.15));
    state.pollTimer = window.setTimeout(() => void pollSources(), state.pollDelay);
  }

  async function pollSources() {
    if (state.view === "sources") {
      await loadSourcesView();
    } else {
      const before = state.sources;
      try {
        await fetchSources();
        void reportFinishedSyncs(before, state.sources);
      } catch {
        // The next poll or the user's next action reports a lost server.
      }
      schedulePoll();
      if (state.view === "changes") renderFailingSources();
    }
    void startQueuedSyncs().then(updateSyncAll);
  }

  // A Sync can succeed and still store nothing to read: say so, and what to do about it.
  function emptySyncNote(s) {
    if (s.status !== "ok" || !s.last_synced_at) return "";
    const readable = Number(s.active_pages) + Number(s.stale_pages);
    if (!readable && Number(s.error_pages)) {
      return `${s.kind === "web" ? "No Page could be fetched. Check the address; the" : "No file could be read. The"} reason is in Changes & Health.`;
    }
    if (!readable) return s.kind === "web" ? "The last Sync found no Pages." : "No Markdown files found in this folder.";
    if (Number(s.total_words) || s.kind !== "web") return "";
    return s.render_js ? "The stored Pages have no text." : "The stored Pages have no text. Turn on Render JavaScript under Edit, then Sync.";
  }

  function describeRun(run) {
    const parts = [
      [run.pages_added, "added"],
      [run.pages_updated, "updated"],
      [run.pages_stale, "stale"],
      [run.pages_failed, "failed"],
    ]
      .filter(([n]) => Number(n) > 0)
      .map(([n, word]) => `${formatNumber(n)} ${word}`);
    return parts.length ? parts.join(", ") : "no changes";
  }

  // Say how each Sync that was running at the last read ended.
  async function reportFinishedSyncs(before, now) {
    const running = new Set(before.filter(isSyncing).map((s) => s.id));
    // A Source removed during its Sync has no result, and must not hold a place in the queue.
    [...state.syncsStarted.keys()].forEach((id) => now.some((s) => s.id === id) || state.syncsStarted.delete(id));
    const finished = now.filter((s) => (running.has(s.id) || state.syncsStarted.has(s.id)) && !isSyncing(s));
    finished.forEach((s) => state.syncsStarted.delete(s.id));
    resumeInterruptedSyncs();
    let own = finished;
    const batch = state.syncBatch;
    if (batch) {
      // One summary at the end stands for the Sources of "Sync all"; other Syncs still report.
      own = finished.filter((s) => !batch.left.delete(s.id));
      batch.failed += finished.filter((s) => s.status === "error" && !own.includes(s)).length;
      batch.left.forEach((id) => {
        if (now.some((s) => s.id === id)) return;
        batch.left.delete(id);
        batch.total -= 1;
      });
      updateSyncAll();
    }
    if (finished.length && !state.syncBatch && state.view === "changes") {
      void Promise.all([loadRecentChanges(), loadHealthPages()]);
    }
    await Promise.all(
      own.map(async (s) => {
        try {
          const detail = await apiRequest(`/api/sources/${s.id}`);
          const run = (detail.sync_runs || [])[0];
          if (!run) return;
          if (run.status === "error") {
            showToast(`Sync of ${s.name} failed: ${plainMessage(run.error_message || s.last_error || "no reason recorded")}`, true, s.id);
          } else {
            showToast(`Synced ${s.name}: ${emptySyncNote(s) || describeRun(run)}`, false, s.id);
          }
        } catch {
          // The Source was removed in the meantime.
        }
      })
    );
  }

  // Start one Sync. The server decides: it refuses (409) while a live Sync holds the claim, and
  // takes over one that a crash cut off, which still reads "syncing".
  async function startSync(id, name, quietIfRunning = false) {
    try {
      await apiRequest(`/api/sources/${id}/sync`, { method: "POST" });
      state.syncsStarted.set(id, Date.now());
      state.pollDelay = 0;
      return true;
    } catch (err) {
      // Without a server "Sync all" waits for it instead of failing every Source.
      if (!err.status && quietIfRunning) return false;
      if (err.status !== 409) {
        const batch = state.syncBatch;
        if (batch?.left.delete(id)) batch.failed += 1;
        showToast(`${name}: ${err.message}`, true, id);
      }
      else if (!quietIfRunning) showToast(`${name} is already syncing`);
      return false;
    }
  }

  // The server answers 409 for a Sync that still runs, and takes over one that a crash cut off.
  function resumeInterruptedSyncs() {
    const now = Date.now();
    const lost = state.connectionLost;
    state.connectionLost = false;
    state.syncsStarted.forEach((confirmed, id) => {
      if (!lost && now - confirmed < RECHECK_SYNC_MS) return;
      state.syncsStarted.set(id, now);
      void startSync(id, state.sources.find((s) => s.id === id).name, true);
    });
  }

  async function startQueuedSyncs() {
    if (state.queueBusy) return;
    state.queueBusy = true;
    try {
      const waiting = state.syncQueue.length;
      let running = state.syncsStarted.size;
      while (state.syncQueue.length && running < MAX_PARALLEL_SYNCS) {
        const id = state.syncQueue.shift();
        const source = state.sources.find((s) => s.id === id);
        if (!source) continue;
        if (await startSync(id, source.name, true)) {
          running += 1;
        } else if (state.connectionLost) {
          state.syncQueue.unshift(id);
          break;
        }
      }
      // Also when none could start: their rows must not stay "Queued".
      if (state.syncQueue.length < waiting && state.view === "sources") await loadSourcesView();
      else schedulePoll();
    } finally {
      state.queueBusy = false;
    }
  }

  async function syncAllSources() {
    if (state.syncBatch) return;
    state.syncQueue = state.sources.map((s) => s.id);
    state.syncBatch = { left: new Set(state.syncQueue), total: state.syncQueue.length, failed: 0 };
    renderSourcesTable(state.sources);
    showToast(`Syncing ${formatNumber(state.syncBatch.total)} Sources`, false, "batch");
    updateSyncAll();
    await startQueuedSyncs();
    updateSyncAll();
  }

  // The button shows how far "Sync all" is; the end is announced once.
  function updateSyncAll() {
    const button = el("btn-sync-all");
    const batch = state.syncBatch;
    const nothingRuns = !state.syncQueue.length && !state.syncsStarted.size && !state.sources.some(isSyncing);
    if (batch && (!batch.left.size || nothingRuns)) {
      state.syncBatch = null;
      const ok = formatNumber(batch.total - batch.failed);
      showToast(
        batch.failed
          ? `Synced ${ok} of ${formatNumber(batch.total)} Sources; ${formatNumber(batch.failed)} failed`
          : `Synced all ${ok} Sources`,
        batch.failed > 0,
        "batch"
      );
    }
    button.hidden = state.sources.length < 2;
    // Not `disabled`: that would drop the keyboard focus.
    button.setAttribute("aria-disabled", String(Boolean(state.syncBatch)));
    button.textContent = state.syncBatch
      ? `${formatNumber(batch.total - batch.left.size)} of ${formatNumber(batch.total)}`
      : "Sync all";
    if (state.syncBatch) button.setAttribute("aria-label", `Sync all: ${button.textContent} done`);
    else button.removeAttribute("aria-label");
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

    const failing = state.failingIds.size;
    if (!failing) state.onlyFailing = false;
    const failingBtn = el("kpi-failing");
    const hadFocus = document.activeElement === failingBtn;
    failingBtn.hidden = !failing;
    failingBtn.setAttribute("aria-pressed", String(state.onlyFailing));
    el("kpi-failing-count").textContent = formatNumber(failing);
    el("kpi-failing-label").textContent = failing === 1 ? "Source failing" : "Sources failing";
    if (hadFocus && !failing) el("btn-refresh-sources").focus();

    el("kpi-sources").textContent = formatNumber(sources.length);
    el("kpi-sources-label").textContent = sources.length === 1 ? "Source" : "Sources";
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
    if (active + stale + errors === 0 && (isSyncing(s) || !s.last_synced_at)) {
      return '<td class="num pages-cell" data-label="Pages"><span class="null-val">–</span></td>';
    }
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
        ? renderPagesCountButton(s.id, "error", `${formatNumber(errors)} ${errors === 1 ? "error" : "errors"}`, descId)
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

  function renderSourceRow(s) {
    const tags = Array.isArray(s.tags) ? s.tags : [];
    const tagsHtml = tags.length
      ? `<div class="tag-list">${tags.map((t) => `<span class="tag">${escapeHtml(t)}</span>`).join("")}</div>`
      : "";
    const errorHtml =
      s.status === "error" && s.last_error
        ? `<p class="source-error"><strong>Last Sync failed:</strong> ${escapeHtml(plainMessage(s.last_error))}</p>`
        : emptySyncNote(s) && `<p class="source-note">${escapeHtml(emptySyncNote(s))}</p>`;
    const name = escapeHtml(s.name);
    const syncing = isSyncing(s);
    const queued = state.syncQueue.includes(s.id);
    const syncLabel = syncing ? "Syncing…" : queued ? "Queued" : "Sync";

    return `<td class="cell-primary">
        <a class="source-name" href="${browserHash({ source: s.id })}">${name}</a>
        <div class="source-origin" title="${escapeHtml(s.origin)}">${escapeHtml(s.origin)}</div>
        ${tagsHtml}${errorHtml}
      </td>
      <td data-label="Kind">${s.kind === "web" ? "Website" : "Folder"}</td>
      <td data-label="Status">${renderStatusBadge(s.status)}</td>
      <td data-label="Safety">${renderSafetyBadges(s)}</td>
      ${renderPagesCell(s)}
      <td class="num" data-label="Words">${formatNumber(s.total_words)}</td>
      <td class="num" data-label="Size"><button type="button" class="pages-count-btn pages-count-active" data-action="size" data-id="${s.id}" data-name="${name}" aria-label="Size of ${name}: ${formatBytes(s.size_bytes)}. Show the breakdown" title="${formatNumber(s.size_bytes)} bytes. Show the breakdown">${formatBytes(s.size_bytes)}</button></td>
      <td data-label="Synced">${renderTimeCellContent(s.last_synced_at)}</td>
      <td class="actions-col" data-label="Actions">
        <div class="action-group">
          <button type="button" class="btn btn-secondary btn-sm" data-action="sync" data-id="${s.id}" data-name="${name}" aria-label="${syncLabel} ${name}"${queued ? ' aria-disabled="true"' : ""}>${syncLabel}</button>
          <button type="button" class="btn btn-ghost btn-sm" data-action="edit" data-id="${s.id}" aria-label="Edit ${name}">Edit</button>
          <button type="button" class="btn btn-danger-ghost btn-sm" data-action="ask-delete" data-id="${s.id}" data-name="${name}" aria-label="Remove ${name}">Remove</button>
        </div>
      </td>`;
  }

  // Replaces only the rows that changed, and gives focus back to the same control, so a
  // poll during a Sync never throws a keyboard user out of the table.
  function renderSourcesTable(all) {
    const tbody = el("sources-tbody");
    if (!tbody) return;
    const sources = state.onlyFailing ? all.filter((s) => state.failingIds.has(s.id)) : all;
    const rows = sources.map((s) => ({ id: s.id, html: renderSourceRow(s) }));
    const known = state.sourceRows;
    const sameRows = known && known.length === rows.length && known.every((r, i) => r.id === rows[i].id);
    const focused = tbody.contains(document.activeElement) ? document.activeElement : null;
    const focusKey = focused && {
      id: focused.closest("tr")?.dataset.sourceId,
      action: focused.getAttribute("data-action"),
      status: focused.getAttribute("data-status"),
    };

    if (sameRows) {
      rows.forEach((row, i) => {
        if (known[i].html === row.html) return;
        hidePagesTooltip();
        tbody.children[i].innerHTML = row.html;
      });
    } else {
      hidePagesTooltip();
      tbody.innerHTML = rows.map((row) => `<tr data-source-id="${row.id}">${row.html}</tr>`).join("");
    }
    state.sourceRows = rows;

    if (focusKey && !document.contains(focused)) {
      const at = (known || []).findIndex((r) => String(r.id) === focusKey.id);
      const row = tbody.querySelector(`tr[data-source-id="${focusKey.id}"]`);
      const target = row && [...row.querySelectorAll("a, button")].find(
        (n) => n.getAttribute("data-action") === focusKey.action && n.getAttribute("data-status") === focusKey.status
      );
      // The row is gone, as when a failing Source is fixed under the filter: take its neighbour.
      const near = row || tbody.children[Math.min(at, rows.length - 1)];
      (target || near?.querySelector("a") || el("btn-refresh-sources")).focus({ preventScroll: true });
    }
  }

  const SAFETY_LEVELS = ["none", "low", "medium", "high"];

  // The Source's safety level, plus a badge while stored pages wait for re-sanitization.
  function renderSafetyBadges(s) {
    const level = SAFETY_LEVELS.includes(s.safety_level) ? s.safety_level : "unknown";
    const strips = Number(s.pages_with_strips || 0);
    const pending = Number(s.pending_resync_pages || 0);
    const levelBadge = `<span class="badge badge-safety badge-safety-${level}" title="${formatNumber(strips)} Pages had content removed">${escapeHtml(level[0].toUpperCase() + level.slice(1))}</span>`;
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
    const syncing = state.sources.some((s) => s.id === id && isSyncing(s));
    el("confirm-delete-error").textContent = syncing ? "This Source is syncing. It can be removed when the Sync ends." : "";
    el("confirm-delete-error").hidden = !syncing;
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
      const index = (state.sourceRows || []).findIndex((r) => r.id === target.id);
      closeConfirmDeleteModal();
      const pages = Number(removed.pages_deleted);
      const what = pages ? ` and its ${pages === 1 ? "Page" : `${formatNumber(pages)} Pages`}` : "";
      showToast(`Removed ${removed.name}${what}`);
      await loadSourcesView();
      focusSourceAt(index);
    } catch (err) {
      const errorBox = el("confirm-delete-error");
      errorBox.textContent = err.message;
      errorBox.hidden = false;
    } finally {
      if (confirmBtn) confirmBtn.disabled = false;
    }
  }

  // After a removal the row that had focus is gone: go to its neighbour.
  function focusSourceAt(index) {
    const links = el("sources-tbody").querySelectorAll("a.source-name");
    const target = links[Math.min(Math.max(0, index), links.length - 1)] || el("btn-first-run-add");
    target?.focus();
  }

  async function handleSourcesTableClick(event) {
    const btn = event.target.closest("button[data-action]");
    if (!btn) return;

    const action = btn.getAttribute("data-action");
    const id = Number(btn.getAttribute("data-id"));

    if (action === "browse-status") {
      const status = btn.getAttribute("data-status") || "";
      navigateToBrowser(id, status);
      return;
    }

    if (action === "sync") {
      if (btn.getAttribute("aria-disabled") === "true") return;
      const name = btn.getAttribute("data-name") || String(id);
      if (await startSync(id, name)) showToast(`Sync of ${name} started`, false, id);
      await loadSourcesView();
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

  // Refresh interval: named choices, with seconds only for a value they do not cover.
  function setIntervalField(prefix, seconds) {
    const select = el(`${prefix}-interval`);
    const value = String(seconds);
    const named = [...select.options].some((o) => o.value === value);
    select.value = named ? value : "custom";
    el(`${prefix}-interval-secs`).value = named ? "" : value;
    showCustomInterval(prefix);
  }

  function showCustomInterval(prefix) {
    const custom = el(`${prefix}-interval`).value === "custom";
    el(`${prefix}-interval-custom`).hidden = !custom;
    el(`${prefix}-interval-secs`).disabled = !custom;
    el(`${prefix}-interval-secs`).required = custom;
  }

  function readInterval(prefix) {
    const value = el(`${prefix}-interval`).value;
    return Number(value === "custom" ? el(`${prefix}-interval-secs`).value : value);
  }

  // The origin as the server wants it, or why it cannot be one.
  function checkOrigin(kind, raw) {
    if (kind === "local") {
      if (/^https?:\/\//i.test(raw)) return { error: "This is a web address. Choose Website above." };
      // Finder and shells copy a path with quotes.
      const origin = raw.replace(/^(["'])(.*)\1$/, "$2");
      return /^(\/|[a-z]:[\\/])/i.test(origin) ? { origin } : { error: "Enter the full path of the folder, starting with /." };
    }
    if (/^(\/|~|\.{1,2}\/|[a-z]:\\)/i.test(raw)) {
      return { error: "This is a folder path. Choose Local folder above." };
    }
    const hasScheme = /^[a-z][a-z0-9+.-]*:\/\//i.test(raw);
    // Without a scheme, only something with a dot in its host is surely a web address.
    const origin = hasScheme ? raw : `https://${raw}`;
    const valid = URL.canParse(origin) && !/\s/.test(raw) && (hasScheme || /^[^/]*\w\.\w/.test(raw));
    return valid ? { origin } : { error: "Enter a full web address, such as https://docs.example.com/guide." };
  }

  const SAFETY_HINTS = {
    none: "Stores Pages as they were fetched.",
    low: "Removes covert characters, comments and dangerous links.",
    medium: "Also removes hidden and raw HTML, and external images.",
    high: "Strictest; also cuts Pages at 256 KiB.",
  };

  function showSafetyHint(prefix) {
    const level = el(`${prefix}-safety-level`).value || (state.addSourceKind === "local" ? "low" : "medium");
    el(`${prefix}-safety-hint`).textContent = SAFETY_HINTS[level];
  }

  function showAddError(message, onOrigin) {
    const box = el("add-source-error");
    box.textContent = message || "";
    box.hidden = !message;
    const input = el("add-origin");
    if (message && onOrigin) {
      input.setAttribute("aria-invalid", "true");
      input.focus();
    } else {
      input.removeAttribute("aria-invalid");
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
    el("add-safety-default").textContent = `Default (${state.addSourceKind === "local" ? "Low" : "Medium"})`;
    showSafetyHint("add");
    const label = el("add-origin-label");
    const input = el("add-origin");
    if (state.addSourceKind === "local") {
      label.textContent = "Folder path";
      input.placeholder = "/path/to/markdown/folder";
    } else {
      label.textContent = "Web address";
      input.placeholder = "https://docs.example.com/guide";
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
    el("add-source-form").reset();
    showAddError("");
    state.addSeq += 1;
    setAddSourceKind("web");
    setIntervalField("add", 86400);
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
    const submitBtn = el("btn-submit-add-source");
    showAddError("");

    const { origin, error } = checkOrigin(state.addSourceKind, el("add-origin").value.trim());
    if (error) {
      showAddError(error, true);
      return;
    }
    const name = el("add-name").value.trim();
    const tagsRaw = el("add-tags").value.trim();
    const intervalVal = readInterval("add");
    const maxPagesVal = Number(el("add-max-pages").value);
    const maxDepthVal = Number(el("add-max-depth").value);
    const safetyLevel = el("add-safety-level").value;
    const syncNow = !(event.submitter && event.submitter.value === "save");

    const payload = {
      origin,
      // The Sync starts with its own request: this one would only answer when it ends.
      sync_now: false,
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
      payload.render_js = el("add-render-js").value === "true";
    }

    const saveBtn = el("btn-save-add-source");
    submitBtn.disabled = true;
    saveBtn.disabled = true;
    (syncNow ? submitBtn : saveBtn).textContent = syncNow ? "Adding…" : "Saving…";
    // A dialog closed and opened again belongs to another Source: leave that one alone.
    const seq = state.addSeq;
    try {
      const created = await apiRequest("/api/sources", {
        method: "POST",
        body: payload,
      });
      if (seq === state.addSeq) closeAddSourceModal();
      const { id, name: createdName } = created.source;
      // The new Source must show, also when only the failing ones were listed.
      state.onlyFailing = false;
      const started = syncNow && (await startSync(id, createdName));
      showToast(started ? `Added ${createdName}; its first Sync is running` : `Added ${createdName}`, false, id);
      await loadSourcesView();
      // The first Source replaces the first-run panel, and with it the button that had focus.
      if (focusIsLost()) {
        el("sources-tbody").querySelector(`tr[data-source-id="${id}"] a`)?.focus();
      }
    } catch (err) {
      if (seq === state.addSeq) showAddError(err.message, true);
      else showToast(`${origin}: ${err.message}`, true);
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
      el("edit-origin").textContent = s.origin;
      el("edit-safety-level").value = s.safety_level;
      showSafetyHint("edit");
      el("edit-tags").value = (s.tags || []).join(", ");
      setIntervalField("edit", s.refresh_interval_secs);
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
    const interval = readInterval("edit");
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
        state.syncsStarted.set(s.id, Date.now());
        showToast(`Saved ${s.name}; Sync started`, false, s.id);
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
    const options = ['<option value="">All Sources</option>'].concat(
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

  // Bring the Browser in line with the hash: the filters, the list, then the open Page.
  async function loadBrowserView({ refresh = false } = {}) {
    if (!state.sourcesLoaded) {
      try {
        await fetchSources();
      } catch {
        // The Page list below reports a lost server.
      }
    }
    const params = readBrowserParams();
    const known = state.sources.some((s) => String(s.id) === params.source);
    const unknownSource = params.source !== "" && state.sources.length > 0 && !known;
    el("browser-source-missing").hidden = !unknownSource;
    if (!known) params.source = "";
    el("browser-source-select").value = params.source;
    el("browser-status-select").value = params.status;
    const input = el("browser-search-input");
    if (input.value.trim() !== params.q) input.value = params.q;
    el("btn-clear-browser-search").hidden = !input.value;

    const filter = JSON.stringify([params.source, params.status, params.q]);
    if (refresh) state.localPages.clear();
    if (refresh || filter !== state.browserFilter) {
      if (!(await searchBrowserPages(params, filter))) return;
    } else {
      // Back to the list on screen: a search still on its way must not replace it.
      state.browserSearchSeq += 1;
      el("browser-page-list").removeAttribute("aria-busy");
    }
    const now = readBrowserParams();
    if (state.view !== "browser") return;
    state.lastBrowserHash = window.location.hash;
    await showBrowserPage(now.page, refresh);
    if (!restoreScroll() && now.at) scrollToHeading(now.at);
  }

  // Read the filter controls into the hash. Typing replaces the entry, a choice adds one.
  function applyBrowserFilters(replace) {
    const hash = browserHash({
      source: el("browser-source-select").value,
      status: el("browser-status-select").value,
      q: el("browser-search-input").value.trim(),
    });
    if (hash !== window.location.hash) {
      // One entry per search, not per key: Back leaves the search in one step.
      const goesOn = replace && window.history.state?.searching;
      window.history[goesOn ? "replaceState" : "pushState"]({ searching: replace }, "", hash);
    }
    void loadBrowserView();
  }

  async function searchBrowserPages(params, filter) {
    const listEl = el("browser-page-list");
    const countEl = el("browser-page-count");
    // Only the latest search may render: a slower, superseded response is dropped.
    const seq = ++state.browserSearchSeq;
    const { scrollTop } = listEl;
    listEl.setAttribute("aria-busy", "true");
    if (!state.browserPages.length) listEl.innerHTML = '<div class="empty-state">Loading Pages…</div>';

    try {
      const query = new URLSearchParams();
      if (params.source) query.set("source", params.source);
      if (params.status) query.set("status", params.status);
      if (params.q) query.set("q", params.q);
      const qs = query.toString();
      const list = await fetchPageList(`/api/pages${qs ? `?${qs}` : ""}`);
      if (seq !== state.browserSearchSeq) return false;

      const sameList = state.browserFilter === filter;
      state.browserFilter = filter;
      state.browserPages = list.pages;
      state.browserTruncated = list.truncated;
      countEl.textContent = formatPageCount(list);
      el("browser-announce").textContent = `${formatPageCount(list)} Pages found`;
      renderBrowserPageList(params);
      listEl.scrollTop = sameList ? scrollTop : 0;
      return true;
    } catch (err) {
      if (seq !== state.browserSearchSeq) return false;
      state.browserFilter = null;
      state.browserPages = [];
      countEl.textContent = "–";
      listEl.innerHTML = errorBlock(err.message, "browser");
      state.currentPageDetail = null;
      el("browser-detail").innerHTML = '<div class="empty-state">Pick a Page to read it here.</div>';
      return false;
    } finally {
      if (seq === state.browserSearchSeq) listEl.removeAttribute("aria-busy");
    }
  }

  function renderBrowserPageList(params) {
    const listEl = el("browser-page-list");
    if (!state.browserPages.length) {
      const filtered = params.source || params.status || params.q;
      if (!state.sources.length) {
        listEl.innerHTML = '<div class="empty-state"><p>This vault has no Sources yet.</p><a class="btn btn-secondary btn-sm" href="#sources">Add a Source</a></div>';
      } else if (filtered) {
        const what = params.q ? `No Pages match “${escapeHtml(params.q)}”` : "No Pages match";
        const where = params.source || params.status ? " with these filters" : "";
        listEl.innerHTML = `<div class="empty-state"><p>${what}${where}.</p><a class="btn btn-secondary btn-sm" href="#browser">Clear filters</a></div>`;
      } else {
        listEl.innerHTML = '<div class="empty-state"><p>No Pages stored yet. Sync a Source to fill the vault.</p><a class="btn btn-secondary btn-sm" href="#sources">Go to Sources</a></div>';
      }
      return;
    }

    listEl.innerHTML = `<ul class="page-items">${state.browserPages
      .map((p) => {
        const http =
          p.status === "error" && p.http_status !== null && p.http_status !== undefined
            ? `<span>HTTP ${escapeHtml(p.http_status)}</span>`
            : "";
        const title = escapeHtml(p.title || p.uri);
        const badge = p.status === "active" ? "" : renderStatusBadge(p.status);
        const source = params.source ? "" : `<span class="page-item-source">${escapeHtml(p.source_name)}</span>`;
        return `<li><a class="page-item" data-page-id="${p.id}" href="${escapeHtml(browserHash({ ...params, page: p.id, at: "" }))}">
          <span class="page-item-title" dir="auto">${title}</span>
          <span class="page-item-uri" title="${escapeHtml(p.uri)}">${escapeHtml(p.uri)}</span>
          <span class="page-item-meta">${badge}${http}${source}<span>${formatNumber(p.word_count)} words</span></span>
        </a></li>`;
      })
      .join("")}</ul>${
      state.browserTruncated
        ? `<p class="list-end">Showing the first ${formatNumber(state.browserPages.length)} Pages. Search or pick a Source to see the others.</p>`
        : ""
    }`;
  }

  // Marks the open Page in place: the list is not rebuilt, so focus and scroll stay.
  function markSelectedPage(pageId) {
    el("browser-page-list").querySelectorAll(".page-item").forEach((item) => {
      const selected = Number(item.dataset.pageId) === pageId;
      item.classList.toggle("selected", selected);
      if (selected) item.setAttribute("aria-current", "true");
      else item.removeAttribute("aria-current");
    });
    const items = el("browser-page-list");
    setTabStop(el("browser-page-list"), ".page-item", items.querySelector(".selected") || items.querySelector(".page-item"));
  }

  // One Tab stop for the whole list, so the Page is one Tab away; the arrow keys move inside it.
  function setTabStop(list, selector, item) {
    list.querySelectorAll(selector).forEach((other) => {
      other.tabIndex = other === item ? 0 : -1;
    });
  }

  function moveInList(event, list, selector) {
    const item = event.target.closest(selector);
    if (!item) return;
    const items = [...list.querySelectorAll(selector)];
    const at = items.indexOf(item);
    const next = { ArrowDown: items[at + 1], ArrowUp: items[at - 1], Home: items[0], End: items[items.length - 1] }[event.key];
    if (!next) return;
    event.preventDefault();
    setTabStop(list, selector, next);
    next.focus();
  }

  const narrowBrowser = window.matchMedia("(max-width: 767px)");

  // Wide screens show the first Page when the hash names none; a narrow one shows the list.
  async function showBrowserPage(requested, refresh = false) {
    const split = el("browser-split");
    const cameFrom = split.classList.contains("shows-page") ? state.selectedPageId : null;
    split.classList.toggle("shows-page", requested !== null);
    const pageId = requested ?? (narrowBrowser.matches ? null : state.browserPages[0]?.id ?? null);

    if (pageId === null) {
      state.detailSeq += 1;
      state.selectedPageId = null;
      state.currentPageDetail = null;
      markSelectedPage(null);
      el("browser-detail").innerHTML = '<div class="empty-state">Pick a Page to read it here.</div>';
      if (cameFrom && narrowBrowser.matches) {
        el("browser-page-list").querySelector(`[data-page-id="${cameFrom}"]`)?.focus();
      }
      updateDocumentTitle();
      return;
    }
    if (!refresh && state.currentPageDetail?.id === pageId) {
      // Back to the Page on screen: one still loading must not replace it.
      state.detailSeq += 1;
      state.selectedPageId = pageId;
      el("browser-detail").removeAttribute("aria-busy");
      markSelectedPage(pageId);
      markMatches(readBrowserParams().q);
      updateDocumentTitle(state.currentPageDetail.title || state.currentPageDetail.uri);
      return;
    }
    await loadPageDetail(pageId, requested !== null);
  }

  async function loadPageDetail(pageId, chosen) {
    state.selectedPageId = pageId;
    markSelectedPage(pageId);
    const detailEl = el("browser-detail");
    // A slower response for a Page the user already left is dropped.
    const seq = ++state.detailSeq;
    detailEl.setAttribute("aria-busy", "true");

    try {
      const page = await apiRequest(`/api/pages/${pageId}`);
      if (seq !== state.detailSeq) return;
      state.currentPageDetail = page;
      await loadLocalPages(page);
      if (seq !== state.detailSeq) return;
      renderPageDetail(page);
      if (state.view === "browser") updateDocumentTitle(page.title || page.uri);
    } catch (err) {
      if (seq !== state.detailSeq) return;
      state.currentPageDetail = null;
      const gone = err.status === 404;
      detailEl.innerHTML = `<div class="reading-bar is-empty">${backToListLink()}</div>${
        gone
          ? '<div class="empty-state"><p>This Page is no longer in the vault. Its Source may have been removed or synced since.</p></div>'
          : errorBlock(err.message, "browser")
      }`;
    } finally {
      if (seq === state.detailSeq) {
        detailEl.removeAttribute("aria-busy");
        if (chosen && state.restoreY === null) revealDetail();
      }
    }
  }

  // Start a newly opened Page at its top; on a narrow screen it replaced the list, so focus follows.
  function revealDetail() {
    const split = el("browser-split");
    const header = document.querySelector(".topbar").offsetHeight;
    const top = split.getBoundingClientRect().top;
    if (narrowBrowser.matches) {
      window.scrollTo(0, 0);
      focusDetailTitle();
      return;
    }
    if (top < header) window.scrollBy(0, top - header - 16);
    // Opened from another view: the control that had focus is hidden now.
    if (focusIsLost()) {
      focusDetailTitle();
    }
  }

  function focusDetailTitle() {
    const detail = el("browser-detail");
    (detail.querySelector("h2") || detail.querySelector(".back-to-list"))?.focus({ preventScroll: true });
  }

  // True when no visible control has focus: its view was hidden or its element replaced.
  function focusIsLost() {
    const active = document.activeElement;
    return !active || active === document.body || !active.checkVisibility();
  }

  function backToListLink() {
    return `<a class="back-to-list btn btn-ghost btn-sm" href="${escapeHtml(browserHash({ ...readBrowserParams(), page: null }))}"><span aria-hidden="true">‹</span> <span class="back-label">Results</span></a>`;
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

  function renderSectionBody(mdText, page) {
    if (state.renderFormat === "raw") {
      return `<pre class="md-block">${escapeHtml(mdText)}</pre>`;
    }
    return renderMarkdown(mdText, page);
  }

  function renderSection(sec, page, index) {
    const parts = String(sec.heading_path || "").split(" > ");
    const heading = sec.heading || parts[parts.length - 1];
    // Text before the first heading is stored under the name "(Intro)".
    const title = !heading || heading === "(Intro)" ? "Introduction" : heading;
    const parents = parts.slice(0, -1).join(" › ");
    const words = Number(sec.word_count || 0);
    const body = String(sec.content_md || "");
    // The first section mostly repeats the Page title, which is right above it.
    const repeated = index === 0 && title === page.title ? " sr-only" : "";
    const parentHtml = parents ? `<span class="section-path">${escapeHtml(parents)}</span>` : "";
    const level = Math.min(6, Math.max(1, Number(sec.level) || 1));
    const group = body.trim() ? "" : " doc-section-group";
    return `<section class="doc-section${group}">
        <header class="section-head${repeated}">
          ${parentHtml}
          <h3 class="section-title section-title-${level}" data-level="${level}" data-md-slug="${escapeHtml(slugify(title))}">${escapeHtml(title)}</h3>
          ${words ? `<span class="section-words">${formatNumber(words)} words</span>` : ""}
        </header>
        ${body.trim() ? renderSectionBody(body, page) : ""}
      </section>`;
  }

  function renderToggle(label, attribute, current, options) {
    const buttons = options
      .map(
        ([value, text]) =>
          `<button type="button" class="segmented-btn${value === current ? " active" : ""}" ${attribute}="${value}" aria-pressed="${value === current}">${text}</button>`
      )
      .join("");
    return `<div class="segmented segmented-sm" role="group" aria-label="${label}">${buttons}</div>`;
  }

  function renderPageDetail(page) {
    const detailEl = el("browser-detail");
    const isWeb = /^https?:\/\//i.test(page.uri);
    const uri = escapeHtml(page.uri);

    detailEl.innerHTML = `
      <div class="reading-bar" id="reading-bar">
        ${backToListLink()}
        <details class="outline" id="page-outline" hidden></details>
        <div class="match-nav" id="match-nav" role="group" aria-label="Search matches" hidden>
          <span id="match-count" role="status"></span>
          <button type="button" class="btn btn-secondary btn-xs" data-match-step="-1" aria-label="Previous match" title="Previous match">↑</button>
          <button type="button" class="btn btn-secondary btn-xs" data-match-step="1" aria-label="Next match" title="Next match">↓</button>
        </div>
      </div>
      <div class="detail-header">
        <h2 class="detail-title" tabindex="-1">${escapeHtml(page.title || page.uri)}</h2>
        <div class="source-origin">${isWeb ? `<a href="${uri}" target="_blank" rel="noopener noreferrer">${uri}</a>` : uri}</div>
        <div class="detail-meta-row">
          <a href="${browserHash({ source: page.source_id })}">${escapeHtml(page.source_name)}</a>
          ${renderStatusBadge(page.status)}
          <span>${formatNumber(page.word_count)} words</span>
          <span title="${escapeHtml(formatTimestamp(page.last_changed_at))}">Changed ${escapeHtml(formatRelativeTime(page.last_changed_at))}</span>
          <span title="${escapeHtml(formatTimestamp(page.last_checked_at))}">Checked ${escapeHtml(formatRelativeTime(page.last_checked_at))}</span>
          <div class="safety-panel" id="page-safety-panel" hidden></div>
        </div>
        ${renderPageStatusBanner(page)}
        <div class="detail-controls">
          ${renderToggle("Text format", "data-render-format", state.renderFormat, [["rendered", "Rendered"], ["raw", "Markdown"]])}
          ${renderToggle("Page layout", "data-detail-mode", state.detailMode, [["sections", "Sections"], ["full", "Full Page"]])}
          <button type="button" class="btn btn-ghost btn-sm" data-action="copy-page-md">Copy Markdown</button>
        </div>
      </div>
      <div class="detail-body" id="detail-body"></div>
    `;
    renderSafetyPanel(page);
    renderDetailBody(page);
  }

  // Only the text: switching format or layout keeps the header, and so the focused toggle.
  function renderDetailBody(page) {
    const sections = Array.isArray(page.sections) ? page.sections : [];
    state.renderBudget = newBudget();
    let html;
    if (!String(page.content_md || "").trim()) {
      html = '<div class="empty-state">No text is stored for this Page.</div>';
    } else if (state.detailMode === "full" || !sections.length) {
      html = renderSectionBody(page.content_md, page);
    } else {
      html = sections.map((sec, i) => renderSection(sec, page, i)).join("");
    }
    el("detail-body").innerHTML = html;
    // Each block takes the reading direction of its own text. `dir="auto"` would not do for a
    // quote or list: it skips the text of children that have a direction themselves.
    el("detail-body").querySelectorAll("p, h3, h4, h5, h6, ul, ol, blockquote, table").forEach((block) => {
      const letter = /\p{L}/u.exec(block.textContent)?.[0];
      if (letter && /[\p{Script=Arabic}\p{Script=Hebrew}\p{Script=Syriac}\p{Script=Thaana}\p{Script=Nko}]/u.test(letter)) block.dir = "rtl";
      else if (block.parentElement.closest("[dir=rtl]")) block.dir = "ltr";
    });
    renderOutline(page);
    markMatches(readBrowserParams().q);
  }

  // Heading links as GitHub makes them: a repeated heading gets "-1", "-2" and so on.
  function findHeading(slug) {
    const loose = (text) => text.replace(/-+/g, "-");
    const seen = new Map();
    let near = null;
    for (const heading of el("detail-body").querySelectorAll("[data-md-slug]")) {
      const base = heading.dataset.mdSlug;
      const count = seen.get(base) || 0;
      seen.set(base, count + 1);
      if ((count ? `${base}-${count}` : base) === slug) return heading;
      if (!near && loose(base) === loose(slug)) near = heading;
    }
    return near;
  }

  function scrollToHeading(slug) {
    const heading = findHeading(slug);
    if (!heading) return;
    heading.tabIndex = -1;
    (heading.closest(".section-head") || heading).scrollIntoView();
    heading.focus({ preventScroll: true });
  }

  // The words of the search, marked in the open Page without touching its DOM.
  function markMatches(query) {
    const words = query.toLowerCase().split(/[^\p{L}\p{N}_]+/u).filter((w) => w.length > 1);
    // The index matches word stems: "syncing" also finds "sync".
    const stems = words.map((w) => (w.length > 5 ? w.replace(/(?:ing|ed|es|s)$/, "") : w));
    state.matches = [];
    state.matchIdx = -1;
    if (stems.length) {
      const pattern = new RegExp(`(?<![\\p{L}\\p{N}])(?:${stems.join("|")})[\\p{L}\\p{N}_]*`, "giu");
      // Only the Page's own text: not the paths, counts and labels added around it.
      const added = ".sr-only, .section-path, .section-words, .md-code-header";
      const walker = document.createTreeWalker(el("detail-body"), NodeFilter.SHOW_TEXT, (node) =>
        node.parentElement.closest(added) ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT
      );
      while (walker.nextNode() && state.matches.length < MAX_MATCHES) {
        for (const match of walker.currentNode.data.matchAll(pattern)) {
          const range = document.createRange();
          range.setStart(walker.currentNode, match.index);
          range.setEnd(walker.currentNode, match.index + match[0].length);
          state.matches.push(range);
          if (state.matches.length === MAX_MATCHES) break;
        }
      }
    }
    if (window.CSS?.highlights && window.Highlight) {
      CSS.highlights.delete("search-current");
      CSS.highlights.set("search", new Highlight(...state.matches));
    }
    el("match-nav").hidden = !state.matches.length;
    el("match-count").innerHTML = `<span class="match-zero">0/</span>${formatMatchTotal()}<span class="match-word"> ${state.matches.length === 1 ? "match" : "matches"}</span>`;
    updateReadingBar();
  }

  // Marking stops at a limit: a "+" then says that there are more.
  function formatMatchTotal() {
    const total = state.matches.length;
    return `${formatNumber(total)}${total === MAX_MATCHES ? "+" : ""}`;
  }

  function stepMatch(step) {
    const total = state.matches.length;
    const top = el("reading-bar").getBoundingClientRect().bottom;
    const place = (range) => range.getBoundingClientRect().top;
    const current = state.matches[state.matchIdx];
    // Go on from the current match while it is in view, else from where the reader is.
    if (current && place(current) >= top && place(current) < window.innerHeight) {
      state.matchIdx = (state.matchIdx + step + total) % total;
    } else if (step > 0) {
      state.matchIdx = Math.max(0, state.matches.findIndex((range) => place(range) >= top));
    } else {
      const above = state.matches.findLastIndex((range) => place(range) < top);
      state.matchIdx = above < 0 ? total - 1 : above;
    }
    const range = state.matches[state.matchIdx];
    if (window.CSS?.highlights && window.Highlight) CSS.highlights.set("search-current", new Highlight(range));
    // Code and tables scroll sideways on their own.
    const box = range.startContainer.parentElement.closest(".md-code-pre, .md-table-wrap");
    if (box) box.scrollLeft += range.getBoundingClientRect().left - box.getBoundingClientRect().left - box.clientWidth / 3;
    window.scrollBy(0, range.getBoundingClientRect().top - window.innerHeight / 3);
    el("match-count").innerHTML = `${formatNumber(state.matchIdx + 1)}<span class="match-of"> of </span>${formatMatchTotal()}`;
  }

  // Shown only when it has something to offer; on a phone the way back is always there.
  function updateReadingBar() {
    el("reading-bar").classList.toggle("is-empty", el("page-outline").hidden && el("match-nav").hidden);
  }

  // What the Page contains, for one that is long enough to get lost in.
  function renderOutline(page) {
    const headings = [...el("detail-body").querySelectorAll("[data-md-slug]")];
    const outline = el("page-outline");
    outline.hidden = headings.length < 4;
    if (outline.hidden) return;
    const levels = headings.map((h) => Number(h.dataset.level));
    const top = Math.min(...levels);
    const seen = new Map();
    const items = headings.map((heading, i) => {
      const base = heading.dataset.mdSlug;
      const count = seen.get(base) || 0;
      seen.set(base, count + 1);
      const at = count ? `${base}-${count}` : base;
      const href = escapeHtml(browserHash({ ...readBrowserParams(), page: page.id, at }));
      const depth = Math.min(3, levels[i] - top);
      return `<li class="outline-${depth}"><a href="${href}" data-md-anchor="${escapeHtml(at)}">${escapeHtml(heading.textContent)}</a></li>`;
    });
    outline.innerHTML = `<summary>Contents</summary><ul>${items.join("")}</ul>`;
  }

  function setDetailToggle(attribute, value) {
    el("browser-detail").querySelectorAll(`[${attribute}]`).forEach((btn) => {
      const active = btn.getAttribute(attribute) === value;
      btn.classList.toggle("active", active);
      btn.setAttribute("aria-pressed", String(active));
    });
    renderDetailBody(state.currentPageDetail);
  }

  // Per-page sanitizer summary, built with textContent only: rule ids come from the vault.
  function renderSafetyPanel(page) {
    const panel = el("page-safety-panel");
    if (!panel) return;
    panel.replaceChildren();
    const counts = page.safety_rule_counts || {};
    const rules = Object.keys(counts).sort();
    const count = Number(page.stripped_count || 0);
    const level = page.applied_html_level || page.applied_md_level || "none";
    const removed = count === 0 ? "nothing removed" : `${formatNumber(count)} ${count === 1 ? "item" : "items"} removed`;
    const text = `Safety level ${level}: ${removed}`;
    if (!rules.length) {
      panel.textContent = text;
      panel.hidden = false;
      return;
    }
    const details = document.createElement("details");
    const summary = document.createElement("summary");
    summary.textContent = text;
    details.appendChild(summary);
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
    details.appendChild(list);
    panel.appendChild(details);
    panel.hidden = false;
  }

  // View 3: Changes & Health
  async function loadChangesView() {
    try {
      const before = state.sources;
      await fetchSources();
      renderFailingSources();
      void reportFinishedSyncs(before, state.sources);
      schedulePoll();
    } catch {
      // The two lists below report a lost server.
    }
    const loaded = await Promise.all([loadRecentChanges(), loadHealthPages()]);
    if (state.returnToChange && focusIsLost()) {
      el("changes-tbody").querySelector(".row-selected .change-select")?.focus();
    }
    state.returnToChange = false;
    restoreScroll();
    return loaded.every(Boolean);
  }

  // A Source whose Sync failed may have no Error Page at all, so it gets its own list.
  function renderFailingSources() {
    const failing = state.sources.filter((s) => state.failingIds.has(s.id));
    const html = failing
      .map((s) => {
        const name = escapeHtml(s.name);
        const syncing = isSyncing(s);
        const reason = escapeHtml(syncing ? "Syncing…" : plainMessage(s.last_error || "No reason recorded"));
        return `<li>
          <div class="failing-text">
            <a class="source-name" href="${browserHash({ source: s.id })}">${name}</a>
            <span class="failing-reason" title="${reason}">${reason}</span>
          </div>
          <button type="button" class="btn btn-secondary btn-sm" data-action="sync" data-id="${s.id}" aria-label="${syncing ? "Syncing" : "Sync"} ${name}"${syncing ? ' aria-disabled="true"' : ""}>Sync</button>
        </li>`;
      })
      .join("");
    if (html === state.failingHtml) return;
    state.failingHtml = html;
    el("failing-count").textContent = formatNumber(failing.length);
    keepFocus(el("failing-list"), "btn-refresh-changes", () => {
      el("failing-list").innerHTML = html;
      el("failing-sources").hidden = !failing.length;
    });
  }

  // Re-render a list without losing the keyboard focus: the control at the same place takes it.
  function keepFocus(container, fallbackId, render) {
    const controls = () => [...container.querySelectorAll("a, button")];
    const at = controls().indexOf(document.activeElement);
    render();
    if (at < 0) return;
    const now = controls();
    (now[Math.min(at, now.length - 1)] || el(fallbackId)).focus({ preventScroll: true });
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
          // Without the diffs: they would fill the answer's size limit after a few large Pages.
          sql: `SELECT page_id, source_name, uri, title, changed_at, (SELECT COUNT(*) FROM page_revisions) FROM v_recent_changes LIMIT ${MAX_CHANGES}`,
          limit: MAX_CHANGES,
        },
      });
      const rows = (res && Array.isArray(res.rows) ? res.rows : []).map((r) => ({
        page_id: r[0],
        source_name: r[1],
        uri: r[2],
        title: r[3],
        changed_at: r[4],
      }));
      const total = rows.length ? Number(res.rows[0][5]) : 0;

      state.changesRows = rows;
      countEl.textContent = formatNumber(total);

      if (!rows.length) {
        state.currentDiffText = "";
        if (copyBtn) copyBtn.disabled = true;
        tbody.innerHTML =
          '<tr><td colspan="3" class="empty-cell">No Page has changed since it was first stored. A Sync that finds a change lists it here.</td></tr>';
        el("diff-open-page").hidden = true;
        diffMeta.textContent = "";
        diffMeta.title = "";
        diffViewer.innerHTML =
          '<div class="empty-state">Nothing to compare yet.</div>';
        return true;
      }

      const keepSelected = rows.some((r) => r.page_id === state.selectedChangePageId);
      state.selectedChangePageId = keepSelected
        ? state.selectedChangePageId
        : rows[0].page_id;

      renderChangesTable(total);
      const selected = rows.find((r) => r.page_id === state.selectedChangePageId);
      return selected ? await showChange(selected) : true;
    } catch (err) {
      tbody.innerHTML = `<tr><td colspan="3" class="empty-cell">${errorBlock(err.message, "changes")}</td></tr>`;
    }
  }

  function renderChangesTable(total) {
    const rest =
      total > state.changesRows.length
        ? `<tr><td colspan="3" class="list-end">Showing the latest ${formatNumber(state.changesRows.length)} of ${formatNumber(total)} changes. The SQL Explorer reaches the others.</td></tr>`
        : "";
    const html = state.changesRows
      .map(
        (row) => `<tr class="clickable" data-change-page-id="${row.page_id}">
          <td class="cell-primary">
            <button type="button" class="change-select" aria-pressed="false">${escapeHtml(row.title || row.uri)}</button>
            <div class="source-origin">${escapeHtml(row.uri)}</div>
          </td>
          <td data-label="Source">${escapeHtml(row.source_name)}</td>
          <td class="nowrap" data-label="Changed">${renderTimeCellContent(row.changed_at)}</td>
        </tr>`
      )
      .join("");
    keepFocus(el("changes-tbody"), "btn-refresh-changes", () => {
      el("changes-tbody").innerHTML = html + rest;
    });
    markSelectedChange();
  }

  function markSelectedChange() {
    el("changes-tbody").querySelectorAll("tr[data-change-page-id]").forEach((row) => {
      const selected = Number(row.dataset.changePageId) === state.selectedChangePageId;
      row.classList.toggle("row-selected", selected);
      row.querySelector(".change-select").setAttribute("aria-pressed", String(selected));
      if (selected) setTabStop(el("changes-tbody"), ".change-select", row.querySelector(".change-select"));
    });
  }

  async function showChange(change) {
    const seq = ++state.changeSeq;
    const viewer = el("diff-viewer");
    viewer.setAttribute("aria-busy", "true");
    try {
      const diff = await apiRequest(`/api/pages/${change.page_id}/diff`);
      if (seq !== state.changeSeq) return true;
      renderUnifiedDiff({ ...change, unified_diff: diff.unified_diff });
      return true;
    } catch (err) {
      if (seq !== state.changeSeq) return true;
      renderUnifiedDiff({ ...change, unified_diff: "" });
      viewer.innerHTML = errorBlock(err.message, "changes");
      return false;
    } finally {
      if (seq === state.changeSeq) viewer.removeAttribute("aria-busy");
    }
  }

  function renderUnifiedDiff(change) {
    const diffViewer = el("diff-viewer");
    const diffMeta = el("diff-meta");
    const copyBtn = el("btn-copy-diff");
    const open = el("diff-open-page");
    open.href = browserHash({ page: change.page_id });
    open.hidden = false;
    const metaLabel = `${change.source_name} · ${change.uri}`;
    diffMeta.textContent = metaLabel;
    diffMeta.title = metaLabel;

    const stored = String(change.unified_diff || "");
    const raw = stored.replace(/\n\.\.\. \[truncated at 64 KB\]$/, "");
    const cutNote =
      raw === stored ? "" : '<p class="alert alert-warn diff-cut">This change is larger than 64 KB. Only its first part is stored.</p>';
    state.currentDiffText = stored;
    if (copyBtn) copyBtn.disabled = !raw.trim();

    if (!raw.trim()) {
      diffViewer.innerHTML = '<div class="empty-state">No difference is stored for this change.</div>';
      return;
    }

    const lines = raw.split("\n");
    diffViewer.innerHTML = cutNote + lines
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
    select.innerHTML = ['<option value="">All Sources</option>']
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
        '<tr><td colspan="7" class="empty-cell">No Stale or Error Pages.</td></tr>';
      return;
    }

    const total = state.filteredHealthPages.length;
    if (!total) {
      if (pagination) pagination.hidden = true;
      tbody.innerHTML =
        '<tr><td colspan="7" class="empty-cell">No Page matches this filter.</td></tr>';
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
          p.http_status === null || p.http_status === undefined ? "–" : String(p.http_status);
        const errMsg = p.error_message
          ? escapeHtml(p.error_message)
          : '<span class="null-val">–</span>';
        return `<tr>
          <td data-label="Status">${renderStatusBadge(status)}</td>
          <td data-label="Source">${escapeHtml(p.source_name)}</td>
          <td class="cell-primary mono uri-cell">${escapeHtml(p.uri)}</td>
          <td data-label="HTTP">${escapeHtml(httpStatus)}</td>
          <td data-label="Error">${errMsg}</td>
          <td data-label="Checked">${renderTimeCellContent(p.last_checked_at)}</td>
          <td class="actions-col" data-label="Actions">
            <button type="button" class="btn btn-secondary btn-xs" data-action="inspect-health-page" data-source-id="${p.source_id}" data-source-name="${escapeHtml(p.source_name)}" data-status="${escapeHtml(status)}" data-page-id="${p.id}">Open Page</button>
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
      filterHealthPages(false);
      // Back from Inspect: return to the row it was opened from.
      if (state.returnToHealthPage !== null && focusIsLost()) {
        el("health-tbody").querySelector(`button[data-page-id="${state.returnToHealthPage}"]`)?.focus();
      }
      state.returnToHealthPage = null;
      return true;
    } catch (err) {
      tbody.innerHTML = `<tr><td colspan="7" class="empty-cell">${errorBlock(err.message, "changes")}</td></tr>`;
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
      // insertText keeps the query it replaces one Undo away; setting `value` would not.
      input.focus();
      input.select();
      if (!document.execCommand("insertText", false, preset.sql)) input.value = preset.sql;
      void runSqlQuery();
    });

    if (!input.value.trim()) {
      input.value = window.sessionStorage.getItem(SQL_DRAFT_KEY) || SQL_PRESETS[0].sql;
    }
    input.addEventListener("input", () => window.sessionStorage.setItem(SQL_DRAFT_KEY, input.value));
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
      metaEl.textContent = "";
      state.sqlSeq += 1;
      state.lastSqlResult = null;
      setSqlExportButtonsEnabled(false);
      wrapEl.innerHTML = '<div class="empty-state">Run a query to see its rows.</div>';
      errorEl.textContent = "Enter a read-only SELECT query.";
      errorEl.hidden = false;
      return;
    }

    // Only the latest query may render: a slower, superseded response is dropped.
    const seq = ++state.sqlSeq;
    metaEl.textContent = "Running…";
    wrapEl.setAttribute("aria-busy", "true");
    try {
      const res = await apiRequest("/api/query", {
        method: "POST",
        body: { sql, limit },
      });
      if (seq !== state.sqlSeq) return;

      const columns = Array.isArray(res.columns) ? res.columns : [];
      const rows = Array.isArray(res.rows) ? res.rows : [];
      state.lastSqlResult = { columns, rows };
      setSqlExportButtonsEnabled(columns.length > 0 && rows.length > 0);

      metaEl.textContent = `${formatNumber(res.row_count)} ${res.row_count === 1 ? "row" : "rows"} in ${res.elapsed_ms} ms`;

      if (res.truncated && res.truncation_hint) {
        truncEl.textContent = res.truncation_hint;
        truncEl.hidden = false;
      }

      renderSqlResultsTable(columns, rows, wrapEl);
    } catch (err) {
      if (seq !== state.sqlSeq) return;
      state.lastSqlResult = null;
      setSqlExportButtonsEnabled(false);
      metaEl.textContent = "Query failed";
      errorEl.textContent = err.message;
      errorEl.hidden = false;
      wrapEl.innerHTML = '<div class="empty-state">No result: the query failed.</div>';
    } finally {
      if (seq === state.sqlSeq) wrapEl.removeAttribute("aria-busy");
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

  // A local reload ends in milliseconds: without a sign, the button looks dead.
  async function refreshWithFeedback(button, load) {
    if (button.getAttribute("aria-disabled") === "true") return;
    const label = button.querySelector("span");
    const text = label.textContent;
    button.setAttribute("aria-disabled", "true");
    button.classList.add("is-busy");
    const [loaded] = await Promise.all([load(), new Promise((resolve) => window.setTimeout(resolve, 400))]);
    label.textContent = loaded ? "Up to date" : "Not refreshed";
    button.classList.remove("is-busy");
    window.setTimeout(() => {
      label.textContent = text;
      button.removeAttribute("aria-disabled");
    }, 1200);
  }

  // Event Wiring
  function initEvents() {
    el("btn-refresh-sources").addEventListener("click", (e) => void refreshWithFeedback(e.currentTarget, loadSourcesView));
    el("btn-sync-all").addEventListener("click", () => void syncAllSources());
    el("kpi-failing").addEventListener("click", () => {
      state.onlyFailing = !state.onlyFailing;
      renderSourcesKpis(state.sources);
      renderSourcesTable(state.sources);
      if (focusIsLost()) el("btn-refresh-sources").focus();
    });
    el("failing-sources").addEventListener("click", async (event) => {
      const btn = event.target.closest("button[data-action='sync']");
      if (!btn || btn.getAttribute("aria-disabled") === "true") return;
      const id = Number(btn.dataset.id);
      const { name } = state.sources.find((s) => s.id === id);
      if (await startSync(id, name)) showToast(`Sync of ${name} started`, false, id);
      await pollSources();
    });
    el("btn-open-add-source").addEventListener("click", openAddSourceModal);
    el("btn-first-run-add").addEventListener("click", openAddSourceModal);
    document.addEventListener("click", (event) => {
      const retry = event.target.closest("button[data-retry]")?.dataset.retry;
      if (retry === "sources") void loadSourcesView();
      if (retry === "browser") void loadBrowserView({ refresh: true });
      if (retry === "changes") void loadChangesView();
    });
    // The queue of "Sync all" lives in this page.
    window.addEventListener("beforeunload", (event) => {
      if (state.syncQueue.length) event.preventDefault();
    });
    // Come back to a tab: catch up once, and go on polling if a Sync still runs.
    document.addEventListener("visibilitychange", () => {
      // Hidden: `schedulePoll` stops the polling, unless "Sync all" still has Sources to start.
      if (document.hidden) schedulePoll();
      else if (state.view === "sources") void loadSourcesView();
      else schedulePoll();
    });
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

    // Backdrop light-dismiss fallback for browsers without native `closedby="any"`. The two
    // forms leave it out: a stray click must not throw away what was typed.
    [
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
        showAddError("");
      });
    });

    // The browser cannot show an error on a field inside a closed section.
    el("add-source-form").addEventListener("invalid", (event) => {
      if (event.target.closest("#add-advanced")) el("add-advanced").open = true;
    }, true);
    el("add-origin").addEventListener("input", () => showAddError(""));
    ["add", "edit"].forEach((prefix) => {
      el(`${prefix}-safety-level`).addEventListener("change", () => showSafetyHint(prefix));
      el(`${prefix}-interval`).addEventListener("change", () => {
        showCustomInterval(prefix);
        if (el(`${prefix}-interval`).value === "custom") el(`${prefix}-interval-secs`).focus();
      });
    });

    document.querySelector(".skip-link").addEventListener("click", (event) => {
      event.preventDefault();
      el("main-content").focus();
    });

    el("sources-tbody").addEventListener("click", (e) => void handleSourcesTableClick(e));

    // Knowledge Browser events & debounced live search
    const searchInput = el("browser-search-input");
    const clearSearchBtn = el("btn-clear-browser-search");

    el("browser-filter-form").addEventListener("submit", (e) => {
      e.preventDefault();
      window.clearTimeout(state.searchTimer);
      applyBrowserFilters(true);
    });
    el("browser-source-select").addEventListener("change", () => applyBrowserFilters(false));
    el("browser-status-select").addEventListener("change", () => applyBrowserFilters(false));

    searchInput.addEventListener("input", () => {
      clearSearchBtn.hidden = !searchInput.value;
      window.clearTimeout(state.searchTimer);
      state.searchTimer = window.setTimeout(() => applyBrowserFilters(true), 220);
    });
    clearSearchBtn.addEventListener("click", () => {
      window.clearTimeout(state.searchTimer);
      searchInput.value = "";
      clearSearchBtn.hidden = true;
      searchInput.focus();
      applyBrowserFilters(true);
    });
    narrowBrowser.addEventListener("change", () => {
      if (state.view === "browser") void loadBrowserView();
    });

    // The Page links work with Tab and Enter; the arrow keys step through them faster.
    [["browser-page-list", ".page-item"], ["changes-tbody", ".change-select"]].forEach(([id, selector]) => {
      el(id).addEventListener("keydown", (event) => moveInList(event, el(id), selector));
    });

    el("browser-detail").addEventListener("click", (event) => {
      const modeBtn = event.target.closest("button[data-detail-mode]");
      if (modeBtn && state.currentPageDetail) {
        state.detailMode = modeBtn.getAttribute("data-detail-mode") || "sections";
        setDetailToggle("data-detail-mode", state.detailMode);
        return;
      }

      const fmtBtn = event.target.closest("button[data-render-format]");
      if (fmtBtn && state.currentPageDetail) {
        state.renderFormat = fmtBtn.getAttribute("data-render-format") || "rendered";
        setDetailToggle("data-render-format", state.renderFormat);
        return;
      }

      const anchor = event.target.closest("a[data-md-anchor]");
      if (anchor && state.currentPageDetail) {
        event.preventDefault();
        const at = anchor.getAttribute("data-md-anchor");
        if (!findHeading(at)) {
          showToast("This Page has no such heading");
          return;
        }
        const hash = browserHash({ ...readBrowserParams(), page: state.currentPageDetail.id, at });
        if (hash !== window.location.hash) window.history.pushState(null, "", hash);
        state.lastBrowserHash = hash;
        el("page-outline").open = false;
        scrollToHeading(at);
        return;
      }

      const step = event.target.closest("button[data-match-step]");
      if (step) {
        stepMatch(Number(step.dataset.matchStep));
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

    // The outline is a menu over the text: it closes like one.
    document.addEventListener("click", (event) => {
      const outline = el("page-outline");
      if (outline?.open && !outline.contains(event.target)) outline.open = false;
    });
    el("browser-detail").addEventListener("keydown", (event) => {
      const outline = el("page-outline");
      if (event.key !== "Escape" || !outline?.open) return;
      outline.open = false;
      outline.querySelector("summary").focus();
    });

    // Changes & Health events
    async function selectChangeRow(row) {
      if (!row) return;
      const pageId = Number(row.getAttribute("data-change-page-id"));
      const found = state.changesRows.find((r) => r.page_id === pageId);
      if (found) {
        state.selectedChangePageId = found.page_id;
        markSelectedChange();
        await showChange(found);
        // Stacked under the list, the difference would open out of sight.
        const panel = el("diff-viewer").closest(".panel");
        const list = el("changes-tbody").closest(".panel");
        if (panel.offsetTop > list.offsetTop && panel.getBoundingClientRect().top > window.innerHeight / 2) {
          panel.scrollIntoView({ block: "start" });
          el("diff-viewer").focus({ preventScroll: true });
        }
      }
    }

    el("diff-open-page").addEventListener("click", () => {
      state.returnToChange = true;
    });
    el("btn-refresh-changes").addEventListener("click", (e) => void refreshWithFeedback(e.currentTarget, loadChangesView));
    el("changes-tbody").addEventListener("click", (event) => {
      void selectChangeRow(event.target.closest("tr[data-change-page-id]"));
    });
    const diffWrapBtn = el("btn-toggle-diff-wrap");
    if (diffWrapBtn) {
      diffWrapBtn.setAttribute("aria-pressed", String(state.diffWrap));
      el("diff-viewer").classList.toggle("wrap-lines", state.diffWrap);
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
      state.returnToHealthPage = pageId;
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

    // Each history entry remembers how far the user had read.
    window.history.scrollRestoration = "manual";
    let scrollTimer = null;
    const saveScroll = () => {
      window.clearTimeout(scrollTimer);
      if (state.restoreY !== null) return;
      window.history.replaceState({ ...window.history.state, y: Math.round(window.scrollY) }, "");
    };
    window.addEventListener("scroll", () => {
      window.clearTimeout(scrollTimer);
      const hash = window.location.hash;
      scrollTimer = window.setTimeout(() => {
        if (hash === window.location.hash) saveScroll();
      }, 120);
    }, { passive: true });
    // Leaving through a link: save now, and drop a search typed just before.
    document.addEventListener("click", (event) => {
      if (!event.target.closest('a[href^="#"]')) return;
      saveScroll();
      window.clearTimeout(state.searchTimer);
    }, true);
    window.addEventListener("popstate", (event) => {
      state.restoreY = event.state?.y ?? null;
    });
    // Another window of this vault may have changed it meanwhile.
    window.addEventListener("focus", () => {
      if (state.view === "sources" && state.sourcesLoaded) void loadSourcesView();
    });

    window.addEventListener("hashchange", () => {
      // The user moved on: a search typed just before must not pull them back.
      window.clearTimeout(state.searchTimer);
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
    state.restoreY = window.history.state?.y ?? null;
    setActiveView(parseHashView(), true);
  }

  document.addEventListener("DOMContentLoaded", boot);
})();
