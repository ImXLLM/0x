# 0x — Sovereign Containerization (Step 4 · directive 0X-EXEC-STEP-4-100PCT, Decision 4A)
#
# Multi-stage, zero-fluff: the builder compiles fully-static musl binaries
# (rust:alpine defaults to the x86_64-unknown-linux-musl target; `strip = true`,
# `lto = "thin"`, `codegen-units = 1`, `panic = "abort"` come from the
# workspace release profile), the runtime stage is `scratch` — no shell, no
# package manager, no attack surface beyond two binaries and a data dir.
#
#   docker build -t 0x:step4 .
#   docker image inspect 0x:step4 --format '{{.Size}}'   # ≈ 12 MiB < 25 MiB gate
#   docker compose up -d                                  # api + worker + volume
#
# Zero-Node doctrine: no npm, no CDN, no runtime dependencies — the web
# surface is include_bytes!-embedded in the api binary; SQLite is bundled in
# both binaries; TLS roots are webpki-roots (no ca-certificates needed).

# ── build stage ──────────────────────────────────────────────────────────────
FROM rust:1-alpine AS build
# musl-dev: the bundled SQLite (libsqlite3-sys) compiles C against musl.
RUN apk add --no-cache musl-dev
WORKDIR /build

# Manifest + sources (the web assets under apps/ are compile-time embedded).
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY apps apps

ENV CARGO_NET_RETRY=10
# --locked: the sealed Cargo.lock is the supply chain — reproducible builds.
RUN cargo build --release --locked -p store_server --bin api --bin worker \
    && mkdir -p /out/data && chown 65532:65532 /out/data

# ── runtime stage ────────────────────────────────────────────────────────────
FROM scratch AS runtime
# /data ships owned by uid 65532 so the first mount of a named volume inherits
# non-root ownership — SQLite (WAL) can create its files on day one.
COPY --from=build --chown=65532:65532 /out/data /data
COPY --from=build /build/target/release/api /usr/local/bin/api
COPY --from=build /build/target/release/worker /usr/local/bin/worker

# Deployment-invariant defaults; every secret and endpoint arrives via the
# environment (the same 12-variable contract — the ceiling holds).
ENV 0X_BIND_ADDR=0.0.0.0:8080 \
    0X_DATABASE_URL=sqlite:/data/0x.db

VOLUME /data
EXPOSE 8080
USER 65532:65532
# No shell exists in scratch — /health is the liveness probe (plain HTTP),
# watched from the outside; the process is the whole container.
CMD ["/usr/local/bin/api"]
