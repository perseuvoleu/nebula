#!/usr/bin/env bash
# Claude SessionStart hook: gives every root agent a Nebula Home card. Never fails the session.
[ -n "${NEBULA_CARD_ID:-}" ] && exit 0

[ -f "$HOME/.config/nebula-home.env" ] && . "$HOME/.config/nebula-home.env" 2>/dev/null
api="${NH_API_URL:-http://127.0.0.1:4310}"
auth=()
[ -n "${NH_API_TOKEN:-}" ] && auth=(-H "Authorization: Bearer $NH_API_TOKEN")
curl -fsS -m 1 "${auth[@]}" "$api/api/v1/health" >/dev/null 2>&1 || exit 0

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
if command -v nh >/dev/null 2>&1; then nh=(nh)
elif command -v bun >/dev/null 2>&1; then nh=(bun "$here/../cli/src/nh.ts")
else exit 0; fi

out="$(NH_TIMEOUT_MS=3000 "${nh[@]}" card ensure --field card.id,card.number 2>/dev/null)" || exit 0
id="${out%%$'\t'*}"
num="${out#*$'\t'}"
[ -n "$id" ] || exit 0

[ -n "${CLAUDE_ENV_FILE:-}" ] && echo "export NEBULA_CARD_ID=$id" >>"$CLAUDE_ENV_FILE"
echo "Nebula Home card #$num ($id). nh commands default to it; see web/hooks/home-agent.md."
exit 0
