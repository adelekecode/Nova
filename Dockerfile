# syntax=docker/dockerfile:1

# Keep this version the same as in rust-toolchain.toml.
FROM rust:1.90.0-slim-trixie AS build
WORKDIR /src
COPY . .
# There is no .git directory here, so `INFO` can only show the commit if it is passed in:
#   docker build --build-arg NOVA_COMMIT="$(git rev-parse HEAD)" .
ARG NOVA_COMMIT
ARG TARGETARCH
# The caches make the next build on this machine faster, but aren't part of the image. That is why the
# programs are copied out of them.
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=nova-registry-${TARGETARCH} \
    --mount=type=cache,target=/src/target,id=nova-target-${TARGETARCH} \
    cargo build --release --locked -p nova-server -p nova-cli \
    && mkdir -p /out/bin /out/data \
    && cp target/release/nova-server target/release/nova-cli /out/bin/

# Has the C library and certificates, but no shell or package manager.
FROM gcr.io/distroless/cc-debian13:nonroot
LABEL org.opencontainers.image.title="Nova" \
      org.opencontainers.image.description="Time-series database (pre-alpha)" \
      org.opencontainers.image.source="https://github.com/adelekecode/Nova" \
      org.opencontainers.image.licenses="MIT"
COPY --from=build /out/bin/ /usr/local/bin/
COPY LICENSE THIRD-PARTY-LICENSES.txt /usr/share/doc/nova/
# 65532 is the user `nonroot`. A new volume takes over the owner of this directory, so that Nova can
# write to it.
COPY --from=build --chown=65532:65532 /out/data /data

# A container has its own 127.0.0.1, which nothing outside can reach. So Nova listens on all addresses, and only
# starts with a password in NOVA_PASSWORD or NOVA_PASSWORD_FILE, or with NOVA_ALLOW_WITHOUT_PASSWORD=true.
# These come before a configuration file. Use --listen and --data-dir to change them.
ENV NOVA_LISTEN=0.0.0.0:7422 \
    NOVA_DATA_DIR=/data
# Two heaps of memory for Nova's threads, and large blocks given back at once, which Nova would otherwise set itself.
# See docs/OPERATIONS.md.
ENV MALLOC_ARENA_MAX=2 \
    MALLOC_MMAP_THRESHOLD_=1048576
EXPOSE 7422
VOLUME /data
USER 65532:65532

# The server only answers once it has read its logs, which can take a while for a large one.
HEALTHCHECK --interval=10s --timeout=5s --start-period=60s CMD ["nova-cli", "DOCTOR"]

# Nova runs as the first process, so it receives the SIGTERM of `docker stop` itself.
ENTRYPOINT ["nova-server"]
