# syntax=docker/dockerfile:1

# single-page: the server (crates/server). Build context is the repo root;
# runtime state (sites/) lives on the Kamal volume at /app/sites.
#
# The sandbox's JS runtime is a checked-in artifact (crates/sandbox/src/js/)
# and the injected client is embedded from crates/server/src/inject.js, so
# nothing here needs Bun or npm. .dockerignore keeps the context to what the
# build reads.

# --- build ----------------------------------------------------------------------
FROM rust:1.100-slim-trixie AS build
WORKDIR /src

# QuickJS and SQLite are compiled from source by their -sys crates (cc only).
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p singlepage-server \
    && cp target/release/singlepage-server /usr/local/bin/singlepage-server

# --- the binary -----------------------------------------------------------------
# Only the compiled server. CI (.github/workflows/image.yml) compiles on the
# runner, where the Rust cache persists, and replaces this stage with
# `--build-context server-bin=<dir holding singlepage-server>`; BuildKit then
# skips the build stage entirely.
FROM scratch AS server-bin
COPY --from=build /usr/local/bin/singlepage-server /singlepage-server

# --- runtime --------------------------------------------------------------------
FROM debian:trixie-slim AS release

# ca-certificates: sandbox fetch verifies TLS against the system roots.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 1000 app \
    && useradd --uid 1000 --gid 1000 --no-create-home --home-dir /app --shell /usr/sbin/nologin app \
    && mkdir -p /app/sites \
    && chown -R app:app /app

COPY --from=server-bin /singlepage-server /usr/local/bin/singlepage-server

# The server resolves sites/ against its working directory: /app/sites, the
# Kamal volume's mount point. A fresh volume inherits app (UID 1000) ownership.
WORKDIR /app
# Drop root: only /app/sites needs writing and port 3000 needs no privileges.
USER app

EXPOSE 3000
CMD ["singlepage-server"]
