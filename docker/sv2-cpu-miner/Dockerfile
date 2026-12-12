# syntax=docker/dockerfile:1.20
# The regtest stack's CPU miner: sv2_cpu_miner from p2poolv2_tools, a
# Stratum V2 miner. A developer tool, never part of the release image; see
# docs/tooling.md. Build from the repository root:
#   docker build -f docker/sv2-cpu-miner/Dockerfile -t p2poolv2/sv2-cpu-miner .
# The builder and runner stages stay on the same Debian release, as in
# docker/p2poolv2/Dockerfile.
FROM rust:1.99-slim-trixie AS builder

RUN apt-get update && \
    apt-get install -y --no-install-recommends build-essential clang cmake pkg-config

WORKDIR /p2poolv2

# Workspace manifests and crate entry points, so cargo resolves the
# workspace, then the crates the miner is built from.
COPY --parents ./**/Cargo.toml .
COPY --parents ./**/lib.rs .
COPY --parents ./**/main.rs .
COPY --parents ./**/benches/*.rs .
COPY ./Cargo.lock .
COPY ./rust-toolchain.toml .
COPY --parents bitcoindrpc/ .
COPY --parents p2poolv2_coinbase_tag/ .
COPY --parents p2poolv2_config/ .
COPY --parents p2poolv2_wallet/ .
COPY --parents p2poolv2_tools/ .
# mock_bitcoind, in the same crate, embeds this template.
COPY --parents p2poolv2_tests/test_data/validation/stratum/b/template.json .

# Unset, cargo uses every core; set it to share the machine, e.g.
# --build-arg CARGO_BUILD_JOBS=10.
ARG CARGO_BUILD_JOBS
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/usr/local/rustup \
    --mount=type=cache,target=/p2poolv2/target \
    cargo build --locked --release --package p2poolv2_tools --bin sv2_cpu_miner && \
    cp target/release/sv2_cpu_miner /usr/local/bin/sv2_cpu_miner

FROM debian:trixie-slim AS runner

COPY --from=builder /usr/local/bin/sv2_cpu_miner /usr/local/bin/sv2_cpu_miner

LABEL org.opencontainers.image.source=https://github.com/CyberAshven/BitcoinCash-p2poolv2
LABEL org.opencontainers.image.description="Stratum V2 CPU miner for P2Poolv2 regtest and test networks."
LABEL org.opencontainers.image.licenses="MIT OR Apache-2.0"

USER nobody

ENTRYPOINT ["/usr/local/bin/sv2_cpu_miner"]
