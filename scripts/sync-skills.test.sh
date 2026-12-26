#!/bin/sh
set -eu

script="$(cd "$(dirname "$0")" && pwd)/sync-skills.sh"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
failures=0

fail() {
  echo "FAIL: $1" >&2
  failures=$((failures + 1))
}

mkdir -p "$tmp/stubs"
cat >"$tmp/stubs/ssh" <<'EOF'
#!/bin/sh
echo "ssh $*" >>"$CALLS"
shift
cd "$REMOTE_HOME" || exit 255
if [ "$*" = "sh -s" ]; then
  sent=$(cat)
  printf '%s\n' "$sent" | sed 's/^/script: /' >>"$CALLS"
else
  sent="$*"
fi
rc=0
HOME="$REMOTE_HOME" sh -c "$sent" || rc=$?
if [ -n "${AFTER_FIRST_SSH:-}" ] && mkdir "$CALLS.first" 2>/dev/null; then
  HOME="$AFTER_FIRST_SSH" AFTER_FIRST_SSH= sh "$SCRIPT" testhost >/dev/null 2>&1
fi
exit "$rc"
EOF
cat >"$tmp/stubs/rsync" <<'EOF'
#!/bin/sh
echo "rsync $*" >>"$CALLS"
EOF
chmod +x "$tmp/stubs/ssh" "$tmp/stubs/rsync"

setup() {
  rm -rf "$tmp/local" "$tmp/remote"
  mkdir -p "$tmp/local/.claude/rules" "$tmp/remote/Projects/perseu-stack/bin" \
    "$tmp/remote/.claude/skills" "$tmp/remote/.codex/skills"
  echo a >"$tmp/local/.claude/rules/a.md"
  echo b >"$tmp/local/.claude/rules/b.md"
  CALLS="$tmp/calls"
  : >"$CALLS"
  cat >"$tmp/remote/Projects/perseu-stack/bin/install-hooks" <<'EOF'
#!/bin/sh
echo "install-hooks $*" >>"$CALLS"
printf '%s' "$HOOKS_OUT"
exit "$HOOKS_EXIT"
EOF
  chmod +x "$tmp/remote/Projects/perseu-stack/bin/install-hooks"
}

from= overtaken_by=
run() { # $from: sync from this home; $overtaken_by: a sync from this home runs after the first ssh call
  CALLS="$CALLS" SCRIPT="$script" REMOTE_HOME="$tmp/remote" HOME="${from:-$tmp/local}" AFTER_FIRST_SSH="$overtaken_by" PATH="$tmp/stubs:$PATH" \
    HOOKS_OUT="$HOOKS_OUT" HOOKS_EXIT="$HOOKS_EXIT" sh "$script" "$@" >"$tmp/out" 2>&1
}

commit_stack() { # commit_stack <path>...
  git -C "$tmp/local/Projects/perseu-stack" add -- "$@"
  git -C "$tmp/local/Projects/perseu-stack" commit -q -m "change $*"
}

remote_tree() {
  (cd "$tmp/remote" && find . -print -type f -exec cksum {} + | LC_ALL=C sort)
}

for args in "--deep testhost" "" "--check" "--check --deep" "--check --first-sync testhost"; do
  setup
  HOOKS_OUT='' HOOKS_EXIT=0
  if run $args; then
    fail "sync-skills $args exited 0 instead of refusing"
  fi
  [ ! -s "$CALLS" ] || fail "sync-skills $args reached ssh or rsync: $(cat "$CALLS")"
done

setup
HOOKS_OUT='written  ~/.claude/settings.json
current  ~/.codex/hooks.json
linked   ~/.local/bin/heavy
' HOOKS_EXIT=0
if run testhost; then
  grep -qx 'hooks on testhost: 1 current, 1 linked, 1 written' "$tmp/out" \
    || fail "a sync does not print the install-hooks outcome in one line: $(cat "$tmp/out")"
  [ "$(grep -c '^install-hooks' "$CALLS")" = 1 ] || fail "a sync ran install-hooks $(grep -c '^install-hooks' "$CALLS") times"
  grep -qx 'install-hooks ' "$CALLS" || fail "a sync ran install-hooks with arguments: $(grep '^install-hooks' "$CALLS")"
  last_rsync=$(grep -n '^rsync' "$CALLS" | tail -1 | cut -d: -f1)
  hooks_at=$(grep -n '^install-hooks' "$CALLS" | cut -d: -f1)
  [ "${hooks_at:-0}" -gt "${last_rsync:-0}" ] || fail "install-hooks ran before the last mirror (line $hooks_at, last rsync $last_rsync)"
  ! grep -q '^ssh .*install-hooks' "$CALLS" || fail "a sync handed install-hooks to the remote login shell, not sh -s: $(grep '^ssh .*install-hooks' "$CALLS")"
else
  fail "a sync with a passing install-hooks exited non-zero: $(cat "$tmp/out")"
fi

setup
HOOKS_OUT='broken   ~/.claude/settings.json (Expecting value); fix it by hand, nothing was written
' HOOKS_EXIT=2
if run testhost; then
  fail "a sync whose install-hooks exits 2 exited 0"
else
  grep -q 'Expecting value' "$tmp/out" || fail "a failed sync does not show the remote's message: $(cat "$tmp/out")"
fi

for case in "0 current" "1 stale" "missing unknown"; do
  setup
  code=${case% *} want=${case#* }
  HOOKS_OUT='stale    ~/.claude/settings.json
' HOOKS_EXIT=$code
  [ "$code" = missing ] && rm "$tmp/remote/Projects/perseu-stack/bin/install-hooks"
  before=$(remote_tree)
  if run --check testhost; then
    grep -qx 'differ: 2' "$tmp/out" || fail "--check ($want) does not print differ: 2: $(cat "$tmp/out")"
    grep -qx "hooks: $want" "$tmp/out" || fail "--check does not print hooks: $want: $(cat "$tmp/out")"
    [ "$(wc -l <"$tmp/out")" -eq 2 ] || fail "--check ($want) printed $(wc -l <"$tmp/out") lines, not two: $(cat "$tmp/out")"
  else
    fail "--check ($want) exited non-zero: $(cat "$tmp/out")"
  fi
  ! grep -q '^rsync' "$CALLS" || fail "--check ($want) ran rsync"
  ! grep '^install-hooks' "$CALLS" | grep -qvx 'install-hooks --check' \
    || fail "--check ($want) ran install-hooks without --check: $(grep '^install-hooks' "$CALLS")"
  [ "$(remote_tree)" = "$before" ] || fail "--check ($want) changed the remote home"
  ! grep -q '^ssh .*install-hooks' "$CALLS" || fail "--check ($want) handed install-hooks to the remote login shell, not sh -s: $(grep '^ssh .*install-hooks' "$CALLS")"
done

setup
mkdir -p "$tmp/local/.gemini/config/skills/agy-skill"
echo s >"$tmp/local/.gemini/config/skills/agy-skill/SKILL.md"
echo g >"$tmp/local/.gemini/GEMINI.md"
HOOKS_OUT='' HOOKS_EXIT=0
if run testhost; then
  grep -q "^rsync .* $tmp/local/.gemini/config/skills/ testhost:.gemini/config/skills/$" "$CALLS" \
    || fail "a sync does not mirror ~/.gemini/config/skills: $(grep '^rsync' "$CALLS")"
  grep -q "^rsync .* $tmp/local/.gemini/GEMINI.md testhost:.gemini/GEMINI.md$" "$CALLS" \
    || fail "a sync does not mirror ~/.gemini/GEMINI.md: $(grep '^rsync' "$CALLS")"
else
  fail "a sync with gemini entries exited non-zero: $(cat "$tmp/out")"
fi

setup
HOOKS_OUT='' HOOKS_EXIT=2
run testhost || true
[ ! -e "$tmp/remote/.agents/.sync-stamp" ] \
  || fail "a failed sync wrote a stamp file"

setup
mkdir -p "$tmp/local/Projects/perseu-stack"
git -C "$tmp/local/Projects/perseu-stack" init -q
git -C "$tmp/local/Projects/perseu-stack" config user.email "test@example.com"
git -C "$tmp/local/Projects/perseu-stack" config user.name "Test"
echo v1 >"$tmp/local/Projects/perseu-stack/README.md"
commit_stack README.md
HOOKS_OUT='' HOOKS_EXIT=0
if run --first-sync testhost; then
  [ -s "$tmp/remote/.agents/.sync-stamp" ] \
    || fail "a successful sync did not write a non-empty stamp file"
else
  fail "sync with git tree failed: $(cat "$tmp/out")"
fi

: >"$CALLS"
before=$(remote_tree)
if run --check testhost; then
  grep -qx 'differ: 0' "$tmp/out" || fail "--check after sync did not match stamp: $(cat "$tmp/out")"
  grep -qx 'hooks: current' "$tmp/out" || fail "--check after sync missing hooks line: $(cat "$tmp/out")"
  [ "$(wc -l <"$tmp/out")" -eq 2 ] || fail "--check after sync printed $(wc -l <"$tmp/out") lines, not two: $(cat "$tmp/out")"
  [ "$(grep -c '^ssh ' "$CALLS")" -eq 1 ] || fail "--check with stamp ran $(grep -c '^ssh ' "$CALLS") ssh calls, expected 1"
  [ "$(remote_tree)" = "$before" ] || fail "--check with stamp modified remote home"
else
  fail "--check after sync exited non-zero: $(cat "$tmp/out")"
fi

: >"$CALLS"
if run --check --deep testhost; then
  grep -qx 'differ: 4' "$tmp/out" || fail "--check --deep did not run full content check (expected differ: 4): $(cat "$tmp/out")"
  grep -qx 'hooks: current' "$tmp/out" || fail "--check --deep missing hooks line: $(cat "$tmp/out")"
else
  fail "--check --deep exited non-zero: $(cat "$tmp/out")"
fi

echo "changed" >"$tmp/local/.claude/rules/a.md"
: >"$CALLS"
if run --check testhost; then
  grep -qx 'differ: stale' "$tmp/out" || fail "--check after local non-git edit did not report differ: stale: $(cat "$tmp/out")"
  [ "$(grep -c '^ssh ' "$CALLS")" -eq 1 ] || fail "--check mismatch ran $(grep -c '^ssh ' "$CALLS") ssh calls, expected 1"
else
  fail "--check after local non-git edit exited non-zero: $(cat "$tmp/out")"
fi

run testhost || fail "re-sync after non-git edit failed"
echo "dirty" >>"$tmp/local/Projects/perseu-stack/README.md"
: >"$CALLS"
if run --check testhost; then
  grep -qx 'differ: stale' "$tmp/out" || fail "--check after local git edit did not report differ: stale: $(cat "$tmp/out")"
  [ "$(grep -c '^ssh ' "$CALLS")" -eq 1 ] || fail "--check git mismatch ran $(grep -c '^ssh ' "$CALLS") ssh calls, expected 1"
else
  fail "--check after local git edit exited non-zero: $(cat "$tmp/out")"
fi

mkdir -p "$tmp/local/Projects/perseu-stack/newskill"
echo "v1" >"$tmp/local/Projects/perseu-stack/newskill/SKILL.md"
commit_stack README.md newskill
run testhost || fail "sync with a new skill failed"
echo "v2" >"$tmp/local/Projects/perseu-stack/newskill/SKILL.md"
: >"$CALLS"
if run --check testhost; then
  grep -qx 'differ: stale' "$tmp/out" || fail "--check after edit inside a new skill did not report differ: stale: $(cat "$tmp/out")"
  [ "$(grep -c '^ssh ' "$CALLS")" -eq 1 ] || fail "--check new skill mismatch ran $(grep -c '^ssh ' "$CALLS") ssh calls, expected 1"
else
  fail "--check after edit inside a new skill exited non-zero: $(cat "$tmp/out")"
fi

printf 'ignored.txt\nnode_modules/\n' >"$tmp/local/Projects/perseu-stack/.gitignore"
commit_stack .gitignore newskill
echo "v1" >"$tmp/local/Projects/perseu-stack/ignored.txt"
run testhost || fail "sync with gitignored file failed"
echo "v2" >"$tmp/local/Projects/perseu-stack/ignored.txt"
: >"$CALLS"
if run --check testhost; then
  grep -qx 'differ: stale' "$tmp/out" || fail "--check after edit to gitignored file did not report differ: stale: $(cat "$tmp/out")"
  [ "$(grep -c '^ssh ' "$CALLS")" -eq 1 ] || fail "--check gitignored mismatch ran $(grep -c '^ssh ' "$CALLS") ssh calls, expected 1"
else
  fail "--check after edit to gitignored file exited non-zero: $(cat "$tmp/out")"
fi

run testhost || fail "re-sync before excluded-file test failed"
mkdir -p "$tmp/local/Projects/perseu-stack/node_modules/pkg"
echo "x" >"$tmp/local/Projects/perseu-stack/node_modules/pkg/index.js"
: >"$CALLS"
if run --check testhost; then
  grep -qx 'differ: 0' "$tmp/out" || fail "--check after edit to rsync-excluded file did not report differ: 0: $(cat "$tmp/out")"
  [ "$(grep -c '^ssh ' "$CALLS")" -eq 1 ] || fail "--check excluded file ran $(grep -c '^ssh ' "$CALLS") ssh calls, expected 1"
else
  fail "--check after edit to rsync-excluded file exited non-zero: $(cat "$tmp/out")"
fi

setup_stack() {
  setup
  HOOKS_OUT='' HOOKS_EXIT=0
  stack="$tmp/local/Projects/perseu-stack"
  mkdir -p "$stack" "$tmp/remote/.agents"
  git -C "$stack" init -q
  git -C "$stack" config user.email "test@example.com"
  git -C "$stack" config user.name "Test"
  echo old >"$stack/README.md"
  commit_stack README.md
  old_sha=$(git -C "$stack" rev-parse HEAD)
  older="$tmp/older"
  rm -rf "$older"
  cp -Rp "$tmp/local" "$older"
  echo new >"$stack/README.md"
  commit_stack README.md
  new_sha=$(git -C "$stack" rev-parse HEAD)
}

commit_on() { # commit_on <parent>: a commit outside the source's HEAD
  git -C "$stack" commit-tree "$1^{tree}" -p "$1" -m elsewhere
}

host_sha="$tmp/remote/.agents/.perseu-stack-sha"
host_stamp="$tmp/remote/.agents/.sync-stamp"
host_stack="$tmp/remote/Projects/perseu-stack"

expect_refusal() { # expect_refusal <case> <sync-skills args>
  why=$1
  shift
  : >"$CALLS"
  before=$(remote_tree)
  ! run "$@" || fail "a sync with $why exited 0 instead of refusing"
  writes=$(grep -E '^rsync|install-hooks|(mkdir|mv|rm|ln) ' "$CALLS" | head -n 1)
  [ -z "$writes" ] || fail "a sync with $why tried to write: $writes"
  [ "$(remote_tree)" = "$before" ] || fail "a refused sync ($why) changed the remote home"
}

setup_stack
commit_on "$new_sha" >"$host_sha"
expect_refusal "a newer commit on the host" testhost
expect_refusal "a newer commit on the host and --first-sync" --first-sync testhost
commit_on "$old_sha" >"$host_sha"
expect_refusal "a diverged commit on the host" testhost
echo 1111111111111111111111111111111111111111 >"$host_sha"
expect_refusal "a host commit the source does not know" testhost
echo HEAD >"$host_sha"
expect_refusal "a ref name recorded on the host" testhost
git -C "$stack" branch deadbeef "$old_sha"
echo deadbeef >"$host_sha"
expect_refusal "a hex branch name recorded on the host" testhost
printf '%s\n%s\n' "$old_sha" "$new_sha" >"$host_sha"
expect_refusal "two commits recorded on the host" testhost
git -C "$stack" tag -a -m t annotated "$old_sha"
git -C "$stack" rev-parse annotated >"$host_sha"
expect_refusal "a tag object recorded on the host" testhost
: >"$host_sha"
expect_refusal "an empty record on the host" --first-sync testhost

setup_stack
expect_refusal "no commit recorded on the host" testhost
grep -q -e '--first-sync' "$tmp/out" || fail "the refusal does not name --first-sync: $(cat "$tmp/out")"
run --first-sync testhost || fail "--first-sync did not sync: $(cat "$tmp/out")"
[ "$(cat "$host_sha" 2>/dev/null)" = "$new_sha" ] || fail "a first sync did not record the source commit"

setup_stack
echo "$old_sha" >"$host_sha"
run testhost || fail "a sync over an older commit failed: $(cat "$tmp/out")"
[ "$(cat "$host_sha")" = "$new_sha" ] || fail "a sync over an older commit did not record the new one"
run testhost || fail "a sync over the same commit failed: $(cat "$tmp/out")"
run --check testhost || fail "--check after a recorded sync failed"
grep -qx 'differ: 0' "$tmp/out" || fail "the recorded commit reads as drift: $(cat "$tmp/out")"

setup_stack
echo "$old_sha" >"$host_sha"
HOOKS_EXIT=2
! run testhost || fail "a sync with a failing install-hooks exited 0"
[ "$(cat "$host_sha")" = "$new_sha" ] || fail "an interrupted sync did not record the commit the host may hold"

setup_stack
from=$older
run --first-sync testhost || fail "a sync from the older machine failed: $(cat "$tmp/out")"
from=
HOOKS_EXIT=2
! run testhost || fail "a newer sync with a failing install-hooks exited 0"
HOOKS_EXIT=0
from=$older
run --check testhost || fail "--check from the older machine failed: $(cat "$tmp/out")"
from=
! grep -qx 'differ: 0' "$tmp/out" || fail "--check from the older machine calls an interrupted newer sync in sync"
from=$older
expect_refusal "an interrupted newer sync on the host" testhost
from=
run testhost || fail "a retry of an interrupted sync failed: $(cat "$tmp/out")"

setup_stack
HOOKS_EXIT=2
! run --first-sync testhost || fail "a first sync with a failing install-hooks exited 0"
HOOKS_EXIT=0
run testhost || fail "a retry of an interrupted first sync needs --first-sync: $(cat "$tmp/out")"

setup_stack
from=$older
run --first-sync testhost || fail "a sync from the older machine failed: $(cat "$tmp/out")"
from=
: >"$CALLS"
rm -rf "$CALLS.first"
overtaken_by="$tmp/local"
from=$older
! run testhost \
  || fail "an older sync went on after a newer one completed between its check and its claim"
from=
overtaken_by=
[ -d "$CALLS.first" ] || fail "the interleaved sync did not run"
! grep -q "^rsync .*$older/" "$CALLS" || fail "an overtaken sync ran rsync"
[ "$(cat "$host_sha")" = "$new_sha" ] || fail "an overtaken sync replaced the newer commit"
[ -s "$host_stamp" ] || fail "an overtaken sync removed the newer stamp"

setup_stack
cp -Rp "$stack/.git" "$stack/README.md" "$host_stack/"
echo "$old_sha" >"$host_sha"
from=$older
expect_refusal "a newer git checkout on the host" testhost
from=
rm "$host_sha"
from=$older
expect_refusal "a newer git checkout on the host and --first-sync" --first-sync testhost
from=
echo "edited on the host" >"$host_stack/README.md"
expect_refusal "tracked changes in the host's checkout" --first-sync testhost
echo new >"$host_stack/README.md"
echo broken >"$host_stack/.git/HEAD"
git -C "$stack" branch unreadable
expect_refusal "a host checkout git cannot read" --first-sync testhost

setup_stack
cp -Rp "$older/Projects/perseu-stack/.git" "$older/Projects/perseu-stack/README.md" "$host_stack/"
run --first-sync testhost || fail "a sync over a clean older checkout failed: $(cat "$tmp/out")"

setup_stack
run --first-sync testhost || fail "a sync before the untracked directory failed: $(cat "$tmp/out")"
mkdir "$stack/untracked"
echo v1 >"$stack/untracked/SKILL.md"
run --check testhost || fail "--check with an untracked directory failed: $(cat "$tmp/out")"
grep -qx 'differ: stale' "$tmp/out" || fail "--check misses a new untracked directory: $(cat "$tmp/out")"
expect_refusal "an untracked source directory" testhost

setup
HOOKS_OUT='' HOOKS_EXIT=0
mkdir -p "$tmp/remote/.agents"
echo 1111111111111111111111111111111111111111 >"$host_sha"
expect_refusal "no perseu-stack at the source and a commit recorded on the host" testhost

setup_stack
echo "$old_sha" >"$host_sha"
echo dirty >"$stack/README.md"
expect_refusal "uncommitted source edits" testhost
echo new >"$stack/README.md"
echo new >"$stack/untracked.md"
expect_refusal "untracked source files" testhost

setup_stack
rm -rf "$stack/.git"
echo "$old_sha" >"$host_sha"
expect_refusal "a source that is not a git checkout" testhost

setup
HOOKS_OUT='' HOOKS_EXIT=0
mkdir -p "$tmp/local/.agents" "$tmp/remote/.agents"
echo "laptop models" >"$tmp/local/.agents/pstack-models.md"
echo "host models" >"$tmp/remote/.agents/pstack-models.md"
run --check --deep testhost || fail "--check --deep with a models override failed: $(cat "$tmp/out")"
grep -qx 'differ: 2' "$tmp/out" || fail "a local models override reads as drift: $(cat "$tmp/out")"
run testhost || fail "a sync with a models override failed: $(cat "$tmp/out")"
! grep -q '^rsync .*pstack-models' "$CALLS" || fail "a local models override was copied to the host"
[ "$(cat "$tmp/remote/.agents/pstack-models.md")" = "host models" ] || fail "a sync with a models override changed the host's models"
echo "other models" >"$tmp/local/.agents/pstack-models.md"
run --check testhost || fail "--check with a models override failed: $(cat "$tmp/out")"
grep -qx 'differ: 0' "$tmp/out" || fail "an edited models override makes the host stale: $(cat "$tmp/out")"

rm "$tmp/local/.agents/pstack-models.md"
mkdir -p "$tmp/local/Projects/models/config"
echo "shared models" >"$tmp/local/Projects/models/config/pstack-models.md"
ln -s ../Projects/models/config/pstack-models.md "$tmp/local/.agents/pstack-models.md"
run --check --deep testhost || fail "--check --deep with a models link failed: $(cat "$tmp/out")"
grep -qx 'differ: 3' "$tmp/out" || fail "a host without the models link is not drift: $(cat "$tmp/out")"
: >"$CALLS"
run testhost || fail "a sync with a models link failed: $(cat "$tmp/out")"
grep -q "^rsync .*$tmp/local/.agents/pstack-models.md testhost:.agents/pstack-models.md$" "$CALLS" \
  || fail "the models link was not copied: $(grep '^rsync' "$CALLS")"

[ "$failures" -eq 0 ] || exit 1
echo "sync-skills.test.sh: ok"
