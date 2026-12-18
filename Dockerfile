# Build stage: compile the release binary. SQLite is bundled into it and the
# migrations are embedded, so the runtime image needs nothing else.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY build.rs ./
COPY migrations ./migrations
RUN cargo build --release --locked \
    && mkdir /empty-data

# Runtime: distroless (glibc + libgcc, no shell, no package manager). Debian 12
# matches the bookworm build stage's glibc.
FROM gcr.io/distroless/cc-debian12
COPY --from=build /src/target/release/prophecy-companion-server /usr/local/bin/prophecy-companion-server

# SQLite lives on a volume mounted at /data (compose `pcs-data`, a Railway
# Volume...) so data survives container replacement. No VOLUME instruction:
# some hosts (Railway) reject it, and compose mounts the volume anyway.
# UID 1000 is the user the old Python image ran as: existing `pcs-data`
# volumes are owned by it, so an upgrade can still write to them.
COPY --from=build --chown=1000:1000 /empty-data /data
ENV PCS_DATABASE_URL=/data/prophecy.db
USER 1000:1000
VOLUME /data
EXPOSE 8000

# No curl in a distroless image: the binary probes /healthz itself.
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD ["/usr/local/bin/prophecy-companion-server", "--healthcheck"]

# Runs its migrations on startup, then serves on PCS_HOST:PCS_PORT.
ENTRYPOINT ["/usr/local/bin/prophecy-companion-server"]
