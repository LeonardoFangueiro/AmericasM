"use strict";

// FiveM-style NUI bridge for AmericasM resource frames.
//
// Include it as the FIRST script of a NUI page:
//   <script src="https://americasm-nui.local/americasm-compat-fivem/nui/fivem-nui.js"></script>
//
// It provides:
//   - GetParentResourceName()                     -> the resource that owns this page
//   - fetch() POSTs whose URL host is the resource name and whose path is a callback name
//     (the usual FiveM page pattern) -> RegisterNUICallback("<callback>", fn) in that resource;
//     the promise resolves to a Response-like object whose json() / text() return cb's reply.
//   - The same URLs with another resource's name as host reach that
//     resource's callback when the server allows it; a refused call resolves with ok false, its
//     status (403, 404 or 503) and an empty body.
//   - XMLHttpRequest POSTs to the same URLs (jQuery $.post) work the same way.
//   - window "message" events keep carrying SendNUIMessage payloads unchanged; the host's
//     internal reply envelopes are hidden from page listeners.
(function () {
  if (window.__americasmFivemNui) {
    return;
  }
  window.__americasmFivemNui = true;

  const HOST_ORIGIN = "https://americasm-nui.local";
  const REPLY_TIMEOUT_MS = 10000;
  const pending = new Map();
  let nextReqId = 1;

  function resourceName() {
    const parts = String(window.location.pathname || "").split("/").filter(Boolean);
    return parts.length > 0 ? decodeURIComponent(parts[0]) : "";
  }

  window.GetParentResourceName = resourceName;

  // A bare resource name used as a URL host: one label, no dots.
  const RESOURCE_HOST = /^[a-z0-9_-]{1,64}$/i;

  // Callback URLs: scheme https, http or nui; host = this resource (also in its prefixed
  // form checked below) or another resource's name; path = the callback name. Returns
  // { callback, target }: target is "" for this resource, else the other resource's name.
  function callbackFromUrl(rawUrl) {
    let url;
    try {
      url = new URL(String(rawUrl), window.location.href);
    } catch (_err) {
      return null;
    }
    if (url.protocol !== "https:" && url.protocol !== "http:" && url.protocol !== "nui:") {
      return null;
    }
    const host = url.hostname.toLowerCase();
    const own = resourceName().toLowerCase();
    let target = "";
    if (host !== own && host !== "cfx-nui-" + own) {
      if (!RESOURCE_HOST.test(host) || host === "localhost") {
        return null;
      }
      target = host;
    }
    let name;
    try {
      name = decodeURIComponent(url.pathname.replace(/^\/+/, ""));
    } catch (_err) {
      return null;
    }
    return name.length > 0 ? { callback: name, target: target } : null;
  }

  function makeAbortError(message) {
    const msg = message || "The operation was aborted.";
    if (typeof DOMException === "function") {
      return new DOMException(msg, "AbortError");
    }
    const err = new Error(msg);
    err.name = "AbortError";
    return err;
  }

  function isRequestLike(input) {
    return (
      input !== null &&
      typeof input === "object" &&
      typeof input.url === "string" &&
      typeof input.method === "string"
    );
  }

  function extractRawUrl(input) {
    if (typeof input === "string") {
      return input;
    }
    if (input && typeof input === "object") {
      if (typeof input.url === "string") {
        return input.url;
      }
      if (typeof input.href === "string") {
        return input.href;
      }
    }
    return null;
  }

  function normalizeMethod(rawMethod) {
    return String(rawMethod || "GET").trim().toUpperCase();
  }

  function validateMethodAndBody(method, hasBody) {
    if (method === "GET" || method === "HEAD") {
      if (hasBody) {
        return new TypeError(
          "NUI callback request with " + method + " method cannot have a body"
        );
      }
      if (method === "HEAD") {
        return new TypeError("NUI callback does not support HTTP method HEAD");
      }
      return null;
    }
    if (method !== "POST") {
      return new TypeError(
        "NUI callback does not support HTTP method '" + method + "' (expected POST or GET)"
      );
    }
    return null;
  }

  function parseBody(body) {
    if (body === undefined || body === null || body === "") {
      return {};
    }
    if (typeof body === "string") {
      try {
        return JSON.parse(body);
      } catch (_err) {
        return body;
      }
    }
    if (typeof URLSearchParams === "function" && body instanceof URLSearchParams) {
      const obj = {};
      body.forEach(function (value, key) {
        obj[key] = value;
      });
      return obj;
    }
    if (typeof FormData === "function" && body instanceof FormData) {
      const obj = {};
      body.forEach(function (value, key) {
        obj[key] = typeof value === "string" ? value : String(value);
      });
      return obj;
    }
    if (typeof ArrayBuffer === "function" && (body instanceof ArrayBuffer || ArrayBuffer.isView(body))) {
      if (typeof TextDecoder === "function") {
        const text = new TextDecoder().decode(body);
        return parseBody(text);
      }
      return {};
    }
    return body;
  }

  function resolveFetchBody(input, init, method) {
    const hasInitBody = Boolean(init && init.body !== undefined && init.body !== null);
    if (hasInitBody) {
      const methodErr = validateMethodAndBody(method, true);
      if (methodErr) {
        return Promise.reject(methodErr);
      }
      if (
        typeof ReadableStream === "function" &&
        init.body instanceof ReadableStream
      ) {
        return Promise.reject(
          new TypeError("NUI callback does not support streaming ReadableStream request bodies")
        );
      }
      return Promise.resolve(parseBody(init.body));
    }

    if (isRequestLike(input)) {
      const methodErr = validateMethodAndBody(method, false);
      if (methodErr) {
        return Promise.reject(methodErr);
      }
      if (method === "GET") {
        return Promise.resolve({});
      }
      if (input.bodyUsed) {
        return Promise.reject(new TypeError("NUI callback Request body has already been used"));
      }
      if (typeof input.clone === "function" && typeof input.text === "function") {
        try {
          return input
            .clone()
            .text()
            .then(function (text) {
              return parseBody(text);
            });
        } catch (_err) {
          return input.text().then(function (text) {
            return parseBody(text);
          });
        }
      }
      if (typeof input.text === "function") {
        return input.text().then(function (text) {
          return parseBody(text);
        });
      }
      return Promise.resolve({});
    }

    const methodErr = validateMethodAndBody(method, false);
    if (methodErr) {
      return Promise.reject(methodErr);
    }
    return Promise.resolve({});
  }

  function cancelPending(reqId, err) {
    const entry = pending.get(reqId);
    if (!entry) {
      return false;
    }
    pending.delete(reqId);
    window.clearTimeout(entry.timer);
    if (entry.cleanup) {
      entry.cleanup();
    }
    if (err && typeof entry.reject === "function") {
      entry.reject(err);
    }
    return true;
  }

  function postCallback(route, payload, options) {
    const callback = route.callback;
    const opts = options || {};
    const signal = opts.signal || null;
    const timeoutMs =
      typeof opts.timeoutMs === "number" && opts.timeoutMs > 0
        ? opts.timeoutMs
        : REPLY_TIMEOUT_MS;

    if (signal && signal.aborted) {
      return Promise.reject(makeAbortError("NUI callback '" + callback + "' aborted"));
    }

    const reqId = nextReqId++;
    if (typeof opts.onReqId === "function") {
      opts.onReqId(reqId);
    }
    const envelope = { callback: callback, reqId: reqId, payload: payload };
    if (route.target) {
      envelope.target = route.target;
    }
    return new Promise(function (resolve, reject) {
      let onAbort = null;
      const cleanup = function () {
        if (signal && onAbort && typeof signal.removeEventListener === "function") {
          signal.removeEventListener("abort", onAbort);
        }
      };

      const timer = window.setTimeout(function () {
        const err = new Error("NUI callback '" + callback + "' timed out");
        err.name = "TimeoutError";
        cancelPending(reqId, err);
      }, timeoutMs);

      pending.set(reqId, {
        resolve: resolve,
        reject: reject,
        timer: timer,
        cleanup: cleanup,
      });

      if (signal && typeof signal.addEventListener === "function") {
        onAbort = function () {
          cancelPending(reqId, makeAbortError("NUI callback '" + callback + "' aborted"));
        };
        signal.addEventListener("abort", onAbort, { once: true });
      }

      if (window.parent && window.parent !== window) {
        window.parent.postMessage(envelope, HOST_ORIGIN);
      } else if (window.chrome && window.chrome.webview) {
        window.chrome.webview.postMessage(JSON.stringify(envelope));
      } else {
        cancelPending(reqId, new Error("no NUI host"));
      }
    });
  }

  const STATUS_TEXT = { 403: "Forbidden", 404: "Not Found", 503: "Service Unavailable" };

  // A refused call (strict mode, no such callback, host busy): no body at all, like a real
  // HTTP error with an empty response.
  function makeEmptyResponse(status) {
    return {
      ok: false,
      status: status,
      statusText: STATUS_TEXT[status] || "Error",
      headers: { get: function () { return null; } },
      json: function () {
        return Promise.reject(new SyntaxError("Unexpected end of JSON input"));
      },
      text: function () { return Promise.resolve(""); },
      clone: function () { return makeEmptyResponse(status); },
    };
  }

  function makeResponse(ok, data) {
    const text = data === undefined || data === null ? "{}" : JSON.stringify(data);
    return {
      ok: ok,
      status: ok ? 200 : 500,
      statusText: ok ? "OK" : "Callback Error",
      headers: { get: function () { return "application/json"; } },
      json: function () { return Promise.resolve(data === undefined || data === null ? {} : data); },
      text: function () { return Promise.resolve(text); },
      clone: function () { return makeResponse(ok, data); },
    };
  }

  function responseForReply(msg) {
    const status = Number(msg.status);
    if (msg.empty === true && status >= 400 && status <= 599) {
      return makeEmptyResponse(status);
    }
    return makeResponse(Boolean(msg.ok), msg.data);
  }

  // Replies from the host shell (the parent window, origin HOST_ORIGIN) arrive as
  // `{ __nuiReply: true, reqId, ok, data }` or, when refused, `{ ..., ok: false, status,
  // empty: true }`; consume them before any page listener so message handlers only ever see
  // SendNUIMessage payloads.
  window.addEventListener(
    "message",
    function (event) {
      if (event.source !== window.parent && event.source !== null) {
        return;
      }
      if (
        event.source === window.parent &&
        typeof event.origin === "string" &&
        event.origin !== "" &&
        event.origin !== HOST_ORIGIN
      ) {
        return;
      }
      const msg = event.data;
      if (msg && typeof msg === "object" && msg.__nuiReply === true) {
        event.stopImmediatePropagation();
        const entry = pending.get(Number(msg.reqId));
        if (entry) {
          pending.delete(Number(msg.reqId));
          window.clearTimeout(entry.timer);
          if (entry.cleanup) {
            entry.cleanup();
          }
          entry.resolve(responseForReply(msg));
        }
      }
    },
    true
  );

  const nativeFetch = window.fetch ? window.fetch.bind(window) : null;
  window.fetch = function (input, init) {
    const rawUrl = extractRawUrl(input);
    const route = rawUrl !== null ? callbackFromUrl(rawUrl) : null;
    if (route === null) {
      if (nativeFetch) {
        return nativeFetch(input, init);
      }
      return Promise.reject(new Error("fetch unavailable"));
    }
    const callback = route.callback;
    const method = normalizeMethod(
      (init && init.method) || (isRequestLike(input) && input.method) || "GET"
    );
    const signal = (init && init.signal) || (isRequestLike(input) && input.signal) || null;
    if (signal && signal.aborted) {
      return Promise.reject(makeAbortError("NUI callback '" + callback + "' aborted"));
    }
    return resolveFetchBody(input, init, method).then(function (payload) {
      if (signal && signal.aborted) {
        return Promise.reject(makeAbortError("NUI callback '" + callback + "' aborted"));
      }
      return postCallback(route, payload, { signal: signal });
    });
  };

  const NativeXhr = window.XMLHttpRequest;
  function BridgedXhr() {
    this._native = null;
    this._callback = null;
    this._method = "GET";
    this._reqId = null;
    this._aborted = false;
    this._timedOut = false;
    this.readyState = 0;
    this.status = 0;
    this.timeout = 0;
    this.responseText = "";
    this.response = "";
    this.onreadystatechange = null;
    this.onload = null;
    this.onerror = null;
    this.onabort = null;
    this.ontimeout = null;
    this.onloadend = null;
    this._listeners = {};
  }
  BridgedXhr.prototype.open = function (method, url, asyncFlag) {
    this._callback = callbackFromUrl(url);
    this._method = normalizeMethod(method);
    this._reqId = null;
    this._aborted = false;
    this._timedOut = false;
    if (this._callback === null && NativeXhr) {
      this._native = new NativeXhr();
      const self = this;
      ["onreadystatechange", "onload", "onerror", "onabort", "ontimeout", "onloadend"].forEach(
        function (key) {
          self._native[key] = function (ev) {
            self.readyState = self._native.readyState;
            self.status = self._native.status;
            self.responseText = self._native.responseText;
            self.response = self._native.response;
            if (typeof self[key] === "function") {
              self[key](ev);
            }
          };
        }
      );
      return this._native.open.apply(this._native, arguments);
    }
    if (asyncFlag === false) {
      throw new Error("Synchronous NUI callback XMLHttpRequest is not supported");
    }
    this.readyState = 1;
    return undefined;
  };
  BridgedXhr.prototype.setRequestHeader = function () {
    if (this._native) {
      return this._native.setRequestHeader.apply(this._native, arguments);
    }
    return undefined;
  };
  BridgedXhr.prototype.getResponseHeader = function (name) {
    if (this._native) {
      return this._native.getResponseHeader(name);
    }
    return String(name).toLowerCase() === "content-type" ? "application/json" : null;
  };
  BridgedXhr.prototype.getAllResponseHeaders = function () {
    if (this._native) {
      return this._native.getAllResponseHeaders();
    }
    return "content-type: application/json\r\n";
  };
  BridgedXhr.prototype.addEventListener = function (type, fn) {
    if (this._native) {
      return this._native.addEventListener(type, fn);
    }
    (this._listeners[type] = this._listeners[type] || []).push(fn);
    return undefined;
  };
  BridgedXhr.prototype.abort = function () {
    if (this._native) {
      this._native.abort();
      return;
    }
    if (this._aborted || this._timedOut) {
      return;
    }
    this._aborted = true;
    const activeId = this._reqId;
    this._reqId = null;
    if (activeId !== null) {
      cancelPending(activeId, null);
    }
    this.readyState = 4;
    this.status = 0;
    this._emit("readystatechange");
    this._emit("abort");
    this._emit("loadend");
    this.readyState = 0;
  };
  BridgedXhr.prototype._emit = function (type) {
    const handler = this["on" + type];
    if (typeof handler === "function") {
      handler.call(this, { type: type, target: this });
    }
    (this._listeners[type] || []).forEach(function (fn) {
      fn.call(this, { type: type, target: this });
    }, this);
  };
  BridgedXhr.prototype.send = function (body) {
    if (this._native) {
      if (this.timeout > 0) {
        this._native.timeout = this.timeout;
      }
      return this._native.send(body);
    }
    const self = this;
    const hasBody = body !== undefined && body !== null && body !== "";
    const methodErr = validateMethodAndBody(this._method, hasBody);
    if (methodErr) {
      this.readyState = 4;
      this.status = 0;
      this._emit("readystatechange");
      this._emit("error");
      this._emit("loadend");
      return undefined;
    }
    const payload = hasBody ? parseBody(body) : {};
    const timeoutMs = this.timeout > 0 ? this.timeout : REPLY_TIMEOUT_MS;
    postCallback(this._callback, payload, {
      timeoutMs: timeoutMs,
      onReqId: function (id) {
        self._reqId = id;
      },
    }).then(
      function (resp) {
        if (self._aborted || self._timedOut) {
          return undefined;
        }
        return resp.text().then(function (text) {
          if (self._aborted || self._timedOut) {
            return;
          }
          self._reqId = null;
          self.readyState = 4;
          self.status = resp.status;
          self.responseText = text;
          self.response = text;
          self._emit("readystatechange");
          self._emit("load");
          self._emit("loadend");
        });
      },
      function (err) {
        if (self._aborted) {
          return;
        }
        self._reqId = null;
        self.readyState = 4;
        self.status = 0;
        self._emit("readystatechange");
        if (err && err.name === "TimeoutError") {
          self._timedOut = true;
          self._emit("timeout");
        } else {
          self._emit("error");
        }
        self._emit("loadend");
      }
    );
    return undefined;
  };
  window.XMLHttpRequest = BridgedXhr;
})();
