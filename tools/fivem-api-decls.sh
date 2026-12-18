#!/usr/bin/env sh
# Refreshes tools/americasm-cli/tests/fixtures/fivem-api.json: the NAMES of the natives FiveM adds
# on top of the game (the "CFX" namespace), with their side (client/server/shared) and game tag.
# Only derived data is kept (names, sides, game tags), no declaration text and no FiveM code.
# The declarations are read from a pinned commit of the public declaration folder into a temp dir.
#   tools/fivem-api-decls.sh            refresh the name list, keep the stored baseline
# The hand-written "no_system" and "stubs" maps (name -> reason) of the existing fixture are kept as they are.
# The baseline (fivem-api-baseline.txt: names that must stay present) is raised by the parity test with
#   UPDATE_PARITY=1 cargo test -p americasm-cli --test parity_tests
set -eu
cd "$(dirname "$0")/.."
root=$(pwd)
fixture="$root/tools/americasm-cli/tests/fixtures/fivem-api.json"
COMMIT=7ed0acb0
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
git clone -q --depth 1 --filter=blob:none --sparse https://github.com/citizenfx/fivem.git "$tmp/fx" 2>/dev/null \
  || { echo "clone failed" >&2; exit 1; }
git -C "$tmp/fx" sparse-checkout set ext/native-decls
git -C "$tmp/fx" fetch -q --depth 1 origin "$COMMIT" 2>/dev/null || true
git -C "$tmp/fx" checkout -q "$COMMIT" 2>/dev/null || echo "note: pinned commit not found, using the default branch head" >&2
cd "$tmp/fx/ext/native-decls"
# one line per declaration: Name side game   (game = all when the file has no game: tag)
find . -name '*.md' | sort | while read -r f; do
  awk -v n="$(basename "$f" .md)" '
    NR==1 && $0!="---" {exit}
    /^---$/ {d++; if (d==2) {print n, a, (g==""?"all":g); exit} next}
    /^apiset:/ {a=$2} /^game:/ {g=$2}' "$f"
done | sort -u > "$tmp/names.txt"
# keep a top-level map of the old fixture verbatim (default: an empty one)
keep_map() {
  key=$1
  block=""
  if [ -f "$fixture" ]; then
    block=$(awk -v k="  \"$key\":" 'index($0,k)==1 { print; if ($0 !~ /[\[{]$/) exit; f=1; next }
      f { print; if ($0 ~ /^  [\]}],?$/) exit }' "$fixture")
  fi
  if [ -n "$block" ]; then
    # the last line of a block must end with a comma (more keys follow)
    printf '%s\n' "$block" | sed '$ s/,*$/,/'
  else
    printf '  "%s": {},\n' "$key"
  fi
}
{
  printf '{\n  "about": "Names of the FiveM CFX natives (derived list, no declaration text). Refresh with tools/fivem-api-decls.sh.",\n'
  printf '  "decl_commit": "%s",\n' "$COMMIT"
  keep_map no_system
  keep_map stubs
  printf '  "names": [\n'
  awk '{printf "%s    [\"%s\",\"%s\",\"%s\"]", (NR>1?",\n":""), $1,$2,$3} END{print ""}' "$tmp/names.txt"
  printf '  ]\n}\n'
} > "$tmp/out.json"
mv "$tmp/out.json" "$fixture"
echo "wrote $fixture ($(wc -l < "$tmp/names.txt") names)"
