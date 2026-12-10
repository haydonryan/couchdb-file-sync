#!/usr/bin/env bash
# Run Miri undefined-behavior checks over couchdb-file-sync's unsafe-bearing
# test modules.
#
# All 49 `unsafe` blocks in this crate live in `#[cfg(test)]` modules that
# mutate process environment variables under a serializing mutex
# (`ENV_LOCK` / `INSTALL_ENV_LOCK`); production code contains no `unsafe`
# blocks. Miri verifies these blocks, plus the surrounding test code, for
# invalid pointers, aliasing violations, uninitialised reads, and data races.
#
# The recipe deliberately scopes Miri to modules that do not spawn processes
# or reach FFI-backed dependencies: Miri cannot execute foreign functions
# (bundled SQLite, aws-lc-rs TLS) or subprocess spawning, and reports those as
# unsupported operations rather than undefined behavior. The install/systemctl
# tests in `src/cli/commands.rs` mutate env vars but spawn fake `systemctl`
# processes, so they remain covered by `just test` instead.

set -euo pipefail

toolchain="${MIRI_TOOLCHAIN:-nightly-2026-11-08}"
export MIRIFLAGS="${MIRIFLAGS:+$MIRIFLAGS }-Zmiri-disable-isolation -Zmiri-ignore-leaks"

if ! cargo "+${toolchain}" miri --version >/dev/null 2>&1; then
  printf 'Miri is not installed for %s; run: rustup component add miri --toolchain %s\n' \
    "${toolchain}" "${toolchain}" >&2
  exit 1
fi

run() {
  printf '\n==> cargo +%s miri test -p couchdb-file-sync %s\n' "${toolchain}" "$*"
  cargo "+${toolchain}" miri test -p couchdb-file-sync "$@"
}

printf 'MIRIFLAGS=%s\n' "${MIRIFLAGS}"

# src/main.rs unit tests: HOME/XDG_CONFIG_HOME mutation helper under ENV_LOCK.
run --bin couchdb-file-sync

# src/config.rs tests: process env mutation under ENV_LOCK.
run --lib config::tests

# src/logging.rs tests: HOME mutation under ENV_LOCK.
run --lib logging::tests
