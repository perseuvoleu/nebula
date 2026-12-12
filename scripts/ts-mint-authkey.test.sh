#!/bin/sh
set -eu

script="$(cd "$(dirname "$0")" && pwd)/ts-mint-authkey.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
failures=0

fail() {
  echo "FAIL: $1" >&2
  failures=$((failures + 1))
}

mkdir -p "$tmp/stubs"
cat >"$tmp/stubs/curl" <<'EOF'
#!/bin/sh
printf '%s\n' "$*" >>"$CALLS/argv"
config=
prev=
for a in "$@"; do
  [ "$prev" = --config ] && [ "$a" = - ] && config=$(cat)
  prev=$a
done
printf '%s\n' "$config" >>"$CALLS/stdin"
case "$*" in
*oauth/token*) printf '{"access_token":"tskey-api-ACCESS42","token_type":"Bearer","expires_in":3600}' ;;
*tailnet/-/keys*) printf '{\n  "id": "k123",\n  "key": "tskey-auth-MINTED99",\n  "expires": "2026-12-12T12:00:00Z"\n}\n' ;;
*) exit 22 ;;
esac
EOF
chmod +x "$tmp/stubs/curl"

printf 'TS_OAUTH_CLIENT_ID=client-ID7\nTS_OAUTH_CLIENT_SECRET=tskey-client-SECRET5\n' >"$tmp/client"
CALLS="$tmp" PATH="$tmp/stubs:$PATH" sh "$script" "$tmp/client" tag:server,tag:ci >"$tmp/out"

[ "$(cat "$tmp/out")" = tskey-auth-MINTED99 ] || fail "prints only the minted key, got: $(cat "$tmp/out")"
for secret in SECRET5 ACCESS42 client-ID7; do
  grep -q "$secret" "$tmp/argv" && fail "$secret visible in curl argv"
done
grep -q 'client_secret=tskey-client-SECRET5' "$tmp/stdin" || fail "client secret not sent through curl config"
grep -q 'Bearer tskey-api-ACCESS42' "$tmp/stdin" || fail "access token not sent through curl config"
body=$(grep 'tailnet/-/keys' "$tmp/argv")
case "$body" in
*'"preauthorized":true'*'"tags":["tag:server","tag:ci"]'*'"expirySeconds":600'*) ;;
*) fail "key request body: $body" ;;
esac
case "$body" in *'"reusable":false'*'"ephemeral":false'*) ;; *) fail "key must be one-off and non-ephemeral: $body" ;; esac

printf 'TS_OAUTH_CLIENT_ID=x\n' >"$tmp/partial"
if CALLS="$tmp" PATH="$tmp/stubs:$PATH" sh "$script" "$tmp/partial" tag:server >/dev/null 2>&1; then
  fail "a client file without a secret must fail"
fi

[ "$failures" -eq 0 ] || exit 1
echo "ts-mint-authkey: ok"
