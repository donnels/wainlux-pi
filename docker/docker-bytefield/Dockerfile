FROM docker.io/library/node@sha256:a34ab6d7f6f4813f4d0c5469d74685604b962fbdbf5793a7bc7b4998ecb867c8 AS build

# Pin the SVG background helper runtime and the SVG-to-PNG renderer.
# The busybox and OpenSSL pins pull in fixes the node image has not been rebuilt with yet.
RUN apk add --no-cache \
    busybox=1.37.0-r32 \
    busybox-binsh=1.37.0-r32 \
    ssl_client=1.37.0-r32 \
    libcrypto3=3.5.10-r0 \
    libssl3=3.5.10-r0 \
    python3=3.14.11-r0 \
    rsvg-convert=2.62.3-r0 \
    font-dejavu=2.37-r6

COPY docker/add_svg_background.py docker/bytefield_render.py /usr/local/bin/

COPY docker/package.json docker/package-lock.json /opt/bytefield/
RUN cd /opt/bytefield \
    && npm ci --ignore-scripts --omit=dev \
    && rm -rf /usr/local/lib/node_modules/npm /usr/local/lib/node_modules/corepack \
    && rm -f /usr/local/bin/npm /usr/local/bin/npx /usr/local/bin/corepack /usr/local/bin/yarn /usr/local/bin/yarnpkg
COPY docker/strip_rootfs.py /strip_rootfs.py
RUN python3 /strip_rootfs.py \
    && mkdir -p /rootfs/opt /rootfs/diagrams \
    && cp -a /opt/bytefield /rootfs/opt/bytefield

# Shell-less runtime: node, python3 and rsvg-convert; no busybox or apk.
FROM scratch
COPY --from=build /rootfs/ /
ENV PATH=/usr/local/bin:/usr/bin:/bin \
    LANG=C.UTF-8 \
    XDG_CACHE_HOME=/tmp
RUN ["python3", "-c", "import shutil, subprocess; assert shutil.which('sh') is None; subprocess.run(['node', '/opt/bytefield/node_modules/bytefield-svg/cli.js', '--help'], check=True, stdout=subprocess.DEVNULL); subprocess.run(['rsvg-convert', '--version'], check=True, stdout=subprocess.DEVNULL)"]
WORKDIR /diagrams
USER 1000:1000

ENTRYPOINT ["python3", "/usr/local/bin/bytefield_render.py"]
CMD ["--help"]
