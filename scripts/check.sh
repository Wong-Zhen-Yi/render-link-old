#!/usr/bin/env bash
# Runs formatting, clippy on every target, and tests using the dev profile.
set -uo pipefail

cd "$(git rev-parse --show-toplevel)" || exit 1

if [[ -z "${CARGO_BUILD_JOBS:-}" ]]; then
    cores=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo "${NUMBER_OF_PROCESSORS:-2}")
    export CARGO_BUILD_JOBS=$((cores > 1 ? cores / 2 : 1))
fi

failed=()
check() {
    echo "==> $*"
    "$@" || failed+=("$*")
}

check cargo fmt --check
check cargo clippy --all-targets -- -D warnings
check cargo test --no-fail-fast "$@"

if ((${#failed[@]})); then
    printf 'FAILED: %s\n' "${failed[@]}" >&2
    exit 1
fi
echo "All checks passed."
