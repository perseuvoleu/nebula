#!/usr/bin/env bash
# Copies a host's agent transcripts and a nebula.db snapshot into leaseweb's host-history/<host>/, where backup.ts uploads them to R2.
# Usage: history-push.sh                  push this host to $NEBULA_HISTORY_DEST (default leaseweb)
#        history-push.sh --pull <host>    run on leaseweb: snapshot <host> over ssh and pull it (for hosts that cannot ssh in)
#        history-push.sh --snapshot       only write the nebula.db snapshot
#        history-push.sh --install [args] install as ~/.local/bin/nebula-history-push, run hourly with [args]
set -euo pipefail
DEST=${NEBULA_HISTORY_DEST:-leaseweb}
HIST=.local/share/nebula/host-history
STAGE=.local/share/nebula/history-stage
SOURCES=(".claude/projects/:claude/projects/" ".codex/sessions/:codex/sessions/" ".pi/agent/sessions/:pi/agent/sessions/" "$STAGE/:")
FILTER=(--exclude=auth.json --exclude=.credentials.json --exclude=settings.json --exclude='*.env')
CLAUDE_FILTER=(--include='*/' --include='*.jsonl' --exclude='*')

snapshot() {
  local db
  for db in "$HOME/Library/Application Support/dev.nebula.nebula/nebula.db" "$HOME/.local/share/nebula/nebula.db"; do
    [ -f "$db" ] || continue
    mkdir -p "$HOME/$STAGE"
    rm -f "$HOME/$STAGE/nebula.db.tmp"
    python3 -c 'import pathlib, sqlite3, sys
sqlite3.connect(pathlib.Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True).execute("VACUUM INTO ?", (sys.argv[2],))' "$db" "$HOME/$STAGE/nebula.db.tmp"
    mv "$HOME/$STAGE/nebula.db.tmp" "$HOME/$STAGE/nebula.db"
    return
  done
  return 0
}

copy() {
  local src=$1 dst=$2 has=$3 pair from to filter
  for pair in "${SOURCES[@]}"; do
    from=${pair%%:*} to=${pair#*:}
    $has "$from" || continue
    filter=("${FILTER[@]}")
    [ "$from" = .claude/projects/ ] && filter+=("${CLAUDE_FILTER[@]}")
    rsync -rtm "${filter[@]}" "$src$from" "$dst$to"
  done
}

case ${1:-} in
  --snapshot) snapshot ;;
  --pull)
    host=$2
    ssh "$host" bash -s -- --snapshot < "$0"
    for pair in "${SOURCES[@]}"; do mkdir -p "$HOME/$HIST/$host/${pair#*:}"; done
    chmod 700 "$HOME/$HIST"
    remote_dir() { ssh -n "$host" test -d "$1"; }
    copy "$host:" "$HOME/$HIST/$host/" remote_dir ;;
  --install)
    shift
    mkdir -p "$HOME/.local/bin"
    install -m 755 "$0" "$HOME/.local/bin/nebula-history-push"
    bin=$HOME/.local/bin/nebula-history-push
    if [ "$(uname)" = Darwin ]; then
      plist=$HOME/Library/LaunchAgents/dev.nebula.history-push.plist
      args=""; for a in "$bin" "$@"; do args+="<string>$a</string>"; done
      cat > "$plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>dev.nebula.history-push</string>
<key>ProgramArguments</key><array>$args</array>
<key>EnvironmentVariables</key><dict><key>PATH</key><string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin</string></dict>
<key>StartInterval</key><integer>3600</integer>
<key>RunAtLoad</key><true/>
<key>StandardOutPath</key><string>$HOME/Library/Logs/nebula-history-push.log</string>
<key>StandardErrorPath</key><string>$HOME/Library/Logs/nebula-history-push.log</string>
</dict></plist>
EOF
      launchctl bootout "gui/$(id -u)/dev.nebula.history-push" 2>/dev/null || true
      launchctl bootstrap "gui/$(id -u)" "$plist"
    else
      unit=$HOME/.config/systemd/user
      mkdir -p "$unit"
      printf '[Unit]\nDescription=Copy agent transcripts and nebula.db to host-history\n\n[Service]\nType=oneshot\nExecStart=%s\n' "$bin $*" > "$unit/nebula-history-push.service"
      printf '[Unit]\nDescription=Hourly nebula-history-push\n\n[Timer]\nOnCalendar=hourly\nRandomizedDelaySec=5m\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n' > "$unit/nebula-history-push.timer"
      systemctl --user daemon-reload
      systemctl --user enable --now nebula-history-push.timer
    fi ;;
  "")
    name=${NEBULA_HISTORY_NAME:-$(hostname -s | tr '[:upper:]' '[:lower:]')}
    snapshot
    dirs=(); for pair in "${SOURCES[@]}"; do dirs+=("$HIST/$name/${pair#*:}"); done
    ssh "$DEST" mkdir -p "${dirs[@]}" "&&" chmod 700 "$HIST"
    local_dir() { [ -d "$HOME/$1" ]; }
    copy "$HOME/" "$DEST:$HIST/$name/" local_dir ;;
  *) sed -n '3,6p' "$0" >&2; exit 2 ;;
esac
