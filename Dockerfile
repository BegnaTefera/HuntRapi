# openHunt API — Rust
#
# Multi-stage build for Render free web service (0.1 CPU / 512 MB).
# Final image: debian slim, non-root, tiny static-ish binary.

FROM rust:1.99-slim AS builder
WORKDIR /build
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY migrations ./migrations
RUN cargo build --release --locked

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
RUN useradd --system --uid 10001 appuser
WORKDIR /app
COPY --from=builder /build/target/release/openhunt-api /app/openhunt-api
COPY --from=builder /build/migrations /app/migrations
USER appuser
ENV PORT=8000
EXPOSE 8000
CMD ["/app/openhunt-api"]
