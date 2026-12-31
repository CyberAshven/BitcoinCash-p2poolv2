# syntax=docker/dockerfile:1.20
# The builder and runner stages must stay on the same Debian release. A builder
# on a newer release links the binaries against a newer glibc than the runner
# provides, and they fail to start with "GLIBC_2.xx not found".
FROM rust:1.100-slim-trixie AS builder

# Install required build dependencies
RUN apt-get update && \
    apt-get install -y \
    build-essential \
    clang \
    cmake \
    git \
    libbz2-dev \
    liblz4-dev \
    libsnappy-dev \
    libssl-dev \
    libzmq3-dev \
    libzstd-dev \
    pkg-config \
    zlib1g-dev

# Create and set working directory
RUN mkdir -p /p2poolv2
WORKDIR /p2poolv2

# Copy workspace manifests and crate entry points for dependency resolution.
COPY --parents ./**/Cargo.toml .
COPY --parents ./**/lib.rs .
COPY --parents ./**/main.rs .
COPY --parents ./**/benches/*.rs .
COPY ./Cargo.lock .
COPY ./rust-toolchain.toml .

# Every workspace crate in the p2poolv2_node dependency graph.
COPY --parents bitcoindrpc/ .
COPY --parents p2poolv2_wallet/ .
COPY --parents p2poolv2_api/ .
COPY --parents p2poolv2_cli/ .
COPY --parents p2poolv2_coinbase_tag/ .
COPY --parents p2poolv2_config/ .
COPY --parents p2poolv2_electrum/ .
COPY --parents p2poolv2_lib/ .
COPY --parents p2poolv2_node/ .

ENV RUST_LOG=info

# The commit the image is built from, for the version the node reports
# (`p2poolv2_lib/build.rs`): `.git` is not copied into the build. CI passes
# `--build-arg P2POOL_GIT_COMMIT=<sha>`; a local build without it reports
# `unknown`.
ARG P2POOL_GIT_COMMIT=unknown

# Fetch and install together: exported layers do not preserve cache mounts,
# so a cached fetch step alone cannot supply a fresh runner's offline build.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/usr/local/rustup \
    --mount=type=cache,target=/p2poolv2/target \
    cargo fetch --locked && \
    cargo install --locked --offline --path ./p2poolv2_node

# Must match the builder's Debian release. See the note above.
FROM debian:trixie-slim AS runner

# ca-certificates is required, not optional: reqwest builds its HTTPS client
# through rustls-platform-verifier, which loads the platform trust store when
# the client is constructed. Without it every client build fails, so the node
# cannot reach bitcoind even over plain http. curl needs it too.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# The node runs as its own user, p2pool (uid 1000), which owns /p2poolv2.
# It is also in the bchn-rpc group (gid 2001), the group BCHN's image lets
# read the RPC password it keeps in the bchn_rpc volume. Both are set before
# VOLUME, since a change to a volume's directory after it is declared is
# dropped from the image.
RUN groupadd --gid 2001 bchn-rpc \
    && useradd --uid 1000 --user-group --groups bchn-rpc --no-create-home \
        --home-dir /p2poolv2 --shell /usr/sbin/nologin p2pool \
    && mkdir -p /p2poolv2/data \
    && chown -R p2pool:p2pool /p2poolv2

WORKDIR /p2poolv2
VOLUME /p2poolv2

# Stratum V2 (the only protocol miners connect with), api, p2p
EXPOSE 3336 \
    46884 \
    6884

# Set sane container defaults. RUST_LOG stays unset: it would win over `level`
# under `[logging]` in the config.
ENV RUST_BACKTRACE=full \
    P2POOL_LOGGING__CONSOLE=1 \
    P2POOL_CONFIG=/etc/p2poolv2/config.toml

COPY --from=builder /usr/local/cargo/bin/p2poolv2 /usr/local/bin/p2poolv2
COPY --from=builder /usr/local/cargo/bin/p2poolv2_cli /usr/local/bin/p2poolv2_cli
COPY config-docker.sample.toml /etc/p2poolv2/config.toml

LABEL org.opencontainers.image.source=https://github.com/CyberAshven/BitcoinCash-p2poolv2
LABEL org.opencontainers.image.description="P2Poolv2 for Bitcoin Cash: a peer-to-peer mining pool where miners coordinate directly and are paid in the coinbase of every block the pool finds."
LABEL org.opencontainers.image.licenses="AGPL-3.0-or-later"

USER p2pool

HEALTHCHECK --interval=5s --timeout=1s --start-period=1s --retries=3 \
    CMD ["curl", "-sf", "http://127.0.0.1:46884/health"]

ENTRYPOINT ["/usr/local/bin/p2poolv2"]
