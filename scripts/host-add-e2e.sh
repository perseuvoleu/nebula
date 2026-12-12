#!/bin/sh
# Opt-in end-to-end check of nebula host add/list (needs docker).
# An Ubuntu container runs sshd published on 127.0.0.1 only, with a fake
# tailscale and fake nebula/mise installers; the registry is a local fake.
# Real Tailscale and real Nebula Home are never contacted.
#
#   NEBULA_BIN=target/debug/nebula sh scripts/host-add-e2e.sh
set -eu

root="$(cd "$(dirname "$0")/.." && pwd)"
nebula="${NEBULA_BIN:-$root/target/debug/nebula}"
[ -x "$nebula" ] || { echo "build nebula first: $nebula" >&2; exit 2; }
command -v docker >/dev/null 2>&1 || { echo "host-add-e2e: needs docker" >&2; exit 2; }

tmp="$(mktemp -d)"
name="nebula-host-add-e2e-$$"
reg_pid=
cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  if [ -n "$reg_pid" ]; then
    kill "$reg_pid" 2>/dev/null || true
    wait "$reg_pid" 2>/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT
failures=0
fail() {
  echo "FAIL: $1" >&2
  failures=$((failures + 1))
}

mkdir -p "$tmp/image" "$tmp/bin"
ssh-keygen -q -t ed25519 -N '' -f "$tmp/id"
cp "$tmp/id.pub" "$tmp/image/authorized_keys"

cat >"$tmp/image/tailscale" <<'EOF'
#!/bin/sh
state=/var/lib/fake-ts
case "$1" in
status)
  if [ -f "$state/up" ]; then
    printf '{"BackendState":"Running","Self":{"DNSName":"%s.fake.ts.net."}}\n' "$(cat "$state/up")"
  else
    echo '{"BackendState":"NeedsLogin"}'
  fi
  ;;
up)
  [ "$(id -u)" = 0 ] || { echo "tailscale up needs root" >&2; exit 1; }
  shift
  printf '%s\n' "$*" >>"$state/argv"
  for a in "$@"; do
    case "$a" in
    --auth-key=file:*) cat "${a#--auth-key=file:}" >"$state/key-seen" ;;
    --hostname=*) host="${a#--hostname=}" ;;
    esac
  done
  [ -s "$state/key-seen" ] || { echo "no auth key file" >&2; exit 1; }
  printf '%s' "$host" >"$state/up"
  ;;
esac
EOF

cat >"$tmp/image/nebula-install.sh" <<'EOF'
mkdir -p "$HOME/.local/bin"
printf '#!/bin/sh\necho "nebula 9.9.9 (fake)"\n' >"$HOME/.local/bin/nebula"
chmod +x "$HOME/.local/bin/nebula"
EOF

cat >"$tmp/image/mise-install.sh" <<'EOF'
mkdir -p "$HOME/.local/bin"
printf '#!/bin/sh\necho "mise 0.0.0 fake"\n' >"$HOME/.local/bin/mise"
chmod +x "$HOME/.local/bin/mise"
EOF

cat >"$tmp/image/Dockerfile" <<'EOF'
FROM ubuntu:24.04
RUN apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -qq -y openssh-server sudo curl >/dev/null \
 && mkdir -p /run/sshd /var/lib/fake-ts \
 && useradd -m -s /bin/bash dev && echo 'dev ALL=(ALL) NOPASSWD:ALL' >/etc/sudoers.d/dev
COPY authorized_keys /home/dev/.ssh/authorized_keys
COPY tailscale /usr/local/bin/tailscale
COPY nebula-install.sh mise-install.sh /srv/
RUN chown -R dev:dev /home/dev/.ssh && chmod 700 /home/dev/.ssh && chmod 600 /home/dev/.ssh/authorized_keys \
 && chmod 755 /usr/local/bin/tailscale
CMD ["/usr/sbin/sshd", "-D", "-e"]
EOF

docker build -q -t nebula-host-add-e2e "$tmp/image" >/dev/null
docker run -d --name "$name" -p 127.0.0.1::22 nebula-host-add-e2e >/dev/null
port=$(docker port "$name" 22/tcp | sed -n 's/^127\.0\.0\.1:\([0-9]*\)$/\1/p' | head -1)
[ -n "$port" ] || { echo "sshd not published on 127.0.0.1" >&2; exit 1; }

cat >"$tmp/ssh_config" <<EOF
Host test1-box
  HostName 127.0.0.1
  Port $port
  User dev
  IdentityFile $tmp/id
  IdentitiesOnly yes
  StrictHostKeyChecking no
  UserKnownHostsFile /dev/null
  LogLevel ERROR
EOF
real_ssh=$(command -v ssh)
cat >"$tmp/bin/ssh" <<EOF
#!/bin/sh
printf '%s\n' "\$*" >>"$tmp/ssh-argv"
exec "$real_ssh" -F "$tmp/ssh_config" "\$@"
EOF
chmod +x "$tmp/bin/ssh"

for _ in 1 2 3 4 5 6 7 8 9 10; do
  "$tmp/bin/ssh" -o BatchMode=yes test1-box true 2>/dev/null && break
  sleep 1
done

token=e2e-registry-token
python3 "$root/scripts/fixtures/fake-host-registry.py" "$tmp/reg-port" "$tmp/reg-log" "$token" &
reg_pid=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do [ -s "$tmp/reg-port" ] && break; sleep 0.2; done
registry="http://127.0.0.1:$(cat "$tmp/reg-port")"

key=tskey-auth-E2ESECRET4242
printf '%s\n' "$key" >"$tmp/authkey"
: >"$tmp/reg-log"

host_add() {
  PATH="$tmp/bin:$PATH" HOME="$tmp" NH_API_TOKEN="$token" \
    NEBULA_RELEASE_VERSION=v9.9.9 \
    NEBULA_INSTALL_URL=file:///srv/nebula-install.sh \
    NEBULA_MISE_INSTALL_URL=file:///srv/mise-install.sh \
    "$nebula" host add test1 --ssh test1-box --ts-authkey-file "$tmp/authkey" \
    --registry "$registry" --role worker --tags ci,e2e "$@"
}
in_box() { docker exec "$name" sh -c "$1"; }

host_add --dry-run >"$tmp/dry" 2>&1 || fail "dry run exited non-zero: $(cat "$tmp/dry")"
expected_dry="tailscale: would run
nebula: would run
mise: would run
registry: would PUT $registry/api/v1/hosts/test1"
[ "$(cat "$tmp/dry")" = "$expected_dry" ] || fail "dry run plan: $(cat "$tmp/dry")"
[ -s "$tmp/reg-log" ] && fail "dry run reached the registry: $(cat "$tmp/reg-log")"
in_box 'test -e /var/lib/fake-ts/up || test -e /home/dev/.local/bin/nebula || test -e /home/dev/.local/bin/mise' &&
  fail "dry run changed the host"

host_add >"$tmp/run1" 2>&1 || fail "first run exited non-zero: $(cat "$tmp/run1")"
expected1="tailscale: done
nebula: done
mise: done
registry: done"
[ "$(cat "$tmp/run1")" = "$expected1" ] || fail "first run: $(cat "$tmp/run1")"

[ "$(in_box 'cat /var/lib/fake-ts/key-seen')" = "$key" ] || fail "tailscale did not receive the auth key"
in_box 'cat /var/lib/fake-ts/argv' | grep -q -- '--auth-key=file:' || fail "tailscale up not given a key file"
in_box 'cat /var/lib/fake-ts/argv' | grep -q -- '--hostname=test1' || fail "tailscale hostname is not the alias"
in_box 'grep -q E2ESECRET /var/lib/fake-ts/argv' && fail "auth key in tailscale argv"
grep -q E2ESECRET "$tmp/ssh-argv" && fail "auth key in ssh argv"
in_box 'ls /tmp' | grep -q . && fail "key file left behind in /tmp: $(in_box 'ls /tmp')"

python3 - "$tmp/reg-log" <<'EOF' || fail "registry upsert body"
import json, sys
puts = [json.loads(l) for l in open(sys.argv[1]) if '"PUT"' in l]
assert len(puts) == 1, puts
p = puts[0]
assert p["path"] == "/api/v1/hosts/test1", p
assert p["body"] == {"ssh": "test1-box", "tailnet_name": "test1.fake.ts.net", "os": "linux",
                     "arch": p["body"]["arch"], "role": "worker", "nebula_version": "9.9.9",
                     "tags": ["ci", "e2e"]}, p["body"]
assert p["body"]["arch"] in ("x86_64", "aarch64"), p["body"]
EOF

host_add >"$tmp/run2" 2>&1 || fail "second run exited non-zero: $(cat "$tmp/run2")"
expected2="tailscale: skipped
nebula: skipped
mise: skipped
registry: done"
[ "$(cat "$tmp/run2")" = "$expected2" ] || fail "second run: $(cat "$tmp/run2")"

list=$(HOME="$tmp" NH_API_TOKEN="$token" "$nebula" host list --registry "$registry")
case "$list" in
test1"	"test1-box"	"linux/*"	"9.9.9"	"worker"	"ci,e2e) ;;
*) fail "host list: $list" ;;
esac
HOME="$tmp" NH_API_TOKEN="$token" "$nebula" host list --registry "$registry" --json |
  python3 -c 'import json,sys; h=json.load(sys.stdin)["hosts"]; assert [x["alias"] for x in h]==["test1"], h' ||
  fail "host list --json"
HOME="$tmp" NH_API_TOKEN=wrong "$nebula" host list --registry "$registry" >/dev/null 2>&1 &&
  fail "a wrong token must fail host list"

cat "$tmp/run1" "$tmp/run2" | sed 's/^/  /'
[ "$failures" -eq 0 ] || exit 1
echo "host-add-e2e: ok"
