//! Script events larger than one network event.
//!
//! A `NetEvent` carries at most [`americasm_proto::MAX_EVENT_PAYLOAD_LEN`] bytes, but script
//! events may carry up to [`crate::MAX_EVENT_PAYLOAD_BYTES`] of arguments. The sender splits a
//! larger event into numbered pieces sent in order as [`EVENT_FRAGMENT`] events, and the receiver
//! puts them back together with a [`Reassembler`] before the scripts see the original event.
//!
//! Piece payload: `[u32 message id][u16 index][u16 count]`, then for index 0 `[u16 name length]
//! [name]`, then the next bytes of the original payload. All integers are little-endian.
//! A receiver that does not know this event ignores the pieces, as it ignored the oversized event
//! before.

use std::time::{Duration, Instant};

use crate::MAX_EVENT_PAYLOAD_BYTES;

/// The system event the pieces travel in.
pub const EVENT_FRAGMENT: &str = "__am:frag";

/// Bytes a piece may take: the network event limit.
pub const MAX_PIECE_LEN: usize = americasm_proto::MAX_EVENT_PAYLOAD_LEN;

/// Fixed header of every piece.
const HEADER_LEN: usize = 8;

/// Most pieces one event may be split into (64 KiB of arguments plus the name).
pub const MAX_PIECES: usize = MAX_EVENT_PAYLOAD_BYTES / (MAX_PIECE_LEN - HEADER_LEN - 2 - 256) + 2;

/// Events a receiver puts together at the same time; a new one past this drops the oldest.
const MAX_OPEN: usize = 4;

/// An event whose pieces stop arriving is dropped after this long.
pub const REASSEMBLY_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether an event of this many payload bytes must be split.
pub const fn needs_split(payload_len: usize) -> bool {
    payload_len > MAX_PIECE_LEN
}

/// Splits one event into piece payloads for [`EVENT_FRAGMENT`]. `None` when the event is too big
/// even for pieces (over [`MAX_EVENT_PAYLOAD_BYTES`]) or its name is over 256 bytes.
pub fn split(message_id: u32, name: &str, payload: &[u8]) -> Option<Vec<Vec<u8>>> {
    if payload.len() > MAX_EVENT_PAYLOAD_BYTES || name.len() > 256 {
        return None;
    }
    let first_room = MAX_PIECE_LEN - HEADER_LEN - 2 - name.len();
    let room = MAX_PIECE_LEN - HEADER_LEN;
    let rest = payload.len().saturating_sub(first_room);
    let count = 1 + rest.div_ceil(room);
    if count > MAX_PIECES {
        return None;
    }
    let count_u16 = u16::try_from(count).ok()?;
    let mut pieces = Vec::with_capacity(count);
    let mut offset = 0usize;
    for index in 0..count {
        let mut piece = Vec::with_capacity(MAX_PIECE_LEN);
        piece.extend_from_slice(&message_id.to_le_bytes());
        piece.extend_from_slice(&u16::try_from(index).ok()?.to_le_bytes());
        piece.extend_from_slice(&count_u16.to_le_bytes());
        let take = if index == 0 {
            piece.extend_from_slice(&u16::try_from(name.len()).ok()?.to_le_bytes());
            piece.extend_from_slice(name.as_bytes());
            first_room
        } else {
            room
        };
        let end = (offset + take).min(payload.len());
        piece.extend_from_slice(&payload[offset..end]);
        offset = end;
        pieces.push(piece);
    }
    Some(pieces)
}

struct Open {
    message_id: u32,
    name: String,
    count: u16,
    next: u16,
    payload: Vec<u8>,
    started: Instant,
}

/// Puts piece events back together, for one sender.
#[derive(Default)]
pub struct Reassembler {
    open: Vec<Open>,
}

impl Reassembler {
    /// Adds one piece. Returns the original event `(name, payload)` once its last piece is in.
    /// Malformed pieces, pieces out of order and events over the size limit are dropped.
    pub fn push(&mut self, piece: &[u8], now: Instant) -> Option<(String, Vec<u8>)> {
        self.open
            .retain(|o| now.saturating_duration_since(o.started) < REASSEMBLY_TIMEOUT);
        if piece.len() < HEADER_LEN || piece.len() > MAX_PIECE_LEN {
            return None;
        }
        let message_id = u32::from_le_bytes([piece[0], piece[1], piece[2], piece[3]]);
        let index = u16::from_le_bytes([piece[4], piece[5]]);
        let count = u16::from_le_bytes([piece[6], piece[7]]);
        if count == 0 || usize::from(count) > MAX_PIECES || index >= count {
            return None;
        }
        let mut body = &piece[HEADER_LEN..];
        if index == 0 {
            self.open.retain(|o| o.message_id != message_id);
            if body.len() < 2 {
                return None;
            }
            let name_len = usize::from(u16::from_le_bytes([body[0], body[1]]));
            if name_len > 256 || body.len() < 2 + name_len {
                return None;
            }
            let name = std::str::from_utf8(&body[2..2 + name_len]).ok()?.to_owned();
            body = &body[2 + name_len..];
            if self.open.len() >= MAX_OPEN {
                self.open.remove(0);
            }
            self.open.push(Open {
                message_id,
                name,
                count,
                next: 0,
                payload: Vec::new(),
                started: now,
            });
        }
        let pos = self.open.iter().position(|o| o.message_id == message_id)?;
        let open = &mut self.open[pos];
        if open.next != index || open.count != count {
            self.open.remove(pos);
            return None;
        }
        if open.payload.len() + body.len() > MAX_EVENT_PAYLOAD_BYTES {
            self.open.remove(pos);
            return None;
        }
        open.payload.extend_from_slice(body);
        open.next += 1;
        if open.next < open.count {
            return None;
        }
        let done = self.open.remove(pos);
        Some((done.name, done.payload))
    }

    /// Events still waiting for pieces.
    pub fn open_count(&self) -> usize {
        self.open.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn small_events_are_not_split_and_large_ones_round_trip() {
        assert!(!needs_split(MAX_PIECE_LEN));
        assert!(needs_split(MAX_PIECE_LEN + 1));
        for len in [MAX_PIECE_LEN + 1, 5_000, MAX_EVENT_PAYLOAD_BYTES] {
            let data = payload(len);
            let pieces = split(7, "inventory:sync", &data).expect("split");
            assert!(pieces.iter().all(|p| p.len() <= MAX_PIECE_LEN));
            let mut r = Reassembler::default();
            let now = Instant::now();
            let mut out = None;
            for (i, p) in pieces.iter().enumerate() {
                out = r.push(p, now);
                assert_eq!(out.is_some(), i + 1 == pieces.len());
            }
            let (name, back) = out.expect("whole event");
            assert_eq!(name, "inventory:sync");
            assert_eq!(back, data);
            assert_eq!(r.open_count(), 0);
        }
        assert!(split(1, "x", &payload(MAX_EVENT_PAYLOAD_BYTES + 1)).is_none());
    }

    #[test]
    fn missing_reordered_or_stale_pieces_drop_the_event() {
        let data = payload(3_000);
        let pieces = split(9, "ev", &data).expect("split");
        assert!(pieces.len() >= 3);
        let now = Instant::now();

        let mut r = Reassembler::default();
        r.push(&pieces[0], now);
        assert!(r.push(&pieces[2], now).is_none(), "a skipped piece");
        assert_eq!(r.open_count(), 0);

        let mut r = Reassembler::default();
        assert!(r.push(&pieces[1], now).is_none(), "no first piece");
        assert_eq!(r.open_count(), 0);

        let mut r = Reassembler::default();
        r.push(&pieces[0], now);
        let late = now + REASSEMBLY_TIMEOUT + Duration::from_secs(1);
        assert!(r.push(&pieces[1], late).is_none(), "timed out");
        assert_eq!(r.open_count(), 0);

        let mut r = Reassembler::default();
        assert!(r.push(&[1, 2, 3], now).is_none(), "too short");
        let mut bad = pieces[0].clone();
        bad[6] = 0;
        bad[7] = 0;
        assert!(r.push(&bad, now).is_none(), "zero count");
    }

    #[test]
    fn interleaved_events_from_one_sender_both_arrive() {
        let a = payload(2_000);
        let b = payload(1_500);
        let pa = split(1, "a", &a).expect("a");
        let pb = split(2, "b", &b).expect("b");
        let now = Instant::now();
        let mut r = Reassembler::default();
        let mut got = Vec::new();
        for i in 0..pa.len().max(pb.len()) {
            if let Some(p) = pa.get(i) {
                got.extend(r.push(p, now));
            }
            if let Some(p) = pb.get(i) {
                got.extend(r.push(p, now));
            }
        }
        assert_eq!(got.len(), 2);
        assert!(got.contains(&("a".to_owned(), a)));
        assert!(got.contains(&("b".to_owned(), b)));
    }
}
