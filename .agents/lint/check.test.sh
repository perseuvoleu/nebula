#!/usr/bin/env bash
# Pins the exit-code contract the perseu-stack hooks rely on: 0 clean, 1 findings, 2 broken check.
set -u
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
failures=0

repo=$tmp/repo
mkdir -p "$repo/.agents/lint" "$repo/crates/demo/src" "$repo/vendor/old/src" "$repo/docs"
cp "$here/check" "$repo/.agents/lint/check"
cp "$here/../../rustfmt.toml" "$repo/rustfmt.toml"
printf '[workspace]\nresolver = "2"\nmembers = ["crates/demo"]\n' >"$repo/Cargo.toml"
printf '[package]\nname = "demo"\nversion = "0.1.0"\nedition = "2021"\n' >"$repo/crates/demo/Cargo.toml"
printf 'pub mod formatted;\npub mod lint;\npub mod unformatted;\n' >"$repo/crates/demo/src/lib.rs"
printf 'pub fn one() -> u8 {\n    1\n}\n' >"$repo/crates/demo/src/formatted.rs"
printf 'pub fn two() -> u8 {\n    2\n}\n\npub fn three( )->u8{3}\n' >"$repo/crates/demo/src/unformatted.rs"
: >"$repo/crates/demo/src/lint.rs"
printf 'pub fn vendored( )->u8{3}\n' >"$repo/vendor/old/src/lib.rs"
echo '# notes' >"$repo/docs/notes.md"

# expect <name> <exit code> <output pattern, grep -E, '' for none> <check args...>
expect() {
  local name=$1 code=$2 pattern=$3 out got
  shift 3
  out=$(cd "$repo" && .agents/lint/check "$@" 2>&1)
  got=$?
  if [ "$got" -ne "$code" ]; then
    failures=$((failures + 1)); printf 'FAIL %s: exit %s, want %s\n%s\n' "$name" "$got" "$code" "$out"
  elif [ -n "$pattern" ] && ! printf '%s\n' "$out" | grep -qE "$pattern"; then
    failures=$((failures + 1)); printf 'FAIL %s: no line matching %s in\n%s\n' "$name" "$pattern" "$out"
  elif printf '%s' "$out" | grep -q "$(printf '\033')"; then
    failures=$((failures + 1)); printf 'FAIL %s: output has ANSI colour\n' "$name"
  else
    printf 'ok   %s\n' "$name"
  fi
}

expect "a formatted, clippy-clean file passes" 0 '' crates/demo/src/formatted.rs
expect "an unformatted file is a finding at its first differing line" 1 '^crates/demo/src/unformatted\.rs:5: ' crates/demo/src/unformatted.rs
expect "a finding in the second Rust argument is reported" 1 '^crates/demo/src/unformatted\.rs:5: ' crates/demo/src/formatted.rs crates/demo/src/unformatted.rs
expect "a formatted parent passes with an unformatted child" 0 '' crates/demo/src/lib.rs
printf 'pub fn same(a: u8) -> bool {\n    a == a\n}\n' >"$repo/crates/demo/src/lint.rs"
expect "a clippy finding names the touched file and line" 1 '^crates/demo/src/lint\.rs:2: ' crates/demo/src/lint.rs
expect "a non-Rust path is not checked" 0 '' docs/notes.md
expect "a vendored file is not checked" 0 '' vendor/old/src/lib.rs
expect "a missing file is not checked" 0 '' crates/demo/src/gone.rs
expect "a denied lint outside the edited files blocks a clean result" 1 '^crates/demo/src/lint\.rs:2: .*outside the edited files.*clippy::eq_op' crates/demo/src/formatted.rs
printf 'pub fn broken() -> u8 { "wrong" }\n' >"$repo/crates/demo/src/lint.rs"
expect "a compiler error in a sibling names its location outside the edited files" 1 '^crates/demo/src/lint\.rs:1: .*outside the edited files.*E0308' crates/demo/src/formatted.rs
mkdir "$tmp/failing-cargo"
cat >"$tmp/failing-cargo/cargo" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' 'error: build failed' 'error: dependency manifest unreadable' '  caused by: permission denied' >&2
exit 101
STUB
chmod +x "$tmp/failing-cargo/cargo"
PATH="$tmp/failing-cargo:$PATH" expect "an unlocated failure reports the last cargo error" 2 'cargo clippy exited 101.*error: dependency manifest unreadable$' crates/demo/src/formatted.rs
mkdir "$tmp/without-cargo"
for tool in bash dirname rustfmt; do ln -s "$(command -v "$tool")" "$tmp/without-cargo/$tool"; done
out=$(cd "$repo" && PATH="$tmp/without-cargo" .agents/lint/check crates/demo/src/formatted.rs 2>&1)
got=$?
if [ "$got" -eq 2 ] && [[ "$out" == *cargo* ]] && [ "$(printf '%s\n' "$out" | wc -l)" -eq 1 ]; then printf 'ok   %s\n' "without cargo the check says it cannot run"
else failures=$((failures + 1)); printf 'FAIL without cargo: exit %s, want 2 with one line naming cargo\n%s\n' "$got" "$out"; fi

[ "$failures" -eq 0 ] || { echo "$failures failed"; exit 1; }
echo "all passed"
