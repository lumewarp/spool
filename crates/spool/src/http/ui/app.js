// spool read-only web UI. Uses only GET requests against the REST API.
// Every server-provided string is written with textContent, never as HTML.
// No inline styles or DOM style mutations (CSP style-src 'self').
"use strict";

const TOKEN_KEY = "spool.token";
const VIEW_KEY = "spool.view";
const MAX_EVENTS = 200;
const MAX_DISPLAY_BYTES = 1024 * 1024;
const POLL_WAIT_SECONDS = 30;

const $ = (id) => document.getElementById(id);

const state = {
  token: sessionStorage.getItem(TOKEN_KEY) || "",
  view: sessionStorage.getItem(VIEW_KEY) === "source" ? "source" : "preview",
  selected: null,
  listSeq: 0,
  docSeq: 0,
  watch: null, // { abort: AbortController, prefix: string }
  refreshTimer: null,
  openFolders: new Set(),
  entriesByKey: new Map(),
  fileNodeByKey: new Map(),
  folderNodeByPath: new Map(),
  session: new AbortController(), // aborted on sign-out; cancels in-flight requests
  doc: null, // { key, status, etag, bytes, shown, truncated, previewNode, sourceNode, previewRendered, sourceRendered }
};

class HttpError extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}

async function api(path, { signal } = {}) {
  const token = state.token;
  const resp = await fetch(path, {
    headers: { Authorization: `Bearer ${token}` },
    cache: "no-store",
    // Callers that pass a signal (the event watch) are aborted by signOut via stopWatch.
    signal: signal || state.session.signal,
  });
  if (resp.status === 401) {
    // A late 401 for a token that has since been replaced must not end the new session.
    if (token && token === state.token) signOut("Token rejected by the server.");
    throw new HttpError(401, "unauthorized");
  }
  return resp;
}

function encodeKey(key) {
  return key.split("/").map(encodeURIComponent).join("/");
}

function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (v === undefined || v === null) continue;
    if (k === "class") node.className = v;
    else if (k === "text") node.textContent = v;
    else if (k === "attrs") {
      for (const [ak, av] of Object.entries(v)) {
        if (av !== undefined && av !== null) node.setAttribute(ak, String(av));
      }
    } else {
      node[k] = v;
    }
  }
  for (const c of children) {
    if (c !== undefined && c !== null) node.append(c);
  }
  return node;
}

function fmtTime(iso) {
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? String(iso) : d.toLocaleString();
}

function shortEtag(etag) {
  return etag ? etag.slice(0, 12) : "—";
}

function fmtBytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
  return `${(n / 1024 / 1024).toFixed(1)} MiB`;
}

function scalarText(v) {
  return typeof v === "string" ? v : JSON.stringify(v);
}

// ---------- tree building ----------

function fileIcon(name) {
  const dot = name.lastIndexOf(".");
  const ext = dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
  if (ext === "md" || ext === "markdown") return { label: "MD", cls: "icon-md" };
  if (ext === "json" || ext === "jsonl") return { label: "{}", cls: "icon-json" };
  if (
    ext === "png" ||
    ext === "jpg" ||
    ext === "jpeg" ||
    ext === "gif" ||
    ext === "webp" ||
    ext === "svg" ||
    ext === "avif" ||
    ext === "bmp" ||
    ext === "ico"
  ) {
    return { label: "IMG", cls: "icon-img" };
  }
  if (ext === "txt" || ext === "log" || ext === "yaml" || ext === "yml" || ext === "toml" || ext === "csv") {
    return { label: "TXT", cls: "icon-txt" };
  }
  return { label: "DOC", cls: "icon-other" };
}

function buildTree(entries) {
  const root = { type: "folder", name: "", path: "", folders: new Map(), files: [] };
  for (const entry of entries) {
    const parts = entry.key.split("/");
    let cur = root;
    for (let i = 0; i < parts.length - 1; i++) {
      const seg = parts[i];
      let next = cur.folders.get(seg);
      if (!next) {
        const path = cur.path ? `${cur.path}/${seg}` : seg;
        next = { type: "folder", name: seg, path, folders: new Map(), files: [] };
        cur.folders.set(seg, next);
      }
      cur = next;
    }
    cur.files.push({ type: "file", name: parts[parts.length - 1], key: entry.key, entry });
  }

  function finalize(folder) {
    const subFolders = [...folder.folders.values()]
      .sort((a, b) => a.name.localeCompare(b.name))
      .map(finalize);
    const files = folder.files
      .slice()
      .sort((a, b) => a.name.localeCompare(b.name));
    return {
      type: "folder",
      name: folder.name,
      path: folder.path,
      children: [...subFolders, ...files],
    };
  }

  return finalize(root);
}

function fileTooltip(entry) {
  const lines = [entry.key];
  if (entry.updated_at) lines.push(`Updated: ${fmtTime(entry.updated_at)}`);
  const fm = Object.entries(entry.frontmatter || {});
  if (fm.length) {
    lines.push(fm.map(([k, v]) => `${k}: ${scalarText(v)}`).join(" · "));
  }
  return lines.join("\n");
}

function makeIndents(depth) {
  const nodes = [];
  for (let i = 0; i < depth; i++) {
    nodes.push(el("span", { class: "tree-indent", attrs: { "aria-hidden": "true" } }));
  }
  return nodes;
}

function renderTree(entries) {
  state.fileNodeByKey.clear();
  state.folderNodeByPath.clear();

  const root = buildTree(entries);
  const treeEl = $("tree");

  function renderNodes(children, depth) {
    const frag = document.createDocumentFragment();
    for (const node of children) {
      if (node.type === "folder") {
        const isOpen = state.openFolders.has(node.path);
        const chevron = el("span", {
          class: "tree-chevron",
          text: isOpen ? "▾" : "▸",
          attrs: { "aria-hidden": "true" },
        });
        const row = el(
          "div",
          { class: "tree-row tree-folder", title: node.path },
          ...makeIndents(depth),
          chevron,
          el("span", { class: "tree-label", text: node.name }),
        );
        const group = el("ul", { attrs: { role: "group" }, hidden: !isOpen });
        group.append(renderNodes(node.children, depth + 1));

        const li = el(
          "li",
          {
            class: "tree-item",
            tabIndex: -1,
            attrs: { role: "treeitem", "aria-expanded": isOpen ? "true" : "false" },
          },
          row,
          group,
        );
        li.dataset.type = "folder";
        li.dataset.path = node.path;
        state.folderNodeByPath.set(node.path, li);
        frag.append(li);
      } else {
        const icon = fileIcon(node.name);
        const isSelected = node.key === state.selected;
        const row = el(
          "div",
          { class: "tree-row tree-file", title: fileTooltip(node.entry) },
          ...makeIndents(depth),
          el("span", { class: `tree-icon ${icon.cls}`, text: icon.label, attrs: { "aria-hidden": "true" } }),
          el("span", { class: "tree-label", text: node.name }),
        );
        const li = el(
          "li",
          {
            class: isSelected ? "tree-item selected" : "tree-item",
            tabIndex: -1,
            attrs: { role: "treeitem", "aria-selected": isSelected ? "true" : "false" },
          },
          row,
        );
        li.dataset.type = "file";
        li.dataset.key = node.key;
        state.fileNodeByKey.set(node.key, li);
        frag.append(li);
      }
    }
    return frag;
  }

  treeEl.replaceChildren(renderNodes(root.children, 0));
  ensureTreeTabStop();
}

function setFolderExpanded(li, expanded) {
  const path = li.dataset.path;
  if (expanded) state.openFolders.add(path);
  else state.openFolders.delete(path);
  li.setAttribute("aria-expanded", expanded ? "true" : "false");
  const chevron = li.querySelector(":scope > .tree-row > .tree-chevron");
  if (chevron) chevron.textContent = expanded ? "▾" : "▸";
  const group = li.querySelector(':scope > ul[role="group"]');
  if (group) group.hidden = !expanded;
}

function expandAncestors(key) {
  const parts = key.split("/");
  for (let i = 0; i < parts.length - 1; i++) {
    const path = parts.slice(0, i + 1).join("/");
    state.openFolders.add(path);
    const folderLi = state.folderNodeByPath.get(path);
    if (folderLi) setFolderExpanded(folderLi, true);
  }
}

function syncTreeSelection(key, { scroll = false } = {}) {
  for (const [k, li] of state.fileNodeByKey) {
    const sel = k === key;
    li.classList.toggle("selected", sel);
    li.setAttribute("aria-selected", sel ? "true" : "false");
  }
  if (!key) return;
  expandAncestors(key);
  const target = state.fileNodeByKey.get(key);
  if (target) {
    setTreeTabStop(target);
    if (scroll) {
      const row = target.querySelector(":scope > .tree-row");
      if (row) row.scrollIntoView({ block: "nearest" });
    }
  }
}

function visibleTreeItems() {
  return [...$("tree").querySelectorAll('li[role="treeitem"]')].filter(
    (li) => !li.closest('ul[role="group"][hidden]'),
  );
}

function setTreeTabStop(target) {
  for (const li of $("tree").querySelectorAll('li[role="treeitem"][tabindex="0"]')) {
    if (li !== target) li.tabIndex = -1;
  }
  if (target) target.tabIndex = 0;
}

function ensureTreeTabStop() {
  const active = $("tree").querySelector('li[role="treeitem"][tabindex="0"]');
  if (active && !active.closest('ul[role="group"][hidden]')) return;
  const selected = state.selected ? state.fileNodeByKey.get(state.selected) : null;
  if (selected && !selected.closest('ul[role="group"][hidden]')) {
    setTreeTabStop(selected);
    return;
  }
  const first = visibleTreeItems()[0];
  if (first) setTreeTabStop(first);
}

function focusTreeItem(li) {
  if (!li) return;
  setTreeTabStop(li);
  li.focus();
}

function onTreeClick(e) {
  const row = e.target.closest(".tree-row");
  if (!row) return;
  const li = row.closest('li[role="treeitem"]');
  if (!li) return;
  focusTreeItem(li);
  if (li.dataset.type === "folder") {
    const isOpen = li.getAttribute("aria-expanded") === "true";
    setFolderExpanded(li, !isOpen);
  } else if (li.dataset.type === "file") {
    selectKey(li.dataset.key);
  }
}

function onTreeKeydown(e) {
  const li = e.target.closest('li[role="treeitem"]');
  if (!li) return;

  if (e.key === "Enter" || e.key === " ") {
    e.preventDefault();
    if (li.dataset.type === "folder") {
      const isOpen = li.getAttribute("aria-expanded") === "true";
      setFolderExpanded(li, !isOpen);
    } else if (li.dataset.type === "file") {
      selectKey(li.dataset.key);
    }
    return;
  }

  const items = visibleTreeItems();
  const idx = items.indexOf(li);

  if (e.key === "ArrowDown") {
    e.preventDefault();
    if (idx >= 0 && idx + 1 < items.length) focusTreeItem(items[idx + 1]);
  } else if (e.key === "ArrowUp") {
    e.preventDefault();
    if (idx > 0) focusTreeItem(items[idx - 1]);
  } else if (e.key === "Home") {
    e.preventDefault();
    if (items.length) focusTreeItem(items[0]);
  } else if (e.key === "End") {
    e.preventDefault();
    if (items.length) focusTreeItem(items[items.length - 1]);
  } else if (e.key === "ArrowRight") {
    e.preventDefault();
    if (li.dataset.type === "folder") {
      const isOpen = li.getAttribute("aria-expanded") === "true";
      if (!isOpen) {
        setFolderExpanded(li, true);
      } else {
        const firstChild = li.querySelector(':scope > ul[role="group"] > li[role="treeitem"]');
        if (firstChild) focusTreeItem(firstChild);
      }
    }
  } else if (e.key === "ArrowLeft") {
    e.preventDefault();
    if (li.dataset.type === "folder" && li.getAttribute("aria-expanded") === "true") {
      setFolderExpanded(li, false);
    } else {
      const parentLi = li.parentElement && li.parentElement.closest('li[role="treeitem"]');
      if (parentLi) focusTreeItem(parentLi);
    }
  }
}

// ---------- sign in / out ----------

function showLogin(message) {
  $("login").hidden = false;
  $("app").hidden = true;
  $("logout").hidden = true;
  $("whoami").textContent = "";
  $("login-error").textContent = message || "";
  $("token").focus();
}

async function signIn(token) {
  state.token = token;
  let resp;
  try {
    resp = await fetch("/o?prefix=", {
      headers: { Authorization: `Bearer ${token}` },
      cache: "no-store",
    });
  } catch (e) {
    state.token = "";
    showLogin(`Could not reach the server: ${e.message}`);
    return;
  }
  if (resp.status === 401) {
    state.token = "";
    sessionStorage.removeItem(TOKEN_KEY);
    showLogin("Token rejected by the server.");
    return;
  }
  if (!resp.ok) {
    showLogin(`Server returned ${resp.status}.`);
    return;
  }
  sessionStorage.setItem(TOKEN_KEY, token);
  $("token").value = "";
  $("login").hidden = true;
  $("app").hidden = false;
  $("logout").hidden = false;
  $("whoami").textContent = "read-only";
  applyViewTabUi();
  await loadList();
  openFromHash();
}

function signOut(message) {
  stopWatch();
  state.session.abort();
  state.session = new AbortController();
  state.docSeq++;
  state.listSeq++;
  disposeDocNodes();
  state.token = "";
  state.selected = null;
  state.doc = null;
  state.openFolders.clear();
  state.entriesByKey.clear();
  state.fileNodeByKey.clear();
  state.folderNodeByPath.clear();
  sessionStorage.removeItem(TOKEN_KEY);
  $("tree").replaceChildren();
  $("events-list").replaceChildren();
  $("doc-history").replaceChildren();
  $("history-count").textContent = "";
  $("history-empty").textContent = "Select a document to view history.";
  $("history-empty").hidden = false;
  $("list-status").textContent = "";
  $("doc-preview").replaceChildren();
  $("doc-source").replaceChildren();
  $("doc-state").hidden = true;
  $("doc-view").hidden = true;
  $("doc-empty").hidden = false;
  history.replaceState(null, "", location.pathname);
  showLogin(message);
}

// ---------- document list ----------

async function loadList() {
  const seq = ++state.listSeq;
  const prefix = $("prefix").value;
  $("list-status").textContent = "Loading…";
  let entries;
  try {
    const resp = await api(`/o?prefix=${encodeURIComponent(prefix)}`);
    if (!resp.ok) throw new HttpError(resp.status, `list failed: ${resp.status}`);
    entries = await resp.json();
  } catch (e) {
    if (seq === state.listSeq && e.status !== 401) $("list-status").textContent = e.message;
    return;
  }
  if (seq !== state.listSeq) return;

  state.entriesByKey.clear();
  for (const entry of entries) state.entriesByKey.set(entry.key, entry);

  $("list-status").textContent = `${entries.length} document${entries.length === 1 ? "" : "s"}`;
  renderTree(entries);
  if (state.selected) {
    syncTreeSelection(state.selected, { scroll: false });
    if (state.doc && state.doc.key === state.selected) {
      renderMeta(state.doc);
    }
  }
}

function scheduleListRefresh() {
  clearTimeout(state.refreshTimer);
  state.refreshTimer = setTimeout(loadList, 400);
}

// ---------- preview / source helpers ----------

function disposeNode(node) {
  if (node && window.SpoolPreview && typeof window.SpoolPreview.dispose === "function") {
    try {
      window.SpoolPreview.dispose(node);
    } catch {
      /* ignore dispose errors */
    }
  }
}

function disposeDocNodes() {
  if (!state.doc) return;
  if (state.doc.previewNode) {
    disposeNode(state.doc.previewNode);
    state.doc.previewNode = null;
  }
  if (state.doc.sourceNode) {
    disposeNode(state.doc.sourceNode);
    state.doc.sourceNode = null;
  }
}

function fallbackPre(bytes, shown, truncated) {
  let text;
  try {
    text = new TextDecoder("utf-8", { fatal: true }).decode(shown);
  } catch {
    if (truncated) {
      text = new TextDecoder("utf-8").decode(shown);
    } else {
      return el("pre", { class: "pv pv-fallback", text: `(binary content, ${fmtBytes(bytes.length)})` });
    }
  }
  if (truncated) {
    text += `\n\n… truncated: showing ${fmtBytes(shown.length)} of ${fmtBytes(bytes.length)}`;
  }
  return el("pre", { class: "pv pv-fallback", text });
}

function applyViewTabUi() {
  const isPreview = state.view === "preview";
  $("tab-preview").setAttribute("aria-selected", isPreview ? "true" : "false");
  $("tab-source").setAttribute("aria-selected", isPreview ? "false" : "true");
  const hasDoc = Boolean(state.doc && state.doc.status === 200);
  $("doc-preview").hidden = !hasDoc || !isPreview;
  $("doc-source").hidden = !hasDoc || isPreview;
}

function setView(view) {
  const next = view === "source" ? "source" : "preview";
  state.view = next;
  sessionStorage.setItem(VIEW_KEY, next);
  applyViewTabUi();
  if (state.doc && state.doc.status === 200) {
    renderActiveTab(state.doc);
  }
}

function renderActiveTab(doc) {
  if (state.view === "preview") {
    if (!doc.previewRendered) {
      let node;
      if (window.SpoolPreview && typeof window.SpoolPreview.render === "function") {
        let res = null;
        try {
          res = window.SpoolPreview.render(doc.key, doc.shown, { truncated: doc.truncated });
        } catch {
          res = null;
        }
        node = res && res.node ? res.node : fallbackPre(doc.bytes, doc.shown, doc.truncated);
      } else {
        node = fallbackPre(doc.bytes, doc.shown, doc.truncated);
      }
      doc.previewNode = node;
      doc.previewRendered = true;
      $("doc-preview").replaceChildren(node);
    }
  } else if (!doc.sourceRendered) {
    let node;
    if (window.SpoolPreview && typeof window.SpoolPreview.source === "function") {
      try {
        node = window.SpoolPreview.source(doc.key, doc.shown, { truncated: doc.truncated });
      } catch {
        node = fallbackPre(doc.bytes, doc.shown, doc.truncated);
      }
    } else {
      node = fallbackPre(doc.bytes, doc.shown, doc.truncated);
    }
    doc.sourceNode = node;
    doc.sourceRendered = true;
    $("doc-source").replaceChildren(node);
  }
  applyViewTabUi();
}

// ---------- single document ----------

function selectKey(key) {
  history.replaceState(null, "", `#/${encodeKey(key)}`);
  loadDoc(key);
}

function openFromHash() {
  if (!state.token || $("app").hidden) return;
  const raw = location.hash.startsWith("#/") ? location.hash.slice(2) : "";
  if (!raw) return;
  try {
    loadDoc(raw.split("/").map(decodeURIComponent).join("/"));
  } catch {
    /* malformed hash: ignore */
  }
}

function renderBreadcrumb(key) {
  const parts = key.split("/");
  const nodes = [];
  parts.forEach((seg, i) => {
    if (i > 0) nodes.push(el("span", { class: "breadcrumb-sep", text: "/", attrs: { "aria-hidden": "true" } }));
    const isLeaf = i === parts.length - 1;
    nodes.push(el("span", { class: isLeaf ? "breadcrumb-seg is-leaf" : "breadcrumb-seg", text: seg }));
  });
  $("doc-breadcrumb").replaceChildren(...nodes);
}

function renderMeta(doc) {
  const items = [];
  const add = (label, value, { mono = false, title = "" } = {}) => {
    items.push(
      el(
        "span",
        { class: "meta-item" },
        el("span", { class: "meta-label", text: `${label}:` }),
        el("span", { class: mono ? "meta-value mono" : "meta-value", text: value, title }),
      ),
    );
  };

  if (doc.status === 200) {
    add("etag", shortEtag(doc.etag), { mono: true, title: doc.etag || "" });
    add("size", fmtBytes(doc.bytes.length));
    const entry = state.entriesByKey.get(doc.key);
    if (entry && entry.updated_at) {
      add("updated", fmtTime(entry.updated_at));
    }
  } else if (doc.status === 404) {
    add("status", "404 deleted or absent");
  } else if (doc.status === 403) {
    add("status", "403 forbidden");
  } else if (doc.status) {
    add("status", `HTTP ${doc.status}`);
  }
  $("doc-meta").replaceChildren(...items);
}

function showDocState(title, detail, { isError = false } = {}) {
  const box = $("doc-state");
  box.className = isError ? "doc-state is-error" : "doc-state";
  box.replaceChildren(
    el("p", { class: "doc-state-title", text: title }),
    detail ? el("p", { class: "doc-state-detail", text: detail }) : null,
  );
  box.hidden = false;
}

async function loadDoc(key, { scroll = true } = {}) {
  const seq = ++state.docSeq;
  const sameDoc = Boolean(state.doc && state.doc.key === key);
  state.selected = key;
  syncTreeSelection(key, { scroll });

  $("doc-empty").hidden = true;
  $("doc-view").hidden = false;
  renderBreadcrumb(key);
  if (!sameDoc) {
    // Never show the previous document's content under the new key while loading.
    disposeDocNodes();
    state.doc = null;
    $("doc-preview").replaceChildren();
    $("doc-source").replaceChildren();
    $("doc-meta").replaceChildren();
    $("doc-state").hidden = true;
  }

  let resp, hist, bytes;
  try {
    let histResp;
    [resp, histResp] = await Promise.all([
      api(`/o/${encodeKey(key)}`),
      api(`/history/${encodeKey(key)}`),
    ]);
    if (seq !== state.docSeq) return;
    [hist, bytes] = await Promise.all([
      histResp.ok ? histResp.json() : [],
      resp.ok ? resp.arrayBuffer().then((b) => new Uint8Array(b)) : null,
    ]);
  } catch (e) {
    if (seq === state.docSeq && e.status !== 401) {
      disposeDocNodes();
      state.doc = { key, status: 0, etag: null, bytes: null };
      $("doc-preview").replaceChildren();
      $("doc-source").replaceChildren();
      renderMeta(state.doc);
      applyViewTabUi();
      showDocState("Failed to load document", e.message, { isError: true });
      renderHistory([], null);
    }
    return;
  }
  if (seq !== state.docSeq) return;

  const etag = resp.ok ? (resp.headers.get("ETag") || "").replaceAll('"', "") : null;

  disposeDocNodes();
  $("doc-preview").replaceChildren();
  $("doc-source").replaceChildren();

  const shown = bytes && bytes.length > MAX_DISPLAY_BYTES ? bytes.subarray(0, MAX_DISPLAY_BYTES) : bytes;
  const doc = {
    key,
    status: resp.status,
    etag,
    bytes,
    shown,
    truncated: Boolean(bytes && shown !== bytes),
    previewNode: null,
    sourceNode: null,
    previewRendered: false,
    sourceRendered: false,
  };
  state.doc = doc;

  renderMeta(doc);
  renderHistory(hist, etag);

  if (resp.status === 200) {
    $("doc-state").hidden = true;
    renderActiveTab(doc);
  } else if (resp.status === 404) {
    applyViewTabUi();
    showDocState(
      "Document deleted or absent",
      hist.length
        ? "This key does not currently exist. Its reflog history is shown in the Records panel."
        : "This key does not exist.",
    );
  } else if (resp.status === 403) {
    applyViewTabUi();
    showDocState("Not readable with this token", "Your bearer token does not have read access to this key.", {
      isError: true,
    });
  } else {
    applyViewTabUi();
    showDocState(`HTTP ${resp.status}`, "The server returned an unexpected error.", { isError: true });
  }
}

// ---------- history (Records panel) ----------

function renderHistory(entries, currentEtag) {
  $("history-count").textContent = entries.length ? String(entries.length) : "";
  const list = $("doc-history");
  const empty = $("history-empty");

  if (!state.selected) {
    empty.textContent = "Select a document to view history.";
    empty.hidden = false;
    list.replaceChildren();
    return;
  }
  if (!entries.length) {
    empty.textContent = "No history entries.";
    empty.hidden = false;
    list.replaceChildren();
    return;
  }

  empty.hidden = true;
  let markedCurrent = false;
  const rows = entries
    .slice()
    .reverse()
    .map((h) => {
      const isPut = Boolean(h.etag);
      const isCurrent = !markedCurrent && Boolean(currentEtag) && h.etag === currentEtag;
      if (isCurrent) markedCurrent = true;
      return el(
        "li",
        { class: isCurrent ? "record-row is-current" : "record-row" },
        el(
          "div",
          { class: "record-top" },
          el("span", { class: isPut ? "op-badge op-put" : "op-badge op-delete", text: isPut ? "put" : "delete" }),
          el("span", { class: "mono muted", text: `#${h.seq}` }),
          isCurrent ? el("span", { class: "badge-current", text: "current" }) : null,
        ),
        el(
          "div",
          { class: "record-sub" },
          el("span", { class: "mono", title: h.etag || "", text: shortEtag(h.etag) }),
          el("span", { text: fmtTime(h.at) }),
        ),
      );
    });
  list.replaceChildren(...rows);
}

// ---------- events (JSON long-poll; EventSource cannot send headers) ----------

function setWatchUi(watching, status) {
  $("events-toggle").textContent = watching ? "Stop" : "Watch";
  $("events-prefix").disabled = watching;
  $("events-status").textContent = status;
}

function stopWatch() {
  if (state.watch) state.watch.abort.abort();
  state.watch = null;
  setWatchUi(false, "Not watching.");
}

function startWatch() {
  stopWatch();
  const prefix = $("events-prefix").value;
  const watch = { abort: new AbortController(), prefix };
  state.watch = watch;
  setWatchUi(true, `Watching ${prefix ? `“${prefix}”` : "all keys"} from now…`);
  pollLoop(watch);
}

async function pollLoop(watch) {
  let cursor = null;
  let backoff = 1000;
  while (state.watch === watch) {
    const params = new URLSearchParams({ prefix: watch.prefix, wait: String(POLL_WAIT_SECONDS) });
    if (cursor !== null) params.set("since", String(cursor));
    try {
      const resp = await api(`/events?${params}`, { signal: watch.abort.signal });
      if (resp.status === 403) {
        if (state.watch === watch) {
          state.watch = null;
          setWatchUi(false, `This token cannot read prefix “${watch.prefix}”. Enter a readable prefix.`);
        }
        return;
      }
      if (!resp.ok) throw new HttpError(resp.status, `events: HTTP ${resp.status}`);
      const body = await resp.json();
      if (state.watch !== watch) return;
      cursor = body.cursor;
      backoff = 1000;
      setWatchUi(true, `Watching ${watch.prefix ? `“${watch.prefix}”` : "all keys"} · cursor ${cursor}`);
      if (body.events.length) onEvents(body.events);
    } catch (e) {
      if (state.watch !== watch || e.name === "AbortError" || e.status === 401) return;
      setWatchUi(true, `${e.message} — retrying in ${Math.round(backoff / 1000)}s`);
      await new Promise((r) => setTimeout(r, backoff));
      backoff = Math.min(backoff * 2, 30000);
    }
  }
}

function onEvents(events) {
  const list = $("events-list");
  for (const ev of events) {
    const isPut = ev.op === "put";
    const li = el(
      "li",
      { class: "record-row is-clickable", title: ev.etag || "" },
      el(
        "div",
        { class: "record-top" },
        el("span", { class: isPut ? "op-badge op-put" : "op-badge op-delete", text: ev.op }),
        el("span", { class: "mono muted", text: `#${ev.seq}` }),
      ),
      el("div", { class: "record-key", text: ev.key }),
      el("div", { class: "record-sub" }, el("span", { text: fmtTime(ev.at) })),
    );
    li.addEventListener("click", () => selectKey(ev.key));
    list.prepend(li);
  }
  while (list.children.length > MAX_EVENTS) list.lastChild.remove();

  const listPrefix = $("prefix").value;
  if (events.some((ev) => ev.key.startsWith(listPrefix))) scheduleListRefresh();
  if (state.selected && events.some((ev) => ev.key === state.selected)) {
    loadDoc(state.selected, { scroll: false });
  }
}

// ---------- wiring ----------

document.addEventListener("DOMContentLoaded", () => {
  $("login-btn").addEventListener("click", () => {
    const t = $("token").value.trim();
    if (t) signIn(t);
  });
  $("token").addEventListener("keydown", (e) => {
    if (e.key === "Enter") $("login-btn").click();
  });
  $("logout").addEventListener("click", () => signOut());
  $("refresh").addEventListener("click", loadList);
  $("prefix").addEventListener("input", scheduleListRefresh);
  $("tree").addEventListener("click", onTreeClick);
  $("tree").addEventListener("keydown", onTreeKeydown);
  $("tab-preview").addEventListener("click", () => setView("preview"));
  $("tab-source").addEventListener("click", () => setView("source"));
  $("events-toggle").addEventListener("click", () => (state.watch ? stopWatch() : startWatch()));
  $("events-prefix").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && !state.watch) startWatch();
  });
  window.addEventListener("hashchange", openFromHash);

  if (state.token) signIn(state.token);
  else showLogin();
});
