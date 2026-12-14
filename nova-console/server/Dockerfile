# syntax=docker/dockerfile:1
#
# The server of Nova Console, with the Nova that it starts for each database. The whole repository is needed to
# build it, so the build starts in its first folder:
#
#   docker build -f nova-console/server/Dockerfile -t nova-console .

# Keep this version the same as in rust-toolchain.toml.
FROM rust:1.90.0-slim-trixie AS nova
# Fewer jobs need less memory. Railway and small machines end builds that take too much.
ENV CARGO_BUILD_JOBS=4
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
RUN cargo build --release --locked -p nova-server \
    && mkdir -p /out/data && cp target/release/nova-server /out/ && rm -rf target

# Nova changes less often than the console, so it is built first and kept.
FROM nova AS build
COPY nova-console/server nova-console/server
RUN cd nova-console/server && cargo build --release --locked \
    && cp target/release/nova-console /out/ && rm -rf target

# Has the C library and certificates, but no shell or package manager.
FROM gcr.io/distroless/cc-debian13:nonroot
LABEL org.opencontainers.image.title="Nova Console" \
      org.opencontainers.image.source="https://github.com/adelekecode/Nova" \
      org.opencontainers.image.licenses="MIT"
COPY --from=build /out/nova-server /out/nova-console /usr/local/bin/
COPY LICENSE /usr/share/doc/nova/LICENSE
# 65532 is the user `nonroot`. A new Docker volume takes over the owner of this directory.
COPY --from=build --chown=65532:65532 /out/data /data

# No secrets here. They come from the host when the container starts.
ENV PORT=4401 NOVA_SERVER=/usr/local/bin/nova-server DATA_DIR=/data
EXPOSE 4401
USER 65532:65532

# The console is the first process, so it receives the SIGTERM of `docker stop` itself and can stop every database
# cleanly.
ENTRYPOINT ["nova-console"]
