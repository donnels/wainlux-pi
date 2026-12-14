# Build hash-locked Python dependencies in the Chainguard dev stage.
FROM cgr.dev/chainguard/python@sha256:6faefdaf13adac7ad35c99a63a3f5e96c8ca2a30896d9ba882e535e89da178d1 AS build
USER root
WORKDIR /build
COPY docker/requirements.txt .
RUN python -m venv /opt/venv \
    && /opt/venv/bin/pip install --no-cache-dir --only-binary=:all: --require-hashes -r requirements.txt \
    && /opt/venv/bin/pip uninstall -y pip
COPY docker/app/ /build/app/
RUN cd /build/app && /opt/venv/bin/python -m unittest -q test_mcp_server

# Shell-less, non-root runtime (Wolfi / Chainguard Python, multi-arch amd64 + arm64).
FROM cgr.dev/chainguard/python@sha256:d8ff1d44bbfbff05a16cddf89034db28b13ad4a53ff9064b131f543970adec96
WORKDIR /app
COPY --from=build /opt/venv /opt/venv
COPY docker/app/mcp_server.py ./
ENV PATH="/opt/venv/bin:${PATH}" \
    VIRTUAL_ENV="/opt/venv" \
    MCP_HOST=0.0.0.0 \
    MCP_PORT=8082
EXPOSE 8082
ENTRYPOINT ["/opt/venv/bin/python"]
CMD ["/app/mcp_server.py"]
