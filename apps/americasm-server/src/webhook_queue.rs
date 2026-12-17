//! Reliable, persistent, SSRF-safe, off-tick outgoing webhook delivery queue (F19).
//!
//! Guarantees:
//! - Persistent SQLite WAL outgoing delivery queue with automatic crash/restart recovery
//!   (in-flight items are safely recovered to `retrying` on restart).
//! - Stable per-delivery IDs (`whd_<32-hex>`) propagated via `X-AmericasM-Delivery-Id` and
//!   `X-AmericasM-Attempt` headers for downstream deduplication.
//! - Bounded exponential backoff with deterministic per-attempt jitter, configurable TTL
//!   expiration, bounded active queue cap, and bounded attempt history.
//! - Configured destinations only + strict pre-enqueue AND pre-attempt SSRF validation
//!   (reusing [`crate::webhook`] allowlist, port, header, and post-DNS IP pinning checks).
//! - Redacted diagnostics: Discord/Slack path tokens, sensitive query params, auth headers,
//!   and bearer tokens are scrubbed before persistence in diagnostics or exposure to admin APIs.
//! - Strict tick-thread failure isolation: [`ReliableWebhookHandle`] implements [`HttpBridge`]
//!   using a non-blocking bounded intake channel so slow or unreachable webhook endpoints NEVER
//!   stall the 30 Hz gameplay loop.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use americasm_resources::config_schema::escape_json_str;
use americasm_scripting::HttpBridge;
use rusqlite::{Connection, OptionalExtension, params};

use crate::security::TokenBucket;
use crate::webhook::{
    ParsedWebhookUrl, parse_and_validate_webhook_url, resolve_and_validate_ssrf,
    validate_webhook_request_parts,
};

/// Default maximum active (`pending` + `retrying` + `in_flight`) deliveries allowed in queue.
pub const DEFAULT_MAX_PENDING_QUEUE: usize = 512;

/// Hard upper bound for active queue capacity.
pub const HARD_MAX_PENDING_QUEUE: usize = 4_096;

/// Default maximum terminal deliveries retained in history.
pub const DEFAULT_MAX_HISTORY_DELIVERIES: usize = 1_000;

/// Default maximum delivery attempts before moving to `dead_letter`.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 6;

/// Default initial retry backoff in seconds.
pub const DEFAULT_INITIAL_BACKOFF_SECS: u64 = 2;

/// Default maximum retry backoff ceiling in seconds (5 minutes).
pub const DEFAULT_MAX_BACKOFF_SECS: u64 = 300;

/// Default delivery expiration TTL in seconds (1 hour).
pub const DEFAULT_DELIVERY_TTL_SECS: u64 = 3_600;

/// Minimum allowed delivery expiration TTL (10 seconds).
pub const MIN_DELIVERY_TTL_SECS: u64 = 10;

/// Maximum allowed delivery expiration TTL (24 hours).
pub const MAX_DELIVERY_TTL_SECS: u64 = 86_400;

/// Bounded non-blocking intake channel between tick thread and off-tick webhook worker.
pub const INTAKE_CHANNEL_CAPACITY: usize = 256;

/// Maximum diagnostic message length stored/returned (bytes).
const MAX_DIAGNOSTIC_LEN: usize = 512;

/// Maximum response bytes read from remote webhook endpoint.
const MAX_WEBHOOK_RESP_BYTES: usize = 16_384;

/// Network I/O timeout for live webhook delivery attempts.
const LIVE_WEBHOOK_IO_TIMEOUT: Duration = Duration::from_secs(3);

/// Admin command round-trip timeout on [`ReliableWebhookHandle`], strictly greater than
/// [`LIVE_WEBHOOK_IO_TIMEOUT`] so single slow delivery attempts never starve admin queries.
const ADMIN_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Configurable policy governing [`PersistentWebhookQueue`] and [`ReliableWebhookService`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebhookQueuePolicy {
    /// Allowed target hostnames (`exact.domain` or `*.domain.tld`). Empty = webhooks disabled!
    pub allowed_hosts: Vec<String>,
    /// Optional explicit configured URL prefixes (e.g. `https://hooks.example.com/v1/`).
    /// When non-empty, target URLs MUST also match at least one prefix.
    pub configured_destinations: Vec<String>,
    /// Maximum simultaneous active (`pending` + `retrying` + `in_flight`) deliveries.
    pub max_pending_queue: usize,
    /// Maximum terminal deliveries retained before oldest-first pruning.
    pub max_history_deliveries: usize,
    /// Maximum attempts per delivery before transitioning to `dead_letter`.
    pub max_attempts: u32,
    /// Initial retry backoff duration in seconds.
    pub initial_backoff_secs: u64,
    /// Hard upper bound for exponential backoff in seconds.
    pub max_backoff_secs: u64,
    /// Default time-to-live (expiration) in seconds from enqueue time.
    pub default_ttl_secs: u64,
    /// Deterministic jitter percentage (0..=25) added to backoff while staying `<= max_backoff_secs`.
    pub jitter_pct: u8,
}

impl Default for WebhookQueuePolicy {
    fn default() -> Self {
        Self {
            allowed_hosts: Vec::new(),
            configured_destinations: Vec::new(),
            max_pending_queue: DEFAULT_MAX_PENDING_QUEUE,
            max_history_deliveries: DEFAULT_MAX_HISTORY_DELIVERIES,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            initial_backoff_secs: DEFAULT_INITIAL_BACKOFF_SECS,
            max_backoff_secs: DEFAULT_MAX_BACKOFF_SECS,
            default_ttl_secs: DEFAULT_DELIVERY_TTL_SECS,
            jitter_pct: 10,
        }
    }
}

impl WebhookQueuePolicy {
    pub fn sanitized(mut self) -> Self {
        self.max_pending_queue = self.max_pending_queue.clamp(1, HARD_MAX_PENDING_QUEUE);
        self.max_history_deliveries = self.max_history_deliveries.clamp(10, 10_000);
        self.max_attempts = self.max_attempts.clamp(1, 20);
        self.initial_backoff_secs = self.initial_backoff_secs.clamp(1, 300);
        self.max_backoff_secs = self
            .max_backoff_secs
            .clamp(self.initial_backoff_secs, 3_600);
        self.default_ttl_secs = self
            .default_ttl_secs
            .clamp(MIN_DELIVERY_TTL_SECS, MAX_DELIVERY_TTL_SECS);
        self.jitter_pct = self.jitter_pct.min(25);
        self
    }

    /// Validates `url` against both `allowed_hosts` (and SSRF IP/port guards) AND optional
    /// `configured_destinations` prefixes with strict dot-segment rejection and parsed
    /// `(scheme, host, port)` + segment-boundary path prefix matching.
    pub fn validate_destination(&self, url: &str) -> Result<ParsedWebhookUrl, String> {
        let parsed = parse_and_validate_webhook_url(url, &self.allowed_hosts)?;
        let req_path = extract_clean_url_path(&parsed.path_and_query)?;
        if !self.configured_destinations.is_empty() {
            let mut matched = false;
            for raw_prefix in &self.configured_destinations {
                let p = raw_prefix.trim();
                if p.is_empty() {
                    continue;
                }
                let Ok(pref_parsed) = parse_and_validate_webhook_url(p, &self.allowed_hosts) else {
                    continue;
                };
                let Ok(pref_path) = extract_clean_url_path(&pref_parsed.path_and_query) else {
                    continue;
                };
                if parsed.is_https == pref_parsed.is_https
                    && parsed.host == pref_parsed.host
                    && parsed.port == pref_parsed.port
                    && path_matches_segment_prefix(req_path, pref_path)
                {
                    matched = true;
                    break;
                }
            }
            if !matched {
                return Err(
                    "webhook URL does not match any configured destination prefix".to_owned(),
                );
            }
        }
        Ok(parsed)
    }

    /// Computes bounded exponential backoff delay in seconds for `attempt` (`1`-indexed),
    /// with deterministic BLAKE3-derived jitter strictly clamped `<= max_backoff_secs`.
    pub fn compute_backoff_secs(&self, delivery_id: &str, attempt: u32) -> u64 {
        let exp = attempt.saturating_sub(1).min(20);
        let factor = 1u64.checked_shl(exp).unwrap_or(u64::MAX);
        let base = self
            .initial_backoff_secs
            .saturating_mul(factor)
            .min(self.max_backoff_secs);
        if self.jitter_pct == 0 || base >= self.max_backoff_secs {
            return base;
        }
        let max_jitter = base.saturating_mul(u64::from(self.jitter_pct)) / 100;
        if max_jitter == 0 {
            return base;
        }
        let mut hasher = blake3::Hasher::new();
        hasher.update(delivery_id.as_bytes());
        hasher.update(&attempt.to_le_bytes());
        let h = hasher.finalize();
        let sample = u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap_or([0; 8]));
        let jitter = sample % (max_jitter + 1);
        base.saturating_add(jitter).min(self.max_backoff_secs)
    }
}

/// Lifecycle state of a queued webhook delivery.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DeliveryStatus {
    Pending,
    Retrying,
    InFlight,
    Delivered,
    DeadLetter,
    Expired,
    Cancelled,
}

impl DeliveryStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Retrying => "retrying",
            Self::InFlight => "in_flight",
            Self::Delivered => "delivered",
            Self::DeadLetter => "dead_letter",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "retrying" => Some(Self::Retrying),
            "in_flight" => Some(Self::InFlight),
            "delivered" => Some(Self::Delivered),
            "dead_letter" => Some(Self::DeadLetter),
            "expired" => Some(Self::Expired),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Retrying | Self::InFlight)
    }
}

/// Outcome of a single webhook delivery attempt.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum AttemptOutcome {
    Delivered,
    RetryableError,
    PermanentError,
    SsrfBlocked,
    Expired,
}

impl AttemptOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::RetryableError => "retryable_error",
            Self::PermanentError => "permanent_error",
            Self::SsrfBlocked => "ssrf_blocked",
            Self::Expired => "expired",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "delivered" => Self::Delivered,
            "retryable_error" => Self::RetryableError,
            "ssrf_blocked" => Self::SsrfBlocked,
            "expired" => Self::Expired,
            _ => Self::PermanentError,
        }
    }
}

/// Request submitted to [`PersistentWebhookQueue::enqueue`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EnqueueWebhookRequest {
    pub resource: String,
    pub url: String,
    pub method: String,
    pub body: String,
    pub headers: Vec<(String, String)>,
    pub ttl_secs: Option<u64>,
}

/// Redacted view of a webhook delivery safe for admin APIs, WebPanel UI, and logs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebhookDeliveryView {
    pub delivery_id: String,
    pub resource: String,
    pub host: String,
    pub redacted_url: String,
    pub method: String,
    pub status: DeliveryStatus,
    pub attempts: u32,
    pub max_attempts: u32,
    pub created_at_unix: u64,
    pub expires_at_unix: u64,
    pub next_attempt_at_unix: u64,
    pub last_attempt_at_unix: Option<u64>,
    pub completed_at_unix: Option<u64>,
    pub last_http_status: Option<u16>,
    pub last_error_redacted: String,
    pub redacted_headers: Vec<(String, String)>,
}

impl WebhookDeliveryView {
    pub fn to_json(&self) -> String {
        let mut hdrs = String::from("[");
        for (i, (k, v)) in self.redacted_headers.iter().enumerate() {
            if i > 0 {
                hdrs.push(',');
            }
            hdrs.push_str(&format!(
                r#"{{"name":"{}","value":"{}"}}"#,
                escape_json_str(k),
                escape_json_str(v),
            ));
        }
        hdrs.push(']');
        format!(
            r#"{{"delivery_id":"{}","resource":"{}","host":"{}","redacted_url":"{}","method":"{}","status":"{}","attempts":{},"max_attempts":{},"created_at_unix":{},"expires_at_unix":{},"next_attempt_at_unix":{},"last_attempt_at_unix":{},"completed_at_unix":{},"last_http_status":{},"last_error":"{}","headers":{}}}"#,
            escape_json_str(&self.delivery_id),
            escape_json_str(&self.resource),
            escape_json_str(&self.host),
            escape_json_str(&self.redacted_url),
            escape_json_str(&self.method),
            self.status.as_str(),
            self.attempts,
            self.max_attempts,
            self.created_at_unix,
            self.expires_at_unix,
            self.next_attempt_at_unix,
            opt_u64_json(self.last_attempt_at_unix),
            opt_u64_json(self.completed_at_unix),
            opt_u16_json(self.last_http_status),
            escape_json_str(&self.last_error_redacted),
            hdrs,
        )
    }
}

/// Redacted record of a single delivery attempt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebhookAttemptRecord {
    pub delivery_id: String,
    pub attempt_no: u32,
    pub attempted_at_unix: u64,
    pub http_status: Option<u16>,
    pub outcome: AttemptOutcome,
    pub diagnostic_redacted: String,
    pub duration_ms: u64,
}

impl WebhookAttemptRecord {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"delivery_id":"{}","attempt_no":{},"attempted_at_unix":{},"http_status":{},"outcome":"{}","diagnostic":"{}","duration_ms":{}}}"#,
            escape_json_str(&self.delivery_id),
            self.attempt_no,
            self.attempted_at_unix,
            opt_u16_json(self.http_status),
            self.outcome.as_str(),
            escape_json_str(&self.diagnostic_redacted),
            self.duration_ms,
        )
    }
}

/// Summary queue metrics exposed to operators in the WebPanel.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WebhookQueueStats {
    pub pending: usize,
    pub retrying: usize,
    pub in_flight: usize,
    pub delivered: usize,
    pub dead_letter: usize,
    pub expired: usize,
    pub cancelled: usize,
    pub max_pending_queue: usize,
    pub max_attempts: u32,
    pub initial_backoff_secs: u64,
    pub max_backoff_secs: u64,
    pub default_ttl_secs: u64,
    pub allowed_hosts_count: usize,
}

impl WebhookQueueStats {
    pub fn to_json(&self) -> String {
        format!(
            r#"{{"pending":{},"retrying":{},"in_flight":{},"delivered":{},"dead_letter":{},"expired":{},"cancelled":{},"active_total":{},"max_pending_queue":{},"max_attempts":{},"initial_backoff_secs":{},"max_backoff_secs":{},"default_ttl_secs":{},"allowed_hosts_count":{}}}"#,
            self.pending,
            self.retrying,
            self.in_flight,
            self.delivered,
            self.dead_letter,
            self.expired,
            self.cancelled,
            self.pending + self.retrying + self.in_flight,
            self.max_pending_queue,
            self.max_attempts,
            self.initial_backoff_secs,
            self.max_backoff_secs,
            self.default_ttl_secs,
            self.allowed_hosts_count,
        )
    }
}

/// Errors returned by [`PersistentWebhookQueue`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WebhookQueueError {
    PolicyRejected(String),
    InvalidRequest(String),
    QueueFull { active: usize, limit: usize },
    NotFound(String),
    InvalidState(String),
    Storage(String),
}

impl std::fmt::Display for WebhookQueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PolicyRejected(msg) => write!(f, "webhook policy rejected: {msg}"),
            Self::InvalidRequest(msg) => write!(f, "invalid webhook request: {msg}"),
            Self::QueueFull { active, limit } => {
                write!(f, "webhook queue full ({active}/{limit} active deliveries)")
            }
            Self::NotFound(id) => write!(f, "webhook delivery '{id}' not found"),
            Self::InvalidState(msg) => write!(f, "invalid delivery state: {msg}"),
            Self::Storage(msg) => write!(f, "webhook queue storage error: {msg}"),
        }
    }
}

impl std::error::Error for WebhookQueueError {}

/// Fully validated outbound request handed to a [`WebhookTransport`].
#[derive(Clone, Debug)]
pub struct OutboundWebhookRequest {
    pub delivery_id: String,
    pub attempt_no: u32,
    pub resource: String,
    pub parsed_url: ParsedWebhookUrl,
    pub method: String,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

/// Transport-layer result of attempting one outbound HTTP/HTTPS webhook delivery.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TransportOutcome {
    HttpStatus(u16),
    TransientError(String),
    SsrfBlocked(String),
    PermanentError(String),
}

/// Pluggable transport abstraction enabling deterministic tests alongside the live SSRF-pinned
/// production transport ([`LiveSsrfPinnedTransport`]).
pub trait WebhookTransport: Send + Sync {
    fn deliver(&self, req: &OutboundWebhookRequest) -> TransportOutcome;
}

/// Production transport enforcing post-DNS SSRF IP validation and IP-pinned HTTP/HTTPS delivery
/// with zero redirect following (`--max-redirs 0`).
#[derive(Default)]
pub struct LiveSsrfPinnedTransport;

impl WebhookTransport for LiveSsrfPinnedTransport {
    fn deliver(&self, req: &OutboundWebhookRequest) -> TransportOutcome {
        let addrs = match resolve_and_validate_ssrf(&req.parsed_url) {
            Ok(a) => a,
            Err(err) => return TransportOutcome::SsrfBlocked(err),
        };
        let mut all_headers = req.headers.clone();
        all_headers.push((
            "X-AmericasM-Delivery-Id".to_owned(),
            req.delivery_id.clone(),
        ));
        all_headers.push((
            "X-AmericasM-Attempt".to_owned(),
            req.attempt_no.to_string(),
        ));
        if req.parsed_url.is_https {
            match send_pinned_https_curl(addrs[0], req, &all_headers) {
                Ok(code) => TransportOutcome::HttpStatus(code),
                Err(err) => TransportOutcome::TransientError(err),
            }
        } else {
            match send_pinned_http(addrs[0], req, &all_headers) {
                Ok(code) => TransportOutcome::HttpStatus(code),
                Err(err) => TransportOutcome::TransientError(err),
            }
        }
    }
}

/// Persistent SQLite-backed reliable webhook queue engine.
pub struct PersistentWebhookQueue {
    conn: Connection,
    policy: WebhookQueuePolicy,
}

impl PersistentWebhookQueue {
    /// Opens or creates a persistent SQLite webhook queue at `db_path`, automatically recovering
    /// any `in_flight` deliveries left behind by a previous crash or restart.
    ///
    /// Guards against `":memory:"` / empty paths (opens isolated in-memory SQLite instead of
    /// creating a literal file on disk).
    pub fn open(
        db_path: &Path,
        policy: WebhookQueuePolicy,
        now_unix: u64,
    ) -> Result<Self, WebhookQueueError> {
        if is_in_memory_sqlite_path(db_path) {
            return Self::open_in_memory(policy, now_unix);
        }
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| WebhookQueueError::Storage(format!("create_dir_all failed: {e}")))?;
        }
        crate::config::precreate_private_db_file(db_path);
        let conn = Connection::open(db_path)
            .map_err(|e| WebhookQueueError::Storage(format!("sqlite open failed: {e}")))?;
        let mut q = Self {
            conn,
            policy: policy.sanitized(),
        };
        q.init_schema()?;
        q.recover_on_startup(now_unix)?;
        Ok(q)
    }

    /// Creates an in-memory SQLite webhook queue for fast isolated tests.
    pub fn open_in_memory(
        policy: WebhookQueuePolicy,
        now_unix: u64,
    ) -> Result<Self, WebhookQueueError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| WebhookQueueError::Storage(format!("sqlite in-memory open failed: {e}")))?;
        let mut q = Self {
            conn,
            policy: policy.sanitized(),
        };
        q.init_schema()?;
        q.recover_on_startup(now_unix)?;
        Ok(q)
    }

    pub fn policy(&self) -> &WebhookQueuePolicy {
        &self.policy
    }

    pub fn set_policy(&mut self, policy: WebhookQueuePolicy) {
        self.policy = policy.sanitized();
    }

    fn init_schema(&mut self) -> Result<(), WebhookQueueError> {
        self.conn
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA foreign_keys = ON;
                 CREATE TABLE IF NOT EXISTS webhook_deliveries (
                     delivery_id TEXT PRIMARY KEY,
                     resource TEXT NOT NULL,
                     host TEXT NOT NULL,
                     url TEXT NOT NULL,
                     redacted_url TEXT NOT NULL,
                     method TEXT NOT NULL,
                     body TEXT NOT NULL,
                     headers_json TEXT NOT NULL,
                     status TEXT NOT NULL,
                     attempts INTEGER NOT NULL DEFAULT 0,
                     max_attempts INTEGER NOT NULL,
                     created_at_unix INTEGER NOT NULL,
                     expires_at_unix INTEGER NOT NULL,
                     next_attempt_at_unix INTEGER NOT NULL,
                     last_attempt_at_unix INTEGER,
                     completed_at_unix INTEGER,
                     last_http_status INTEGER,
                     last_error_redacted TEXT NOT NULL DEFAULT ''
                 );
                 CREATE INDEX IF NOT EXISTS idx_wh_due
                     ON webhook_deliveries(status, next_attempt_at_unix);
                 CREATE TABLE IF NOT EXISTS webhook_attempt_history (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     delivery_id TEXT NOT NULL,
                     attempt_no INTEGER NOT NULL,
                     attempted_at_unix INTEGER NOT NULL,
                     http_status INTEGER,
                     outcome TEXT NOT NULL,
                     diagnostic_redacted TEXT NOT NULL,
                     duration_ms INTEGER NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_wh_attempts_delivery
                     ON webhook_attempt_history(delivery_id, attempt_no DESC);",
            )
            .map_err(|e| WebhookQueueError::Storage(format!("schema init failed: {e}")))
    }

    /// Recovers any `in_flight` rows from an unclean restart back to `retrying`, and expires
    /// any active deliveries already past their `expires_at_unix`.
    pub fn recover_on_startup(&mut self, now_unix: u64) -> Result<(usize, usize), WebhookQueueError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        let recovered = tx
            .execute(
                "UPDATE webhook_deliveries
                 SET status = 'retrying',
                     next_attempt_at_unix = ?1,
                     last_error_redacted = CASE
                         WHEN last_error_redacted = '' THEN 'Recovered after server restart'
                         ELSE last_error_redacted
                     END
                 WHERE status = 'in_flight'",
                params![now_unix as i64],
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        let expired = tx
            .execute(
                "UPDATE webhook_deliveries
                 SET status = 'expired',
                     completed_at_unix = ?1,
                     last_error_redacted = 'Delivery expired before completion'
                 WHERE status IN ('pending', 'retrying') AND expires_at_unix <= ?1",
                params![now_unix as i64],
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        tx.commit()
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        Ok((recovered, expired))
    }

    /// Validates, enforces queue size limits, and durably enqueues a new webhook delivery,
    /// returning its stable delivery ID (`whd_<hex>`).
    pub fn enqueue(
        &mut self,
        req: EnqueueWebhookRequest,
        now_unix: u64,
    ) -> Result<String, WebhookQueueError> {
        let parsed = self
            .policy
            .validate_destination(&req.url)
            .map_err(WebhookQueueError::PolicyRejected)?;
        let clean_method = validate_webhook_request_parts(&req.method, &req.body, &req.headers)
            .map_err(WebhookQueueError::InvalidRequest)?;

        // Sweep expired deliveries first so expired entries never block healthy queue slots.
        self.expire_overdue(now_unix)?;

        let active_count = self.active_count()?;
        if active_count >= self.policy.max_pending_queue {
            return Err(WebhookQueueError::QueueFull {
                active: active_count,
                limit: self.policy.max_pending_queue,
            });
        }

        let ttl = req
            .ttl_secs
            .unwrap_or(self.policy.default_ttl_secs)
            .clamp(MIN_DELIVERY_TTL_SECS, MAX_DELIVERY_TTL_SECS);
        let expires_at = now_unix.saturating_add(ttl);
        let delivery_id = generate_stable_delivery_id()?;
        let redacted_url = redact_webhook_url(&req.url);
        let headers_json = encode_headers_json(&req.headers);

        self.conn
            .execute(
                "INSERT INTO webhook_deliveries (
                     delivery_id, resource, host, url, redacted_url, method, body, headers_json,
                     status, attempts, max_attempts, created_at_unix, expires_at_unix,
                     next_attempt_at_unix, last_error_redacted
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', 0, ?9, ?10, ?11, ?12, '')",
                params![
                    &delivery_id,
                    req.resource.trim(),
                    &parsed.host,
                    req.url.trim(),
                    &redacted_url,
                    &clean_method,
                    &req.body,
                    &headers_json,
                    i64::from(self.policy.max_attempts),
                    now_unix as i64,
                    expires_at as i64,
                    now_unix as i64,
                ],
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        Ok(delivery_id)
    }

    /// Expires any active deliveries past their `expires_at_unix`.
    pub fn expire_overdue(&mut self, now_unix: u64) -> Result<usize, WebhookQueueError> {
        let changed = self
            .conn
            .execute(
                "UPDATE webhook_deliveries
                 SET status = 'expired',
                     completed_at_unix = ?1,
                     last_error_redacted = 'Delivery expired before completion'
                 WHERE status IN ('pending', 'retrying') AND expires_at_unix <= ?1",
                params![now_unix as i64],
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        if changed > 0 {
            self.prune_terminal_history()?;
        }
        Ok(changed)
    }

    /// Processes up to `max_batch` due deliveries at `now_unix` using `transport`.
    /// Returns the number of deliveries attempted.
    pub fn process_due<T: WebhookTransport + ?Sized>(
        &mut self,
        transport: &T,
        now_unix: u64,
        max_batch: usize,
    ) -> Result<usize, WebhookQueueError> {
        self.expire_overdue(now_unix)?;
        let cap = max_batch.clamp(1, 64);
        let mut processed = 0usize;
        for _ in 0..cap {
            let Some(job) = self.claim_next_due(now_unix)? else {
                break;
            };
            processed += 1;
            self.execute_claimed_job(transport, job, now_unix)?;
        }
        Ok(processed)
    }

    /// Claims one due delivery atomically (`pending`/`retrying` -> `in_flight`), persisting
    /// the `in_flight` state before performing network I/O so restart recovery is exact.
    fn claim_next_due(&mut self, now_unix: u64) -> Result<Option<ClaimedJob>, WebhookQueueError> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        let row: Option<(String, String, String, String, String, String, u32, u32, u64)> = tx
            .query_row(
                "SELECT delivery_id, resource, url, method, body, headers_json,
                        attempts, max_attempts, expires_at_unix
                 FROM webhook_deliveries
                 WHERE status IN ('pending', 'retrying')
                   AND next_attempt_at_unix <= ?1
                   AND expires_at_unix > ?1
                 ORDER BY next_attempt_at_unix ASC, created_at_unix ASC
                 LIMIT 1",
                params![now_unix as i64],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, u32>(6)?,
                        r.get::<_, u32>(7)?,
                        r.get::<_, i64>(8)? as u64,
                    ))
                },
            )
            .optional()
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        let Some((
            delivery_id,
            resource,
            url,
            method,
            body,
            headers_json,
            attempts,
            max_attempts,
            expires_at_unix,
        )) = row
        else {
            tx.commit()
                .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
            return Ok(None);
        };

        let next_attempt_no = attempts.saturating_add(1);
        tx.execute(
            "UPDATE webhook_deliveries
             SET status = 'in_flight',
                 attempts = ?2,
                 last_attempt_at_unix = ?3
             WHERE delivery_id = ?1",
            params![&delivery_id, next_attempt_no, now_unix as i64],
        )
        .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        Ok(Some(ClaimedJob {
            delivery_id,
            resource,
            url,
            method,
            body,
            headers: decode_headers_json(&headers_json),
            attempt_no: next_attempt_no,
            max_attempts,
            expires_at_unix,
        }))
    }

    fn execute_claimed_job<T: WebhookTransport + ?Sized>(
        &mut self,
        transport: &T,
        job: ClaimedJob,
        now_unix: u64,
    ) -> Result<(), WebhookQueueError> {
        let started = Instant::now();

        // Re-validate destination policy BEFORE every attempt (prevents stale queued deliveries
        // from reaching hosts that were later removed from webhook_allowed_hosts!).
        let transport_res = match self.policy.validate_destination(&job.url) {
            Ok(parsed_url) => {
                let outbound = OutboundWebhookRequest {
                    delivery_id: job.delivery_id.clone(),
                    attempt_no: job.attempt_no,
                    resource: job.resource.clone(),
                    parsed_url,
                    method: job.method.clone(),
                    body: job.body.clone(),
                    headers: job.headers.clone(),
                };
                transport.deliver(&outbound)
            }
            Err(policy_err) => TransportOutcome::SsrfBlocked(policy_err),
        };
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;

        let (http_status, outcome, raw_diag) = match transport_res {
            TransportOutcome::HttpStatus(code) if (200..300).contains(&code) => {
                (Some(code), AttemptOutcome::Delivered, format!("HTTP {code} OK"))
            }
            TransportOutcome::HttpStatus(code) if is_retryable_http_status(code) => (
                Some(code),
                AttemptOutcome::RetryableError,
                format!("Remote server returned retryable HTTP {code}"),
            ),
            TransportOutcome::HttpStatus(code) if (300..400).contains(&code) => (
                Some(code),
                AttemptOutcome::PermanentError,
                format!("HTTP {code} redirect refused (redirects disabled for SSRF safety)"),
            ),
            TransportOutcome::HttpStatus(code) => (
                Some(code),
                AttemptOutcome::PermanentError,
                format!("Remote server permanently rejected request with HTTP {code}"),
            ),
            TransportOutcome::TransientError(err) => {
                (None, AttemptOutcome::RetryableError, err)
            }
            TransportOutcome::SsrfBlocked(err) => (None, AttemptOutcome::SsrfBlocked, err),
            TransportOutcome::PermanentError(err) => (None, AttemptOutcome::PermanentError, err),
        };

        let safe_diag = redact_diagnostic_text(&raw_diag);
        let (next_status, next_attempt_at, completed_at) = match outcome {
            AttemptOutcome::Delivered => (DeliveryStatus::Delivered, now_unix, Some(now_unix)),
            AttemptOutcome::PermanentError | AttemptOutcome::SsrfBlocked => {
                (DeliveryStatus::DeadLetter, now_unix, Some(now_unix))
            }
            AttemptOutcome::Expired => (DeliveryStatus::Expired, now_unix, Some(now_unix)),
            AttemptOutcome::RetryableError => {
                if job.attempt_no >= job.max_attempts {
                    (DeliveryStatus::DeadLetter, now_unix, Some(now_unix))
                } else {
                    let backoff = self
                        .policy
                        .compute_backoff_secs(&job.delivery_id, job.attempt_no);
                    let next_at = now_unix.saturating_add(backoff);
                    if next_at >= job.expires_at_unix {
                        (DeliveryStatus::Expired, job.expires_at_unix, Some(now_unix))
                    } else {
                        (DeliveryStatus::Retrying, next_at, None)
                    }
                }
            }
        };

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        tx.execute(
            "INSERT INTO webhook_attempt_history (
                 delivery_id, attempt_no, attempted_at_unix, http_status,
                 outcome, diagnostic_redacted, duration_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &job.delivery_id,
                job.attempt_no,
                now_unix as i64,
                http_status.map(i64::from),
                outcome.as_str(),
                &safe_diag,
                duration_ms as i64,
            ],
        )
        .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        tx.execute(
            "UPDATE webhook_deliveries
             SET status = ?2,
                 next_attempt_at_unix = ?3,
                 completed_at_unix = ?4,
                 last_http_status = ?5,
                 last_error_redacted = ?6
             WHERE delivery_id = ?1",
            params![
                &job.delivery_id,
                next_status.as_str(),
                next_attempt_at as i64,
                completed_at.map(|t| t as i64),
                http_status.map(i64::from),
                &safe_diag,
            ],
        )
        .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        tx.commit()
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        if !next_status.is_active() {
            self.prune_terminal_history()?;
        }
        Ok(())
    }

    /// Manually schedules a failed, expired, cancelled, or retrying delivery for immediate retry,
    /// re-validating the configured destination & SSRF policy first.
    pub fn manual_retry(
        &mut self,
        delivery_id: &str,
        now_unix: u64,
        extend_ttl_secs: Option<u64>,
    ) -> Result<WebhookDeliveryView, WebhookQueueError> {
        let row: Option<(String, String, u32, u32, u64)> = self
            .conn
            .query_row(
                "SELECT url, status, attempts, max_attempts, expires_at_unix
                 FROM webhook_deliveries WHERE delivery_id = ?1",
                params![delivery_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, u32>(2)?,
                        r.get::<_, u32>(3)?,
                        r.get::<_, i64>(4)? as u64,
                    ))
                },
            )
            .optional()
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        let Some((url, status_str, attempts, max_attempts, expires_at_unix)) = row else {
            return Err(WebhookQueueError::NotFound(delivery_id.to_owned()));
        };
        let status = DeliveryStatus::parse(&status_str).unwrap_or(DeliveryStatus::DeadLetter);
        if status == DeliveryStatus::Delivered {
            return Err(WebhookQueueError::InvalidState(
                "cannot manually retry an already-delivered webhook".to_owned(),
            ));
        }
        if status == DeliveryStatus::InFlight {
            return Err(WebhookQueueError::InvalidState(
                "delivery is currently in flight".to_owned(),
            ));
        }
        // Re-validate SSRF & allowlist before re-queuing!
        self.policy
            .validate_destination(&url)
            .map_err(WebhookQueueError::PolicyRejected)?;

        if !status.is_active() {
            let active = self.active_count()?;
            if active >= self.policy.max_pending_queue {
                return Err(WebhookQueueError::QueueFull {
                    active,
                    limit: self.policy.max_pending_queue,
                });
            }
        }

        let new_max_attempts = max_attempts.max(attempts.saturating_add(1)).min(30);
        let ttl_ext = extend_ttl_secs
            .unwrap_or(self.policy.default_ttl_secs)
            .clamp(MIN_DELIVERY_TTL_SECS, MAX_DELIVERY_TTL_SECS);
        let new_expires = expires_at_unix.max(now_unix.saturating_add(ttl_ext));

        self.conn
            .execute(
                "UPDATE webhook_deliveries
                 SET status = 'retrying',
                     max_attempts = ?2,
                     expires_at_unix = ?3,
                     next_attempt_at_unix = ?4,
                     completed_at_unix = NULL,
                     last_error_redacted = 'Manual retry scheduled by admin'
                 WHERE delivery_id = ?1",
                params![
                    delivery_id,
                    i64::from(new_max_attempts),
                    new_expires as i64,
                    now_unix as i64,
                ],
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;

        self.get_delivery(delivery_id)?
            .ok_or_else(|| WebhookQueueError::NotFound(delivery_id.to_owned()))
    }

    /// Cancels an active (`pending` or `retrying`) delivery cleanly.
    pub fn cancel_delivery(
        &mut self,
        delivery_id: &str,
        now_unix: u64,
    ) -> Result<WebhookDeliveryView, WebhookQueueError> {
        let updated = self
            .conn
            .execute(
                "UPDATE webhook_deliveries
                 SET status = 'cancelled',
                     completed_at_unix = ?2,
                     last_error_redacted = 'Cancelled by administrator'
                 WHERE delivery_id = ?1 AND status IN ('pending', 'retrying')",
                params![delivery_id, now_unix as i64],
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        if updated == 0 {
            let exists = self.get_delivery(delivery_id)?;
            return match exists {
                None => Err(WebhookQueueError::NotFound(delivery_id.to_owned())),
                Some(d) => Err(WebhookQueueError::InvalidState(format!(
                    "cannot cancel delivery in state '{}'",
                    d.status.as_str()
                ))),
            };
        }
        self.prune_terminal_history()?;
        self.get_delivery(delivery_id)?
            .ok_or_else(|| WebhookQueueError::NotFound(delivery_id.to_owned()))
    }

    /// Returns a redacted view of a single delivery.
    pub fn get_delivery(
        &self,
        delivery_id: &str,
    ) -> Result<Option<WebhookDeliveryView>, WebhookQueueError> {
        self.conn
            .query_row(
                "SELECT delivery_id, resource, host, redacted_url, method, status, attempts,
                        max_attempts, created_at_unix, expires_at_unix, next_attempt_at_unix,
                        last_attempt_at_unix, completed_at_unix, last_http_status,
                        last_error_redacted, headers_json
                 FROM webhook_deliveries WHERE delivery_id = ?1",
                params![delivery_id],
                row_to_delivery_view,
            )
            .optional()
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))
    }

    /// Lists deliveries (newest first), optionally filtered by [`DeliveryStatus`].
    pub fn list_deliveries(
        &self,
        status_filter: Option<DeliveryStatus>,
        limit: usize,
    ) -> Result<Vec<WebhookDeliveryView>, WebhookQueueError> {
        let cap = limit.clamp(1, 200) as i64;
        let mut out = Vec::new();
        if let Some(st) = status_filter {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT delivery_id, resource, host, redacted_url, method, status, attempts,
                            max_attempts, created_at_unix, expires_at_unix, next_attempt_at_unix,
                            last_attempt_at_unix, completed_at_unix, last_http_status,
                            last_error_redacted, headers_json
                     FROM webhook_deliveries
                     WHERE status = ?1
                     ORDER BY created_at_unix DESC, rowid DESC
                     LIMIT ?2",
                )
                .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![st.as_str(), cap], row_to_delivery_view)
                .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| WebhookQueueError::Storage(e.to_string()))?);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT delivery_id, resource, host, redacted_url, method, status, attempts,
                            max_attempts, created_at_unix, expires_at_unix, next_attempt_at_unix,
                            last_attempt_at_unix, completed_at_unix, last_http_status,
                            last_error_redacted, headers_json
                     FROM webhook_deliveries
                     ORDER BY created_at_unix DESC, rowid DESC
                     LIMIT ?1",
                )
                .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(params![cap], row_to_delivery_view)
                .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
            for r in rows {
                out.push(r.map_err(|e| WebhookQueueError::Storage(e.to_string()))?);
            }
        }
        Ok(out)
    }

    /// Lists attempt history records for a specific `delivery_id` (most recent attempt first).
    pub fn attempt_history(
        &self,
        delivery_id: &str,
        limit: usize,
    ) -> Result<Vec<WebhookAttemptRecord>, WebhookQueueError> {
        let cap = limit.clamp(1, 50) as i64;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT delivery_id, attempt_no, attempted_at_unix, http_status,
                        outcome, diagnostic_redacted, duration_ms
                 FROM webhook_attempt_history
                 WHERE delivery_id = ?1
                 ORDER BY attempt_no DESC
                 LIMIT ?2",
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map(params![delivery_id, cap], |r| {
                let code: Option<i64> = r.get(3)?;
                Ok(WebhookAttemptRecord {
                    delivery_id: r.get(0)?,
                    attempt_no: r.get(1)?,
                    attempted_at_unix: r.get::<_, i64>(2)? as u64,
                    http_status: code.and_then(|c| u16::try_from(c).ok()),
                    outcome: AttemptOutcome::parse(&r.get::<_, String>(4)?),
                    diagnostic_redacted: r.get(5)?,
                    duration_ms: r.get::<_, i64>(6)? as u64,
                })
            })
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| WebhookQueueError::Storage(e.to_string()))?);
        }
        Ok(out)
    }

    /// Computes live queue status counts & policy summary.
    pub fn stats(&self) -> Result<WebhookQueueStats, WebhookQueueError> {
        let mut st = WebhookQueueStats {
            max_pending_queue: self.policy.max_pending_queue,
            max_attempts: self.policy.max_attempts,
            initial_backoff_secs: self.policy.initial_backoff_secs,
            max_backoff_secs: self.policy.max_backoff_secs,
            default_ttl_secs: self.policy.default_ttl_secs,
            allowed_hosts_count: self.policy.allowed_hosts.len(),
            ..WebhookQueueStats::default()
        };
        let mut stmt = self
            .conn
            .prepare("SELECT status, COUNT(*) FROM webhook_deliveries GROUP BY status")
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        for row in rows {
            let (status_s, count) = row.map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
            let n = usize::try_from(count).unwrap_or(0);
            match DeliveryStatus::parse(&status_s) {
                Some(DeliveryStatus::Pending) => st.pending = n,
                Some(DeliveryStatus::Retrying) => st.retrying = n,
                Some(DeliveryStatus::InFlight) => st.in_flight = n,
                Some(DeliveryStatus::Delivered) => st.delivered = n,
                Some(DeliveryStatus::DeadLetter) => st.dead_letter = n,
                Some(DeliveryStatus::Expired) => st.expired = n,
                Some(DeliveryStatus::Cancelled) => st.cancelled = n,
                None => {}
            }
        }
        Ok(st)
    }

    /// Serializes queue summary + redacted delivery list as JSON for the WebPanel admin UI.
    pub fn list_deliveries_json(
        &self,
        status_filter: Option<DeliveryStatus>,
        limit: usize,
    ) -> Result<String, WebhookQueueError> {
        let stats = self.stats()?;
        let items = self.list_deliveries(status_filter, limit)?;
        let mut out = format!(r#"{{"stats":{},"deliveries":["#, stats.to_json());
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&item.to_json());
        }
        out.push_str("]}");
        Ok(out)
    }

    /// Serializes a single delivery and its redacted attempt history as JSON.
    pub fn delivery_detail_json(&self, delivery_id: &str) -> Result<String, WebhookQueueError> {
        let Some(view) = self.get_delivery(delivery_id)? else {
            return Err(WebhookQueueError::NotFound(delivery_id.to_owned()));
        };
        let attempts = self.attempt_history(delivery_id, 50)?;
        let mut arr = String::from("[");
        for (i, a) in attempts.iter().enumerate() {
            if i > 0 {
                arr.push(',');
            }
            arr.push_str(&a.to_json());
        }
        arr.push(']');
        Ok(format!(
            r#"{{"delivery":{},"attempts":{arr}}}"#,
            view.to_json()
        ))
    }

    fn active_count(&self) -> Result<usize, WebhookQueueError> {
        let count: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM webhook_deliveries
                 WHERE status IN ('pending', 'retrying', 'in_flight')",
                [],
                |r| r.get(0),
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    fn prune_terminal_history(&mut self) -> Result<(), WebhookQueueError> {
        let cap = self.policy.max_history_deliveries as i64;
        self.conn
            .execute(
                "DELETE FROM webhook_deliveries
                 WHERE status IN ('delivered', 'dead_letter', 'expired', 'cancelled')
                   AND delivery_id NOT IN (
                       SELECT delivery_id FROM webhook_deliveries
                       WHERE status IN ('delivered', 'dead_letter', 'expired', 'cancelled')
                       ORDER BY COALESCE(completed_at_unix, created_at_unix) DESC, rowid DESC
                       LIMIT ?1
                   )",
                params![cap],
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        self.conn
            .execute(
                "DELETE FROM webhook_attempt_history
                 WHERE delivery_id NOT IN (SELECT delivery_id FROM webhook_deliveries)",
                [],
            )
            .map_err(|e| WebhookQueueError::Storage(e.to_string()))?;
        Ok(())
    }
}

struct ClaimedJob {
    delivery_id: String,
    resource: String,
    url: String,
    method: String,
    body: String,
    headers: Vec<(String, String)>,
    attempt_no: u32,
    max_attempts: u32,
    expires_at_unix: u64,
}

// ---- Off-Tick Failure-Isolated Service (Drop-In HttpBridge Upgrade) ----

enum WorkerCmd {
    Enqueue(EnqueueWebhookRequest),
    AdminList {
        status: Option<DeliveryStatus>,
        limit: usize,
        reply: mpsc::SyncSender<Result<String, WebhookQueueError>>,
    },
    AdminDetail {
        delivery_id: String,
        reply: mpsc::SyncSender<Result<String, WebhookQueueError>>,
    },
    AdminManualRetry {
        delivery_id: String,
        extend_ttl_secs: Option<u64>,
        reply: mpsc::SyncSender<Result<WebhookDeliveryView, WebhookQueueError>>,
    },
    AdminCancel {
        delivery_id: String,
        reply: mpsc::SyncSender<Result<WebhookDeliveryView, WebhookQueueError>>,
    },
    AdminEnqueue {
        req: EnqueueWebhookRequest,
        reply: mpsc::SyncSender<Result<WebhookDeliveryView, WebhookQueueError>>,
    },
    Shutdown,
}

struct ServiceRateState {
    global: TokenBucket,
    per_resource: HashMap<String, TokenBucket>,
}

struct ReliableHandleInner {
    policy: WebhookQueuePolicy,
    intake_tx: Mutex<mpsc::SyncSender<WorkerCmd>>,
    rate: Mutex<ServiceRateState>,
    accepted_count: AtomicU64,
    rejected_count: AtomicU64,
}

/// Cloneable thread-safe [`HttpBridge`] handle that NEVER performs disk or network I/O on the
/// caller's gameplay tick thread.
#[derive(Clone)]
pub struct ReliableWebhookHandle {
    inner: Arc<ReliableHandleInner>,
}

impl ReliableWebhookHandle {
    pub fn accepted_count(&self) -> u64 {
        self.inner.accepted_count.load(Ordering::Relaxed)
    }

    pub fn rejected_count(&self) -> u64 {
        self.inner.rejected_count.load(Ordering::Relaxed)
    }

    pub fn list_deliveries_json(
        &self,
        status: Option<DeliveryStatus>,
        limit: usize,
    ) -> Result<String, WebhookQueueError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_admin_cmd(WorkerCmd::AdminList {
            status,
            limit,
            reply: tx,
        })?;
        rx.recv_timeout(ADMIN_CMD_TIMEOUT)
            .map_err(|_| WebhookQueueError::Storage("webhook worker response timed out".to_owned()))?
    }

    pub fn delivery_detail_json(&self, delivery_id: &str) -> Result<String, WebhookQueueError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_admin_cmd(WorkerCmd::AdminDetail {
            delivery_id: delivery_id.to_owned(),
            reply: tx,
        })?;
        rx.recv_timeout(ADMIN_CMD_TIMEOUT)
            .map_err(|_| WebhookQueueError::Storage("webhook worker response timed out".to_owned()))?
    }

    pub fn manual_retry(
        &self,
        delivery_id: &str,
        extend_ttl_secs: Option<u64>,
    ) -> Result<WebhookDeliveryView, WebhookQueueError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_admin_cmd(WorkerCmd::AdminManualRetry {
            delivery_id: delivery_id.to_owned(),
            extend_ttl_secs,
            reply: tx,
        })?;
        rx.recv_timeout(ADMIN_CMD_TIMEOUT)
            .map_err(|_| WebhookQueueError::Storage("webhook worker response timed out".to_owned()))?
    }

    pub fn cancel_delivery(
        &self,
        delivery_id: &str,
    ) -> Result<WebhookDeliveryView, WebhookQueueError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_admin_cmd(WorkerCmd::AdminCancel {
            delivery_id: delivery_id.to_owned(),
            reply: tx,
        })?;
        rx.recv_timeout(ADMIN_CMD_TIMEOUT)
            .map_err(|_| WebhookQueueError::Storage("webhook worker response timed out".to_owned()))?
    }

    /// Enqueues a durable webhook delivery and returns its initial redacted [`WebhookDeliveryView`]
    /// including the stable `whd_*` delivery ID.
    pub fn enqueue_delivery(
        &self,
        req: EnqueueWebhookRequest,
    ) -> Result<WebhookDeliveryView, WebhookQueueError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.send_admin_cmd(WorkerCmd::AdminEnqueue { req, reply: tx })?;
        match rx.recv_timeout(ADMIN_CMD_TIMEOUT) {
            Ok(Ok(view)) => {
                self.inner.accepted_count.fetch_add(1, Ordering::Relaxed);
                Ok(view)
            }
            Ok(Err(err)) => {
                self.inner.rejected_count.fetch_add(1, Ordering::Relaxed);
                Err(err)
            }
            Err(_) => Err(WebhookQueueError::Storage(
                "webhook worker response timed out".to_owned(),
            )),
        }
    }

    fn send_admin_cmd(&self, cmd: WorkerCmd) -> Result<(), WebhookQueueError> {
        let guard = self.inner.intake_tx.lock().expect("webhook intake lock");
        guard.try_send(cmd).map_err(|e| match e {
            mpsc::TrySendError::Full(_) => WebhookQueueError::QueueFull {
                active: INTAKE_CHANNEL_CAPACITY,
                limit: INTAKE_CHANNEL_CAPACITY,
            },
            mpsc::TrySendError::Disconnected(_) => {
                WebhookQueueError::Storage("webhook worker stopped".to_owned())
            }
        })
    }
}

impl HttpBridge for ReliableWebhookHandle {
    fn perform_request(
        &self,
        resource: &str,
        url: &str,
        method: &str,
        body: &str,
        headers: &[(String, String)],
    ) -> Result<String, String> {
        // Fast synchronous policy & rate validation; ZERO disk/network I/O on tick thread!
        if let Err(err) = self.inner.policy.validate_destination(url) {
            self.inner.rejected_count.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
        let clean_method = match validate_webhook_request_parts(method, body, headers) {
            Ok(m) => m,
            Err(err) => {
                self.inner.rejected_count.fetch_add(1, Ordering::Relaxed);
                return Err(err);
            }
        };

        let now = Instant::now();
        {
            let mut rate = self.inner.rate.lock().expect("webhook rate lock");
            if !rate.global.allow(1.0, now) {
                self.inner.rejected_count.fetch_add(1, Ordering::Relaxed);
                return Err("global webhook rate limit exceeded".to_owned());
            }
            if rate.per_resource.len() >= 256 && !rate.per_resource.contains_key(resource) {
                rate.per_resource.clear();
            }
            let res_bucket = rate
                .per_resource
                .entry(resource.to_owned())
                .or_insert_with(|| TokenBucket::new(5.0, 1.0, now));
            if !res_bucket.allow(1.0, now) {
                self.inner.rejected_count.fetch_add(1, Ordering::Relaxed);
                return Err(format!(
                    "webhook rate limit exceeded for resource '{resource}'"
                ));
            }
        }

        let cmd = WorkerCmd::Enqueue(EnqueueWebhookRequest {
            resource: resource.to_owned(),
            url: url.to_owned(),
            method: clean_method,
            body: body.to_owned(),
            headers: headers.to_vec(),
            ttl_secs: None,
        });
        let send_res = {
            let guard = self.inner.intake_tx.lock().expect("webhook intake lock");
            guard.try_send(cmd)
        };
        match send_res {
            Ok(()) => {
                self.inner.accepted_count.fetch_add(1, Ordering::Relaxed);
                Ok("queued".to_owned())
            }
            Err(mpsc::TrySendError::Full(_)) => {
                self.inner.rejected_count.fetch_add(1, Ordering::Relaxed);
                Err("webhook intake buffer is full".to_owned())
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.inner.rejected_count.fetch_add(1, Ordering::Relaxed);
                Err("webhook worker is shut down".to_owned())
            }
        }
    }
}

/// Owned off-tick persistent webhook service isolating gameplay ticks from webhook outages.
pub struct ReliableWebhookService {
    handle: ReliableWebhookHandle,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ReliableWebhookService {
    /// Starts the off-tick persistent webhook service backed by `db_path` (or in-memory if `None`)
    /// using the production [`LiveSsrfPinnedTransport`].
    pub fn start(
        db_path: Option<&Path>,
        policy: WebhookQueuePolicy,
    ) -> Result<Self, WebhookQueueError> {
        Self::start_with_transport(db_path, policy, Arc::new(LiveSsrfPinnedTransport))
    }

    /// Starts the off-tick service with a custom [`WebhookTransport`] (used by tests to verify
    /// outage isolation, retries, and restart recovery deterministically).
    pub fn start_with_transport(
        db_path: Option<&Path>,
        policy: WebhookQueuePolicy,
        transport: Arc<dyn WebhookTransport>,
    ) -> Result<Self, WebhookQueueError> {
        let policy = policy.sanitized();
        let now_unix = now_unix_secs();
        let queue = match db_path {
            Some(path) => PersistentWebhookQueue::open(path, policy.clone(), now_unix)?,
            None => PersistentWebhookQueue::open_in_memory(policy.clone(), now_unix)?,
        };
        let (tx, rx) = mpsc::sync_channel::<WorkerCmd>(INTAKE_CHANNEL_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let worker = thread::Builder::new()
            .name("americasm-webhook-reliable".to_owned())
            .spawn(move || reliable_worker_loop(queue, transport, rx, stop_bg))
            .map_err(|e| WebhookQueueError::Storage(format!("spawn webhook worker failed: {e}")))?;

        let now = Instant::now();
        let handle = ReliableWebhookHandle {
            inner: Arc::new(ReliableHandleInner {
                policy,
                intake_tx: Mutex::new(tx),
                rate: Mutex::new(ServiceRateState {
                    global: TokenBucket::new(20.0, 5.0, now),
                    per_resource: HashMap::new(),
                }),
                accepted_count: AtomicU64::new(0),
                rejected_count: AtomicU64::new(0),
            }),
        };

        Ok(Self {
            handle,
            stop,
            worker: Some(worker),
        })
    }

    pub fn handle(&self) -> ReliableWebhookHandle {
        self.handle.clone()
    }
}

impl Drop for ReliableWebhookService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(guard) = self.handle.inner.intake_tx.lock() {
            let _ = guard.try_send(WorkerCmd::Shutdown);
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn reliable_worker_loop(
    mut queue: PersistentWebhookQueue,
    transport: Arc<dyn WebhookTransport>,
    rx: mpsc::Receiver<WorkerCmd>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(cmd) => {
                if handle_worker_cmd(&mut queue, cmd) {
                    break;
                }
                // Drain any additional immediately queued commands before processing deliveries.
                while let Ok(next_cmd) = rx.try_recv() {
                    if handle_worker_cmd(&mut queue, next_cmd) {
                        return;
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let now = now_unix_secs();
        // Process at most 1 due delivery per loop iteration so incoming admin queries and
        // enqueues are drained between every network attempt (prevents admin UI starvation
        // during upstream webhook outages).
        let _ = queue.process_due(transport.as_ref(), now, 1);
    }
}

fn handle_worker_cmd(queue: &mut PersistentWebhookQueue, cmd: WorkerCmd) -> bool {
    let now = now_unix_secs();
    match cmd {
        WorkerCmd::Enqueue(req) => {
            if let Err(err) = queue.enqueue(req, now) {
                tracing::warn!(%err, "failed to persist queued webhook delivery");
            }
            false
        }
        WorkerCmd::AdminList {
            status,
            limit,
            reply,
        } => {
            let _ = reply.send(queue.list_deliveries_json(status, limit));
            false
        }
        WorkerCmd::AdminDetail { delivery_id, reply } => {
            let _ = reply.send(queue.delivery_detail_json(&delivery_id));
            false
        }
        WorkerCmd::AdminManualRetry {
            delivery_id,
            extend_ttl_secs,
            reply,
        } => {
            let _ = reply.send(queue.manual_retry(&delivery_id, now, extend_ttl_secs));
            false
        }
        WorkerCmd::AdminCancel { delivery_id, reply } => {
            let _ = reply.send(queue.cancel_delivery(&delivery_id, now));
            false
        }
        WorkerCmd::AdminEnqueue { req, reply } => {
            let res = queue.enqueue(req, now).and_then(|id| {
                queue
                    .get_delivery(&id)?
                    .ok_or(WebhookQueueError::NotFound(id))
            });
            let _ = reply.send(res);
            false
        }
        WorkerCmd::Shutdown => true,
    }
}

// ---- Redaction & Security Helpers ----

/// Returns `true` when `path` represents SQLite's special in-memory specifier (`":memory:"`,
/// `"file::memory:..."`, or empty) and must NEVER be transformed into a sibling disk filename.
pub fn is_in_memory_sqlite_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case(":memory:")
        || trimmed.to_ascii_lowercase().starts_with("file::memory:")
}

/// Derives a sibling SQLite path (e.g. `server.db` + `"webhooks.sqlite"` -> `server.webhooks.sqlite`)
/// for real filesystem paths while returning `None` for `:memory:` / empty paths so tests never
/// leave literal `:memory:.webhooks.sqlite` files in the working directory.
pub fn derive_sibling_sqlite_path(db_path: &Path, extension: &str) -> Option<std::path::PathBuf> {
    if is_in_memory_sqlite_path(db_path) {
        return None;
    }
    Some(db_path.with_extension(extension))
}

/// Redacts sensitive webhook tokens from URLs (Discord `/api/webhooks/<id>/<token>`,
/// Slack `/services/...`, sensitive query parameters, and any URL userinfo).
pub fn redact_webhook_url(raw_url: &str) -> String {
    let trimmed = raw_url.trim();
    // `get` instead of a slice: the text can be an error message, and a multi-byte character
    // across the probed offset would make a slice panic.
    let has_prefix = |prefix: &str| {
        trimmed
            .get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    };
    let (scheme, rest) = if has_prefix("https://") {
        ("https://", &trimmed[8..])
    } else if has_prefix("http://") {
        ("http://", &trimmed[7..])
    } else {
        return "[REDACTED_URL]".to_owned();
    };
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => rest.split_at(idx),
        None => (rest, ""),
    };
    let safe_authority = match authority.rsplit_once('@') {
        Some((_, host_part)) => host_part,
        None => authority,
    };
    let (path, query_opt) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    let safe_path = redact_webhook_path(path);
    let mut out = format!("{scheme}{safe_authority}{safe_path}");
    if let Some(q) = query_opt {
        out.push('?');
        for (i, pair) in q.split('&').enumerate() {
            if i > 0 {
                out.push('&');
            }
            if let Some((k, v)) = pair.split_once('=') {
                if is_sensitive_key_name(k) {
                    out.push_str(k);
                    out.push_str("=[REDACTED]");
                } else {
                    out.push_str(k);
                    out.push('=');
                    out.push_str(v);
                }
            } else {
                out.push_str(pair);
            }
        }
    }
    out
}

fn redact_webhook_path(path: &str) -> String {
    let segs: Vec<&str> = path.split('/').collect();
    // Discord-style: `/api/webhooks/<id>/<token>` or `/api/v10/webhooks/<id>/<token>`
    for i in 0..segs.len() {
        if segs[i].eq_ignore_ascii_case("webhooks") && i + 2 < segs.len() {
            let mut rebuilt: Vec<&str> = segs[..=i + 1].to_vec();
            rebuilt.push("[REDACTED]");
            return rebuilt.join("/");
        }
        // Slack-style: `/services/<T>/<B>/<token>`
        if segs[i].eq_ignore_ascii_case("services") && i + 2 < segs.len() {
            let mut rebuilt: Vec<&str> = segs[..=i].to_vec();
            rebuilt.push("[REDACTED]");
            return rebuilt.join("/");
        }
    }
    path.to_owned()
}

/// Returns `true` if a header or query key name may contain credentials or secrets.
pub fn is_sensitive_key_name(key: &str) -> bool {
    let lc = key.trim().to_ascii_lowercase();
    matches!(
        lc.as_str(),
        "authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "api_key"
            | "apikey"
            | "token"
            | "access_token"
            | "secret"
            | "password"
            | "sig"
            | "signature"
            | "key"
            | "auth"
    ) || lc.contains("secret")
        || lc.contains("token")
        || lc.contains("auth")
        || lc.contains("password")
        || lc.contains("api-key")
        || lc.contains("api_key")
        || lc.contains("signature")
}

/// Redacts sensitive header values for safe admin diagnostics display.
pub fn redact_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| {
            if is_sensitive_key_name(k) {
                (k.clone(), "[REDACTED]".to_owned())
            } else {
                (k.clone(), redact_diagnostic_text(v))
            }
        })
        .collect()
}

/// Scrubs bearer/basic tokens, key=value secrets, and webhook URLs from diagnostic text.
pub fn redact_diagnostic_text(input: &str) -> String {
    let mut scrubbed = String::with_capacity(input.len().min(MAX_DIAGNOSTIC_LEN));
    for (idx, word) in input.split_whitespace().enumerate() {
        if idx > 0 {
            scrubbed.push(' ');
        }
        let cleaned = if let Some(url_idx) = find_embedded_http_url_start(word) {
            let prefix = &word[..url_idx];
            let rest = &word[url_idx..];
            let url_part = rest.trim_end_matches(['"', '\'', ')', ']', ',', ';', '.']);
            let suffix = &rest[url_part.len()..];
            format!("{prefix}{}{suffix}", redact_webhook_url(url_part))
        } else {
            let unquoted = word.trim_matches(['"', '\'', '(', ')', '[', ']', ',', ';']);
            if let Some((k, _)) = unquoted.split_once('=')
                && is_sensitive_key_name(k)
            {
                format!("{k}=[REDACTED]")
            } else if let Some((k, _)) = unquoted.split_once(':')
                && is_sensitive_key_name(k)
            {
                format!("{k}:[REDACTED]")
            } else {
                word.to_owned()
            }
        };
        scrubbed.push_str(&cleaned);
    }
    // Scrub `Bearer <next>` / `Basic <next>` token sequences as well.
    let tokens: Vec<&str> = scrubbed.split(' ').collect();
    let mut final_words = Vec::with_capacity(tokens.len());
    let mut skip_next = false;
    for tok in tokens {
        if skip_next {
            final_words.push("[REDACTED]");
            skip_next = false;
            continue;
        }
        if tok.eq_ignore_ascii_case("bearer") || tok.eq_ignore_ascii_case("basic") {
            final_words.push(tok);
            skip_next = true;
        } else {
            final_words.push(tok);
        }
    }
    let joined = final_words.join(" ");
    joined
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_DIAGNOSTIC_LEN)
        .collect()
}

fn find_embedded_http_url_start(word: &str) -> Option<usize> {
    let lower = word.to_ascii_lowercase();
    let https = lower.find("https://");
    let http = lower.find("http://");
    match (https, http) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn extract_clean_url_path(path_and_query: &str) -> Result<&str, String> {
    let path = path_and_query
        .split('?')
        .next()
        .unwrap_or(path_and_query);
    let lower = path.to_ascii_lowercase();
    if path.contains('\\')
        || lower.contains("%2e")
        || lower.contains("%2f")
        || lower.contains("%5c")
    {
        return Err("webhook URL path contains forbidden traversal or encoded path separator".to_owned());
    }
    for seg in path.split('/') {
        if seg == "." || seg == ".." {
            return Err("webhook URL path contains forbidden dot-segment traversal".to_owned());
        }
    }
    Ok(path)
}

fn path_matches_segment_prefix(req_path: &str, pref_path: &str) -> bool {
    if pref_path == "/" {
        return req_path.starts_with('/');
    }
    if pref_path.ends_with('/') {
        req_path.starts_with(pref_path)
    } else {
        req_path == pref_path
            || req_path
                .strip_prefix(pref_path)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

fn is_retryable_http_status(code: u16) -> bool {
    code == 408 || code == 429 || (500..=599).contains(&code)
}

fn generate_stable_delivery_id() -> Result<String, WebhookQueueError> {
    let mut raw = [0u8; 16];
    getrandom::fill(&mut raw)
        .map_err(|e| WebhookQueueError::Storage(format!("RNG failed for delivery ID: {e}")))?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    out.push_str("whd_");
    for &b in &raw {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    Ok(out)
}

fn row_to_delivery_view(r: &rusqlite::Row<'_>) -> rusqlite::Result<WebhookDeliveryView> {
    let status_s: String = r.get(5)?;
    let last_attempt: Option<i64> = r.get(11)?;
    let completed: Option<i64> = r.get(12)?;
    let http_status: Option<i64> = r.get(13)?;
    let headers_json: String = r.get(15)?;
    let raw_headers = decode_headers_json(&headers_json);
    Ok(WebhookDeliveryView {
        delivery_id: r.get(0)?,
        resource: r.get(1)?,
        host: r.get(2)?,
        redacted_url: r.get(3)?,
        method: r.get(4)?,
        status: DeliveryStatus::parse(&status_s).unwrap_or(DeliveryStatus::DeadLetter),
        attempts: r.get(6)?,
        max_attempts: r.get(7)?,
        created_at_unix: r.get::<_, i64>(8)? as u64,
        expires_at_unix: r.get::<_, i64>(9)? as u64,
        next_attempt_at_unix: r.get::<_, i64>(10)? as u64,
        last_attempt_at_unix: last_attempt.map(|v| v as u64),
        completed_at_unix: completed.map(|v| v as u64),
        last_http_status: http_status.and_then(|c| u16::try_from(c).ok()),
        last_error_redacted: r.get(14)?,
        redacted_headers: redact_headers(&raw_headers),
    })
}

fn encode_headers_json(headers: &[(String, String)]) -> String {
    let mut out = String::from("[");
    for (i, (k, v)) in headers.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&format!(
            r#"["{}","{}"]"#,
            escape_json_str(k),
            escape_json_str(v),
        ));
    }
    out.push(']');
    out
}

fn decode_headers_json(raw: &str) -> Vec<(String, String)> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('[') || !trimmed.ends_with(']') {
        return Vec::new();
    }
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut depth = 0usize;
    let mut pair_start: Option<usize> = None;
    for (idx, ch) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quotes {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quotes = !in_quotes;
            continue;
        }
        if !in_quotes {
            if ch == '[' {
                if depth == 0 {
                    pair_start = Some(idx);
                }
                depth += 1;
            } else if ch == ']' {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(st) = pair_start.take()
                    && let Some((k, v)) = parse_two_string_tuple(&inner[st + 1..idx])
                {
                    out.push((k, v));
                }
            }
        }
    }
    out
}

fn parse_two_string_tuple(inner: &str) -> Option<(String, String)> {
    let mut strings = Vec::new();
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            let mut s = String::new();
            let mut esc = false;
            for c in chars.by_ref() {
                if esc {
                    match c {
                        '"' => s.push('"'),
                        '\\' => s.push('\\'),
                        'n' => s.push('\n'),
                        'r' => s.push('\r'),
                        't' => s.push('\t'),
                        other => s.push(other),
                    }
                    esc = false;
                } else if c == '\\' {
                    esc = true;
                } else if c == '"' {
                    break;
                } else {
                    s.push(c);
                }
            }
            strings.push(s);
        }
    }
    if strings.len() == 2 {
        Some((strings.remove(0), strings.remove(0)))
    } else {
        None
    }
}

fn opt_u64_json(v: Option<u64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_owned(),
    }
}

fn opt_u16_json(v: Option<u16>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_owned(),
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ---- Production Pinned HTTP / HTTPS Transport ----

pub(crate) fn pinned_https_curl_command(
    addr: SocketAddr,
    req: &OutboundWebhookRequest,
    headers: &[(String, String)],
) -> std::process::Command {
    use std::process::{Command, Stdio};
    let ip = match addr.ip() {
        IpAddr::V6(v6) => format!("[{v6}]"),
        IpAddr::V4(v4) => v4.to_string(),
    };
    let host = req
        .parsed_url
        .host
        .trim_start_matches('[')
        .trim_end_matches(']');
    let url = format!(
        "https://{}:{}{}",
        if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_owned()
        },
        req.parsed_url.port,
        req.parsed_url.path_and_query
    );
    let mut cmd = Command::new("curl");
    cmd.arg("--silent")
        .arg("--show-error")
        // A `{a,b}` or `[1-3]` in a script's path goes out as written, not as several requests.
        .arg("--globoff")
        .arg("--proto")
        .arg("=https")
        .arg("--max-redirs")
        .arg("0")
        .arg("--max-time")
        .arg(LIVE_WEBHOOK_IO_TIMEOUT.as_secs().max(1).to_string())
        .arg("--max-filesize")
        .arg(MAX_WEBHOOK_RESP_BYTES.to_string())
        .arg("--resolve")
        .arg(format!("{host}:{}:{ip}", req.parsed_url.port))
        .arg("--request")
        .arg(&req.method)
        .arg("--user-agent")
        .arg("AmericasM-Server/2.0")
        .arg("--output")
        .arg(if cfg!(windows) { "NUL" } else { "/dev/null" })
        .arg("--write-out")
        .arg("%{http_code}");
    let mut has_content_type = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
        }
        cmd.arg("--header").arg(format!("{k}: {v}"));
    }
    if !req.body.is_empty() {
        if !has_content_type {
            cmd.arg("--header").arg("Content-Type: application/json");
        }
        cmd.arg("--data-binary").arg("@-");
    }
    cmd.arg("--").arg(&url);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn send_pinned_https_curl(
    addr: SocketAddr,
    req: &OutboundWebhookRequest,
    headers: &[(String, String)],
) -> Result<u16, String> {
    let mut child = pinned_https_curl_command(addr, req, headers)
        .spawn()
        .map_err(|e| format!("HTTPS webhooks require curl on PATH ({e})"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(req.body.as_bytes());
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("curl did not finish: {e}"))?;
    let code = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u16>()
        .unwrap_or(0);
    if code == 0 {
        return Err(format!(
            "curl delivery failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(code)
}

fn send_pinned_http(
    addr: SocketAddr,
    req: &OutboundWebhookRequest,
    headers: &[(String, String)],
) -> Result<u16, String> {
    send_pinned_http_within(addr, req, headers, LIVE_WEBHOOK_IO_TIMEOUT)
}

/// Delivers over plain HTTP. `total` bounds reading the response from the moment the request is
/// sent (the HTTPS path has the same bound through curl's `--max-time`): a server that answers
/// one byte at a time never keeps the delivery worker longer than that.
fn send_pinned_http_within(
    addr: SocketAddr,
    req: &OutboundWebhookRequest,
    headers: &[(String, String)],
    total: Duration,
) -> Result<u16, String> {
    let mut stream = TcpStream::connect_timeout(&addr, LIVE_WEBHOOK_IO_TIMEOUT)
        .map_err(|e| format!("TCP connect failed: {e}"))?;
    let _ = stream.set_read_timeout(Some(LIVE_WEBHOOK_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(LIVE_WEBHOOK_IO_TIMEOUT));

    let host_formatted = if req.parsed_url.host.contains(':') {
        format!("[{}]", req.parsed_url.host)
    } else {
        req.parsed_url.host.clone()
    };
    let host_hdr = if req.parsed_url.port == 80 {
        host_formatted
    } else {
        format!("{host_formatted}:{}", req.parsed_url.port)
    };
    let mut has_content_type = false;
    let mut raw = format!(
        "{} {} HTTP/1.1\r\nHost: {host_hdr}\r\nUser-Agent: AmericasM-Server/2.0\r\nConnection: close\r\nContent-Length: {}\r\n",
        req.method,
        req.parsed_url.path_and_query,
        req.body.len()
    );
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
        }
        raw.push_str(k);
        raw.push_str(": ");
        raw.push_str(v);
        raw.push_str("\r\n");
    }
    if !has_content_type && !req.body.is_empty() {
        raw.push_str("Content-Type: application/json\r\n");
    }
    raw.push_str("\r\n");
    raw.push_str(&req.body);

    stream
        .write_all(raw.as_bytes())
        .map_err(|e| format!("HTTP write failed: {e}"))?;
    let mut resp = Vec::with_capacity(512);
    let mut buf = [0u8; 1024];
    let read_deadline = Instant::now() + total;
    // True when the read stopped for the deadline or an I/O error rather than a clean EOF or the
    // size cap, so the buffer may end in the middle of the status line.
    let mut cut_short = false;
    while resp.len() < MAX_WEBHOOK_RESP_BYTES {
        let Some(left) = read_deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
        else {
            cut_short = true;
            break;
        };
        let _ = stream.set_read_timeout(Some(left.min(LIVE_WEBHOOK_IO_TIMEOUT)));
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(MAX_WEBHOOK_RESP_BYTES - resp.len());
                resp.extend_from_slice(&buf[..take]);
            }
            Err(_) => {
                cut_short = true;
                break;
            }
        }
    }
    let status = parse_status_line(&resp, cut_short);
    if status == 0 {
        return Err("remote server returned empty or malformed HTTP status line".to_owned());
    }
    Ok(status)
}

/// The status code of the HTTP response in `resp`, or 0 when there is none. `cut_short` is true
/// when the read ended early (deadline or I/O error), so the buffer may stop inside the status line.
fn parse_status_line(resp: &[u8], cut_short: bool) -> u16 {
    // Only the status line is decoded: a body cut inside a multibyte character must not
    // invalidate a status that already arrived.
    let line_end = resp.iter().position(|&b| b == b'\n').unwrap_or(resp.len());
    let line = std::str::from_utf8(&resp[..line_end]).unwrap_or("");
    let code = line.split_whitespace().nth(1);
    // The code's own end inside the line (not the first place its text occurs: a line cut right
    // after "HTTP/1.1 1" would otherwise find the "1" of "1.1").
    let code_end = code.map(|c| c.as_ptr() as usize - line.as_ptr() as usize + c.len());
    // A cut-short read must show the byte after the code: `50` of a slow `500` is not a status.
    let code_is_complete =
        !cut_short || code_end.is_some_and(|end| line.len() > end || line_end < resp.len());
    code.filter(|_| code_is_complete)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn a_status_line_cut_inside_the_version_is_not_a_status() {
        // The deadline cut the line right after the "1" of the version or of the code.
        for cut in [&b"HTTP/1.1 1"[..], &b"HTTP/1.0 1"[..], &b"HTTP/1.1 50"[..]] {
            assert_eq!(parse_status_line(cut, true), 0, "{:?}", cut);
        }
        // The byte after the code proves it complete.
        assert_eq!(parse_status_line(b"HTTP/1.1 204 No Content\r\n", true), 204);
        assert_eq!(parse_status_line(b"HTTP/1.1 204 ", true), 204);
        assert_eq!(parse_status_line(b"HTTP/1.0 200\r\nx", true), 200);
        assert_eq!(parse_status_line(b"HTTP/1.1 200", false), 200);
        assert_eq!(parse_status_line(b"", true), 0);
    }

    fn request_to(addr: SocketAddr) -> OutboundWebhookRequest {
        OutboundWebhookRequest {
            delivery_id: "d1".to_owned(),
            attempt_no: 1,
            resource: "test".to_owned(),
            parsed_url: ParsedWebhookUrl {
                is_https: false,
                host: addr.ip().to_string(),
                port: addr.port(),
                path_and_query: "/hook".to_owned(),
            },
            method: "POST".to_owned(),
            body: "{}".to_owned(),
            headers: Vec::new(),
        }
    }

    /// The public path refuses loopback, so the private sender is driven directly. A
    /// server that sends one byte every 100 ms stays inside every per-read timeout; only a total
    /// deadline ends the delivery.
    #[test]
    fn plain_http_response_read_has_a_total_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = [0u8; 1024];
            let _ = conn.read(&mut req);
            // About 8 s of dripping: far past the 3 s bound, short enough to end the test.
            let slow = b"HTTP/1.1 200 OK\r\nX-Slow: "
                .iter()
                .copied()
                .chain(std::iter::repeat_n(b'a', 80));
            for byte in slow {
                if conn.write_all(&[byte]).is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
        let started = Instant::now();
        let outcome = send_pinned_http(addr, &request_to(addr), &[]);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "the response read ran for {elapsed:?}: no total deadline ({outcome:?})"
        );
        // The status line arrived before the deadline, so the delivery still counts.
        assert_eq!(outcome, Ok(200));
        drop(server);
    }

    /// Serves `chunks` (bytes, pause before the next) to one connection and returns the outcome of
    /// a delivery bounded by `total`.
    fn drip(chunks: Vec<(Vec<u8>, u64)>, total: Duration) -> Result<u16, String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = [0u8; 1024];
            let _ = conn.read(&mut req);
            for (bytes, pause_ms) in chunks {
                if conn.write_all(&bytes).is_err() {
                    return;
                }
                let _ = conn.flush();
                thread::sleep(Duration::from_millis(pause_ms));
            }
        });
        let outcome = send_pinned_http_within(addr, &request_to(addr), &[], total);
        drop(server);
        outcome
    }

    #[test]
    fn plain_http_deadline_inside_the_status_code_is_not_a_status() {
        // `50` of a slowly delivered `500` must not be read as status 50.
        let outcome = drip(
            vec![
                (b"HTTP/1.1 ".to_vec(), 400),
                (b"50".to_vec(), 800),
                (b"0 Oops\r\n\r\n".to_vec(), 0),
            ],
            Duration::from_millis(600),
        );
        assert!(
            outcome.is_err(),
            "truncated status code accepted: {outcome:?}"
        );
    }

    #[test]
    fn plain_http_status_survives_a_body_cut_inside_a_utf8_character() {
        let euro = "\u{20ac}".as_bytes().to_vec();
        let outcome = drip(
            vec![
                (
                    b"HTTP/1.1 200 OK\r\n\r\n"
                        .iter()
                        .copied()
                        .chain([euro[0]])
                        .collect(),
                    800,
                ),
                (euro[1..].to_vec(), 0),
            ],
            Duration::from_millis(400),
        );
        assert_eq!(outcome, Ok(200));
    }

    #[test]
    fn plain_http_normal_response_is_unaffected_by_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = [0u8; 1024];
            let _ = conn.read(&mut req);
            let _ = conn.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
        });
        assert_eq!(send_pinned_http(addr, &request_to(addr), &[]), Ok(204));
        server.join().unwrap();
    }
}
