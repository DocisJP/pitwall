#!/usr/bin/env bash
# Runs every check CI runs, in the same order, and stops at the first that fails.
#
#   scripts/check.sh           everything: lints, tests, cargo-deny
#   scripts/check.sh --quick   lints only (what the CI `lint` job runs)
#   scripts/check.sh --tools   prints the pinned tools as name@version, comma-separated (CI installs
#                              these with taiki-e/install-action)
#
# The versions below are the ones CI uses. A different local version can report different things,
# so it is an error: install the pinned one (see CONTRIBUTING.md).
set -euo pipefail

TYPOS=1.53.0
ACTIONLINT=1.7.12 # CI downloads it by checksum: update the hash in ci.yml with it
ZIZMOR=1.33.1
SHELLCHECK=0.12.0
CARGO_MACHETE=0.10.1
CARGO_DENY=0.22.3
JSCPD=5.4.4 # run through npx, which fetches exactly this version

mode=full
case "${1:-}" in
  "") ;;
  --quick) mode=quick ;;
  --tools)
    echo "typos@$TYPOS,zizmor@$ZIZMOR,shellcheck@$SHELLCHECK,cargo-machete@$CARGO_MACHETE,cargo-deny@$CARGO_DENY"
    exit 0
    ;;
  *)
    echo "usage: scripts/check.sh [--quick | --tools]" >&2
    exit 2
    ;;
esac

cd "$(git rev-parse --show-toplevel)"

fail() {
  echo "check.sh: $*" >&2
  exit 1
}

# need <command> <version> [<args that print the version>]
need() {
  local cmd=$1 want=$2
  shift 2
  command -v "$cmd" >/dev/null || fail "$cmd is not installed (CI uses $want)"
  local got
  got=$("$cmd" "${@:---version}" 2>&1) || fail "$cmd ${*:---version} failed: $got"
  [[ $got == *"$want"* ]] || fail "$cmd: found '${got%%$'\n'*}', CI uses $want"
}

step() {
  local name=$1
  shift
  echo "==> $name"
  "$@" || fail "$name failed. Rerun: $*"
}

need cargo-machete "$CARGO_MACHETE"
need typos "$TYPOS"
need actionlint "$ACTIONLINT" -version
need zizmor "$ZIZMOR"
need shellcheck "$SHELLCHECK"
command -v npx >/dev/null || fail "npx (Node.js) is not installed: it runs jscpd"
[ "$mode" = quick ] || need cargo-deny "$CARGO_DENY"

step "rustfmt" cargo fmt --check
step "private paths and emails" scripts/check-public-text.sh
step "spelling (typos, config in _typos.toml)" typos
step "shell scripts (shellcheck)" shellcheck scripts/*.sh
step "workflows (actionlint)" actionlint
step "workflows (zizmor)" zizmor --offline .github/workflows
step "duplicate code (jscpd, config in .jscpd.json)" npx --yes "jscpd@$JSCPD"
step "unused dependencies (cargo-machete)" cargo machete
step "clippy" cargo clippy --locked --all-targets -- -D warnings

# The committed suites only. The two `local` places hold real data and are ignored by git, and
# `eval check` does not scan them for secrets: a file forced into git there is an error.
eval_check() {
  local suites=() file tracked
  tracked=$(git ls-files -- ':(glob)evals/local/**' ':(glob)evals/*/local/**') || return 1
  [ -z "$tracked" ] || {
    printf 'tracked by git under a local folder of evals/, which is for real data:\n%s\n' "$tracked" >&2
    return 1
  }
  while IFS= read -r file; do
    suites+=("${file%/suite.toml}")
  done < <(git ls-files -- ':(glob)evals/*/suite.toml')
  [ "${#suites[@]}" -gt 0 ] || {
    echo "no suite.toml committed under evals/" >&2
    return 1
  }
  cargo run --locked --quiet -- eval check "${suites[@]}"
}
step "eval suites (pitwall eval check)" eval_check

if [ "$mode" = full ]; then
  step "tests" cargo test --locked --no-fail-fast
  step "dependencies (cargo-deny)" cargo deny check --warn=unmaintained
fi

echo "check.sh: all $mode checks passed"
