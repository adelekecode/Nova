# The console starts a real Nova for each database, so the build needs the whole repository. It gets it from GitHub,
# which works with any root directory.
FROM rust:1.90.0-trixie AS build
WORKDIR /app
# Railway says which commit it deploys. Everywhere else it is the newest one of `main`.
ARG RAILWAY_GIT_COMMIT_SHA=main
RUN git clone https://github.com/adelekecode/Nova.git . && git checkout "$RAILWAY_GIT_COMMIT_SHA"
# It only names the tools for working on Nova. This image already has the right Rust.
RUN rm -f rust-toolchain.toml
RUN cargo build --release --locked -j 4 -p nova-server
RUN cargo build --release --locked -j 4 --manifest-path nova-console/server/Cargo.toml
RUN mkdir /data

# The finished image has only the two programs, and no shell. It runs as a user without rights.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=build /app/target/release/nova-server /app/nova-console/server/target/release/nova-console /usr/local/bin/
COPY --from=build --chown=nonroot:nonroot /data /data
ENV PORT=4401 NOVA_SERVER=/usr/local/bin/nova-server DATA_DIR=/data
EXPOSE 4401
CMD ["nova-console"]
