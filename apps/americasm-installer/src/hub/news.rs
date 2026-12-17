//! AmericasM Launcher Patch Notes & News Feed.
//!
//! - Zero external crates (`#![forbid(unsafe_code)]`).
//! - Strict bounded JSON parser matching the `GET https://americasm.tech/v1/news` schema:
//!   `{ "schema": 1, "items": [{ "id", "version", "date", "tag", "title", "summary",
//!      "sections": [{ "heading", "bullets": [...] }] }] }`.
//! - Hard size cap (`<= 64 KiB`), strict nesting cap, control-char / BiDi / HTML-tag sanitization.
//! - Local cache at `%LOCALAPPDATA%\AmericasM\news-cache.json` (atomic write, SP-safe).
//! - Built-in AmericasM 3.0 player-friendly patch notes fallback so the Home screen looks rich
//!   and helpful even completely offline.

#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Duration;

use crate::{AppDataLayout, InstallerError, atomic_write, guard_installer_safe_output_path};

/// Default live HTTPS endpoint serving AmericasM patch notes and announcements.
pub const DEFAULT_NEWS_URL: &str = "https://americasm.tech/v1/news";

/// Strict HTTPS host allowlist for launcher news fetches (enforced on every redirect hop).
pub const NEWS_ALLOWED_HOSTS: &[&str] = &["americasm.tech", "www.americasm.tech"];

/// Filename of the local cached news JSON inside `%LOCALAPPDATA%\AmericasM\`.
pub const NEWS_CACHE_FILENAME: &str = "news-cache.json";

/// Maximum accepted payload size (`64 KiB`).
pub const MAX_NEWS_JSON_BYTES: usize = 64 * 1024;

/// Supported wire schema version.
pub const NEWS_SCHEMA_VERSION: u64 = 1;

/// Network timeout for the background news refresh (short so offline launches stay silent).
pub const NEWS_FETCH_TIMEOUT: Duration = Duration::from_secs(3);

const MAX_JSON_DEPTH: usize = 16;
const MAX_NEWS_ITEMS: usize = 12;
const MAX_SECTIONS_PER_ITEM: usize = 8;
const MAX_BULLETS_PER_SECTION: usize = 24;
const MAX_META_LEN: usize = 48;
const MAX_TITLE_LEN: usize = 140;
const MAX_SUMMARY_LEN: usize = 420;
const MAX_HEADING_LEN: usize = 72;
const MAX_BULLET_LEN: usize = 280;

/// Origin of the currently displayed news feed.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NewsSource {
    #[default]
    BuiltIn,
    Cached,
    Live,
}

impl NewsSource {
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Live => "Live",
            Self::Cached => "Cached",
            Self::BuiltIn => "Offline Notes",
        }
    }
}

/// One titled section inside a patch note (e.g. "What's New", "Improvements", "Fixes").
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NewsSection {
    pub heading: String,
    pub bullets: Vec<String>,
}

/// One patch note or announcement card shown in the launcher Home feed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NewsItem {
    pub id: String,
    pub version: String,
    pub date: String,
    pub tag: String,
    pub title: String,
    pub summary: String,
    pub sections: Vec<NewsSection>,
}

/// Parsed news feed container.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NewsFeed {
    pub schema: u64,
    pub source: NewsSource,
    pub items: Vec<NewsItem>,
}

impl NewsFeed {
    /// Returns the built-in AmericasM 3.0 offline fallback feed.
    pub fn builtin_fallback() -> Self {
        Self {
            schema: NEWS_SCHEMA_VERSION,
            source: NewsSource::BuiltIn,
            items: builtin_americasm_3_0_notes(),
        }
    }
}

/// Built-in player-friendly AmericasM 3.0 patch notes shipped inside the launcher so first-time
/// and offline players always see clear, exciting release notes.
pub fn builtin_americasm_3_0_notes() -> Vec<NewsItem> {
    vec![
        NewsItem {
            id: "americasm-3-0".to_owned(),
            version: "AmericasM 3.0".to_owned(),
            date: "2026-12-15".to_owned(),
            tag: "Major Update".to_owned(),
            title: "AmericasM 3.0: One city, the same for everyone".to_owned(),
            summary: "Cars, damage, seats, gunfire and pedestrians now look the same on every screen. Upgraded voice with radio and phone calls, faster joining, a bigger Character Creator, a customizable interface, and a full roleplay framework with jobs, banking, shops, cars and apartments.".to_owned(),
            sections: vec![
                NewsSection {
                    heading: "What's New".to_owned(),
                    bullets: vec![
                        "Synced cars: dents, torn-off doors, burst tyres, smashed windows, repairs, dirt and wrecks look the same for everyone, and players who join later see them too.".to_owned(),
                        "Parked cars are shared, and every car keeps the same paint, body and parts on every screen.".to_owned(),
                        "Seats and shots: the driver keeps the wheel when someone climbs in from the passenger side, and gunfire, grenades and exploding cars show for everyone nearby.".to_owned(),
                        "Headlights and high beams now sync to other players.".to_owned(),
                        "Shared pedestrians: the people walking the streets near you are the same for everyone, and shooting one counts on every screen.".to_owned(),
                        "Dropped weapons: a player who goes down drops their gun, everyone sees it on the ground, and the first to grab it gets it.".to_owned(),
                        "Voice upgrade: whisper, talk or shout, the radio with /radio and phone calls with /call, now routed by the server. Pick your microphone, headphones and push-to-talk key in the Voice tab in Settings.".to_owned(),
                        "Story features in multiplayer: the radio wheel, highlight mode and focus mode now work, and each server decides whether they are on.".to_owned(),
                        "A bigger Character Creator with its own private world, so you can build your look without anyone walking through it.".to_owned(),
                        "Customizable interface: a new dark look for the HUD, chat, scoreboard, shops and menus that stays sharp from 1080p to 4K and ultrawide, laid out the way you like.".to_owned(),
                        "New in-game server browser and loading screen, a refreshed launcher and Setup, and a new ammo counter on the HUD.".to_owned(),
                        "New roleplay framework: several characters per player, inventory and hotbar, jobs and duty, bank and ATMs, shops, owned cars and garages, apartments with storage, and paid delivery routes.".to_owned(),
                    ],
                },
                NewsSection {
                    heading: "Improvements".to_owned(),
                    bullets: vec![
                        "Faster joining: missing server files download side by side, about four times quicker in our tests, and stalled downloads no longer fail the join.".to_owned(),
                        "First start explained: when the game is building its graphics cache, the loading screen says so instead of looking stuck.".to_owned(),
                        "Safer to join any server: a server's scripts can no longer read or change your game's memory.".to_owned(),
                        "Smoother movement for other players and cars at low frame rates and on bad connections.".to_owned(),
                        "Emote wheel on F7 (or /e in chat) and a photo mode on F6 that hides the HUD.".to_owned(),
                        "Server owners get 24 story switches, so cutscenes, character switching, the radio wheel, highlight mode and more can be turned on or off for everyone from the admin panel.".to_owned(),
                        "Server scripts can talk to your own website or bot: web requests now return the status, reply and headers, private backends can be allowed one by one, and scripts can keep a live WebSocket connection open.".to_owned(),
                        "Script makers can call about 2,100 of the game's own functions by name, and FiveM-style resources run with little or no change.".to_owned(),
                        "Find and share scripts on the new Scripts page at americasm.tech, with GitHub sign-in.".to_owned(),
                        "Server owners can give the in-game menus and overlay their own colours, and host on Pterodactyl panels with a ready-made egg.".to_owned(),
                        "Setup finds your game setup on its own, including every supported host build.".to_owned(),
                        "Every roleplay inventory and shop item now has its own icon.".to_owned(),
                    ],
                },
                NewsSection {
                    heading: "Fixes".to_owned(),
                    bullets: vec![
                        "Respawning works again: a clear countdown, hospitals in sensible spots, and no more getting stuck where you died.".to_owned(),
                        "Switching servers no longer puts you at the spot where you stood on the last server.".to_owned(),
                        "Sounds played by server scripts work again.".to_owned(),
                        "Other players' cars no longer flicker in and out, and no parked car shows up for only one player.".to_owned(),
                        "Big inventories, long bank histories and other large server messages now arrive in full.".to_owned(),
                        "Fewer snap-backs: when the server corrects your position you land where you last stood, not mid-fall.".to_owned(),
                        "Tab opens the weapon wheel and Q in a car opens the game's own radio wheel again.".to_owned(),
                        "Adding an accessory to a game character no longer strips its clothes.".to_owned(),
                        "Camera fixes for scripted and relative camera angles.".to_owned(),
                        "Your character walks from the first key press after joining, and typing in chat no longer moves you.".to_owned(),
                        "Buying in shops works again.".to_owned(),
                        "Menus and the welcome card load fully styled on your very first join.".to_owned(),
                    ],
                },
            ],
        },
        NewsItem {
            id: "americasm-2-0-launch".to_owned(),
            version: "AmericasM 2.0".to_owned(),
            date: "2026-12-13".to_owned(),
            tag: "Major Update".to_owned(),
            title: "Welcome to AmericasM 2.0".to_owned(),
            summary: "Faster multiplayer, a new launcher, clearer proximity voice and more server tools. Your singleplayer saves are not touched.".to_owned(),
            sections: vec![
                NewsSection {
                    heading: "What's New".to_owned(),
                    bullets: vec![
                        "New launcher: news on Home, live server counts, and one click to rejoin your last server.".to_owned(),
                        "Proximity voice chat and radio channels, on foot or in a car.".to_owned(),
                        "More tools for server owners: custom outfits, player-made jobs and faster world streaming.".to_owned(),
                        "Home checks your folders and updates before you play, so problems show up early.".to_owned(),
                    ],
                },
                NewsSection {
                    heading: "Improvements".to_owned(),
                    bullets: vec![
                        "Smoother driving, better passenger seats, and doors and stunts that time right on busy servers.".to_owned(),
                        "The server list loads faster on the Internet, LAN, Favorites and Recent tabs.".to_owned(),
                        "Direct Connect no longer pastes an address twice, and it remembers your recent servers.".to_owned(),
                        "The dark interface stays sharp at 100%, 125%, 150% and 200% Windows scaling.".to_owned(),
                    ],
                },
                NewsSection {
                    heading: "Fixes".to_owned(),
                    bullets: vec![
                        "Fixed rare problems when rejoining a full or restarting server several times in a row.".to_owned(),
                        "Character names and outfit previews update right away instead of lagging behind.".to_owned(),
                        "An interrupted update now cleans up after itself on the next start, without touching singleplayer files.".to_owned(),
                    ],
                },
            ],
        },
        NewsItem {
            id: "americasm-2-0-server-guide".to_owned(),
            version: "Guide".to_owned(),
            date: "2026-12-10".to_owned(),
            tag: "Community".to_owned(),
            title: "Tips for Finding Your Next Favorite Server".to_owned(),
            summary: "How to use the Servers and Direct Connect tabs to find roleplay, freeroam, drift and racing servers.".to_owned(),
            sections: vec![
                NewsSection {
                    heading: "Quick Tips".to_owned(),
                    bullets: vec![
                        "Click the star next to a server to add it to your Favorites tab.".to_owned(),
                        "The Resume button on Home takes you back to the last server you played on.".to_owned(),
                        "To join a friend's private server, paste a host:port address or an invite link into Direct Connect.".to_owned(),
                        "Back up your Player ID in Settings so your characters follow you if you ever move to a new PC.".to_owned(),
                    ],
                },
            ],
        },
        NewsItem {
            id: "americasm-1-5-2-notes".to_owned(),
            version: "1.5.2".to_owned(),
            date: "2026-11-28".to_owned(),
            tag: "Update".to_owned(),
            title: "Stability & Reliability Refresh".to_owned(),
            summary: "A maintenance update that gets the launcher and client ready for AmericasM 2.0, with better updates and repairs.".to_owned(),
            sections: vec![
                NewsSection {
                    heading: "Improvements".to_owned(),
                    bullets: vec![
                        "Smaller, faster automatic updates that download only what changed between releases.".to_owned(),
                        "Clearer progress messages while the game starts up for the first time.".to_owned(),
                    ],
                },
                NewsSection {
                    heading: "Fixes".to_owned(),
                    bullets: vec![
                        "Fixed an issue where launching twice from a shortcut could try to open a second game window.".to_owned(),
                        "Setup finds the game folder more often when it is installed somewhere unusual.".to_owned(),
                    ],
                },
            ],
        },
    ]
}

/// Resolves the canonical local cache path `%LOCALAPPDATA%\AmericasM\news-cache.json`.
pub fn default_news_cache_path() -> Option<PathBuf> {
    let layout = AppDataLayout::resolve()?;
    Some(layout.root.join(NEWS_CACHE_FILENAME))
}

/// Sanitizes untrusted remote text for safe plain-text GDI display:
/// - Removes HTML/XML `<...>` tags and script/style block contents.
/// - Strips ASCII control characters (`< 0x20`, `0x7F`) and Unicode BiDi override characters.
/// - Collapses runs of whitespace into single spaces and truncates cleanly at `max_chars`.
pub fn sanitize_news_text(raw: &str, max_chars: usize) -> String {
    let without_scripts = strip_tag_block(raw, "script");
    let without_styles = strip_tag_block(&without_scripts, "style");

    let mut stripped = String::with_capacity(without_styles.len().min(max_chars));
    let mut in_tag = false;
    let mut prev_space = true;
    let mut count = 0usize;

    for ch in without_styles.chars() {
        if ch == '<' {
            in_tag = true;
            continue;
        }
        if in_tag {
            if ch == '>' {
                in_tag = false;
                if !prev_space && count < max_chars {
                    stripped.push(' ');
                    prev_space = true;
                    count += 1;
                }
            }
            continue;
        }
        if is_forbidden_display_char(ch) {
            continue;
        }
        let normalized = if ch.is_whitespace() { ' ' } else { ch };
        if normalized == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            break;
        }
        stripped.push(normalized);
        count += 1;
    }

    stripped.trim().to_owned()
}

fn strip_tag_block(input: &str, tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while let Some(rel_start) = lower[cursor..].find(&open_pat) {
        let start = cursor + rel_start;
        // Ensure `<script` is followed by whitespace, `>`, or `/` (not `<scripting`).
        let after_tag = start + open_pat.len();
        let valid_boundary = lower
            .as_bytes()
            .get(after_tag)
            .is_none_or(|b| matches!(b, b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'));
        if !valid_boundary {
            out.push_str(&input[cursor..after_tag]);
            cursor = after_tag;
            continue;
        }
        out.push_str(&input[cursor..start]);
        if let Some(rel_end) = lower[after_tag..].find(&close_pat) {
            cursor = after_tag + rel_end + close_pat.len();
        } else {
            // Unclosed `<script>` block: drop the remainder defensively.
            cursor = input.len();
            break;
        }
    }
    if cursor < input.len() {
        out.push_str(&input[cursor..]);
    }
    out
}

fn is_forbidden_display_char(ch: char) -> bool {
    if ch == '\u{007F}' || (ch.is_control() && !matches!(ch, '\n' | '\r' | '\t')) {
        return true;
    }
    matches!(
        ch,
        '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// Parses and validates a news JSON document (`<= 64 KiB`) into a sanitized [`NewsFeed`].
pub fn parse_news_json(raw: &[u8], source: NewsSource) -> Result<NewsFeed, String> {
    if raw.is_empty() {
        return Err("news payload is empty".to_owned());
    }
    if raw.len() > MAX_NEWS_JSON_BYTES {
        return Err(format!(
            "news payload exceeds maximum size of {MAX_NEWS_JSON_BYTES} bytes"
        ));
    }
    let text =
        std::str::from_utf8(raw).map_err(|_| "news payload is not valid UTF-8".to_owned())?;
    let trimmed = text.trim_start_matches('\u{FEFF}');

    let mut parser = JsonParser::new(trimmed);
    let root = parser.parse_value(0)?;
    parser.skip_ws();
    if !parser.is_eof() {
        return Err("trailing characters after news JSON object".to_owned());
    }

    let JsonValue::Object(root_fields) = root else {
        return Err("news JSON root must be an object".to_owned());
    };

    let schema = match find_field(&root_fields, "schema") {
        Some(JsonValue::Number(n)) => *n,
        Some(_) => return Err("news JSON 'schema' must be an integer".to_owned()),
        None => return Err("news JSON missing required 'schema' field".to_owned()),
    };
    if schema != NEWS_SCHEMA_VERSION {
        return Err(format!("unsupported news schema version {schema}"));
    }

    let Some(JsonValue::Array(raw_items)) = find_field(&root_fields, "items") else {
        return Err("news JSON missing required 'items' array".to_owned());
    };

    let mut items = Vec::new();
    for entry in raw_items.iter().take(MAX_NEWS_ITEMS) {
        let JsonValue::Object(fields) = entry else {
            return Err("news item must be a JSON object".to_owned());
        };
        let title = string_field(fields, "title")
            .map(|s| sanitize_news_text(s, MAX_TITLE_LEN))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let id = string_field(fields, "id")
            .map(|s| sanitize_news_text(s, MAX_META_LEN))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("item-{}", items.len() + 1));
        let version = string_field(fields, "version")
            .map(|s| sanitize_news_text(s, MAX_META_LEN))
            .unwrap_or_default();
        let date = string_field(fields, "date")
            .map(|s| sanitize_news_text(s, MAX_META_LEN))
            .unwrap_or_default();
        let tag = string_field(fields, "tag")
            .map(|s| sanitize_news_text(s, MAX_META_LEN))
            .unwrap_or_default();
        let summary = string_field(fields, "summary")
            .map(|s| sanitize_news_text(s, MAX_SUMMARY_LEN))
            .unwrap_or_default();

        let mut sections = Vec::new();
        if let Some(JsonValue::Array(raw_sections)) = find_field(fields, "sections") {
            for sec in raw_sections.iter().take(MAX_SECTIONS_PER_ITEM) {
                let JsonValue::Object(sec_fields) = sec else {
                    continue;
                };
                let heading = string_field(sec_fields, "heading")
                    .map(|s| sanitize_news_text(s, MAX_HEADING_LEN))
                    .unwrap_or_default();
                let mut bullets = Vec::new();
                if let Some(JsonValue::Array(raw_bullets)) = find_field(sec_fields, "bullets") {
                    for b in raw_bullets.iter().take(MAX_BULLETS_PER_SECTION) {
                        if let JsonValue::String(s) = b {
                            let clean = sanitize_news_text(s, MAX_BULLET_LEN);
                            if !clean.is_empty() {
                                bullets.push(clean);
                            }
                        }
                    }
                }
                if !heading.is_empty() || !bullets.is_empty() {
                    sections.push(NewsSection { heading, bullets });
                }
            }
        }

        items.push(NewsItem {
            id,
            version,
            date,
            tag,
            title,
            summary,
            sections,
        });
    }

    if items.is_empty() {
        return Err("news JSON contained no valid items".to_owned());
    }

    Ok(NewsFeed {
        schema,
        source,
        items,
    })
}

/// Reads and validates a cached news JSON file from `path`.
pub fn load_cached_news(path: &Path) -> Result<NewsFeed, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("read cache metadata: {e}"))?;
    if crate::is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return Err("news cache path is not a regular file".to_owned());
    }
    let mut buf = Vec::new();
    File::open(path)
        .map_err(|e| format!("open news cache: {e}"))?
        .take((MAX_NEWS_JSON_BYTES as u64) + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read news cache: {e}"))?;
    if buf.len() > MAX_NEWS_JSON_BYTES {
        return Err("news cache file exceeds 64 KiB limit".to_owned());
    }
    parse_news_json(&buf, NewsSource::Cached)
}

/// Atomically writes validated raw news JSON bytes to `path` after enforcing SP path safety.
pub fn save_cached_news_bytes(path: &Path, raw: &[u8]) -> Result<(), InstallerError> {
    guard_installer_safe_output_path(path)?;
    if raw.len() > MAX_NEWS_JSON_BYTES {
        return Err(InstallerError::Manifest(
            "refusing to cache news payload larger than 64 KiB".to_owned(),
        ));
    }
    parse_news_json(raw, NewsSource::Live).map_err(InstallerError::Manifest)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_write(path, raw)?;
    Ok(())
}

/// Loads initial news immediately without blocking on the network: returns valid cached news
/// when present, or the built-in AmericasM 3.0 patch notes otherwise.
pub fn load_initial_news(cache_path: Option<&Path>) -> NewsFeed {
    if let Some(path) = cache_path
        && let Ok(cached) = load_cached_news(path)
    {
        return with_newer_builtin_notes(cached);
    }
    NewsFeed::builtin_fallback()
}

/// Puts the patch notes shipped with this launcher on top of a cached or live feed that is
/// older than them (for example a cache saved before an update, or a site not updated yet),
/// so players always see the notes for the version they have. Notes already in the feed
/// (same id) are not repeated.
pub fn with_newer_builtin_notes(mut feed: NewsFeed) -> NewsFeed {
    let newest = feed.items.iter().map(|i| i.date.as_str()).max().unwrap_or("").to_owned();
    let missing: Vec<NewsItem> = builtin_americasm_3_0_notes()
        .into_iter()
        .filter(|b| b.date.as_str() > newest.as_str())
        .filter(|b| !feed.items.iter().any(|i| i.id == b.id))
        .collect();
    if !missing.is_empty() {
        feed.items.splice(0..0, missing);
    }
    feed
}

/// Fetches the live news JSON over HTTPS (`https://americasm.tech/v1/news`), validates it,
/// caches it to `cache_path` (when provided), and returns the parsed [`NewsFeed`].
pub fn fetch_live_news(
    url: &str,
    cache_path: Option<&Path>,
    timeout: Duration,
) -> Result<NewsFeed, InstallerError> {
    let bytes = crate::winhttp::https_get_bytes(
        url,
        NEWS_ALLOWED_HOSTS,
        "application/json",
        MAX_NEWS_JSON_BYTES,
        timeout,
    )?;
    let feed = parse_news_json(&bytes, NewsSource::Live).map_err(InstallerError::Manifest)?;
    if let Some(path) = cache_path {
        let _ = save_cached_news_bytes(path, &bytes);
    }
    Ok(with_newer_builtin_notes(feed))
}

/// Starts a background news refresh thread that never blocks UI painting or clicking Play.
/// Sends `Ok(NewsFeed)` on live success (and updates the local cache) or `Err(String)` on
/// offline/unreachable failure so the caller keeps cached/offline notes seamlessly.
pub fn start_news_refresh(
    cache_path: Option<PathBuf>,
    notify: impl Fn() + Send + Sync + 'static,
) -> std::io::Result<Receiver<Result<NewsFeed, String>>> {
    let (tx, rx) = mpsc::channel();
    let url = std::env::var("AMERICASM_NEWS_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_NEWS_URL.to_owned());

    thread::Builder::new()
        .name("launcher-news".into())
        .spawn(move || {
            let result = fetch_live_news(&url, cache_path.as_deref(), NEWS_FETCH_TIMEOUT)
                .map_err(|e| e.to_string());
            if tx.send(result).is_ok() {
                notify();
            }
        })?;
    Ok(rx)
}

/// Flattens a [`NewsItem`] into readable display lines for the scrollable reader pane.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReaderLineKind {
    Summary,
    SectionHeading,
    Bullet,
    Spacer,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReaderLine {
    pub kind: ReaderLineKind,
    pub text: String,
}

/// Converts `item` into structured logical lines for clean painting and scrolling.
pub fn build_reader_lines(item: &NewsItem) -> Vec<ReaderLine> {
    let mut lines = Vec::new();
    if !item.summary.is_empty() {
        lines.push(ReaderLine {
            kind: ReaderLineKind::Summary,
            text: item.summary.clone(),
        });
    }
    for section in &item.sections {
        if !lines.is_empty() {
            lines.push(ReaderLine {
                kind: ReaderLineKind::Spacer,
                text: String::new(),
            });
        }
        if !section.heading.is_empty() {
            lines.push(ReaderLine {
                kind: ReaderLineKind::SectionHeading,
                text: section.heading.clone(),
            });
        }
        for bullet in &section.bullets {
            lines.push(ReaderLine {
                kind: ReaderLineKind::Bullet,
                text: bullet.clone(),
            });
        }
    }
    lines
}

// -----------------------------------------------------------------------------
// Zero-dependency strict RFC 8259 JSON parser (bounded depth, safe Rust)
// -----------------------------------------------------------------------------

enum JsonValue {
    Null,
    Bool,
    Number(u64),
    Float,
    String(String),
    Array(Vec<JsonValue>),
    Object(Vec<(String, JsonValue)>),
}

fn find_field<'a>(fields: &'a [(String, JsonValue)], key: &str) -> Option<&'a JsonValue> {
    fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn string_field<'a>(fields: &'a [(String, JsonValue)], key: &str) -> Option<&'a str> {
    match find_field(fields, key) {
        Some(JsonValue::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("JSON nesting depth limit exceeded".to_owned());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b't') => self.expect_literal(b"true").map(|()| JsonValue::Bool),
            Some(b'f') => self.expect_literal(b"false").map(|()| JsonValue::Bool),
            Some(b'n') => self.expect_literal(b"null").map(|()| JsonValue::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(_) => Err(format!("unexpected JSON token at byte {}", self.pos)),
            None => Err("unexpected end of JSON input".to_owned()),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("invalid JSON literal at byte {}", self.pos))
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut fields = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(fields));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(format!("expected JSON object key at byte {}", self.pos));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next_byte() != Some(b':') {
                return Err(format!("expected ':' after key at byte {}", self.pos));
            }
            let value = self.parse_value(depth)?;
            fields.push((key, value));
            self.skip_ws();
            match self.next_byte() {
                Some(b',') => continue,
                Some(b'}') => return Ok(JsonValue::Object(fields)),
                _ => return Err(format!("expected ',' or '}}' at byte {}", self.pos)),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue, String> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            let value = self.parse_value(depth)?;
            items.push(value);
            self.skip_ws();
            match self.next_byte() {
                Some(b',') => continue,
                Some(b']') => return Ok(JsonValue::Array(items)),
                _ => return Err(format!("expected ',' or ']' at byte {}", self.pos)),
            }
        }
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        let mut is_neg = false;
        let mut is_float = false;
        if self.peek() == Some(b'-') {
            is_neg = true;
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(format!("invalid JSON number at byte {start}")),
        }
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid fractional JSON number at byte {start}"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(format!("invalid exponent in JSON number at byte {start}"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if is_neg || is_float {
            return Ok(JsonValue::Float);
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 number".to_owned())?;
        slice
            .parse::<u64>()
            .map(JsonValue::Number)
            .map_err(|_| format!("integer overflow in JSON number '{slice}'"))
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.next_byte() != Some(b'"') {
            return Err(format!("expected '\"' at byte {}", self.pos));
        }
        let mut out = String::new();
        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = self
                        .next_byte()
                        .ok_or_else(|| "unterminated JSON escape".to_owned())?;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                // High surrogate: require low surrogate pair `\uXXXX`.
                                if self.next_byte() != Some(b'\\') || self.next_byte() != Some(b'u')
                                {
                                    return Err(
                                        "unpaired UTF-16 high surrogate in JSON string".to_owned()
                                    );
                                }
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return Err(
                                        "invalid UTF-16 low surrogate in JSON string".to_owned()
                                    );
                                }
                                let cp = 0x10000
                                    + ((u32::from(code) - 0xD800) << 10)
                                    + (u32::from(low) - 0xDC00);
                                let ch = char::from_u32(cp)
                                    .ok_or_else(|| "invalid Unicode scalar value".to_owned())?;
                                out.push(ch);
                            } else if (0xDC00..=0xDFFF).contains(&code) {
                                return Err(
                                    "unexpected UTF-16 low surrogate in JSON string".to_owned()
                                );
                            } else {
                                let ch = char::from_u32(u32::from(code))
                                    .ok_or_else(|| "invalid Unicode escape".to_owned())?;
                                out.push(ch);
                            }
                        }
                        _ => return Err(format!("invalid JSON escape '\\{}'", esc as char)),
                    }
                }
                0x00..=0x1F => {
                    return Err(format!(
                        "unescaped control character in JSON string at byte {}",
                        self.pos
                    ));
                }
                _ => {
                    let rest = std::str::from_utf8(&self.bytes[self.pos..])
                        .map_err(|_| "invalid UTF-8 inside JSON string".to_owned())?;
                    let ch = rest
                        .chars()
                        .next()
                        .ok_or_else(|| "unterminated JSON string".to_owned())?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_hex4(&mut self) -> Result<u16, String> {
        if self.pos + 4 > self.bytes.len() {
            return Err("truncated \\uXXXX escape in JSON string".to_owned());
        }
        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| "invalid hex escape".to_owned())?;
        self.pos += 4;
        u16::from_str_radix(hex, 16).map_err(|_| format!("invalid \\u{hex} escape"))
    }
}
