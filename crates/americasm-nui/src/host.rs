//! Virtual host asset resolver serving `https://americasm-nui.local/__host__.html` (embedded
//! multi-frame compositor shell) and `https://americasm-nui.local/<resource>/<rel_path>` strictly
//! from verified `FileKind::NuiFile` entries in [`ResourceCatalog`] or client [`ResourceBundle`] maps.

use std::collections::BTreeMap;

use americasm_resources::{FileKind, IndexedFile, ResourceBundle, ResourceCatalog};

use crate::NuiError;
use crate::security::{
    NUI_REFERRER_POLICY, NUI_X_CONTENT_TYPE_OPTIONS, STRICT_NUI_FRAME_CSP, STRICT_NUI_HOST_CSP,
    STRICT_NUI_ORIGIN_FRAME_CSP, STRICT_SVG_NUI_CSP, VIRTUAL_HOST_PREFIX,
    VIRTUAL_HOST_SHELL_CSS_URL, VIRTUAL_HOST_SHELL_JS_URL, VIRTUAL_HOST_SHELL_URL,
    audit_nui_asset_csp_for, canonical_url_from_frame_origin, mime_type_for_path,
    validate_nui_url,
};

/// The values a server's page limit (`nui_max_frames`) may take. Without that setting there is
/// no limit on resource pages.
pub const NUI_FRAME_LIMIT_RANGE: std::ops::RangeInclusive<usize> = 1..=256;

/// Serves one browser request: a shared-host URL (`https://americasm-nui.local/...`) as
/// `resolve` gives it, or a request to a resource's own page origin
/// (`https://<label>.americasm-nui.local/<resource>/<path>`) as the same verified file with the
/// page-origin policy [`STRICT_NUI_ORIGIN_FRAME_CSP`]. `None` for anything else (refused).
pub fn resolve_virtual_request(
    resolve: &dyn Fn(&str) -> Result<VirtualAssetResponse, NuiError>,
    uri: &str,
) -> Option<VirtualAssetResponse> {
    if uri.starts_with(VIRTUAL_HOST_PREFIX) {
        return resolve(uri).ok();
    }
    let (_resource, canonical) = canonical_url_from_frame_origin(uri)?;
    let mut asset = resolve(&canonical).ok()?;
    if asset.csp_header == STRICT_NUI_FRAME_CSP {
        asset.csp_header = STRICT_NUI_ORIGIN_FRAME_CSP;
    }
    Some(asset)
}

/// Embedded read-only multi-frame host shell HTML (`https://americasm-nui.local/__host__.html`).
///
/// Strictly obeys [`STRICT_NUI_HOST_CSP`]: zero inline scripts, zero inline styles, zero gradients.
pub const HOST_SHELL_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>AmericasM NUI Host</title>
  <link rel="stylesheet" href="https://americasm-nui.local/__host__.css">
</head>
<body>
  <main id="nui-root" class="nui-root" data-focused="false" data-cursor="false"></main>
  <script src="https://americasm-nui.local/__host__.js"></script>
</body>
</html>
"#;

/// Embedded read-only multi-frame host shell CSS (`https://americasm-nui.local/__host__.css`).
pub const HOST_SHELL_CSS: &str = r#"/* AmericasM Multi-Frame NUI Compositor Host Shell (Flat Industrial, Zero Gradients) */
html,
body,
.nui-root {
  margin: 0;
  padding: 0;
  width: 100vw;
  height: 100vh;
  overflow: hidden;
  background: transparent;
  backdrop-filter: none;
}

.nui-root {
  position: fixed;
  inset: 0;
  pointer-events: none;
}

.nui-root[data-focused="true"] {
  pointer-events: auto;
}

.dui-frame {
  position: fixed;
  left: 0;
  top: 0;
  border: 0;
  margin: 0;
  padding: 0;
  display: none;
  pointer-events: none;
  transform-origin: 0 0;
  background: transparent;
  z-index: 1;
}

.nui-frame {
  position: fixed;
  inset: 0;
  width: 100vw;
  height: 100vh;
  border: 0;
  margin: 0;
  padding: 0;
  background: transparent;
  pointer-events: none;
}

.nui-root[data-focused="true"] .nui-frame[data-focus-owner="true"],
.nui-root[data-focused="true"][data-focus-owner=""] .nui-frame {
  pointer-events: auto;
}

.nui-frame[data-privacy-hidden="true"],
.dui-frame[data-privacy-hidden="true"] {
  display: none !important;
  visibility: hidden !important;
  pointer-events: none !important;
}
"#;

/// Embedded read-only multi-frame host shell JS (`https://americasm-nui.local/__host__.js`).
pub const HOST_SHELL_JS: &str = r#""use strict";

(function () {
  const ORIGIN = "https://americasm-nui.local";
  const FRAME_HOST_SUFFIX = ".americasm-nui.local";
  const SHELL_PROTOCOL_VERSION = 1;
  // Pages loading at the same time; the rest wait their turn (a pace, not a frame limit).
  const MAX_CONCURRENT_LOADS = 6;
  // A page still loading after this long gives its turn to the next one (it keeps loading).
  const LOAD_SLOT_TIMEOUT_MS = 15000;
  // Messages held for a page that has not loaded yet.
  const MAX_FRAME_QUEUE = 2048;
  const MAX_FRAME_QUEUE_BYTES = 8 * 1024 * 1024;
  // Callback requests waiting for a reply (each page's own fetch gives up after its timeout).
  const MAX_PENDING_REPLIES = 8192;
  const PENDING_REPLY_TTL_MS = 60000;
  const RESOURCE_NAME = /^[A-Za-z0-9_-]{1,64}$/;
  const frames = new Map();
  const hiddenFrames = new Set();
  const loadQueue = [];
  let loadingCount = 0;
  // Host request id -> { key, reqId, at }: replies go back only to the page that asked.
  const pendingReplies = new Map();
  let nextHostReqId = 1;
  let focusOwner = "";

  function parseShellGeneration() {
    try {
      const search = window.location && typeof window.location.search === "string"
        ? window.location.search
        : "";
      const params = new URLSearchParams(search);
      const parsed = Number(params.get("gen") || "1");
      return Number.isFinite(parsed) && parsed >= 1 ? Math.floor(parsed) : 1;
    } catch (_err) {
      return 1;
    }
  }
  const shellGeneration = parseShellGeneration();

  function getRoot() {
    return document.getElementById("nui-root");
  }

  function postToNative(obj) {
    if (
      window.chrome &&
      window.chrome.webview &&
      typeof window.chrome.webview.postMessage === "function"
    ) {
      window.chrome.webview.postMessage(JSON.stringify(obj));
    }
  }

  function now() {
    return typeof performance === "object" && performance && typeof performance.now === "function"
      ? performance.now()
      : Date.now();
  }

  // A page URL is either on the shared host (opaque sandbox) or on its resource's own origin,
  // a subdomain of the host named by FRAME_HOST_SUFFIX (its own storage). Returns that origin,
  // or "".
  function pageOrigin(url) {
    if (typeof url !== "string") {
      return "";
    }
    if (url.startsWith(ORIGIN + "/")) {
      return ORIGIN;
    }
    let parsed;
    try {
      parsed = new URL(url);
    } catch (_err) {
      return "";
    }
    const host = parsed.hostname;
    const label = host.endsWith(FRAME_HOST_SUFFIX)
      ? host.slice(0, host.length - FRAME_HOST_SUFFIX.length)
      : "";
    if (
      parsed.protocol !== "https:" ||
      parsed.port !== "" ||
      parsed.username !== "" ||
      parsed.password !== "" ||
      !label ||
      label.indexOf(".") >= 0
    ) {
      return "";
    }
    return parsed.origin;
  }

  function reportFrame(entry, event, extra) {
    const report = {
      __nuiFrameStatus: true,
      resource: entry.resource,
      event: event,
      rev: entry.rev,
      ms: entry.loadStarted ? Math.max(0, Math.round(now() - entry.loadStarted)) : 0,
    };
    if (extra && typeof extra === "object") {
      Object.keys(extra).forEach(function (key) {
        report[key] = extra[key];
      });
    }
    postToNative(report);
  }

  function applyFocusState(hasFocus, hasCursor, owner) {
    const root = getRoot();
    if (!root) {
      return;
    }
    focusOwner = typeof owner === "string" ? owner : "";
    root.dataset.focused = hasFocus ? "true" : "false";
    root.dataset.cursor = hasCursor ? "true" : "false";
    root.dataset.focusOwner = focusOwner;
    frames.forEach(function (entry, res) {
      if (entry.iframe) {
        entry.iframe.dataset.focusOwner = focusOwner && res === focusOwner ? "true" : "false";
      }
    });
    const owned = hasFocus && focusOwner ? frames.get(focusOwner) : null;
    if (owned && !owned.iframe) {
      // The page that takes focus loads next.
      prioritizeLoad(owned);
    }
    // Hand keyboard focus to the owning page so its Enter/Esc handlers fire without a click.
    if (owned && owned.iframe) {
      owned.iframe.focus();
      if (owned.iframe.contentWindow) {
        owned.iframe.contentWindow.focus();
      }
    }
  }

  function frameSrc(entry) {
    if (!entry.rev) {
      return entry.url;
    }
    return entry.url.split("?")[0] + "?rev=" + String(entry.rev);
  }

  function createFrameElement(entry) {
    const iframe = document.createElement("iframe");
    iframe.className = "nui-frame";
    iframe.dataset.resource = entry.resource;
    iframe.dataset.layer = entry.layer;
    iframe.dataset.focusOwner = focusOwner && entry.resource === focusOwner ? "true" : "false";
    iframe.dataset.privacyHidden = hiddenFrames.has(entry.resource) ? "true" : "false";
    iframe.style.zIndex = String(entry.zIndex);
    iframe.setAttribute("referrerpolicy", "no-referrer");
    iframe.setAttribute("allow", "autoplay");
    if (entry.ownOrigin) {
      // The page keeps its own origin (its own storage); that origin is not this shell's, so
      // the page still cannot reach this shell, chrome.webview or another resource's page.
      iframe.setAttribute("sandbox", "allow-scripts allow-forms allow-same-origin");
    } else {
      // Opaque origin: no access to this shell, chrome.webview, sibling frames or storage.
      iframe.setAttribute("sandbox", "allow-scripts allow-forms");
    }
    iframe.addEventListener("load", function () {
      onFrameLoaded(entry);
    });
    entry.iframe = iframe;
    return iframe;
  }

  function startLoad(entry) {
    const root = getRoot();
    if (!root || frames.get(entry.resource) !== entry) {
      return;
    }
    entry.state = "loading";
    entry.loaded = false;
    entry.loadStarted = now();
    loadingCount += 1;
    if (entry.slotTimer) {
      window.clearTimeout(entry.slotTimer);
    }
    entry.slotTimer = window.setTimeout(function () {
      entry.slotTimer = null;
      if (entry.state === "loading") {
        entry.state = "slow";
        loadingCount = Math.max(0, loadingCount - 1);
        reportFrame(entry, "slow");
        pumpLoads();
      }
    }, LOAD_SLOT_TIMEOUT_MS);
    const iframe = entry.iframe || createFrameElement(entry);
    iframe.src = frameSrc(entry);
    if (!iframe.parentElement) {
      root.appendChild(iframe);
    }
    reportFrame(entry, "loading");
  }

  function onFrameLoaded(entry) {
    if (frames.get(entry.resource) !== entry) {
      return;
    }
    if (entry.state !== "loading" && entry.state !== "slow") {
      // The page navigated itself; it is still this resource's page.
      return;
    }
    if (entry.slotTimer) {
      window.clearTimeout(entry.slotTimer);
      entry.slotTimer = null;
    }
    if (entry.state === "loading") {
      loadingCount = Math.max(0, loadingCount - 1);
    }
    entry.state = "loaded";
    entry.loaded = true;
    entry.loads += 1;
    const pending = entry.queue;
    entry.queue = [];
    entry.queueBytes = 0;
    pending.forEach(function (item) {
      deliverToFrame(entry, item.data);
    });
    reportFrame(entry, "loaded", { flushed: pending.length });
    pumpLoads();
  }

  function pumpLoads() {
    while (loadingCount < MAX_CONCURRENT_LOADS && loadQueue.length > 0) {
      const entry = loadQueue.shift();
      if (entry && entry.state === "queued" && frames.get(entry.resource) === entry) {
        startLoad(entry);
      }
    }
  }

  function queueLoad(entry, first) {
    entry.state = "queued";
    const at = loadQueue.indexOf(entry);
    if (at >= 0) {
      loadQueue.splice(at, 1);
    }
    if (first) {
      loadQueue.unshift(entry);
    } else {
      loadQueue.push(entry);
    }
    reportFrame(entry, "queued", { position: first ? 0 : loadQueue.length - 1 });
    pumpLoads();
  }

  function prioritizeLoad(entry) {
    if (entry.state === "queued") {
      queueLoad(entry, true);
    }
  }

  function dropPendingReplies(key) {
    pendingReplies.forEach(function (route, hostReqId) {
      if (route.key === key) {
        pendingReplies.delete(hostReqId);
      }
    });
  }

  function mountFrame(resource, url, layer, zIndex) {
    // 0 is a real stacking order (SetNuiZindex(0)); only a missing value means the default.
    const z = Number.isFinite(Number(zIndex)) && zIndex !== null && zIndex !== "" ? Number(zIndex) : 300;
    if (typeof resource !== "string" || !RESOURCE_NAME.test(resource) || typeof url !== "string") {
      return;
    }
    const origin = pageOrigin(url);
    if (!origin) {
      return;
    }
    const root = getRoot();
    if (!root) {
      return;
    }
    const existing = frames.get(resource);
    if (existing) {
      existing.layer = String(layer || "modal");
      existing.zIndex = z;
      if (existing.iframe) {
        existing.iframe.style.zIndex = String(existing.zIndex);
        existing.iframe.dataset.layer = existing.layer;
      }
      if (existing.url !== url) {
        // Another page (or origin) for the same resource: start it over.
        unmountFrame(resource);
      } else {
        return;
      }
    }
    const entry = {
      resource: resource,
      url: url,
      origin: origin,
      ownOrigin: origin !== ORIGIN,
      layer: String(layer || "modal"),
      zIndex: z,
      rev: 0,
      iframe: null,
      state: "queued",
      // Messages sent before the page has loaded (e.g. from the resource's start event) would
      // reach the blank initial document and be lost: hold them until it has loaded.
      loaded: false,
      loads: 0,
      loadStarted: 0,
      slotTimer: null,
      queue: [],
      queueBytes: 0,
      dropped: 0,
    };
    frames.set(resource, entry);
    queueLoad(entry, entry.layer === "loading" || resource === focusOwner);
  }

  function unmountFrame(resource) {
    const entry = frames.get(resource);
    if (!entry) {
      return;
    }
    if (entry.slotTimer) {
      window.clearTimeout(entry.slotTimer);
      entry.slotTimer = null;
    }
    if (entry.state === "loading") {
      loadingCount = Math.max(0, loadingCount - 1);
    }
    entry.state = "unloaded";
    const at = loadQueue.indexOf(entry);
    if (at >= 0) {
      loadQueue.splice(at, 1);
    }
    entry.queue = [];
    entry.queueBytes = 0;
    if (entry.iframe) {
      // Blank the document first so its timers and sounds stop at once.
      entry.iframe.src = "about:blank";
      if (entry.iframe.parentElement) {
        entry.iframe.parentElement.removeChild(entry.iframe);
      }
      entry.iframe = null;
    }
    frames.delete(resource);
    dropPendingReplies("f:" + resource);
    if (focusOwner === resource) {
      applyFocusState(false, false, "");
    }
    pumpLoads();
  }

  function setFrameHidden(resource, hidden) {
    if (typeof resource !== "string" || !resource) {
      return;
    }
    const hide = Boolean(hidden);
    if (hide) {
      hiddenFrames.add(resource);
    } else {
      hiddenFrames.delete(resource);
    }
    const entry = frames.get(resource);
    if (entry && entry.iframe) {
      entry.iframe.dataset.privacyHidden = hide ? "true" : "false";
    }
    if (hide && focusOwner === resource) {
      applyFocusState(false, false, "");
    }
  }

  function reloadFrame(resource, rev) {
    const entry = frames.get(resource);
    if (!entry) {
      return;
    }
    entry.rev = Number(rev || entry.rev + 1);
    entry.loaded = false;
    dropPendingReplies("f:" + resource);
    if (entry.state === "loading") {
      entry.loadStarted = now();
      if (entry.iframe) {
        entry.iframe.src = frameSrc(entry);
      }
      return;
    }
    queueLoad(entry, true);
  }

  function estimatePayloadBytes(data) {
    try {
      return JSON.stringify(data).length;
    } catch (_err) {
      return 64;
    }
  }

  function visualCoalesceKey(data) {
    if (!data || typeof data !== "object" || data.__nuiReply === true) {
      return "";
    }
    if (typeof data.type === "string" && data.type.length > 0) {
      return "type:" + data.type;
    }
    if (typeof data.action === "string" && data.action.length > 0) {
      return "action:" + data.action;
    }
    return "";
  }

  // DUIs (`CreateDui`): a page drawn at a fixed size and shown where the game puts it,
  // through a CSS matrix3d (a 2D sprite rectangle, or a quad in the world projected on screen).
  const duis = new Map();
  const hiddenDuis = new Set();

  function resourceOfUrl(url) {
    try {
      const parts = new URL(url).pathname.split("/").filter(Boolean);
      const name = parts.length > 0 ? decodeURIComponent(parts[0]) : "";
      return RESOURCE_NAME.test(name) ? name : "";
    } catch (_err) {
      return "";
    }
  }

  function applyDuiTransform(entry) {
    if (!entry.rawMatrix) {
      return;
    }
    const css =
      "scale(" +
      window.innerWidth +
      "," +
      window.innerHeight +
      ") matrix3d(" +
      entry.rawMatrix.join(",") +
      ")";
    if (css !== entry.placed) {
      entry.iframe.style.transform = css;
      entry.placed = css;
    }
  }

  function setDuiHidden(id, hidden) {
    id = Number(id);
    if (!Number.isFinite(id)) {
      return;
    }
    const isHidden = Boolean(hidden);
    if (isHidden) {
      hiddenDuis.add(id);
    } else {
      hiddenDuis.delete(id);
    }
    const entry = duis.get(id);
    if (!entry) {
      return;
    }
    if (isHidden) {
      entry.iframe.setAttribute("data-privacy-hidden", "true");
    } else {
      entry.iframe.removeAttribute("data-privacy-hidden");
    }
  }

  function mountDui(id, url, w, h) {
    id = Number(id);
    if (!Number.isFinite(id) || typeof url !== "string" || !url.startsWith(ORIGIN + "/")) {
      return;
    }
    if (duis.has(id)) {
      return;
    }
    const root = getRoot();
    if (!root) {
      return;
    }
    const iframe = document.createElement("iframe");
    iframe.className = "dui-frame";
    iframe.style.width = String(Math.max(1, Math.min(2048, Number(w) || 1280))) + "px";
    iframe.style.height = String(Math.max(1, Math.min(2048, Number(h) || 720))) + "px";
    iframe.setAttribute("referrerpolicy", "no-referrer");
    iframe.setAttribute("allow", "autoplay");
    iframe.setAttribute("sandbox", "allow-scripts");
    if (hiddenDuis.has(id)) {
      iframe.setAttribute("data-privacy-hidden", "true");
    }
    const entry = {
      iframe: iframe,
      url: url,
      resource: resourceOfUrl(url),
      origin: "null",
      ownOrigin: false,
      loaded: false,
      queue: [],
      queueBytes: 0,
      dropped: 0,
      rawMatrix: null,
      placed: "",
      shown: false,
    };
    iframe.addEventListener("load", function () {
      entry.loaded = true;
      const pending = entry.queue;
      entry.queue = [];
      entry.queueBytes = 0;
      pending.forEach(function (item) {
        deliverToFrame(entry, item.data);
      });
      postToNative({ __nuiDuiStatus: true, id: id, event: "loaded" });
    });
    iframe.src = url;
    root.appendChild(iframe);
    duis.set(id, entry);
  }

  function unmountDui(id) {
    id = Number(id);
    hiddenDuis.delete(id);
    const entry = duis.get(id);
    if (!entry) {
      return;
    }
    entry.iframe.src = "about:blank";
    if (entry.iframe.parentElement) {
      entry.iframe.parentElement.removeChild(entry.iframe);
    }
    duis.delete(id);
    dropPendingReplies("d:" + String(id));
  }

  function setDuiUrl(id, url) {
    const entry = duis.get(Number(id));
    if (!entry || typeof url !== "string" || !url.startsWith(ORIGIN + "/")) {
      return;
    }
    entry.loaded = false;
    entry.url = url;
    entry.resource = resourceOfUrl(url);
    dropPendingReplies("d:" + String(Number(id)));
    entry.iframe.src = url;
  }

  // `m` is a CSS matrix3d (16 numbers, column-major) placing the page in 0..1 screen units, or
  // null to hide.
  function placeDui(id, m) {
    const entry = duis.get(Number(id));
    if (!entry) {
      return;
    }
    if (!Array.isArray(m) || m.length !== 16 || !m.every(Number.isFinite)) {
      entry.iframe.style.display = "none";
      entry.rawMatrix = null;
      entry.placed = "";
      return;
    }
    // The matrix maps the page into 0..1 screen units; scale to this window.
    entry.rawMatrix = m.slice();
    applyDuiTransform(entry);
    entry.iframe.style.display = "block";
    if (!entry.shown) {
      entry.shown = true;
      postToNative({
        __nuiDuiStatus: true,
        id: Number(id),
        event: "placed",
        w: Math.round(entry.iframe.getBoundingClientRect().width),
        h: Math.round(entry.iframe.getBoundingClientRect().height),
      });
    }
  }

  // Mouse input for a DUI page (`SendDuiMouseMove` and friends). The page's own frame turns it
  // into pointer, mouse and wheel events at that point (see the document-created script).
  function duiInput(id, input) {
    const entry = duis.get(Number(id));
    if (!entry || !entry.loaded || !entry.iframe.contentWindow || !input) {
      return;
    }
    const kind = String(input.kind || "");
    if (kind !== "move" && kind !== "down" && kind !== "up" && kind !== "wheel") {
      return;
    }
    entry.iframe.contentWindow.postMessage(
      {
        __amDuiInput: true,
        kind: kind,
        x: Number(input.x) || 0,
        y: Number(input.y) || 0,
        button: Number(input.button) || 0,
        dx: Number(input.dx) || 0,
        dy: Number(input.dy) || 0,
      },
      "*"
    );
  }

  window.addEventListener("resize", function () {
    duis.forEach(function (entry) {
      if (entry.rawMatrix) {
        applyDuiTransform(entry);
      }
    });
  });

  // A page on its own origin only ever receives messages addressed to exactly that origin; an
  // opaque (sandboxed, shared-host) page is reachable only with "*" and is pinned by its window.
  function postToPage(entry, data) {
    if (!entry.iframe || !entry.iframe.contentWindow) {
      return;
    }
    if (entry.ownOrigin) {
      entry.iframe.contentWindow.postMessage(data, entry.origin);
    } else {
      entry.iframe.contentWindow.postMessage(data, "*");
    }
  }

  function deliverToFrame(entry, data) {
    if (!entry.loaded) {
      const isReply = Boolean(data && typeof data === "object" && data.__nuiReply === true);
      const bytes = estimatePayloadBytes(data);
      // Over the cap, the oldest message of the same type gives way first (then the oldest of
      // any type); below it, every message is kept and delivered in order.
      if (
        entry.queue.length >= MAX_FRAME_QUEUE ||
        entry.queueBytes + bytes > MAX_FRAME_QUEUE_BYTES
      ) {
        const key = visualCoalesceKey(data);
        if (key) {
          for (let i = 0; i < entry.queue.length; i += 1) {
            if (entry.queue[i].key === key) {
              entry.queueBytes = Math.max(0, entry.queueBytes - entry.queue[i].bytes);
              entry.queue.splice(i, 1);
              entry.dropped += 1;
              break;
            }
          }
        }
      }
      while (
        entry.queue.length >= MAX_FRAME_QUEUE ||
        (entry.queueBytes + bytes > MAX_FRAME_QUEUE_BYTES && entry.queue.length > 0)
      ) {
        let evictIdx = -1;
        for (let i = 0; i < entry.queue.length; i += 1) {
          if (!entry.queue[i].isReply) {
            evictIdx = i;
            break;
          }
        }
        if (evictIdx < 0) {
          if (!isReply) {
            entry.dropped += 1;
            return;
          }
          break;
        }
        entry.queueBytes = Math.max(0, entry.queueBytes - entry.queue[evictIdx].bytes);
        entry.queue.splice(evictIdx, 1);
        entry.dropped += 1;
      }
      entry.queue.push({ data: data, bytes: bytes, key: visualCoalesceKey(data), isReply: isReply });
      entry.queueBytes += bytes;
      return;
    }
    postToPage(entry, data);
  }

  function forwardToFrame(resource, data) {
    if (resource) {
      const entry = frames.get(resource);
      if (entry) {
        deliverToFrame(entry, data);
      }
      return;
    }
    frames.forEach(function (entry) {
      if (entry) {
        deliverToFrame(entry, data);
      }
    });
  }

  function entryForKey(key) {
    if (typeof key !== "string") {
      return null;
    }
    if (key.startsWith("f:")) {
      return frames.get(key.slice(2)) || null;
    }
    if (key.startsWith("d:")) {
      return duis.get(Number(key.slice(2))) || null;
    }
    return null;
  }

  // Resource payloads arrive as a JSON string so they can never alter the envelope itself.
  function parseDataJson(raw) {
    if (typeof raw !== "string") {
      return { ok: false, value: null };
    }
    try {
      return { ok: true, value: JSON.parse(raw) };
    } catch (_err) {
      return { ok: false, value: null };
    }
  }

  function deliverReply(msg) {
    const hostReqId = Number(msg.reqId);
    const route = pendingReplies.get(hostReqId);
    if (!route) {
      return;
    }
    pendingReplies.delete(hostReqId);
    const entry = entryForKey(route.key);
    if (!entry) {
      return;
    }
    const status = Number(msg.status || 0);
    if (status >= 400) {
      // Refused (strict mode or no such callback): a non-ok response with an empty body.
      deliverToFrame(entry, {
        __nuiReply: true,
        reqId: route.reqId,
        ok: false,
        status: status,
        empty: true,
        data: null,
      });
      return;
    }
    const parsed = parseDataJson(msg.dataJson);
    deliverToFrame(entry, {
      __nuiReply: true,
      reqId: route.reqId,
      ok: Boolean(msg.ok) && parsed.ok,
      data: parsed.ok ? parsed.value : null,
    });
  }

  function handleNativeMessage(msg) {
    if (!msg || typeof msg !== "object") {
      return;
    }
    switch (msg.type) {
      case "__host:mountFrame":
        mountFrame(msg.resource, msg.url, msg.layer, msg.zIndex);
        break;
      case "__host:unmountFrame":
        unmountFrame(msg.resource);
        break;
      case "__host:reloadFrame":
        reloadFrame(msg.resource, msg.rev);
        break;
      case "__host:setFrameHidden":
        setFrameHidden(msg.resource, Boolean(msg.hidden));
        break;
      case "__host:postMessage": {
        const parsed = parseDataJson(msg.dataJson);
        if (parsed.ok) {
          forwardToFrame(msg.resource, parsed.value);
        }
        break;
      }
      case "__host:reply":
        deliverReply(msg);
        break;
      case "__host:setFocus":
        applyFocusState(Boolean(msg.hasFocus), Boolean(msg.hasCursor), msg.focusOwner || "");
        break;
      case "__host:mountDui":
        mountDui(msg.id, msg.url, msg.w, msg.h);
        break;
      case "__host:unmountDui":
        unmountDui(msg.id);
        break;
      case "__host:duiUrl":
        setDuiUrl(msg.id, msg.url);
        break;
      case "__host:placeDui":
        placeDui(msg.id, msg.m);
        break;
      case "__host:setDuiHidden":
        setDuiHidden(msg.id, Boolean(msg.hidden));
        break;
      case "__host:duiMessage": {
        const entry = duis.get(Number(msg.id));
        const parsed = parseDataJson(msg.dataJson);
        if (entry && parsed.ok) {
          deliverToFrame(entry, parsed.value);
        }
        break;
      }
      case "__host:duiInput":
        duiInput(msg.id, msg.input);
        break;
      case "__host:stats":
        postStats();
        break;
      default:
        forwardToFrame(msg.resource || "", msg);
        break;
    }
  }

  function postStats() {
    let loaded = 0;
    let queuedMessages = 0;
    let dropped = 0;
    frames.forEach(function (entry) {
      if (entry.state === "loaded") {
        loaded += 1;
      }
      queuedMessages += entry.queue.length;
      dropped += entry.dropped;
    });
    postToNative({
      __nuiShellStats: true,
      frames: frames.size,
      loaded: loaded,
      loading: loadingCount,
      waiting: loadQueue.length,
      queuedMessages: queuedMessages,
      droppedMessages: dropped,
      pendingReplies: pendingReplies.size,
      duis: duis.size,
      generation: shellGeneration,
    });
  }

  if (window.chrome && window.chrome.webview) {
    window.chrome.webview.addEventListener("message", function (event) {
      let data = event.data;
      if (typeof data === "string") {
        try {
          data = JSON.parse(data);
        } catch (_err) {
          return;
        }
      }
      handleNativeMessage(data);
    });
    // Positive versioned application-ready acknowledgement once the listener is live (U10).
    if (getRoot()) {
      postToNative({
        __nuiShellReady: true,
        version: SHELL_PROTOCOL_VERSION,
        generation: shellGeneration,
      });
    }
  }

  window.setInterval(function () {
    const cutoff = Date.now() - PENDING_REPLY_TTL_MS;
    pendingReplies.forEach(function (route, hostReqId) {
      if (route.at < cutoff) {
        pendingReplies.delete(hostReqId);
      }
    });
  }, 10000);

  // The page that posted a message: the frame or DUI whose window it is, and only from that
  // page's own origin ("null" for an opaque page). Anything else is ignored.
  function findSender(event) {
    let found = null;
    frames.forEach(function (entry, res) {
      if (!found && entry.iframe && entry.iframe.contentWindow === event.source) {
        const expected = entry.ownOrigin ? entry.origin : "null";
        if (event.origin === expected) {
          found = { key: "f:" + res, resource: res };
        }
      }
    });
    if (!found) {
      duis.forEach(function (entry, id) {
        if (!found && entry.iframe && entry.iframe.contentWindow === event.source) {
          if (event.origin === "null" && entry.resource) {
            found = { key: "d:" + String(id), resource: entry.resource };
          }
        }
      });
    }
    return found;
  }

  window.addEventListener("message", function (event) {
    if (event.source === window || event.origin === ORIGIN) {
      return;
    }
    const sender = findSender(event);
    if (!sender) {
      return;
    }
    let msg = event.data;
    if (typeof msg === "string") {
      try {
        msg = JSON.parse(msg);
      } catch (_err) {
        return;
      }
    }
    if (!msg || typeof msg !== "object" || typeof msg.callback !== "string") {
      return;
    }
    const target =
      typeof msg.target === "string" && RESOURCE_NAME.test(msg.target) ? msg.target : "";
    const pageReqId = Number(msg.reqId || 0);
    if (pendingReplies.size >= MAX_PENDING_REPLIES) {
      const entry = entryForKey(sender.key);
      if (entry) {
        deliverToFrame(entry, {
          __nuiReply: true,
          reqId: pageReqId,
          ok: false,
          status: 503,
          empty: true,
          data: null,
        });
      }
      return;
    }
    const hostReqId = nextHostReqId;
    nextHostReqId += 1;
    pendingReplies.set(hostReqId, { key: sender.key, reqId: pageReqId, at: Date.now() });
    postToNative({
      __nuiCallback: true,
      resource: sender.resource,
      callback: msg.callback,
      reqId: hostReqId,
      target: target,
      payload: msg.payload !== undefined ? msg.payload : {},
    });
  });
})();
"#;

/// Script run in every page frame before the page's own scripts (WebView2
/// `AddScriptToExecuteOnDocumentCreated` covers child frames): turns DUI mouse input from the
/// host shell (`SendDuiMouseMove` and friends) into pointer, mouse and wheel events at that point
/// of the page, and turns cookies off on the per-resource page origins (they could otherwise be
/// shared between resources through the parent domain; storage is per origin and stays private).
pub const FRAME_DOCUMENT_INIT_SCRIPT: &str = r#"(function () {
  "use strict";
  if (window.top === window) {
    return;
  }
  var SHELL = "https://americasm-nui.local";
  var SUFFIX = ".americasm-nui.local";
  var host = String((window.location && window.location.hostname) || "");
  if (host.length > SUFFIX.length && host.slice(host.length - SUFFIX.length) === SUFFIX) {
    // Resource pages share one site; cookies (unlike storage) could be shared between them
    // through the parent domain, so they are off. Use localStorage instead.
    try {
      Object.defineProperty(Document.prototype, "cookie", {
        configurable: false,
        get: function () {
          return "";
        },
        set: function () {},
      });
    } catch (_err) {}
    try {
      Object.defineProperty(window, "cookieStore", {
        configurable: false,
        value: undefined,
      });
    } catch (_err) {}
  }
  var pointer = { x: 0, y: 0, buttons: 0, over: null, down: null };
  var BUTTON_BITS = [1, 4, 2];
  function at() {
    var el = document.elementFromPoint(pointer.x, pointer.y);
    return el || document.body || document.documentElement;
  }
  function init(extra) {
    var o = {
      bubbles: true,
      cancelable: true,
      composed: true,
      view: window,
      clientX: pointer.x,
      clientY: pointer.y,
      screenX: pointer.x,
      screenY: pointer.y,
      buttons: pointer.buttons,
      button: 0,
      pointerId: 1,
      pointerType: "mouse",
      isPrimary: true,
    };
    if (extra) {
      for (var k in extra) {
        if (Object.prototype.hasOwnProperty.call(extra, k)) {
          o[k] = extra[k];
        }
      }
    }
    return o;
  }
  function fire(el, type, extra) {
    if (!el) {
      return true;
    }
    var ev;
    if (type.indexOf("pointer") === 0 && typeof PointerEvent === "function") {
      ev = new PointerEvent(type, init(extra));
    } else if (type === "wheel" && typeof WheelEvent === "function") {
      ev = new WheelEvent(type, init(extra));
    } else {
      ev = new MouseEvent(type, init(extra));
    }
    return el.dispatchEvent(ev);
  }
  function hover(el) {
    if (el === pointer.over) {
      return;
    }
    var old = pointer.over;
    if (old) {
      fire(old, "pointerout", { relatedTarget: el });
      fire(old, "mouseout", { relatedTarget: el });
      fire(old, "pointerleave", { bubbles: false, relatedTarget: el });
      fire(old, "mouseleave", { bubbles: false, relatedTarget: el });
    }
    pointer.over = el;
    if (el) {
      fire(el, "pointerover", { relatedTarget: old });
      fire(el, "mouseover", { relatedTarget: old });
      fire(el, "pointerenter", { bubbles: false, relatedTarget: old });
      fire(el, "mouseenter", { bubbles: false, relatedTarget: old });
    }
  }
  function focusable(el) {
    var node = el;
    while (node && node !== document.body) {
      if (typeof node.focus === "function" && (node.tabIndex >= 0 || node.isContentEditable)) {
        return node;
      }
      node = node.parentElement;
    }
    return null;
  }
  function scrollable(el, dx, dy) {
    var node = el;
    while (node && node !== document.documentElement) {
      var style = window.getComputedStyle(node);
      var canY = dy !== 0 && node.scrollHeight > node.clientHeight && /(auto|scroll)/.test(style.overflowY);
      var canX = dx !== 0 && node.scrollWidth > node.clientWidth && /(auto|scroll)/.test(style.overflowX);
      if (canY || canX) {
        return node;
      }
      node = node.parentElement;
    }
    return document.scrollingElement || document.documentElement;
  }
  window.addEventListener(
    "message",
    function (event) {
      var d = event.data;
      if (!d || typeof d !== "object" || d.__amDuiInput !== true) {
        return;
      }
      event.stopImmediatePropagation();
      if (event.source !== window.parent || event.origin !== SHELL) {
        return;
      }
      var button = d.button === 1 || d.button === 2 ? d.button : 0;
      if (d.kind === "move") {
        pointer.x = Number(d.x) || 0;
        pointer.y = Number(d.y) || 0;
        var el = at();
        hover(el);
        fire(el, "pointermove");
        fire(el, "mousemove");
      } else if (d.kind === "down") {
        pointer.buttons |= BUTTON_BITS[button];
        var target = at();
        pointer.down = target;
        fire(target, "pointerdown", { button: button });
        if (fire(target, "mousedown", { button: button }) && button === 0) {
          var f = focusable(target);
          if (f) {
            f.focus();
          } else if (document.activeElement && document.activeElement !== document.body) {
            document.activeElement.blur();
          }
        }
      } else if (d.kind === "up") {
        pointer.buttons &= ~BUTTON_BITS[button];
        var upTarget = at();
        fire(upTarget, "pointerup", { button: button });
        fire(upTarget, "mouseup", { button: button });
        var down = pointer.down;
        pointer.down = null;
        if (down && (down === upTarget || down.contains(upTarget) || upTarget.contains(down))) {
          if (button === 0) {
            fire(upTarget, "click", { button: 0, detail: 1 });
          } else if (button === 2) {
            fire(upTarget, "contextmenu", { button: 2 });
          } else {
            fire(upTarget, "auxclick", { button: 1 });
          }
        }
      } else if (d.kind === "wheel") {
        var dx = Number(d.dx) || 0;
        var dy = Number(d.dy) || 0;
        var wheelTarget = at();
        if (fire(wheelTarget, "wheel", { deltaX: dx, deltaY: dy, deltaMode: 0 })) {
          var s = scrollable(wheelTarget, dx, dy);
          if (s && typeof s.scrollBy === "function") {
            s.scrollBy(dx, dy);
          }
        }
      }
    },
    true
  );
})();
"#;

/// Resolved response produced by [`VirtualHostMapper::resolve`] for WebView2
/// `WebResourceRequested` interception.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VirtualAssetResponse {
    pub content_type: &'static str,
    pub csp_header: &'static str,
    pub x_content_type_options: &'static str,
    pub referrer_policy: &'static str,
    pub blake3_hex: String,
    pub body: Vec<u8>,
}

fn requires_csp_text_audit(rel_path: &str) -> bool {
    let lower = rel_path.to_ascii_lowercase();
    lower.ends_with(".html")
        || lower.ends_with(".htm")
        || lower.ends_with(".xhtml")
        || lower.ends_with(".svg")
        || lower.ends_with(".js")
        || lower.ends_with(".mjs")
        || lower.ends_with(".css")
}

/// Adds `crossorigin="anonymous"` to every `<script ... src=...>` tag that has no `crossorigin`.
///
/// Resource frames are sandboxed (opaque origin), so every script file is cross-origin to its
/// page and Chromium hides its errors as a bare "Script error." unless it was fetched in CORS
/// mode. Virtual-host assets answer with `Access-Control-Allow-Origin: *`, so a CORS-mode load
/// still succeeds and `error` events then carry the real message, file, line and stack.
pub fn add_script_crossorigin(html: &str) -> std::borrow::Cow<'_, str> {
    let lower = html.to_ascii_lowercase();
    let mut out = String::new();
    let mut copied = 0;
    let mut at = 0;
    while let Some(rel) = lower[at..].find("<script") {
        let start = at + rel;
        let name_end = start + "<script".len();
        at = name_end;
        // `<scripts>` or `<script-x>` is another tag.
        if !lower[name_end..].starts_with(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/') {
            continue;
        }
        let Some(close) = lower[name_end..].find('>') else { break };
        let tag_end = name_end + close;
        let attrs = &lower[name_end..tag_end];
        let has_src = attrs.split(|c: char| c.is_ascii_whitespace()).any(|a| a.starts_with("src="));
        if has_src && !attrs.contains("crossorigin") {
            out.push_str(&html[copied..name_end]);
            out.push_str(" crossorigin=\"anonymous\"");
            copied = name_end;
        }
        at = tag_end;
    }
    if copied == 0 {
        return std::borrow::Cow::Borrowed(html);
    }
    out.push_str(&html[copied..]);
    std::borrow::Cow::Owned(out)
}

fn resolve_indexed_file(
    url: &str,
    resource: &str,
    rel_path: String,
    entry: &IndexedFile,
) -> Result<VirtualAssetResponse, NuiError> {
    if entry.kind != FileKind::NuiFile {
        return Err(NuiError::AssetNotFound(url.to_owned()));
    }
    let body = americasm_resources::private_cache::read(&entry.disk_path).map_err(|_| NuiError::AssetNotFound(url.to_owned()))?;
    let actual = blake3::hash(&body).to_hex().to_string();
    if actual != entry.blake3_hex {
        return Err(NuiError::IntegrityMismatch {
            path: rel_path,
            expected: entry.blake3_hex.clone(),
            actual,
        });
    }

    if requires_csp_text_audit(&rel_path) {
        let text = std::str::from_utf8(&body).map_err(|_| NuiError::CspViolation {
            file: rel_path.clone(),
            reason: "NUI markup/script/style asset must be valid UTF-8".to_owned(),
        })?;
        audit_nui_asset_csp_for(Some(resource), &rel_path, text)?;
    }

    let lower_path = rel_path.to_ascii_lowercase();
    let is_svg = lower_path.ends_with(".svg");
    let body = if lower_path.ends_with(".html") || lower_path.ends_with(".htm") {
        match add_script_crossorigin(std::str::from_utf8(&body).unwrap_or_default()) {
            std::borrow::Cow::Owned(rewritten) => rewritten.into_bytes(),
            std::borrow::Cow::Borrowed(_) => body,
        }
    } else {
        body
    };
    Ok(VirtualAssetResponse {
        content_type: mime_type_for_path(&rel_path),
        csp_header: if is_svg {
            STRICT_SVG_NUI_CSP
        } else {
            STRICT_NUI_FRAME_CSP
        },
        x_content_type_options: NUI_X_CONTENT_TYPE_OPTIONS,
        referrer_policy: NUI_REFERRER_POLICY,
        blake3_hex: actual,
        body,
    })
}

/// Maps `https://americasm-nui.local/__host__.{html,css,js}` (embedded host shell) and
/// `https://americasm-nui.local/<resource>/<path>` exclusively to declared `FileKind::NuiFile`
/// entries inside running resources (never exposes Lua server/client scripts or arbitrary disk paths).
pub struct VirtualHostMapper;

impl VirtualHostMapper {
    /// Resolves the embedded multi-frame host shell (`__host__.html`, `__host__.css`, `__host__.js`)
    /// with [`STRICT_NUI_HOST_CSP`], returning `None` if `url` is not a built-in host shell URL.
    pub fn resolve_host_shell(url: &str) -> Option<VirtualAssetResponse> {
        let clean = url.trim().split(['?', '#']).next().unwrap_or("");
        let (content_type, body_str) = if clean == VIRTUAL_HOST_SHELL_URL {
            ("text/html; charset=utf-8", HOST_SHELL_HTML)
        } else if clean == VIRTUAL_HOST_SHELL_CSS_URL {
            ("text/css; charset=utf-8", HOST_SHELL_CSS)
        } else if clean == VIRTUAL_HOST_SHELL_JS_URL {
            ("application/javascript; charset=utf-8", HOST_SHELL_JS)
        } else {
            return None;
        };
        let body = body_str.as_bytes().to_vec();
        let blake3_hex = blake3::hash(&body).to_hex().to_string();
        Some(VirtualAssetResponse {
            content_type,
            csp_header: STRICT_NUI_HOST_CSP,
            x_content_type_options: NUI_X_CONTENT_TYPE_OPTIONS,
            referrer_policy: NUI_REFERRER_POLICY,
            blake3_hex,
            body,
        })
    }

    /// Resolves `url` against `catalog`, serving `__host__.*` with [`STRICT_NUI_HOST_CSP`] and
    /// resource `FileKind::NuiFile` entries with [`STRICT_NUI_FRAME_CSP`], live BLAKE3 verification,
    /// and strict CSP/CSS auditing.
    pub fn resolve(catalog: &ResourceCatalog, url: &str) -> Result<VirtualAssetResponse, NuiError> {
        if let Some(shell) = Self::resolve_host_shell(url) {
            return Ok(shell);
        }
        let (resource, rel_path) = validate_nui_url(url)?;
        let bundle = catalog
            .running()
            .get(&resource)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;
        let entry = bundle
            .files
            .get(&rel_path)
            .filter(|f| f.kind == FileKind::NuiFile)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;
        resolve_indexed_file(url, &resource, rel_path, entry)
    }

    /// Resolves `url` against a client-side `BTreeMap<String, ResourceBundle>` (used by the live
    /// WebView2 STA thread in `americasm-client-asi`), enforcing identical BLAKE3 + CSP rules.
    pub fn resolve_bundle_map(
        bundles: &BTreeMap<String, ResourceBundle>,
        url: &str,
    ) -> Result<VirtualAssetResponse, NuiError> {
        if let Some(shell) = Self::resolve_host_shell(url) {
            return Ok(shell);
        }
        let (resource, rel_path) = validate_nui_url(url)?;
        let bundle = bundles
            .get(&resource)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;
        let entry = bundle
            .files
            .get(&rel_path)
            .filter(|f| f.kind == FileKind::NuiFile)
            .ok_or_else(|| NuiError::AssetNotFound(url.to_owned()))?;
        resolve_indexed_file(url, &resource, rel_path, entry)
    }
}
