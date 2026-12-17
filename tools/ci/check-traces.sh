#!/usr/bin/env bash
# Fails when one of the owner's commits, or the owner's pull request, carries an AI attribution
# or a name that must not appear in this repository (docs/GATE.md, rule R9). Contributors'
# own commits and pull requests are not checked: their co-author lines are their business.
# A commit made under an AI tool's own identity (noreply@anthropic.com) is always checked.
#
#   tools/ci/check-traces.sh <git range>      e.g. origin/dev..HEAD, or a single commit sha
#
# Optional environment:
#   OWNER                  regex for the owner's git name/email and GitHub login (default Vonsek)
#   PR_TITLE, PR_BODY      pull request text, checked when PR_AUTHOR matches OWNER
#   PR_AUTHOR              GitHub login of whoever opened the pull request
#   EXTRA_FORBIDDEN        more forbidden words, comma separated (kept in a repository secret,
#                          so the words themselves never appear in the repository)
set -eu

range="${1:?usage: check-traces.sh <git range>}"
patterns='co-authored-by:.*(claude|anthropic|chatgpt|openai|copilot|gemini|codex)
generated (with|by) (\[)?(claude|chatgpt|copilot|gemini|codex|ai\b)
claude\.ai/
claude\.com/
claude-session:
noreply@anthropic\.com
requested by
🤖'

tmp="$(mktemp)"
trap 'rm -f "$tmp" "$tmp.p"' EXIT

printf '%s\n' "$patterns" > "$tmp.p"
if [ -n "${EXTRA_FORBIDDEN:-}" ]; then
  printf '%s\n' "$EXTRA_FORBIDDEN" | tr ',' '\n' | sed 's/^ *//; s/ *$//' | grep -v '^$' >> "$tmp.p" || true
fi

owner="${OWNER:-Vonsek}"
case "$range" in
  *..*) list="$(git log --format='%H%x09%an <%ae>%x09%cn <%ce>' "$range")" ;;
  *)    list="$(git log -1 --format='%H%x09%an <%ae>%x09%cn <%ce>' "$range")" ;;
esac
checked=0
: > "$tmp"
while IFS="$(printf '\t')" read -r sha author committer; do
  [ -n "$sha" ] || continue
  if printf '%s' "$author" | grep -qiE "$owner" \
    || printf '%s\n%s' "$author" "$committer" | grep -qi 'noreply@anthropic\.com'; then
    git log -1 --format='commit %h%nauthor %an <%ae>%ncommitter %cn <%ce>%n%B' "$sha" >> "$tmp"
    checked=$((checked + 1))
  fi
done <<LIST
$list
LIST
if [ -n "${PR_TITLE:-}${PR_BODY:-}" ] && printf '%s' "${PR_AUTHOR:-}" | grep -qiE "^($owner)$"; then
  printf 'pull request\n%s\n%s\n' "${PR_TITLE:-}" "${PR_BODY:-}" >> "$tmp"
  checked=$((checked + 1))
fi

lines="$(grep -inE -f "$tmp.p" "$tmp" | cut -d: -f1 || true)"
if [ -n "$lines" ]; then
  echo "Commit or pull request text carries an AI attribution or a forbidden name. Remove these lines:"
  # The offending lines with the commit they belong to (never the secret word list itself).
  awk -v want=" $(echo $lines) " '
    /^commit / { c = $2 }
    /^pull request$/ { c = "pull request" }
    index(want, " " NR " ") { print "  " c ": " $0 }
  ' "$tmp"
  exit 1
fi
echo "No AI attribution or forbidden names in $range ($checked owner commit(s) or PR text checked)."
