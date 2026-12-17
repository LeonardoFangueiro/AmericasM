#!/usr/bin/env bash
# Fails when a commit message, a commit author or a pull request title/body carries an AI
# attribution or a name that must not appear in this repository (docs/GATE.md, rule R9).
#
#   tools/ci/check-traces.sh <git range>      e.g. origin/dev..HEAD, or a single commit sha
#
# Optional environment:
#   PR_TITLE, PR_BODY      pull request text to check as well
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

case "$range" in
  *..*) git log --format='commit %h%nauthor %an <%ae>%ncommitter %cn <%ce>%n%B' "$range" > "$tmp" ;;
  *)    git log -1 --format='commit %h%nauthor %an <%ae>%ncommitter %cn <%ce>%n%B' "$range" > "$tmp" ;;
esac
if [ -n "${PR_TITLE:-}${PR_BODY:-}" ]; then
  printf 'pull request\n%s\n%s\n' "${PR_TITLE:-}" "${PR_BODY:-}" >> "$tmp"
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
echo "No AI attribution or forbidden names in $range."
