//! Native Windows WinHTTP HTTPS client for the AmericasM signed auto-updater.
//!
//! Security guarantees:
//! - Strictly HTTPS-only (`WINHTTP_FLAG_SECURE`), zero certificate-ignore flags.
//! - Strict host allowlist enforced on the initial URL AND every single HTTP redirect hop
//!   (auto-redirects are disabled in WinHTTP so a redirect can never escape the allowlist or
//!   downgrade to `http://`).
//! - Bounded response size (`max_bytes`) and timeouts on every request.
//! - RAII `WinHttpGuard` ensures every WinHTTP handle is closed on all return paths.

#![allow(unsafe_code)]

use std::time::Duration;

use crate::InstallerError;

/// Default allowed host for GitHub Releases API metadata requests.
pub const GITHUB_API_ALLOWED_HOSTS: &[&str] = &["api.github.com"];

/// Strict HTTPS host allowlist for GitHub Releases asset downloads and redirects.
pub const GITHUB_ASSET_ALLOWED_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// User-Agent sent to GitHub Releases API (GitHub rejects requests without a User-Agent).
pub const UPDATER_USER_AGENT: &str = "AmericasM-Updater";

/// Parsed and validated `https://` URL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedHttpsUrl {
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

/// Validates that `url` is strictly `https://`, contains no control/whitespace/userinfo injection,
/// and targets one of `allowed_hosts` (exact case-insensitive host match).
pub fn validate_allowed_https_url(
    url: &str,
    allowed_hosts: &[&str],
) -> Result<ParsedHttpsUrl, InstallerError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(InstallerError::Manifest("URL is empty".to_owned()));
    }
    if trimmed
        .bytes()
        .any(|b| b < 0x20 || b == 0x7f || b.is_ascii_whitespace())
    {
        return Err(InstallerError::Manifest(
            "URL contains forbidden control or whitespace character".to_owned(),
        ));
    }
    if !trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return Err(InstallerError::Manifest(format!(
            "refusing non-HTTPS URL '{trimmed}'"
        )));
    }
    let rest = &trimmed[8..];
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => {
            let p = &rest[idx..];
            let p_no_frag = p.split('#').next().unwrap_or(p);
            (&rest[..idx], p_no_frag.to_owned())
        }
        None => {
            let a = rest.split('#').next().unwrap_or(rest);
            (a, "/".to_owned())
        }
    };
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('?')
        || authority.contains('\\')
    {
        return Err(InstallerError::Manifest(format!(
            "invalid HTTPS authority in URL '{trimmed}'"
        )));
    }
    let (host, port) = if let Some(after_open) = authority.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return Err(InstallerError::Manifest(
                "unterminated IPv6 host".to_owned(),
            ));
        };
        let port = if tail.is_empty() {
            443
        } else if let Some(p) = tail.strip_prefix(':') {
            p.parse::<u16>()
                .ok()
                .filter(|&v| v != 0)
                .ok_or_else(|| InstallerError::Manifest(format!("invalid port '{p}'")))?
        } else {
            return Err(InstallerError::Manifest(format!(
                "invalid IPv6 authority '{authority}'"
            )));
        };
        (ipv6.to_ascii_lowercase(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        if h.is_empty() || h.contains(':') {
            return Err(InstallerError::Manifest(format!(
                "invalid host in authority '{authority}'"
            )));
        }
        let port = p
            .parse::<u16>()
            .ok()
            .filter(|&v| v != 0)
            .ok_or_else(|| InstallerError::Manifest(format!("invalid port '{p}'")))?;
        (h.to_ascii_lowercase(), port)
    } else {
        (authority.to_ascii_lowercase(), 443)
    };

    if host.is_empty() {
        return Err(InstallerError::Manifest("HTTPS host is empty".to_owned()));
    }
    if !allowed_hosts
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        return Err(InstallerError::Manifest(format!(
            "refusing disallowed download host '{host}'"
        )));
    }
    Ok(ParsedHttpsUrl {
        host,
        port,
        path_and_query,
    })
}

/// Fetches bytes over strict TLS HTTPS using native Windows WinHTTP, validating the initial URL
/// and every redirect hop against `allowed_hosts` and enforcing `max_bytes`.
#[cfg(windows)]
pub fn https_get_bytes(
    initial_url: &str,
    allowed_hosts: &[&str],
    accept_header: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, InstallerError> {
    use std::ffi::c_void;

    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
    const WINHTTP_OPTION_REDIRECT_POLICY_NEVER: u32 = 0;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_LOCATION: u32 = 33;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const MAX_REDIRECTS: usize = 5;

    #[link(name = "winhttp")]
    unsafe extern "system" {
        fn WinHttpOpen(
            agent: *const u16,
            access_type: u32,
            proxy: *const u16,
            proxy_bypass: *const u16,
            flags: u32,
        ) -> *mut c_void;
        fn WinHttpSetTimeouts(
            handle: *mut c_void,
            resolve_ms: i32,
            connect_ms: i32,
            send_ms: i32,
            receive_ms: i32,
        ) -> i32;
        fn WinHttpSetOption(
            handle: *mut c_void,
            option: u32,
            buffer: *const c_void,
            buffer_len: u32,
        ) -> i32;
        fn WinHttpConnect(
            session: *mut c_void,
            server_name: *const u16,
            server_port: u16,
            reserved: u32,
        ) -> *mut c_void;
        fn WinHttpOpenRequest(
            connect: *mut c_void,
            verb: *const u16,
            object_name: *const u16,
            version: *const u16,
            referrer: *const u16,
            accept_types: *const *const u16,
            flags: u32,
        ) -> *mut c_void;
        fn WinHttpSendRequest(
            request: *mut c_void,
            headers: *const u16,
            headers_len: u32,
            optional: *mut c_void,
            optional_len: u32,
            total_len: u32,
            context: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(request: *mut c_void, reserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(
            request: *mut c_void,
            info_level: u32,
            name: *const u16,
            buffer: *mut c_void,
            buffer_len: *mut u32,
            index: *mut u32,
        ) -> i32;
        fn WinHttpReadData(
            request: *mut c_void,
            buffer: *mut c_void,
            bytes_to_read: u32,
            bytes_read: *mut u32,
        ) -> i32;
        fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
    }

    struct WinHttpGuard(*mut c_void);
    impl Drop for WinHttpGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: handle exclusively owned by this guard.
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let agent_w = to_wide(UPDATER_USER_AGENT);
    let verb_w = to_wide("GET");
    let headers_w = to_wide(&format!("Accept: {accept_header}\r\n"));
    let timeout_ms = timeout.as_millis().clamp(1_000, 60_000) as i32;

    // SAFETY: all wide strings are NUL-terminated; every WinHTTP handle is wrapped in WinHttpGuard.
    unsafe {
        let session = WinHttpOpen(
            agent_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if session.is_null() {
            return Err(InstallerError::Manifest("WinHttpOpen failed".to_owned()));
        }
        let session = WinHttpGuard(session);
        let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let mut current_url = initial_url.to_owned();
        for _hop in 0..=MAX_REDIRECTS {
            let parsed = validate_allowed_https_url(&current_url, allowed_hosts)?;
            let host_w = to_wide(&parsed.host);
            let path_w = to_wide(&parsed.path_and_query);

            let connect = WinHttpConnect(session.0, host_w.as_ptr(), parsed.port, 0);
            if connect.is_null() {
                return Err(InstallerError::Manifest(format!(
                    "WinHttpConnect failed for {}:{}",
                    parsed.host, parsed.port
                )));
            }
            let connect = WinHttpGuard(connect);

            let request = WinHttpOpenRequest(
                connect.0,
                verb_w.as_ptr(),
                path_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                WINHTTP_FLAG_SECURE,
            );
            if request.is_null() {
                return Err(InstallerError::Manifest(
                    "WinHttpOpenRequest failed".to_owned(),
                ));
            }
            let request = WinHttpGuard(request);

            // Disable automatic redirects so EVERY redirect target is validated against `allowed_hosts`.
            let never_redirect: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
            let _ = WinHttpSetOption(
                request.0,
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&raw const never_redirect).cast::<c_void>(),
                std::mem::size_of::<u32>() as u32,
            );

            if WinHttpSendRequest(
                request.0,
                headers_w.as_ptr(),
                u32::MAX,
                std::ptr::null_mut(),
                0,
                0,
                0,
            ) == 0
            {
                return Err(InstallerError::Manifest(format!(
                    "HTTPS request failed for {}",
                    parsed.host
                )));
            }
            if WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0 {
                return Err(InstallerError::Manifest(format!(
                    "HTTPS response failed for {}",
                    parsed.host
                )));
            }

            let mut status_code: u32 = 0;
            let mut status_len = std::mem::size_of::<u32>() as u32;
            if WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                std::ptr::null(),
                (&raw mut status_code).cast::<c_void>(),
                &raw mut status_len,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(InstallerError::Manifest(
                    "failed to query HTTPS status code".to_owned(),
                ));
            }

            if matches!(status_code, 301 | 302 | 303 | 307 | 308) {
                let mut loc_bytes: u32 = 0;
                let _ = WinHttpQueryHeaders(
                    request.0,
                    WINHTTP_QUERY_LOCATION,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    &raw mut loc_bytes,
                    std::ptr::null_mut(),
                );
                if loc_bytes == 0 || loc_bytes > 16 * 1024 {
                    return Err(InstallerError::Manifest(format!(
                        "HTTPS redirect {status_code} missing or oversized Location header"
                    )));
                }
                let mut loc_buf = vec![0u16; (loc_bytes as usize).div_ceil(2)];
                let mut actual_bytes = (loc_buf.len() * 2) as u32;
                if WinHttpQueryHeaders(
                    request.0,
                    WINHTTP_QUERY_LOCATION,
                    std::ptr::null(),
                    loc_buf.as_mut_ptr().cast::<c_void>(),
                    &raw mut actual_bytes,
                    std::ptr::null_mut(),
                ) == 0
                {
                    return Err(InstallerError::Manifest(
                        "failed to read HTTPS redirect Location header".to_owned(),
                    ));
                }
                let wlen = (actual_bytes as usize / 2).min(loc_buf.len());
                let trimmed_slice = match loc_buf[..wlen].iter().position(|&c| c == 0) {
                    Some(nul) => &loc_buf[..nul],
                    None => &loc_buf[..wlen],
                };
                current_url = String::from_utf16_lossy(trimmed_slice);
                continue;
            }

            if status_code != 200 {
                return Err(InstallerError::Manifest(format!(
                    "HTTPS endpoint returned HTTP {status_code}"
                )));
            }

            let mut body = Vec::new();
            let mut chunk = [0u8; 16 * 1024];
            loop {
                let mut read: u32 = 0;
                if WinHttpReadData(
                    request.0,
                    chunk.as_mut_ptr().cast::<c_void>(),
                    chunk.len() as u32,
                    &raw mut read,
                ) == 0
                {
                    return Err(InstallerError::Manifest(
                        "HTTPS body read failed".to_owned(),
                    ));
                }
                if read == 0 {
                    break;
                }
                if body.len().saturating_add(read as usize) > max_bytes {
                    return Err(InstallerError::Manifest(format!(
                        "HTTPS response exceeded {max_bytes} byte limit"
                    )));
                }
                body.extend_from_slice(&chunk[..read as usize]);
            }
            return Ok(body);
        }

        Err(InstallerError::Manifest(
            "too many HTTPS redirects".to_owned(),
        ))
    }
}

#[cfg(not(windows))]
pub fn https_get_bytes(
    initial_url: &str,
    allowed_hosts: &[&str],
    _accept_header: &str,
    _max_bytes: usize,
    _timeout: Duration,
) -> Result<Vec<u8>, InstallerError> {
    let _ = validate_allowed_https_url(initial_url, allowed_hosts)?;
    Err(InstallerError::Manifest(
        "native WinHTTP HTTPS fetch requires Windows".to_owned(),
    ))
}

/// Sends `body` as `application/json` with HTTPS POST to `url` (host must be in `allowed_hosts`)
/// and returns the response body. Redirects are refused; only 200, 201 and 202 count as success.
#[cfg(windows)]
pub fn https_post_json(
    url: &str,
    allowed_hosts: &[&str],
    body: &[u8],
    timeout: Duration,
) -> Result<Vec<u8>, InstallerError> {
    use std::ffi::c_void;

    const WINHTTP_ACCESS_TYPE_DEFAULT_PROXY: u32 = 0;
    const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
    const WINHTTP_OPTION_REDIRECT_POLICY: u32 = 88;
    const WINHTTP_OPTION_REDIRECT_POLICY_NEVER: u32 = 0;
    const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
    const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
    const MAX_RESPONSE: usize = 64 * 1024;

    #[link(name = "winhttp")]
    unsafe extern "system" {
        fn WinHttpOpen(
            agent: *const u16,
            access_type: u32,
            proxy: *const u16,
            proxy_bypass: *const u16,
            flags: u32,
        ) -> *mut c_void;
        fn WinHttpSetTimeouts(
            handle: *mut c_void,
            resolve_ms: i32,
            connect_ms: i32,
            send_ms: i32,
            receive_ms: i32,
        ) -> i32;
        fn WinHttpSetOption(
            handle: *mut c_void,
            option: u32,
            buffer: *const c_void,
            buffer_len: u32,
        ) -> i32;
        fn WinHttpConnect(
            session: *mut c_void,
            server_name: *const u16,
            server_port: u16,
            reserved: u32,
        ) -> *mut c_void;
        fn WinHttpOpenRequest(
            connect: *mut c_void,
            verb: *const u16,
            object_name: *const u16,
            version: *const u16,
            referrer: *const u16,
            accept_types: *const *const u16,
            flags: u32,
        ) -> *mut c_void;
        fn WinHttpSendRequest(
            request: *mut c_void,
            headers: *const u16,
            headers_len: u32,
            optional: *mut c_void,
            optional_len: u32,
            total_len: u32,
            context: usize,
        ) -> i32;
        fn WinHttpReceiveResponse(request: *mut c_void, reserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(
            request: *mut c_void,
            info_level: u32,
            name: *const u16,
            buffer: *mut c_void,
            buffer_len: *mut u32,
            index: *mut u32,
        ) -> i32;
        fn WinHttpReadData(
            request: *mut c_void,
            buffer: *mut c_void,
            bytes_to_read: u32,
            bytes_read: *mut u32,
        ) -> i32;
        fn WinHttpCloseHandle(handle: *mut c_void) -> i32;
    }

    struct Guard(*mut c_void);
    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: handle exclusively owned by this guard.
                unsafe {
                    WinHttpCloseHandle(self.0);
                }
            }
        }
    }

    let parsed = validate_allowed_https_url(url, allowed_hosts)?;
    let len = u32::try_from(body.len())
        .map_err(|_| InstallerError::Manifest("request body too large".to_owned()))?;
    let to_wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain(std::iter::once(0)).collect() };
    let agent_w = to_wide("AmericasM-Launcher");
    let verb_w = to_wide("POST");
    let headers_w = to_wide("Content-Type: application/json\r\nAccept: application/json\r\n");
    let host_w = to_wide(&parsed.host);
    let path_w = to_wide(&parsed.path_and_query);
    let timeout_ms = timeout.as_millis().clamp(1_000, 60_000) as i32;
    let mut body_copy = body.to_vec();

    // SAFETY: all wide strings are NUL-terminated; every handle is wrapped in Guard; the body
    // buffer outlives the synchronous send.
    unsafe {
        let session = Guard(WinHttpOpen(
            agent_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        ));
        if session.0.is_null() {
            return Err(InstallerError::Manifest("WinHttpOpen failed".to_owned()));
        }
        let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
        let connect = Guard(WinHttpConnect(session.0, host_w.as_ptr(), parsed.port, 0));
        if connect.0.is_null() {
            return Err(InstallerError::Manifest(format!(
                "couldn't connect to {}",
                parsed.host
            )));
        }
        let request = Guard(WinHttpOpenRequest(
            connect.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        ));
        if request.0.is_null() {
            return Err(InstallerError::Manifest(
                "WinHttpOpenRequest failed".to_owned(),
            ));
        }
        let never: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        let _ = WinHttpSetOption(
            request.0,
            WINHTTP_OPTION_REDIRECT_POLICY,
            (&raw const never).cast::<c_void>(),
            std::mem::size_of::<u32>() as u32,
        );
        if WinHttpSendRequest(
            request.0,
            headers_w.as_ptr(),
            u32::MAX,
            body_copy.as_mut_ptr().cast::<c_void>(),
            len,
            len,
            0,
        ) == 0
        {
            return Err(InstallerError::Manifest(format!(
                "HTTPS request failed for {}",
                parsed.host
            )));
        }
        if WinHttpReceiveResponse(request.0, std::ptr::null_mut()) == 0 {
            return Err(InstallerError::Manifest(format!(
                "no HTTPS response from {}",
                parsed.host
            )));
        }
        let mut status: u32 = 0;
        let mut status_len = std::mem::size_of::<u32>() as u32;
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            (&raw mut status).cast::<c_void>(),
            &raw mut status_len,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(InstallerError::Manifest(
                "failed to query HTTPS status code".to_owned(),
            ));
        }
        if !matches!(status, 200..=202) {
            return Err(InstallerError::Manifest(format!(
                "{} answered HTTP {status}",
                parsed.host
            )));
        }
        let mut out = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let mut read: u32 = 0;
            if WinHttpReadData(
                request.0,
                chunk.as_mut_ptr().cast::<c_void>(),
                chunk.len() as u32,
                &raw mut read,
            ) == 0
                || read == 0
            {
                break;
            }
            if out.len() + read as usize > MAX_RESPONSE {
                break;
            }
            out.extend_from_slice(&chunk[..read as usize]);
        }
        Ok(out)
    }
}

#[cfg(not(windows))]
pub fn https_post_json(
    url: &str,
    allowed_hosts: &[&str],
    _body: &[u8],
    _timeout: Duration,
) -> Result<Vec<u8>, InstallerError> {
    let _ = validate_allowed_https_url(url, allowed_hosts)?;
    Err(InstallerError::Manifest(
        "native WinHTTP HTTPS POST requires Windows".to_owned(),
    ))
}
