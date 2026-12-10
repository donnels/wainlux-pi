# Shared native toolchain for locked Rust checks and tests on the development host.
# Update the digest deliberately and record the change in docker/IMAGES.adoc.
FROM docker.io/library/rust@sha256:18f976945a72e7862f00f6aa3b3c96e4abb0db4316dbb098498b0eb1b936c915

# Pull in Alpine 3.24 security fixes the upstream rust:alpine image has not been rebuilt with yet.
RUN apk add --no-cache \
      busybox=1.37.0-r32 \
      busybox-binsh=1.37.0-r32 \
      ssl_client=1.37.0-r32 \
      libcrypto3=3.5.10-r0 \
      libssl3=3.5.10-r0 \
    && rustup component add rustfmt

WORKDIR /repo
