#!/usr/bin/env python3
"""Fork-only: fail when a change leaves unformatted Rust in the lines it touched.

The upstream tree is not fully rustfmt-clean, so `cargo fmt --check` would fail on every change.
This checks only the lines a change adds or modifies (and whole new files), using the repository
rustfmt.toml. Usage: fmt-changed.py <base> <head> [<upstream>]
With <upstream> (the upstream dev), lines the head shares with upstream are not ours: a sync
merge brings upstream's own formatting and is not judged on it.
"""
import os, re, subprocess, sys

base, head = sys.argv[1], sys.argv[2]
upstream = sys.argv[3] if len(sys.argv) > 3 else None


def git(*args):
    return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout


files = [f for f in git("diff", "--no-renames", "--name-only", "--diff-filter=AM", f"{base}...{head}", "--", "*.rs").split()
         if os.path.exists(f)]
if not files:
    print("no Rust files changed")
    sys.exit(0)

changed = {}
for f in files:
    lines = set()
    for m in re.finditer(r"^@@ -\S+ \+(\d+)(?:,(\d+))? @@", git("diff", "-U0", "--no-renames", f"{base}...{head}", "--", f), re.M):
        start, count = int(m.group(1)), int(m.group(2) or 1)
        lines.update(range(start, start + max(count, 1)))
    if upstream:
        ours = set()
        for m in re.finditer(r"^@@ -\S+ \+(\d+)(?:,(\d+))? @@", git("diff", "-U0", "--no-renames", upstream, head, "--", f), re.M):
            start, count = int(m.group(1)), int(m.group(2) or 1)
            ours.update(range(start, start + max(count, 1)))
        lines &= ours
    changed[f] = lines

out = subprocess.run(["rustfmt", "--edition", "2024", "--check", *files], capture_output=True, text=True).stdout
root = os.getcwd() + "/"
bad = []
block = None
for line in out.splitlines():
    m = re.match(r"^Diff in (.+?):(\d+):$", line)
    if m:
        path = m.group(1)[len(root):] if m.group(1).startswith(root) else m.group(1)
        block = {"file": path, "line": int(m.group(2)), "text": [line], "hits": set()}
        cur = block["line"]
        bad.append(block)
        continue
    if block is None:
        continue
    block["text"].append(line)
    if line.startswith("+"):
        if cur in changed.get(block["file"], ()) or cur - 1 in changed.get(block["file"], ()):
            block["hits"].add(cur)
        continue
    if line.startswith("-") and cur in changed.get(block["file"], ()):
        block["hits"].add(cur)
    cur += 1

violations = [b for b in bad if b["hits"]]
for b in violations:
    print("\n".join(b["text"]))
print(f"{len(files)} changed Rust files, {len(bad)} rustfmt hunks in them, {len(violations)} touching changed lines")
sys.exit(1 if violations else 0)
