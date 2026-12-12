#!/bin/sh
# nebula-sync-skills [--check [--deep]] [host]  — push the agent skills/config to a remote box.
# --check changes nothing: it compares a local digest against the remote stamp
# (`differ: 0` or `differ: stale`, falling back to full cksum when no stamp exists).
# --check --deep always runs the full content cksum manifest (`differ: N`).
# Canonical copy: nebula repo scripts/sync-skills.sh (see .agents/skills/sync-skills/SKILL.md).
#
# Mirrors (delete-on-remote, so removals propagate too):
#   ~/Projects/perseu-stack   the perseu-stack repo; ~/.agents/skills links into its skills/ (relative)
#   ~/.agents/skills          the shared skill source (claude/codex symlink into it)
#   ~/.agents/pstack-models.md  models per role (a relative link into perseu-stack/config)
#   ~/.claude/{skills,commands,agents,rules,shared,CLAUDE.md}
#   ~/.codex/{skills,agents,AGENTS.md}
#   ~/.pi/agent/skills
#   ~/.gemini/config/skills, ~/.gemini/GEMINI.md  (Antigravity CLI, agy)
# Never touches auth/credential files. Settings change only through the remote's
# perseu-stack/bin/install-hooks, run after the mirrors, which writes only the
# entries marked _perseuManaged; --check runs its --check and prints `hooks: …`.
# Symlinks copied as-is; the few that point at /Users/<me>/… are rewritten to the remote $HOME.
set -eu
check=
deep=
while [ $# -gt 0 ]; do
  case "$1" in
    --check) check=1; shift ;;
    --deep) deep=1; shift ;;
    --) shift; break ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *) break ;;
  esac
done
host="${1:-findl}"
stamp_path='.agents/.sync-stamp'
# .system is Codex's own bundled skills: each machine's Codex rewrites it at startup.
excl="--exclude node_modules --exclude .git --exclude .DS_Store --exclude .system"

if stat -f '%Fm %z %N' /dev/null >/dev/null 2>&1; then
  stat_style=bsd
else
  stat_style=gnu
fi

hash_stream() {
  if command -v shasum >/dev/null 2>&1; then
    printf 'v1:%s\n' "$(shasum -a 256 | awk '{print $1}')"
  elif command -v sha256sum >/dev/null 2>&1; then
    printf 'v1:%s\n' "$(sha256sum | awk '{print $1}')"
  else
    printf 'v1:%s\n' "$(cksum | awk '{print $1 "-" $2}')"
  fi
}

stat_one() {
  if [ -L "$1" ]; then
    printf 'link\t%s\t%s\n' "$2" "$(readlink "$1" | sed "s#^/Users/[^/]*/#~/#; s#^$HOME/#~/#")"
  elif [ "$stat_style" = bsd ]; then
    printf 'file\t%s\t%s\n' "$2" "$(stat -f '%Fm %z' "$1")"
  else
    printf 'file\t%s\t%s\n' "$2" "$(stat -c '%y %s' "$1")"
  fi
}

stamp_entry() {
  if [ ! -e "$1" ] && [ ! -L "$1" ]; then
    return
  fi
  if [ -L "$1" ]; then
    stat_one "$1" "$2"
  elif [ -d "$1" ] && { [ -d "$1/.git" ] || [ -f "$1/.git" ]; }; then
    head=$(git -C "$1" rev-parse HEAD 2>/dev/null || echo none)
    porcelain=$(git -C "$1" status --porcelain --untracked-files=normal 2>/dev/null || true)
    if [ -n "$porcelain" ]; then
      printf 'git\t%s\t%s\tdirty\n' "$2" "$head"
      printf '%s\n' "$porcelain" | while IFS= read -r line; do
        printf 'git-entry\t%s\t%s\n' "$2" "$line"
        rel=${line#???}
        if [ -e "$1/$rel" ] || [ -L "$1/$rel" ]; then
          stat_one "$1/$rel" "$2/$rel"
        fi
      done
    else
      printf 'git\t%s\t%s\tclean\n' "$2" "$head"
    fi
  elif [ -f "$1" ]; then
    stat_one "$1" "$2"
  elif [ -d "$1" ]; then
    if [ "$stat_style" = bsd ]; then
      (cd "$1" && find . \( -name node_modules -o -name .git -o -name .DS_Store -o -name .system \) -prune -o \( -type f -o -type l \) -exec stat -f '%Fm %z %N' {} + \
        | sed "s#^#$2	#")
    else
      (cd "$1" && find . \( -name node_modules -o -name .git -o -name .DS_Store -o -name .system \) -prune -o \( -type f -o -type l \) -exec stat -c '%y %s %n' {} + \
        | sed "s#^#$2	#")
    fi
  fi
}

# manifest <path> <label>: one "<label>/<file>\t<cksum or link target>" line
# per mirrored file, the same excludes as the sync. Runs on both ends, so
# link targets read home-relative: the sync rewrites /Users/<me>/ links.
manifest_fn='manifest() {
  if [ -L "$1" ]; then printf "%s\t-> %s\n" "$2" "$(readlink "$1" | sed "s#^/Users/[^/]*/#~/#; s#^$HOME/#~/#")"
  elif [ -f "$1" ]; then printf "%s\t%s\n" "$2" "$(cksum <"$1" | cut -d" " -f1-2)"
  elif [ -d "$1" ]; then
    (cd "$1" && find . \( -name node_modules -o -name .git -o -name .DS_Store -o -name .system \) -prune -o -type f -exec cksum {} + \
      | sed -E "s#^([0-9]+) ([0-9]+) \./(.*)\$#$2/\3	\1 \2#")
    (cd "$1" && find . \( -name node_modules -o -name .git -o -name .DS_Store -o -name .system \) -prune -o -type l -print) \
      | while IFS= read -r f; do manifest "$1/$f" "$2/${f#./}"; done
  fi
}'
here_entries= there_entries= stamp_calls=

record() {
  if [ -e "$1" ] || [ -L "$1" ]; then
    here_entries="$here_entries manifest '$1' '$2';"
    there_entries="$there_entries manifest '$2' '$2';"
    stamp_calls="$stamp_calls stamp_entry '$1' '$2';"
  fi
}

sync() { # sync <local path> <remote path>
  record "$1" "$2"
  if [ -n "$check" ]; then
    return
  fi
  if [ -d "$1" ]; then
    ssh "$host" "mkdir -p '$2'"
    rsync -az --delete --links $excl "$1/" "$host:$2/"
  elif [ -f "$1" ]; then
    ssh "$host" "mkdir -p '$(dirname "$2")'"
    rsync -az "$1" "$host:$2"
  fi
}

compute_stamp() {
  eval "$stamp_calls" | LC_ALL=C sort | hash_stream
}

if [ -z "$check" ]; then
  for pair in \
    "$HOME/Projects/perseu-stack:Projects/perseu-stack" \
    "$HOME/.agents/skills:.agents/skills" \
    "$HOME/.agents/pstack-models.md:.agents/pstack-models.md" \
    "$HOME/.claude/skills:.claude/skills" \
    "$HOME/.claude/commands:.claude/commands" \
    "$HOME/.claude/agents:.claude/agents" \
    "$HOME/.claude/rules:.claude/rules" \
    "$HOME/.claude/shared:.claude/shared" \
    "$HOME/.claude/CLAUDE.md:.claude/CLAUDE.md" \
    "$HOME/.codex/skills:.codex/skills" \
    "$HOME/.codex/agents:.codex/agents" \
    "$HOME/.codex/AGENTS.md:.codex/AGENTS.md" \
    "$HOME/.pi/agent/skills:.pi/agent/skills" \
    "$HOME/.gemini/config/skills:.gemini/config/skills" \
    "$HOME/.gemini/GEMINI.md:.gemini/GEMINI.md"; do
    record "${pair%%:*}" "${pair#*:}"
  done
  local_stamp=$(compute_stamp)
  here_entries= there_entries= stamp_calls=
fi

sync ~/Projects/perseu-stack  Projects/perseu-stack
sync ~/.agents/skills        .agents/skills
sync ~/.agents/pstack-models.md .agents/pstack-models.md
sync ~/.claude/skills        .claude/skills
sync ~/.claude/commands      .claude/commands
sync ~/.claude/agents        .claude/agents
sync ~/.claude/rules         .claude/rules
sync ~/.claude/shared        .claude/shared
sync ~/.claude/CLAUDE.md     .claude/CLAUDE.md
sync ~/.codex/skills         .codex/skills
sync ~/.codex/agents         .codex/agents
sync ~/.codex/AGENTS.md      .codex/AGENTS.md
sync ~/.pi/agent/skills      .pi/agent/skills
sync ~/.gemini/config/skills .gemini/config/skills
sync ~/.gemini/GEMINI.md     .gemini/GEMINI.md

if [ -n "$check" ]; then
  hooks_line=
  if [ -z "$deep" ]; then
    local_stamp=$(compute_stamp)
    probe=$(printf '%s\n' \
      "s=\$(cat \"\$HOME/$stamp_path\" 2>/dev/null || true); printf 'stamp:%s\n' \"\$s\"; \
h=~/Projects/perseu-stack/bin/install-hooks; \
if [ ! -x \"\$h\" ]; then echo 'hooks: unknown'; \
elif \"\$h\" --check >/dev/null; then echo 'hooks: current'; \
else echo 'hooks: stale'; fi" \
      | ssh "$host" sh -s)
    remote_stamp=$(printf '%s\n' "$probe" | sed -n 's/^stamp://p' | head -n 1)
    hooks_line=$(printf '%s\n' "$probe" | sed -n 's/^hooks: /hooks: /p' | tail -n 1)
    if [ -n "$remote_stamp" ]; then
      if [ "$remote_stamp" = "$local_stamp" ]; then
        echo "differ: 0"
      else
        echo "differ: stale"
      fi
      echo "${hooks_line:-hooks: unknown}"
      exit 0
    fi
  fi
  here=$(mktemp) there=$(mktemp)
  trap 'rm -f "$here" "$there"' EXIT
  sh -c "$manifest_fn; $here_entries" | LC_ALL=C sort >"$here"
  # Remote paths are home-relative: ssh starts in the remote $HOME.
  printf '%s\n' "$manifest_fn; $there_entries" | ssh "$host" sh -s >"$there"
  LC_ALL=C sort -o "$there" "$there"
  n=$( { LC_ALL=C comm -23 "$here" "$there"; LC_ALL=C comm -13 "$here" "$there"; } | cut -f1 | sort -u | wc -l)
  echo "differ: $(echo $n)"
  if [ -n "$hooks_line" ]; then
    echo "$hooks_line"
  else
    rc=0
    printf '%s\n' 'h=~/Projects/perseu-stack/bin/install-hooks; [ -x "$h" ] || exit 3; "$h" --check >/dev/null' \
      | ssh "$host" sh -s || rc=$?
    case $rc in 0) echo "hooks: current" ;; 1) echo "hooks: stale" ;; *) echo "hooks: unknown" ;; esac
  fi
  exit 0
fi

# Absolute symlinks into this Mac's home would dangle on Linux.
ssh "$host" 'for l in $(find ~/.claude/skills ~/.codex/skills ~/.pi/agent/skills ~/.gemini/config/skills -maxdepth 1 -type l 2>/dev/null); do
  t=$(readlink "$l"); case "$t" in /Users/*/.agents/*) ln -sfn "$HOME/.agents/${t#/Users/*/.agents/}" "$l";; esac; done
echo "skills on $(hostname): $(ls ~/.claude/skills | wc -l) claude, $(ls ~/.codex/skills | wc -l) codex, $(find ~/.claude/skills ~/.codex/skills -maxdepth 1 -type l ! -exec test -e {} \; -print | wc -l) broken links"'

if ! hooks=$(printf '%s\n' '~/Projects/perseu-stack/bin/install-hooks' | ssh "$host" sh -s 2>&1); then
  printf 'hooks on %s: install-hooks failed:\n%s\n' "$host" "$hooks" >&2
  exit 1
fi
echo "hooks on $host: $(printf '%s\n' "$hooks" | cut -d' ' -f1 | LC_ALL=C sort | uniq -c | awk '{printf "%s%s %s", s, $1, $2; s = ", "}')"

printf '%s\n' "mkdir -p \"\$HOME/.agents\" && printf '%s\\n' '$local_stamp' >\"\$HOME/$stamp_path.tmp.\$\$\" && mv \"\$HOME/$stamp_path.tmp.\$\$\" \"\$HOME/$stamp_path\"" \
  | ssh "$host" sh -s
