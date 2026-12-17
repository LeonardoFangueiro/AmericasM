//! Lightweight, strictly non-blocking pure-Rust HTTP/1.1 BLAKE3-verified client asset server.
//!
//! Security & anti-lag guarantees:
//! - **Zero blocking on the UDP game loop:** every accepted `TcpStream` stays strictly
//!   non-blocking in a bounded pending table (`MAX_PENDING_HTTP_CONNS = 32`, short idle deadline)
//!   so Slowloris / half-open clients NEVER stall `Server::step()`!
//! - Serves **ONLY** client-downloadable files explicitly registered in the active
//!   [`ResourceCatalog`] manifest index (server-only scripts are NEVER exposed).
//! - Requests are addressed strictly by 64-character lowercase hex BLAKE3 digest
//!   (`/asset/<blake3_hex>`) — zero filesystem path input, zero path traversal!
//! - Re-verifies the file's BLAKE3 digest on read before transmitting.
//! - Enforces per-IP token-bucket rate limiting and bounded header sizes.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_browser::whitelist_client::{
    parse_signed_notification_ack_json, parse_signed_status_query_json, parse_signed_submit_json,
    parse_signed_withdraw_json,
};
use americasm_resources::ResourceCatalog;

use crate::connect_page::{self, ServerCard};
use crate::security::TokenBucket;
use crate::web_api::{self, WebApi, WebApiSource};
use crate::webhook::WebhookHandle;
use crate::webhook_queue::is_in_memory_sqlite_path;
use crate::whitelist_apps::{
    WhitelistAppStore, dispatch_discord_webhook, encode_error_json, encode_form_spec_response,
    encode_status_response, encode_submit_response,
};

/// Default bind address when HTTP asset delivery is enabled.
pub const DEFAULT_ASSET_HTTP_BIND: &str = "127.0.0.1:30122";

/// Maximum incoming HTTP request header size accepted (4 KiB).
const MAX_HTTP_REQ_BYTES: usize = 4096;

/// Maximum JSON request body accepted on public Ed25519-signed F02 whitelist routes (`32 KiB`).
pub const MAX_PUBLIC_WHITELIST_BODY_BYTES: usize = 32 * 1024;

/// Maximum new connections accepted per server step tick.
const MAX_ACCEPT_PER_POLL: usize = 16;

/// Maximum concurrent in-flight non-blocking HTTP connections (Slowloris memory bound).
pub const MAX_PENDING_HTTP_CONNS: usize = 32;

/// Maximum concurrently open connections per client IP (IPv6: per /64) in the pending table.
pub const MAX_PENDING_HTTP_CONNS_PER_IP: usize = 8;

/// Maximum lifetime of an incomplete non-blocking HTTP header read before eviction.
const CONN_DEADLINE: Duration = Duration::from_secs(2);

/// How long an asset read or response write may go without progress. Every byte sent restarts
/// it, so a slow link can take as long as it needs while a stalled one is still dropped.
const ASSET_IO_DEADLINE: Duration = Duration::from_secs(10);

/// Chunk size used by the off-tick asset reader when streaming & hashing files (64 KiB).
const ASSET_READ_CHUNK_BYTES: usize = 64 * 1024;

/// Most asset body bytes one connection may stream in a single `poll`. The poll runs on the
/// simulation thread, so a fast local downloader must not hold it for a whole large file.
const ASSET_STREAM_SLICE_BYTES: usize = 4 * ASSET_READ_CHUNK_BYTES;

/// Wall time after which a `poll` stops streaming further asset bytes (all connections).
const ASSET_POLL_TIME_SLICE: Duration = Duration::from_millis(2);

/// Maximum single asset file size served over HTTP (64 MiB).
pub const MAX_ASSET_FILE_BYTES: usize = 64 * 1024 * 1024;

/// Maximum HTTP client response size accepted by [`http_get`] (64 MiB + header allowance).
const MAX_HTTP_CLIENT_RESP_BYTES: usize = MAX_ASSET_FILE_BYTES + 8192;

/// Maximum tracked distinct client IPs in the HTTP rate limiter.
const MAX_TRACKED_HTTP_IPS: usize = 2048;

/// Error returned when validating `ServerConfig::asset_cdn_url`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssetCdnUrlError {
    Empty,
    ControlOrWhitespace,
    UnsupportedScheme,
    InsecureHttpHost,
    UserInfoForbidden,
    InvalidHost,
    InvalidPort,
    QueryOrFragmentForbidden,
    PathTraversal,
}

impl std::fmt::Display for AssetCdnUrlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("asset_cdn_url must not be empty"),
            Self::ControlOrWhitespace => {
                f.write_str("asset_cdn_url must not contain CRLF, control chars, or whitespace")
            }
            Self::UnsupportedScheme => {
                f.write_str("asset_cdn_url must use https:// (or http://127.0.0.1 for local tests)")
            }
            Self::InsecureHttpHost => {
                f.write_str("http:// asset_cdn_url is only permitted for 127.0.0.1 loopback")
            }
            Self::UserInfoForbidden => f.write_str("asset_cdn_url must not contain userinfo ('@')"),
            Self::InvalidHost => f.write_str("asset_cdn_url has an invalid host"),
            Self::InvalidPort => f.write_str("asset_cdn_url has an invalid port"),
            Self::QueryOrFragmentForbidden => {
                f.write_str("asset_cdn_url must not contain query ('?') or fragment ('#')")
            }
            Self::PathTraversal => {
                f.write_str("asset_cdn_url must not contain path traversal or backslashes")
            }
        }
    }
}

impl std::error::Error for AssetCdnUrlError {}

/// Strictly validates `asset_cdn_url` and returns the normalized base URL (without trailing `/`).
///
/// Security rules:
/// - Only `https://` is accepted for remote hosts; `http://` is strictly limited to `127.0.0.1`
///   for local integration tests.
/// - Rejects CRLF, ASCII control characters, whitespace, userinfo (`@`), query/fragment (`?`/`#`),
///   backslashes (`\`), and path traversal (`..`, `.`, `//`, percent-encoded dots/slashes).
pub fn validate_asset_cdn_url(raw: &str) -> Result<String, AssetCdnUrlError> {
    if raw.is_empty() {
        return Err(AssetCdnUrlError::Empty);
    }
    if raw
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7F || b.is_ascii_whitespace())
    {
        return Err(AssetCdnUrlError::ControlOrWhitespace);
    }
    if raw.contains('?') || raw.contains('#') {
        return Err(AssetCdnUrlError::QueryOrFragmentForbidden);
    }
    if raw.contains('\\') {
        return Err(AssetCdnUrlError::PathTraversal);
    }

    let (scheme, rest) = if let Some(r) = raw.strip_prefix("https://") {
        ("https", r)
    } else if let Some(r) = raw.strip_prefix("http://") {
        ("http", r)
    } else {
        return Err(AssetCdnUrlError::UnsupportedScheme);
    };

    let (authority, path_raw) = match rest.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (rest, None),
    };

    if authority.is_empty() {
        return Err(AssetCdnUrlError::InvalidHost);
    }
    if authority.contains('@') {
        return Err(AssetCdnUrlError::UserInfoForbidden);
    }

    let (host, port_opt) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, port_rest)) = after_bracket.split_once(']') else {
            return Err(AssetCdnUrlError::InvalidHost);
        };
        if ipv6.is_empty()
            || !ipv6
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.')
        {
            return Err(AssetCdnUrlError::InvalidHost);
        }
        let port = parse_cdn_port_suffix(port_rest)?;
        (format!("[{ipv6}]"), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p_str)) => {
                if p_str.is_empty() || !p_str.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(AssetCdnUrlError::InvalidPort);
                }
                let port = p_str
                    .parse::<u16>()
                    .map_err(|_| AssetCdnUrlError::InvalidPort)?;
                if port == 0 {
                    return Err(AssetCdnUrlError::InvalidPort);
                }
                (h.to_owned(), Some(port))
            }
            None => (authority.to_owned(), None),
        }
    };

    if host.is_empty()
        || (!host.starts_with('[')
            && !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')))
    {
        return Err(AssetCdnUrlError::InvalidHost);
    }

    if scheme == "http" && host != "127.0.0.1" {
        return Err(AssetCdnUrlError::InsecureHttpHost);
    }

    let mut normalized = match port_opt {
        Some(p) => format!("{scheme}://{host}:{p}"),
        None => format!("{scheme}://{host}"),
    };

    if let Some(path) = path_raw {
        let trimmed = path.trim_end_matches('/');
        if !trimmed.is_empty() {
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("%2e") || lower.contains("%2f") || lower.contains("%5c") {
                return Err(AssetCdnUrlError::PathTraversal);
            }
            for seg in trimmed.split('/') {
                if seg.is_empty() || seg == "." || seg == ".." {
                    return Err(AssetCdnUrlError::PathTraversal);
                }
            }
            normalized.push('/');
            normalized.push_str(trimmed);
        }
    }

    Ok(normalized)
}

fn parse_cdn_port_suffix(port_rest: &str) -> Result<Option<u16>, AssetCdnUrlError> {
    if port_rest.is_empty() {
        return Ok(None);
    }
    let Some(p_str) = port_rest.strip_prefix(':') else {
        return Err(AssetCdnUrlError::InvalidPort);
    };
    if p_str.is_empty() || !p_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AssetCdnUrlError::InvalidPort);
    }
    let port = p_str
        .parse::<u16>()
        .map_err(|_| AssetCdnUrlError::InvalidPort)?;
    if port == 0 {
        return Err(AssetCdnUrlError::InvalidPort);
    }
    Ok(Some(port))
}

/// Inclusive RFC 9110 byte range (`start..=end` out of `total` bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
    pub total: u64,
}

impl ByteRange {
    #[inline]
    pub const fn len(&self) -> u64 {
        self.end - self.start + 1
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        false
    }

    /// Formats the RFC 9110 `Content-Range` header value (`bytes <start>-<end>/<total>`).
    pub fn content_range_header(&self) -> String {
        format!("bytes {}-{}/{}", self.start, self.end, self.total)
    }
}

/// Error returned when an HTTP `Range` header cannot be satisfied (`416 Range Not Satisfiable`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeParseError {
    Malformed,
    MultiRangeUnsupported,
    Unsatisfiable,
}

/// Parses a single RFC 9110 `Range: bytes=<start>-<end>` header value against `total_len`.
///
/// Supports:
/// - `bytes=start-end` (inclusive; `end` clamped to `total_len - 1`)
/// - `bytes=start-` (open-ended to EOF)
/// - `bytes=-suffix` (last `suffix` bytes)
pub fn parse_byte_range(header_val: &str, total_len: u64) -> Result<ByteRange, RangeParseError> {
    let trimmed = header_val.trim();
    let Some((unit, spec)) = trimmed.split_once('=') else {
        return Err(RangeParseError::Malformed);
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return Err(RangeParseError::Malformed);
    }
    let spec = spec.trim();
    if spec.contains(',') {
        return Err(RangeParseError::MultiRangeUnsupported);
    }
    let Some((start_str, end_str)) = spec.split_once('-') else {
        return Err(RangeParseError::Malformed);
    };
    if end_str.contains('-') {
        return Err(RangeParseError::Malformed);
    }
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if total_len == 0 {
        return Err(RangeParseError::Unsatisfiable);
    }

    if start_str.is_empty() {
        // Suffix range: bytes=-<suffix_len>
        if end_str.is_empty() {
            return Err(RangeParseError::Malformed);
        }
        let suffix = end_str
            .parse::<u64>()
            .map_err(|_| RangeParseError::Malformed)?;
        if suffix == 0 {
            return Err(RangeParseError::Unsatisfiable);
        }
        let start = total_len.saturating_sub(suffix);
        return Ok(ByteRange {
            start,
            end: total_len - 1,
            total: total_len,
        });
    }

    let start = start_str
        .parse::<u64>()
        .map_err(|_| RangeParseError::Malformed)?;
    if start >= total_len {
        return Err(RangeParseError::Unsatisfiable);
    }

    let end = if end_str.is_empty() {
        total_len - 1
    } else {
        let parsed_end = end_str
            .parse::<u64>()
            .map_err(|_| RangeParseError::Malformed)?;
        if parsed_end < start {
            return Err(RangeParseError::Unsatisfiable);
        }
        parsed_end.min(total_len - 1)
    };

    Ok(ByteRange {
        start,
        end,
        total: total_len,
    })
}

/// Shared off-tick backend wiring public Ed25519-signed F02 whitelist application endpoints
/// (`/v1/whitelist/{form,apply,withdraw,status,notifications/ack}`) onto [`AssetHttpServer`].
#[derive(Clone)]
pub struct PublicWhitelistBackend {
    pub store: Arc<Mutex<WhitelistAppStore>>,
    pub sqlite_path: Option<PathBuf>,
    pub is_whitelisted_hook: Option<Arc<dyn Fn(&str) -> bool + Send + Sync>>,
    pub webhook_handle: Option<WebhookHandle>,
    pub clock_override: Option<u64>,
}

impl PublicWhitelistBackend {
    pub fn new(store: Arc<Mutex<WhitelistAppStore>>) -> Self {
        Self {
            store,
            sqlite_path: None,
            is_whitelisted_hook: None,
            webhook_handle: None,
            clock_override: None,
        }
    }

    fn now_unix(&self) -> u64 {
        self.clock_override.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        })
    }

    fn persist_if_configured(&self, store: &WhitelistAppStore) -> Result<(), String> {
        let Some(path) = self.sqlite_path.as_deref() else {
            return Ok(());
        };
        if is_in_memory_sqlite_path(path) {
            return Ok(());
        }
        crate::config::precreate_private_db_file(path);
        let mut conn = rusqlite::Connection::open(path)
            .map_err(|e| format!("open whitelist sqlite failed: {e}"))?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        WhitelistAppStore::init_sqlite_schema(&conn)
            .map_err(|e| format!("init whitelist sqlite schema failed: {e}"))?;
        store
            .save_to_sqlite(&mut conn)
            .map_err(|e| format!("save whitelist sqlite failed: {e}"))
    }
}

struct AssetReadJob {
    job_id: u64,
    hash: String,
    rel_path: String,
    disk_path: PathBuf,
    range_header: Option<String>,
}

enum AssetWorkerJob {
    ReadAsset(AssetReadJob),
    PublicWhitelist {
        job_id: u64,
        method: String,
        path: String,
        body: String,
        backend: PublicWhitelistBackend,
    },
}

enum AssetWorkerResult {
    Immediate(Vec<u8>),
    VerifiedStream {
        headers: Vec<u8>,
        file: File,
        remaining: u64,
    },
}

enum ConnPhase {
    ReadingHeaders,
    LoadingAsset {
        job_id: u64,
    },
    WritingResponse,
    StreamingAsset {
        file: File,
        remaining: u64,
        chunk_buf: Vec<u8>,
        chunk_pos: usize,
        chunk_len: usize,
    },
}

struct TrackedHttpBucket {
    bucket: TokenBucket,
    last_seen: Instant,
    /// Last time this bucket denied a request (such entries are evicted last).
    throttled_at: Option<Instant>,
}

/// Limiter / lockout table key: IPv4 as-is, IPv6 aggregated to its /64 prefix.
pub(crate) fn limiter_key(ip: IpAddr) -> IpAddr {
    match crate::bans::canonicalize_ip(ip) {
        IpAddr::V6(v6) => IpAddr::V6(std::net::Ipv6Addr::from((u128::from(v6) >> 64) << 64)),
        v4 => v4,
    }
}

struct PendingHttpConn {
    stream: TcpStream,
    ip: IpAddr,
    req_buf: Vec<u8>,
    expected_total_len: Option<usize>,
    max_req_bytes: usize,
    early_error: Option<Vec<u8>>,
    resp_buf: Vec<u8>,
    resp_written: usize,
    phase: ConnPhase,
    deadline: Instant,
    /// Token already denied when the connection was accepted (answered with 429 once read).
    rate_limited: bool,
    /// Came in on the game port, which serves the connect page and the web API, nothing else.
    page_only: bool,
}

/// Strictly non-blocking pure-Rust HTTP/1.1 BLAKE3 asset delivery server with off-tick chunked I/O,
/// RFC 9110 byte-range resumption (`206 Partial Content` / `416 Range Not Satisfiable`),
/// optional signed-manifest CDN redirect (`asset_cdn_url`), and optional public Ed25519-signed
/// F02 whitelist application endpoints (`/v1/whitelist/*`).
pub struct AssetHttpServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    /// TCP at the game port, so `http://<server>:<game port>` shows the connect page.
    page_listener: Option<TcpListener>,
    /// What the connect page shows; `None` = no page.
    card: Option<ServerCard>,
    /// `/info.json`, `/players.json` and `/dynamic.json`; `None` = all three off.
    web_api: Option<WebApi>,
    asset_cdn_url: Option<String>,
    public_whitelist: Option<PublicWhitelistBackend>,
    ip_buckets: HashMap<IpAddr, TrackedHttpBucket>,
    pending: Vec<PendingHttpConn>,
    io_tx: SyncSender<AssetWorkerJob>,
    io_rx: Receiver<(u64, AssetWorkerResult)>,
    next_job_id: u64,
}

impl AssetHttpServer {
    /// Binds a non-blocking TCP listener at `bind_addr` and spawns a bounded off-tick asset I/O worker.
    pub fn bind(bind_addr: &str) -> io::Result<Self> {
        Self::bind_with_cdn(bind_addr, None)
    }

    /// Binds a non-blocking TCP listener at `bind_addr` with an optional validated `asset_cdn_url`.
    pub fn bind_with_cdn(bind_addr: &str, asset_cdn_url: Option<&str>) -> io::Result<Self> {
        let validated_cdn = match asset_cdn_url {
            Some(raw) => Some(
                validate_asset_cdn_url(raw)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?,
            ),
            None => None,
        };
        let listener = TcpListener::bind(bind_addr)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;
        let (io_tx, job_rx) = mpsc::sync_channel::<AssetWorkerJob>(MAX_PENDING_HTTP_CONNS);
        let (res_tx, io_rx) = mpsc::channel::<(u64, AssetWorkerResult)>();
        let _ = thread::Builder::new()
            .name("larp-asset-io".to_owned())
            .spawn(move || {
                let mut verified = VerifiedAssets::default();
                while let Ok(job) = job_rx.recv() {
                    let (job_id, resp) = match job {
                        AssetWorkerJob::ReadAsset(asset_job) => {
                            let id = asset_job.job_id;
                            (id, verify_asset_streaming_job(&asset_job, &mut verified))
                        }
                        AssetWorkerJob::PublicWhitelist {
                            job_id,
                            method,
                            path,
                            body,
                            backend,
                        } => (
                            job_id,
                            AssetWorkerResult::Immediate(handle_public_whitelist_job(
                                &method, &path, &body, &backend,
                            )),
                        ),
                    };
                    if res_tx.send((job_id, resp)).is_err() {
                        break;
                    }
                }
            });
        Ok(Self {
            listener,
            local_addr,
            page_listener: None,
            card: None,
            web_api: None,
            asset_cdn_url: validated_cdn,
            public_whitelist: None,
            ip_buckets: HashMap::new(),
            pending: Vec::with_capacity(MAX_PENDING_HTTP_CONNS),
            io_tx,
            io_rx,
            next_job_id: 1,
        })
    }

    /// Attaches the shared F02 [`PublicWhitelistBackend`] so remote players can fetch forms and
    /// submit/withdraw/query Ed25519-signed whitelist applications before connecting over UDP.
    pub fn configure_public_whitelist(&mut self, backend: PublicWhitelistBackend) {
        self.public_whitelist = Some(backend);
    }

    /// Turns on the connect page at `/`.
    pub fn set_server_card(&mut self, card: ServerCard) {
        self.card = Some(card);
    }

    /// Turns on the web API endpoints.
    pub fn set_web_api(&mut self, api: WebApi) {
        self.web_api = Some(api);
    }

    /// Also answers on `addr`, with the connect page and the web API only.
    pub fn bind_page_listener(&mut self, addr: SocketAddr) -> io::Result<()> {
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        self.page_listener = Some(listener);
        Ok(())
    }

    /// Keeps the card's name and player count current.
    pub fn update_server_card(&mut self, name: &str, players: usize) {
        if let Some(card) = &mut self.card {
            if card.name != name {
                name.clone_into(&mut card.name);
            }
            card.players = players;
        }
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn asset_cdn_url(&self) -> Option<&str> {
        self.asset_cdn_url.as_deref()
    }

    /// Updates the optional CDN base URL after strictly validating it.
    pub fn set_asset_cdn_url(
        &mut self,
        asset_cdn_url: Option<&str>,
    ) -> Result<(), AssetCdnUrlError> {
        self.asset_cdn_url = match asset_cdn_url {
            Some(raw) => Some(validate_asset_cdn_url(raw)?),
            None => None,
        };
        Ok(())
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Accepts and advances pending non-blocking HTTP/1.1 connections without ever blocking!
    pub fn poll(&mut self, catalog: &ResourceCatalog, now: Instant) {
        self.poll_with(catalog, now, None);
    }

    /// [`Self::poll`], with the running server behind the web API.
    pub fn poll_with(
        &mut self,
        catalog: &ResourceCatalog,
        now: Instant,
        source: Option<&dyn WebApiSource>,
    ) {
        let poll_started = Instant::now();
        // 0. Drain completed off-tick BLAKE3 asset verifications into matching waiting connections.
        while let Ok((job_id, res)) = self.io_rx.try_recv() {
            if let Some(conn) = self
                .pending
                .iter_mut()
                .find(|c| matches!(c.phase, ConnPhase::LoadingAsset { job_id: j } if j == job_id))
            {
                match res {
                    AssetWorkerResult::Immediate(resp) => {
                        conn.resp_buf = resp;
                        conn.resp_written = 0;
                        conn.phase = ConnPhase::WritingResponse;
                        conn.deadline = now + ASSET_IO_DEADLINE;
                    }
                    AssetWorkerResult::VerifiedStream {
                        headers,
                        file,
                        remaining,
                    } => {
                        conn.resp_buf = headers;
                        conn.resp_written = 0;
                        conn.phase = ConnPhase::StreamingAsset {
                            file,
                            remaining,
                            chunk_buf: vec![0u8; ASSET_READ_CHUNK_BYTES],
                            chunk_pos: 0,
                            chunk_len: 0,
                        };
                        conn.deadline = now + ASSET_IO_DEADLINE;
                    }
                }
            }
        }

        // 1. Accept new non-blocking connections up to bounded capacity.
        for page_only in [false, true] {
            for _ in 0..MAX_ACCEPT_PER_POLL {
                if self.pending.len() >= MAX_PENDING_HTTP_CONNS {
                    break;
                }
                let accepted = match &self.page_listener {
                    Some(listener) if page_only => listener.accept(),
                    None if page_only => break,
                    _ => self.listener.accept(),
                };
                match accepted {
                    Ok((stream, peer)) => {
                        if stream.set_nonblocking(true).is_err() {
                            continue;
                        }
                        // Per-IP (IPv6: /64) concurrent connection cap; excess sockets are closed.
                        let key = limiter_key(peer.ip());
                        let open = self
                            .pending
                            .iter()
                            .filter(|c| limiter_key(c.ip) == key)
                            .count();
                        if open >= MAX_PENDING_HTTP_CONNS_PER_IP {
                            continue;
                        }
                        // Charge the rate limiter at accept time, before any request bytes are read.
                        let rate_limited = !self.allow_ip(peer.ip(), now);
                        self.pending.push(PendingHttpConn {
                            stream,
                            ip: peer.ip(),
                            req_buf: Vec::with_capacity(512),
                            expected_total_len: None,
                            max_req_bytes: MAX_HTTP_REQ_BYTES,
                            early_error: None,
                            resp_buf: Vec::new(),
                            resp_written: 0,
                            phase: ConnPhase::ReadingHeaders,
                            deadline: now + CONN_DEADLINE,
                            rate_limited,
                            page_only,
                        });
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::Interrupted =>
                    {
                        break;
                    }
                    Err(e) => {
                        tracing::debug!(%e, "asset HTTP accept error");
                        break;
                    }
                }
            }
        }

        // 2. Advance every active connection with strictly non-blocking read/write!
        let mut idx = 0usize;
        while idx < self.pending.len() {
            if now >= self.pending[idx].deadline {
                let _ = self.pending[idx].stream.shutdown(Shutdown::Both);
                self.pending.swap_remove(idx);
                continue;
            }

            let mut done = false;
            let mut ready_to_build = false;

            if matches!(self.pending[idx].phase, ConnPhase::ReadingHeaders) {
                let mut tmp = [0u8; 2048];
                loop {
                    let remaining = self.pending[idx]
                        .max_req_bytes
                        .saturating_sub(self.pending[idx].req_buf.len());
                    if remaining == 0 {
                        ready_to_build = true;
                        break;
                    }
                    let cap = tmp.len().min(remaining);
                    match self.pending[idx].stream.read(&mut tmp[..cap]) {
                        Ok(0) => {
                            ready_to_build = true;
                            break;
                        }
                        Ok(n) => {
                            let conn = &mut self.pending[idx];
                            conn.req_buf.extend_from_slice(&tmp[..n]);
                            if conn.expected_total_len.is_none()
                                && let Some(hdr_end) =
                                    conn.req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                match inspect_public_body_framing(&conn.req_buf[..hdr_end]) {
                                    Ok(Some(content_len)) => {
                                        let total = hdr_end
                                            .saturating_add(4)
                                            .saturating_add(content_len);
                                        conn.max_req_bytes = total;
                                        conn.expected_total_len = Some(total);
                                        conn.req_buf
                                            .reserve(total.saturating_sub(conn.req_buf.len()));
                                    }
                                    Ok(None) => {
                                        ready_to_build = true;
                                        break;
                                    }
                                    Err((status_line, json_err)) => {
                                        conn.early_error = Some(build_http_response(
                                            status_line,
                                            "application/json",
                                            &[],
                                            json_err.as_bytes(),
                                        ));
                                        ready_to_build = true;
                                        break;
                                    }
                                }
                            }
                            if let Some(target_len) = conn.expected_total_len
                                && conn.req_buf.len() >= target_len
                            {
                                ready_to_build = true;
                                break;
                            }
                        }
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::Interrupted =>
                        {
                            break;
                        }
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if !done && ready_to_build {
                let allowed = !self.pending[idx].rate_limited;
                if !allowed {
                    self.pending[idx].resp_buf = build_http_response(
                        "429 Too Many Requests",
                        "text/plain",
                        &[],
                        b"rate limit exceeded",
                    );
                    self.pending[idx].resp_written = 0;
                    self.pending[idx].phase = ConnPhase::WritingResponse;
                } else if let Some(err_resp) = self.pending[idx].early_error.take() {
                    self.pending[idx].resp_buf = err_resp;
                    self.pending[idx].resp_written = 0;
                    self.pending[idx].phase = ConnPhase::WritingResponse;
                } else {
                    let conn = &self.pending[idx];
                    let api = self.web_api.as_mut().and_then(|api| {
                        route_web_api(api, &conn.req_buf, limiter_key(conn.ip), now, source)
                    });
                    let page = api.or_else(|| {
                        self.card
                            .as_ref()
                            .and_then(|card| route_connect_page(&conn.req_buf, card))
                    });
                    let decision = match page {
                        Some(resp) => RouteDecision::Immediate(resp),
                        None if self.pending[idx].page_only => RouteDecision::Immediate(
                            build_http_response("404 Not Found", "text/plain", &[], b"not found"),
                        ),
                        None => route_request(
                            &self.pending[idx].req_buf,
                            catalog,
                            self.asset_cdn_url.as_deref(),
                            self.public_whitelist.as_ref(),
                        ),
                    };
                    match decision {
                        RouteDecision::Immediate(resp) => {
                            self.pending[idx].resp_buf = resp;
                            self.pending[idx].resp_written = 0;
                            self.pending[idx].phase = ConnPhase::WritingResponse;
                        }
                        RouteDecision::PublicWhitelist {
                            method,
                            path,
                            body,
                            backend,
                        } => {
                            let job_id = self.next_job_id;
                            self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
                            let job = AssetWorkerJob::PublicWhitelist {
                                job_id,
                                method,
                                path,
                                body,
                                backend,
                            };
                            if self.io_tx.try_send(job).is_ok() {
                                self.pending[idx].phase = ConnPhase::LoadingAsset { job_id };
                                self.pending[idx].deadline = now + ASSET_IO_DEADLINE;
                            } else {
                                self.pending[idx].resp_buf = build_http_response(
                                    "503 Service Unavailable",
                                    "application/json",
                                    &[],
                                    br#"{"error":"public whitelist worker busy"}"#,
                                );
                                self.pending[idx].resp_written = 0;
                                self.pending[idx].phase = ConnPhase::WritingResponse;
                            }
                        }
                        RouteDecision::ReadAsset {
                            hash,
                            rel_path,
                            disk_path,
                            range_header,
                        } => {
                            let job_id = self.next_job_id;
                            self.next_job_id = self.next_job_id.wrapping_add(1).max(1);
                            let job = AssetWorkerJob::ReadAsset(AssetReadJob {
                                job_id,
                                hash,
                                rel_path,
                                disk_path,
                                range_header,
                            });
                            if self.io_tx.try_send(job).is_ok() {
                                self.pending[idx].phase = ConnPhase::LoadingAsset { job_id };
                                self.pending[idx].deadline = now + ASSET_IO_DEADLINE;
                            } else {
                                self.pending[idx].resp_buf = build_http_response(
                                    "503 Service Unavailable",
                                    "text/plain",
                                    &[],
                                    b"asset I/O queue busy",
                                );
                                self.pending[idx].resp_written = 0;
                                self.pending[idx].phase = ConnPhase::WritingResponse;
                            }
                        }
                    }
                }
            }

            if !done && matches!(self.pending[idx].phase, ConnPhase::WritingResponse) {
                loop {
                    let conn = &mut self.pending[idx];
                    if conn.resp_written >= conn.resp_buf.len() {
                        let _ = conn.stream.flush();
                        let _ = conn.stream.shutdown(Shutdown::Write);
                        done = true;
                        break;
                    }
                    match conn.stream.write(&conn.resp_buf[conn.resp_written..]) {
                        Ok(0) => {
                            done = true;
                            break;
                        }
                        Ok(n) => {
                            conn.resp_written += n;
                            conn.deadline = now + ASSET_IO_DEADLINE;
                        }
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::Interrupted =>
                        {
                            break;
                        }
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if !done && matches!(self.pending[idx].phase, ConnPhase::StreamingAsset { .. }) {
                let mut slice_bytes = 0usize;
                loop {
                    // The rest of the file goes out on later polls.
                    if slice_bytes >= ASSET_STREAM_SLICE_BYTES
                        || poll_started.elapsed() >= ASSET_POLL_TIME_SLICE
                    {
                        break;
                    }
                    let conn = &mut self.pending[idx];
                    // First flush HTTP headers in resp_buf.
                    if conn.resp_written < conn.resp_buf.len() {
                        match conn.stream.write(&conn.resp_buf[conn.resp_written..]) {
                            Ok(0) => {
                                done = true;
                                break;
                            }
                            Ok(n) => {
                                conn.resp_written += n;
                                conn.deadline = now + ASSET_IO_DEADLINE;
                                continue;
                            }
                            Err(e)
                                if e.kind() == io::ErrorKind::WouldBlock
                                    || e.kind() == io::ErrorKind::Interrupted =>
                            {
                                break;
                            }
                            Err(_) => {
                                done = true;
                                break;
                            }
                        }
                    }
                    let ConnPhase::StreamingAsset {
                        file,
                        remaining,
                        chunk_buf,
                        chunk_pos,
                        chunk_len,
                    } = &mut conn.phase
                    else {
                        break;
                    };
                    if *chunk_pos < *chunk_len {
                        match conn.stream.write(&chunk_buf[*chunk_pos..*chunk_len]) {
                            Ok(0) => {
                                done = true;
                                break;
                            }
                            Ok(n) => {
                                *chunk_pos += n;
                                slice_bytes += n;
                                conn.deadline = now + ASSET_IO_DEADLINE;
                                continue;
                            }
                            Err(e)
                                if e.kind() == io::ErrorKind::WouldBlock
                                    || e.kind() == io::ErrorKind::Interrupted =>
                            {
                                break;
                            }
                            Err(_) => {
                                done = true;
                                break;
                            }
                        }
                    }
                    if *remaining == 0 {
                        let _ = conn.stream.flush();
                        let _ = conn.stream.shutdown(Shutdown::Write);
                        done = true;
                        break;
                    }
                    let to_read = (*remaining).min(chunk_buf.len() as u64) as usize;
                    match file.read(&mut chunk_buf[..to_read]) {
                        Ok(0) => {
                            let _ = conn.stream.flush();
                            let _ = conn.stream.shutdown(Shutdown::Write);
                            done = true;
                            break;
                        }
                        Ok(n) => {
                            *chunk_pos = 0;
                            *chunk_len = n;
                            *remaining = remaining.saturating_sub(n as u64);
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => {
                            done = true;
                            break;
                        }
                    }
                }
            }

            if done {
                self.pending.swap_remove(idx);
            } else {
                idx += 1;
            }
        }
    }

    fn allow_ip(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = limiter_key(ip);
        if self.ip_buckets.len() >= MAX_TRACKED_HTTP_IPS && !self.ip_buckets.contains_key(&ip) {
            self.ip_buckets.retain(|_, b| {
                now.saturating_duration_since(b.last_seen) < Duration::from_secs(60)
            });
            if self.ip_buckets.len() >= MAX_TRACKED_HTTP_IPS {
                // Admit the new source by evicting the least-recently-seen entry, sparing
                // recently throttled ones so an IP rotation flood cannot reset active limits.
                let victim = self
                    .ip_buckets
                    .iter()
                    .min_by_key(|(_, b)| {
                        let throttled = b.throttled_at.is_some_and(|t| {
                            now.saturating_duration_since(t) < Duration::from_secs(60)
                        });
                        (throttled, b.last_seen)
                    })
                    .map(|(k, _)| *k);
                if let Some(k) = victim {
                    self.ip_buckets.remove(&k);
                }
            }
        }
        let tracked = self
            .ip_buckets
            .entry(ip)
            .or_insert_with(|| TrackedHttpBucket {
                bucket: TokenBucket::new(60.0, 30.0, now),
                last_seen: now,
                throttled_at: None,
            });
        tracked.last_seen = now;
        let ok = tracked.bucket.allow(1.0, now);
        if !ok {
            tracked.throttled_at = Some(now);
        }
        ok
    }
}

enum RouteDecision {
    Immediate(Vec<u8>),
    PublicWhitelist {
        method: String,
        path: String,
        body: String,
        backend: PublicWhitelistBackend,
    },
    ReadAsset {
        hash: String,
        rel_path: String,
        disk_path: PathBuf,
        range_header: Option<String>,
    },
}

fn is_public_whitelist_post_path(path: &str) -> bool {
    matches!(
        path,
        "/v1/whitelist/apply"
            | "/v1/whitelist/withdraw"
            | "/v1/whitelist/status"
            | "/v1/whitelist/notifications/ack"
    )
}

fn inspect_public_body_framing(
    header_bytes: &[u8],
) -> Result<Option<usize>, (&'static str, &'static str)> {
    let Ok(hdrs) = std::str::from_utf8(header_bytes) else {
        return Err(("400 Bad Request", r#"{"error":"invalid UTF-8 headers"}"#));
    };
    let mut first = hdrs.lines().next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("");
    let path = first.next().unwrap_or("").split('?').next().unwrap_or("");
    if method != "POST" || !is_public_whitelist_post_path(path) {
        return Ok(None);
    }
    let mut seen_cl: Option<usize> = None;
    for line in hdrs.lines().skip(1) {
        let trimmed = line.trim_end_matches('\r');
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("transfer-encoding") {
            return Err((
                "400 Bad Request",
                r#"{"error":"Transfer-Encoding is forbidden"}"#,
            ));
        }
        if key.eq_ignore_ascii_case("content-length") {
            if seen_cl.is_some() {
                return Err((
                    "400 Bad Request",
                    r#"{"error":"duplicate Content-Length header"}"#,
                ));
            }
            let parsed = val.parse::<usize>().map_err(|_| {
                (
                    "400 Bad Request",
                    r#"{"error":"invalid Content-Length header"}"#,
                )
            })?;
            if parsed > MAX_PUBLIC_WHITELIST_BODY_BYTES {
                return Err((
                    "413 Payload Too Large",
                    r#"{"error":"whitelist request body exceeds 32 KiB limit"}"#,
                ));
            }
            seen_cl = Some(parsed);
        }
    }
    Ok(Some(seen_cl.unwrap_or(0)))
}

fn http_status_line(code: u16) -> &'static str {
    match code {
        200 => "200 OK",
        201 => "201 Created",
        400 => "400 Bad Request",
        401 => "401 Unauthorized",
        403 => "403 Forbidden",
        404 => "404 Not Found",
        409 => "409 Conflict",
        413 => "413 Payload Too Large",
        429 => "429 Too Many Requests",
        503 => "503 Service Unavailable",
        _ => "500 Internal Server Error",
    }
}

fn handle_public_whitelist_job(
    method: &str,
    path: &str,
    body_str: &str,
    backend: &PublicWhitelistBackend,
) -> Vec<u8> {
    let now_unix = backend.now_unix();
    let (status, json) = match (method, path) {
        ("GET", "/v1/whitelist/form") => {
            let store = backend.store.lock().unwrap_or_else(|e| e.into_inner());
            (200, encode_form_spec_response(&store))
        }
        ("POST", "/v1/whitelist/apply") => match parse_signed_submit_json(body_str) {
            Err(e) => (400, encode_error_json(&e)),
            Ok(req) => {
                let mut store = backend.store.lock().unwrap_or_else(|e| e.into_inner());
                let candidate_id = req.verify(store.server_id(), now_unix).ok();
                let already_wl = candidate_id.as_ref().is_some_and(|cid| {
                    let cid = cid.as_str();
                    backend
                        .is_whitelisted_hook
                        .as_ref()
                        .is_some_and(|f| f(cid))
                        || store.is_identity_admitted(cid)
                });
                match store.submit_signed(&req, already_wl, now_unix) {
                    Ok(outcome) => {
                        if let Err(err) = backend.persist_if_configured(&store) {
                            (500, encode_error_json(&err))
                        } else {
                            if let (Some(wh), Some(url), Some(ev)) = (
                                backend.webhook_handle.as_ref(),
                                store.config().discord_webhook_url.as_deref(),
                                outcome.discord_event.as_ref(),
                            ) {
                                let _ = dispatch_discord_webhook(wh, url, ev);
                            }
                            (201, encode_submit_response(&outcome.record))
                        }
                    }
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                }
            }
        },
        ("POST", "/v1/whitelist/withdraw") => match parse_signed_withdraw_json(body_str) {
            Err(e) => (400, encode_error_json(&e)),
            Ok(req) => {
                let mut store = backend.store.lock().unwrap_or_else(|e| e.into_inner());
                match store.withdraw_signed(&req, now_unix) {
                    Ok(rec) => {
                        if let Err(err) = backend.persist_if_configured(&store) {
                            (500, encode_error_json(&err))
                        } else {
                            (200, encode_submit_response(&rec))
                        }
                    }
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                }
            }
        },
        ("POST", "/v1/whitelist/status") => match parse_signed_status_query_json(body_str) {
            Err(e) => (400, encode_error_json(&e)),
            Ok(req) => {
                let mut store = backend.store.lock().unwrap_or_else(|e| e.into_inner());
                let candidate_id = req.verify(store.server_id(), now_unix).ok();
                let is_wl = candidate_id.as_ref().is_some_and(|cid| {
                    let cid = cid.as_str();
                    backend
                        .is_whitelisted_hook
                        .as_ref()
                        .is_some_and(|f| f(cid))
                        || store.is_identity_admitted(cid)
                });
                match store.query_status_signed(&req, is_wl, now_unix) {
                    Ok(st) => (200, encode_status_response(&st)),
                    Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                }
            }
        },
        ("POST", "/v1/whitelist/notifications/ack") => {
            match parse_signed_notification_ack_json(body_str) {
                Err(e) => (400, encode_error_json(&e)),
                Ok(req) => {
                    let mut store = backend.store.lock().unwrap_or_else(|e| e.into_inner());
                    match store.ack_notifications_signed(&req, now_unix) {
                        Ok(acked) => {
                            if let Err(err) = backend.persist_if_configured(&store) {
                                (500, encode_error_json(&err))
                            } else {
                                (200, format!(r#"{{"ok":true,"acknowledged":{acked}}}"#))
                            }
                        }
                        Err(e) => (e.http_status(), encode_error_json(&e.to_string())),
                    }
                }
            }
        }
        _ => (404, r#"{"error":"not found"}"#.to_owned()),
    };
    build_http_response(
        http_status_line(status),
        "application/json",
        &[("Cache-Control", "no-store")],
        json.as_bytes(),
    )
}

fn extract_header_value<'a>(req_str: &'a str, target_name: &str) -> Option<&'a str> {
    for line in req_str.lines().skip(1) {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case(target_name)
        {
            return Some(v.trim());
        }
    }
    None
}

fn inject_cdn_base_url_into_manifest(manifest_json: &str, cdn_base_url: Option<&str>) -> String {
    let Some(cdn) = cdn_base_url else {
        return manifest_json.to_owned();
    };
    let escaped: String = cdn
        .chars()
        .map(|ch| match ch {
            '"' => "\\\"".to_owned(),
            '\\' => "\\\\".to_owned(),
            c => c.to_string(),
        })
        .collect();
    if let Some(rest) = manifest_json.strip_prefix('{') {
        format!(r#"{{"cdn_base_url":"{escaped}",{rest}"#)
    } else {
        manifest_json.to_owned()
    }
}

fn is_safe_url_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.contains('/')
        && !seg.contains('\\')
        && !seg.contains('%')
        && !seg.bytes().any(|b| b <= 0x20 || b == 0x7F)
}

fn parse_stream_resource_path(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/resources/")?;
    let (res_name, after_res) = rest.split_once("/stream/")?;
    if !is_safe_url_segment(res_name) || after_res.is_empty() {
        return None;
    }
    for seg in after_res.split('/') {
        if !is_safe_url_segment(seg) {
            return None;
        }
    }
    Some((res_name, after_res))
}

/// Answers `/info.json`, `/players.json` and `/dynamic.json`; `None` for anything else.
fn route_web_api(
    api: &mut WebApi,
    req_buf: &[u8],
    limiter_ip: IpAddr,
    now: Instant,
    source: Option<&dyn WebApiSource>,
) -> Option<Vec<u8>> {
    let req_str = std::str::from_utf8(req_buf).ok()?;
    let mut parts = req_str.lines().next()?.split_whitespace();
    let method = parts.next()?;
    // Only the header carries the token: a query string ends up in logs and browser history.
    let path = parts.next()?.split('?').next()?;
    let token = extract_header_value(req_str, web_api::PLAYERS_TOKEN_HEADER);
    let resp = api.route(method, path, token, limiter_ip, now, source)?;
    let mut headers = vec![("Cache-Control", "no-store")];
    if resp.cors {
        headers.push(("Access-Control-Allow-Origin", "*"));
    }
    Some(build_http_response(
        resp.status,
        "application/json; charset=utf-8",
        &headers,
        resp.body.as_bytes(),
    ))
}

/// Answers the connect page's own paths; `None` for anything else.
fn route_connect_page(req_buf: &[u8], card: &ServerCard) -> Option<Vec<u8>> {
    let req_str = std::str::from_utf8(req_buf).ok()?;
    let mut parts = req_str.lines().next()?.split_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    match parts.next()?.split('?').next()? {
        "/" => {
            let host = extract_header_value(req_str, "Host").unwrap_or("");
            Some(match connect_page::render(card, host) {
                Some(page) => build_http_response(
                    "200 OK",
                    "text/html; charset=utf-8",
                    &[
                        ("Cache-Control", "no-store"),
                        (
                            "Content-Security-Policy",
                            connect_page::CONTENT_SECURITY_POLICY,
                        ),
                        ("Referrer-Policy", "no-referrer"),
                    ],
                    page.as_bytes(),
                ),
                None => build_http_response(
                    "400 Bad Request",
                    "text/plain",
                    &[],
                    b"missing or invalid Host header",
                ),
            })
        }
        connect_page::SCRIPT_PATH => Some(build_http_response(
            "200 OK",
            "text/javascript; charset=utf-8",
            &[("Cache-Control", "max-age=3600")],
            connect_page::SCRIPT.as_bytes(),
        )),
        _ => None,
    }
}

fn route_request(
    req_buf: &[u8],
    catalog: &ResourceCatalog,
    asset_cdn_url: Option<&str>,
    public_whitelist: Option<&PublicWhitelistBackend>,
) -> RouteDecision {
    if req_buf.is_empty() {
        return RouteDecision::Immediate(build_http_response(
            "400 Bad Request",
            "text/plain",
            &[],
            b"empty request",
        ));
    }
    let Ok(req_str) = std::str::from_utf8(req_buf) else {
        return RouteDecision::Immediate(build_http_response(
            "400 Bad Request",
            "text/plain",
            &[],
            b"invalid utf-8",
        ));
    };
    let Some(first_line) = req_str.lines().next() else {
        return RouteDecision::Immediate(build_http_response(
            "400 Bad Request",
            "text/plain",
            &[],
            b"malformed request",
        ));
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let path = raw_path.split('?').next().unwrap_or("");
    let range_header = extract_header_value(req_str, "Range").map(str::to_owned);

    // Public Ed25519-signed F02 whitelist application endpoints (off-tick worker execution).
    if (method == "GET" && path == "/v1/whitelist/form")
        || (method == "POST" && is_public_whitelist_post_path(path))
    {
        let Some(backend) = public_whitelist else {
            return RouteDecision::Immediate(build_http_response(
                "404 Not Found",
                "application/json",
                &[],
                br#"{"error":"whitelist applications not configured"}"#,
            ));
        };
        let body = req_str
            .split_once("\r\n\r\n")
            .map(|(_, b)| b.to_owned())
            .unwrap_or_default();
        return RouteDecision::PublicWhitelist {
            method: method.to_owned(),
            path: path.to_owned(),
            body,
            backend: backend.clone(),
        };
    }

    if method != "GET" {
        return RouteDecision::Immediate(build_http_response(
            "405 Method Not Allowed",
            "text/plain",
            &[],
            b"only GET is supported",
        ));
    }

    // `/manifest` is ALWAYS served directly from the authoritative game server (never redirected!)
    // and preserves BLAKE3 hashes for every file even when `asset_cdn_url` is advertised.
    if path == "/manifest" {
        let base_json = catalog.active_client_manifest_json();
        let body = inject_cdn_base_url_into_manifest(&base_json, asset_cdn_url);
        return RouteDecision::Immediate(build_http_response(
            "200 OK",
            "application/json",
            &[("Cache-Control", "no-cache")],
            body.as_bytes(),
        ));
    }

    if let Some(hash) = path.strip_prefix("/asset/") {
        // Strict 64-hex lookup rejects any path traversal (`..`, `/`, `\`, unknown hash).
        let Some(entry) = catalog.lookup_client_asset_by_hash(hash) else {
            return RouteDecision::Immediate(build_http_response(
                "404 Not Found",
                "text/plain",
                &[],
                b"asset not found in active manifest",
            ));
        };
        return RouteDecision::ReadAsset {
            hash: hash.to_owned(),
            rel_path: entry.rel_path.clone(),
            disk_path: entry.disk_path.clone(),
            range_header,
        };
    }

    if let Some((res_name, stream_file)) = parse_stream_resource_path(path) {
        let expected_rel = format!("stream/{stream_file}");
        let entry_opt = catalog
            .running()
            .get(res_name)
            .and_then(|bundle| bundle.client_files().find(|f| f.rel_path == expected_rel));
        let Some(entry) = entry_opt else {
            return RouteDecision::Immediate(build_http_response(
                "404 Not Found",
                "text/plain",
                &[],
                b"stream asset not found in active manifest",
            ));
        };
        if let Some(cdn) = asset_cdn_url {
            let location = format!("{cdn}/resources/{res_name}/stream/{stream_file}");
            return RouteDecision::Immediate(build_http_response(
                "302 Found",
                "text/plain",
                &[
                    ("Location", location.as_str()),
                    ("X-Content-BLAKE3", entry.blake3_hex.as_str()),
                    ("Cache-Control", "no-store"),
                ],
                b"redirecting to asset CDN",
            ));
        }
        return RouteDecision::ReadAsset {
            hash: entry.blake3_hex.clone(),
            rel_path: entry.rel_path.clone(),
            disk_path: entry.disk_path.clone(),
            range_header,
        };
    }

    RouteDecision::Immediate(build_http_response(
        "404 Not Found",
        "text/plain",
        &[],
        b"not found",
    ))
}

/// Most files the asset worker remembers as verified.
const MAX_VERIFIED_ASSETS: usize = 4096;

/// Files the asset worker already hashed, by path, with the size and modification time they had
/// then. A request for a file that still has both is served without reading and hashing the
/// whole file again; any change to either makes the worker hash it again.
#[derive(Default)]
struct VerifiedAssets {
    by_path: HashMap<PathBuf, (u64, SystemTime, String)>,
    /// Files hashed so far (tests read it to see whether the cache was used).
    hashed: u64,
    /// Verified files read through without hashing, to load their pages before streaming.
    read_through: u64,
}

/// Reads a file to its end and drops the bytes, so its pages are in memory before the simulation
/// thread streams it. Returns false on a read error.
fn read_through(file: &mut File) -> bool {
    let mut chunk = [0u8; ASSET_READ_CHUNK_BYTES];
    loop {
        match file.read(&mut chunk) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

impl VerifiedAssets {
    fn is_verified(&self, path: &PathBuf, len: u64, modified: SystemTime, hash: &str) -> bool {
        self.by_path
            .get(path)
            .is_some_and(|(l, m, h)| *l == len && *m == modified && h == hash)
    }

    fn remember(&mut self, path: &PathBuf, len: u64, modified: SystemTime, hash: &str) {
        if self.by_path.len() >= MAX_VERIFIED_ASSETS && !self.by_path.contains_key(path) {
            self.by_path.clear();
        }
        self.by_path
            .insert(path.clone(), (len, modified, hash.to_owned()));
    }
}

fn verify_asset_streaming_job(
    job: &AssetReadJob,
    verified: &mut VerifiedAssets,
) -> AssetWorkerResult {
    let Ok(mut file) = File::open(&job.disk_path) else {
        return AssetWorkerResult::Immediate(build_http_response(
            "404 Not Found",
            "text/plain",
            &[],
            b"asset file unavailable",
        ));
    };
    let stamp = file
        .metadata()
        .ok()
        .and_then(|m| Some((m.len(), m.modified().ok()?)));
    if let Some((len, modified)) = stamp
        && len <= MAX_ASSET_FILE_BYTES as u64
        && verified.is_verified(&job.disk_path, len, modified, &job.hash)
    {
        // Still read the file through here, only without hashing it: the simulation thread
        // streams it with blocking reads, so its pages must be in memory before the handoff,
        // as the hashing pass used to ensure. A warm read costs about a sixth of read + hash.
        if !read_through(&mut file) {
            return AssetWorkerResult::Immediate(build_http_response(
                "404 Not Found",
                "text/plain",
                &[],
                b"asset file read failed",
            ));
        }
        verified.read_through = verified.read_through.saturating_add(1);
        return serve_verified_asset(job, file, len);
    }
    verified.hashed = verified.hashed.saturating_add(1);
    let mut hasher = blake3::Hasher::new();
    let mut chunk = [0u8; ASSET_READ_CHUNK_BYTES];
    let mut total_bytes: u64 = 0;
    {
        let mut limited = (&mut file).take((MAX_ASSET_FILE_BYTES as u64) + 1);
        loop {
            match limited.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    total_bytes = total_bytes.saturating_add(n as u64);
                    if total_bytes > MAX_ASSET_FILE_BYTES as u64 {
                        return AssetWorkerResult::Immediate(build_http_response(
                            "413 Payload Too Large",
                            "text/plain",
                            &[],
                            b"asset exceeds maximum allowed size",
                        ));
                    }
                    hasher.update(&chunk[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    return AssetWorkerResult::Immediate(build_http_response(
                        "404 Not Found",
                        "text/plain",
                        &[],
                        b"asset file read failed",
                    ));
                }
            }
        }
    }

    let actual_hash = hasher.finalize().to_hex().to_string();
    if actual_hash != job.hash {
        tracing::warn!(
            expected = %job.hash,
            actual = %actual_hash,
            path = %job.rel_path,
            "refusing to serve asset whose disk contents changed since manifest hash"
        );
        return AssetWorkerResult::Immediate(build_http_response(
            "409 Conflict",
            "text/plain",
            &[],
            b"asset hash mismatch (run refresh/restart)",
        ));
    }
    if let Some((len, modified)) = stamp
        && len == total_bytes
    {
        verified.remember(&job.disk_path, len, modified, &job.hash);
    }
    serve_verified_asset(job, file, total_bytes)
}

/// Builds the response for an asset whose contents match its manifest hash.
fn serve_verified_asset(job: &AssetReadJob, mut file: File, total_bytes: u64) -> AssetWorkerResult {
    use std::io::{Seek, SeekFrom};

    let etag = format!("\"{}\"", job.hash);
    if let Some(raw_range) = job.range_header.as_deref() {
        let range = match parse_byte_range(raw_range, total_bytes) {
            Ok(r) => r,
            Err(_) => {
                let cr = format!("bytes */{total_bytes}");
                return AssetWorkerResult::Immediate(build_http_response(
                    "416 Range Not Satisfiable",
                    "text/plain",
                    &[("Accept-Ranges", "bytes"), ("Content-Range", cr.as_str())],
                    b"range not satisfiable",
                ));
            }
        };
        if file.seek(SeekFrom::Start(range.start)).is_err() {
            return AssetWorkerResult::Immediate(build_http_response(
                "500 Internal Server Error",
                "text/plain",
                &[],
                b"asset seek failed",
            ));
        }
        let range_len = range.len();
        let content_range = range.content_range_header();
        let headers = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Type: application/octet-stream\r\nX-Content-Type-Options: nosniff\r\nAccept-Ranges: bytes\r\nContent-Range: {content_range}\r\nContent-Length: {range_len}\r\nConnection: close\r\nETag: {etag}\r\nX-Content-BLAKE3: {}\r\nCache-Control: public, max-age=31536000, immutable\r\n\r\n",
            job.hash
        )
        .into_bytes();
        return AssetWorkerResult::VerifiedStream {
            headers,
            file,
            remaining: range_len,
        };
    }

    if file.seek(SeekFrom::Start(0)).is_err() {
        return AssetWorkerResult::Immediate(build_http_response(
            "500 Internal Server Error",
            "text/plain",
            &[],
            b"asset seek failed",
        ));
    }

    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nX-Content-Type-Options: nosniff\r\nAccept-Ranges: bytes\r\nContent-Length: {total_bytes}\r\nConnection: close\r\nETag: {etag}\r\nX-Content-BLAKE3: {}\r\nCache-Control: public, max-age=31536000, immutable\r\n\r\n",
        job.hash
    )
    .into_bytes();

    AssetWorkerResult::VerifiedStream {
        headers,
        file,
        remaining: total_bytes,
    }
}

/// Client-side helper: fetches `GET /manifest` JSON from an [`AssetHttpServer`].
pub fn fetch_manifest(addr: SocketAddr) -> io::Result<String> {
    let (status, body) = http_get(addr, "/manifest")?;
    if status != 200 {
        return Err(io::Error::other(format!("HTTP {status} fetching manifest")));
    }
    String::from_utf8(body).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Client-side helper: downloads `/asset/<blake3_hex>` and verifies its BLAKE3 hash!
pub fn download_and_verify_asset(addr: SocketAddr, blake3_hex: &str) -> io::Result<Vec<u8>> {
    let (status, body) = http_get(addr, &format!("/asset/{blake3_hex}"))?;
    if status != 200 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("HTTP {status} downloading asset {blake3_hex}"),
        ));
    }
    let actual = blake3::hash(&body).to_hex().to_string();
    if actual != blake3_hex {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("BLAKE3 verification failed: expected {blake3_hex}, got {actual}"),
        ));
    }
    Ok(body)
}

/// Minimal pure-Rust HTTP/1.1 GET client returning `(status_code, body_bytes)`.
pub fn http_get(addr: SocketAddr, path: &str) -> io::Result<(u16, Vec<u8>)> {
    let (status, _headers, body) = http_get_with_headers(addr, path, &[])?;
    Ok((status, body))
}

/// Pure-Rust HTTP/1.1 GET client supporting custom request headers (e.g. `Range`) and returning
/// `(status_code, lowercase_response_headers, body_bytes)`.
pub fn http_get_with_headers(
    addr: SocketAddr,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> io::Result<(u16, HashMap<String, String>, Vec<u8>)> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut req = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut resp = Vec::new();
    (&mut stream)
        .take((MAX_HTTP_CLIENT_RESP_BYTES as u64) + 1)
        .read_to_end(&mut resp)?;
    if resp.len() > MAX_HTTP_CLIENT_RESP_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "HTTP response exceeds maximum allowed size",
        ));
    }
    let split = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let header_str = std::str::from_utf8(&resp[..split])
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut lines = header_str.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing HTTP status code"))?;
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.trim_end_matches('\r').split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Ok((status, headers, resp[split + 4..].to_vec()))
}

fn build_http_response(
    status: &str,
    content_type: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> Vec<u8> {
    let mut head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nX-Content-Type-Options: nosniff\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body);
    out
}

#[cfg(test)]
mod tests {

    #[test]
    fn an_unchanged_asset_is_not_hashed_again_and_a_changed_one_is() {
        let dir = std::env::temp_dir().join(format!("asset_verify_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.bin");
        let data = vec![7u8; 4 * 1024 * 1024];
        std::fs::write(&path, &data).unwrap();
        let hash = blake3::hash(&data).to_hex().to_string();
        let job = AssetReadJob {
            job_id: 1,
            hash: hash.clone(),
            rel_path: "big.bin".to_owned(),
            disk_path: path.clone(),
            range_header: None,
        };
        let mut verified = VerifiedAssets::default();
        for _ in 0..5 {
            assert!(matches!(
                verify_asset_streaming_job(&job, &mut verified),
                AssetWorkerResult::VerifiedStream { .. }
            ));
        }
        assert_eq!(
            verified.hashed, 1,
            "an unchanged file is hashed once, not per request"
        );
        assert_eq!(
            verified.read_through, 4,
            "a verified file is still read through before it is handed to the simulation thread"
        );

        // A different file at the same path (other size and time) is hashed again and refused.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&path, b"changed").unwrap();
        assert!(matches!(
            verify_asset_streaming_job(&job, &mut verified),
            AssetWorkerResult::Immediate(_)
        ));
        assert_eq!(verified.hashed, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn ip_bucket_table_full_admits_new_ips_without_clearing_active_limits() {
        let mut srv = AssetHttpServer::bind("127.0.0.1:0").expect("bind asset http");
        let now = Instant::now();
        let throttled_ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9));

        // Exhaust throttled_ip's 60-request burst.
        for _ in 0..60 {
            assert!(srv.allow_ip(throttled_ip, now));
        }
        assert!(!srv.allow_ip(throttled_ip, now));

        // Flood with MAX_TRACKED_HTTP_IPS + 200 distinct IPs.
        for i in 0..(MAX_TRACKED_HTTP_IPS + 200) {
            let decoy = IpAddr::V4(Ipv4Addr::new(
                10,
                ((i >> 16) & 0xFF) as u8,
                ((i >> 8) & 0xFF) as u8,
                (i & 0xFF) as u8,
            ));
            let _ = srv.allow_ip(decoy, now + Duration::from_millis(1));
        }

        // Existing throttled IP MUST STILL be rate-limited (table never cleared!).
        assert!(
            !srv.allow_ip(throttled_ip, now + Duration::from_millis(2)),
            "active rate limit must survive IP flood"
        );
        // Brand-new IP beyond MAX_TRACKED_HTTP_IPS is admitted (an idle entry is evicted), so a
        // source flood cannot lock legitimate new clients out.
        assert!(
            srv.allow_ip(
                IpAddr::V4(Ipv4Addr::new(203, 0, 113, 99)),
                now + Duration::from_millis(2)
            ),
            "full bucket table must still admit a new source"
        );
        assert!(srv.ip_buckets.len() <= MAX_TRACKED_HTTP_IPS);
    }

    #[test]
    fn ipv6_sources_in_one_slash64_share_a_bucket() {
        let mut srv = AssetHttpServer::bind("127.0.0.1:0").expect("bind asset http");
        let now = Instant::now();
        let a: IpAddr = "2001:db8:1:2::1".parse().unwrap();
        for _ in 0..60 {
            assert!(srv.allow_ip(a, now));
        }
        // Different interface id, same /64: must hit the same exhausted bucket.
        assert!(!srv.allow_ip("2001:db8:1:2:ffff::9".parse().unwrap(), now));
        // A different /64 is independent.
        assert!(srv.allow_ip("2001:db8:1:3::1".parse().unwrap(), now));
        // IPv4-mapped addresses still collapse onto the IPv4 key.
        assert_eq!(
            limiter_key("::ffff:192.0.2.7".parse().unwrap()),
            IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7))
        );
    }

    #[test]
    fn per_ip_open_connection_cap_and_accept_time_charge_and_read_deadline() {
        let cat_dir = std::env::temp_dir().join(format!("asset_http_cap_{}", std::process::id()));
        std::fs::create_dir_all(&cat_dir).unwrap();
        let catalog = ResourceCatalog::new(&cat_dir);
        let mut srv = AssetHttpServer::bind("127.0.0.1:0").expect("bind asset http");
        let addr = srv.local_addr();
        let now = Instant::now();

        // 20 idle sockets from one IP: only MAX_PENDING_HTTP_CONNS_PER_IP may hold slots.
        let socks: Vec<TcpStream> = (0..20).map(|_| TcpStream::connect(addr).unwrap()).collect();
        for _ in 0..5 {
            srv.poll(&catalog, now);
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(srv.pending_count(), MAX_PENDING_HTTP_CONNS_PER_IP);

        // Each accepted connection was charged one token before any request byte was read
        // (burst is 60): exactly 60 - MAX tokens remain for this IP.
        let loopback = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let mut left = 0;
        while srv.allow_ip(loopback, now) {
            left += 1;
        }
        assert_eq!(left, 60 - MAX_PENDING_HTTP_CONNS_PER_IP);

        // Idle sockets never hold a slot past the read deadline.
        srv.poll(&catalog, now + CONN_DEADLINE + Duration::from_millis(1));
        assert_eq!(srv.pending_count(), 0);
        drop(socks);
        let _ = std::fs::remove_dir_all(&cat_dir);
    }

    #[test]
    fn one_poll_streams_at_most_one_slice_of_a_large_asset() {
        // R64: before, one poll streamed the whole file while the socket accepted it, holding
        // the simulation thread for the entire download.
        let dir = std::env::temp_dir().join(format!("asset_http_slice_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.bin");
        let size = 8 * 1024 * 1024u64;
        std::fs::write(&path, vec![7u8; size as usize]).unwrap();
        let catalog = ResourceCatalog::new(&dir);
        let mut srv = AssetHttpServer::bind("127.0.0.1:0").expect("bind asset http");
        let reader = TcpStream::connect(srv.local_addr()).unwrap();
        let mut accepted = None;
        for _ in 0..50 {
            if let Ok((s, _)) = srv.listener.accept() {
                accepted = Some(s);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let stream = accepted.expect("accept");
        stream.set_nonblocking(true).unwrap();
        srv.pending.push(PendingHttpConn {
            stream,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            req_buf: Vec::new(),
            max_req_bytes: MAX_HTTP_REQ_BYTES,
            expected_total_len: None,
            early_error: None,
            resp_buf: Vec::new(),
            resp_written: 0,
            phase: ConnPhase::StreamingAsset {
                file: File::open(&path).unwrap(),
                remaining: size,
                chunk_buf: vec![0u8; ASSET_READ_CHUNK_BYTES],
                chunk_pos: 0,
                chunk_len: 0,
            },
            deadline: Instant::now() + ASSET_IO_DEADLINE,
            rate_limited: false,
            page_only: false,
        });
        // A reader that drains as fast as it can, so only the slice limits the poll.
        let drain = thread::spawn(move || {
            let mut r = reader;
            let mut total = 0u64;
            let mut buf = vec![0u8; 256 * 1024];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
                total += n as u64;
            }
            total
        });
        srv.poll(&catalog, Instant::now());
        let ConnPhase::StreamingAsset { remaining, .. } = &srv.pending[0].phase else {
            panic!("connection must still be streaming after one poll");
        };
        let sent = size - *remaining;
        assert!(
            sent <= (ASSET_STREAM_SLICE_BYTES + ASSET_READ_CHUNK_BYTES) as u64,
            "one poll read {sent} bytes"
        );
        // Later polls finish the file.
        let deadline = Instant::now() + Duration::from_secs(20);
        while srv.pending_count() > 0 && Instant::now() < deadline {
            srv.poll(&catalog, Instant::now());
        }
        assert_eq!(drain.join().unwrap(), size);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_download_that_keeps_moving_outlives_the_io_deadline() {
        // A slow connection took longer than the 10 s deadline for one file, and the server cut
        // it although bytes were still flowing: the player saw "failed to download" and every
        // retry started over. The deadline now counts time without progress.
        let dir = std::env::temp_dir().join(format!("asset_http_slow_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.bin");
        let size = 8 * 1024 * 1024u64;
        std::fs::write(&path, vec![7u8; size as usize]).unwrap();
        let catalog = ResourceCatalog::new(&dir);
        let mut srv = AssetHttpServer::bind("127.0.0.1:0").expect("bind asset http");
        let reader = TcpStream::connect(srv.local_addr()).unwrap();
        let mut accepted = None;
        for _ in 0..50 {
            if let Ok((s, _)) = srv.listener.accept() {
                accepted = Some(s);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let stream = accepted.expect("accept");
        stream.set_nonblocking(true).unwrap();
        let start = Instant::now();
        srv.pending.push(PendingHttpConn {
            stream,
            ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            req_buf: Vec::new(),
            max_req_bytes: MAX_HTTP_REQ_BYTES,
            expected_total_len: None,
            early_error: None,
            resp_buf: Vec::new(),
            resp_written: 0,
            phase: ConnPhase::StreamingAsset {
                file: File::open(&path).unwrap(),
                remaining: size,
                chunk_buf: vec![0u8; ASSET_READ_CHUNK_BYTES],
                chunk_pos: 0,
                chunk_len: 0,
            },
            deadline: start + ASSET_IO_DEADLINE,
            rate_limited: false,
            page_only: false,
        });
        let drain = thread::spawn(move || {
            let mut r = reader;
            let mut buf = vec![0u8; 256 * 1024];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
        });
        // Bytes go out at 9 s and at 18 s: each poll is within 10 s of the last progress.
        for secs in [0, 9, 18] {
            thread::sleep(Duration::from_millis(50));
            srv.poll(&catalog, start + Duration::from_secs(secs));
            assert_eq!(srv.pending_count(), 1, "cut off at {secs} s while still sending");
        }
        // Silence past the deadline still ends the connection.
        srv.poll(&catalog, start + Duration::from_secs(40));
        assert_eq!(srv.pending_count(), 0);
        drop(srv);
        let _ = drain.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
