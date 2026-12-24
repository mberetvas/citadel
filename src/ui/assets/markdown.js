// XSS-safe, dependency-free Markdown renderer for stored Pages. Page text is untrusted:
// everything is escaped, only http(s) links become links, and nothing remote is loaded.
(() => {
  "use strict";

  // Deeper quotes or lists than this render as plain text, so hostile nesting stays cheap.
  const MAX_DEPTH = 10;
  // What one Page may add beyond its own text. Short table rows are padded to the header's width
  // and a reference repeats its URL, so a small hostile Page could become gigabytes of HTML.
  // Past the limit, table rows show as text and references as written.
  const newBudget = () => ({ cells: 20000, referenceChars: 500000 });
  const MAX_REFERENCE_URL = 2000;

  const FENCE = /^(\s*)(`{3,}|~{3,})([^`]*)$/;
  const HEADING = /^\s{0,3}(#{1,6})\s+(.+)$/;
  const RULE = /^\s{0,3}(?:-(?:\s*-){2,}|\*(?:\s*\*){2,}|_(?:\s*_){2,})\s*$/;
  const QUOTE = /^\s{0,3}(?:>|->)\s?(.*)$/;
  const ITEM = /^(\s*)([-*+]|\d{1,9}[.)])(\s+)(.*)$/;
  const TABLE_RULE = /^\|?\s{0,99}:?-+:?\s{0,99}(?:\|\s{0,99}:?-+:?\s{0,99})*\|?$/;

  // Presentational HTML inside Markdown: the tags are dropped and their text stays. Any other
  // `<...>` is shown as written, since it may be code (`Vec<String>`), and so are comments.
  const HTML_TAG =
    /<(\/?)(a|abbr|b|big|br|center|code|dd|del|details|div|dl|dt|em|figcaption|figure|font|h[1-6]|hr|i|img|ins|kbd|li|ol|p|picture|pre|s|small|source|span|strong|sub|summary|sup|table|tbody|td|tfoot|th|thead|tr|u|ul|video)(\s[^<>]*|\/)?>/gi;

  const ENTITY = /&(?:#(\d{1,7})|#[xX]([\da-fA-F]{1,6})|([a-zA-Z]{2,6}));/g;
  const ENTITY_TEXT = {
    amp: "&", lt: "<", gt: ">", quot: '"', apos: "'", nbsp: "\u00a0", copy: "©", reg: "®", trade: "™",
    mdash: "—", ndash: "–", hellip: "…", rarr: "→", larr: "←", uarr: "↑", darr: "↓", harr: "↔",
    times: "×", middot: "·", bull: "•", laquo: "«", raquo: "»", lsquo: "‘", rsquo: "’", ldquo: "“",
    rdquo: "”", deg: "°", plusmn: "±", para: "¶", sect: "§", euro: "€", ne: "≠", le: "≤", ge: "≥",
  };

  // Unknown names and invisible characters (controls, direction overrides) stay as written.
  const decodeEntities = (text) =>
    text.replace(ENTITY, (all, decimal, hex, name) => {
      if (name) return ENTITY_TEXT[name] ?? all;
      const code = decimal ? Number.parseInt(decimal, 10) : Number.parseInt(hex, 16);
      const char = code <= 0x10ffff ? String.fromCodePoint(code) : "";
      return !char || /\p{C}/u.test(char) ? all : char;
    });

  function escapeHtml(value) {
    return String(value ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#39;");
  }

  function slugify(text) {
    return String(text || "")
      .trim()
      .toLowerCase()
      .replace(/[^\p{L}\p{N}\s_-]/gu, "")
      .replace(/\s/g, "-");
  }

  // An absolute http(s) URL, or "" for anything that must not become a link. Relative URLs
  // need the page's own web URL: without it they would resolve to Citadel's origin.
  function sanitizeHref(rawUrl, baseUrl) {
    const trimmed = String(rawUrl || "").trim();
    if (!trimmed) return "";
    // `//host` and `/\host` are protocol-relative: they leave this origin.
    if (!baseUrl && (trimmed.startsWith("//") || trimmed.startsWith("/\\"))) return "";
    try {
      const parsed = baseUrl ? new URL(trimmed, baseUrl) : new URL(trimmed);
      return parsed.protocol === "https:" || parsed.protocol === "http:" ? parsed.toString() : "";
    } catch {
      return "";
    }
  }

  function renderInline(raw, ctx) {
    // Page text may itself contain NUL bytes (possible at level none): neutralize them first,
    // so it can never forge a `\u0000TOK<n>\u0000` placeholder and pick rendered HTML.
    const text = String(raw || "").replace(/\u0000/g, "\uFFFD");
    const tokens = [];
    const stash = (html, source) => {
      const key = `\u0000TOK${tokens.length}\u0000`;
      tokens.push({ html, source });
      return key;
    };
    // A token only refers to earlier tokens, so both expansions end.
    const expand = (value, field) =>
      value.replace(/\u0000TOK(\d+)\u0000/g, (_, idx) => {
        const token = tokens[Number(idx)];
        return token ? expand(token[field], field) : "";
      });

    const emphasis = (value) => {
      const em = /(?<![*\w])\*(?![*\s])([^*\n]+?)(?<!\s)\*(?![*\w])/g;
      return escapeHtml(value)
        .replace(em, "<em>$1</em>")
        .replace(/\*\*(?!\s)([^*]+)\*\*/g, "<strong>$1</strong>")
        .replace(/(?<!\w)__(?!\s)([^_]+)__(?!\w)/g, "<strong>$1</strong>")
        .replace(em, "<em>$1</em>")
        .replace(/(?<![\w_])_(?![_\s])([^_\n]+?)(?<!\s)_(?![\w_])/g, "<em>$1</em>")
        .replace(/~~([^~\n]+)~~/g, "<del>$1</del>");
    };

    const link = (label, url, source) => {
      const target = expand(url, "source");
      if (target.startsWith("#")) {
        let fragment = target.slice(1);
        try {
          fragment = decodeURIComponent(fragment);
        } catch {
          // Keep a fragment that is not valid percent-encoding as it is.
        }
        return stash(
          `<a href="#browser" data-md-anchor="${escapeHtml(slugify(fragment))}">${label}</a>`,
          source
        );
      }
      const href = sanitizeHref(target, ctx.baseUrl);
      if (!href) {
        // A path inside a local Source: a link when that Page is stored, plain text when not.
        const inVault = ctx.resolveLink(target);
        return stash(
          inVault
            ? `<a href="${escapeHtml(inVault)}">${label}</a>`
            : `<span title="${escapeHtml(target)}">${label}</span>`,
          source
        );
      }
      return stash(
        `<a target="_blank" rel="noopener noreferrer" href="${escapeHtml(href)}">${label}</a>`,
        source
      );
    };

    // An image inside a link shows as its text: a link cannot hold a link.
    const labelHtml = (label) =>
      expand(emphasis(label), "html").replace(/<\/?(?:a|span)\b[^>]*>/g, "");

    const DEST = String.raw`\(\s{0,20}<?([^()\s<>]*(?:\([^()\s]*\)[^()\s<>]*)*)>?(?:\s{1,20}(?:"[^"\n]*"|'[^'\n]*'))?\s{0,20}\)`;
    const working = text
      .replace(/(?<!`)(`{1,3})(?!`)([^`\n]+)\1(?!`)/g, (all, _ticks, code) =>
        stash(`<code>${escapeHtml(code.trim() || code)}</code>`, all)
      )
      .replace(HTML_TAG, (all, closing, name, attributes) => {
        const tag = name.toLowerCase();
        if (tag === "br") return stash("<br>", all);
        if (tag === "img") {
          const alt = (attributes || "").match(/\salt\s*=\s*(?:"([^"]*)"|'([^']*)')/i);
          return stash(escapeHtml(alt ? decodeEntities(expand(alt[1] ?? alt[2], "source")) : ""), all);
        }
        if (!closing) return stash("", all);
        if (/^(?:tr|li|p|div|d[dt]|summary|h\d)$/.test(tag)) return stash("<br>", all);
        return stash(/^t[dh]$/.test(tag) ? " " : "", all);
      })
      .replace(ENTITY, (all) => stash(escapeHtml(decodeEntities(all)), decodeEntities(all)))
      .replace(/\\([!-/:-@[-`{-~])/g, (_, char) => stash(escapeHtml(char), char))
      .replace(new RegExp(String.raw`!\[([^\[\]\n]*)\]${DEST}`, "g"), (all, alt, url) => {
        const name = expand(alt, "source").trim();
        return link(escapeHtml(name ? `Image: ${name}` : "Image"), url, all);
      })
      .replace(new RegExp(String.raw`\[([^\[\]\n]+)\]${DEST}`, "g"), (all, label, url) =>
        link(labelHtml(label), url, all)
      )
      .replace(/\[([^\[\]\n]+)\](?:\[([^\[\]\n]*)\])?/g, (all, label, name) => {
        const url = ctx.refs.get(expand(name || label, "source").trim().toLowerCase());
        if (url === undefined || ctx.budget.referenceChars < url.length) return all;
        ctx.budget.referenceChars -= url.length;
        return link(labelHtml(label), url, all);
      })
      .replace(/<(https?:\/\/[^\s<>]+)>/g, (all, url) => link(escapeHtml(url), url, all))
      .replace(/(?<![\w/])https?:\/\/[^\s<>"'`\u0000]*[^\s<>"'`\u0000.,;:!?)\]*_]/g, (url) =>
        link(escapeHtml(url), url, url)
      );

    return expand(emphasis(working), "html");
  }

  function splitRow(line) {
    const cells = [];
    let cell = "";
    const body = line.trim().replace(/^\|/, "");
    for (let i = 0; i < body.length; i += 1) {
      if (body[i] === "\\" && body[i + 1] === "|") {
        cell += "|";
        i += 1;
      } else if (body[i] === "|") {
        cells.push(cell.trim());
        cell = "";
      } else {
        cell += body[i];
      }
    }
    if (cell.trim()) cells.push(cell.trim());
    return cells;
  }

  function isTableStart(lines, i) {
    return (
      lines[i].includes("|") &&
      i + 1 < lines.length &&
      lines[i + 1].includes("-") &&
      TABLE_RULE.test(lines[i + 1].trim()) &&
      splitRow(lines[i]).length === splitRow(lines[i + 1]).length
    );
  }

  function renderTable(rows, ctx) {
    const head = splitRow(rows[0]);
    const align = splitRow(rows[1]).map((rule) => {
      if (/^:-+:$/.test(rule)) return ' class="md-center"';
      return /-:$/.test(rule) ? ' class="md-right"' : "";
    });
    const label = head.map((h) => h.replace(/[`*\\]/g, "")).filter(Boolean).join(", ");
    const headHtml = head
      .map((cell, c) => `<th scope="col"${align[c]}>${renderInline(cell, ctx)}</th>`)
      .join("");
    const shown = Math.min(rows.length, 2 + Math.floor(ctx.budget.cells / head.length));
    ctx.budget.cells -= (shown - 2) * head.length;
    const bodyHtml = rows
      .slice(2, shown)
      .map((row) => {
        const cells = splitRow(row);
        return `<tr>${head.map((_, c) => `<td${align[c]}>${renderInline(cells[c] || "", ctx)}</td>`).join("")}</tr>`;
      })
      .join("");
    const rest = rows.length - shown;
    const restHtml =
      rest > 0
        ? `<p>${rest.toLocaleString()} more rows as text:</p>${renderCode("", rows.slice(shown).join("\n"))}`
        : "";
    return `<div class="md-table-wrap" tabindex="0" role="region" aria-label="Table: ${escapeHtml(label)}"><table><thead><tr>${headHtml}</tr></thead><tbody>${bodyHtml}</tbody></table></div>${restHtml}`;
  }

  function renderCode(lang, code) {
    return `<div class="md-code-wrap"><div class="md-code-header"><span>${escapeHtml(lang || "code")}</span><button type="button" class="btn btn-ghost btn-xs" data-copy-code="1">Copy</button></div><pre class="md-code-pre" tabindex="0"><code>${escapeHtml(code)}</code></pre></div>`;
  }

  // The page title is the h2 above the text, so a Markdown h1 is an h3 that looks like an h1.
  function renderHeading(level, raw, ctx) {
    let text = raw.trim();
    let marks = 0;
    while (text[text.length - marks - 1] === "#") marks += 1;
    if (marks && /\s/.test(text[text.length - marks - 1] ?? "")) text = text.slice(0, -marks).trimEnd();
    const html = renderInline(text, ctx);
    const slug = slugify(html.replace(/<[^>]*>/g, "").replace(/&[a-z#0-9]+;/g, ""));
    const tag = `h${Math.min(6, level + 2)}`;
    return `<${tag} class="md-h${level}" data-level="${level}" data-md-slug="${escapeHtml(slug)}">${html}</${tag}>`;
  }

  const indentOf = (line) => line.length - line.trimStart().length;

  // One list starting at `start`: items keep every line indented under their marker, and
  // render as blocks of their own, which is what nests lists and holds code blocks.
  function takeList(lines, start, ctx, depth) {
    const first = lines[start].match(ITEM);
    const base = first[1].length;
    const ordered = /\d/.test(first[2]);
    const items = [];
    let content = 0;
    let i = start;
    let afterBlank = false;

    for (; i < lines.length; i += 1) {
      const line = lines[i];
      if (!line.trim()) {
        if (!items.length) break;
        items[items.length - 1].push("");
        afterBlank = true;
        continue;
      }
      const indent = indentOf(line);
      const item = line.match(ITEM);
      if (item && indent < base + 2 && !RULE.test(line)) {
        if (indent < base - 1 || /\d/.test(item[2]) !== ordered) break;
        content = indent + item[2].length + Math.min(item[3].length, 4);
        items.push([item[4]]);
      } else if (indent > base) {
        items[items.length - 1].push(line.slice(Math.min(indent, content)));
      } else if (afterBlank || startsBlock(lines, i)) {
        break;
      } else {
        items[items.length - 1].push(line);
      }
      afterBlank = false;
    }

    const body = items
      .map((itemLines) => {
        while (itemLines.length > 1 && !itemLines[itemLines.length - 1]) itemLines.pop();
        const task = itemLines[0].match(/^\[([ xX])\]\s+(.*)$/);
        if (task) itemLines[0] = task[2];
        let html = renderBlocks(itemLines, ctx, depth + 1);
        // One paragraph, or one followed by a nested list, needs no paragraph spacing.
        if ((html.match(/<p>/g) || []).length === 1) html = html.replace(/^<p>(.*?)<\/p>/s, "$1");
        if (!task) return `<li>${html}</li>`;
        const done = task[1] !== " ";
        return `<li class="md-task"><span role="img" aria-label="${done ? "Done" : "Open"}">${done ? "☑" : "☐"}</span> ${html}</li>`;
      })
      .join("");
    const number = ordered ? Number.parseInt(first[2], 10) : 1;
    const open = ordered ? `<ol${number === 1 ? "" : ` start="${number}"`}>` : "<ul>";
    return { html: `${open}${body}</${ordered ? "ol" : "ul"}>`, next: i };
  }

  // Inside a paragraph, "2024. A good year" is a wrapped sentence: only "1." starts a list.
  function startsList(line, inParagraph) {
    const item = line.match(ITEM);
    return Boolean(item) && !(inParagraph && /\d/.test(item[2]) && Number.parseInt(item[2], 10) !== 1);
  }

  function startsBlock(lines, i) {
    const line = lines[i];
    return (
      FENCE.test(line) ||
      HEADING.test(line) ||
      RULE.test(line) ||
      QUOTE.test(line) ||
      startsList(line, true) ||
      isTableStart(lines, i)
    );
  }

  function renderBlocks(lines, ctx, depth) {
    if (depth > MAX_DEPTH) return `<p>${escapeHtml(lines.join(" ").trim())}</p>`;
    const out = [];
    let para = [];
    const flush = () => {
      if (para.length) {
        const text = para.map((l) => {
          const line = l.trim();
          if (line.endsWith("\\")) return `${line.slice(0, -1)}\n`;
          return l.endsWith("  ") ? `${line}\n` : line;
        });
        const joined = text.join(" ").trim();
        const html = renderInline(joined, ctx)
          .replace(/\n/g, "<br>")
          .replace(/ {2,}/g, " ")
          .replace(/ ?<br> ?(?:<br> ?)*/g, "<br>")
          .replace(/^<br>|<br>$/g, "")
          .trim();
        if (html) out.push(`<p>${html}</p>`);
      }
      para = [];
    };

    let i = 0;
    while (i < lines.length) {
      const line = lines[i];
      if (!line.trim()) {
        flush();
        i += 1;
        continue;
      }

      const fence = line.match(FENCE);
      if (fence) {
        flush();
        const [, pad, mark, info] = fence;
        const code = [];
        i += 1;
        for (; i < lines.length; i += 1) {
          const close = lines[i].trim();
          if (close.length >= mark.length && close === mark[0].repeat(close.length)) break;
          code.push(lines[i].slice(Math.min(pad.length, indentOf(lines[i]))));
        }
        i += 1;
        out.push(renderCode(info.trim().split(/\s+/)[0], code.join("\n")));
        continue;
      }

      const setext = para.length === 1 && line.match(/^\s{0,3}(=+|-{2,})\s*$/);
      if (setext) {
        const text = para[0];
        para = [];
        out.push(renderHeading(setext[1][0] === "=" ? 1 : 2, text, ctx));
        i += 1;
        continue;
      }

      const heading = line.match(HEADING);
      if (heading) {
        flush();
        out.push(renderHeading(heading[1].length, heading[2], ctx));
        i += 1;
        continue;
      }

      if (RULE.test(line)) {
        flush();
        out.push("<hr>");
        i += 1;
        continue;
      }

      if (QUOTE.test(line)) {
        flush();
        const inner = [];
        for (; i < lines.length && QUOTE.test(lines[i]); i += 1) inner.push(lines[i].match(QUOTE)[1]);
        out.push(`<blockquote>${renderBlocks(inner, ctx, depth + 1)}</blockquote>`);
        continue;
      }

      if (isTableStart(lines, i)) {
        flush();
        const start = i;
        i += 2;
        while (i < lines.length && lines[i].trim() && lines[i].includes("|")) i += 1;
        out.push(renderTable(lines.slice(start, i), ctx));
        continue;
      }

      if (startsList(line, para.length > 0)) {
        flush();
        const list = takeList(lines, i, ctx, depth);
        out.push(list.html);
        i = list.next;
        continue;
      }

      if (!para.length && indentOf(line) >= 4) {
        const code = [];
        for (; i < lines.length && (!lines[i].trim() || indentOf(lines[i]) >= 4); i += 1) code.push(lines[i].slice(4));
        out.push(renderCode("", code.join("\n").trimEnd()));
        continue;
      }

      para.push(line);
      i += 1;
    }
    flush();
    return out.join("");
  }

  // A leading tab counts as four spaces for nesting; tabs inside fenced code stay tabs.
  function expandIndent(lines) {
    let open = "";
    return lines.map((line) => {
      const mark = line.match(FENCE)?.[2] || "";
      if (open) {
        const close = line.trim();
        if (close.length >= open.length && close === open[0].repeat(close.length)) open = "";
        else return line;
      } else if (mark) {
        open = mark;
      }
      return line.replace(/^[ \t]+/, (pad) => pad.replace(/\t/g, "    "));
    });
  }

  // `[name]: url` lines name a target for `[text][name]`; they are not text themselves.
  function takeReferences(lines) {
    const refs = new Map();
    let open = "";
    const kept = lines.filter((line) => {
      const mark = line.match(FENCE)?.[2] || "";
      if (open) {
        const close = line.trim();
        if (close.length >= open.length && close === open[0].repeat(close.length)) open = "";
        return true;
      }
      if (mark) {
        open = mark;
        return true;
      }
      const ref = line.match(/^ {0,3}\[([^\[\]^][^\[\]]*)\]:\s*<?([^\s<>]+)>?(?:\s+(?:"[^"]*"|'[^']*'|\([^()]*\)))?\s*$/);
      if (!ref || ref[2].length > MAX_REFERENCE_URL) return true;
      const name = ref[1].trim().toLowerCase();
      if (!refs.has(name)) refs.set(name, ref[2]);
      return false;
    });
    return { refs, kept };
  }

  // `baseUrl` is the web page's own URL; leave it out for a local file. `resolveLink` turns a
  // link without a web address into an in-app link, or "" when it leads nowhere. Pass one
  // `budget` to every section of a Page.
  function render(md, { baseUrl = "", resolveLink = () => "", context = "", budget = newBudget() } = {}) {
    const normalized = String(md || "").replace(/\r\n?/g, "\n");
    if (!normalized.trim()) return '<div class="empty-state">This section has no text.</div>';
    const { refs, kept } = takeReferences(expandIndent(normalized.split("\n")));
    // A section may use a reference another section of its page defines.
    if (context) takeReferences(context.split("\n")).refs.forEach((url, name) => refs.has(name) || refs.set(name, url));
    return `<div class="md-prose">${renderBlocks(kept, { baseUrl, resolveLink, refs, budget }, 0)}</div>`;
  }

  globalThis.CitadelMarkdown = { render, newBudget, escapeHtml, slugify };
})();
