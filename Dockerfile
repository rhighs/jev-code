FROM rust:1.93.1-alpine@sha256:4fec02de605563c297c78a31064c8335bc004fa2b0bf406b1b99441da64e2d2d AS builder
ARG CARGO_BUILD_JOBS
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p jev-code \
    && install -D target/release/jev-code /out/jev-code

FROM alpine:3.21@sha256:bc21487101ae47172509130ee1092cc273a831968d64b617776d1f69c81e42ab
ARG JEV_VERSION=local
LABEL org.opencontainers.image.title="jev-code" \
      org.opencontainers.image.description="Jev Code AST synthesis and decision gateway" \
      org.opencontainers.image.version=$JEV_VERSION \
      org.opencontainers.image.source="https://github.com/rhighs/jev-code"
RUN apk add --no-cache ca-certificates python3 bash \
    && addgroup -g 65532 jev \
    && adduser -D -H -u 65532 -G jev -s /sbin/nologin jev \
    && install -d -o 65532 -g 65532 /workspace
COPY --from=builder /out/jev-code /usr/local/bin/jev-code
ENV JEV_LISTEN_ADDRESS=0.0.0.0 \
    JEV_LISTEN_PORT=8787 \
    JEV_WORKSPACE=/workspace
USER 65532:65532
WORKDIR /workspace
EXPOSE 8787
HEALTHCHECK --interval=10s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/jev-code", "probe"]
ENTRYPOINT ["/usr/local/bin/jev-code"]
CMD ["serve"]
