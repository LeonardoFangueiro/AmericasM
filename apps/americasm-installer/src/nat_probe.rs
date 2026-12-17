//! `L1` Honest Cone vs Symmetric NAT Classifier & `AM-XXXX-XXXX` Room Codec
//! (`apps/americasm-installer/src/nat_probe.rs`).
//!
//! - Minimal RFC 5389 STUN Binding Request / Response binary codec (`XOR-MAPPED-ADDRESS` +
//!   `MAPPED-ADDRESS` fallback, IPv4 & IPv6, strict magic-cookie and 96-bit transaction-ID verification).
//! - Dual-endpoint NAT mapping classifier (`Open | Cone | Symmetric | Unknown`) from a single
//!   bound UDP socket with honest, plain-English guidance for Symmetric NAT / hotspot users
//!   (recommending a Cone/Open-NAT friend host the co-op room, capped at 16 players).
//! - Unambiguous Crockford-Base32 `AM-XXXX-XXXX` room code encoder/decoder with an 8-bit BLAKE3
//!   checksum catching typos and transpositions instantly offline.

#![forbid(unsafe_code)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// RFC 5389 STUN Binding Request message type (`0x0001`).
pub const STUN_BINDING_REQUEST: u16 = 0x0001;
/// RFC 5389 STUN Binding Success Response message type (`0x0101`).
pub const STUN_BINDING_RESPONSE: u16 = 0x0101;
/// RFC 5389 fixed magic cookie (`0x2112A442`).
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
/// RFC 5389 attribute type `MAPPED-ADDRESS` (`0x0001`).
pub const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
/// RFC 5389 attribute type `XOR-MAPPED-ADDRESS` (`0x0020`).
pub const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Maximum player cap for P2P / friend-hosted co-op rooms (`L1`).
pub const MAX_COOP_ROOM_PLAYERS: u16 = 16;

/// Errors returned while decoding an RFC 5389 STUN response.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StunError {
    TruncatedHeader,
    UnexpectedMessageType(u16),
    BadMagicCookie(u32),
    TransactionIdMismatch,
    TruncatedBody,
    InvalidAttribute,
    MissingMappedAddress,
}

/// Encodes a minimal 20-byte RFC 5389 STUN Binding Request with caller-supplied 96-bit `tx_id`.
pub fn encode_stun_binding_request(tx_id: [u8; 12]) -> [u8; 20] {
    let mut pkt = [0u8; 20];
    pkt[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    // Message length = 0 (no attributes).
    pkt[2..4].copy_from_slice(&0u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt[8..20].copy_from_slice(&tx_id);
    pkt
}

/// Encodes a valid RFC 5389 STUN Binding Success Response containing `XOR-MAPPED-ADDRESS`.
pub fn encode_stun_binding_response(tx_id: [u8; 12], mapped: SocketAddr) -> Vec<u8> {
    let xport = mapped.port() ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
    let mut attr_val = Vec::with_capacity(20);
    attr_val.push(0); // reserved
    match mapped.ip() {
        IpAddr::V4(v4) => {
            attr_val.push(0x01); // IPv4 family
            attr_val.extend_from_slice(&xport.to_be_bytes());
            let xaddr = u32::from_be_bytes(v4.octets()) ^ STUN_MAGIC_COOKIE;
            attr_val.extend_from_slice(&xaddr.to_be_bytes());
        }
        IpAddr::V6(v6) => {
            attr_val.push(0x02); // IPv6 family
            attr_val.extend_from_slice(&xport.to_be_bytes());
            let mut mask = [0u8; 16];
            mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask[4..16].copy_from_slice(&tx_id);
            let octets = v6.octets();
            for i in 0..16 {
                attr_val.push(octets[i] ^ mask[i]);
            }
        }
    }

    let attr_len = attr_val.len() as u16;
    let msg_len = 4u16 + attr_len;
    let mut pkt = Vec::with_capacity(20 + msg_len as usize);
    pkt.extend_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
    pkt.extend_from_slice(&msg_len.to_be_bytes());
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(&tx_id);
    pkt.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    pkt.extend_from_slice(&attr_len.to_be_bytes());
    pkt.extend_from_slice(&attr_val);
    pkt
}

/// Decodes an RFC 5389 STUN Binding Success Response, verifying magic cookie and 96-bit `tx_id`,
/// preferring `XOR-MAPPED-ADDRESS` (`0x0020`) with fallback to `MAPPED-ADDRESS` (`0x0001`).
pub fn decode_stun_binding_response(
    packet: &[u8],
    expected_tx_id: &[u8; 12],
) -> Result<SocketAddr, StunError> {
    if packet.len() < 20 {
        return Err(StunError::TruncatedHeader);
    }
    let msg_type = u16::from_be_bytes([packet[0], packet[1]]);
    if msg_type != STUN_BINDING_RESPONSE {
        return Err(StunError::UnexpectedMessageType(msg_type));
    }
    let msg_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
    let cookie = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    if cookie != STUN_MAGIC_COOKIE {
        return Err(StunError::BadMagicCookie(cookie));
    }
    if &packet[8..20] != expected_tx_id {
        return Err(StunError::TransactionIdMismatch);
    }
    let end = 20usize
        .checked_add(msg_len)
        .filter(|&e| e <= packet.len())
        .ok_or(StunError::TruncatedBody)?;

    let mut pos = 20usize;
    let mut fallback_mapped: Option<SocketAddr> = None;

    while pos + 4 <= end {
        let attr_type = u16::from_be_bytes([packet[pos], packet[pos + 1]]);
        let attr_len = u16::from_be_bytes([packet[pos + 2], packet[pos + 3]]) as usize;
        pos += 4;
        let val_end = pos
            .checked_add(attr_len)
            .filter(|&e| e <= end)
            .ok_or(StunError::InvalidAttribute)?;
        let val = &packet[pos..val_end];

        if attr_type == STUN_ATTR_XOR_MAPPED_ADDRESS {
            if let Some(addr) = parse_mapped_addr_attr(val, true, expected_tx_id) {
                return Ok(addr);
            }
        } else if attr_type == STUN_ATTR_MAPPED_ADDRESS
            && fallback_mapped.is_none()
        {
            fallback_mapped = parse_mapped_addr_attr(val, false, expected_tx_id);
        }

        // RFC 5389 §15: attributes are padded to 4-byte boundaries.
        let padded = (attr_len + 3) & !3;
        pos = pos.saturating_add(padded);
    }

    fallback_mapped.ok_or(StunError::MissingMappedAddress)
}

fn parse_mapped_addr_attr(
    val: &[u8],
    xor: bool,
    tx_id: &[u8; 12],
) -> Option<SocketAddr> {
    if val.len() < 4 {
        return None;
    }
    let family = val[1];
    let raw_port = u16::from_be_bytes([val[2], val[3]]);
    let port = if xor {
        raw_port ^ ((STUN_MAGIC_COOKIE >> 16) as u16)
    } else {
        raw_port
    };
    match family {
        0x01 if val.len() >= 8 => {
            let raw_ip = u32::from_be_bytes([val[4], val[5], val[6], val[7]]);
            let ip = if xor {
                raw_ip ^ STUN_MAGIC_COOKIE
            } else {
                raw_ip
            };
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port))
        }
        0x02 if val.len() >= 20 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&val[4..20]);
            if xor {
                let mut mask = [0u8; 16];
                mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
                mask[4..16].copy_from_slice(tx_id);
                for i in 0..16 {
                    octets[i] ^= mask[i];
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(octets)), port))
        }
        _ => None,
    }
}

/// Honest NAT mapping classification produced by dual-endpoint STUN probing.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum NatKind {
    /// No address/port translation detected (public directly reachable IP:port).
    Open,
    /// Endpoint-independent mapping (same public IP:port across two distinct STUN endpoints);
    /// UDP hole-punching works reliably.
    Cone,
    /// Endpoint-dependent mapping (port or IP changes per remote destination — typical of mobile
    /// hotspots / CGNAT / strict enterprise firewalls). Direct P2P hosting is unreliable.
    Symmetric,
    /// Dual-endpoint probe was blocked or timed out before both replies arrived.
    Unknown,
}

/// Full NAT probe result including honest user-facing guidance and co-op hosting cap.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NatClassification {
    pub kind: NatKind,
    pub mapped_primary: Option<SocketAddr>,
    pub mapped_secondary: Option<SocketAddr>,
    pub can_host_recommended: bool,
    pub max_coop_players: u16,
    pub guidance: &'static str,
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            let cgnat = o[0] == 100 && (o[1] & 0b1100_0000) == 64;
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || cgnat)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            let ula = (s[0] & 0xfe00) == 0xfc00;
            let link_local = (s[0] & 0xffc0) == 0xfe80;
            !(v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() || ula || link_local)
        }
    }
}

/// Classifies NAT mapping behavior from a single local UDP socket's two STUN mapped addresses.
pub fn classify_nat_mapping(
    local_addr: SocketAddr,
    mapped_a: Option<SocketAddr>,
    mapped_b: Option<SocketAddr>,
) -> NatClassification {
    match (mapped_a, mapped_b) {
        (Some(a), Some(b)) if a == b => {
            let open = a == local_addr && is_public_ip(a.ip());
            if open {
                NatClassification {
                    kind: NatKind::Open,
                    mapped_primary: Some(a),
                    mapped_secondary: Some(b),
                    can_host_recommended: true,
                    max_coop_players: MAX_COOP_ROOM_PLAYERS,
                    guidance: "Open NAT detected. You can host a direct co-op room for up to 16 players.",
                }
            } else {
                NatClassification {
                    kind: NatKind::Cone,
                    mapped_primary: Some(a),
                    mapped_secondary: Some(b),
                    can_host_recommended: true,
                    max_coop_players: MAX_COOP_ROOM_PLAYERS,
                    guidance: "Your network allows direct connections, so you can host a co-op room for up to 16 players.",
                }
            }
        }
        (Some(a), Some(b)) => NatClassification {
            kind: NatKind::Symmetric,
            mapped_primary: Some(a),
            mapped_secondary: Some(b),
            can_host_recommended: false,
            max_coop_players: MAX_COOP_ROOM_PLAYERS,
            guidance: "Symmetric NAT or mobile hotspot detected. You can join rooms, but let a friend with Cone or Open NAT host the 16-player co-op room.",
        },
        (a, b) => NatClassification {
            kind: NatKind::Unknown,
            mapped_primary: a,
            mapped_secondary: b,
            can_host_recommended: false,
            max_coop_players: MAX_COOP_ROOM_PLAYERS,
            guidance: "Could not complete dual-endpoint NAT check (UDP may be blocked). Try joining a friend's room or allow UDP in your firewall.",
        },
    }
}

/// Resolves the local interface egress IP the OS routes toward `target` via an ephemeral UDP
/// socket connect (no packets sent), avoiding `0.0.0.0` / `::` wildcard comparison bugs.
fn resolve_local_egress_ip(target: SocketAddr) -> Option<IpAddr> {
    let bind_addr = if target.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let probe = UdpSocket::bind(bind_addr).ok()?;
    probe.connect(target).ok()?;
    probe.local_addr().ok().map(|a| a.ip())
}

fn random_stun_tx_id() -> [u8; 12] {
    let r0 = americasm_proto::generate_random_8().unwrap_or([0xA5; 8]);
    let r1 = americasm_proto::generate_random_8().unwrap_or([0x5A; 8]);
    let mut tx = [0u8; 12];
    tx[..8].copy_from_slice(&r0);
    tx[8..12].copy_from_slice(&r1[..4]);
    tx
}

/// Probes two distinct STUN endpoints (`stun_a`, `stun_b`) from ONE bound UDP socket to classify
/// Open / Cone / Symmetric / Unknown NAT behavior cleanly within `timeout`.
pub fn probe_nat_dual_endpoint(
    stun_a: SocketAddr,
    stun_b: SocketAddr,
    timeout: Duration,
) -> NatClassification {
    let bind_addr = if stun_a.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let Ok(sock) = UdpSocket::bind(bind_addr) else {
        return classify_nat_mapping(SocketAddr::from(([0, 0, 0, 0], 0)), None, None);
    };
    let bound_addr = sock
        .local_addr()
        .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
    let egress_ip = resolve_local_egress_ip(stun_a).unwrap_or(bound_addr.ip());
    let local_addr = SocketAddr::new(egress_ip, bound_addr.port());
    let bounded = timeout.clamp(Duration::from_millis(50), Duration::from_secs(5));
    let _ = sock.set_read_timeout(Some(bounded));
    let _ = sock.set_write_timeout(Some(bounded));

    let tx_a = random_stun_tx_id();
    let tx_b = random_stun_tx_id();

    let req_a = encode_stun_binding_request(tx_a);
    let req_b = encode_stun_binding_request(tx_b);
    let _ = sock.send_to(&req_a, stun_a);
    let _ = sock.send_to(&req_b, stun_b);

    let mut mapped_a = None;
    let mut mapped_b = None;
    let deadline = Instant::now() + bounded;
    let mut buf = [0u8; 512];

    while (mapped_a.is_none() || mapped_b.is_none()) && Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() || sock.set_read_timeout(Some(rem)).is_err() {
            break;
        }
        match sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                if src == stun_a
                    && mapped_a.is_none()
                    && let Ok(addr) = decode_stun_binding_response(&buf[..n], &tx_a)
                {
                    mapped_a = Some(addr);
                } else if src == stun_b
                    && mapped_b.is_none()
                    && let Ok(addr) = decode_stun_binding_response(&buf[..n], &tx_b)
                {
                    mapped_b = Some(addr);
                }
            }
            // Windows UDP sockets return WSAECONNRESET (10054) on ICMP Port Unreachable from one
            // unreachable STUN endpoint; continue listening for the second STUN endpoint's reply.
            Err(e)
                if e.kind() == std::io::ErrorKind::ConnectionReset
                    || e.kind() == std::io::ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(_) => break,
        }
    }

    classify_nat_mapping(local_addr, mapped_a, mapped_b)
}

// =============================================================================
// Unambiguous Crockford-Base32 `AM-XXXX-XXXX` Room Codec with 8-Bit Checksum
// =============================================================================

/// Unambiguous 32-character Crockford-Base32 alphabet (omits `I`, `L`, `O`, `U`).
pub const CROCKFORD_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Errors produced when decoding an `AM-XXXX-XXXX` co-op room code.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RoomCodeError {
    MissingPrefix,
    InvalidLength(usize),
    InvalidCharacter(char),
    ChecksumMismatch,
    ZeroRoomId,
}

#[inline]
fn room_code_checksum(room_id: u32) -> u8 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"americasm-room-v1:");
    hasher.update(&room_id.to_be_bytes());
    hasher.finalize().as_bytes()[0]
}

fn crockford_decode_char(ch: char) -> Option<u8> {
    let norm = match ch.to_ascii_uppercase() {
        'O' => '0',
        'I' | 'L' => '1',
        c => c,
    };
    CROCKFORD_ALPHABET
        .iter()
        .position(|&b| b as char == norm)
        .map(|idx| idx as u8)
}

/// Encodes a non-zero 32-bit co-op room ID into an unambiguous Crockford-Base32 `AM-XXXX-XXXX`
/// code carrying an 8-bit BLAKE3 integrity checksum (40 bits = 8 × 5-bit symbols).
pub fn encode_room_code(room_id: u32) -> Result<String, RoomCodeError> {
    if room_id == 0 {
        return Err(RoomCodeError::ZeroRoomId);
    }
    let chk = room_code_checksum(room_id);
    let packed: u64 = (u64::from(room_id) << 8) | u64::from(chk);
    let mut syms = [b'0'; 8];
    for (i, slot) in syms.iter_mut().enumerate() {
        let shift = (7 - i) * 5;
        let idx = ((packed >> shift) & 0x1F) as usize;
        *slot = CROCKFORD_ALPHABET[idx];
    }
    Ok(format!(
        "AM-{}-{}",
        std::str::from_utf8(&syms[0..4]).unwrap_or("0000"),
        std::str::from_utf8(&syms[4..8]).unwrap_or("0000")
    ))
}

/// Decodes and checksum-verifies an `AM-XXXX-XXXX` room code (tolerating lowercase, spaces,
/// optional hyphens, and Crockford confusables `O->0`, `I/L->1`).
pub fn decode_room_code(raw: &str) -> Result<u32, RoomCodeError> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_ascii_whitespace() && *c != '-')
        .collect();
    let upper = cleaned.to_ascii_uppercase();
    let body = upper
        .strip_prefix("AM")
        .ok_or(RoomCodeError::MissingPrefix)?;
    if body.len() != 8 {
        return Err(RoomCodeError::InvalidLength(body.len()));
    }
    let mut packed = 0u64;
    for ch in body.chars() {
        let val = crockford_decode_char(ch).ok_or(RoomCodeError::InvalidCharacter(ch))?;
        packed = (packed << 5) | u64::from(val);
    }
    let room_id = (packed >> 8) as u32;
    let chk = (packed & 0xFF) as u8;
    if room_id == 0 {
        return Err(RoomCodeError::ZeroRoomId);
    }
    if chk != room_code_checksum(room_id) {
        return Err(RoomCodeError::ChecksumMismatch);
    }
    Ok(room_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    #[test]
    fn rfc5389_stun_ipv4_and_ipv6_roundtrip_and_rejects_mismatched_tx_id() {
        let tx = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let req = encode_stun_binding_request(tx);
        assert_eq!(req.len(), 20);
        assert_eq!(&req[4..8], &STUN_MAGIC_COOKIE.to_be_bytes());
        assert_eq!(&req[8..20], &tx);

        let v4_addr: SocketAddr = "203.0.113.42:54321".parse().unwrap();
        let resp_v4 = encode_stun_binding_response(tx, v4_addr);
        assert_eq!(decode_stun_binding_response(&resp_v4, &tx), Ok(v4_addr));

        let v6_addr: SocketAddr = "[2001:db8::cafe:1234]:61234".parse().unwrap();
        let resp_v6 = encode_stun_binding_response(tx, v6_addr);
        assert_eq!(decode_stun_binding_response(&resp_v6, &tx), Ok(v6_addr));

        let wrong_tx = [9u8; 12];
        assert_eq!(
            decode_stun_binding_response(&resp_v4, &wrong_tx),
            Err(StunError::TransactionIdMismatch)
        );
        assert_eq!(
            decode_stun_binding_response(&[0u8; 8], &tx),
            Err(StunError::TruncatedHeader)
        );
    }

    #[test]
    fn dual_endpoint_nat_classifier_distinguishes_open_cone_symmetric_and_unknown() {
        let pub_local: SocketAddr = "198.51.100.7:40000".parse().unwrap();
        let priv_local: SocketAddr = "192.168.1.50:40000".parse().unwrap();
        let pub_a: SocketAddr = "203.0.113.9:41111".parse().unwrap();
        let pub_b: SocketAddr = "203.0.113.9:52222".parse().unwrap();

        let open = classify_nat_mapping(pub_local, Some(pub_local), Some(pub_local));
        assert_eq!(open.kind, NatKind::Open);
        assert!(open.can_host_recommended);
        assert_eq!(open.max_coop_players, 16);

        let cone = classify_nat_mapping(priv_local, Some(pub_a), Some(pub_a));
        assert_eq!(cone.kind, NatKind::Cone);
        assert!(cone.can_host_recommended);
        assert_eq!(cone.max_coop_players, 16);

        let sym = classify_nat_mapping(priv_local, Some(pub_a), Some(pub_b));
        assert_eq!(sym.kind, NatKind::Symmetric);
        assert!(!sym.can_host_recommended);
        assert_eq!(sym.max_coop_players, 16);
        assert!(
            sym.guidance.contains("Cone") && sym.guidance.contains("16"),
            "Symmetric NAT guidance must honestly steer user to a Cone-NAT friend host (16p cap)"
        );

        let unk = classify_nat_mapping(priv_local, Some(pub_a), None);
        assert_eq!(unk.kind, NatKind::Unknown);
        assert!(!unk.can_host_recommended);
    }

    #[test]
    fn loopback_dual_stun_probe_detects_cone_vs_symmetric() {
        fn spawn_mock_stun(
            reported_addr: SocketAddr,
        ) -> (SocketAddr, Arc<AtomicBool>, thread::JoinHandle<()>) {
            let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
            sock.set_nonblocking(true).unwrap();
            let addr = sock.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = stop.clone();
            let h = thread::spawn(move || {
                let mut buf = [0u8; 256];
                while !stop_bg.load(Ordering::Relaxed) {
                    if let Ok((n, src)) = sock.recv_from(&mut buf)
                        && n >= 20
                        && u16::from_be_bytes([buf[0], buf[1]]) == STUN_BINDING_REQUEST
                    {
                        let mut tx = [0u8; 12];
                        tx.copy_from_slice(&buf[8..20]);
                        let resp = encode_stun_binding_response(tx, reported_addr);
                        let _ = sock.send_to(&resp, src);
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            });
            (addr, stop, h)
        }

        // Cone simulation: both STUN servers observe the exact same external IP:port.
        let same_ext: SocketAddr = "203.0.113.50:45000".parse().unwrap();
        let (a_addr, stop_a, ha) = spawn_mock_stun(same_ext);
        let (b_addr, stop_b, hb) = spawn_mock_stun(same_ext);
        let cone_res = probe_nat_dual_endpoint(a_addr, b_addr, Duration::from_millis(400));
        assert_eq!(cone_res.kind, NatKind::Cone);
        assert!(cone_res.can_host_recommended);
        stop_a.store(true, Ordering::Relaxed);
        stop_b.store(true, Ordering::Relaxed);
        let _ = ha.join();
        let _ = hb.join();

        // Symmetric simulation: STUN B observes a different mapped port than STUN A.
        let ext_1: SocketAddr = "203.0.113.50:45001".parse().unwrap();
        let ext_2: SocketAddr = "203.0.113.50:59999".parse().unwrap();
        let (c_addr, stop_c, hc) = spawn_mock_stun(ext_1);
        let (d_addr, stop_d, hd) = spawn_mock_stun(ext_2);
        let sym_res = probe_nat_dual_endpoint(c_addr, d_addr, Duration::from_millis(400));
        assert_eq!(sym_res.kind, NatKind::Symmetric);
        assert!(!sym_res.can_host_recommended);
        stop_c.store(true, Ordering::Relaxed);
        stop_d.store(true, Ordering::Relaxed);
        let _ = hc.join();
        let _ = hd.join();
    }

    #[test]
    fn crockford_room_code_roundtrips_normalizes_confusables_and_catches_typos() {
        for id in [1u32, 42, 0x00AB_CDEF, 0xDEAD_BEEF, u32::MAX] {
            let code = encode_room_code(id).expect("encode valid room_id");
            assert_eq!(code.len(), 12, "AM-XXXX-XXXX is 12 chars: {code}");
            assert!(code.starts_with("AM-"));
            assert_eq!(code.as_bytes()[7], b'-');
            assert!(
                !code.contains(['I', 'L', 'O', 'U']),
                "encoded Crockford code must never emit ambiguous I/L/O/U: {code}"
            );
            assert_eq!(decode_room_code(&code), Ok(id));
            // Lowercase + whitespace + missing hyphens still decode cleanly.
            assert_eq!(
                decode_room_code(&format!("  {}  ", code.to_ascii_lowercase().replace('-', " "))),
                Ok(id)
            );
        }

        // Crockford confusable normalization (`O -> 0`, `I/L -> 1`).
        let sample = encode_room_code(0x1020_3040).unwrap();
        let confused = sample.replace('0', "o").replace('1', "l");
        assert_eq!(decode_room_code(&confused), Ok(0x1020_3040));

        // Single-character typo flips checksum and is rejected immediately.
        let mut chars: Vec<char> = sample.chars().collect();
        chars[3] = if chars[3] == 'A' { 'B' } else { 'A' };
        let typo: String = chars.into_iter().collect();
        assert_eq!(decode_room_code(&typo), Err(RoomCodeError::ChecksumMismatch));

        assert_eq!(encode_room_code(0), Err(RoomCodeError::ZeroRoomId));
        assert_eq!(decode_room_code("XX-1234-5678"), Err(RoomCodeError::MissingPrefix));
        assert_eq!(decode_room_code("AM-1234-567U"), Err(RoomCodeError::InvalidCharacter('U')));
    }
}
