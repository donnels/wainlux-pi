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

# 32-bit Pi Zero/1 and 64-bit Pi 3/4/5 builds.
for build in "arm-unknown-linux-musleabihf|$ARM_BUILD_IMAGE|-C target-cpu=arm1176jzf-s" \
             "aarch64-unknown-linux-musl|$AARCH64_BUILD_IMAGE|"; do
    IFS='|' read -r target image rustflags <<< "$build"
    container_host run --rm \
        -v "$REPO_ROOT:/repo" \
        -v "$CARGO_CACHE:/usr/local/cargo/registry" \
        -v "$CARGO_TARGET:/target" \
        -w /repo \
        -e CARGO_TARGET_DIR=/target \
        -e RUSTFLAGS="$rustflags" \
        "$image" \
        cargo build --release --locked \
            --manifest-path pi-health/Cargo.toml \
            --target "$target"

    container_host run --rm \
        -v "$CARGO_TARGET:/target" \
        --entrypoint sh \
        "$image" \
        -c "/usr/bin/llvm-strip /target/$target/release/spare"

    mkdir -p "$REPO_ROOT/pi-health/target/$target/release"
    container_host run --rm \
        -v "$CARGO_TARGET:/target:ro" \
        -v "$REPO_ROOT/pi-health/target:/out" \
        --entrypoint cp \
        "$image" \
        "/target/$target/release/spare" \
        "/out/$target/release/spare"
done
