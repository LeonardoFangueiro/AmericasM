//! FiveM parity score: how many of the natives FiveM itself adds on top of the game (the "CFX"
//! names) exist in this repository, plus the corpus score, as one report that a test keeps from
//! going down.
//!
//! The name list is a derived fixture (`tests/fixtures/fivem-api.json`: name, side, game tag; no
//! declaration text). A name counts as present when it appears as a whole identifier in the code
//! of the runtime, the resources, the server or the SDK; some of those are documented stubs, so
//! the number says "named here", not "behaves like FiveM". Names that make no sense in this game
//! go in the fixture's `no_system` map with a reason and leave the score. Names tagged for other
//! games only (`rdr3`, `ny`) are not counted.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Folders (relative to the repository root) whose code counts as "present".
pub const SCAN_ROOTS: &[&str] = &["crates", "resources", "apps", "sdk", "dotnet"];
const SCAN_EXTS: &[&str] = &["rs", "lua", "js", "ts", "cs"];
const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    ".git",
    "tests",
    "fixtures",
    "bin",
    "obj",
];
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// One FiveM name.
#[derive(Clone, Debug)]
pub struct Decl {
    pub name: String,
    /// `client`, `server` or `shared`.
    pub side: String,
    /// `all`, `gta5`, `rdr3` or `ny`.
    pub game: String,
}

/// The parsed name list.
#[derive(Clone, Debug)]
pub struct DeclList {
    pub commit: String,
    pub decls: Vec<Decl>,
    /// Name -> why this game has no such system.
    pub no_system: BTreeMap<String, String>,
    /// Names that exist only as a documented default (no real state behind them). They stay in
    /// the denominator but never count as present.
    pub stubs: BTreeSet<String>,
}

impl DeclList {
    pub fn parse(text: &str) -> Result<Self, String> {
        let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let commit = v["decl_commit"]
            .as_str()
            .ok_or("decl_commit missing")?
            .to_owned();
        let mut decls = Vec::new();
        for row in v["names"].as_array().ok_or("names missing")? {
            let f = |i: usize| row[i].as_str().map(str::to_owned).ok_or("bad names row");
            decls.push(Decl {
                name: f(0)?,
                side: f(1)?,
                game: f(2)?,
            });
        }
        let mut no_system = BTreeMap::new();
        if let Some(m) = v["no_system"].as_object() {
            for (k, why) in m {
                no_system.insert(k.clone(), why.as_str().unwrap_or("").to_owned());
            }
        }
        let stubs = v["stubs"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        Ok(Self {
            commit,
            decls,
            no_system,
            stubs,
        })
    }

    /// Names that count for this game (`all` or `gta5`, not marked "no such system").
    pub fn counted(&self) -> impl Iterator<Item = &Decl> {
        self.decls.iter().filter(|d| {
            (d.game == "all" || d.game == "gta5") && !self.no_system.contains_key(&d.name)
        })
    }
}

/// Every identifier that appears in the scanned code.
pub fn scan_identifiers(repo_root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut stack: Vec<PathBuf> = SCAN_ROOTS.iter().map(|r| repo_root.join(r)).collect();
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            let fname = entry.file_name().to_string_lossy().into_owned();
            if ft.is_dir() {
                if !SKIP_DIRS.contains(&fname.as_str()) {
                    stack.push(path);
                }
            } else if ft.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| SCAN_EXTS.contains(&e))
                && entry
                    .metadata()
                    .map(|m| m.len() <= MAX_FILE_BYTES)
                    .unwrap_or(false)
                && let Ok(text) = fs::read_to_string(&path)
            {
                for tok in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
                    if tok.len() > 2 && tok.as_bytes()[0].is_ascii_uppercase() {
                        out.insert(tok.to_owned());
                    }
                }
            }
        }
    }
    out
}

/// Counts per side and the sorted lists.
#[derive(Clone, Debug, Default)]
pub struct ParityScore {
    /// side -> (present, counted)
    pub per_side: BTreeMap<String, (u32, u32)>,
    pub present: BTreeSet<String>,
    pub missing: BTreeSet<String>,
    pub no_system: usize,
    pub other_games: usize,
}

impl ParityScore {
    pub fn totals(&self) -> (u32, u32) {
        self.per_side
            .values()
            .fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    }
    /// Present share in per mille.
    pub fn permille(&self) -> u32 {
        let (p, t) = self.totals();
        if t == 0 {
            0
        } else {
            (u64::from(p) * 1000 / u64::from(t)) as u32
        }
    }
}

pub fn score(list: &DeclList, idents: &BTreeSet<String>) -> ParityScore {
    let mut s = ParityScore {
        no_system: list.no_system.len(),
        other_games: list
            .decls
            .iter()
            .filter(|d| d.game != "all" && d.game != "gta5")
            .count(),
        ..Default::default()
    };
    for d in list.counted() {
        let e = s.per_side.entry(d.side.clone()).or_default();
        e.1 += 1;
        if idents.contains(&d.name) && !list.stubs.contains(&d.name) {
            e.0 += 1;
            s.present.insert(d.name.clone());
        } else {
            s.missing.insert(d.name.clone());
        }
    }
    s
}

/// The generated block of `docs/FIVEM_READINESS.md` (between the parity markers).
pub fn render_markdown(
    list: &DeclList,
    s: &ParityScore,
    corpus_permille: u32,
    corpus_baseline: u32,
) -> String {
    let (p, t) = s.totals();
    let mut o = String::new();
    o.push_str("| Measure | Now | Floor (a test fails below it) |\n|---|---|---|\n");
    o.push_str(&format!(
        "| FiveM's own API names present | {p} of {t} ({}.{}%) | {} names that must stay |\n",
        s.permille() / 10,
        s.permille() % 10,
        s.present.len()
    ));
    for (side, (sp, st)) in &s.per_side {
        o.push_str(&format!("| &nbsp;&nbsp;{side} | {sp} of {st} | |\n"));
    }
    o.push_str(&format!(
        "| Game natives called by 41 popular resources, mapped | {}.{}% | {}.{}% |\n",
        corpus_permille / 10,
        corpus_permille % 10,
        corpus_baseline / 10,
        corpus_baseline % 10
    ));
    o.push_str(&format!(
        "\nNames come from FiveM's public declaration folder at `{}`; {} names tagged for other games and {} marked \"no such system in this game\" are left out. \"Present\" means the name exists in this repository's runtime, resources or SDK; a few are documented stubs.\n",
        list.commit, s.other_games, s.no_system
    ));
    o
}
