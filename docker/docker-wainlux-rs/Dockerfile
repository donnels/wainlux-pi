# Build on the Deck, run on the Pi Zero W (armv6). See ADR-022.
# From the repository root, run ./scripts/LASER_build.sh.

# Pinned multi-platform index for rust-musl-cross:arm-musleabihf.
FROM --platform=$BUILDPLATFORM ghcr.io/rust-cross/rust-musl-cross@sha256:90fc4876d17c21346e55dfd4a344924b72c3bb38380749647461cd9595174789 AS build
WORKDIR /w
COPY docker/ ./docker/
WORKDIR /w/docker
RUN RUSTFLAGS="-C target-cpu=arm1176jzf-s" cargo build --release --locked -p app -p hat-display --target arm-unknown-linux-musleabihf

# Extract only the ARMv6 ALSA tools, musl loader, and empty runtime directories.
# Alpine's package indexes are mutable, so verify the five runtime inputs after installing the pinned version.
FROM --platform=$BUILDPLATFORM docker.io/library/alpine@sha256:69447917796609cfd4bc55d0e4989e311549510ca3c5ee4eb768e25dce5f78bc AS audio
RUN mkdir -p /audio-root /scratch-dirs/tmp /scratch-dirs/data \
    && chmod 1777 /scratch-dirs/tmp \
    && apk --root /audio-root --arch armhf --initdb --no-scripts --allow-untrusted \
      --repositories-file /etc/apk/repositories --keys-dir /etc/apk/keys \
      add alsa-utils=1.2.16-r0 \
    && echo "16d66d1f898bcb244d97608465a77ccee6eb53cb3639180c42bdcfb401b58f5d  /audio-root/lib/ld-musl-armhf.so.1" | sha256sum -c - \
    && echo "f49a6109b4424505a199a094d34c4946cd1b3f50465e3b30db0538d8412ae19a  /audio-root/usr/bin/aplay" | sha256sum -c - \
    && echo "37226fd03b6dea36ffc5e731594ff7da92c1f783d15546297b514f4961f69d6f  /audio-root/usr/bin/amixer" | sha256sum -c - \
    && echo "1a0a74410f47810b41c4648ee38e4f179206cb9d2413d3fca3437d3911802462  /audio-root/usr/lib/libasound.so.2.0.0" | sha256sum -c - \
    && echo "fbcae1033c90a32bbda2d88296ba104ee0527dcbe2fec4380b1cee65f895b89c  /audio-root/usr/share/alsa/alsa.conf" | sha256sum -c -

# Runtime: shell-less scratch image (COPY only, so the workstation never runs ARM code).
FROM scratch
COPY --from=audio /scratch-dirs/tmp /tmp
COPY --from=audio /scratch-dirs/data /data
COPY --from=build /w/docker/target/arm-unknown-linux-musleabihf/release/laser-app /usr/local/bin/laser-app
COPY --from=build /w/docker/target/arm-unknown-linux-musleabihf/release/smoke /usr/local/bin/hat-display-smoke
COPY --from=build /w/docker/target/arm-unknown-linux-musleabihf/release/hat-audio-capture /usr/local/bin/hat-audio-capture
COPY --from=build /w/docker/target/arm-unknown-linux-musleabihf/release/hat-audio-beep /usr/local/bin/hat-audio-beep
COPY --from=audio /audio-root/lib/ld-musl-armhf.so.1 /lib/ld-musl-armhf.so.1
COPY --from=audio /audio-root/lib/libc.musl-armhf.so.1 /lib/libc.musl-armhf.so.1
COPY --from=audio /audio-root/usr/bin/aplay /usr/bin/aplay
COPY --from=audio /audio-root/usr/bin/arecord /usr/bin/arecord
COPY --from=audio /audio-root/usr/bin/amixer /usr/bin/amixer
COPY --from=audio /audio-root/usr/lib/libasound.so.2.0.0 /usr/lib/libasound.so.2.0.0
COPY --from=audio /audio-root/usr/lib/libasound.so.2 /usr/lib/libasound.so.2
COPY --from=audio /audio-root/usr/share/alsa /usr/share/alsa
COPY docker/materials.toml /etc/laser/materials.toml
COPY docker/tests.toml /etc/laser/tests.toml
COPY docker/use-cases /etc/laser/use-cases
COPY docker/jigs /etc/laser/jigs
COPY docker/compose/assets/DejaVuSansMono-LICENSE /usr/share/licenses/laser-app/DejaVuSansMono-LICENSE
ENV PATH=/usr/local/bin:/usr/bin:/bin \
    LISTEN=0.0.0.0:8081 \
    DATA_DIR=/data \
    MACHINE=k6 \
    LASER_PORT=/dev/ttyUSB0 \
    MATERIALS=/etc/laser/materials.toml \
    TEST_CATALOG=/etc/laser/tests.toml \
    USE_CASES=/etc/laser/use-cases \
    JIGS=/etc/laser/jigs
ARG SOURCE_REVISION=unknown
ENV SOURCE_REVISION=$SOURCE_REVISION
LABEL org.opencontainers.image.title="wainlux laser-app"
VOLUME /data
EXPOSE 8081
CMD ["/usr/local/bin/laser-app"]
