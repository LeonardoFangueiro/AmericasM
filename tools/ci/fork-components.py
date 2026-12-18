#!/usr/bin/env python3
"""Fork-only CI planner (LeonardoFangueiro/AmericasM). Not for the upstream project.

Splits the workspace into components and decides which CI jobs a change needs.
A component's trigger paths are, for every crate in it and every workspace crate those depend on:
  - the crate directory;
  - files it compiles in from outside that directory (`include_str!` / `include_bytes!`), found by
    scanning its sources on every run;
  - every shared top-level path (SHARED) when its sources read the repository root at run time
    (`CARGO_MANIFEST_DIR` joined with `..`).
A changed path that no component claims runs everything.

  fork-components.py plan <base> <head>        -> key=true|false lines for $GITHUB_OUTPUT
  fork-components.py all                       -> every component true
  fork-components.py crates <comp> <os> [clippy|test]
  fork-components.py triggers                  -> JSON of trigger paths per component
  fork-components.py check                     -> fails if a workspace crate is missing on an OS
"""
import json, os, re, subprocess, sys

COMPONENTS = {
    "core": {"linux": "proto aob resources scripting vfs typescript", "windows": "proto aob resources scripting vfs typescript"},
    "scripting": {"linux": "script-lua script-cs script-js script-wasm script-qjs", "windows": "script-lua script-cs script-js script-wasm script-qjs script-node"},
    "node": {"linux": "script-node"},
    "server": {"linux": "server webpanel", "windows": "server webpanel"},
    "tools": {"linux": "cli api-docgen diag pcap bench assetconv", "windows": "cli api-docgen diag pcap bench assetconv"},
    "client": {"linux": "nui browser", "windows": "client-asi hook proxy nui browser voice"},
    "installer": {"windows": "installer"},
}
# Tested but not linted on that OS: hook and voice hold Windows-only helpers, so clippy reports
# them as dead code elsewhere; their tests still run there.
TEST_ONLY = {("client", "linux"): "voice hook"}
# The macOS workflow runs one job with the same crate list as the upstream macOS job.
MACOS = "proto aob resources scripting script-lua script-cs vfs nui browser server webpanel diag api-docgen cli script-js script-wasm pcap bench"
# Top-level paths shared by many crates' tests and builds.
SHARED = ["resources/", "docs/", "sdk/", "examples/", "templates/", "assets/", "dotnet/", "editors/",
          "README.md", "server.example.toml", "server.example.cfg", "americasm-signatures.toml"]
# gen-api reads the engine tables: run it whenever these crates may change.
GEN_API_FROM = ["scripting", "server", "tools", "core"]
GLOBAL = ["Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", ".cargo/", "clippy.toml", "rustfmt.toml",
          ".github/workflows/ci-fork.yml", ".github/workflows/fork-component.yml", "tools/ci/fork-components.py", "tools/ci/fmt-changed.py"]
# Never affects a build or a test.
IGNORED = [".github/workflows/repeat-test.yml", ".github/workflows/ci-fork-macos.yml", ".github/workflows/nightly-fork.yml", ".github/measure.env",
           "FORK.md", "LICENSE", ".gitignore"]
LINT_PATHS = ["docs/", "sdk/", "dotnet/AmericasM.Runtime/API.g.cs", "tools/gen-api.sh", "tools/ci/", "resources/"]
RESOURCES_PATHS = ["resources/"]
KEYS = list(COMPONENTS) + ["lint", "resources"]
PREFIX = "americasm-"
INCLUDE = re.compile(r'include_(?:str|bytes)!\(\s*"([^"]+)"')
ESCAPE = re.compile(r'CARGO_MANIFEST_DIR[^;]{0,200}?(?:"\.\./|"\.\."|\.\./)')


def metadata():
    out = subprocess.run(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
                         check=True, capture_output=True, text=True).stdout
    m = json.loads(out)
    root = m["workspace_root"].rstrip("/") + "/"
    pk = {p["name"]: p for p in m["packages"]}
    dirs = {n: p["manifest_path"][len(root):].rsplit("/", 1)[0] + "/" for n, p in pk.items()}
    deps = {n: {d["name"] for d in p["dependencies"] if d["name"] in pk} for n, p in pk.items()}
    return root, dirs, deps


def crate_reads(root, crate_dir):
    """Paths outside crate_dir that the crate compiles in, plus SHARED if it reads the repo root."""
    reads, escapes = set(), False
    for base, _, files in os.walk(root + crate_dir):
        if "/target" in base:
            continue
        for f in files:
            if not f.endswith(".rs"):
                continue
            src = open(os.path.join(base, f), encoding="utf-8", errors="replace").read()
            for rel in INCLUDE.findall(src):
                if rel.startswith("/") or "OUT_DIR" in rel:
                    continue
                path = os.path.normpath(os.path.join(base, rel))
                if path.startswith(root):
                    path = path[len(root):]
                    if not path.startswith(crate_dir):
                        reads.add(path)
            if ESCAPE.search(src):
                escapes = True
    return reads | (set(SHARED) if escapes else set())


def closure(names, deps):
    seen, todo = set(), list(names)
    while todo:
        n = todo.pop()
        if n not in seen:
            seen.add(n)
            todo.extend(deps.get(n, ()))
    return seen


def triggers():
    root, dirs, deps = metadata()
    cache = {}
    t = {}
    for comp in KEYS:
        crates = set()
        for os_name, names in COMPONENTS.get(comp, {}).items():
            crates |= {PREFIX + c for c in (names + " " + TEST_ONLY.get((comp, os_name), "")).split()}
        if comp in ("resources", "lint"):
            crates |= {PREFIX + "cli"} if comp == "resources" else set()
        paths = set(GLOBAL)
        for c in closure(crates, deps):
            paths.add(dirs[c])
            if c not in cache:
                cache[c] = crate_reads(root, dirs[c])
            paths |= cache[c]
        if comp == "lint":
            paths |= set(LINT_PATHS)
        if comp == "resources":
            paths |= set(RESOURCES_PATHS)
        t[comp] = sorted(paths)
    return t


def match(path, prefixes):
    return any(path == p or (p.endswith("/") and path.startswith(p)) for p in prefixes)


def plan(base, head):
    t = triggers()
    files = subprocess.run(["git", "diff", "--no-renames", "--name-only", f"{base}...{head}"], check=True,
                           capture_output=True, text=True).stdout.split()
    run = {k: False for k in KEYS}
    for f in files:
        if match(f, IGNORED):
            continue
        hit = [k for k in KEYS if match(f, t[k])]
        if not hit:
            print(f"unclaimed path {f}: running every job", file=sys.stderr)
            return {k: True for k in KEYS}
        for k in hit:
            run[k] = True
    if any(run[k] for k in GEN_API_FROM):
        run["lint"] = True
    return run


def check():
    _, dirs, _ = metadata()
    ws = {n[len(PREFIX):] for n in dirs}
    ok = True
    for os_name in ("linux", "windows"):
        covered = set()
        for comp, per_os in COMPONENTS.items():
            covered |= set(per_os.get(os_name, "").split()) | set(TEST_ONLY.get((comp, os_name), "").split())
        missing = sorted(ws - covered - ({"client-asi", "installer", "proxy"} if os_name == "linux" else set()))
        unknown = sorted(covered - ws)
        print(f"{os_name}: {len(covered)} crates; missing={missing} unknown={unknown}")
        ok &= not missing and not unknown
    mac_unknown = sorted(set(MACOS.split()) - ws)
    print(f"macos: {len(MACOS.split())} crates; unknown={mac_unknown}")
    return ok and not mac_unknown


if __name__ == "__main__":
    cmd = sys.argv[1]
    if cmd == "plan":
        for k, v in plan(sys.argv[2], sys.argv[3]).items():
            print(f"{k}={'true' if v else 'false'}")
    elif cmd == "all":
        for k in KEYS:
            print(f"{k}=true")
    elif cmd == "crates":
        comp, os_name = sys.argv[2], sys.argv[3]
        mode = sys.argv[4] if len(sys.argv) > 4 else "test"
        names = MACOS if comp == "macos" else COMPONENTS[comp].get(os_name, "")
        if mode == "test":
            names += " " + TEST_ONLY.get((comp, os_name), "")
        out = " ".join(f"-p {PREFIX}{c}" for c in names.split())
        if not out:
            sys.exit(f"no crates for {comp} on {os_name}")
        print(out)
    elif cmd == "triggers":
        print(json.dumps(triggers(), indent=1))
    elif cmd == "check":
        sys.exit(0 if check() else 1)
    else:
        sys.exit(f"unknown command {cmd}")
