# Build this from the main folder of the repository, because the console runs Nova itself:
#   docker build -f nova-console/server/Dockerfile .
FROM rust:1.90.0-slim-trixie AS build
WORKDIR /app
COPY . .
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
