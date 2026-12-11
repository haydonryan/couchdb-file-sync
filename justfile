set positional-arguments

default:
    @just --list

build:
    cargo build --workspace

semver:
    cargo semver-checks check-release --baseline-rev "$(git describe --tags --abbrev=0)"

check:
    cargo check --workspace
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets --all-features -- -D warnings -W clippy::pedantic -W clippy::nursery
    cargo audit
    cargo deny check all
    ./scripts/verify-no-matrix-literals.sh

install:
    cargo install --path . --bin couchdb-file-sync --target-dir "${CARGO_TARGET_DIR:-target}"

run *args:
    cargo run --bin couchdb-file-sync -- {{args}}

test:
    #!/usr/bin/env bash
    set -euo pipefail
    if command -v cargo-nextest >/dev/null 2>&1; then
      cargo nextest run --workspace --no-fail-fast
    else
      cargo test --workspace
    fi
    ./scripts/test-pre-commit-staged-snapshot.sh

miri:
    ./scripts/miri-check.sh

pre-commit:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo fmt --all
    ./scripts/verify-staged-formatting.sh
    cargo clippy --workspace --all-targets --all-features -- -D warnings -W clippy::pedantic -W clippy::nursery
    cargo audit
    cargo deny check all
    cargo test
    ./scripts/scan-staged-secrets.sh


docker-deploy:
    COMPOSE_FILE=docker-compose.yml
    if [ -f compose.yaml ]; then
    COMPOSE_FILE=compose.yaml
    elif [ -f compose.yml ]; then
    COMPOSE_FILE=compose.yml
    elif [ -f docker-compose.yaml ]; then
    COMPOSE_FILE=docker-compose.yaml
    fi
    if command -v docker-compose >/dev/null 2>&1; then
    docker-compose -f "$COMPOSE_FILE" up -d --build
    else
    docker compose -f "$COMPOSE_FILE" up -d --build
    fi

benchmark:
    ./scripts/benchmark.sh

dep-bump:
    ./scripts/update-dependencies.sh

# Sweep stale Cargo target artifacts while keeping artifacts resolved by build/test.
gc-target:
    cargo mark-sweep --cmd "build --workspace" --cmd "test --no-run --workspace"

# Preview the same sweep without deleting anything.
gc-target-dry:
    cargo mark-sweep --dry-run --cmd "build --workspace" --cmd "test --no-run --workspace"
