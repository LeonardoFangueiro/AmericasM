//! SSRF-safe, rate-limited, off-tick outbound WebSocket client for server resources
//! (`WebSocketConnect` / `WebSocketSend` / `WebSocketClose`).
//!
//! Security model (same as `PerformHttpRequest`, see `webhook.rs`):
//! - Disabled by default (`websocket_allowed_hosts` empty). The resource must also pass the
//!   http capability check (`allow_http_resources`), which the Lua binding enforces.
//! - Strict host allowlist. `host` / `*.domain.tld` allow ports 80 and 443; `host:port` allows
//!   exactly that port.
//! - Every resolved address is checked against the private/loopback/link-local/metadata
//!   blocklist AFTER DNS, and the connect goes to the checked address (no DNS rebinding).
//! - No redirects; anything but `101 Switching Protocols` with a valid accept key fails.
//! - Message size, per-connection send and receive rates, connection counts and the event queue
//!   are all capped. All socket I/O runs on one thread per connection, never on the tick thread.
//! - Stopping a resource closes its sockets (1001) and drops its undelivered events.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use americasm_scripting::{WebSocketBridge, WebSocketEvent};

use crate::webhook::{
    MAX_WEBHOOK_URL_LEN, is_forbidden_webhook_ip, is_host_allowlisted,
    validate_webhook_request_parts,
};

/// Largest single message (after reassembly) in either direction.
pub const WS_MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// Open or connecting sockets one resource may hold.
pub const WS_MAX_CONNECTIONS_PER_RESOURCE: usize = 4;
/// Open or connecting sockets across the whole server.
pub const WS_MAX_CONNECTIONS_TOTAL: usize = 32;
/// Sustained messages per second a script may send on one socket (burst of twice this).
pub const WS_SEND_RATE_PER_SEC: f64 = 50.0;
/// Sustained messages per second the backend may send on one socket before it is closed (1008).
pub const WS_RECV_RATE_PER_SEC: f64 = 200.0;
/// Messages waiting to be written on one socket.
pub const WS_SEND_QUEUE_CAP: usize = 256;
/// Events waiting for the tick across all sockets; a socket that would overflow it is closed.
pub const WS_EVENT_QUEUE_CAP: usize = 4_096;
/// Longest close reason (bytes) passed to or from scripts.
pub const WS_MAX_CLOSE_REASON: usize = 123;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const PING_AFTER_IDLE: Duration = Duration::from_secs(30);
const DEAD_AFTER_IDLE: Duration = Duration::from_secs(75);
const CLOSE_WAIT: Duration = Duration::from_secs(3);
const MAX_RESPONSE_HEADER_BYTES: usize = 16 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Parsed and allowlist-checked WebSocket target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedWsUrl {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
    /// Matched an owner-listed private backend (`private_backend_hosts`), so private and
    /// loopback addresses are allowed; metadata and link-local never are.
    pub private: bool,
}

/// Addresses that are refused even for an owner-listed private backend: cloud metadata and
/// link-local (169.254.0.0/16, fe80::/10, fd00:ec2::254, 100.100.100.200), unspecified,
/// multicast and broadcast, including their IPv4-mapped IPv6 forms.
pub fn is_never_allowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || o[0] == 0
                || (o[0] == 169 && o[1] == 254)
                || o == [100, 100, 100, 200]
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_never_allowed_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments();
            v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xffc0) == 0xfe80
                || v6 == std::net::Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254)
        }
    }
}

/// Returns `true` when `host:port` exactly matches an owner-listed private backend entry
/// (`host:port` or `[v6]:port`; no wildcards, the port is required).
pub fn is_private_backend(host: &str, port: u16, private_backends: &[String]) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    private_backends.iter().any(|raw| {
        let rule = raw.trim().to_ascii_lowercase();
        let Some((h, p)) = rule.rsplit_once(':') else {
            return false;
        };
        let h = h.trim_start_matches('[').trim_end_matches(']').trim_end_matches('.');
        !h.is_empty() && !h.contains('*') && h == host && p.parse::<u16>().ok() == Some(port)
    })
}

/// Returns `true` when `host:port` is covered by `allowed`: a plain entry allows ports 80 and
/// 443, a `host:port` entry allows exactly that port (wildcards work in both forms).
pub fn is_ws_target_allowlisted(host: &str, port: u16, allowed: &[String]) -> bool {
    allowed.iter().any(|raw| {
        let rule = raw.trim();
        match rule.rsplit_once(':') {
            Some((rule_host, rule_port)) if !rule_host.contains(':') => {
                rule_port.parse::<u16>().ok() == Some(port)
                    && is_host_allowlisted(host, &[rule_host.to_owned()])
            }
            _ => matches!(port, 80 | 443) && is_host_allowlisted(host, &[rule.to_owned()]),
        }
    })
}

/// Strictly parses a `ws://` or `wss://` URL and checks it against `allowed` and `ip_forbidden`.
pub fn parse_ws_url(
    url: &str,
    allowed: &[String],
    private_backends: &[String],
    ip_forbidden: fn(IpAddr) -> bool,
) -> Result<ParsedWsUrl, String> {
    if allowed.is_empty() && private_backends.is_empty() {
        return Err(
            "outbound WebSockets are disabled (websocket_allowed_hosts is empty)".to_owned(),
        );
    }
    parse_backend_url(
        url,
        ("wss://", "ws://"),
        "WebSocket",
        "websocket_allowed_hosts",
        allowed,
        private_backends,
        ip_forbidden,
    )
}

/// Shared strict URL parser for WebSocket and HTTP backends. `schemes` is (TLS, plain).
pub(crate) fn parse_backend_url(
    url: &str,
    schemes: (&str, &str),
    label: &str,
    list_name: &str,
    allowed: &[String],
    private_backends: &[String],
    ip_forbidden: fn(IpAddr) -> bool,
) -> Result<ParsedWsUrl, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_WEBHOOK_URL_LEN {
        return Err(format!("{label} URL must be 1..={MAX_WEBHOOK_URL_LEN} bytes"));
    }
    if trimmed.bytes().any(|b| !(0x21..=0x7E).contains(&b) || b == b'\\') {
        return Err(format!("{label} URL must contain only printable ASCII characters"));
    }
    let lower = trimmed.to_ascii_lowercase();
    let (tls, default_port, rest) = if lower.starts_with(schemes.0) {
        (true, 443u16, &trimmed[schemes.0.len()..])
    } else if lower.starts_with(schemes.1) {
        (false, 80u16, &trimmed[schemes.1.len()..])
    } else {
        return Err(format!("{label} URL scheme must be {} or {}", schemes.0, schemes.1));
    };
    if rest.contains('#') {
        return Err(format!("{label} URL must not contain a fragment"));
    }
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => {
            let (a, tail) = rest.split_at(idx);
            let pq = if tail.starts_with('/') {
                tail.to_owned()
            } else {
                format!("/{tail}")
            };
            (a, pq)
        }
        None => (rest, "/".to_owned()),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("{label} URL authority is empty or contains credentials"));
    }
    let parse_port = |p: &str| {
        p.parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .ok_or_else(|| format!("invalid {label} port '{p}'"))
    };
    let (host_raw, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let Some((v6, after)) = stripped.split_once(']') else {
            return Err(format!("malformed bracketed IPv6 host in {label} URL"));
        };
        let port = match after.strip_prefix(':') {
            Some(p) => parse_port(p)?,
            None if after.is_empty() => default_port,
            None => return Err(format!("invalid suffix after IPv6 host in {label} URL")),
        };
        (v6, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, parse_port(p)?)
    } else {
        (authority, default_port)
    };
    let host = host_raw.to_ascii_lowercase();
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'))
    {
        return Err(format!("{label} URL host contains invalid characters"));
    }
    let private = is_private_backend(&host, port, private_backends);
    let guard = if private { is_never_allowed_ip } else { ip_forbidden };
    if let Ok(ip) = host.parse::<IpAddr>()
        && guard(ip)
    {
        return Err(format!("SSRF blocked: forbidden target IP '{ip}'"));
    }
    if !private && !is_ws_target_allowlisted(&host, port, allowed) {
        return Err(format!(
            "{label} target '{host}:{port}' is not in {list_name} or private_backend_hosts"
        ));
    }
    Ok(ParsedWsUrl {
        tls,
        host,
        port,
        path_and_query,
        private,
    })
}

/// Checks script-supplied handshake headers (same rules as webhooks, plus no `Sec-WebSocket-*`
/// other than `Sec-WebSocket-Protocol`, and no `Origin` spoofing of the upgrade itself).
pub fn validate_ws_headers(headers: &[(String, String)]) -> Result<(), String> {
    validate_webhook_request_parts("GET", "", headers)?;
    for (k, _) in headers {
        let k = k.to_ascii_lowercase();
        if k.starts_with("sec-websocket-") && k != "sec-websocket-protocol" {
            return Err(format!("header '{k}' cannot be set by script"));
        }
    }
    Ok(())
}

// ---- Small self-contained SHA-1 / base64 for the handshake accept key ----

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (hv, v) in h.iter_mut().zip([a, b, c, d, e]) {
            *hv = hv.wrapping_add(v);
        }
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// `Sec-WebSocket-Accept` the server must answer for `key` (RFC 6455 §4.2.2).
pub fn ws_accept_key(key: &str) -> String {
    base64(&sha1(format!("{key}{WS_GUID}").as_bytes()))
}

// ---- Frames ----

/// One decoded frame from the backend.
#[derive(Debug, PartialEq, Eq)]
pub struct WsFrame {
    pub fin: bool,
    pub opcode: u8,
    pub payload: Vec<u8>,
}

/// Decodes one server frame from the front of `buf`. `Ok(None)` = need more bytes.
/// `Err((code, reason))` = protocol violation to close with.
pub fn decode_frame(buf: &[u8], max_len: usize) -> Result<Option<(WsFrame, usize)>, (u16, String)> {
    if buf.len() < 2 {
        return Ok(None);
    }
    let fin = buf[0] & 0x80 != 0;
    if buf[0] & 0x70 != 0 {
        return Err((1002, "reserved bits set".to_owned()));
    }
    let opcode = buf[0] & 0x0F;
    if !matches!(opcode, 0 | 1 | 2 | 8 | 9 | 10) {
        return Err((1002, format!("unknown opcode {opcode}")));
    }
    if buf[1] & 0x80 != 0 {
        return Err((1002, "server frames must not be masked".to_owned()));
    }
    let (len, mut pos) = match buf[1] & 0x7F {
        126 => {
            if buf.len() < 4 {
                return Ok(None);
            }
            (u64::from(u16::from_be_bytes([buf[2], buf[3]])), 4)
        }
        127 => {
            if buf.len() < 10 {
                return Ok(None);
            }
            let mut b = [0u8; 8];
            b.copy_from_slice(&buf[2..10]);
            (u64::from_be_bytes(b), 10)
        }
        n => (u64::from(n), 2),
    };
    if opcode >= 8 && (!fin || len > 125) {
        return Err((1002, "invalid control frame".to_owned()));
    }
    if len > max_len as u64 {
        return Err((1009, "message too big".to_owned()));
    }
    let len = len as usize;
    if buf.len() < pos + len {
        return Ok(None);
    }
    let payload = buf[pos..pos + len].to_vec();
    pos += len;
    Ok(Some((
        WsFrame {
            fin,
            opcode,
            payload,
        },
        pos,
    )))
}

/// Encodes one masked client frame.
pub fn encode_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 14);
    out.push(0x80 | (opcode & 0x0F));
    match payload.len() {
        n if n < 126 => out.push(0x80 | n as u8),
        n if n <= usize::from(u16::MAX) => {
            out.push(0x80 | 126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(0x80 | 127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(&mask);
    out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    out
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    if getrandom::fill(&mut b).is_err() {
        // Masking only defeats proxy cache poisoning; a time-based fallback is acceptable.
        let t = Instant::now().elapsed().as_nanos() ^ u128::from(std::process::id());
        for (i, v) in b.iter_mut().enumerate() {
            *v = (t >> ((i % 16) * 8)) as u8 ^ (i as u8).wrapping_mul(151);
        }
    }
    b
}

fn close_payload(code: u16, reason: &str) -> Vec<u8> {
    let mut p = code.to_be_bytes().to_vec();
    p.extend_from_slice(truncate_utf8(reason, WS_MAX_CLOSE_REASON).as_bytes());
    p
}

fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ---- Manager ----

enum Outbound {
    Msg { data: Vec<u8>, binary: bool },
    Close { code: u16, reason: String },
}

struct ConnEntry {
    resource: String,
    tx: SyncSender<Outbound>,
    stop: Arc<AtomicBool>,
    open: Arc<AtomicBool>,
    bucket: TokenBucket,
}

struct TokenBucket {
    tokens: f64,
    rate: f64,
    last: Instant,
}

impl TokenBucket {
    fn new(rate: f64) -> Self {
        Self {
            tokens: rate * 2.0,
            rate,
            last: Instant::now(),
        }
    }

    fn take(&mut self) -> bool {
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.rate * 2.0);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

pub(crate) type Resolver = dyn Fn(&str, u16) -> Result<Vec<SocketAddr>, String> + Send + Sync;

struct Shared {
    conns: Mutex<HashMap<u64, ConnEntry>>,
    events: Mutex<VecDeque<(String, WebSocketEvent)>>,
    next_id: AtomicU64,
    allowed_hosts: Vec<String>,
    private_backends: Vec<String>,
    ip_forbidden: fn(IpAddr) -> bool,
    resolver: Box<Resolver>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared {
    /// Queues an event if the connection still belongs to its resource. Returns `false` when
    /// the queue is full (the caller then closes the socket).
    fn push(&self, id: u64, resource: &str, ev: WebSocketEvent, force: bool) -> bool {
        if !lock(&self.conns).contains_key(&id) {
            return true;
        }
        let mut q = lock(&self.events);
        if !force && q.len() >= WS_EVENT_QUEUE_CAP {
            return false;
        }
        q.push_back((resource.to_owned(), ev));
        true
    }

    fn finish(&self, id: u64, resource: &str, code: u16, reason: String) {
        self.push(
            id,
            resource,
            WebSocketEvent::Close { id, code, reason },
            true,
        );
        lock(&self.conns).remove(&id);
    }
}

/// Server-side outbound WebSocket client pool, shared by all resources.
#[derive(Clone)]
pub struct WebSocketManager {
    shared: Arc<Shared>,
}

impl WebSocketManager {
    /// Creates a manager for `allowed_hosts` (empty = every connect is refused).
    pub fn new(allowed_hosts: Vec<String>, private_backends: Vec<String>) -> Self {
        let m = Self::with_guard(allowed_hosts, is_forbidden_webhook_ip, Box::new(system_resolve));
        m.with_private_backends(private_backends)
    }

    fn with_private_backends(self, private_backends: Vec<String>) -> Self {
        let shared = Arc::try_unwrap(self.shared).unwrap_or_else(|_| unreachable!("fresh Arc"));
        Self {
            shared: Arc::new(Shared {
                private_backends,
                ..shared
            }),
        }
    }

    fn with_guard(
        allowed_hosts: Vec<String>,
        ip_forbidden: fn(IpAddr) -> bool,
        resolver: Box<Resolver>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                conns: Mutex::new(HashMap::new()),
                events: Mutex::new(VecDeque::new()),
                next_id: AtomicU64::new(1),
                allowed_hosts,
                private_backends: Vec::new(),
                ip_forbidden,
                resolver,
            }),
        }
    }

    /// Open or connecting sockets right now.
    pub fn connection_count(&self) -> usize {
        lock(&self.shared.conns).len()
    }

    /// Closes every socket (server shutdown).
    pub fn shutdown(&self) {
        for entry in lock(&self.shared.conns).values() {
            entry.stop.store(true, Ordering::SeqCst);
        }
    }
}

impl WebSocketBridge for WebSocketManager {
    fn connect(
        &self,
        resource: &str,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<u64, String> {
        let parsed = parse_ws_url(
            url,
            &self.shared.allowed_hosts,
            &self.shared.private_backends,
            self.shared.ip_forbidden,
        )?;
        validate_ws_headers(headers)?;
        let (tx, rx) = mpsc::sync_channel(WS_SEND_QUEUE_CAP);
        let stop = Arc::new(AtomicBool::new(false));
        let open = Arc::new(AtomicBool::new(false));
        let id = {
            let mut conns = lock(&self.shared.conns);
            if conns.len() >= WS_MAX_CONNECTIONS_TOTAL {
                return Err(format!(
                    "too many WebSockets on this server (max {WS_MAX_CONNECTIONS_TOTAL})"
                ));
            }
            if conns.values().filter(|c| c.resource == resource).count()
                >= WS_MAX_CONNECTIONS_PER_RESOURCE
            {
                return Err(format!(
                    "too many WebSockets for this resource (max {WS_MAX_CONNECTIONS_PER_RESOURCE})"
                ));
            }
            let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
            conns.insert(
                id,
                ConnEntry {
                    resource: resource.to_owned(),
                    tx,
                    stop: Arc::clone(&stop),
                    open: Arc::clone(&open),
                    bucket: TokenBucket::new(WS_SEND_RATE_PER_SEC),
                },
            );
            id
        };
        if !parsed.tls {
            tracing::warn!(resource, host = %parsed.host, "WebSocket uses plain ws://; prefer wss://");
        }
        let shared = Arc::clone(&self.shared);
        let res = resource.to_owned();
        let hdrs = headers.to_vec();
        let spawned = std::thread::Builder::new()
            .name(format!("ws-client-{id}"))
            .spawn(move || run_connection(&shared, id, &res, &parsed, &hdrs, &rx, &stop, &open));
        if let Err(err) = spawned {
            lock(&self.shared.conns).remove(&id);
            return Err(format!("could not start WebSocket thread: {err}"));
        }
        Ok(id)
    }

    fn send(&self, resource: &str, id: u64, data: &[u8], binary: bool) -> Result<(), String> {
        if data.len() > WS_MAX_MESSAGE_BYTES {
            return Err(format!(
                "WebSocket message is {} bytes (max {WS_MAX_MESSAGE_BYTES})",
                data.len()
            ));
        }
        let mut conns = lock(&self.shared.conns);
        let Some(entry) = conns.get_mut(&id).filter(|e| e.resource == resource) else {
            return Err("unknown or closed WebSocket id".to_owned());
        };
        if !entry.open.load(Ordering::SeqCst) {
            return Err("WebSocket is not open yet (wait for onWebSocketOpen)".to_owned());
        }
        if !entry.bucket.take() {
            return Err(format!(
                "WebSocket send rate limit ({WS_SEND_RATE_PER_SEC} messages/s) exceeded"
            ));
        }
        entry
            .tx
            .try_send(Outbound::Msg {
                data: data.to_vec(),
                binary,
            })
            .map_err(|_| "WebSocket send queue is full".to_owned())
    }

    fn close(&self, resource: &str, id: u64, code: u16, reason: &str) -> Result<(), String> {
        let conns = lock(&self.shared.conns);
        let Some(entry) = conns.get(&id).filter(|e| e.resource == resource) else {
            return Err("unknown or closed WebSocket id".to_owned());
        };
        let msg = Outbound::Close {
            code,
            reason: truncate_utf8(reason, WS_MAX_CLOSE_REASON).to_owned(),
        };
        if entry.tx.try_send(msg).is_err() {
            entry.stop.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn close_resource(&self, resource: &str) {
        let removed: Vec<ConnEntry> = {
            let mut conns = lock(&self.shared.conns);
            let ids: Vec<u64> = conns
                .iter()
                .filter(|(_, e)| e.resource == resource)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter().filter_map(|id| conns.remove(&id)).collect()
        };
        for entry in removed {
            entry.stop.store(true, Ordering::SeqCst);
        }
        lock(&self.shared.events).retain(|(r, _)| r != resource);
    }

    fn drain_events(&self, max: usize) -> Vec<(String, WebSocketEvent)> {
        let mut q = lock(&self.shared.events);
        let n = q.len().min(max);
        q.drain(..n).collect()
    }
}

/// System DNS lookup used outside tests.
pub(crate) fn system_resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    (host, port)
        .to_socket_addrs()
        .map(|it| it.collect())
        .map_err(|e| format!("DNS resolution failed for '{host}': {e}"))
}

// ---- Connection thread ----

pub(crate) enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => s.get_ref(),
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)
}

fn open_stream(shared: &Shared, p: &ParsedWsUrl) -> Result<Stream, String> {
    let guard = if p.private { is_never_allowed_ip } else { shared.ip_forbidden };
    connect_pinned(&*shared.resolver, guard, &p.host, p.port, p.tls)
}

/// Resolves `host`, refuses it if ANY address is forbidden by `ip_forbidden`, connects to a
/// checked address (pinned, so DNS cannot change in between) and wraps it in TLS when asked.
pub(crate) fn connect_pinned(
    resolver: &Resolver,
    ip_forbidden: fn(IpAddr) -> bool,
    host: &str,
    port: u16,
    tls: bool,
) -> Result<Stream, String> {
    let p = ParsedWsUrl {
        tls,
        host: host.to_owned(),
        port,
        path_and_query: String::new(),
        private: false,
    };
    let addrs = resolver(&p.host, p.port)?;
    if addrs.is_empty() {
        return Err(format!("DNS resolution returned no addresses for '{}'", p.host));
    }
    if let Some(bad) = addrs.iter().find(|a| ip_forbidden(a.ip())) {
        return Err(format!(
            "SSRF blocked: host '{}' resolved to forbidden IP '{}'",
            p.host,
            bad.ip()
        ));
    }
    let mut last_err = String::new();
    let mut tcp = None;
    for addr in &addrs {
        match TcpStream::connect_timeout(addr, CONNECT_TIMEOUT) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last_err = format!("connect to {addr} failed: {e}"),
        }
    }
    let tcp = tcp.ok_or(last_err)?;
    let _ = tcp.set_nodelay(true);
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .and_then(|()| tcp.set_write_timeout(Some(WRITE_TIMEOUT)))
        .map_err(|e| format!("socket setup failed: {e}"))?;
    if !p.tls {
        return Ok(Stream::Plain(tcp));
    }
    let name = rustls::pki_types::ServerName::try_from(p.host.clone())
        .map_err(|e| format!("invalid TLS server name '{}': {e}", p.host))?;
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // rustls 0.23.49 marks the ring provider deprecated for lacking post-quantum key exchange; it is still
    // supported and switching to aws-lc-rs would add a C build dependency.
    #[allow(deprecated)]
    let config = rustls::ClientConfig::builder_with_provider(
        rustls::crypto::ring::default_provider().into(),
    )
    .with_safe_default_protocol_versions()
    .map_err(|e| format!("TLS setup failed: {e}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let conn = rustls::ClientConnection::new(Arc::new(config), name)
        .map_err(|e| format!("TLS setup failed: {e}"))?;
    Ok(Stream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp))))
}

/// Sends the upgrade request and checks the `101` answer. Returns bytes read past the headers.
fn handshake(
    stream: &mut Stream,
    p: &ParsedWsUrl,
    headers: &[(String, String)],
) -> Result<Vec<u8>, String> {
    let key = base64(&random_bytes::<16>());
    let default_port = if p.tls { 443 } else { 80 };
    let host_hdr = match (p.host.contains(':'), p.port == default_port) {
        (true, true) => format!("[{}]", p.host),
        (true, false) => format!("[{}]:{}", p.host, p.port),
        (false, true) => p.host.clone(),
        (false, false) => format!("{}:{}", p.host, p.port),
    };
    let mut req = format!(
        "GET {} HTTP/1.1\r\nHost: {host_hdr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nUser-Agent: AmericasM-Server\r\n",
        p.path_and_query
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|e| format!("handshake write failed: {e}"))?;

    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > MAX_RESPONSE_HEADER_BYTES {
            return Err("handshake response headers too large".to_owned());
        }
        if Instant::now() > deadline {
            return Err("handshake timed out".to_owned());
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Err("connection closed during handshake".to_owned()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if is_timeout(&e) => {}
            Err(e) => return Err(format!("handshake failed: {e}")),
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or_default();
    let mut parts = status.split_whitespace();
    let (proto, code) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    if !proto.starts_with("HTTP/1.") || code != "101" {
        return Err(format!(
            "backend refused the WebSocket upgrade: {}",
            truncate_utf8(status, 120)
        ));
    }
    let mut upgrade = false;
    let mut connection = false;
    let mut accept_ok = false;
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "upgrade" => upgrade = v.eq_ignore_ascii_case("websocket"),
            "connection" => {
                connection = v
                    .split(',')
                    .any(|t| t.trim().eq_ignore_ascii_case("upgrade"));
            }
            "sec-websocket-accept" => accept_ok = v == ws_accept_key(&key),
            "sec-websocket-extensions" if !v.is_empty() => {
                return Err("backend chose a WebSocket extension that was not offered".to_owned());
            }
            _ => {}
        }
    }
    if !(upgrade && connection && accept_ok) {
        return Err("backend sent an invalid WebSocket upgrade response".to_owned());
    }
    Ok(buf[header_end..].to_vec())
}

#[allow(clippy::too_many_arguments)]
fn run_connection(
    shared: &Shared,
    id: u64,
    resource: &str,
    p: &ParsedWsUrl,
    headers: &[(String, String)],
    rx: &Receiver<Outbound>,
    stop: &AtomicBool,
    open: &AtomicBool,
) {
    let setup = open_stream(shared, p).and_then(|mut s| handshake(&mut s, p, headers).map(|rest| (s, rest)));
    let (mut stream, mut buf) = match setup {
        Ok(v) => v,
        Err(message) => {
            tracing::warn!(resource, id, %message, "WebSocket connect failed");
            shared.push(id, resource, WebSocketEvent::Error { id, message }, true);
            shared.finish(id, resource, 1006, "connect failed".to_owned());
            return;
        }
    };
    if stream.tcp().set_read_timeout(Some(POLL_INTERVAL)).is_err() {
        shared.finish(id, resource, 1006, "socket setup failed".to_owned());
        return;
    }
    open.store(true, Ordering::SeqCst);
    shared.push(id, resource, WebSocketEvent::Open { id }, true);
    tracing::info!(resource, id, host = %p.host, "WebSocket open");

    let (code, reason) = pump(shared, id, resource, &mut stream, &mut buf, rx, stop);
    open.store(false, Ordering::SeqCst);
    let _ = stream.tcp().shutdown(Shutdown::Both);
    tracing::info!(resource, id, code, %reason, "WebSocket closed");
    shared.finish(id, resource, code, reason);
}

/// Runs an open connection until it ends; returns the close code and reason for the script.
fn pump(
    shared: &Shared,
    id: u64,
    resource: &str,
    stream: &mut Stream,
    buf: &mut Vec<u8>,
    rx: &Receiver<Outbound>,
    stop: &AtomicBool,
) -> (u16, String) {
    let mut chunk = vec![0u8; 16 * 1024];
    let mut frag: Option<(u8, Vec<u8>)> = None;
    let mut last_in = Instant::now();
    let mut pinged = false;
    let mut closing_since: Option<Instant> = None;
    let mut our_close: (u16, String) = (1000, String::new());
    let mut recv_bucket = TokenBucket::new(WS_RECV_RATE_PER_SEC);

    let send = |stream: &mut Stream, opcode: u8, payload: &[u8]| -> io::Result<()> {
        stream.write_all(&encode_frame(opcode, payload, random_bytes::<4>()))?;
        stream.flush()
    };
    macro_rules! start_close {
        ($code:expr, $reason:expr) => {{
            let (c, r): (u16, String) = ($code, $reason);
            if closing_since.is_none() {
                let _ = send(stream, 8, &close_payload(c, &r));
                closing_since = Some(Instant::now());
                our_close = (c, r);
            }
        }};
    }

    loop {
        if let Some(since) = closing_since {
            if since.elapsed() > CLOSE_WAIT {
                return our_close;
            }
        } else if stop.load(Ordering::SeqCst) {
            start_close!(1001, "resource stopped".to_owned());
        } else {
            // Outbound queue.
            loop {
                match rx.try_recv() {
                    Ok(Outbound::Msg { data, binary }) => {
                        if let Err(e) = send(stream, if binary { 2 } else { 1 }, &data) {
                            shared.push(id, resource, WebSocketEvent::Error { id, message: format!("send failed: {e}") }, true);
                            return (1006, "send failed".to_owned());
                        }
                    }
                    Ok(Outbound::Close { code, reason }) => {
                        start_close!(code, reason);
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        start_close!(1001, "going away".to_owned());
                        break;
                    }
                }
            }
            let idle = last_in.elapsed();
            if idle > DEAD_AFTER_IDLE {
                return (1006, "backend stopped answering".to_owned());
            }
            if idle > PING_AFTER_IDLE && !pinged {
                let _ = send(stream, 9, b"am");
                pinged = true;
            }
        }

        // Inbound.
        match stream.read(&mut chunk) {
            Ok(0) => {
                return if closing_since.is_some() {
                    our_close
                } else {
                    (1006, "connection lost".to_owned())
                };
            }
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                last_in = Instant::now();
                pinged = false;
            }
            Err(e) if is_timeout(&e) => {}
            Err(e) => {
                if closing_since.is_some() {
                    return our_close;
                }
                shared.push(id, resource, WebSocketEvent::Error { id, message: format!("read failed: {e}") }, true);
                return (1006, "connection lost".to_owned());
            }
        }

        loop {
            let (frame, used) = match decode_frame(buf, WS_MAX_MESSAGE_BYTES) {
                Ok(Some(v)) => v,
                Ok(None) => break,
                Err((code, reason)) => {
                    buf.clear();
                    start_close!(code, reason);
                    break;
                }
            };
            buf.drain(..used);
            match frame.opcode {
                8 => {
                    let (code, reason) = if frame.payload.len() >= 2 {
                        (
                            u16::from_be_bytes([frame.payload[0], frame.payload[1]]),
                            String::from_utf8_lossy(&frame.payload[2..]).into_owned(),
                        )
                    } else {
                        (1005, String::new())
                    };
                    if closing_since.is_none() {
                        let echo = if frame.payload.len() >= 2 { code } else { 1000 };
                        let _ = send(stream, 8, &echo.to_be_bytes());
                    }
                    return (code, reason);
                }
                9 => {
                    let _ = send(stream, 10, &frame.payload);
                }
                10 => {}
                _ if closing_since.is_some() => {}
                op => {
                    let data = match (op, frag.take()) {
                        (1 | 2, None) if frame.fin => Some((op, frame.payload)),
                        (1 | 2, None) => {
                            frag = Some((op, frame.payload));
                            None
                        }
                        (0, Some((first, mut acc))) => {
                            if acc.len() + frame.payload.len() > WS_MAX_MESSAGE_BYTES {
                                start_close!(1009, "message too big".to_owned());
                                break;
                            }
                            acc.extend_from_slice(&frame.payload);
                            if frame.fin {
                                Some((first, acc))
                            } else {
                                frag = Some((first, acc));
                                None
                            }
                        }
                        _ => {
                            start_close!(1002, "bad fragmentation".to_owned());
                            break;
                        }
                    };
                    let Some((op, data)) = data else { continue };
                    if op == 1 && std::str::from_utf8(&data).is_err() {
                        start_close!(1007, "invalid UTF-8 text".to_owned());
                        break;
                    }
                    if !recv_bucket.take() {
                        start_close!(1008, "too many messages".to_owned());
                        break;
                    }
                    let ev = WebSocketEvent::Message {
                        id,
                        data,
                        binary: op == 2,
                    };
                    if !shared.push(id, resource, ev, false) {
                        start_close!(1008, "server event queue full".to_owned());
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn allow_all(_: IpAddr) -> bool {
        false
    }

    fn local_manager(allowed: &str) -> WebSocketManager {
        WebSocketManager::with_guard(
            vec![allowed.to_owned()],
            allow_all,
            Box::new(|host, port| {
                (host, port)
                    .to_socket_addrs()
                    .map(|it| it.collect())
                    .map_err(|e| e.to_string())
            }),
        )
    }

    /// Tiny test backend: accepts one client, checks the handshake, echoes text with a prefix,
    /// sends one fragmented message and a ping, then answers the client's close.
    fn spawn_echo_server() -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut req = Vec::new();
            let mut b = [0u8; 1];
            while !req.ends_with(b"\r\n\r\n") {
                s.read_exact(&mut b).unwrap();
                req.push(b[0]);
            }
            let req = String::from_utf8(req).unwrap();
            let key = req
                .lines()
                .find_map(|l| l.strip_prefix("Sec-WebSocket-Key: "))
                .unwrap()
                .trim()
                .to_owned();
            assert!(req.contains("Authorization: Bearer t0k"));
            write!(
                s,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                ws_accept_key(&key)
            )
            .unwrap();
            // Fragmented "hel" + "lo" and a ping, before reading anything.
            s.write_all(&[0x01, 3, b'h', b'e', b'l', 0x80, 2, b'l', b'o', 0x89, 1, b'x'])
                .unwrap();
            let mut seen = Vec::new();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                while buf.len() >= 6 {
                    let op = buf[0] & 0x0F;
                    assert!(buf[1] & 0x80 != 0, "client frames must be masked");
                    let len = usize::from(buf[1] & 0x7F);
                    if buf.len() < 6 + len {
                        break;
                    }
                    let mask = [buf[2], buf[3], buf[4], buf[5]];
                    let payload: Vec<u8> =
                        buf[6..6 + len].iter().enumerate().map(|(i, b)| b ^ mask[i % 4]).collect();
                    buf.drain(..6 + len);
                    match op {
                        1 => {
                            let text = String::from_utf8(payload).unwrap();
                            seen.push(format!("text:{text}"));
                            let reply = format!("echo:{text}");
                            let mut f = vec![0x81, reply.len() as u8];
                            f.extend_from_slice(reply.as_bytes());
                            s.write_all(&f).unwrap();
                        }
                        10 => seen.push(format!("pong:{}", String::from_utf8_lossy(&payload))),
                        8 => {
                            seen.push(format!(
                                "close:{}",
                                u16::from_be_bytes([payload[0], payload[1]])
                            ));
                            s.write_all(&[0x88, 2, 0x03, 0xE8]).unwrap();
                            return seen;
                        }
                        _ => {}
                    }
                }
            }
            seen
        });
        (port, handle)
    }

    fn wait_events(m: &WebSocketManager, want: usize) -> Vec<(String, WebSocketEvent)> {
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(10);
        while got.len() < want && Instant::now() < deadline {
            got.extend(m.drain_events(64));
            std::thread::sleep(Duration::from_millis(10));
        }
        got
    }

    #[test]
    fn sha1_and_accept_key_match_rfc_6455() {
        assert_eq!(
            base64(&sha1(b"abc")),
            "qZk+NkcGgWq6PiVxeFDCbJzQ2J0="
        );
        assert_eq!(ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
    }

    #[test]
    fn url_parsing_enforces_allowlist_ports_and_ssrf() {
        let allowed = vec!["backend.example.com".to_owned(), "*.rp.example.net:8443".to_owned()];
        let p = parse_ws_url("wss://backend.example.com/socket?x=1", &allowed, &[], is_forbidden_webhook_ip).unwrap();
        assert!(p.tls);
        assert_eq!((p.host.as_str(), p.port, p.path_and_query.as_str()), ("backend.example.com", 443, "/socket?x=1"));
        assert!(parse_ws_url("ws://backend.example.com", &allowed, &[], is_forbidden_webhook_ip).is_ok());
        assert!(parse_ws_url("wss://backend.example.com:8443/", &allowed, &[], is_forbidden_webhook_ip).is_err());
        assert!(parse_ws_url("wss://a.rp.example.net:8443/", &allowed, &[], is_forbidden_webhook_ip).is_ok());
        assert!(parse_ws_url("wss://a.rp.example.net/", &allowed, &[], is_forbidden_webhook_ip).is_err());
        assert!(parse_ws_url("wss://evil.example.com/", &allowed, &[], is_forbidden_webhook_ip).is_err());
        assert!(parse_ws_url("https://backend.example.com/", &allowed, &[], is_forbidden_webhook_ip).is_err());
        assert!(parse_ws_url("wss://user@backend.example.com/", &allowed, &[], is_forbidden_webhook_ip).is_err());
        assert!(parse_ws_url("wss://backend.example.com/#x", &allowed, &[], is_forbidden_webhook_ip).is_err());
        assert!(parse_ws_url("wss://backend.example.com/", &[], &[], is_forbidden_webhook_ip).is_err());
        let ips = vec!["127.0.0.1".to_owned(), "169.254.169.254".to_owned(), "[::1]".to_owned()];
        for url in ["ws://127.0.0.1/", "ws://169.254.169.254/", "ws://[::1]/", "ws://[::ffff:10.0.0.1]/"] {
            let err = parse_ws_url(url, &ips, &[], is_forbidden_webhook_ip).unwrap_err();
            assert!(err.contains("SSRF"), "{url}: {err}");
        }
    }

    #[test]
    fn post_dns_guard_blocks_private_resolution() {
        let m = WebSocketManager::with_guard(
            vec!["backend.example.com".to_owned()],
            is_forbidden_webhook_ip,
            Box::new(|_, port| Ok(vec![SocketAddr::from(([10, 0, 0, 5], port))])),
        );
        let id = m.connect("rp", "wss://backend.example.com/", &[]).unwrap();
        let events = wait_events(&m, 2);
        assert!(matches!(&events[0].1, WebSocketEvent::Error { id: i, message } if *i == id && message.contains("SSRF")));
        assert!(matches!(&events[1].1, WebSocketEvent::Close { code: 1006, .. }));
        assert_eq!(m.connection_count(), 0);
    }

    #[test]
    fn headers_cannot_override_the_upgrade() {
        for k in ["Host", "Upgrade", "Connection", "Sec-WebSocket-Key", "Sec-WebSocket-Version"] {
            assert!(validate_ws_headers(&[(k.to_owned(), "x".to_owned())]).is_err(), "{k}");
        }
        assert!(validate_ws_headers(&[("Authorization".to_owned(), "Bearer x".to_owned())]).is_ok());
        assert!(validate_ws_headers(&[("Sec-WebSocket-Protocol".to_owned(), "v1".to_owned())]).is_ok());
        assert!(validate_ws_headers(&[("X-Key".to_owned(), "a\r\nb".to_owned())]).is_err());
    }

    #[test]
    fn frames_round_trip_and_reject_bad_input() {
        let f = encode_frame(1, b"hi", [1, 2, 3, 4]);
        assert_eq!(f, vec![0x81, 0x82, 1, 2, 3, 4, b'h' ^ 1, b'i' ^ 2]);
        let big = encode_frame(2, &vec![0u8; 300], [0; 4]);
        assert_eq!(&big[..4], &[0x82, 0x80 | 126, 1, 44]);
        assert_eq!(decode_frame(&[0x81, 2, b'o', b'k'], 10).unwrap().unwrap().0.payload, b"ok");
        assert!(decode_frame(&[0x81, 2, b'o'], 10).unwrap().is_none());
        assert_eq!(decode_frame(&[0x81, 0x82, 0, 0, 0, 0, 1, 1], 10).unwrap_err().0, 1002);
        assert_eq!(decode_frame(&[0x82, 126, 0, 200], 100).unwrap_err().0, 1009);
        assert_eq!(decode_frame(&[0x09, 0], 10).unwrap_err().0, 1002);
        assert_eq!(decode_frame(&[0xC1, 0], 10).unwrap_err().0, 1002);
    }

    #[test]
    fn talks_to_a_real_socket_and_closes_cleanly() {
        let (port, server) = spawn_echo_server();
        let m = local_manager(&format!("127.0.0.1:{port}"));
        let hdrs = vec![("Authorization".to_owned(), "Bearer t0k".to_owned())];
        let id = m.connect("rp", &format!("ws://127.0.0.1:{port}/live"), &hdrs).unwrap();
        assert!(m.send("rp", id, b"early", false).is_err(), "not open yet");
        let ev = wait_events(&m, 2);
        assert_eq!(ev[0], ("rp".to_owned(), WebSocketEvent::Open { id }));
        assert_eq!(
            ev[1].1,
            WebSocketEvent::Message { id, data: b"hello".to_vec(), binary: false }
        );
        assert!(m.send("other", id, b"x", false).is_err(), "only the owner can send");
        m.send("rp", id, b"ping-me", false).unwrap();
        let ev = wait_events(&m, 1);
        assert_eq!(
            ev[0].1,
            WebSocketEvent::Message { id, data: b"echo:ping-me".to_vec(), binary: false }
        );
        assert!(m.send("rp", id, &vec![b'a'; WS_MAX_MESSAGE_BYTES + 1], false).is_err());
        m.close("rp", id, 1000, "bye").unwrap();
        let ev = wait_events(&m, 1);
        assert_eq!(ev[0].1, WebSocketEvent::Close { id, code: 1000, reason: String::new() });
        let seen = server.join().unwrap();
        assert_eq!(seen, vec!["pong:x", "text:ping-me", "close:1000"]);
        assert_eq!(m.connection_count(), 0);
    }

    #[test]
    fn resource_stop_closes_with_1001_and_drops_events() {
        let (port, server) = spawn_echo_server();
        let m = local_manager(&format!("127.0.0.1:{port}"));
        let hdrs = vec![("Authorization".to_owned(), "Bearer t0k".to_owned())];
        let _id = m.connect("rp", &format!("ws://127.0.0.1:{port}/"), &hdrs).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while lock(&m.shared.events).len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        m.close_resource("rp");
        assert_eq!(m.connection_count(), 0);
        assert!(m.drain_events(64).is_empty(), "stopped resource gets nothing");
        let seen = server.join().unwrap();
        assert_eq!(seen.last().map(String::as_str), Some("close:1001"));
        std::thread::sleep(Duration::from_millis(100));
        assert!(m.drain_events(64).is_empty());
    }

    #[test]
    fn connection_caps_apply_per_resource() {
        // The resolver keeps the sockets "connecting" until the test opens the gate, so the slots
        // stay taken however long the test thread is paused. The wait has a cap so a failing
        // test cannot hang the run.
        let gate = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let resolver_gate = std::sync::Arc::clone(&gate);
        let m = WebSocketManager::with_guard(
            vec!["backend.example.com".to_owned()],
            is_forbidden_webhook_ip,
            Box::new(move |_, _| {
                let (open, cv) = &*resolver_gate;
                let guard = open.lock().unwrap_or_else(|p| p.into_inner());
                let _ = cv.wait_timeout_while(guard, Duration::from_secs(60), |open| !*open);
                Err("no dns in test".to_owned())
            }),
        );
        for _ in 0..WS_MAX_CONNECTIONS_PER_RESOURCE {
            m.connect("rp", "wss://backend.example.com/", &[]).unwrap();
        }
        let err = m
            .connect("rp", "wss://backend.example.com/", &[])
            .unwrap_err();
        assert!(err.contains("this resource"), "{err}");
        assert!(
            m.connect("other", "wss://backend.example.com/", &[])
                .is_ok()
        );
        // Let the resolvers fail so the connection threads end.
        *gate.0.lock().unwrap_or_else(|p| p.into_inner()) = true;
        gate.1.notify_all();
        m.close_resource("rp");
        m.close_resource("other");
    }
}
