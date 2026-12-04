set dotenv-load := false

# Default recipe: list available recipes
default:
    @just --list

# Prepare development dependencies
setup:
    rustup component add clippy rustfmt llvm-tools-preview
    command -v cargo-llvm-cov >/dev/null || cargo install --locked cargo-llvm-cov
    cargo fetch --locked

# Run CLI in human mode (default)
run *args:
    cargo run --locked -- {{ args }}

# Run CLI in agent-facing mode
run-ai *args:
    AGENT=1 cargo run --locked -- {{ args }}

# Run test suite
test:
    cargo test --locked

# Fail under 90% line or function coverage
coverage:
    cargo llvm-cov --locked --fail-under-lines 90 --fail-under-functions 90

# Build the optimized binary into bin/
build:
    cargo build --release --locked
    mkdir -p bin
    cp target/release/issue-tracker bin/

# Run Clippy with warnings as errors
lint:
    cargo clippy --all-targets --locked -- -D warnings

# Format source code
fmt:
    cargo fmt

# Fail on unformatted files without rewriting them
fmt-check:
    cargo fmt -- --check

# Run every check CI and the release workflow run
check: fmt-check lint coverage

# Remove ignored, reinstallable outputs and expired scratch files
clean:
    #!/bin/sh
    set -eu
    git config --no-includes --file .cleanup --list >/dev/null
    targets=$(git config --no-includes --file .cleanup --get-all clean.path) || test "$?" -eq 1
    printf '%s\n' "$targets" | while IFS= read -r target; do
        case "$target" in
            '') continue ;;
            /*|../*|*/../*|*/..|..|.|./*|*/./*) exit 1 ;;
            */) [ -d "$target" ] && [ ! -L "${target%/}" ] || continue ;;
            *) [ -f "$target" ] && [ ! -L "$target" ] || continue ;;
        esac
        git --literal-pathspecs clean -fdX -- "$target"
    done
    if [ -d .tmp ] && [ ! -L .tmp ] && git check-ignore -q -- .tmp/; then
        find .tmp -xdev -mindepth 1 -maxdepth 1 -type f -mtime +0 -ctime +0 \
            -exec git --literal-pathspecs clean -fX -- {} +
    fi
