//! Minimal MySQL / MariaDB client/server protocol client, used by [`crate::remote_db`].
//!
//! Scope, on purpose small:
//! - Authentication: `mysql_native_password` (MariaDB's default) and `caching_sha2_password`
//!   (MySQL 8's default). The second sends the password itself only inside TLS, as MySQL asks;
//!   without TLS only its scrambled fast path works.
//! - TLS: `ssl-mode=disabled`, `preferred` (default: TLS when the server offers it, no certificate
//!   check, like the `mysql` command line client), `required` (TLS or fail, no certificate check)
//!   and `verify_identity` (TLS with a certificate from a public authority for the host name).
//! - Queries: the text protocol for statements without parameters, prepared statements with text
//!   parameters for everything else (values are never spliced into SQL text). Results come back
//!   as text, like [`crate::pg_wire`].
//! - The session runs with `ANSI_QUOTES` (identifiers in double quotes, like PostgreSQL) and
//!   `NO_BACKSLASH_ESCAPES`.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};

/// Largest packet sent or accepted in one piece (the protocol's own limit; bigger ones are split).
const MAX_PACKET: usize = 0xFF_FFFF;
/// Largest result accepted (guards against a hostile or broken server).
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

const CLIENT_LONG_PASSWORD: u32 = 0x1;
const CLIENT_LONG_FLAG: u32 = 0x4;
const CLIENT_CONNECT_WITH_DB: u32 = 0x8;
const CLIENT_PROTOCOL_41: u32 = 0x200;
const CLIENT_SSL: u32 = 0x800;
const CLIENT_TRANSACTIONS: u32 = 0x2000;
const CLIENT_SECURE_CONNECTION: u32 = 0x8000;
const CLIENT_MULTI_STATEMENTS: u32 = 0x1_0000;
const CLIENT_MULTI_RESULTS: u32 = 0x2_0000;
const CLIENT_PLUGIN_AUTH: u32 = 0x8_0000;
const CLIENT_PLUGIN_AUTH_LENENC: u32 = 0x20_0000;

const SERVER_MORE_RESULTS_EXISTS: u16 = 0x0008;
/// `utf8mb4_general_ci`: the connection character set (column collations are set per table).
const CHARSET_UTF8MB4: u8 = 45;

const COM_QUIT: u8 = 0x01;
const COM_QUERY: u8 = 0x03;
const COM_STMT_PREPARE: u8 = 0x16;
const COM_STMT_EXECUTE: u8 = 0x17;
const COM_STMT_CLOSE: u8 = 0x19;

/// One result row: column values in text form (`None` = SQL NULL).
pub type MyRow = Vec<Option<String>>;

/// TLS choice, from `ssl-mode` in `database_url`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SslMode {
    Disabled,
    Preferred,
    Required,
    VerifyIdentity,
}

impl SslMode {
    /// Reads an `ssl-mode` / `sslmode` value (`None` = default).
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        let Some(raw) = raw else {
            return Ok(Self::Preferred);
        };
        match raw.to_ascii_lowercase().replace('-', "_").as_str() {
            "disabled" | "disable" | "false" | "0" => Ok(Self::Disabled),
            "preferred" | "prefer" => Ok(Self::Preferred),
            "required" | "require" | "true" | "1" => Ok(Self::Required),
            "verify_identity" | "verify_full" => Ok(Self::VerifyIdentity),
            other => Err(format!(
                "ssl-mode={other} is not supported (use disabled, preferred, required or \
                 verify_identity)"
            )),
        }
    }
}

/// True for a database on this machine, where an unencrypted connection never leaves it.
fn is_local_db_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Logs once per process that `ssl-mode = preferred` fell back to an unencrypted connection to
/// another machine (the server did not offer TLS), so the operator learns it from the log.
fn warn_plaintext_once(host: &str) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::warn!(
            host,
            "the MySQL connection is not encrypted: the database server does not offer TLS and ssl-mode is preferred; set ssl-mode = required to refuse it"
        );
    }
}

/// Connection settings for [`MyConn::connect`].
#[derive(Clone)]
pub struct MyConfig {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: Option<String>,
    pub ssl_mode: SslMode,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
}

impl std::fmt::Debug for MyConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MyConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("ssl_mode", &self.ssl_mode)
            .finish()
    }
}

/// A server error or a transport failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MyError {
    /// Server error number (`0` for I/O / protocol failures).
    pub errno: u16,
    pub message: String,
}

impl std::fmt::Display for MyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.errno == 0 {
            write!(f, "{}", self.message)
        } else {
            write!(f, "{} (error {})", self.message, self.errno)
        }
    }
}

impl MyError {
    fn proto(msg: impl Into<String>) -> Self {
        Self {
            errno: 0,
            message: msg.into(),
        }
    }
    /// `true` when the failure was the connection (retry after reconnecting), not the SQL.
    pub fn is_connection(&self) -> bool {
        // 1053 shutdown, 1077/1152/1153/1159/1161 network, 1927 killed, 4031 idle disconnect.
        self.errno == 0 || matches!(self.errno, 1053 | 1077 | 1152..=1161 | 1927 | 4031)
    }
}

impl From<io::Error> for MyError {
    fn from(e: io::Error) -> Self {
        Self::proto(format!("connection error: {e}"))
    }
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

/// One open MySQL / MariaDB connection.
pub struct MyConn {
    stream: Stream,
    seq: u8,
    broken: bool,
    /// Server version text, e.g. `11.8.6-MariaDB-...` or `8.4.3`.
    pub server_version: String,
}

/// Column type and unsigned flag, as the binary protocol needs them.
#[derive(Clone, Copy)]
struct ColType {
    ty: u8,
    unsigned: bool,
}

struct Greeting {
    version: String,
    caps: u32,
    scramble: Vec<u8>,
    plugin: String,
}

impl MyConn {
    /// Connects, sets up TLS when wanted and authenticates.
    pub fn connect(cfg: &MyConfig) -> Result<Self, MyError> {
        let addrs: Vec<SocketAddr> = (cfg.host.as_str(), cfg.port)
            .to_socket_addrs()
            .map_err(|e| MyError::proto(format!("cannot resolve {}: {e}", cfg.host)))?
            .collect();
        let mut last_err = None;
        let mut tcp = None;
        for addr in &addrs {
            match TcpStream::connect_timeout(addr, cfg.connect_timeout) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            MyError::proto(format!(
                "cannot connect to {}:{}: {}",
                cfg.host,
                cfg.port,
                last_err.map_or_else(|| "no address".to_owned(), |e| e.to_string())
            ))
        })?;
        tcp.set_read_timeout(Some(cfg.io_timeout))?;
        tcp.set_write_timeout(Some(cfg.io_timeout))?;
        let _ = tcp.set_nodelay(true);
        let mut conn = Self {
            stream: Stream::Plain(tcp),
            seq: 0,
            broken: false,
            server_version: String::new(),
        };

        let greeting = parse_greeting(&conn.read_packet()?)?;
        conn.server_version.clone_from(&greeting.version);
        let mut caps = CLIENT_LONG_PASSWORD
            | CLIENT_LONG_FLAG
            | CLIENT_PROTOCOL_41
            | CLIENT_TRANSACTIONS
            | CLIENT_SECURE_CONNECTION
            | CLIENT_MULTI_STATEMENTS
            | CLIENT_MULTI_RESULTS
            | CLIENT_PLUGIN_AUTH
            | CLIENT_PLUGIN_AUTH_LENENC
            | CLIENT_CONNECT_WITH_DB;
        caps &= greeting.caps | CLIENT_CONNECT_WITH_DB;
        if caps & CLIENT_PROTOCOL_41 == 0 || caps & CLIENT_PLUGIN_AUTH == 0 {
            return Err(MyError::proto("the database server is too old (MySQL 5.7+ / MariaDB 10.3+ needed)"));
        }
        let offers_tls = greeting.caps & CLIENT_SSL != 0;
        let use_tls = match cfg.ssl_mode {
            SslMode::Disabled => false,
            SslMode::Preferred => offers_tls,
            SslMode::Required | SslMode::VerifyIdentity => {
                if !offers_tls {
                    return Err(MyError::proto(
                        "the database server does not offer TLS, but ssl-mode asks for it",
                    ));
                }
                true
            }
        };
        if !use_tls && matches!(cfg.ssl_mode, SslMode::Preferred) && !is_local_db_host(&cfg.host) {
            warn_plaintext_once(&cfg.host);
        }
        if use_tls {
            caps |= CLIENT_SSL;
            let mut req = Vec::with_capacity(32);
            req.extend_from_slice(&caps.to_le_bytes());
            req.extend_from_slice(&(MAX_PACKET as u32).to_le_bytes());
            req.push(CHARSET_UTF8MB4);
            req.extend_from_slice(&[0u8; 23]);
            conn.write_packet(&req)?;
            conn.start_tls(cfg)?;
        }

        let auth = auth_response(&greeting.plugin, cfg.password.as_deref(), &greeting.scramble)?;
        let mut resp = Vec::new();
        resp.extend_from_slice(&caps.to_le_bytes());
        resp.extend_from_slice(&(MAX_PACKET as u32).to_le_bytes());
        resp.push(CHARSET_UTF8MB4);
        resp.extend_from_slice(&[0u8; 23]);
        put_cstr(&mut resp, &cfg.user)?;
        put_lenenc_int(&mut resp, auth.len() as u64);
        resp.extend_from_slice(&auth);
        put_cstr(&mut resp, &cfg.database)?;
        put_cstr(&mut resp, &greeting.plugin)?;
        conn.write_packet(&resp)?;
        conn.finish_auth(cfg, &greeting.plugin, use_tls)?;

        conn.batch(
            "SET SESSION sql_mode = 'ANSI_QUOTES,NO_BACKSLASH_ESCAPES,STRICT_TRANS_TABLES,\
             NO_ENGINE_SUBSTITUTION', NAMES utf8mb4",
        )?;
        Ok(conn)
    }

    fn start_tls(&mut self, cfg: &MyConfig) -> Result<(), MyError> {
        let Stream::Plain(tcp) = &self.stream else {
            return Err(MyError::proto("TLS already started"));
        };
        let tcp = tcp.try_clone()?;
        // rustls 0.23.49 marks the ring provider deprecated for lacking post-quantum key exchange; it is still
        // supported and switching to aws-lc-rs would add a C build dependency.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| MyError::proto(format!("TLS setup: {e}")))?;
        let config = if cfg.ssl_mode == SslMode::VerifyIdentity {
            let roots =
                rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            builder.with_root_certificates(roots).with_no_client_auth()
        } else {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(EncryptOnly(provider)))
                .with_no_client_auth()
        };
        let name = rustls::pki_types::ServerName::try_from(cfg.host.clone())
            .map_err(|e| MyError::proto(format!("TLS server name {}: {e}", cfg.host)))?;
        let tls = rustls::ClientConnection::new(Arc::new(config), name)
            .map_err(|e| MyError::proto(format!("TLS setup: {e}")))?;
        let mut stream = rustls::StreamOwned::new(tls, tcp);
        while stream.conn.is_handshaking() {
            stream
                .conn
                .complete_io(&mut stream.sock)
                .map_err(|e| MyError::proto(format!("TLS handshake with the database: {e}")))?;
        }
        self.stream = Stream::Tls(Box::new(stream));
        Ok(())
    }

    fn finish_auth(
        &mut self,
        cfg: &MyConfig,
        first_plugin: &str,
        tls: bool,
    ) -> Result<(), MyError> {
        let mut plugin = first_plugin.to_owned();
        for _ in 0..4 {
            let p = self.read_packet()?;
            match p.first() {
                Some(0x00) => return Ok(()),
                Some(0xFF) => return Err(parse_err(&p)),
                Some(0xFE) => {
                    // Auth switch: plugin name, then new scramble.
                    let rest = &p[1..];
                    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
                    plugin = String::from_utf8_lossy(&rest[..end]).into_owned();
                    let data = rest.get(end + 1..).unwrap_or_default();
                    let scramble = data.strip_suffix(&[0]).unwrap_or(data);
                    let auth = auth_response(&plugin, cfg.password.as_deref(), scramble)?;
                    self.write_packet(&auth)?;
                }
                Some(0x01) if plugin == "caching_sha2_password" => match p.get(1) {
                    Some(0x03) => {} // fast path accepted; OK follows
                    Some(0x04) => {
                        if !tls {
                            return Err(MyError::proto(
                                "MySQL wants the full password, which it accepts only over TLS: \
                                 enable TLS on the server (MySQL 8 has it on by default) and \
                                 remove ssl-mode=disabled, or log in once with the mysql client \
                                 so the server caches the password",
                            ));
                        }
                        let mut pw = Vec::new();
                        put_cstr(&mut pw, cfg.password.as_deref().unwrap_or(""))?;
                        self.write_packet(&pw)?;
                    }
                    _ => return Err(MyError::proto("unexpected caching_sha2_password step")),
                },
                _ => return Err(MyError::proto("unexpected authentication reply")),
            }
        }
        Err(MyError::proto("authentication did not finish"))
    }

    /// `true` after an I/O or protocol failure: drop this connection and reconnect.
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Runs one or more parameterless statements (text protocol, results discarded).
    pub fn batch(&mut self, sql: &str) -> Result<(), MyError> {
        self.text_query(sql).map(|_| ())
    }

    /// Runs one parameterless statement and returns the rows of its last result.
    pub fn text_query(&mut self, sql: &str) -> Result<Vec<MyRow>, MyError> {
        self.command(COM_QUERY, sql.as_bytes())?;
        loop {
            let (rows, more) = self.read_result(None)?;
            if !more {
                return Ok(rows);
            }
        }
    }

    /// Runs one statement with text parameters and returns its rows.
    pub fn query(&mut self, sql: &str, params: &[Option<&str>]) -> Result<Vec<MyRow>, MyError> {
        let mut out = self.pipeline(sql, std::slice::from_ref(&params.to_vec()))?;
        Ok(out.pop().unwrap_or_default())
    }

    /// Runs the same statement once per parameter set (prepared once). Stops at the first error
    /// (wrap in BEGIN/COMMIT).
    pub fn pipeline(
        &mut self,
        sql: &str,
        param_sets: &[Vec<Option<&str>>],
    ) -> Result<Vec<Vec<MyRow>>, MyError> {
        if param_sets.iter().all(Vec::is_empty) {
            let mut out = Vec::with_capacity(param_sets.len());
            for _ in param_sets {
                out.push(self.text_query(sql)?);
            }
            return Ok(out);
        }
        let (stmt, n_params) = self.prepare(sql)?;
        let res = (|| {
            let mut out = Vec::with_capacity(param_sets.len());
            for params in param_sets {
                if params.len() != n_params {
                    return Err(MyError::proto(format!(
                        "statement takes {n_params} parameters, got {}",
                        params.len()
                    )));
                }
                out.push(self.execute(stmt, params)?);
            }
            Ok(out)
        })();
        if !self.broken {
            let _ = self.command(COM_STMT_CLOSE, &stmt.to_le_bytes());
        }
        res
    }

    fn prepare(&mut self, sql: &str) -> Result<(u32, usize), MyError> {
        self.command(COM_STMT_PREPARE, sql.as_bytes())?;
        let p = self.read_packet()?;
        match p.first() {
            Some(0x00) if p.len() >= 12 => {}
            Some(0xFF) => return Err(parse_err(&p)),
            _ => return self.fail("bad prepare reply"),
        }
        let stmt = u32::from_le_bytes([p[1], p[2], p[3], p[4]]);
        let n_cols = usize::from(u16::from_le_bytes([p[5], p[6]]));
        let n_params = usize::from(u16::from_le_bytes([p[7], p[8]]));
        for count in [n_params, n_cols] {
            if count > 0 {
                for _ in 0..count {
                    self.read_packet()?;
                }
                self.read_eof()?;
            }
        }
        Ok((stmt, n_params))
    }

    fn execute(&mut self, stmt: u32, params: &[Option<&str>]) -> Result<Vec<MyRow>, MyError> {
        let mut body = Vec::new();
        body.extend_from_slice(&stmt.to_le_bytes());
        body.push(0); // no cursor
        body.extend_from_slice(&1u32.to_le_bytes());
        if !params.is_empty() {
            let mut nulls = vec![0u8; params.len().div_ceil(8)];
            for (i, p) in params.iter().enumerate() {
                if p.is_none() {
                    nulls[i / 8] |= 1 << (i % 8);
                }
            }
            body.extend_from_slice(&nulls);
            body.push(1); // types follow
            for _ in params {
                body.extend_from_slice(&[0xFD, 0]); // VAR_STRING, signed
            }
            for v in params.iter().flatten() {
                put_lenenc_int(&mut body, v.len() as u64);
                body.extend_from_slice(v.as_bytes());
            }
        }
        self.command(COM_STMT_EXECUTE, &body)?;
        let (rows, mut more) = self.read_result(Some(()))?;
        while more {
            more = self.read_result(Some(()))?.1;
        }
        Ok(rows)
    }

    /// Reads one result (OK, error or rows). `binary`: rows in the prepared statement format.
    /// Returns the rows and whether another result follows.
    fn read_result(&mut self, binary: Option<()>) -> Result<(Vec<MyRow>, bool), MyError> {
        let p = self.read_packet()?;
        match p.first() {
            Some(0x00) => {
                let mut at = 1;
                read_lenenc_int(&p, &mut at)?;
                read_lenenc_int(&p, &mut at)?;
                let status = u16_at(&p, at)?;
                return Ok((Vec::new(), status & SERVER_MORE_RESULTS_EXISTS != 0));
            }
            Some(0xFF) => return Err(parse_err(&p)),
            Some(0xFB) => return self.fail("LOCAL INFILE requests are refused"),
            None => return self.fail("empty reply"),
            _ => {}
        }
        let mut at = 0;
        let n_cols = usize::try_from(read_lenenc_int(&p, &mut at)?)
            .map_err(|_| MyError::proto("bad column count"))?;
        if n_cols == 0 || n_cols > 4096 {
            return self.fail("bad column count");
        }
        let mut types = Vec::with_capacity(n_cols);
        for _ in 0..n_cols {
            let def = self.read_packet()?;
            types.push(parse_column_type(&def)?);
        }
        self.read_eof()?;
        let mut rows = Vec::new();
        let mut total = 0usize;
        loop {
            let p = self.read_packet()?;
            if p.first() == Some(&0xFE) && p.len() < 9 {
                let status = u16_at(&p, 3).unwrap_or(0);
                return Ok((rows, status & SERVER_MORE_RESULTS_EXISTS != 0));
            }
            if p.first() == Some(&0xFF) {
                return Err(parse_err(&p));
            }
            total += p.len();
            if total > MAX_PAYLOAD {
                return self.fail("result too large");
            }
            rows.push(if binary.is_some() {
                parse_binary_row(&p, &types)?
            } else {
                parse_text_row(&p, n_cols)?
            });
        }
    }

    fn read_eof(&mut self) -> Result<(), MyError> {
        let p = self.read_packet()?;
        match p.first() {
            Some(0xFE) if p.len() < 9 => Ok(()),
            Some(0xFF) => Err(parse_err(&p)),
            _ => self.fail("expected end of column list"),
        }
    }

    fn fail<T>(&mut self, msg: &str) -> Result<T, MyError> {
        self.broken = true;
        Err(MyError::proto(format!("database protocol error: {msg}")))
    }

    fn command(&mut self, cmd: u8, body: &[u8]) -> Result<(), MyError> {
        self.seq = 0;
        let mut p = Vec::with_capacity(body.len() + 1);
        p.push(cmd);
        p.extend_from_slice(body);
        self.write_packet(&p)
    }

    fn write_packet(&mut self, payload: &[u8]) -> Result<(), MyError> {
        let mut out = Vec::with_capacity(payload.len() + 8);
        let mut chunks = payload.chunks(MAX_PACKET).peekable();
        if payload.is_empty() {
            out.extend_from_slice(&[0, 0, 0, self.seq]);
            self.seq = self.seq.wrapping_add(1);
        }
        while let Some(c) = chunks.next() {
            let len = c.len() as u32;
            out.extend_from_slice(&len.to_le_bytes()[..3]);
            out.push(self.seq);
            self.seq = self.seq.wrapping_add(1);
            out.extend_from_slice(c);
            if chunks.peek().is_none() && c.len() == MAX_PACKET {
                out.extend_from_slice(&[0, 0, 0, self.seq]);
                self.seq = self.seq.wrapping_add(1);
            }
        }
        let res = self.stream.write_all(&out).and_then(|()| self.stream.flush());
        res.inspect_err(|_| self.broken = true)?;
        Ok(())
    }

    fn read_packet(&mut self) -> Result<Vec<u8>, MyError> {
        let mut out = Vec::new();
        loop {
            let mut hdr = [0u8; 4];
            self.stream
                .read_exact(&mut hdr)
                .inspect_err(|_| self.broken = true)?;
            let len = usize::from(hdr[0]) | usize::from(hdr[1]) << 8 | usize::from(hdr[2]) << 16;
            self.seq = hdr[3].wrapping_add(1);
            if out.len() + len > MAX_PAYLOAD {
                return self.fail("packet too large");
            }
            let start = out.len();
            out.resize(start + len, 0);
            self.stream
                .read_exact(&mut out[start..])
                .inspect_err(|_| self.broken = true)?;
            if len < MAX_PACKET {
                return Ok(out);
            }
        }
    }
}

impl Drop for MyConn {
    fn drop(&mut self) {
        if !self.broken {
            let _ = self.command(COM_QUIT, &[]);
        }
    }
}

/// Encrypts the connection without checking the certificate (`ssl-mode=preferred/required`).
#[derive(Debug)]
struct EncryptOnly(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for EncryptOnly {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn parse_greeting(p: &[u8]) -> Result<Greeting, MyError> {
    if p.first() == Some(&0xFF) {
        return Err(parse_err(p));
    }
    if p.first() != Some(&10) {
        return Err(MyError::proto("not a MySQL / MariaDB server (protocol 10 expected)"));
    }
    let bad = || MyError::proto("bad greeting from the database server");
    let vend = p[1..].iter().position(|&b| b == 0).ok_or_else(bad)? + 1;
    let version = String::from_utf8_lossy(&p[1..vend]).into_owned();
    let mut at = vend + 1 + 4; // connection id
    let part1 = p.get(at..at + 8).ok_or_else(bad)?;
    at += 9; // + filler
    let cap_lo = u32::from(u16_at(p, at)?);
    at += 3; // + charset
    at += 2; // status
    let cap_hi = u32::from(u16_at(p, at)?);
    at += 2;
    let caps = cap_lo | cap_hi << 16;
    let auth_len = usize::from(*p.get(at).ok_or_else(bad)?);
    at += 11; // + reserved
    let part2_len = auth_len.saturating_sub(8).max(13);
    let part2 = p.get(at..at + part2_len).ok_or_else(bad)?;
    at += part2_len;
    let mut scramble = part1.to_vec();
    scramble.extend_from_slice(part2.strip_suffix(&[0]).unwrap_or(part2));
    let plugin = p
        .get(at..)
        .map(|r| {
            let end = r.iter().position(|&b| b == 0).unwrap_or(r.len());
            String::from_utf8_lossy(&r[..end]).into_owned()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "mysql_native_password".to_owned());
    Ok(Greeting {
        version,
        caps,
        scramble,
        plugin,
    })
}

/// The scrambled password for `plugin` (empty password: empty reply).
fn auth_response(plugin: &str, password: Option<&str>, scramble: &[u8]) -> Result<Vec<u8>, MyError> {
    let pw = password.unwrap_or("");
    if pw.is_empty() {
        return Ok(Vec::new());
    }
    let scramble = &scramble[..scramble.len().min(20)];
    match plugin {
        "mysql_native_password" => Ok(native_password(pw.as_bytes(), scramble).to_vec()),
        "caching_sha2_password" => Ok(caching_sha2(pw.as_bytes(), scramble).to_vec()),
        other => Err(MyError::proto(format!(
            "the database user logs in with {other}, which is not supported; use \
             mysql_native_password (MariaDB) or caching_sha2_password (MySQL)"
        ))),
    }
}

/// `SHA1(pw) XOR SHA1(scramble + SHA1(SHA1(pw)))`.
fn native_password(pw: &[u8], scramble: &[u8]) -> [u8; 20] {
    let h1 = sha1(pw);
    let h2 = sha1(&h1);
    let mut m = scramble.to_vec();
    m.extend_from_slice(&h2);
    let h3 = sha1(&m);
    std::array::from_fn(|i| h1[i] ^ h3[i])
}

/// `SHA256(pw) XOR SHA256(SHA256(SHA256(pw)) + scramble)`.
fn caching_sha2(pw: &[u8], scramble: &[u8]) -> [u8; 32] {
    let h1: [u8; 32] = Sha256::digest(pw).into();
    let h2: [u8; 32] = Sha256::digest(h1).into();
    let mut m = Sha256::new();
    m.update(h2);
    m.update(scramble);
    let h3: [u8; 32] = m.finalize().into();
    std::array::from_fn(|i| h1[i] ^ h3[i])
}

/// SHA-1 (FIPS 180-4), only for the `mysql_native_password` login exchange.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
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
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

fn parse_err(p: &[u8]) -> MyError {
    let errno = u16_at(p, 1).unwrap_or(0);
    let mut msg = p.get(3..).unwrap_or_default();
    if msg.first() == Some(&b'#') {
        msg = msg.get(6..).unwrap_or_default();
    }
    MyError {
        errno,
        message: String::from_utf8_lossy(msg).into_owned(),
    }
}

fn parse_column_type(def: &[u8]) -> Result<ColType, MyError> {
    let mut at = 0;
    for _ in 0..6 {
        let len = usize::try_from(read_lenenc_int(def, &mut at)?)
            .map_err(|_| MyError::proto("bad column definition"))?;
        at += len;
    }
    read_lenenc_int(def, &mut at)?; // length of fixed fields
    // charset (2) + column length (4), then type (1) and flags (2).
    let ty = *def
        .get(at + 6)
        .ok_or_else(|| MyError::proto("bad column definition"))?;
    let flags = u16_at(def, at + 7)?;
    Ok(ColType {
        ty,
        unsigned: flags & 0x20 != 0,
    })
}

fn parse_text_row(p: &[u8], n: usize) -> Result<MyRow, MyError> {
    let mut at = 0;
    let mut row = Vec::with_capacity(n);
    for _ in 0..n {
        if p.get(at) == Some(&0xFB) {
            at += 1;
            row.push(None);
        } else {
            row.push(Some(read_lenenc_str(p, &mut at)?));
        }
    }
    Ok(row)
}

fn parse_binary_row(p: &[u8], types: &[ColType]) -> Result<MyRow, MyError> {
    let bad = || MyError::proto("bad row from the database server");
    if p.first() != Some(&0x00) {
        return Err(bad());
    }
    let bitmap_len = (types.len() + 7 + 2) / 8;
    let bitmap = p.get(1..1 + bitmap_len).ok_or_else(bad)?;
    let mut at = 1 + bitmap_len;
    let mut row = Vec::with_capacity(types.len());
    for (i, col) in types.iter().enumerate() {
        let bit = i + 2;
        if bitmap[bit / 8] & (1 << (bit % 8)) != 0 {
            row.push(None);
            continue;
        }
        let mut take = |n: usize| -> Result<&[u8], MyError> {
            let s = p.get(at..at + n).ok_or_else(bad)?;
            at += n;
            Ok(s)
        };
        let text = match col.ty {
            1 => {
                let b = take(1)?[0];
                if col.unsigned { b.to_string() } else { (b as i8).to_string() }
            }
            2 | 13 => {
                let v = u16::from_le_bytes(take(2)?.try_into().map_err(|_| bad())?);
                if col.unsigned { v.to_string() } else { (v as i16).to_string() }
            }
            3 | 9 => {
                let v = u32::from_le_bytes(take(4)?.try_into().map_err(|_| bad())?);
                if col.unsigned { v.to_string() } else { (v as i32).to_string() }
            }
            8 => {
                let v = u64::from_le_bytes(take(8)?.try_into().map_err(|_| bad())?);
                if col.unsigned { v.to_string() } else { (v as i64).to_string() }
            }
            4 => {
                let v = f32::from_le_bytes(take(4)?.try_into().map_err(|_| bad())?);
                format!("{v:?}")
            }
            5 => {
                let v = f64::from_le_bytes(take(8)?.try_into().map_err(|_| bad())?);
                format!("{v:?}")
            }
            0 | 15 | 16 | 245..=254 => read_lenenc_str(p, &mut at)?,
            other => {
                return Err(MyError::proto(format!(
                    "column type {other} is not supported by the built-in client"
                )));
            }
        };
        row.push(Some(text));
    }
    Ok(row)
}

fn u16_at(p: &[u8], at: usize) -> Result<u16, MyError> {
    p.get(at..at + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or_else(|| MyError::proto("short packet from the database server"))
}

fn read_lenenc_int(p: &[u8], at: &mut usize) -> Result<u64, MyError> {
    let bad = || MyError::proto("short packet from the database server");
    let first = *p.get(*at).ok_or_else(bad)?;
    *at += 1;
    let n = match first {
        0..=0xFA => return Ok(u64::from(first)),
        0xFC => 2,
        0xFD => 3,
        0xFE => 8,
        _ => return Err(MyError::proto("bad length in database reply")),
    };
    let b = p.get(*at..*at + n).ok_or_else(bad)?;
    *at += n;
    let mut v = 0u64;
    for (i, x) in b.iter().enumerate() {
        v |= u64::from(*x) << (8 * i);
    }
    Ok(v)
}

fn read_lenenc_str(p: &[u8], at: &mut usize) -> Result<String, MyError> {
    let len = usize::try_from(read_lenenc_int(p, at)?)
        .map_err(|_| MyError::proto("bad length in database reply"))?;
    let s = p
        .get(*at..*at + len)
        .ok_or_else(|| MyError::proto("short packet from the database server"))?;
    *at += len;
    String::from_utf8(s.to_vec()).map_err(|_| MyError::proto("the database sent text that is not UTF-8"))
}

fn put_lenenc_int(buf: &mut Vec<u8>, v: u64) {
    match v {
        0..=0xFA => buf.push(v as u8),
        0xFB..=0xFFFF => {
            buf.push(0xFC);
            buf.extend_from_slice(&(v as u16).to_le_bytes());
        }
        0x1_0000..=0xFF_FFFF => {
            buf.push(0xFD);
            buf.extend_from_slice(&(v as u32).to_le_bytes()[..3]);
        }
        _ => {
            buf.push(0xFE);
            buf.extend_from_slice(&v.to_le_bytes());
        }
    }
}

fn put_cstr(buf: &mut Vec<u8>, s: &str) -> Result<(), MyError> {
    if s.as_bytes().contains(&0) {
        return Err(MyError::proto("NUL byte in a database string"));
    }
    buf.extend_from_slice(s.as_bytes());
    buf.push(0);
    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn only_this_machine_counts_as_a_local_database() {
        for host in ["localhost", "LOCALHOST", "127.0.0.1", "::1", "[::1]"] {
            assert!(is_local_db_host(host), "{host}");
        }
        for host in [
            "db.example.com",
            "203.0.113.10",
            "10.0.0.5",
            "[2001:db8::1]",
        ] {
            assert!(!is_local_db_host(host), "{host}");
        }
    }

    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    #[test]
    fn sha1_matches_the_standard_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(&sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            hex(&sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            hex(&sha1(&[b'a'; 1_000_000])),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
    }

    #[test]
    fn native_password_matches_the_server_check() {
        // The server stores SHA1(SHA1(pw)) and checks SHA1(reply XOR SHA1(scramble + stored)).
        let scramble = b"0123456789abcdefghij";
        let reply = native_password(b"secret", scramble);
        let stored = sha1(&sha1(b"secret"));
        let mut m = scramble.to_vec();
        m.extend_from_slice(&stored);
        let mask = sha1(&m);
        let recovered: Vec<u8> = reply.iter().zip(mask).map(|(a, b)| a ^ b).collect();
        assert_eq!(sha1(&recovered), stored);
        assert!(auth_response("mysql_native_password", None, scramble).unwrap().is_empty());
        assert!(auth_response("dialog", Some("x"), scramble).is_err());
    }

    #[test]
    fn lengths_round_trip() {
        for v in [0u64, 250, 251, 65_535, 65_536, 16_777_215, 16_777_216, u64::MAX] {
            let mut b = Vec::new();
            put_lenenc_int(&mut b, v);
            let mut at = 0;
            assert_eq!(read_lenenc_int(&b, &mut at).unwrap(), v);
            assert_eq!(at, b.len());
        }
    }

    #[test]
    fn ssl_modes() {
        assert_eq!(SslMode::parse(None).unwrap(), SslMode::Preferred);
        assert_eq!(SslMode::parse(Some("REQUIRED")).unwrap(), SslMode::Required);
        assert_eq!(SslMode::parse(Some("verify-identity")).unwrap(), SslMode::VerifyIdentity);
        assert_eq!(SslMode::parse(Some("disable")).unwrap(), SslMode::Disabled);
        assert!(SslMode::parse(Some("verify_ca")).is_err());
    }

    #[test]
    fn binary_rows_decode_to_text() {
        let types = [
            ColType { ty: 8, unsigned: false },
            ColType { ty: 5, unsigned: false },
            ColType { ty: 253, unsigned: false },
            ColType { ty: 8, unsigned: false },
        ];
        let mut p = vec![0x00, 0b0010_0000]; // column 3 (bit 5) is NULL
        p.extend_from_slice(&(-7i64).to_le_bytes());
        p.extend_from_slice(&1e16f64.to_le_bytes());
        p.push(3);
        p.extend_from_slice("Zoë".as_bytes()[..3].as_ref());
        let row = parse_binary_row(&p, &types);
        // "Zoë" is 4 bytes; a 3-byte length cuts a character in half.
        assert!(row.is_err());
        let mut p = vec![0x00, 0b0010_0000];
        p.extend_from_slice(&(-7i64).to_le_bytes());
        p.extend_from_slice(&1e16f64.to_le_bytes());
        p.push(4);
        p.extend_from_slice("Zoë".as_bytes());
        let row = parse_binary_row(&p, &types).unwrap();
        assert_eq!(
            row,
            [Some("-7".to_owned()), Some("1e16".to_owned()), Some("Zoë".to_owned()), None]
        );
        assert_eq!("1e16".parse::<f64>().unwrap(), 1e16);
    }
}
