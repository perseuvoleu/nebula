#!/usr/bin/env bash
# Usage: web/cli/install-remote.sh HOST... (HOST "local" is this machine)
# Installs nh as ~/.local/bin/nh on each HOST. A host other than $NH_TARGET (default leaseweb)
# gets ~/.config/nebula-home.env with NH_SSH_HOST=$NH_TARGET when it has none, so its nh runs on
# $NH_TARGET over ssh; it is skipped when it cannot `ssh $NH_TARGET true`.
set -euo pipefail
target=${NH_TARGET:-leaseweb}
cd "$(dirname "$0")"
on() { local h=$1; shift; if [ "$h" = local ]; then bash -c "$*"; else ssh -o BatchMode=yes -o ConnectTimeout=8 "$h" "$*"; fi; }
status=0
for host in "$@"; do
  if [ "$host" != "$target" ] && ! on "$host" "ssh -o BatchMode=yes -o ConnectTimeout=8 $target true"; then
    echo "skip $host: it cannot ssh $target" >&2; status=1; continue
  fi
  case "$(on "$host" uname -sm)" in
    "Linux x86_64") t=bun-linux-x64 ;;
    "Linux aarch64") t=bun-linux-arm64 ;;
    "Darwin arm64") t=bun-darwin-arm64 ;;
    "Darwin x86_64") t=bun-darwin-x64 ;;
    *) echo "skip $host: unknown platform" >&2; status=1; continue ;;
  esac
  [ -x "dist/nh-$t" ] && [ "dist/nh-$t" -nt src/nh.ts ] || bun build --compile --target="$t" src/nh.ts --outfile "dist/nh-$t"
  if [ "$host" = local ]; then mkdir -p ~/.local/bin && cp "dist/nh-$t" ~/.local/bin/nh.new
  else on "$host" "mkdir -p ~/.local/bin" && scp -q "dist/nh-$t" "$host:.local/bin/nh.new"; fi
  on "$host" 'cd ~/.local/bin && { [ ! -e nh ] || cp -p nh "nh.bak-$(date +%Y%m%d%H%M%S)"; } && mv nh.new nh'
  if [ "$host" != "$target" ]; then
    on "$host" "test -e ~/.config/nebula-home.env || { mkdir -p ~/.config && (umask 077 && echo NH_SSH_HOST=$target > ~/.config/nebula-home.env); }"
  fi
  echo "installed nh on $host"
done
exit $status
