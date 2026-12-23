# Multi-stage build. Pick the example with `--build-arg APP=todo|hello`.
# The runtime image is distroless (no shell, no package manager) — tiny and
# minimal attack surface, which suits sutegi's small static-ish binaries.

ARG APP=todo

FROM rust:1-bookworm@sha256:ee8a3230f0354f37138a93947f3e75893448215e160623e125340aa2da114b1d AS builder
# SQLite preupdate hooks use bindgen. Keep Clang out of the runtime.
RUN apt-get update && apt-get install -y --no-install-recommends libclang-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
ARG APP
# Build only the chosen example (and its needed features come from its manifest).
RUN cargo build --locked --release -p "${APP}-example" && cp "target/release/${APP}" /app-bin

# `:nonroot` runs as uid/gid 65532; USER pins it even if the tag changes.
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f AS runtime
COPY --from=builder /app-bin /usr/local/bin/app
USER 65532:65532
# The ops surface (/__introspect, /__metrics, /__tools*) is closed unless the
# app sets an ops_guard; todo/storage read it from OPS_TOKEN at runtime — pass
# it as a secret (`-e OPS_TOKEN=…`), never bake it into the image.
ENV HOST=0.0.0.0 \
    PORT=8080 \
    WORKERS=8
EXPOSE 8080
# Liveness/readiness are handled by the orchestrator hitting /__health & /__ready.
ENTRYPOINT ["/usr/local/bin/app"]
