# Build on the Deck, run on the Pi Zero W (armv6). See ADR-022.
# From the repository root, run ./scripts/LASER_build.sh.

# Pinned multi-platform index for rust-musl-cross:arm-musleabihf.
FROM --platform=$BUILDPLATFORM ghcr.io/rust-cross/rust-musl-cross@sha256:90fc4876d17c21346e55dfd4a344924b72c3bb38380749647461cd9595174789 AS build
WORKDIR /w
COPY docker/ ./docker/
WORKDIR /w/docker
RUN RUSTFLAGS="-C target-cpu=arm1176jzf-s" cargo build --release --locked -p app -p hat-display --target arm-unknown-linux-musleabihf

# Extract only the ARMv6 ALSA command and library. Alpine's package indexes are
# mutable, so verify the three runtime inputs after installing the pinned version.
FROM --platform=$BUILDPLATFORM docker.io/library/alpine@sha256:bc21487101ae47172509130ee1092cc273a831968d64b617776d1f69c81e42ab AS audio
RUN mkdir -p /audio-root \
    && apk --root /audio-root --arch armhf --initdb --no-scripts --allow-untrusted \
      --repositories-file /etc/apk/repositories --keys-dir /etc/apk/keys \
      add alsa-utils=1.2.12-r2 \
    && echo "2c71f2c2abc42466bb968435b1d24bbf163a353aedf0a037d1e81d59b0b367af  /audio-root/usr/bin/aplay" | sha256sum -c - \
    && echo "cef14032d5cb44b7c08c48979a8908a34d8f6fab267259971428ae7d1aaba4c2  /audio-root/usr/bin/amixer" | sha256sum -c - \
    && echo "749b83cbd8946253d80006c57905dba842dc9d8d5b5ce457413cc7a92f65cae7  /audio-root/usr/lib/libasound.so.2.0.0" | sha256sum -c - \
    && echo "fbcae1033c90a32bbda2d88296ba104ee0527dcbe2fec4380b1cee65f895b89c  /audio-root/usr/share/alsa/alsa.conf" | sha256sum -c -

# Runtime: COPY only, so the workstation never runs ARM code.
# Pinned multi-platform Alpine 3.21 index, including linux/arm/v6.
FROM docker.io/library/alpine@sha256:bc21487101ae47172509130ee1092cc273a831968d64b617776d1f69c81e42ab
COPY --from=build /w/docker/target/arm-unknown-linux-musleabihf/release/laser-app /usr/local/bin/laser-app
COPY --from=build /w/docker/target/arm-unknown-linux-musleabihf/release/smoke /usr/local/bin/hat-display-smoke
COPY --from=build /w/docker/target/arm-unknown-linux-musleabihf/release/hat-audio-capture /usr/local/bin/hat-audio-capture
COPY --from=build /w/docker/target/arm-unknown-linux-musleabihf/release/hat-audio-beep /usr/local/bin/hat-audio-beep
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
ENV LISTEN=0.0.0.0:8081 \
    DATA_DIR=/data \
    MACHINE=k6 \
    LASER_PORT=/dev/ttyUSB0 \
    MATERIALS=/etc/laser/materials.toml \
    TEST_CATALOG=/etc/laser/tests.toml \
    USE_CASES=/etc/laser/use-cases \
    JIGS=/etc/laser/jigs
VOLUME /data
EXPOSE 8081
CMD ["laser-app"]
