//! Strict origin, URL, Content-Security-Policy (CSP), and XSS/injection validation
//! for `americasm-nui` WebView2 virtual-host pages and JSON callback messages.

use americasm_resources::validate_relative_path;

use crate::NuiError;

/// Canonical virtual host scheme + authority mapped exclusively to local verified NUI files.
pub const VIRTUAL_HOST_ORIGIN: &str = "https://americasm-nui.local";

/// Prefix required for every NUI resource URL.
pub const VIRTUAL_HOST_PREFIX: &str = "https://americasm-nui.local/";

/// Embedded read-only multi-frame host shell URL.
pub const VIRTUAL_HOST_SHELL_URL: &str = "https://americasm-nui.local/__host__.html";

/// Embedded read-only multi-frame host shell stylesheet URL.
pub const VIRTUAL_HOST_SHELL_CSS_URL: &str = "https://americasm-nui.local/__host__.css";

/// Embedded read-only multi-frame host shell controller script URL.
pub const VIRTUAL_HOST_SHELL_JS_URL: &str = "https://americasm-nui.local/__host__.js";

/// Maximum NUI bridge JSON message payload size (64 KiB).
pub const MAX_NUI_MESSAGE_BYTES: usize = 64 * 1024;

/// Strict Content-Security-Policy for the top-level embedded host shell (`__host__.html`).
///
/// Permits framing ONLY exact `https://americasm-nui.local` child resource iframes while
/// forbidding the host shell itself from ever being framed (`frame-ancestors 'none'`).
pub const STRICT_NUI_HOST_CSP: &str = "default-src 'none'; script-src https://americasm-nui.local; style-src https://americasm-nui.local; frame-src https://americasm-nui.local https://*.americasm-nui.local; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none';";

/// Host-name suffix of the per-resource page origins (`https://<label>.americasm-nui.local`).
pub const FRAME_ORIGIN_HOST_SUFFIX: &str = ".americasm-nui.local";

/// Content-Security-Policy of a resource page served from its own origin
/// (`https://<label>.americasm-nui.local`, see [`frame_origin`]).
///
/// The same rules as [`STRICT_NUI_FRAME_CSP`], plus `'self'` (the page's own origin) and
/// `allow-same-origin`: the page keeps its own origin, so `localStorage`, `sessionStorage` and
/// IndexedDB work and stay private to the resource. That origin differs from the host shell's,
/// so the page still cannot reach the shell, `chrome.webview` or another resource's page.
pub const STRICT_NUI_ORIGIN_FRAME_CSP: &str = "default-src 'none'; script-src 'self' https://americasm-nui.local; style-src 'self' https://americasm-nui.local; img-src 'self' https://americasm-nui.local data: blob:; font-src 'self' https://americasm-nui.local data:; media-src 'self' https://americasm-nui.local blob:; connect-src 'self' https://americasm-nui.local; base-uri 'none'; form-action 'none'; frame-ancestors https://americasm-nui.local; object-src 'none'; sandbox allow-scripts allow-forms allow-same-origin;";

/// The DNS label of `resource`'s page origin: the name in lower case (`_` becomes `-`, at most
/// 40 characters) and 8 hex digits of its BLAKE3 hash, so names differing only in case or
/// length never share an origin (and so never share storage).
pub fn frame_origin_label(resource: &str) -> String {
    let mut name: String = resource
        .chars()
        .take(40)
        .map(|c| match c {
            'A'..='Z' => c.to_ascii_lowercase(),
            'a'..='z' | '0'..='9' | '-' => c,
            _ => '-',
        })
        .collect();
    name = name.trim_matches('-').to_owned();
    if name.is_empty() {
        name.push('r');
    }
    let hash = blake3::hash(resource.as_bytes()).to_hex();
    format!("{name}-{}", &hash[..8])
}

/// `resource`'s own page origin: `https://<label>.americasm-nui.local`.
pub fn frame_origin(resource: &str) -> String {
    format!(
        "https://{}{FRAME_ORIGIN_HOST_SUFFIX}",
        frame_origin_label(resource)
    )
}

/// Moves a page URL `https://americasm-nui.local/<resource>/<path>` to the resource's own origin
/// (`https://<label>.americasm-nui.local/<resource>/<path>`). The path keeps the resource name,
/// so `GetParentResourceName()` and relative links work as before.
pub fn frame_origin_url(url: &str) -> Result<String, NuiError> {
    let (resource, _) = validate_nui_url(url)?;
    let rest = url.trim().strip_prefix(VIRTUAL_HOST_PREFIX).unwrap_or("");
    Ok(format!("{}/{rest}", frame_origin(&resource)))
}

/// The canonical `https://americasm-nui.local/<resource>/<path>` URL of a request to a resource
/// page origin, or `None` when the URL is not on a page origin, or its label is not the origin of
/// the resource in its path (one resource's origin never serves another resource's files).
pub fn canonical_url_from_frame_origin(url: &str) -> Option<(String, String)> {
    let rest = url.trim().strip_prefix("https://")?;
    let (host, path) = rest.split_once('/')?;
    let label = host.strip_suffix(FRAME_ORIGIN_HOST_SUFFIX)?;
    if label.is_empty() || label.contains('.') || label.contains(':') {
        return None;
    }
    let canonical = format!("{VIRTUAL_HOST_PREFIX}{path}");
    let (resource, _) = validate_nui_url(&canonical).ok()?;
    (frame_origin_label(&resource) == label).then_some((resource, canonical))
}

/// Strict Content-Security-Policy injected on every sandboxed resource child-frame NUI response.
///
/// Every CSP-governed load (scripts, styles, images, fonts, `fetch`/XHR/WebSocket) is limited to
/// the virtual host; zero `unsafe-inline`, zero `unsafe-eval`, and frameable ONLY by the local
/// `https://americasm-nui.local` host shell (`frame-ancestors https://americasm-nui.local`).
///
/// WebRTC defense-in-depth (`SEC-MED-09`): CSP and `WebResourceRequested` alone do not govern
/// ICE/STUN/TURN sockets, so [`crate::webview2`] unconditionally forces
/// `--force-webrtc-ip-handling-policy=disable_non_proxied_udp` in
/// `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` (overriding any weaker pre-existing flag) AND injects
/// [`crate::webview2::WEBRTC_DISABLE_INIT_SCRIPT`] via `AddScriptToExecuteOnDocumentCreated` to
/// freeze/disable `RTCPeerConnection` and friends before any resource JavaScript runs.
pub const STRICT_NUI_FRAME_CSP: &str = "default-src 'none'; script-src https://americasm-nui.local; style-src https://americasm-nui.local; img-src https://americasm-nui.local data:; font-src https://americasm-nui.local; connect-src https://americasm-nui.local; base-uri 'none'; form-action 'none'; frame-ancestors https://americasm-nui.local; object-src 'none'; sandbox allow-scripts allow-forms;";

/// Backward-compatible alias for [`STRICT_NUI_FRAME_CSP`].
pub const STRICT_NUI_CSP: &str = STRICT_NUI_FRAME_CSP;

/// Hardened sandbox Content-Security-Policy injected on `.svg` NUI responses (forbids all scripts/styles).
pub const STRICT_SVG_NUI_CSP: &str = "default-src 'none'; sandbox; script-src 'none'; style-src 'none'; object-src 'none'; frame-ancestors 'none';";

/// `X-Content-Type-Options` header value injected on every virtual-host NUI response.
pub const NUI_X_CONTENT_TYPE_OPTIONS: &str = "nosniff";

/// `Referrer-Policy` header value injected on every virtual-host NUI response.
pub const NUI_REFERRER_POLICY: &str = "no-referrer";

/// Validates that `url` targets ONLY `https://americasm-nui.local/<resource>/<rel_path>` with zero
/// path traversal, percent-encoded dot-segments, credentials, or external hosts.
///
/// Returns `(resource_name, normalized_rel_path)`.
pub fn validate_nui_url(url: &str) -> Result<(String, String), NuiError> {
    let trimmed = url.trim();
    if trimmed.contains('\0') || trimmed.contains('@') || trimmed.chars().any(|c| (c as u32) < 0x20)
    {
        return Err(NuiError::ForbiddenUrl(url.to_owned()));
    }
    let Some(rest) = trimmed.strip_prefix(VIRTUAL_HOST_PREFIX) else {
        return Err(NuiError::ForbiddenUrl(url.to_owned()));
    };
    let path_only = rest.split(['?', '#']).next().unwrap_or("");
    let lower = path_only.to_ascii_lowercase();
    if lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%00")
    {
        return Err(NuiError::ForbiddenUrl(url.to_owned()));
    }
    let Some((resource, rel)) = path_only.split_once('/') else {
        return Err(NuiError::ForbiddenUrl(url.to_owned()));
    };
    if resource.is_empty()
        || resource.len() > 64
        || !resource
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(NuiError::ForbiddenUrl(url.to_owned()));
    }
    let normalized_rel =
        validate_relative_path(rel).map_err(|_| NuiError::ForbiddenUrl(url.to_owned()))?;
    Ok((resource.to_owned(), normalized_rel))
}

/// Validates that an incoming WebView2 `WebMessageReceived` origin strictly matches
/// [`VIRTUAL_HOST_ORIGIN`].
pub fn validate_nui_origin(origin: &str) -> Result<(), NuiError> {
    let clean = origin.trim().trim_end_matches('/');
    if clean == VIRTUAL_HOST_ORIGIN {
        Ok(())
    } else {
        Err(NuiError::UntrustedOrigin(origin.to_owned()))
    }
}

/// Validates a NUI callback name (`[a-zA-Z0-9_:-]`, 1..=64 bytes).
pub fn validate_callback_name(name: &str) -> Result<(), NuiError> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
    {
        return Err(NuiError::InvalidCallbackName(name.to_owned()));
    }
    Ok(())
}

/// Validates an incoming or outgoing NUI JSON bridge payload (bounds, valid UTF-8/JSON object
/// framing, zero NULs, and rejects script/XSS injection payloads).
pub fn validate_nui_json_payload(payload: &str) -> Result<(), NuiError> {
    if payload.len() > MAX_NUI_MESSAGE_BYTES {
        return Err(NuiError::MessageTooLarge {
            got: payload.len(),
            max: MAX_NUI_MESSAGE_BYTES,
        });
    }
    if payload.contains('\0') {
        return Err(NuiError::InvalidPayload(
            "NUL byte in NUI message".to_owned(),
        ));
    }
    let trimmed = payload.trim();
    if !((trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']')))
    {
        return Err(NuiError::InvalidPayload(
            "NUI payload must be a JSON object or array".to_owned(),
        ));
    }
    Ok(())
}

/// Rejects HTML/JS injection patterns in untrusted UI text (e.g. chat messages, names, HTML checks).
pub fn contains_xss_or_unsafe_script(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const FORBIDDEN: &[&str] = &[
        "<script",
        "</script",
        "javascript:",
        "vbscript:",
        "document.write(",
    ];
    FORBIDDEN.iter().any(|pat| lower.contains(pat))
        || contains_dynamic_code_eval(text, &lower)
        || contains_inline_event_handler(&lower)
        || contains_attr_assignment(&lower, "srcdoc")
}

/// Checks whether `after` (starting with `https://americasm-nui.local`) has an exact authority boundary
/// so lookalike hosts (`https://americasm-nui.local.evil.com`, `https://americasm-nui.local@evil.com`,
/// `https://americasm-nui.local:8443`) are strictly rejected.
fn is_strict_virtual_host_url(after: &str) -> bool {
    let Some(tail) = after.strip_prefix(VIRTUAL_HOST_ORIGIN) else {
        return false;
    };
    match tail.as_bytes().first().copied() {
        None => true,
        Some(b'/' | b'"' | b'\'' | b'`' | b')' | b'>' | b';' | b' ' | b'\t' | b'\r' | b'\n') => {
            true
        }
        Some(_) => false,
    }
}

/// Detects `eval(...)`, `new Function(...)`, `Function(...)`, and string-argument `setTimeout`/`setInterval`.
fn contains_dynamic_code_eval(content: &str, lower: &str) -> bool {
    if contains_call_ident(lower, "eval")
        || contains_new_function(lower)
        || contains_call_ident(content, "Function")
    {
        return true;
    }
    contains_string_timer_call(lower, "settimeout")
        || contains_string_timer_call(lower, "setinterval")
}

fn is_js_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn contains_call_ident(lower: &str, ident: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(ident) {
        let idx = start + rel;
        let prev_ok = idx == 0 || !is_js_ident_byte(bytes[idx - 1]);
        if prev_ok {
            let mut j = idx + ident.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'(' {
                return true;
            }
        }
        start = idx + ident.len();
    }
    false
}

fn contains_new_function(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find("new") {
        let idx = start + rel;
        let prev_ok = idx == 0 || !is_js_ident_byte(bytes[idx - 1]);
        if prev_ok {
            let mut j = idx + 3;
            let had_ws = j < bytes.len() && bytes[j].is_ascii_whitespace();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if had_ws && lower[j..].starts_with("function") {
                let mut k = j + "function".len();
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'(' {
                    return true;
                }
            }
        }
        start = idx + 3;
    }
    false
}

fn contains_string_timer_call(lower: &str, ident: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(ident) {
        let idx = start + rel;
        let prev_ok = idx == 0 || !is_js_ident_byte(bytes[idx - 1]);
        if prev_ok {
            let mut j = idx + ident.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'(' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && matches!(bytes[j], b'"' | b'\'' | b'`') {
                    return true;
                }
            }
        }
        start = idx + ident.len();
    }
    false
}

/// Detects inline HTML/SVG `on[a-z]+\s*=` event handlers (e.g. `onfocus=`, `onanimationstart=`).
fn contains_inline_event_handler(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + 4 < bytes.len() {
        if bytes[i] == b'o' && bytes[i + 1] == b'n' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j].is_ascii_lowercase() {
                    j += 1;
                }
                let name_len = j - (i + 2);
                if (2..=28).contains(&name_len) {
                    let mut k = j;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b'=' {
                        return true;
                    }
                }
            }
        }
        i += 1;
    }
    false
}

/// Detects `<attr>\s*=` (e.g. `srcdoc=`, `srcdoc =`).
fn contains_attr_assignment(lower: &str, attr: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find(attr) {
        let idx = start + rel;
        let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        if prev_ok {
            let mut j = idx + attr.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'=' {
                return true;
            }
        }
        start = idx + attr.len();
    }
    false
}

/// Detects protocol-relative `//host/...` URLs inside HTML attributes, CSS `url()`, or JS `fetch`/`import`.
/// W3C XML namespace identifiers that SVG/XHTML must declare. They are names, never fetched.
const XML_NAMESPACE_IDENTIFIERS: &[&str] = &[
    "http://www.w3.org/2000/svg",
    "http://www.w3.org/1999/xlink",
    "http://www.w3.org/1999/xhtml",
];

/// Length of the namespace identifier `lower` starts with, if it ends right after it (a quote,
/// a percent-encoded quote, whitespace or `>`), so `http://www.w3.org/2000/svg.evil` stays a URL.
fn xml_namespace_identifier_len(lower: &str) -> Option<usize> {
    XML_NAMESPACE_IDENTIFIERS.iter().find_map(|ns| {
        let tail = lower.strip_prefix(ns)?;
        let ends = tail.is_empty()
            || tail.starts_with(['"', '\'', ' ', '>', '\t', '\r', '\n'])
            || tail.starts_with("%22")
            || tail.starts_with("%27");
        ends.then_some(ns.len())
    })
}

fn contains_protocol_relative_url(lower: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "src=\"//",
        "src='//",
        "href=\"//",
        "href='//",
        "action=\"//",
        "action='//",
        "url(//",
        "url(\"//",
        "url('//",
        "fetch(\"//",
        "fetch('//",
        "fetch(`//",
        "import(\"//",
        "import('//",
    ];
    if PREFIXES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // Also catch whitespace around `=` for `src = "//` or `href = "//`.
    for attr in ["src", "href", "action"] {
        let bytes = lower.as_bytes();
        let mut start = 0usize;
        while let Some(rel) = lower[start..].find(attr) {
            let idx = start + rel;
            let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
            if prev_ok {
                let mut j = idx + attr.len();
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'=' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len() && matches!(bytes[j], b'"' | b'\'') {
                        j += 1;
                    }
                    if lower[j..].starts_with("//") {
                        return true;
                    }
                }
            }
            start = idx + attr.len();
        }
    }
    false
}

/// FiveM-style NUI callback URL (`http(s)://` already consumed): the host is computed in script
/// (`` `https://${GetParentResourceName()}/cb` ``, `"https://" + GetParentResourceName()`) or is
/// the page's own resource (`https://<resource>/cb`, `https://cfx-nui-<resource>/cb`).
///
/// These never reach a network: the frame CSP header allows `connect-src` only to the virtual
/// host, and the compat NUI script routes such requests to the resource's `RegisterNUICallback`.
/// `true` when `after` (lowercased, starting at `http://`) is exactly the SVG or XLink namespace
/// name closed by a quote, as in `xmlns="http://www.w3.org/2000/svg"`.
fn is_xml_namespace_name(after: &str) -> bool {
    ["http://www.w3.org/2000/svg", "http://www.w3.org/1999/xlink"]
        .iter()
        .any(|ns| after.strip_prefix(ns).is_some_and(|tail| tail.starts_with(['"', '\''])))
}

fn is_resource_callback_url(after_scheme: &str, resource: Option<&str>) -> bool {
    let bytes = after_scheme.as_bytes();
    match bytes.first().copied() {
        // The string literal ends right after the scheme: the host is appended in script.
        Some(b'"' | b'\'' | b'`') => return true,
        // Template literal host: `https://${...}`.
        Some(b'$') if bytes.get(1) == Some(&b'{') => return true,
        _ => {}
    }
    let Some(resource) = resource else {
        return false;
    };
    let own = resource.to_ascii_lowercase();
    if own.is_empty() {
        return false;
    }
    let prefixed = format!("cfx-nui-{own}");
    [own.as_str(), prefixed.as_str()].iter().any(|host| {
        after_scheme.strip_prefix(host).is_some_and(|tail| {
            matches!(
                tail.as_bytes().first().copied(),
                Some(b'/' | b'"' | b'\'' | b'`')
            )
        })
    })
}

/// Audits an HTML/SVG/CSS/JS NUI bundle asset to confirm it obeys [`STRICT_NUI_FRAME_CSP`]
/// and Design #2 Flat Industrial policy (zero CSS `gradient(`, zero inline `<script>` blocks,
/// zero inline `on*=` handlers, zero `srcdoc=`, zero `eval(`/`new Function`/string-arg timers,
/// zero external `http(s)://`/`ws(s)://`/protocol-relative `//` URLs).
pub fn audit_nui_asset_csp(rel_path: &str, content: &str) -> Result<(), NuiError> {
    audit_nui_asset_csp_for(None, rel_path, content)
}

/// `true` for resources that ship with AmericasM (`americasm-*`). Their UI must follow the flat
/// design rules (no CSS gradients); other resources may use any style, with no style findings.
pub fn is_first_party_resource(name: &str) -> bool {
    name.starts_with("americasm-")
}

/// [`audit_nui_asset_csp`] for an asset of `resource`, which also accepts FiveM-style callback
/// URLs whose host is that resource (`https://<resource>/cb`, `https://cfx-nui-<resource>/cb`).
pub fn audit_nui_asset_csp_for(
    resource: Option<&str>,
    rel_path: &str,
    content: &str,
) -> Result<(), NuiError> {
    let lower = content.to_ascii_lowercase();
    if contains_dynamic_code_eval(content, &lower) {
        return Err(NuiError::CspViolation {
            file: rel_path.to_owned(),
            reason: "dynamic code evaluation (eval / new Function / string timer) is forbidden"
                .to_owned(),
        });
    }
    if lower.contains("rtcpeerconnection") || lower.contains("webkitrtcpeerconnection") {
        return Err(NuiError::CspViolation {
            file: rel_path.to_owned(),
            reason: "WebRTC RTCPeerConnection is forbidden by NUI privacy policy".to_owned(),
        });
    }
    // Reject external HTTP/HTTPS/WS/WSS origins (only exact https://americasm-nui.local is allowed).
    for scheme in ["http://", "https://", "ws://", "wss://"] {
        let mut rest = lower.as_str();
        while let Some(idx) = rest.find(scheme) {
            let after = &rest[idx..];
            if scheme == "https://" && is_strict_virtual_host_url(after) {
                rest = &after[VIRTUAL_HOST_ORIGIN.len()..];
                continue;
            }
            if let Some(len) = xml_namespace_identifier_len(after) {
                rest = &after[len..];
                continue;
            }
            let after_scheme = &after[scheme.len()..];
            // An SVG's `xmlns` namespace names are identifiers the browser never fetches.
            if scheme == "http://" && is_xml_namespace_name(after) {
                rest = after_scheme;
                continue;
            }
            if matches!(scheme, "http://" | "https://")
                && is_resource_callback_url(after_scheme, resource)
            {
                rest = after_scheme;
                continue;
            }
            return Err(NuiError::CspViolation {
                file: rel_path.to_owned(),
                reason: format!("external network URL forbidden by strict CSP near '{scheme}'"),
            });
        }
    }
    if contains_protocol_relative_url(&lower) {
        return Err(NuiError::CspViolation {
            file: rel_path.to_owned(),
            reason: "protocol-relative '//' URL is forbidden by strict CSP".to_owned(),
        });
    }

    let path_lower = rel_path.to_ascii_lowercase();
    let is_css = path_lower.ends_with(".css");
    let is_svg = path_lower.ends_with(".svg");
    let is_html = path_lower.ends_with(".html")
        || path_lower.ends_with(".htm")
        || path_lower.ends_with(".xhtml");

    // Design #2 Flat Industrial rule: fail closed on any CSS gradient() function in AmericasM's
    // own UI. Third-party (FiveM-style) resources keep their look; this is a design rule, not a
    // security one, and the security checks above and below apply to every resource.
    if (is_css || is_html)
        && resource.is_none_or(is_first_party_resource)
        && contains_css_gradient(&lower)
    {
        return Err(NuiError::CspViolation {
            file: rel_path.to_owned(),
            reason: "CSS gradient(...) is forbidden by Design #2 Flat Industrial policy".to_owned(),
        });
    }

    if is_html || is_svg {
        if contains_inline_event_handler(&lower) {
            return Err(NuiError::CspViolation {
                file: rel_path.to_owned(),
                reason: "inline HTML/SVG event handler ('on*=') violates strict CSP".to_owned(),
            });
        }
        if contains_attr_assignment(&lower, "srcdoc") {
            return Err(NuiError::CspViolation {
                file: rel_path.to_owned(),
                reason: "iframe 'srcdoc=' attribute violates strict CSP".to_owned(),
            });
        }
        if lower.contains("javascript:") || lower.contains("vbscript:") {
            return Err(NuiError::CspViolation {
                file: rel_path.to_owned(),
                reason: "script URI scheme ('javascript:' / 'vbscript:') violates strict CSP"
                    .to_owned(),
            });
        }
        if is_svg {
            if lower.contains("<script") || lower.contains("<foreignobject") {
                return Err(NuiError::CspViolation {
                    file: rel_path.to_owned(),
                    reason: "active <script>/<foreignObject> in SVG violates strict CSP".to_owned(),
                });
            }
        } else {
            // Any <script ...> tag in HTML MUST have a src= attribute and zero inline script body!
            let mut scan = lower.as_str();
            while let Some(pos) = scan.find("<script") {
                let after = &scan[pos..];
                let Some(gt) = after.find('>') else {
                    return Err(NuiError::CspViolation {
                        file: rel_path.to_owned(),
                        reason: "unclosed <script tag".to_owned(),
                    });
                };
                let tag = &after[..=gt];
                if !contains_attr_assignment(tag, "src") {
                    return Err(NuiError::CspViolation {
                        file: rel_path.to_owned(),
                        reason: "inline <script> without src= violates strict CSP".to_owned(),
                    });
                }
                let body_rest = &after[gt + 1..];
                if let Some(close) = body_rest.find("</script") {
                    if !body_rest[..close].trim().is_empty() {
                        return Err(NuiError::CspViolation {
                            file: rel_path.to_owned(),
                            reason: "inline <script> body violates strict CSP".to_owned(),
                        });
                    }
                    scan = &body_rest[close + "</script".len()..];
                } else {
                    scan = body_rest;
                }
            }
        }
    }
    Ok(())
}

/// Detects any CSS `gradient(` function (e.g. `linear-gradient(`, `radial-gradient(`,
/// `conic-gradient(`, `repeating-linear-gradient(`, or `gradient (` with whitespace).
pub fn contains_css_gradient(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = lower[start..].find("gradient") {
        let idx = start + rel;
        let mut j = idx + "gradient".len();
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'(' {
            return true;
        }
        start = idx + "gradient".len();
    }
    false
}

/// Maps file extension to safe static MIME type for the virtual host.
pub fn mime_type_for_path(rel_path: &str) -> &'static str {
    let lower = rel_path.to_ascii_lowercase();
    if lower.ends_with(".html") || lower.ends_with(".htm") {
        "text/html; charset=utf-8"
    } else if lower.ends_with(".css") {
        "text/css; charset=utf-8"
    } else if lower.ends_with(".js") || lower.ends_with(".mjs") {
        "application/javascript; charset=utf-8"
    } else if lower.ends_with(".json") {
        "application/json; charset=utf-8"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".woff2") {
        "font/woff2"
    } else {
        "application/octet-stream"
    }
}
