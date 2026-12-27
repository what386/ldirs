set positional-arguments

default:
    just --list

fmt:
    cargo fmt --all

lint:
    cargo fmt --all -- --check
    cargo clippy --locked --all-targets -- -D warnings

test:
    cargo test --locked --all-targets

verify-release:
    just lint
    just test

run *args:
    cargo run -- {{args}}


prepare version:
    scripts/release/prepare.sh "$1"

promote:
    scripts/release/promote.sh

publish version:
    scripts/release/publish.sh "$1"
    git switch dev
    printf "ready" > .release-state

resync:
    scripts/release/resync.sh
