#!/usr/bin/env bash
set -u

here=$(cd "$(dirname "$0")" && pwd)
lint=$here/check-binds.sh
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failures=0

unset INFISICAL_BIND INFISICAL_PORT BIND

expect() {
  local name=$1 want=$2 out got
  shift 2
  out=$("$lint" "$@" 2>&1)
  got=$?
  if [ "$got" -ne "$want" ]; then
    failures=$((failures + 1))
    printf 'FAIL %s: exit %s, want %s\n%s\n' "$name" "$got" "$want" "$out"
  else
    printf 'ok   %s\n' "$name"
  fi
}

cat >"$tmp/bare-port.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - "8080:8080"
YAML

cat >"$tmp/single-port.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - "8080"
YAML

cat >"$tmp/wildcard-v4.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - "0.0.0.0:8080:8080"
YAML

cat >"$tmp/wildcard-v6.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - "[::]:8080:8080"
YAML

cat >"$tmp/explicit-public.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - "192.0.2.10:8080:8080"
YAML

cat >"$tmp/env-wildcard.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - "${BIND:-0.0.0.0}:8080:8080"
YAML

cat >"$tmp/env-no-default.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - "${BIND}:8080:8080"
YAML

cat >"$tmp/long-missing-ip.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - target: 8080
        published: 8080
YAML

cat >"$tmp/long-wildcard.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - target: 8080
        published: 8080
        host_ip: 0.0.0.0
YAML

cat >"$tmp/good-loopback.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - "127.0.0.1:8080:8080"
  db:
    image: postgres:16-alpine
YAML

cat >"$tmp/good-tailnet-and-v6.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - "100.64.0.10:8080:8080"
      - "[::1]:8443:8443/tcp"
      - "${INFISICAL_BIND:-127.0.0.1}:${INFISICAL_PORT:-8080}:8080"
YAML

cat >"$tmp/good-long.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
      - target: 8080
        published: 8080
        host_ip: "${INFISICAL_BIND:-127.0.0.1}"
YAML

cat >"$tmp/compact-seq.yml" <<'YAML'
services:
  app:
    image: nginx
    ports:
    - "8080:8080"
YAML

cat >"$tmp/multiline-flow.yml" <<'YAML'
services:
  app:
    image: nginx
    ports: [
      "8080:8080"
    ]
YAML

mkdir -p "$tmp/env-override"
cp "$here/docker-compose.yml" "$tmp/env-override/docker-compose.yml"
cat >"$tmp/env-override/.env" <<'ENV'
ENCRYPTION_KEY=00000000000000000000000000000000
AUTH_SECRET=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=
POSTGRES_PASSWORD=testpassword
INFISICAL_BIND=127.0.0.1
ENV

keys='ENCRYPTION_KEY=00000000000000000000000000000000
AUTH_SECRET=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=
POSTGRES_PASSWORD=testpassword'
printf '%s\nINFISICAL_BIND=0.0.0.0\n' "$keys" >"$tmp/wildcard.env"
printf '%s\nINFISICAL_BIND=192.0.2.10\n' "$keys" >"$tmp/public.env"
printf '%s\nINFISICAL_BIND=127.0.0.1\n' "$keys" >"$tmp/loopback.env"

expect "bare 8080:8080 is rejected" 1 "$tmp/bare-port.yml"
expect "bare 8080 is rejected" 1 "$tmp/single-port.yml"
expect "0.0.0.0 bind is rejected" 1 "$tmp/wildcard-v4.yml"
expect "explicit public 192.0.2.10 bind is rejected" 1 "$tmp/explicit-public.yml"
expect "IPv6 :: wildcard is rejected" 1 "$tmp/wildcard-v6.yml"
expect "env var with 0.0.0.0 default is rejected" 1 "$tmp/env-wildcard.yml"
expect "env var without default is rejected" 1 "$tmp/env-no-default.yml"
expect "long syntax without host_ip is rejected" 1 "$tmp/long-missing-ip.yml"
expect "long syntax with 0.0.0.0 host_ip is rejected" 1 "$tmp/long-wildcard.yml"
expect "compact sequence without host_ip is rejected" 1 "$tmp/compact-seq.yml"
expect "multi-line flow without host_ip is rejected" 1 "$tmp/multiline-flow.yml"
expect "a .env beside the compose file is refused" 1 "$tmp/env-override/docker-compose.yml"
expect "--env-file INFISICAL_BIND=0.0.0.0 is rejected" 1 --env-file "$tmp/wildcard.env" "$here/docker-compose.yml"
expect "--env-file INFISICAL_BIND=192.0.2.10 (not loopback or tailnet) is rejected" 1 --env-file "$tmp/public.env" "$here/docker-compose.yml"
expect "--env-file outside the repo with a loopback bind passes" 0 --env-file "$tmp/loopback.env" "$here/docker-compose.yml"
expect "explicit loopback bind passes" 0 "$tmp/good-loopback.yml"
expect "tailnet, IPv6 loopback, and env loopback default pass" 0 "$tmp/good-tailnet-and-v6.yml"
expect "long syntax with explicit host_ip passes" 0 "$tmp/good-long.yml"
ENCRYPTION_KEY=00000000000000000000000000000000 \
  AUTH_SECRET=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA= \
  POSTGRES_PASSWORD=testpassword \
  expect "shipped compose file passes" 0 "$here/docker-compose.yml"

real_docker=$(command -v docker)
mkdir -p "$tmp/bin"
cat >"$tmp/bin/docker" <<SH
#!/bin/sh
case " \$* " in *" up "*) printf '%s\n' "\$*" >>'$tmp/docker-up.log'; exit 0 ;; esac
exec '$real_docker' "\$@"
SH
chmod +x "$tmp/bin/docker"

up() {
  local name=$1 env_file=$2 want=$3 want_up=$4 out got started=no
  rm -f "$tmp/docker-up.log"
  out=$(PATH="$tmp/bin:$PATH" INFISICAL_ENV_FILE="$env_file" "$here/up.sh" 2>&1)
  got=$?
  grep -q -- "--env-file $env_file -f $here/docker-compose.yml up -d" "$tmp/docker-up.log" 2>/dev/null && started=yes
  if [ "$got" -ne "$want" ] || [ "$started" != "$want_up" ]; then
    failures=$((failures + 1))
    printf 'FAIL %s: exit %s (want %s), stack started %s (want %s)\n%s\n' "$name" "$got" "$want" "$started" "$want_up" "$out"
  else
    printf 'ok   %s\n' "$name"
  fi
}

up "up.sh refuses a wildcard bind before starting the stack" "$tmp/wildcard.env" 1 no
up "up.sh refuses a public bind before starting the stack" "$tmp/public.env" 1 no
up "up.sh starts the stack with the same env file after a loopback check" "$tmp/loopback.env" 0 yes

[ "$failures" -eq 0 ] || { echo "$failures failed"; exit 1; }
echo "all passed"
