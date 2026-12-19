/*
 * spool read-only web UI — safe document preview renderer.
 *
 * Classic script (no build step, no dependencies, no module imports).
 * Exposes window.SpoolPreview = { render, source, dispose }.
 *
 * Security & CSP invariants:
 * - Builds all DOM nodes via document.createElement / document.createTextNode /
 *   textContent. Never parses HTML strings, never uses dynamic code execution,
 *   and never sets inline CSS or event attributes.
 * - Links only allow http:, https:, mailto:, or relative/fragment targets;
 *   all other schemes render as plain text.
 * - Markdown images are never fetched; they render as safe link-ish placeholders.
 *
 * CSS contract (all classes emitted by this module):
 *
 * Root containers (render):
 *   .pv                 Base class on every render() root <div>
 *   .pv-markdown        Root modifier for markdown documents
 *   .pv-json            Root modifier for parsed JSON documents
 *   .pv-image           Root modifier for image documents, and on the <img> element
 *   .pv-text            Root modifier for plain text documents, and on the <pre> element
 *   .pv-binary          Root modifier for binary documents
 *
 * Notices:
 *   .pv-note            Informational notice (truncation, binary size, node/line cap)
 *   .pv-note-error      Modifier on .pv-note for parse errors (e.g. invalid JSON)
 *
 * Markdown frontmatter:
 *   .pv-fm              <table> for parsed YAML frontmatter
 *   .pv-fm-row          <tr> in frontmatter table
 *   .pv-fm-key          <th> key cell
 *   .pv-fm-val          <td> value cell
 *   .pv-fm-pre          <pre> for nested/list frontmatter values
 *   .pv-fm-raw          <pre> fallback when frontmatter cannot be parsed simply
 *
 * Markdown body:
 *   .pv-md-body         <div> wrapping rendered markdown body
 *   .pv-h1 .. .pv-h6    ATX headings <h1> .. <h6>
 *   .pv-p               Paragraph <p>
 *   .pv-code            Fenced or indented code block <pre>
 *   .pv-lang-<lang>     Sanitized language class on <code> inside fenced blocks ([a-z0-9-])
 *   .pv-inline-code     Inline <code>
 *   .pv-quote           <blockquote>
 *   .pv-list            <ul> or <ol>
 *   .pv-list-item       <li> inside a list
 *   .pv-task-item       Modifier on <li> for task list items
 *   .pv-task-check      Disabled <input type="checkbox"> for task list items
 *   .pv-hr              <hr> thematic break
 *   .pv-table-wrap      <div> scroll container around GFM tables
 *   .pv-table           GFM <table>
 *   .pv-align-left      Left-aligned table cell
 *   .pv-align-center    Center-aligned table cell
 *   .pv-align-right     Right-aligned table cell
 *   .pv-link            Safe <a> link
 *   .pv-link-blocked    <span> for links with disallowed schemes
 *   .pv-md-image        <a> or <span> placeholder for markdown images
 *
 * JSON tree:
 *   .pv-json-tree       <div> root of the JSON tree
 *   .pv-json-node       <details> collapsible container for object/array
 *   .pv-json-summary    <summary> header for collapsible container
 *   .pv-json-children   <div> holding entries inside <details>
 *   .pv-json-entry      <div> for one key/value or array item row
 *   .pv-json-key        <span> for object key or array index
 *   .pv-json-sep        <span> for ": " separator
 *   .pv-json-meta       <span> for collapsed preview ("{…} 5 keys", "[…] 3 items")
 *   .pv-json-string     <span> for JSON string values
 *   .pv-json-number     <span> for JSON number values
 *   .pv-json-bool       <span> for JSON boolean values
 *   .pv-json-null       <span> for JSON null values
 *   .pv-json-empty      <span> for empty "{}" or "[]" containers
 *
 * Source & hex dump:
 *   .pv-source          Root <div> returned by source()
 *   .pv-lines           <ol> line-numbered source container
 *   .pv-line            <li> single source line
 *   .pv-empty           Modifier on .pv-line when the line is empty
 *   .pv-hex             <pre> hex dump for binary content
 */
(function () {
  "use strict";

  const HEX_DUMP_LIMIT = 4096;
  const SOURCE_LINE_LIMIT = 20000;
  const JSON_NODE_LIMIT = 5000;
  const MAX_PARSE_DEPTH = 16;
  const JSON_MAX_DEPTH = 64;
  const TABLE_ROW_LIMIT = 2000;
  // Inline Markdown scanning is bounded per paragraph: past this many scanned
  // characters per input character the paragraph falls back to plain text,
  // so unclosed delimiters cannot make rendering quadratic.
  const INLINE_SCAN_FACTOR = 50;
  const INLINE_SCAN_BASE = 10000;

  const IMAGE_MIME = {
    ".png": "image/png",
    ".jpg": "image/jpeg",
    ".jpeg": "image/jpeg",
    ".gif": "image/gif",
    ".webp": "image/webp",
    ".bmp": "image/bmp",
    ".ico": "image/x-icon",
    ".avif": "image/avif",
  };

  // Track object URLs allocated per rendered root node so dispose() can revoke them.
  const objectUrlsByNode = new WeakMap();

  function trackObjectUrl(root, url) {
    let list = objectUrlsByNode.get(root);
    if (!list) {
      list = [];
      objectUrlsByNode.set(root, list);
    }
    list.push(url);
  }

  function dispose(node) {
    if (!node || typeof node !== "object") return;
    const list = objectUrlsByNode.get(node);
    if (!list) return;
    for (let i = 0; i < list.length; i++) {
      try {
        URL.revokeObjectURL(list[i]);
      } catch (_) {
        // Ignore revoke errors on already-revoked or invalid URLs.
      }
    }
    objectUrlsByNode.delete(node);
  }

  // ---------- Helpers ----------

  function normalizeBytes(bytes) {
    if (bytes instanceof Uint8Array) return bytes;
    if (bytes instanceof ArrayBuffer) return new Uint8Array(bytes);
    if (ArrayBuffer.isView(bytes)) {
      return new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength);
    }
    return new Uint8Array(0);
  }

  function getExtension(key) {
    if (typeof key !== "string") return "";
    const slash = key.lastIndexOf("/");
    const base = slash >= 0 ? key.slice(slash + 1) : key;
    const dot = base.lastIndexOf(".");
    if (dot <= 0) return "";
    return base.slice(dot).toLowerCase();
  }

  function decodeUtf8(bytes, fatal) {
    const decoder = new TextDecoder("utf-8", { fatal: Boolean(fatal) });
    return decoder.decode(bytes);
  }

  function tryDecodeUtf8(bytes, truncated) {
    try {
      return { ok: true, text: decodeUtf8(bytes, !truncated) };
    } catch (_) {
      return { ok: false, text: "" };
    }
  }

  function normalizeNewlines(text) {
    return text.replace(/\r\n?/g, "\n");
  }

  function makeEl(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined) node.textContent = text;
    return node;
  }

  function makeNote(message, isError) {
    return makeEl("div", isError ? "pv-note pv-note-error" : "pv-note", message);
  }

  function formatHexDump(bytes, limit) {
    const len = Math.min(bytes.length, limit);
    const lines = [];
    for (let off = 0; off < len; off += 16) {
      const addr = off.toString(16).padStart(8, "0");
      let hexLeft = "";
      let hexRight = "";
      let ascii = "";
      for (let i = 0; i < 16; i++) {
        if (off + i < len) {
          const b = bytes[off + i];
          const h = b.toString(16).padStart(2, "0");
          if (i < 8) hexLeft += (i ? " " : "") + h;
          else hexRight += (i > 8 ? " " : "") + h;
          ascii += b >= 0x20 && b <= 0x7e ? String.fromCharCode(b) : ".";
        } else {
          if (i < 8) hexLeft += (i ? " " : "") + "  ";
          else hexRight += (i > 8 ? " " : "") + "  ";
          ascii += " ";
        }
      }
      lines.push(addr + "  " + hexLeft + "  " + hexRight + "  |" + ascii + "|");
    }
    return lines.join("\n");
  }

  // ---------- Safe Link Classification ----------

  /**
   * Classifies a raw href string.
   * Allowed: http:, https:, mailto:, or relative/fragment (no scheme).
   * Everything else (javascript:, data:, vbscript:, etc.) is blocked.
   * Returns { safe: boolean, href: string, external: boolean }.
   */
  function classifyHref(rawHref) {
    if (typeof rawHref !== "string") {
      return { safe: false, href: "", external: false };
    }
    const trimmed = rawHref.trim();
    if (!trimmed) {
      return { safe: false, href: "", external: false };
    }

    // Strip all ASCII control characters and whitespace to inspect scheme safely.
    const stripped = trimmed.replace(/[\u0000-\u001f\u007f\s]+/g, "");
    if (!stripped) {
      return { safe: false, href: "", external: false };
    }

    // Check if there is a colon before any path/query/fragment delimiter.
    const schemeCheck = stripped.match(/^([^/?#]*):/);
    if (schemeCheck) {
      const scheme = schemeCheck[1].toLowerCase();
      if (scheme === "http" || scheme === "https" || scheme === "mailto") {
        // Reject embedded control characters in the actual href.
        if (/[\u0000-\u001f\u007f]/.test(trimmed)) {
          return { safe: false, href: "", external: false };
        }
        return { safe: true, href: trimmed, external: true };
      }
      return { safe: false, href: "", external: false };
    }

    // No scheme: relative URL or fragment. Reject control characters.
    if (/[\u0000-\u001f\u007f]/.test(trimmed)) {
      return { safe: false, href: "", external: false };
    }
    const isProtocolRelative = stripped.startsWith("//");
    return { safe: true, href: trimmed, external: isProtocolRelative };
  }

  function createSafeLink(rawHref, className) {
    const info = classifyHref(rawHref);
    if (!info.safe) return null;
    const a = makeEl("a", className || "pv-link");
    a.setAttribute("href", info.href);
    if (info.external) {
      a.setAttribute("rel", "noopener noreferrer");
      a.setAttribute("target", "_blank");
    }
    return a;
  }

  // ---------- Markdown Renderer ----------

  const ASCII_PUNCT = new Set(
    "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~".split("")
  );

  function stripQuotes(val) {
    if (val.length >= 2) {
      const first = val[0];
      const last = val[val.length - 1];
      if ((first === '"' && last === '"') || (first === "'" && last === "'")) {
        return val.slice(1, -1);
      }
    }
    return val;
  }

  function splitFrontmatter(text) {
    if (!text.startsWith("---\n")) {
      return { frontmatter: null, body: text };
    }
    const lines = text.split("\n");
    let closeIdx = -1;
    for (let i = 1; i < lines.length; i++) {
      if (/^---[ \t]*$/.test(lines[i])) {
        closeIdx = i;
        break;
      }
    }
    if (closeIdx < 0) {
      return { frontmatter: null, body: text };
    }
    return {
      frontmatter: lines.slice(1, closeIdx).join("\n"),
      body: lines.slice(closeIdx + 1).join("\n"),
    };
  }

  function renderFrontmatter(raw) {
    const lines = raw.split("\n");
    const entries = [];
    let malformed = false;

    for (let i = 0; i < lines.length; i++) {
      const line = lines[i];
      if (/^[ \t]*$/.test(line)) {
        if (entries.length > 0 && entries[entries.length - 1].blockLines.length > 0) {
          entries[entries.length - 1].blockLines.push("");
        }
        continue;
      }
      if (/^[ \t]*#/.test(line)) {
        if (entries.length > 0 && entries[entries.length - 1].blockLines.length > 0) {
          entries[entries.length - 1].blockLines.push(line);
        }
        continue;
      }
      if (/^([ \t]+|-[ \t]|-$)/.test(line)) {
        if (entries.length === 0) {
          malformed = true;
          break;
        }
        entries[entries.length - 1].blockLines.push(line);
        continue;
      }
      const m = line.match(/^([A-Za-z0-9_.-]+)[ \t]*:[ \t]*(.*)$/);
      if (!m) {
        malformed = true;
        break;
      }
      entries.push({
        key: m[1],
        value: stripQuotes(m[2].trim()),
        blockLines: [],
      });
    }

    if (malformed || (entries.length === 0 && raw.trim().length > 0)) {
      return makeEl("pre", "pv-fm-raw", raw);
    }

    if (entries.length === 0) {
      return null;
    }

    const table = makeEl("table", "pv-fm");
    const tbody = document.createElement("tbody");
    for (let i = 0; i < entries.length; i++) {
      const entry = entries[i];
      const tr = makeEl("tr", "pv-fm-row");
      const th = makeEl("th", "pv-fm-key", entry.key);
      const td = makeEl("td", "pv-fm-val");
      if (entry.blockLines.length > 0) {
        const block = entry.blockLines.slice();
        while (block.length > 0 && block[block.length - 1] === "") {
          block.pop();
        }
        if (entry.value) {
          block.unshift(entry.value);
        }
        td.appendChild(makeEl("pre", "pv-fm-pre", block.join("\n")));
      } else {
        td.textContent = entry.value;
      }
      tr.appendChild(th);
      tr.appendChild(td);
      tbody.appendChild(tr);
    }
    table.appendChild(tbody);
    return table;
  }

  let inlineBudget = Infinity;
  const BUDGET_EXCEEDED = { budgetExceeded: true };

  function spend(n) {
    inlineBudget -= n;
    if (inlineBudget < 0) throw BUDGET_EXCEEDED;
  }

  function findClosingBracket(str, start) {
    try {
      return findClosingBracketScan(str, start);
    } finally {
      spend(1);
    }
  }

  function findClosingBracketScan(str, start) {
    let depth = 1;
    let i = start;
    while (i < str.length) {
      const ch = str[i];
      if (ch === "\\" && i + 1 < str.length) {
        i += 2;
        continue;
      }
      if (ch === "`") {
        let ticks = 1;
        while (i + ticks < str.length && str[i + ticks] === "`") ticks++;
        const close = str.indexOf("`".repeat(ticks), i + ticks);
        if (close >= 0) {
          i = close + ticks;
          continue;
        }
      }
      if (ch === "[") depth++;
      else if (ch === "]") {
        depth--;
        if (depth === 0) {
          spend(i - start);
          return i;
        }
      }
      i++;
    }
    spend(i - start);
    return -1;
  }

  function parseLinkDestination(str, openParenIdx) {
    // Expects str[openParenIdx] === "("
    let i = openParenIdx + 1;
    let depth = 1;
    while (i < str.length && depth > 0) {
      const ch = str[i];
      if (ch === "\\" && i + 1 < str.length) {
        i += 2;
        continue;
      }
      if (ch === "(") depth++;
      else if (ch === ")") {
        depth--;
        if (depth === 0) break;
      }
      i++;
    }
    spend(i - openParenIdx);
    if (depth !== 0) return null;

    const raw = str.slice(openParenIdx + 1, i).trim();
    let href = raw;
    if (raw.startsWith("<")) {
      const gt = raw.indexOf(">");
      if (gt > 0) {
        href = raw.slice(1, gt);
      }
    } else {
      // Strip optional title after whitespace (e.g. `https://example.com "title"`),
      // while preserving leading whitespace/scheme anomalies if there is no title.
      const titleMatch = raw.match(/^(\S+)\s+("[^"]*"|'[^']*'|\([^)]*\))$/);
      if (titleMatch) {
        href = titleMatch[1];
      }
    }
    return { href: href, endIdx: i + 1 };
  }

  function isWordChar(ch) {
    return Boolean(ch) && /[A-Za-z0-9]/.test(ch);
  }

  function findInlineDelimiter(str, start, delim, requireWordBoundary) {
    let i = start;
    while (i < str.length) {
      if (str[i] === "\\" && i + 1 < str.length) {
        i += 2;
        continue;
      }
      if (str[i] === "`") {
        let ticks = 1;
        while (i + ticks < str.length && str[i + ticks] === "`") ticks++;
        const close = str.indexOf("`".repeat(ticks), i + ticks);
        if (close >= 0) {
          i = close + ticks;
          continue;
        }
      }
      if (str.startsWith(delim, i)) {
        // For single * or _, avoid matching inside ** or __
        if (delim.length === 1 && str[i + 1] === delim) {
          i += 2;
          continue;
        }
        const prev = i > 0 ? str[i - 1] : "";
        const next = i + delim.length < str.length ? str[i + delim.length] : "";
        if (!/\s/.test(prev) && (!requireWordBoundary || !isWordChar(next))) {
          spend(i - start + 1);
          return i;
        }
      }
      i++;
    }
    spend(i - start + 1);
    return -1;
  }

  function renderMdImage(alt, rawHref) {
    const label = alt ? "\uD83D\uDDBC " + alt : "\uD83D\uDDBC";
    const link = createSafeLink(rawHref, "pv-md-image");
    if (link) {
      link.textContent = label;
      return link;
    }
    return makeEl("span", "pv-md-image", label);
  }

  // Entry point for inline content: depth 0 calls own the scan budget and
  // fall back to plain text when it runs out.
  function appendInline(parent, text, depth) {
    if (!text) return;
    if (depth > 0) {
      appendInlineScan(parent, text, depth);
      return;
    }
    const mark = parent.lastChild;
    inlineBudget = INLINE_SCAN_FACTOR * text.length + INLINE_SCAN_BASE;
    try {
      appendInlineScan(parent, text, 0);
    } catch (err) {
      if (err !== BUDGET_EXCEEDED) throw err;
      while (parent.lastChild && parent.lastChild !== mark) parent.removeChild(parent.lastChild);
      parent.appendChild(document.createTextNode(text));
    } finally {
      inlineBudget = Infinity;
    }
  }

  function appendInlineScan(parent, text, depth) {
    if (!text) return;
    if (depth >= MAX_PARSE_DEPTH) {
      parent.appendChild(document.createTextNode(text));
      return;
    }

    let pos = 0;
    let buf = "";

    function flush() {
      if (buf) {
        parent.appendChild(document.createTextNode(buf));
        buf = "";
      }
    }

    while (pos < text.length) {
      const ch = text[pos];

      // 1. Backslash escape
      if (ch === "\\" && pos + 1 < text.length && ASCII_PUNCT.has(text[pos + 1])) {
        buf += text[pos + 1];
        pos += 2;
        continue;
      }

      // 2. Inline code span
      if (ch === "`") {
        let ticks = 1;
        while (pos + ticks < text.length && text[pos + ticks] === "`") ticks++;
        const fence = "`".repeat(ticks);
        const close = text.indexOf(fence, pos + ticks);
        spend(close >= 0 ? close - pos : text.length - pos);
        if (close >= 0) {
          flush();
          let code = text.slice(pos + ticks, close);
          if (code.length >= 2 && code.startsWith(" ") && code.endsWith(" ") && /[^ ]/.test(code)) {
            code = code.slice(1, -1);
          }
          parent.appendChild(makeEl("code", "pv-inline-code", code));
          pos = close + ticks;
          continue;
        }
        buf += fence;
        pos += ticks;
        continue;
      }

      // 3. Markdown image ![alt](src) — never load, render placeholder
      if (ch === "!" && text[pos + 1] === "[") {
        const closeBracket = findClosingBracket(text, pos + 2);
        if (closeBracket >= 0 && text[closeBracket + 1] === "(") {
          const dest = parseLinkDestination(text, closeBracket + 1);
          if (dest) {
            flush();
            const alt = text.slice(pos + 2, closeBracket);
            parent.appendChild(renderMdImage(alt, dest.href));
            pos = dest.endIdx;
            continue;
          }
        }
      }

      // 4. Markdown link [label](href)
      if (ch === "[") {
        const closeBracket = findClosingBracket(text, pos + 1);
        if (closeBracket >= 0 && text[closeBracket + 1] === "(") {
          const dest = parseLinkDestination(text, closeBracket + 1);
          if (dest) {
            flush();
            const label = text.slice(pos + 1, closeBracket);
            const a = createSafeLink(dest.href, "pv-link");
            if (a) {
              appendInline(a, label, depth + 1);
              parent.appendChild(a);
            } else {
              const span = makeEl("span", "pv-link-blocked");
              appendInline(span, label, depth + 1);
              parent.appendChild(span);
            }
            pos = dest.endIdx;
            continue;
          }
        }
      }

      // 5. Autolink <https://...> / <http://...> / <mailto:...>
      if (ch === "<") {
        const autoMatch = text.slice(pos).match(/^<((?:https?:\/\/|mailto:)[^\s<>]+)>/i);
        if (autoMatch) {
          const url = autoMatch[1];
          const a = createSafeLink(url, "pv-link");
          if (a) {
            flush();
            a.textContent = url.startsWith("mailto:") ? url.slice(7) : url;
            parent.appendChild(a);
            pos += autoMatch[0].length;
            continue;
          }
        }
      }

      // 6. Bare URL http://... or https://...
      if ((ch === "h" || ch === "H") && (pos === 0 || !isWordChar(text[pos - 1]))) {
        const bareMatch = text.slice(pos).match(/^https?:\/\/[^\s<>]+/i);
        if (bareMatch) {
          let url = bareMatch[0];
          // Trim trailing sentence punctuation while keeping balanced parens.
          while (url.length > 0) {
            const last = url[url.length - 1];
            if (/[.,;:!?]/.test(last)) {
              url = url.slice(0, -1);
            } else if (last === ")") {
              const opens = (url.match(/\(/g) || []).length;
              const closes = (url.match(/\)/g) || []).length;
              if (closes > opens) {
                url = url.slice(0, -1);
              } else {
                break;
              }
            } else {
              break;
            }
          }
          const a = createSafeLink(url, "pv-link");
          if (a) {
            flush();
            a.textContent = url;
            parent.appendChild(a);
            pos += url.length;
            continue;
          }
        }
      }

      // 7. Bold **text** or __text__
      if ((ch === "*" && text[pos + 1] === "*") || (ch === "_" && text[pos + 1] === "_")) {
        const delim = ch + ch;
        const needBoundary = ch === "_";
        const prev = pos > 0 ? text[pos - 1] : "";
        const next = text[pos + 2] || "";
        if (next && !/\s/.test(next) && (!needBoundary || !isWordChar(prev))) {
          const close = findInlineDelimiter(text, pos + 2, delim, needBoundary);
          if (close > pos + 2) {
            flush();
            const strong = document.createElement("strong");
            appendInline(strong, text.slice(pos + 2, close), depth + 1);
            parent.appendChild(strong);
            pos = close + 2;
            continue;
          }
        }
      }

      // 8. Strikethrough ~~text~~
      if (ch === "~" && text[pos + 1] === "~") {
        const next = text[pos + 2] || "";
        if (next && !/\s/.test(next)) {
          const close = findInlineDelimiter(text, pos + 2, "~~", false);
          if (close > pos + 2) {
            flush();
            const del = document.createElement("del");
            appendInline(del, text.slice(pos + 2, close), depth + 1);
            parent.appendChild(del);
            pos = close + 2;
            continue;
          }
        }
      }

      // 9. Italic *text* or _text_
      if (ch === "*" || ch === "_") {
        const needBoundary = ch === "_";
        const prev = pos > 0 ? text[pos - 1] : "";
        const next = text[pos + 1] || "";
        if (next && next !== ch && !/\s/.test(next) && (!needBoundary || !isWordChar(prev))) {
          const close = findInlineDelimiter(text, pos + 1, ch, needBoundary);
          if (close > pos + 1) {
            flush();
            const em = document.createElement("em");
            appendInline(em, text.slice(pos + 1, close), depth + 1);
            parent.appendChild(em);
            pos = close + 1;
            continue;
          }
        }
      }

      buf += ch;
      pos++;
    }

    flush();
  }

  function isHorizontalRule(line) {
    return /^[ \t]{0,3}(?:(\*[ \t]*){3,}|(-[ \t]*){3,}|(_[ \t]*){3,})$/.test(line);
  }

  function matchFenceOpen(line) {
    const m = line.match(/^[ \t]{0,3}(`{3,}|~{3,})(.*)$/);
    if (!m) return null;
    const marker = m[1];
    const info = m[2].trim();
    // Backtick fence info string cannot contain backticks.
    if (marker[0] === "`" && info.includes("`")) return null;
    return { char: marker[0], len: marker.length, info: info };
  }

  function isFenceClose(line, char, minLen) {
    const m = line.match(/^[ \t]{0,3}(`{3,}|~{3,})[ \t]*$/);
    return Boolean(m && m[1][0] === char && m[1].length >= minLen);
  }

  function matchHeading(line) {
    const m = line.match(/^[ \t]{0,3}(#{1,6})(?:[ \t]+(.*?))?[ \t]*$/);
    if (!m) return null;
    let content = m[2] || "";
    // Strip optional closing sequence of # preceded by space.
    content = content.replace(/[ \t]+#+[ \t]*$/, "");
    return { level: m[1].length, content: content };
  }

  function measureIndent(prefix) {
    let width = 0;
    for (let i = 0; i < prefix.length; i++) {
      width += prefix[i] === "\t" ? 2 : 1;
    }
    return width;
  }

  function matchListItem(line) {
    if (isHorizontalRule(line)) return null;
    const ul = line.match(/^([ \t]*)([-*+])[ \t]+(.*)$/);
    if (ul) {
      return {
        ordered: false,
        indent: measureIndent(ul[1]),
        start: 1,
        content: ul[3],
      };
    }
    const ol = line.match(/^([ \t]*)(\d+)\.[ \t]+(.*)$/);
    if (ol) {
      return {
        ordered: true,
        indent: measureIndent(ol[1]),
        start: parseInt(ol[2], 10),
        content: ol[3],
      };
    }
    return null;
  }

  function splitTableRow(line) {
    let trimmed = line.trim();
    if (trimmed.startsWith("|")) trimmed = trimmed.slice(1);
    if (trimmed.endsWith("|") && !trimmed.endsWith("\\|")) {
      trimmed = trimmed.slice(0, -1);
    }
    const cells = [];
    let cur = "";
    for (let i = 0; i < trimmed.length; i++) {
      if (trimmed[i] === "\\" && trimmed[i + 1] === "|") {
        cur += "|";
        i++;
      } else if (trimmed[i] === "|") {
        cells.push(cur.trim());
        cur = "";
      } else {
        cur += trimmed[i];
      }
    }
    cells.push(cur.trim());
    return cells;
  }

  function parseTableSeparator(line) {
    if (!line || !line.includes("|")) return null;
    const cells = splitTableRow(line);
    if (cells.length === 0) return null;
    const aligns = [];
    for (let i = 0; i < cells.length; i++) {
      const c = cells[i];
      if (!/^:?-{3,}:?$/.test(c)) return null;
      const left = c.startsWith(":");
      const right = c.endsWith(":");
      if (left && right) aligns.push("pv-align-center");
      else if (right) aligns.push("pv-align-right");
      else if (left) aligns.push("pv-align-left");
      else aligns.push("");
    }
    return aligns;
  }

  function isTableStart(lines, idx) {
    if (idx + 1 >= lines.length) return null;
    const header = lines[idx];
    const sep = lines[idx + 1];
    if (!header.includes("|")) return null;
    const aligns = parseTableSeparator(sep);
    if (!aligns) return null;
    const headerCells = splitTableRow(header);
    if (headerCells.length !== aligns.length) return null;
    return { headerCells: headerCells, aligns: aligns };
  }

  function isBlockStarter(lines, idx) {
    const line = lines[idx];
    if (/^[ \t]*$/.test(line)) return true;
    if (matchFenceOpen(line)) return true;
    if (matchHeading(line)) return true;
    if (isHorizontalRule(line)) return true;
    if (/^[ \t]{0,3}>/.test(line)) return true;
    if (matchListItem(line)) return true;
    if (isTableStart(lines, idx)) return true;
    return false;
  }

  function parseList(lines, startIdx, baseIndent, ordered, depth) {
    const listEl = makeEl(ordered ? "ol" : "ul", "pv-list");
    let i = startIdx;
    let firstItem = true;
    let lastLi = null;

    while (i < lines.length) {
      // Skip blank lines only if another list item at >= baseIndent follows.
      if (/^[ \t]*$/.test(lines[i])) {
        let peek = i + 1;
        while (peek < lines.length && /^[ \t]*$/.test(lines[peek])) peek++;
        const nextItem = peek < lines.length ? matchListItem(lines[peek]) : null;
        if (nextItem && nextItem.indent >= baseIndent) {
          i = peek;
          continue;
        }
        break;
      }

      const item = matchListItem(lines[i]);
      if (item) {
        if (item.indent < baseIndent) break;

        // Nested list (indented 2+ spaces relative to current list)
        if (item.indent >= baseIndent + 2) {
          if (lastLi && depth < MAX_PARSE_DEPTH) {
            const nested = parseList(lines, i, item.indent, item.ordered, depth + 1);
            lastLi.appendChild(nested.node);
            i = nested.nextIdx;
            continue;
          }
          // Fallback if no parent item: treat at current level.
        } else if (item.ordered !== ordered) {
          break;
        }

        if (firstItem && ordered && item.start !== 1) {
          listEl.setAttribute("start", String(item.start));
        }
        firstItem = false;

        const li = makeEl("li", "pv-list-item");
        const taskMatch = item.content.match(/^\[([ xX])\][ \t]+(.*)$/);
        if (taskMatch) {
          li.className = "pv-list-item pv-task-item";
          const cb = makeEl("input", "pv-task-check");
          cb.type = "checkbox";
          cb.disabled = true;
          cb.checked = taskMatch[1] !== " ";
          li.appendChild(cb);
          li.appendChild(document.createTextNode(" "));
          appendInline(li, taskMatch[2], 0);
        } else {
          appendInline(li, item.content, 0);
        }

        listEl.appendChild(li);
        lastLi = li;
        i++;
        continue;
      }

      // Indented continuation line belonging to previous list item
      const leading = lines[i].match(/^([ \t]+)/);
      if (lastLi && leading && measureIndent(leading[1]) >= baseIndent + 2) {
        lastLi.appendChild(document.createTextNode(" "));
        appendInline(lastLi, lines[i].trim(), 0);
        i++;
        continue;
      }

      break;
    }

    return { node: listEl, nextIdx: i };
  }

  function renderBlocks(container, lines, depth) {
    if (depth >= MAX_PARSE_DEPTH) {
      container.appendChild(makeEl("pre", "pv-text", lines.join("\n")));
      return;
    }

    let i = 0;
    while (i < lines.length) {
      const line = lines[i];

      // Blank line
      if (/^[ \t]*$/.test(line)) {
        i++;
        continue;
      }

      // Fenced code block
      const fence = matchFenceOpen(line);
      if (fence) {
        i++;
        const codeLines = [];
        while (i < lines.length && !isFenceClose(lines[i], fence.char, fence.len)) {
          codeLines.push(lines[i]);
          i++;
        }
        if (i < lines.length) i++; // consume closing fence

        const pre = makeEl("pre", "pv-code");
        const langRaw = fence.info.split(/\s+/)[0] || "";
        const lang = langRaw.toLowerCase().replace(/[^a-z0-9-]/g, "");
        const code = makeEl("code", lang ? "pv-lang-" + lang : "", codeLines.join("\n"));
        pre.appendChild(code);
        container.appendChild(pre);
        continue;
      }

      // ATX heading
      const heading = matchHeading(line);
      if (heading) {
        const tag = "h" + heading.level;
        const h = makeEl(tag, "pv-" + tag);
        appendInline(h, heading.content, 0);
        container.appendChild(h);
        i++;
        continue;
      }

      // Horizontal rule
      if (isHorizontalRule(line)) {
        container.appendChild(makeEl("hr", "pv-hr"));
        i++;
        continue;
      }

      // Blockquote
      if (/^[ \t]{0,3}>/.test(line)) {
        const quoteLines = [];
        while (i < lines.length && /^[ \t]{0,3}>/.test(lines[i])) {
          quoteLines.push(lines[i].replace(/^[ \t]{0,3}>[ \t]?/, ""));
          i++;
        }
        const bq = makeEl("blockquote", "pv-quote");
        renderBlocks(bq, quoteLines, depth + 1);
        container.appendChild(bq);
        continue;
      }

      // GFM pipe table
      const tbl = isTableStart(lines, i);
      if (tbl) {
        const wrap = makeEl("div", "pv-table-wrap");
        const table = makeEl("table", "pv-table");
        const thead = document.createElement("thead");
        const htr = document.createElement("tr");
        for (let c = 0; c < tbl.headerCells.length; c++) {
          const th = makeEl("th", tbl.aligns[c] || "");
          appendInline(th, tbl.headerCells[c], 0);
          htr.appendChild(th);
        }
        thead.appendChild(htr);
        table.appendChild(thead);

        const tbody = document.createElement("tbody");
        let rowCount = 0;
        let rowsSkipped = 0;
        i += 2;
        while (i < lines.length && lines[i].includes("|") && !/^[ \t]*$/.test(lines[i])) {
          if (matchHeading(lines[i]) || matchFenceOpen(lines[i]) || isHorizontalRule(lines[i])) {
            break;
          }
          if (rowCount >= TABLE_ROW_LIMIT) {
            rowsSkipped++;
            i++;
            continue;
          }
          rowCount++;
          const cells = splitTableRow(lines[i]);
          const tr = document.createElement("tr");
          for (let c = 0; c < tbl.aligns.length; c++) {
            const td = makeEl("td", tbl.aligns[c] || "");
            appendInline(td, cells[c] !== undefined ? cells[c] : "", 0);
            tr.appendChild(td);
          }
          tbody.appendChild(tr);
          i++;
        }
        table.appendChild(tbody);
        wrap.appendChild(table);
        container.appendChild(wrap);
        if (rowsSkipped) {
          container.appendChild(
            makeNote("\u2026 " + rowsSkipped + " more table rows not shown (limit " + TABLE_ROW_LIMIT + "); see Source."),
          );
        }
        continue;
      }

      // List (unordered or ordered)
      const listStart = matchListItem(line);
      if (listStart) {
        const parsed = parseList(lines, i, listStart.indent, listStart.ordered, depth + 1);
        container.appendChild(parsed.node);
        i = parsed.nextIdx;
        continue;
      }

      // Indented code block (4 spaces or leading tab)
      if (/^(?:    |\t)/.test(line)) {
        const codeLines = [];
        while (i < lines.length && (/^(?:    |\t)/.test(lines[i]) || /^[ \t]*$/.test(lines[i]))) {
          codeLines.push(lines[i].replace(/^(?:    |\t)/, ""));
          i++;
        }
        while (codeLines.length > 0 && codeLines[codeLines.length - 1] === "") {
          codeLines.pop();
        }
        const pre = makeEl("pre", "pv-code");
        pre.appendChild(makeEl("code", "", codeLines.join("\n")));
        container.appendChild(pre);
        continue;
      }

      // Paragraph (merge consecutive non-block lines)
      const paraLines = [];
      while (i < lines.length) {
        if (paraLines.length > 0 && isBlockStarter(lines, i)) break;
        paraLines.push(lines[i]);
        i++;
      }
      const p = makeEl("p", "pv-p");
      for (let j = 0; j < paraLines.length; j++) {
        const rawLine = paraLines[j];
        const hardBreak = /(?:  |\\)$/.test(rawLine);
        const cleaned = hardBreak ? rawLine.replace(/(?:  +|\\)$/, "") : rawLine;
        if (j > 0 && !/(?:  |\\)$/.test(paraLines[j - 1])) {
          p.appendChild(document.createTextNode(" "));
        }
        appendInline(p, cleaned, 0);
        if (hardBreak && j < paraLines.length - 1) {
          p.appendChild(document.createElement("br"));
        }
      }
      container.appendChild(p);
    }
  }

  function renderMarkdown(text, truncated) {
    const root = makeEl("div", "pv pv-markdown");
    const normalized = normalizeNewlines(text);
    const parts = splitFrontmatter(normalized);

    if (parts.frontmatter !== null) {
      const fmNode = renderFrontmatter(parts.frontmatter);
      if (fmNode) root.appendChild(fmNode);
    }

    const bodyDiv = makeEl("div", "pv-md-body");
    renderBlocks(bodyDiv, parts.body.split("\n"), 0);
    root.appendChild(bodyDiv);

    if (truncated) {
      root.appendChild(makeNote("Content truncated for preview."));
    }
    return { node: root, kind: "markdown" };
  }

  // ---------- JSON Renderer ----------

  function renderJsonPrimitive(value) {
    if (value === null) return makeEl("span", "pv-json-null", "null");
    const t = typeof value;
    if (t === "string") return makeEl("span", "pv-json-string", JSON.stringify(value));
    if (t === "number") return makeEl("span", "pv-json-number", String(value));
    if (t === "boolean") return makeEl("span", "pv-json-bool", String(value));
    return makeEl("span", "pv-json-string", String(value));
  }

  function renderJsonValue(value, keyLabel, depth, budget) {
    budget.count++;
    if (budget.count > budget.limit) {
      budget.exceeded = true;
      return null;
    }

    const isArr = Array.isArray(value);
    const isObj = value !== null && typeof value === "object" && !isArr;

    if (!isArr && !isObj) {
      const row = makeEl("div", "pv-json-entry");
      if (keyLabel !== null) {
        row.appendChild(makeEl("span", "pv-json-key", keyLabel));
        row.appendChild(makeEl("span", "pv-json-sep", ": "));
      }
      row.appendChild(renderJsonPrimitive(value));
      return row;
    }

    const keys = isArr ? null : Object.keys(value);
    const count = isArr ? value.length : keys.length;

    if (count === 0) {
      const row = makeEl("div", "pv-json-entry");
      if (keyLabel !== null) {
        row.appendChild(makeEl("span", "pv-json-key", keyLabel));
        row.appendChild(makeEl("span", "pv-json-sep", ": "));
      }
      row.appendChild(makeEl("span", "pv-json-empty", isArr ? "[]" : "{}"));
      return row;
    }

    if (depth >= JSON_MAX_DEPTH) {
      budget.tooDeep = true;
      const row = makeEl("div", "pv-json-entry");
      if (keyLabel !== null) {
        row.appendChild(makeEl("span", "pv-json-key", keyLabel));
        row.appendChild(makeEl("span", "pv-json-sep", ": "));
      }
      row.appendChild(
        makeEl(
          "span",
          "pv-json-meta",
          isArr
            ? "[\u2026] " + count + (count === 1 ? " item" : " items")
            : "{\u2026} " + count + (count === 1 ? " key" : " keys"),
        ),
      );
      return row;
    }

    const details = makeEl("details", "pv-json-node");
    if (depth < 2) {
      details.open = true;
    }

    const summary = makeEl("summary", "pv-json-summary");
    if (keyLabel !== null) {
      summary.appendChild(makeEl("span", "pv-json-key", keyLabel));
      summary.appendChild(makeEl("span", "pv-json-sep", ": "));
    }
    const metaText = isArr
      ? "[\u2026] " + count + (count === 1 ? " item" : " items")
      : "{\u2026} " + count + (count === 1 ? " key" : " keys");
    summary.appendChild(makeEl("span", "pv-json-meta", metaText));
    details.appendChild(summary);

    const children = makeEl("div", "pv-json-children");
    if (isArr) {
      for (let i = 0; i < count; i++) {
        const child = renderJsonValue(value[i], String(i), depth + 1, budget);
        if (!child) break;
        children.appendChild(child);
      }
    } else {
      for (let i = 0; i < count; i++) {
        const k = keys[i];
        const child = renderJsonValue(value[k], k, depth + 1, budget);
        if (!child) break;
        children.appendChild(child);
      }
    }
    details.appendChild(children);
    return details;
  }

  function renderJson(text, truncated) {
    let parsed;
    try {
      parsed = JSON.parse(text);
    } catch (err) {
      const msg = "Invalid JSON (" + (err && err.message ? err.message : "parse error") + ") — showing raw text.";
      return renderText(text, truncated, msg);
    }

    const root = makeEl("div", "pv pv-json");
    const tree = makeEl("div", "pv-json-tree");
    const budget = { count: 0, limit: JSON_NODE_LIMIT, exceeded: false };
    const node = renderJsonValue(parsed, null, 0, budget);
    if (node) tree.appendChild(node);
    root.appendChild(tree);

    if (budget.exceeded) {
      root.appendChild(makeNote("\u2026 JSON tree truncated at " + JSON_NODE_LIMIT + " nodes."));
    }
    if (budget.tooDeep) {
      root.appendChild(makeNote("\u2026 JSON nested deeper than " + JSON_MAX_DEPTH + " levels is collapsed; see Source."));
    }
    if (truncated) {
      root.appendChild(makeNote("Content truncated for preview."));
    }
    return { node: root, kind: "json" };
  }

  // ---------- Image, Text, Binary Renderers ----------

  function renderImage(key, bytes, mime, truncated) {
    const root = makeEl("div", "pv pv-image");
    const blob = new Blob([bytes], { type: mime });
    const url = URL.createObjectURL(blob);
    trackObjectUrl(root, url);

    const img = makeEl("img", "pv-image");
    img.src = url;
    img.alt = typeof key === "string" ? key : "";
    root.appendChild(img);

    if (truncated) {
      root.appendChild(makeNote("Content truncated; image may be incomplete."));
    }
    return { node: root, kind: "image" };
  }

  function renderText(text, truncated, errorNote) {
    const root = makeEl("div", "pv pv-text");
    if (errorNote) {
      root.appendChild(makeNote(errorNote, true));
    }
    root.appendChild(makeEl("pre", "pv-text", text));
    if (truncated) {
      root.appendChild(makeNote("Content truncated for preview."));
    }
    return { node: root, kind: "text" };
  }

  function renderBinary(bytes, truncated) {
    const root = makeEl("div", "pv pv-binary");
    const sizeNote = "Binary content, " + bytes.length + " bytes" +
      (bytes.length > HEX_DUMP_LIMIT ? " (showing first " + HEX_DUMP_LIMIT + " bytes)" : "") +
      (truncated ? " (truncated)" : "");
    root.appendChild(makeNote(sizeNote));
    root.appendChild(makeEl("pre", "pv-hex", formatHexDump(bytes, HEX_DUMP_LIMIT)));
    return { node: root, kind: "binary" };
  }

  // ---------- Public API ----------

  function render(key, rawBytes, options) {
    const opts = options || {};
    const truncated = Boolean(opts.truncated);
    const bytes = normalizeBytes(rawBytes);
    const ext = getExtension(key);

    if (Object.prototype.hasOwnProperty.call(IMAGE_MIME, ext)) {
      return renderImage(key, bytes, IMAGE_MIME[ext], truncated);
    }

    if (ext === ".md" || ext === ".markdown") {
      const decoded = tryDecodeUtf8(bytes, true);
      try {
        return renderMarkdown(decoded.text, truncated);
      } catch (_) {
        return renderText(decoded.text, truncated, "Markdown preview failed — showing raw text.");
      }
    }

    if (ext === ".json") {
      const decoded = tryDecodeUtf8(bytes, truncated);
      if (!decoded.ok) {
        return renderBinary(bytes, truncated);
      }
      try {
        return renderJson(decoded.text, truncated);
      } catch (_) {
        return renderText(decoded.text, truncated, "JSON preview failed — showing raw text.");
      }
    }

    const decoded = tryDecodeUtf8(bytes, truncated);
    if (!decoded.ok) {
      return renderBinary(bytes, truncated);
    }
    return renderText(decoded.text, truncated, null);
  }

  function source(key, rawBytes, options) {
    const opts = options || {};
    const truncated = Boolean(opts.truncated);
    const bytes = normalizeBytes(rawBytes);
    const ext = getExtension(key);
    const root = makeEl("div", "pv-source");

    const isImageExt = Object.prototype.hasOwnProperty.call(IMAGE_MIME, ext);
    const decoded = isImageExt ? { ok: false, text: "" } : tryDecodeUtf8(bytes, truncated);

    if (!decoded.ok) {
      const sizeNote = "Binary content, " + bytes.length + " bytes" +
        (bytes.length > HEX_DUMP_LIMIT ? " (showing first " + HEX_DUMP_LIMIT + " bytes)" : "") +
        (truncated ? " (truncated)" : "");
      root.appendChild(makeNote(sizeNote));
      root.appendChild(makeEl("pre", "pv-hex", formatHexDump(bytes, HEX_DUMP_LIMIT)));
      return root;
    }

    const lines = normalizeNewlines(decoded.text).split("\n");
    const limit = Math.min(lines.length, SOURCE_LINE_LIMIT);
    const ol = makeEl("ol", "pv-lines");
    for (let i = 0; i < limit; i++) {
      const line = lines[i];
      const li = makeEl("li", line === "" ? "pv-line pv-empty" : "pv-line", line);
      ol.appendChild(li);
    }
    root.appendChild(ol);

    if (lines.length > SOURCE_LINE_LIMIT) {
      root.appendChild(
        makeNote(
          "Showing first " + SOURCE_LINE_LIMIT + " of " + lines.length + " lines."
        )
      );
    }
    if (truncated) {
      root.appendChild(makeNote("Content truncated for preview."));
    }
    return root;
  }

  window.SpoolPreview = {
    render: render,
    source: source,
    dispose: dispose,
  };
})();
