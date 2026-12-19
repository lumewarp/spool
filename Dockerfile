# syntax=docker/dockerfile:1

# Built on Alpine so the host target is musl: the binary comes out fully static
# and runs in any image (glibc or musl), the same way uv's image is used:
#
#   COPY --from=ghcr.io/<owner>/spool:latest /spool /usr/local/bin/spool
FROM rust:1.99-alpine AS builder

RUN apk add --no-cache musl-dev

WORKDIR /src

COPY rust-toolchain.toml Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --locked --release --bin spool \
    && cp target/release/spool /spool \
    && mkdir -p /rootfs/data /rootfs/etc/spool

FROM scratch AS runtime

COPY --from=builder /spool /spool
COPY --from=builder --chown=10001:10001 /rootfs/data /data
COPY --from=builder /rootfs/etc/spool /etc/spool

WORKDIR /data
VOLUME ["/data"]
EXPOSE 8787

USER 10001:10001

LABEL org.opencontainers.image.source=https://github.com/lumewarp/spool

ENTRYPOINT ["/spool"]
CMD ["serve", "--config", "/etc/spool/spool.yaml"]
