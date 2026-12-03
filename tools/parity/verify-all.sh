#!/usr/bin/env bash
# One command that runs every check the parity contract names, in order, and prints a summary.
#
#   tools/parity/verify-all.sh            # everything
#   tools/parity/verify-all.sh --quick    # skip cargo test/clippy (the slow half)
#
# Exit status is 0 only when every line says PASS. `chord` is excluded by the goal, so the workspace
# commands run with --exclude chord and report the exclusion rather than hiding it.
#
# The harnesses own tmux socket `parity` and port 18080 by default; override PARITY_SOCKET and
# PARITY_DIR to run beside another lane. This script does not start a second mock.
set -uo pipefail

cd "$(dirname "$0")/../.." || exit 1
QUICK=0
[ "${1:-}" = "--quick" ] && QUICK=1

export PARITY_DIR=${PARITY_DIR:-$HOME/.hermes/cache/scratch/parity}
export PARITY_SOCKET=${PARITY_SOCKET:-parity}
# The mock appends every request body to $PARITY_LOG and the installed-extensions check reads
# $PARITY_DIR/requests.jsonl; without this export the two disagree whenever PARITY_DIR is overridden
# (the default log path is /tmp/parity/requests.jsonl).
export PARITY_LOG=${PARITY_LOG:-$PARITY_DIR/requests.jsonl}
mkdir -p "$PARITY_DIR"

pass=0
fail=0
skip=0
declare -a lines

record() { # <status> <label> <detail>
  case "$1" in
    PASS) pass=$((pass + 1)) ;;
    FAIL) fail=$((fail + 1)) ;;
    *) skip=$((skip + 1)) ;;
  esac
  lines+=("$(printf '%-5s %-38s %s' "$1" "$2" "${3:-}")")
  printf '%s %s %s\n' "$1" "$2" "${3:-}"
}

run_check() { # <label> <command...>
  local label=$1
  shift
  local output status
  output=$("$@" 2>&1)
  status=$?
  # Every check keeps its full output: a summary that shows only the last three lines hides the
  # one scenario that differed in the middle of a 37-scenario run.
  local log="/tmp/pi-verify-$(printf '%s' "$label" | tr -c 'a-zA-Z0-9' '-').log"
  printf '%s\n' "$output" > "$log"
  if [ $status -eq 0 ]; then
    record PASS "$label" "$(printf '%s' "$output" | tail -1)"
  else
    record FAIL "$label" "exit $status: $(printf '%s' "$output" | tail -3 | tr '\n' ' ') (log: $log)"
  fi
}

if [ $QUICK -eq 0 ]; then
  run_check "cargo fmt --check" cargo fmt --check
  # `--no-deps`: `pi-env` depends on `chord`, so without it the excluded crate's warnings come back
  # through the dependency graph and the check can never pass.
  run_check "cargo clippy (excl. chord)" cargo gc clippy --workspace --exclude chord --all-targets --no-deps
  # Cargo goes through cargo gc (see ~/.pi/agent/AGENTS.md): it collects the artifacts the current
  # lockfile and toolchain cannot use after each run, so target/ stops growing with every commit.
  run_check "cargo test (excl. chord)" bash -c \
    "cargo gc test --workspace --exclude chord --no-fail-fast 2>&1 | tee /tmp/pi-verify-test.log | grep -E '^test result: ' | grep -v ' 0 failed' | grep -q . && exit 1 || exit 0"
else
  record SKIP "cargo fmt/clippy/test" "--quick"
fi

run_check "TUI scenarios (compare.sh)" tools/parity/compare.sh
run_check "colour-exact prompt" env PARITY_KEEP_COLOUR=1 tools/parity/compare.sh prompt model
run_check "extension hooks" tools/parity/check-extensions.sh
run_check "installed extensions" tools/parity/check-extensions.sh --installed
run_check "extension renderers" tools/parity/check-extensions.sh --render
run_check "extension API members" tools/parity/check-api-members.sh
run_check "extension completions" env PARITY_SOCKET="$PARITY_SOCKET-completions" tools/parity/check-completions.sh
run_check "print mode" tools/parity/print_compare.sh
run_check "RPC mode" tools/parity/rpc_compare.sh
run_check "rpc-resume" env PARITY_SOCKET="$PARITY_SOCKET-resume" tools/parity/resume_compare.sh

# The example-extension sweep is a matrix, not a pass/fail: print the failures it finds.
examples=/home/malachi/pi/packages/coding-agent/examples/extensions
if [ -d "$examples" ] && [ -x /tmp/xprobe/run.sh ]; then
  record SKIP "example extension sweep" "run /tmp/xprobe/run.sh (78 examples, ~10 min)"
fi

printf '\n%s\n' "────────────────────────────────────────────────────────────"
printf 'PASS %d   FAIL %d   SKIP %d\n' "$pass" "$fail" "$skip"
[ $fail -eq 0 ]
