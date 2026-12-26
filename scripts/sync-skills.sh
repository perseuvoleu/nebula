#!/bin/sh
# nebula-sync-skills [--check [--deep] | --first-sync] <host>  — push the agent skills/config to a remote box.
# The host records the newest perseu-stack commit it may hold. A sync refuses, before it
# writes anything, when perseu-stack has uncommitted changes or that commit is not an
# ancestor of its HEAD. --first-sync accepts a host with no recorded commit.
# --check changes nothing: it compares a local digest against the remote stamp
# (`differ: 0` or `differ: stale`, falling back to full cksum when no stamp exists).
# --check --deep always runs the full content cksum manifest (`differ: N`).
# Canonical copy: nebula repo scripts/sync-skills.sh (see .agents/skills/sync-skills/SKILL.md).
#
# Mirrors (delete-on-remote, so removals propagate too):
#   ~/Projects/perseu-stack   the perseu-stack repo; ~/.agents/skills links into its skills/ (relative)
#   ~/.agents/skills          the shared skill source (claude/codex symlink into it)
#   ~/.agents/pstack-models.md  models per role (a relative link into perseu-stack/config);
#                             a regular file there is a local override and stays on this machine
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
first_sync=
while [ $# -gt 0 ]; do
  case "$1" in
    --check) check=1; shift ;;
    --deep) deep=1; shift ;;
    --first-sync) first_sync=1; shift ;;
    --) shift; break ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
    *) break ;;
  esac
done
if [ -n "$deep" ] && [ -z "$check" ]; then
  echo "--deep needs --check" >&2
  exit 2
fi
if [ -n "$first_sync" ] && [ -n "$check" ]; then
  echo "--first-sync does not go with --check" >&2
  exit 2
fi
if [ $# -ne 1 ] || [ -z "$1" ]; then
  echo "usage: nebula-sync-skills [--check [--deep] | --first-sync] <host>" >&2
  exit 2
fi
host="$1"
stamp_path='.agents/.sync-stamp'
# Outside every mirrored directory, so rsync --delete keeps it and --check never sees it.
sha_path='.agents/.perseu-stack-sha'
stack="$HOME/Projects/perseu-stack"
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
  if [ -d "$1" ]; then
    ssh "$host" "mkdir -p '$2'"
    rsync -az --delete --links $excl "$1/" "$host:$2/"
  elif [ -f "$1" ]; then
    ssh "$host" "mkdir -p '$(dirname "$2")'"
    rsync -az "$1" "$host:$2"
  fi
}

refuse() {
  printf 'refusing to sync to %s, nothing was written: %s\n' "$host" "$1" >&2
  exit 1
}

probe_host='if [ -e "$f" ]; then
  s=$(cat "$f") || exit 1
  case "$s" in *[!0123456789abcdef]*) s=invalid ;; esac
  [ "${#s}" -eq 40 ] || s=invalid
else s=none; fi
echo "sha:$s"
cd "$HOME/Projects/perseu-stack" 2>/dev/null || exit 0
if [ -e .git ] || [ -L .git ]; then
  g="git --no-optional-locks --git-dir=.git --work-tree=."
  if h=$($g rev-parse --verify "HEAD^{commit}") && c=$($g status --porcelain --untracked-files=no); then
    echo "head:$h"
    [ -z "$c" ] || echo "dirty:"
  else echo "head:unreadable"; fi
fi'

is_ancestor() { # is_ancestor <commit id>
  case "$1" in *[!0123456789abcdef]*) return 1 ;; esac # a word could name a branch
  [ "$(git -C "$stack" cat-file -t "$1" 2>/dev/null)" = commit ] \
    && git -C "$stack" merge-base --is-ancestor "$1" "$source_sha"
}

# Sets source_sha and host_sha, or exits when the mirror could remove commits from the host.
require_ancestor() {
  if [ -d "$stack" ]; then
    [ -e "$stack/.git" ] || refuse "$stack is not a git checkout"
    source_sha=$(git -C "$stack" rev-parse --verify HEAD) || refuse "$stack has no commit"
    dirty=$(git -C "$stack" status --porcelain --untracked-files=normal) || refuse "git status failed in $stack"
    [ -z "$dirty" ] || refuse "$stack has uncommitted changes:
$dirty"
  fi
  probe=$(printf '%s\n' "f=\"\$HOME/$sha_path\"; $probe_host" | ssh "$host" sh -s) \
    || refuse "could not read ~/$sha_path there"
  host_sha=$(printf '%s\n' "$probe" | sed -n 's/^sha://p')
  if [ -z "$source_sha" ]; then
    [ "$host_sha" = none ] || refuse "~/$sha_path there records a commit, and there is no $stack here to compare it with"
    return
  fi
  host_head=$(printf '%s\n' "$probe" | sed -n 's/^head://p')
  if [ -n "$host_head" ]; then
    is_ancestor "$host_head" \
      || refuse "HEAD of its perseu-stack checkout ($host_head) is not an ancestor of $source_sha here; fetch and merge it first"
    case "$probe" in *dirty:*) refuse "its perseu-stack checkout has uncommitted changes" ;; esac
  fi
  case "$host_sha" in
    none) [ -n "$first_sync" ] || refuse "it has no recorded perseu-stack commit (~/$sha_path). \
If its copy holds nothing this one lacks, run: nebula-sync-skills --first-sync $host" ;;
    invalid | '') refuse "~/$sha_path there does not hold one full commit id" ;;
    *) is_ancestor "$host_sha" \
      || refuse "its perseu-stack commit $host_sha is not an ancestor of $source_sha here; fetch and merge it first" ;;
  esac
}

# Records source_sha on the host before the first mirror, so an interrupted sync still
# stops an older source; drops the stamp, which no longer describes the host.
claim_host() {
  rc=0
  printf '%s\n' "f=\"\$HOME/$sha_path\"; s=none; if [ -e \"\$f\" ]; then s=\$(cat \"\$f\") || exit 1; fi
[ \"\$s\" = '$host_sha' ] || exit 3
mkdir -p \"\$HOME/.agents\" && printf '%s\\n' '$source_sha' >\"\$f.tmp.\$\$\" \\
  && rm -f \"\$HOME/$stamp_path\" && mv \"\$f.tmp.\$\$\" \"\$f\" || exit 1" \
    | ssh "$host" sh -s || rc=$?
  case $rc in
    0) ;;
    3) refuse "another sync changed its perseu-stack commit just now; run this again" ;;
    *) echo "could not record the perseu-stack commit on $host (exit $rc); nothing was mirrored" >&2; exit 1 ;;
  esac
}

compute_stamp() {
  eval "$stamp_calls" | LC_ALL=C sort | hash_stream
}

models="$HOME/.agents/pstack-models.md"
models_pair=
if [ -L "$models" ]; then models_pair="$models:.agents/pstack-models.md"; fi

mirror_pairs="
$HOME/Projects/perseu-stack:Projects/perseu-stack
$HOME/.agents/skills:.agents/skills
$models_pair
$HOME/.claude/skills:.claude/skills
$HOME/.claude/commands:.claude/commands
$HOME/.claude/agents:.claude/agents
$HOME/.claude/rules:.claude/rules
$HOME/.claude/shared:.claude/shared
$HOME/.claude/CLAUDE.md:.claude/CLAUDE.md
$HOME/.codex/skills:.codex/skills
$HOME/.codex/agents:.codex/agents
$HOME/.codex/AGENTS.md:.codex/AGENTS.md
$HOME/.pi/agent/skills:.pi/agent/skills
$HOME/.gemini/config/skills:.gemini/config/skills
$HOME/.gemini/GEMINI.md:.gemini/GEMINI.md
"

for pair in $mirror_pairs; do
  record "${pair%%:*}" "${pair#*:}"
done

source_sha=
if [ -z "$check" ]; then
  require_ancestor
  local_stamp=$(compute_stamp)
  if [ -n "$source_sha" ]; then claim_host; fi
  for pair in $mirror_pairs; do
    sync "${pair%%:*}" "${pair#*:}"
  done
fi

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
