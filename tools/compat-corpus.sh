#!/usr/bin/env sh
# Refreshes tools/americasm-cli/tests/fixtures/fivem-corpus.json: the names a fixed set of popular
# FiveM resources call, per side, measured with `americasm-cli import-fivem --report --json`.
# Each repo is cloned at a pinned commit into a temp folder; only derived data (names, sides,
# counts) is kept, no third-party code. The stored baseline becomes the current mapped share, so
# run this after a change that maps more natives, never to hide a drop.
#   tools/compat-corpus.sh            refresh the fixture
#   tools/compat-corpus.sh --keep     refresh the names but keep the stored baseline
set -eu
cd "$(dirname "$0")/.."
root=$(pwd)
fixture="$root/tools/americasm-cli/tests/fixtures/fivem-corpus.json"
keep=0
[ "${1:-}" = "--keep" ] && keep=1
CORPUS="
AvarianKnight/pma-voice@6c9d96e
CommunityOx/ox_lib@a8bf225
InZidiuZ/LegacyFuel@a168ec5
Project-Sloth/ps-dispatch@d488316
Project-Sloth/ps-housing@eaba693
Qbox-project/qbx_ambulancejob@0c2ca3c
Qbox-project/qbx_core@5e43f63
Qbox-project/qbx_garages@3dcd903
Qbox-project/qbx_hud@bda039d
Qbox-project/qbx_police@7fa438f
Qbox-project/qbx_smallresources@2d295d2
Qbox-project/qbx_spawn@4165493
Qbox-project/qbx_vehiclekeys@898783c
Qbox-project/qbx_vehicleshop@9502c64
citizenfx/cfx-server-data@bb4991a
esx-framework/esx_core@03c3fc7
iLLeniumStudios/illenium-appearance@1b003ec
mkafrin/PolyZone@0f90030
overextended/ox_doorlock@553e85d
overextended/ox_fuel@84f93ba
overextended/ox_inventory@770e5b1
overextended/ox_lib@7c49627
overextended/ox_target@986d4d6
overextended/oxmysql@29dd142
pedr0fontoura/fivem-appearance@b06da32
qbcore-framework/qb-ambulancejob@19bb190
qbcore-framework/qb-banking@b2dee4e
qbcore-framework/qb-clothing@8cca400
qbcore-framework/qb-core@9b3cddc
qbcore-framework/qb-garages@f22a09f
qbcore-framework/qb-hud@65d102a
qbcore-framework/qb-input@379f8b7
qbcore-framework/qb-inventory@dc3d07f
qbcore-framework/qb-menu@d82abee
qbcore-framework/qb-multicharacter@85a03c4
qbcore-framework/qb-policejob@3ad3d19
qbcore-framework/qb-smallresources@e69a957
qbcore-framework/qb-spawn@0cb18b1
qbcore-framework/qb-target@a3ea78b
qbcore-framework/qb-vehiclekeys@36b54c2
qbcore-framework/qb-vehicleshop@e865297
"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cargo build -q --locked -p americasm-cli
cli="${CARGO_TARGET_DIR:-$root/target}/debug/americasm-cli"
for entry in $CORPUS; do
    repo=${entry%@*}
    commit=${entry#*@}
    name=${repo#*/}
    dir="$tmp/$(echo "$repo" | tr / _)"
    mkdir -p "$dir"
    git clone -q --filter=blob:none --no-checkout "https://github.com/$repo.git" "$dir/$name"
    git -C "$dir/$name" checkout -q "$commit"
    "$cli" import-fivem "$dir/$name" --dry-run --report --json \
        --compat "$root/resources/americasm-compat-fivem" > "$dir/report.json" || true
    printf '%s\t%s\t%s\n' "$repo" "$commit" "$dir/report.json" >> "$tmp/list.tsv"
done
python3 -I - "$tmp/list.tsv" "$fixture" "$keep" <<'PY'
import json, sys
list_path, fixture, keep = sys.argv[1], sys.argv[2], sys.argv[3] == "1"
resources, mapped, total, rows = [], 0, 0, []
for line in open(list_path):
    repo, commit, path = line.rstrip("\n").split("\t")
    try:
        report = json.load(open(path))
    except ValueError:
        continue
    for r in report.get("resources", []):
        if r.get("error"):
            continue
        resources.append({"repo": repo, "commit": commit, "resource": r["resource"], "calls": r["calls"]})
        mapped += r["mapped"]
        total += r["called"]
        n = r["called"]
        pct = lambda k: k * 100 // n if n else 100
        rows.append("| %s | %s | %d%% | %d%% | %d |" % (repo, r["resource"], pct(r["mapped"]),
                    pct(r["mapped"] + r["raw"]), r["missing"]))
baseline = mapped * 1000 // total if total else 1000
if keep:
    try:
        baseline = json.load(open(fixture))["baseline_mapped_permille"]
    except (OSError, ValueError, KeyError):
        pass
out = {
    "about": "Names popular FiveM resources call (derived data, no code). Refresh: tools/compat-corpus.sh",
    "baseline_mapped_permille": baseline,
    "resources": resources,
}
with open(fixture, "w") as f:
    f.write("{\n")
    f.write('  "about": %s,\n' % json.dumps(out["about"]))
    f.write('  "baseline_mapped_permille": %d,\n' % baseline)
    f.write('  "resources": [\n')
    for i, r in enumerate(resources):
        calls = ",\n      ".join(json.dumps(c) for c in r["calls"])
        f.write('    {"repo": %s, "commit": %s, "resource": %s, "calls": [\n      %s\n    ]}%s\n' % (
            json.dumps(r["repo"]), json.dumps(r["commit"]), json.dumps(r["resource"]), calls,
            "," if i + 1 < len(resources) else ""))
    f.write("  ]\n}\n")
print("| Repository | Resource | Mapped | Mapped + raw | Missing names |")
print("|---|---|---|---|---|")
print("\n".join(rows))
print(f"{len(resources)} resources, {mapped} of {total} names mapped ({baseline} per mille baseline)")
PY
