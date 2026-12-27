# syntax=docker/dockerfile:1

FROM rust:1.90-slim-bookworm AS builder
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --no-create-home mash \
    && mkdir -p /data \
    && chown mash:mash /data
COPY --from=builder /build/target/release/Mash_db /usr/local/bin/Mash_db
# Required at runtime, never baked into the image: MASH_API_TOKEN
ENV MASH_DATA_DIR=/data \
    MASH_BIND=0.0.0.0:8080
VOLUME ["/data"]
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=3s --start-period=15s --retries=3 \
    CMD ["/bin/sh", "-c", "curl -fsS \"http://127.0.0.1:${MASH_BIND##*:}/health\""]
USER mash
ENTRYPOINT ["/usr/local/bin/Mash_db"]
CMD ["serve"]
