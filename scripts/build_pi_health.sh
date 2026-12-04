#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
CARGO_CACHE="wainlux-pi-cargo-registry"
CARGO_TARGET="wainlux-pi-cargo-target"

source "$SCRIPT_DIR/lib/container.sh"
RUST_IMAGE="$(container_require_image rust-toolchain)"
ARM_BUILD_IMAGE="ghcr.io/rust-cross/rust-musl-cross@sha256:90fc4876d17c21346e55dfd4a344924b72c3bb38380749647461cd9595174789"
AARCH64_BUILD_IMAGE="ghcr.io/rust-cross/rust-musl-cross@sha256:02e790506c5f15a533bc05b3af8719b16a8a2314480f6f0fdc0166432035d9b4"

container_host run --rm \
    -v "$REPO_ROOT:/repo" \
    -v "$CARGO_CACHE:/usr/local/cargo/registry" \
    -v "$CARGO_TARGET:/target" \
    -w /repo \
    -e CARGO_TARGET_DIR=/target \
    "$RUST_IMAGE" \
    cargo test --locked --manifest-path pi-health/Cargo.toml

container_host run --rm \
    -v "$REPO_ROOT:/repo" \
    -v "$CARGO_CACHE:/usr/local/cargo/registry" \
    -v "$CARGO_TARGET:/target" \
    -w /repo \
    -e CARGO_TARGET_DIR=/target \
    -e RUSTFLAGS="-C target-cpu=arm1176jzf-s" \
    "$ARM_BUILD_IMAGE" \
    cargo build --release --locked \
        --manifest-path pi-health/Cargo.toml \
        --target arm-unknown-linux-musleabihf

container_host run --rm \
    -v "$REPO_ROOT:/repo" \
    -v "$CARGO_CACHE:/usr/local/cargo/registry" \
    -v "$CARGO_TARGET:/target" \
    -w /repo \
    -e CARGO_TARGET_DIR=/target \
    "$AARCH64_BUILD_IMAGE" \
    cargo build --release --locked \
        --manifest-path pi-health/Cargo.toml \
        --target aarch64-unknown-linux-musl

for target in arm-unknown-linux-musleabihf; do
    container_host run --rm \
        -v "$CARGO_TARGET:/target" \
        --entrypoint sh \
        "$ARM_BUILD_IMAGE" \
        -c "/usr/bin/llvm-strip /target/$target/release/spare"

    mkdir -p "$REPO_ROOT/pi-health/target/$target/release"
    container_host run --rm \
        -v "$CARGO_TARGET:/target:ro" \
        -v "$REPO_ROOT/pi-health/target:/out" \
        --entrypoint cp \
        "$ARM_BUILD_IMAGE" \
        "/target/$target/release/spare" \
        "/out/$target/release/spare"
done

container_host run --rm \
    -v "$CARGO_TARGET:/target" \
    --entrypoint sh \
    "$AARCH64_BUILD_IMAGE" \
    -c '/usr/bin/llvm-strip /target/aarch64-unknown-linux-musl/release/spare'

mkdir -p "$REPO_ROOT/pi-health/target/aarch64-unknown-linux-musl/release"
container_host run --rm \
    -v "$CARGO_TARGET:/target:ro" \
    -v "$REPO_ROOT/pi-health/target:/out" \
    --entrypoint cp \
    "$AARCH64_BUILD_IMAGE" \
    /target/aarch64-unknown-linux-musl/release/spare \
    /out/aarch64-unknown-linux-musl/release/spare
