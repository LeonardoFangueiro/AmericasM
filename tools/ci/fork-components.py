#!/usr/bin/env python3
"""Fork-only CI planner (LeonardoFangueiro/AmericasM). Not for the upstream project.

Splits the workspace into components, works out from `cargo metadata` which paths can change
each one (its crates plus every workspace crate they depend on), and decides which CI jobs a
change needs. A changed file that no component claims runs everything.

  fork-components.py plan <base> <head>   -> key=true|false lines for $GITHUB_OUTPUT
  fork-components.py all                  -> every component true
  fork-components.py crates <component> <os>   -> "-p a -p b ..." for that job
  fork-components.py check                -> fails if a workspace crate is missing on an OS
"""
import json, subprocess, sys

# Component -> crates per runner OS. Kept in step with what each OS can build and test:
# client-asi only builds on Windows; the installer's Windows-path tests fail elsewhere.
COMPONENTS = {
    "core": {"linux": "proto aob resources scripting vfs typescript", "windows": "proto aob resources scripting vfs typescript"},
    "scripting": {"linux": "script-lua script-cs script-js script-wasm", "windows": "script-lua script-cs script-js script-wasm script-node"},
    "node": {"linux": "script-node"},
    "server": {"linux": "server webpanel", "windows": "server webpanel"},
    "tools": {"linux": "cli api-docgen diag pcap bench assetconv", "windows": "cli api-docgen diag pcap bench assetconv"},
    "client": {"linux": "nui browser", "windows": "client-asi hook proxy nui browser voice"},
    "installer": {"windows": "installer"},
}
# Crates tested but not linted on an OS: hook and voice hold Windows-only helpers, so clippy
# reports them as dead code elsewhere; their tests still run there.
TEST_ONLY = {("client", "linux"): "voice hook"}
# The macOS workflow runs one job with the same crate list as the upstream macOS job.
MACOS = "proto aob resources scripting script-lua script-cs vfs nui browser server webpanel diag api-docgen cli script-js script-wasm pcap bench"
# Non-crate jobs and extra paths that can change a component's result.
EXTRA = {
    "lint": ["docs/", "sdk/", "dotnet/AmericasM.Runtime/API.g.cs", "tools/gen-api.sh", "tools/ci/", "resources/"],
    "resources": ["resources/"],
    "core": ["resources/"],
    "scripting": ["resources/", "dotnet/", "docs/", "sdk/"],
    "node": ["resources/"],
    "server": ["resources/", "dotnet/", "docs/", "examples/"],
    "tools": ["resources/", "docs/", "sdk/", "examples/", "editors/"],
    "client": ["resources/"],
    "installer": [],
}
GLOBAL = ["Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml", ".cargo/", "clippy.toml", "rustfmt.toml",
          ".github/workflows/ci-fork.yml", ".github/workflows/ci-fork-macos.yml", "tools/ci/fork-components.py"]
# Paths that never affect a build or test.
IGNORED = [".github/workflows/repeat-test.yml", ".github/measure.env", "FORK.md", "README.md", "LICENSE", ".gitignore"]
KEYS = list(COMPONENTS) + ["lint", "resources"]
PREFIX = "americasm-"


def metadata():
    out = subprocess.run(["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
                         check=True, capture_output=True, text=True).stdout
    m = json.loads(out)
    root = m["workspace_root"].rstrip("/") + "/"
    pk = {p["name"]: p for p in m["packages"]}
    dirs = {n: p["manifest_path"][len(root):].rsplit("/", 1)[0] + "/" for n, p in pk.items()}
    deps = {n: {d["name"] for d in p["dependencies"] if d["name"] in pk} for n, p in pk.items()}
    return dirs, deps


def closure(names, deps):
    seen, todo = set(), list(names)
    while todo:
        n = todo.pop()
        if n not in seen:
            seen.add(n)
            todo.extend(deps.get(n, ()))
    return seen


def triggers(dirs, deps):
    t = {}
    for comp in KEYS:
        crates = set()
        for os_name, crate_list in COMPONENTS.get(comp, {}).items():
            crates |= {PREFIX + c for c in (crate_list + " " + TEST_ONLY.get((comp, os_name), "")).split()}
        if comp == "resources":
            crates |= {PREFIX + "cli"}
        paths = {dirs[c] for c in closure(crates, deps)}
        t[comp] = sorted(paths | set(EXTRA.get(comp, [])) | set(GLOBAL))
    return t


def match(path, prefixes):
    return any(path == p or (p.endswith("/") and path.startswith(p)) for p in prefixes)


def plan(base, head):
    dirs, deps = metadata()
    t = triggers(dirs, deps)
    files = subprocess.run(["git", "diff", "--name-only", f"{base}...{head}"], check=True,
                           capture_output=True, text=True).stdout.split()
    run = {k: False for k in KEYS}
    for f in files:
        if match(f, IGNORED):
            continue
        hit = [k for k in KEYS if match(f, t[k])]
        if not hit:  # nobody claims it: run everything
            print(f"unclaimed path {f}: running every job", file=sys.stderr)
            return {k: True for k in KEYS}
        for k in hit:
            run[k] = True
    return run


def check():
    dirs, _ = metadata()
    ws = {n[len(PREFIX):] for n in dirs}
    ok = True
    for os_name in ("linux", "windows"):
        covered = set()
        for comp, per_os in COMPONENTS.items():
            covered |= set(per_os.get(os_name, "").split())
            covered |= set(TEST_ONLY.get((comp, os_name), "").split())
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
        # crates <component> <os> [clippy|test]
        comp, os_name = sys.argv[2], sys.argv[3]
        mode = sys.argv[4] if len(sys.argv) > 4 else "test"
        names = MACOS if comp == "macos" else COMPONENTS[comp].get(os_name, "")
        if mode == "test":
            names += " " + TEST_ONLY.get((comp, os_name), "")
        print(" ".join(f"-p {PREFIX}{c}" for c in names.split()))
    elif cmd == "triggers":
        print(json.dumps(triggers(*metadata()), indent=1))
    elif cmd == "check":
        sys.exit(0 if check() else 1)
