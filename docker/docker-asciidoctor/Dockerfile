# Build pinned AsciiDoc HTML and PDF gems in the Chainguard Ruby dev stage.
# Diagrams are rendered separately in docker-plantuml and docker-bytefield.
FROM cgr.dev/chainguard/ruby@sha256:a73923062f43cf4d4b8cd9dfcc978b7fa4a1a9c7e9b304aac5edb8faab428476 AS build
USER root
RUN gem install --no-document --install-dir /opt/gems \
      asciidoctor:2.0.26 \
      asciidoctor-pdf:2.3.28 \
      rouge:5.1.0 \
    && rm -rf /opt/gems/cache/*.gem

# Shell-less runtime (Wolfi / Chainguard Ruby, multi-arch amd64 + arm64).
# USER 0 matches host bind-mount writes under CI Docker Engine and maps to the caller in rootless Podman.
FROM cgr.dev/chainguard/ruby@sha256:445b090b2a71a2cd8fc1de203fb9bb131b834cc0d25c376f3aaaa019d3a14bf7
USER 0
COPY --from=build /opt/gems /opt/gems
ENV GEM_HOME="/opt/gems" \
    GEM_PATH="/opt/gems:/usr/lib/ruby/gems/4.0.0" \
    PATH="/opt/gems/bin:${PATH}" \
    LANG="C.UTF-8" \
    LC_ALL="C.UTF-8"
