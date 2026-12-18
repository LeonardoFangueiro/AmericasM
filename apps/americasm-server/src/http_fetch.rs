//! Callback form of `PerformHttpRequest(url, cb, method, data, headers)`: one request with the
//! status, body and headers handed back to the script.
//!
//! Same protections as the queued webhooks (`webhook.rs`): host allowlist
//! (`webhook_allowed_hosts`, ports 80/443, `host:port` entries allow that port), post-DNS SSRF
//! check with the connect pinned to the checked address, no redirects, header and body rules,
//! off-tick I/O. On top of that the owner may list exact `host:port` private backends
//! (`private_backend_hosts`, e.g. `127.0.0.1:3000`) that may resolve to private or loopback
//! addresses; cloud metadata and link-local addresses are refused even then.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use americasm_scripting::{HttpBridge, HttpResponse};

use crate::webhook::{WebhookHandle, is_forbidden_webhook_ip, validate_webhook_request_parts};
use crate::websocket::{
    ParsedWsUrl, Resolver, Stream, connect_pinned, is_never_allowed_ip, parse_backend_url,
    system_resolve,
};

/// Largest response body handed to a script.
pub const HTTP_FETCH_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Requests one resource may have in flight.
pub const HTTP_FETCH_MAX_INFLIGHT_PER_RESOURCE: usize = 8;
/// Requests in flight across the server.
pub const HTTP_FETCH_MAX_INFLIGHT_TOTAL: usize = 32;
/// Whole-request time limit.
pub const HTTP_FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HEADER_BYTES: usize = 32 * 1024;

/// Parses and checks a callback-form request URL.
pub fn parse_fetch_url(
    url: &str,
    allowed: &[String],
    private_backends: &[String],
    ip_forbidden: fn(IpAddr) -> bool,
) -> Result<ParsedWsUrl, String> {
    if allowed.is_empty() && private_backends.is_empty() {
        return Err(
            "outbound HTTP is disabled (webhook_allowed_hosts and private_backend_hosts are empty)"
                .to_owned(),
        );
    }
    parse_backend_url(
        url,
        ("https://", "http://"),
        "HTTP",
        "webhook_allowed_hosts",
        allowed,
        private_backends,
        ip_forbidden,
    )
}

/// Off-tick HTTP client behind the callback form of `PerformHttpRequest`.
#[derive(Clone)]
pub struct HttpFetcher {
    allowed_hosts: Arc<Vec<String>>,
    private_backends: Arc<Vec<String>>,
    ip_forbidden: fn(IpAddr) -> bool,
    resolver: Arc<Resolver>,
    inflight: Arc<Mutex<HashMap<String, usize>>>,
}

impl HttpFetcher {
    pub fn new(allowed_hosts: Vec<String>, private_backends: Vec<String>) -> Self {
        Self {
            allowed_hosts: Arc::new(allowed_hosts),
            private_backends: Arc::new(private_backends),
            ip_forbidden: is_forbidden_webhook_ip,
            resolver: Arc::new(system_resolve),
            inflight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[cfg(test)]
    fn for_tests(allowed: Vec<String>, private: Vec<String>, ip_forbidden: fn(IpAddr) -> bool) -> Self {
        Self {
            ip_forbidden,
            ..Self::new(allowed, private)
        }
    }

    fn release(&self, resource: &str) {
        let mut m = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(n) = m.get_mut(resource) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(resource);
            }
        }
    }
}

impl HttpBridge for HttpFetcher {
    fn perform_request(
        &self,
        _resource: &str,
        _url: &str,
        _method: &str,
        _body: &str,
        _headers: &[(String, String)],
    ) -> Result<String, String> {
        Err("queued webhooks are not available here".to_owned())
    }

    fn request(
        &self,
        resource: &str,
        url: &str,
        method: &str,
        body: &str,
        headers: &[(String, String)],
        done: Box<dyn FnOnce(HttpResponse) + Send>,
    ) -> Result<(), String> {
        let parsed = parse_fetch_url(url, &self.allowed_hosts, &self.private_backends, self.ip_forbidden)?;
        let method = validate_webhook_request_parts(method, body, headers)?;
        {
            let mut m = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
            if m.values().sum::<usize>() >= HTTP_FETCH_MAX_INFLIGHT_TOTAL {
                return Err(format!(
                    "too many HTTP requests in flight on this server (max {HTTP_FETCH_MAX_INFLIGHT_TOTAL})"
                ));
            }
            let n = m.entry(resource.to_owned()).or_insert(0);
            if *n >= HTTP_FETCH_MAX_INFLIGHT_PER_RESOURCE {
                return Err(format!(
                    "too many HTTP requests in flight for this resource (max {HTTP_FETCH_MAX_INFLIGHT_PER_RESOURCE})"
                ));
            }
            *n += 1;
        }
        let me = self.clone();
        let res = resource.to_owned();
        let body = body.to_owned();
        let headers = headers.to_vec();
        let spawned = std::thread::Builder::new()
            .name("http-fetch".to_owned())
            .spawn(move || {
                let resp = match fetch(&me, &parsed, &method, &body, &headers) {
                    Ok(r) => r,
                    Err(error) => {
                        tracing::warn!(resource = %res, host = %parsed.host, %error, "PerformHttpRequest failed");
                        HttpResponse {
                            error: Some(error),
                            ..HttpResponse::default()
                        }
                    }
                };
                me.release(&res);
                done(resp);
            });
        if let Err(err) = spawned {
            self.release(resource);
            return Err(format!("could not start HTTP request thread: {err}"));
        }
        Ok(())
    }
}

fn fetch(
    f: &HttpFetcher,
    p: &ParsedWsUrl,
    method: &str,
    body: &str,
    headers: &[(String, String)],
) -> Result<HttpResponse, String> {
    let deadline = Instant::now() + HTTP_FETCH_TIMEOUT;
    let guard = if p.private { is_never_allowed_ip } else { f.ip_forbidden };
    let mut stream = connect_pinned(&*f.resolver, guard, &p.host, p.port, p.tls)?;
    let default_port = if p.tls { 443 } else { 80 };
    let host = if p.host.contains(':') {
        format!("[{}]", p.host)
    } else {
        p.host.clone()
    };
    let host_hdr = if p.port == default_port {
        host
    } else {
        format!("{host}:{}", p.port)
    };
    let mut req = format!(
        "{method} {} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: AmericasM-Server\r\n\
         Connection: close\r\nAccept-Encoding: identity\r\nContent-Length: {}\r\n",
        p.path_and_query,
        body.len()
    );
    let mut has_ct = false;
    for (k, v) in headers {
        has_ct |= k.eq_ignore_ascii_case("content-type");
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_ct && !body.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("HTTP write failed: {e}"))?;
    read_response(&mut stream, deadline)
}

/// Reads and decodes one HTTP/1.1 response (Content-Length, chunked or until close).
fn read_response(stream: &mut Stream, deadline: Instant) -> Result<HttpResponse, String> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let mut head: Option<(u16, Vec<(String, String)>, usize, Framing)> = None;
    let mut eof = false;
    loop {
        if head.is_none()
            && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
        {
            let (status, hdrs) = parse_head(&buf[..pos])?;
            let framing = framing_of(status, &hdrs)?;
            head = Some((status, hdrs, pos + 4, framing));
        }
        if let Some((status, hdrs, start, framing)) = &head {
            let body = &buf[*start..];
            let decoded = match framing {
                Framing::Length(n) => (body.len() >= *n).then(|| body[..*n].to_vec()),
                Framing::Chunked => decode_chunked(body)?,
                Framing::Close => eof.then(|| body.to_vec()),
            };
            if let Some(body) = decoded {
                return Ok(HttpResponse {
                    status: *status,
                    body,
                    headers: hdrs.clone(),
                    error: (*status >= 400).then(|| format!("HTTP {status}")),
                });
            }
            if eof {
                return Err("connection closed before the full response arrived".to_owned());
            }
            if body.len() > HTTP_FETCH_MAX_RESPONSE_BYTES + 64 * 1024 {
                return Err(format!(
                    "response body is larger than {HTTP_FETCH_MAX_RESPONSE_BYTES} bytes"
                ));
            }
        } else if eof {
            return Err("connection closed before an HTTP response arrived".to_owned());
        } else if buf.len() > MAX_HEADER_BYTES {
            return Err("response headers too large".to_owned());
        }
        if Instant::now() > deadline {
            return Err("HTTP request timed out".to_owned());
        }
        match stream.read(&mut chunk) {
            Ok(0) => eof = true,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            // A TLS peer that closes without close_notify still ended the response.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => eof = true,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                return Err("HTTP request timed out".to_owned());
            }
            Err(e) => return Err(format!("HTTP read failed: {e}")),
        }
    }
}

enum Framing {
    Length(usize),
    Chunked,
    Close,
}

fn parse_head(raw: &[u8]) -> Result<(u16, Vec<(String, String)>), String> {
    let text = String::from_utf8_lossy(raw);
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().unwrap_or_default();
    let status = parts
        .next()
        .and_then(|c| c.parse::<u16>().ok())
        .filter(|_| proto.starts_with("HTTP/1."))
        .ok_or_else(|| "malformed HTTP status line".to_owned())?;
    let mut hdrs: Vec<(String, String)> = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let (k, v) = (k.trim().to_owned(), v.trim().to_owned());
            if let Some(existing) = hdrs.iter_mut().find(|(ek, _)| ek.eq_ignore_ascii_case(&k)) {
                existing.1.push_str(", ");
                existing.1.push_str(&v);
            } else if hdrs.len() < 64 {
                hdrs.push((k, v));
            }
        }
    }
    Ok((status, hdrs))
}

fn framing_of(status: u16, hdrs: &[(String, String)]) -> Result<Framing, String> {
    if status == 204 || status == 304 || (100..200).contains(&status) {
        return Ok(Framing::Length(0));
    }
    let get = |name: &str| {
        hdrs.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    if get("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        return Ok(Framing::Chunked);
    }
    if let Some(len) = get("content-length") {
        let n = len
            .parse::<usize>()
            .map_err(|_| "invalid Content-Length".to_owned())?;
        if n > HTTP_FETCH_MAX_RESPONSE_BYTES {
            return Err(format!(
                "response body is larger than {HTTP_FETCH_MAX_RESPONSE_BYTES} bytes"
            ));
        }
        return Ok(Framing::Length(n));
    }
    Ok(Framing::Close)
}

/// Decodes a chunked body. `Ok(None)` = not complete yet.
fn decode_chunked(mut data: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    loop {
        let Some(eol) = data.windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let size_txt = String::from_utf8_lossy(&data[..eol]);
        let size_hex = size_txt.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| "malformed chunked response".to_owned())?;
        data = &data[eol + 2..];
        if size == 0 {
            return Ok(Some(out));
        }
        if size > HTTP_FETCH_MAX_RESPONSE_BYTES - out.len() {
            return Err(format!(
                "response body is larger than {HTTP_FETCH_MAX_RESPONSE_BYTES} bytes"
            ));
        }
        if data.len() < size + 2 {
            return Ok(None);
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size + 2..];
    }
}

/// The server's [`HttpBridge`]: queued webhooks plus the callback form.
pub struct ServerHttpBridge {
    pub webhook: WebhookHandle,
    pub fetch: HttpFetcher,
}

impl HttpBridge for ServerHttpBridge {
    fn perform_request(
        &self,
        resource: &str,
        url: &str,
        method: &str,
        body: &str,
        headers: &[(String, String)],
    ) -> Result<String, String> {
        self.webhook
            .perform_request(resource, url, method, body, headers)
    }

    fn request(
        &self,
        resource: &str,
        url: &str,
        method: &str,
        body: &str,
        headers: &[(String, String)],
        done: Box<dyn FnOnce(HttpResponse) + Send>,
    ) -> Result<(), String> {
        self.fetch
            .request(resource, url, method, body, headers, done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;

    #[test]
    fn a_huge_chunk_size_after_a_chunk_is_an_error_not_a_panic() {
        assert!(decode_chunked(b"1\r\nA\r\nffffffffffffffff\r\nX").is_err());
    }

    fn allow_all(_: IpAddr) -> bool {
        false
    }

    /// One-shot backend that records the request and answers with `reply`.
    fn backend(reply: &'static [u8]) -> (u16, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let h = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 4096];
            while !String::from_utf8_lossy(&req).contains("\r\n\r\n") {
                let n = s.read(&mut b).unwrap();
                req.extend_from_slice(&b[..n]);
            }
            let text = String::from_utf8_lossy(&req).into_owned();
            let want = text
                .lines()
                .find_map(|l| l.strip_prefix("Content-Length: "))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut full = req;
            while full.len() < text.find("\r\n\r\n").unwrap() + 4 + want {
                let n = s.read(&mut b).unwrap();
                full.extend_from_slice(&b[..n]);
            }
            s.write_all(reply).unwrap();
            // Keep the socket open: the client must stop at Content-Length / last chunk.
            std::thread::sleep(Duration::from_millis(300));
            String::from_utf8_lossy(&full).into_owned()
        });
        (port, h)
    }

    fn run(f: &HttpFetcher, url: &str, method: &str, body: &str, hdrs: &[(String, String)]) -> HttpResponse {
        let (tx, rx) = mpsc::channel();
        f.request("rp", url, method, body, hdrs, Box::new(move |r| tx.send(r).unwrap()))
            .unwrap();
        rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    #[test]
    fn returns_status_body_and_headers_and_sends_custom_headers() {
        let (port, server) = backend(
            b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nX-Core: 1\r\nContent-Length: 11\r\n\r\n{\"ok\":true}",
        );
        let f = HttpFetcher::for_tests(Vec::new(), vec![format!("127.0.0.1:{port}")], is_forbidden_webhook_ip);
        let hdrs = vec![("Authorization".to_owned(), "Bearer abc".to_owned())];
        let r = run(&f, &format!("http://127.0.0.1:{port}/api/players?x=1"), "POST", "{\"a\":1}", &hdrs);
        assert_eq!(r.status, 201);
        assert_eq!(r.body, b"{\"ok\":true}");
        assert!(r.error.is_none());
        assert!(r.headers.contains(&("X-Core".to_owned(), "1".to_owned())));
        let req = server.join().unwrap();
        assert!(req.starts_with("POST /api/players?x=1 HTTP/1.1\r\n"), "{req}");
        assert!(req.contains("Authorization: Bearer abc\r\n"));
        assert!(req.contains("Content-Type: application/json\r\n"));
        assert!(req.ends_with("{\"a\":1}"));
    }

    #[test]
    fn decodes_chunked_bodies_and_reports_http_errors() {
        let (port, _server) = backend(
            b"HTTP/1.1 404 Not Found\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nnope\r\n3\r\n!!!\r\n0\r\n\r\n",
        );
        let f = HttpFetcher::for_tests(Vec::new(), vec![format!("localhost:{port}")], is_forbidden_webhook_ip);
        let r = run(&f, &format!("http://localhost:{port}/"), "GET", "", &[]);
        assert_eq!((r.status, r.body.as_slice()), (404, b"nope!!!".as_slice()));
        assert_eq!(r.error.as_deref(), Some("HTTP 404"));
    }

    #[test]
    fn private_backends_need_an_exact_host_and_port_entry() {
        let (port, _server) = backend(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        // Loopback without an entry is refused before any connect.
        let f = HttpFetcher::new(vec!["127.0.0.1".to_owned()], Vec::new());
        let err = f
            .request("rp", &format!("http://127.0.0.1:{port}/"), "GET", "", &[], Box::new(|_| {}))
            .unwrap_err();
        assert!(err.contains("SSRF") || err.contains("not in"), "{err}");
        // Another port on the same host is not covered.
        let f = HttpFetcher::new(Vec::new(), vec![format!("127.0.0.1:{}", port.wrapping_add(1))]);
        assert!(f
            .request("rp", &format!("http://127.0.0.1:{port}/"), "GET", "", &[], Box::new(|_| {}))
            .is_err());
        // Metadata is refused even when listed.
        let f = HttpFetcher::new(Vec::new(), vec!["169.254.169.254:80".to_owned()]);
        let err = f
            .request("rp", "http://169.254.169.254/latest/meta-data", "GET", "", &[], Box::new(|_| {}))
            .unwrap_err();
        assert!(err.contains("SSRF"), "{err}");
        // With the exact entry it works.
        let f = HttpFetcher::new(Vec::new(), vec![format!("127.0.0.1:{port}")]);
        assert_eq!(run(&f, &format!("http://127.0.0.1:{port}/"), "GET", "", &[]).status, 200);
    }

    #[test]
    fn public_hosts_keep_the_post_dns_guard() {
        let f = HttpFetcher {
            resolver: Arc::new(|_: &str, port: u16| Ok(vec![std::net::SocketAddr::from(([192, 168, 1, 9], port))])),
            ..HttpFetcher::new(vec!["api.example.com".to_owned()], Vec::new())
        };
        let r = run(&f, "https://api.example.com/x", "GET", "", &[]);
        assert_eq!(r.status, 0);
        assert!(r.error.unwrap().contains("SSRF"));
    }

    #[test]
    fn never_allowed_covers_metadata_and_link_local() {
        for ip in ["169.254.169.254", "0.0.0.0", "100.100.100.200", "fe80::1", "::ffff:169.254.1.1", "fd00:ec2::254", "224.0.0.1"] {
            assert!(is_never_allowed_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["127.0.0.1", "10.0.0.5", "192.168.1.2", "::1", "fd12::1"] {
            assert!(!is_never_allowed_ip(ip.parse().unwrap()), "{ip}");
        }
        let _ = allow_all;
    }

    #[test]
    fn inflight_cap_per_resource() {
        // The resolver holds every request in flight until the test opens the gate, so the slots
        // stay taken however long the test thread is paused (capped so a failure cannot hang).
        let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let resolver_gate = Arc::clone(&gate);
        let f = HttpFetcher {
            resolver: Arc::new(move |_: &str, _| {
                let (open, cv) = &*resolver_gate;
                let guard = open.lock().unwrap_or_else(|p| p.into_inner());
                let _ = cv.wait_timeout_while(guard, Duration::from_secs(60), |open| !*open);
                Err("no dns".to_owned())
            }),
            ..HttpFetcher::new(vec!["api.example.com".to_owned()], Vec::new())
        };
        for _ in 0..HTTP_FETCH_MAX_INFLIGHT_PER_RESOURCE {
            f.request(
                "rp",
                "https://api.example.com/",
                "GET",
                "",
                &[],
                Box::new(|_| {}),
            )
            .unwrap();
        }
        assert!(
            f.request(
                "rp",
                "https://api.example.com/",
                "GET",
                "",
                &[],
                Box::new(|_| {})
            )
            .is_err()
        );
        assert!(
            f.request(
                "other",
                "https://api.example.com/",
                "GET",
                "",
                &[],
                Box::new(|_| {})
            )
            .is_ok()
        );
        *gate.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
        gate.1.notify_all();
    }
}
