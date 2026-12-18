//! Validated RVA Startup Cache (`<data-mp>/sig-cache-<pe-hash>.bin`) for sub-15 ms warm boots.
//!
//! Stores resolved AOB symbol RVAs alongside 16-byte BLAKE3 hashes of the target instruction
//! prologues, keyed by the PE header's `(TimeDateStamp, SizeOfImage)` and the BLAKE3 hash of
//! `americasm-signatures.toml`.
//!
//! Security & correctness invariants:
//! - Every cache file ends with a 32-byte BLAKE3 trailer over the full payload so truncated or
//!   corrupted files are rejected atomically before trusting any entry.
//! - On load, every cached symbol's 16-byte in-memory prologue is re-hashed and compared against
//!   the stored BLAKE3 digest. If even one symbol fails verification (e.g. a silent game hotfix
//!   or runtime hook patch), the entire cache is rejected so the caller falls back to a full AOB
//!   scan.
//! - Disk writes are strictly confined to `<data-mp>` via `sp_isolation::guard_mp_write_path_io`
//!   and use atomic `.tmp` + rename.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use americasm_aob::{PeImageIdentity, SignatureTier};

/// Magic header identifying an AmericasM V3.0 validated RVA cache file.
pub const SIG_CACHE_MAGIC: &[u8; 8] = b"AMSCV300";

/// Current binary cache schema version (v2 stores both `.text` `match_rva` and `resolved_rva`).
pub const SIG_CACHE_VERSION: u32 = 2;

/// Number of prologue bytes hashed with BLAKE3 at each resolved RVA for warm-boot verification.
pub const PROLOGUE_VERIFY_BYTES: usize = 16;

/// Upper bound on cached symbol entries accepted from disk (defense against corrupted length tags).
pub const MAX_CACHED_SYMBOLS: usize = 4096;

/// Composite key binding a cached RVA table to one exact PE build and signature profile.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct SigCacheKey {
    pub time_date_stamp: u32,
    pub size_of_image: u32,
    pub signatures_toml_blake3: [u8; 32],
}

impl SigCacheKey {
    /// Builds a [`SigCacheKey`] from a PE header identity and raw `americasm-signatures.toml` bytes.
    pub fn from_pe_and_toml(pe: PeImageIdentity, signatures_toml_bytes: &[u8]) -> Self {
        Self {
            time_date_stamp: pe.time_date_stamp,
            size_of_image: pe.size_of_image,
            signatures_toml_blake3: *blake3::hash(signatures_toml_bytes).as_bytes(),
        }
    }

    /// Computes a short deterministic 16-hex-character filename token for this PE + signature key.
    pub fn pe_hash_hex(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(SIG_CACHE_MAGIC);
        hasher.update(&self.time_date_stamp.to_le_bytes());
        hasher.update(&self.size_of_image.to_le_bytes());
        hasher.update(&self.signatures_toml_blake3);
        let hex = hasher.finalize().to_hex();
        hex.as_str()[..16].to_owned()
    }

    /// Returns the canonical cache filename `sig-cache-<pe-hash>.bin`.
    pub fn cache_filename(&self) -> String {
        format!("sig-cache-{}.bin", self.pe_hash_hex())
    }

    /// Returns `<data_mp>/sig-cache-<pe-hash>.bin`.
    pub fn cache_path(&self, data_mp: &Path) -> PathBuf {
        data_mp.join(self.cache_filename())
    }
}

/// One cached symbol entry with its immutable `.text` match RVA, final resolved RVA, tier, and
/// expected 16-byte `.text` code BLAKE3 hash at `match_rva`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CachedSymbol {
    pub name: String,
    pub tier: SignatureTier,
    /// Immutable `.text` instruction match-site RVA hashed for warm-boot verification.
    pub match_rva: usize,
    /// Final resolved symbol RVA (may point into `.text`, `.rdata`, `.data`, or `.bss`).
    pub resolved_rva: usize,
    pub prologue_len: u8,
    pub prologue_blake3: [u8; 32],
}

/// Reason a startup cache could not be trusted and must fall back to full AOB scanning.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CacheMissReason {
    NotFound,
    IoError(String),
    CorruptFormat(&'static str),
    EmptyCache,
    StalePeIdentity {
        expected_stamp: u32,
        expected_size: u32,
        cached_stamp: u32,
        cached_size: u32,
    },
    StaleSignaturesToml,
    RvaOutOfBounds {
        name: String,
        rva: usize,
    },
    PrologueMismatch {
        name: String,
        rva: usize,
    },
}

/// Outcome of loading and verifying a `<data-mp>/sig-cache-<pe-hash>.bin` file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CacheValidationOutcome {
    Hit {
        symbols: BTreeMap<String, usize>,
        verified_count: usize,
        elapsed_us: u64,
    },
    Miss(CacheMissReason),
}

/// In-memory representation of a validated RVA startup cache.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SigCache {
    pub key: SigCacheKey,
    pub entries: Vec<CachedSymbol>,
}

impl SigCache {
    /// Constructs a [`SigCache`] by hashing `PROLOGUE_VERIFY_BYTES` (16 bytes) at each symbol's
    /// immutable `.text` `match_rva` using `read_prologue(match_rva, len)`.
    ///
    /// Each tuple is `(name, tier, match_rva, resolved_rva)`. Hashing `match_rva` rather than
    /// `resolved_rva` guarantees mutable `.data`/`.bss` `rip_rel32` globals never cause false
    /// warm-boot `PrologueMismatch` cache rejections while still detecting any `.text` code patch.
    ///
    /// Symbols whose match-site bytes cannot be read are omitted so only verifiable RVAs enter the cache.
    pub fn build_from_image<F>(
        key: SigCacheKey,
        resolved: &[(String, SignatureTier, usize, usize)],
        mut read_prologue: F,
    ) -> Self
    where
        F: FnMut(usize, usize) -> Option<Vec<u8>>,
    {
        let mut entries = Vec::with_capacity(resolved.len());
        for (name, tier, match_rva, resolved_rva) in resolved {
            if name.is_empty() || name.len() > u16::MAX as usize {
                continue;
            }
            let Some(bytes) = read_prologue(*match_rva, PROLOGUE_VERIFY_BYTES) else {
                continue;
            };
            if bytes.is_empty() || bytes.len() > PROLOGUE_VERIFY_BYTES {
                continue;
            }
            entries.push(CachedSymbol {
                name: name.clone(),
                tier: *tier,
                match_rva: *match_rva,
                resolved_rva: *resolved_rva,
                prologue_len: bytes.len() as u8,
                prologue_blake3: *blake3::hash(&bytes).as_bytes(),
            });
        }
        Self { key, entries }
    }

    /// Serializes this cache to the compact binary format with a trailing 32-byte BLAKE3 digest.
    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(64 + self.entries.len() * 64 + 32);
        buf.extend_from_slice(SIG_CACHE_MAGIC);
        buf.extend_from_slice(&SIG_CACHE_VERSION.to_le_bytes());
        buf.extend_from_slice(&self.key.time_date_stamp.to_le_bytes());
        buf.extend_from_slice(&self.key.size_of_image.to_le_bytes());
        buf.extend_from_slice(&self.key.signatures_toml_blake3);
        let count = self.entries.len().min(MAX_CACHED_SYMBOLS) as u32;
        buf.extend_from_slice(&count.to_le_bytes());
        for entry in self.entries.iter().take(count as usize) {
            let name_bytes = entry.name.as_bytes();
            let name_len = name_bytes.len().min(u16::MAX as usize) as u16;
            buf.extend_from_slice(&name_len.to_le_bytes());
            buf.extend_from_slice(&name_bytes[..name_len as usize]);
            buf.push(entry.tier.to_u8());
            buf.extend_from_slice(&(entry.match_rva as u64).to_le_bytes());
            buf.extend_from_slice(&(entry.resolved_rva as u64).to_le_bytes());
            buf.push(entry.prologue_len);
            buf.extend_from_slice(&entry.prologue_blake3);
        }
        let trailer = blake3::hash(&buf);
        buf.extend_from_slice(trailer.as_bytes());
        buf
    }

    /// Decodes and integrity-checks a binary cache payload.
    pub fn decode(bytes: &[u8]) -> Result<Self, CacheMissReason> {
        // Header: 8 (magic) + 4 (ver) + 4 (stamp) + 4 (size) + 32 (toml hash) + 4 (count) = 56
        // Trailer: 32 (file blake3) -> minimum 88 bytes.
        if bytes.len() < 88 {
            return Err(CacheMissReason::CorruptFormat("truncated header/trailer"));
        }
        let (payload, trailer) = bytes.split_at(bytes.len() - 32);
        if blake3::hash(payload).as_bytes() != trailer {
            return Err(CacheMissReason::CorruptFormat("trailer BLAKE3 mismatch"));
        }
        if &payload[0..8] != SIG_CACHE_MAGIC {
            return Err(CacheMissReason::CorruptFormat("bad magic"));
        }
        let version = u32::from_le_bytes([payload[8], payload[9], payload[10], payload[11]]);
        if version != SIG_CACHE_VERSION {
            return Err(CacheMissReason::CorruptFormat("unsupported version"));
        }
        let time_date_stamp =
            u32::from_le_bytes([payload[12], payload[13], payload[14], payload[15]]);
        let size_of_image =
            u32::from_le_bytes([payload[16], payload[17], payload[18], payload[19]]);
        let mut signatures_toml_blake3 = [0u8; 32];
        signatures_toml_blake3.copy_from_slice(&payload[20..52]);
        let count = u32::from_le_bytes([payload[52], payload[53], payload[54], payload[55]]) as usize;
        if count > MAX_CACHED_SYMBOLS {
            return Err(CacheMissReason::CorruptFormat("entry count exceeds limit"));
        }

        let mut pos = 56usize;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            if pos + 2 > payload.len() {
                return Err(CacheMissReason::CorruptFormat("truncated entry name len"));
            }
            let name_len = u16::from_le_bytes([payload[pos], payload[pos + 1]]) as usize;
            pos += 2;
            if name_len == 0 || pos + name_len + 1 + 8 + 8 + 1 + 32 > payload.len() {
                return Err(CacheMissReason::CorruptFormat("truncated entry body"));
            }
            let name = std::str::from_utf8(&payload[pos..pos + name_len])
                .map_err(|_| CacheMissReason::CorruptFormat("invalid UTF-8 symbol name"))?
                .to_owned();
            pos += name_len;
            let tier = SignatureTier::from_u8(payload[pos])
                .ok_or(CacheMissReason::CorruptFormat("invalid signature tier"))?;
            pos += 1;
            let match_rva_u64 = u64::from_le_bytes(
                payload[pos..pos + 8]
                    .try_into()
                    .map_err(|_| CacheMissReason::CorruptFormat("match_rva slice"))?,
            );
            let match_rva = usize::try_from(match_rva_u64)
                .map_err(|_| CacheMissReason::CorruptFormat("match_rva overflow"))?;
            pos += 8;
            let resolved_rva_u64 = u64::from_le_bytes(
                payload[pos..pos + 8]
                    .try_into()
                    .map_err(|_| CacheMissReason::CorruptFormat("resolved_rva slice"))?,
            );
            let resolved_rva = usize::try_from(resolved_rva_u64)
                .map_err(|_| CacheMissReason::CorruptFormat("resolved_rva overflow"))?;
            pos += 8;
            let prologue_len = payload[pos];
            pos += 1;
            if prologue_len == 0 || usize::from(prologue_len) > PROLOGUE_VERIFY_BYTES {
                return Err(CacheMissReason::CorruptFormat("invalid prologue_len"));
            }
            let mut prologue_blake3 = [0u8; 32];
            prologue_blake3.copy_from_slice(&payload[pos..pos + 32]);
            pos += 32;
            entries.push(CachedSymbol {
                name,
                tier,
                match_rva,
                resolved_rva,
                prologue_len,
                prologue_blake3,
            });
        }
        if pos != payload.len() {
            return Err(CacheMissReason::CorruptFormat("trailing garbage bytes"));
        }
        Ok(Self {
            key: SigCacheKey {
                time_date_stamp,
                size_of_image,
                signatures_toml_blake3,
            },
            entries,
        })
    }

    /// Re-verifies every cached entry's key and in-memory 16-byte prologue BLAKE3 digest.
    pub fn verify_against_image<F>(
        &self,
        expected_key: &SigCacheKey,
        mut read_prologue: F,
    ) -> CacheValidationOutcome
    where
        F: FnMut(usize, usize) -> Option<Vec<u8>>,
    {
        let started = Instant::now();
        if self.key.time_date_stamp != expected_key.time_date_stamp
            || self.key.size_of_image != expected_key.size_of_image
        {
            return CacheValidationOutcome::Miss(CacheMissReason::StalePeIdentity {
                expected_stamp: expected_key.time_date_stamp,
                expected_size: expected_key.size_of_image,
                cached_stamp: self.key.time_date_stamp,
                cached_size: self.key.size_of_image,
            });
        }
        if self.key.signatures_toml_blake3 != expected_key.signatures_toml_blake3 {
            return CacheValidationOutcome::Miss(CacheMissReason::StaleSignaturesToml);
        }
        if self.entries.is_empty() {
            return CacheValidationOutcome::Miss(CacheMissReason::EmptyCache);
        }

        let mut symbols = BTreeMap::new();
        for entry in &self.entries {
            let Some(live_bytes) =
                read_prologue(entry.match_rva, usize::from(entry.prologue_len))
            else {
                return CacheValidationOutcome::Miss(CacheMissReason::RvaOutOfBounds {
                    name: entry.name.clone(),
                    rva: entry.match_rva,
                });
            };
            if live_bytes.len() != usize::from(entry.prologue_len) {
                return CacheValidationOutcome::Miss(CacheMissReason::RvaOutOfBounds {
                    name: entry.name.clone(),
                    rva: entry.match_rva,
                });
            }
            if *blake3::hash(&live_bytes).as_bytes() != entry.prologue_blake3 {
                return CacheValidationOutcome::Miss(CacheMissReason::PrologueMismatch {
                    name: entry.name.clone(),
                    rva: entry.match_rva,
                });
            }
            symbols.insert(entry.name.clone(), entry.resolved_rva);
        }

        let elapsed_us = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        CacheValidationOutcome::Hit {
            verified_count: symbols.len(),
            symbols,
            elapsed_us,
        }
    }

    /// Atomically persists the cache inside `<data_mp>/sig-cache-<pe-hash>.bin` using SP-isolation
    /// write guards (`.tmp` + rename).
    pub fn save_atomic(&self, data_mp: &Path) -> io::Result<PathBuf> {
        let dest = self.key.cache_path(data_mp);
        let guarded_dest = crate::sp_isolation::guard_mp_write_path_io(&dest)?;
        if let Some(parent) = guarded_dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = guarded_dest.with_extension("bin.tmp");
        let guarded_tmp = crate::sp_isolation::guard_mp_write_path_io(&tmp)?;
        let encoded = self.encode();
        fs::write(&guarded_tmp, encoded)?;
        let _ = fs::remove_file(&guarded_dest);
        fs::rename(&guarded_tmp, &guarded_dest)?;
        Ok(guarded_dest)
    }

    /// Loads `<data_mp>/sig-cache-<pe-hash>.bin` and verifies every cached RVA's prologue hash.
    pub fn load_and_verify<F>(
        data_mp: &Path,
        expected_key: &SigCacheKey,
        read_prologue: F,
    ) -> CacheValidationOutcome
    where
        F: FnMut(usize, usize) -> Option<Vec<u8>>,
    {
        let path = expected_key.cache_path(data_mp);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return CacheValidationOutcome::Miss(CacheMissReason::NotFound);
            }
            Err(err) => {
                return CacheValidationOutcome::Miss(CacheMissReason::IoError(err.to_string()));
            }
        };
        let cache = match Self::decode(&bytes) {
            Ok(c) => c,
            Err(reason) => return CacheValidationOutcome::Miss(reason),
        };
        cache.verify_against_image(expected_key, read_prologue)
    }
}

/// Safely reads `len` prologue bytes from a live mapped PE image at `base + rva`.
///
/// Guards bounds against `image_size` and verifies committed readable memory via
/// [`crate::discovery::is_readable_range`] before touching process memory.
pub fn read_live_prologue(base: usize, image_size: usize, rva: usize, len: usize) -> Option<Vec<u8>> {
    if base == 0 || len == 0 || len > PROLOGUE_VERIFY_BYTES {
        return None;
    }
    let end_rva = rva.checked_add(len)?;
    if end_rva > image_size {
        return None;
    }
    let addr = base.checked_add(rva)?;
    if !crate::discovery::is_readable_range(addr, len) {
        return None;
    }
    let mut out = vec![0u8; len];
    // SAFETY: `addr..addr + len` verified inside `[base, base + image_size)` and readable.
    unsafe {
        std::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), len);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_data_mp(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "am_sig_cache_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let data_mp = dir.join("data-mp");
        fs::create_dir_all(&data_mp).unwrap();
        data_mp
    }

    fn synthetic_image(size: usize) -> Vec<u8> {
        let mut img = vec![0xCCu8; size];
        for (i, b) in img.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(37) ^ (i >> 5)) & 0xFF) as u8;
        }
        img
    }

    fn slice_reader(img: &[u8]) -> impl FnMut(usize, usize) -> Option<Vec<u8>> + '_ {
        move |rva, len| img.get(rva..rva.checked_add(len)?).map(<[u8]>::to_vec)
    }

    #[test]
    fn warm_cache_hit_reads_only_the_recorded_prologues_and_roundtrips() {
        let data_mp = temp_data_mp("hit");
        let img = synthetic_image(0x40_000);
        let key = SigCacheKey::from_pe_and_toml(
            PeImageIdentity {
                time_date_stamp: 0x675A_1111,
                size_of_image: 0x07A0_0000,
            },
            b"[profile]\nname = \"v3\"\n",
        );

        let mut resolved = Vec::new();
        for i in 0..120usize {
            let tier = match i % 4 {
                0 => SignatureTier::Critical,
                1 => SignatureTier::Sync,
                2 => SignatureTier::Cosmetic,
                _ => SignatureTier::Optional,
            };
            resolved.push((
                format!("sym_{i:03}"),
                tier,
                0x1000 + i * 0x100,
                0x1000 + i * 0x100,
            ));
        }

        let cache = SigCache::build_from_image(key, &resolved, slice_reader(&img));
        assert_eq!(cache.entries.len(), 120);
        let saved = cache.save_atomic(&data_mp).expect("save sig cache");
        assert!(saved.exists());
        assert!(saved.file_name().unwrap().to_string_lossy().starts_with("sig-cache-"));

        // What makes a warm start cheap is how much of the image it touches, not how long the
        // machine takes: one read per cached symbol, of at most the prologue length. A
        // verification that scanned the image again would read far more.
        let reads = std::cell::RefCell::new(Vec::<(usize, usize)>::new());
        let counting_reader = |rva: usize, len: usize| {
            reads.borrow_mut().push((rva, len));
            slice_reader(&img)(rva, len)
        };
        let outcome = SigCache::load_and_verify(&data_mp, &key, counting_reader);
        match outcome {
            CacheValidationOutcome::Hit {
                symbols,
                verified_count,
                elapsed_us,
            } => {
                assert_eq!(verified_count, 120);
                assert_eq!(symbols.get("sym_000"), Some(&0x1000));
                assert_eq!(symbols.get("sym_119"), Some(&(0x1000 + 119 * 0x100)));
                let reads = reads.borrow();
                assert_eq!(reads.len(), 120, "one prologue read per cached symbol");
                let mut rvas: Vec<usize> = reads.iter().map(|&(rva, _)| rva).collect();
                rvas.sort_unstable();
                rvas.dedup();
                assert_eq!(rvas.len(), 120, "every symbol read once, none twice");
                assert!(
                    reads.iter().all(|&(_, len)| len == PROLOGUE_VERIFY_BYTES),
                    "only prologue-sized reads: {reads:?}"
                );
                // A hang guard, not a speed bound: this takes microseconds, and a stalled
                // machine only ever adds time. 1000 times the old 15 ms bound.
                assert!(elapsed_us < 15_000_000, "took {elapsed_us} us");
            }
            CacheValidationOutcome::Miss(reason) => panic!("expected warm cache hit, got {reason:?}"),
        }

        let _ = fs::remove_dir_all(data_mp.parent().unwrap());
    }

    #[test]
    fn stale_pe_identity_and_signatures_toml_invalidate_cache() {
        let img = synthetic_image(0x10_000);
        let key_v1 = SigCacheKey::from_pe_and_toml(
            PeImageIdentity {
                time_date_stamp: 0x1111_2222,
                size_of_image: 0x0500_0000,
            },
            b"toml-v1",
        );
        let cache = SigCache::build_from_image(
            key_v1,
            &[("tick".to_owned(), SignatureTier::Critical, 0x2000, 0x2000)],
            slice_reader(&img),
        );

        // Changed PE TimeDateStamp -> StalePeIdentity.
        let key_new_pe = SigCacheKey::from_pe_and_toml(
            PeImageIdentity {
                time_date_stamp: 0x3333_4444,
                size_of_image: 0x0500_0000,
            },
            b"toml-v1",
        );
        assert!(matches!(
            cache.verify_against_image(&key_new_pe, slice_reader(&img)),
            CacheValidationOutcome::Miss(CacheMissReason::StalePeIdentity { .. })
        ));

        // Changed americasm-signatures.toml -> StaleSignaturesToml.
        let key_new_toml = SigCacheKey::from_pe_and_toml(
            PeImageIdentity {
                time_date_stamp: 0x1111_2222,
                size_of_image: 0x0500_0000,
            },
            b"toml-v2",
        );
        assert_eq!(
            cache.verify_against_image(&key_new_toml, slice_reader(&img)),
            CacheValidationOutcome::Miss(CacheMissReason::StaleSignaturesToml)
        );
    }

    #[test]
    fn tampered_prologue_and_corrupt_cache_file_are_rejected() {
        let data_mp = temp_data_mp("tamper");
        let mut img = synthetic_image(0x10_000);
        let key = SigCacheKey::from_pe_and_toml(
            PeImageIdentity {
                time_date_stamp: 0xABCD_EF01,
                size_of_image: 0x0600_0000,
            },
            b"toml-clean",
        );
        let cache = SigCache::build_from_image(
            key,
            &[
                ("tick".to_owned(), SignatureTier::Critical, 0x1000, 0x1000),
                (
                    "pause_ui".to_owned(),
                    SignatureTier::Cosmetic,
                    0x2000,
                    0x2000,
                ),
            ],
            slice_reader(&img),
        );
        let path = cache.save_atomic(&data_mp).expect("save cache");

        // Flip 1 byte inside `pause_ui`'s 16-byte prologue -> entire cache rejected!
        img[0x2000 + 7] ^= 0x01;
        assert_eq!(
            SigCache::load_and_verify(&data_mp, &key, slice_reader(&img)),
            CacheValidationOutcome::Miss(CacheMissReason::PrologueMismatch {
                name: "pause_ui".to_owned(),
                rva: 0x2000,
            })
        );

        // Restore memory, then flip 1 byte in the serialized cache file -> CorruptFormat!
        img[0x2000 + 7] ^= 0x01;
        let mut raw = fs::read(&path).unwrap();
        raw[10] ^= 0xFF;
        fs::write(&path, &raw).unwrap();
        assert!(matches!(
            SigCache::load_and_verify(&data_mp, &key, slice_reader(&img)),
            CacheValidationOutcome::Miss(CacheMissReason::CorruptFormat(_))
        ));

        let _ = fs::remove_dir_all(data_mp.parent().unwrap());
    }

    #[test]
    fn mutable_data_global_change_still_cache_hits_while_text_tamper_misses() {
        let data_mp = temp_data_mp("data_vs_text");
        let mut img = synthetic_image(0x20_000);
        let key = SigCacheKey::from_pe_and_toml(
            PeImageIdentity {
                time_date_stamp: 0x675B_9999,
                size_of_image: 0x20_000,
            },
            b"toml-rip-rel32",
        );

        let text_match_rva = 0x1200usize;
        let data_global_rva = 0x18000usize;
        let cache = SigCache::build_from_image(
            key,
            &[(
                "local_player".to_owned(),
                SignatureTier::Critical,
                text_match_rva,
                data_global_rva,
            )],
            slice_reader(&img),
        );
        cache.save_atomic(&data_mp).expect("save cache");

        // Mutate all 16 bytes at the `.data` global target (simulating ASLR heap pointer change).
        for b in &mut img[data_global_rva..data_global_rva + 16] {
            *b ^= 0xA5;
        }
        match SigCache::load_and_verify(&data_mp, &key, slice_reader(&img)) {
            CacheValidationOutcome::Hit {
                symbols,
                verified_count,
                ..
            } => {
                assert_eq!(verified_count, 1);
                assert_eq!(symbols.get("local_player"), Some(&data_global_rva));
            }
            CacheValidationOutcome::Miss(reason) => {
                panic!("mutable .data target change must still cache-hit, got {reason:?}");
            }
        }

        // Now tamper 1 byte in `.text` at `match_rva` -> MUST cache-miss with PrologueMismatch!
        img[text_match_rva + 3] ^= 0x01;
        assert_eq!(
            SigCache::load_and_verify(&data_mp, &key, slice_reader(&img)),
            CacheValidationOutcome::Miss(CacheMissReason::PrologueMismatch {
                name: "local_player".to_owned(),
                rva: text_match_rva,
            })
        );

        let _ = fs::remove_dir_all(data_mp.parent().unwrap());
    }
}
