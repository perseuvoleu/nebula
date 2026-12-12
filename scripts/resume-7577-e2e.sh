#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd -P)
vn="$root/.agents/skills/verify-nebula/vn"
export NV_STATE="${NV_STATE:-/tmp/nv-7577-$$}"
export NV_EVIDENCE="${NV_EVIDENCE:-$root/.scratch/rex-protocols/reports}"
export NV_BIN="${NV_BIN:-$root/target/verify-nebula/debug/nebula}"

[ -x "$NV_BIN" ] || { echo "build nebula first: heavy .agents/skills/verify-nebula/vn build" >&2; exit 2; }
mkdir -p "$NV_EVIDENCE"

fake_bin=$(mktemp -d)
cleanup() {
  "$vn" down >/dev/null 2>&1 || true
  rm -rf "$fake_bin"
}
trap cleanup EXIT

session_id="11111111-2222-4333-8444-555555555555"

cat >"$fake_bin/pi" <<EOF
#!/usr/bin/env python3
import base64, hashlib, os, signal, sys, time

signal.signal(signal.SIGINT, signal.SIG_DFL)
token = os.environ.get("OSC7577_TOKEN", "")
if not token:
    sys.stdout.write("FAKE_PI_NO_TOKEN\n")
    sys.stdout.flush()
    sys.exit(1)

cwd = os.path.realpath(os.getcwd())
argv = ["pi", "--session", "$session_id"]
argv_b64 = ",".join(base64.b64encode(a.encode()).decode() for a in argv)
cwd_b64 = base64.b64encode(cwd.encode()).decode()
prefix = f"pid={os.getpid()}:time={int(time.time())}:argv={argv_b64}:cwd={cwd_b64}"
mac = hashlib.sha256(f"{prefix}:{token}".encode()).hexdigest()
sys.stdout.write(f"\x1b]7577;{prefix}:mac={mac}\x1b\\\\")
args_text = " ".join(sys.argv[1:])
sys.stdout.write(f"FAKE_PI_ARGV: pi {args_text}\n" if args_text else "FAKE_PI_ARGV: pi\n")
sys.stdout.write(f"FAKE_PI_CWD: {cwd}\n")
sys.stdout.write(f"FAKE_PI_READY:{os.environ.get('FAKE_PI_TAG', 'default')}\n")
sys.stdout.flush()
while True:
    time.sleep(60)
EOF
chmod +x "$fake_bin/pi"

export PATH="$fake_bin:$PATH"

wait_file() {
  local dir=$1 secs=${2:-10} i f
  for i in $(seq $((secs * 10))); do
    f=$(find "$dir" -maxdepth 1 -name '*.json' 2>/dev/null | head -n 1 || true)
    if [ -n "$f" ] && [ -s "$f" ]; then
      echo "$f"
      return 0
    fi
    sleep 0.1
  done
  echo "no resume json appeared in $dir within ${secs}s" >&2
  return 1
}

wait_gone() {
  local path=$1 secs=${2:-10} i
  for i in $(seq $((secs * 10))); do
    if [ ! -e "$path" ]; then return 0; fi
    sleep 0.1
  done
  echo "resume file still exists after ${secs}s: $path" >&2
  return 1
}

assert_contains() {
  local file=$1 needle=$2
  if ! grep -qF -- "$needle" "$file"; then
    echo "FAIL: $file missing '$needle'" >&2
    return 1
  fi
}

"$vn" up
"$vn" doctor

subproj=$(cd "$NV_STATE/repo" && mkdir -p subproj && cd subproj && pwd -P)

"$vn" tui
"$vn" keys T
"$vn" wait "INPUT" 15
"$vn" keys -l "cd '$subproj' && pi"
"$vn" keys Enter
"$vn" wait "FAKE_PI_READY:default" 15

resume_file=$(wait_file "$NV_STATE/data/resume" 10)
assert_contains "$resume_file" "$session_id"
assert_contains "$resume_file" "$subproj"
"$vn" shot 12-before-restart >/dev/null

"$vn" restart
[ -s "$resume_file" ] || { echo "FAIL: resume file vanished across daemon restart: $resume_file" >&2; exit 1; }

"$vn" tui
"$vn" wait "term-1" 15
"$vn" keys Enter
"$vn" wait "FAKE_PI_ARGV: pi --session $session_id" 15
"$vn" wait "FAKE_PI_CWD: $subproj" 15
"$vn" shot 12-resumed-pi >/dev/null
assert_contains "$NV_EVIDENCE/12-resumed-pi.txt" "FAKE_PI_ARGV: pi --session $session_id"
assert_contains "$NV_EVIDENCE/12-resumed-pi.txt" "FAKE_PI_CWD: $subproj"

"$vn" keys C-c
"$vn" wait '$' 15
"$vn" keys -l 'printf "POST_CTRLC_PWD=%s\nPOST_CTRLC_SHELL=%s\n" "$(pwd -P)" "$(ps -o command= -p $$)"'
"$vn" keys Enter
"$vn" wait "POST_CTRLC_PWD=$subproj" 15
"$vn" wait "POST_CTRLC_SHELL=/bin/sh -l" 15
"$vn" shot 12-after-ctrlc >/dev/null
assert_contains "$NV_EVIDENCE/12-after-ctrlc.txt" "POST_CTRLC_PWD=$subproj"
assert_contains "$NV_EVIDENCE/12-after-ctrlc.txt" "POST_CTRLC_SHELL=/bin/sh -l"

"$vn" keys -l "FAKE_PI_TAG=pre-close pi"
"$vn" keys Enter
"$vn" wait "FAKE_PI_READY:pre-close" 15
resume_file=$(wait_file "$NV_STATE/data/resume" 10)
[ -s "$resume_file" ] || { echo "FAIL: expected live resume file before closing tab" >&2; exit 1; }

"$vn" keys C-q
"$vn" keys d
"$vn" wait "Close" 10
"$vn" keys Enter
wait_gone "$resume_file" 10
"$vn" shot 12-after-close >/dev/null
if grep -qF -- "term-1" "$NV_EVIDENCE/12-after-close.txt"; then
  echo "FAIL: term-1 still shown in $NV_EVIDENCE/12-after-close.txt" >&2
  exit 1
fi

"$vn" nebula agent new --project repo --worktree main --name AgentCheck >/dev/null
"$vn" nebula agent send AgentCheck --project repo 'printf "AGENT_OSC7577=[%s]\n" "${OSC7577_TOKEN:-UNSET}"' >/dev/null
"$vn" wait "AgentCheck" 15
"$vn" keys Enter
"$vn" wait "AGENT_OSC7577=[UNSET]" 15
"$vn" shot 12-agent-no-token >/dev/null
assert_contains "$NV_EVIDENCE/12-agent-no-token.txt" "AGENT_OSC7577=[UNSET]"

echo "resume-7577-e2e: ok"
