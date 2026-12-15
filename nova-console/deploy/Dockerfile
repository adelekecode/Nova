# The console for a VPS. GitHub builds both programs, where their build is cached, and this only packs them.
# `data` is an empty folder, so that the volume for the databases belongs to the user that runs the console.
FROM gcr.io/distroless/cc-debian13:nonroot
COPY nova-server nova-console /usr/local/bin/
COPY --chown=nonroot:nonroot data /data
ENV PORT=4401 NOVA_SERVER=/usr/local/bin/nova-server DATA_DIR=/data
EXPOSE 4401
CMD ["nova-console"]
