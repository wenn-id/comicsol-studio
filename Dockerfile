# syntax=docker/dockerfile:1
# Multi-stage zero-Python container image for Comic Sol Studio (Rust backend + native Rust+Blood engine).
#
# Supply the pinned native `comic-sol` binary (matching ENGINE_COMMIT for your
# target Linux architecture) at `engine/comic-sol` before building. See
# docs/container-deployment.md for details.

ARG RUST_IMAGE=rust:1.101-slim-bookworm
ARG RUNTIME_IMAGE=debian:trixie-slim

FROM ${RUST_IMAGE} AS builder
WORKDIR /build
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock rust-toolchain.toml ENGINE_COMMIT ./
COPY src ./src
COPY web ./web
RUN cargo build --release --locked --bin comicsol-studio

FROM ${RUNTIME_IMAGE} AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home comicsol \
    && mkdir -p /var/lib/comicsol-studio /usr/local/share/comicsol-studio \
    && chown comicsol:comicsol /var/lib/comicsol-studio

ENV COMIC_SOL_BIN=/usr/local/bin/comic-sol \
    COMICSOL_STUDIO_WEB_DIR=/usr/local/share/comicsol-studio/web \
    COMICSOL_STUDIO_DATA_ROOT=/var/lib/comicsol-studio \
    COMICSOL_STUDIO_HOST=0.0.0.0 \
    COMICSOL_STUDIO_ALLOW_BRIDGE_BIND=1 \
    COMICSOL_STUDIO_PORT=8766 \
    RUST_LOG=info

COPY --from=builder /build/target/release/comicsol-studio /usr/local/bin/comicsol-studio
COPY --from=builder /build/web /usr/local/share/comicsol-studio/web
COPY engine/comic-sol /usr/local/bin/comic-sol

RUN chmod 0555 /usr/local/bin/comicsol-studio /usr/local/bin/comic-sol \
    && /usr/local/bin/comicsol-studio --version \
    && /usr/local/bin/comic-sol --version \
    && ! command -v python \
    && ! command -v python3 \
    && ! command -v pip \
    && ! command -v pip3

USER comicsol
VOLUME ["/var/lib/comicsol-studio"]
EXPOSE 8766
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/comicsol-studio", "healthcheck"]

CMD ["/usr/local/bin/comicsol-studio"]
