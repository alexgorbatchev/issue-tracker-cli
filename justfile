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
