#!/bin/sh
# Mints a one-off, preauthorized, tagged, short-lived Tailscale auth key from an
# OAuth client and prints only the key. nebula host add runs it (embedded).
#
#   ts-mint-authkey.sh <client-file> <tag:a,tag:b> [expiry-seconds, default 600]
#
# <client-file> holds TS_OAUTH_CLIENT_ID=… and TS_OAUTH_CLIENT_SECRET=… lines;
# the client needs the auth_keys scope and owns the tags.
# API (checked 2026-12-12):
#   token: POST https://api.tailscale.com/api/v2/oauth/token
#          https://tailscale.com/docs/features/oauth-clients
#   key:   POST https://api.tailscale.com/api/v2/tailnet/-/keys
#          https://tailscale.com/api#tag/keys/POST/tailnet/{tailnet}/keys
# Secrets reach curl through --config on stdin, never through argv.
set -eu

file=$1
tags=$2
expiry=${3:-600}
api=${TS_API_URL:-https://api.tailscale.com}

id=$(sed -n 's/^TS_OAUTH_CLIENT_ID=//p' "$file")
secret=$(sed -n 's/^TS_OAUTH_CLIENT_SECRET=//p' "$file")
if [ -z "$id" ] || [ -z "$secret" ]; then
  echo "ts-mint-authkey: $file needs TS_OAUTH_CLIENT_ID= and TS_OAUTH_CLIENT_SECRET= lines" >&2
  exit 2
fi

token=$(printf 'data-urlencode = "client_id=%s"\ndata-urlencode = "client_secret=%s"\n' "$id" "$secret" |
  curl -fsS --config - "$api/api/v2/oauth/token" |
  sed -n 's/.*"access_token" *: *"\([^"]*\)".*/\1/p')
[ -n "$token" ] || { echo "ts-mint-authkey: no access token from $api" >&2; exit 1; }

json_tags=$(printf '%s' "$tags" | sed 's/[^,][^,]*/"&"/g')
body=$(printf '{"capabilities":{"devices":{"create":{"reusable":false,"ephemeral":false,"preauthorized":true,"tags":[%s]}}},"expirySeconds":%s,"description":"nebula host add"}' "$json_tags" "$expiry")

key=$(printf 'header = "Authorization: Bearer %s"\n' "$token" |
  curl -fsS --config - -H 'Content-Type: application/json' --data-binary "$body" "$api/api/v2/tailnet/-/keys" |
  sed -n 's/.*"key" *: *"\([^"]*\)".*/\1/p')
[ -n "$key" ] || { echo "ts-mint-authkey: no key in the response" >&2; exit 1; }
printf '%s\n' "$key"
