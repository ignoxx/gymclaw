# syntax=docker/dockerfile:1
# gymclaw: one Rust binary (bot, agent, scheduler, dashboard) on Debian slim.
# Build from repo root: docker build -f deploy/Dockerfile .
# cargo-chef: dependencies compile in their own layer keyed only on Cargo.toml/Cargo.lock, so with
# CI's layer cache (.github/workflows/image.yml) a source-only change recompiles just this crate.
FROM lukemathwalker/cargo-chef:0.1.79-rust-1.100.1-bookworm AS chef
# libheif from bookworm-backports (1.19): bookworm's 1.15 rejects current iPhone HEICs.
RUN echo "deb http://deb.debian.org/debian bookworm-backports main" > /etc/apt/sources.list.d/bookworm-backports.list \
    && apt-get update && apt-get install -y --no-install-recommends pkg-config clang lld \
    && apt-get install -y --no-install-recommends -t bookworm-backports libheif-dev \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTFLAGS="-C linker=clang -C link-arg=-fuse-ld=lld"
WORKDIR /src

FROM chef AS plan
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=plan /src/recipe.json recipe.json
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    cargo chef cook --release --locked --features heic --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY web ./web
# Baked into the binary and stamped on every agent turn (turn log `llm_input.commit`); CI passes the SHA.
ARG GYMCLAW_COMMIT=dev
# Remove target/ in the same layer so BuildKit's mode=max cache doesn't re-upload it on every push
# (the cooked dependency layer above stays cached).
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    cargo build --release --locked --features heic \
    && cp target/release/gymclaw /usr/local/bin/gymclaw \
    && rm -rf target

FROM debian:bookworm-slim
RUN echo "deb http://deb.debian.org/debian bookworm-backports main" > /etc/apt/sources.list.d/bookworm-backports.list \
    && apt-get update && apt-get install -y --no-install-recommends ca-certificates tini curl \
    && apt-get install -y --no-install-recommends -t bookworm-backports libheif1 libheif-plugin-libde265 \
    && rm -rf /var/lib/apt/lists/*
# uid 1000 owns existing volumes.
RUN useradd --uid 1000 --create-home --shell /usr/sbin/nologin gymclaw
WORKDIR /opt/gymclaw
COPY --from=build /usr/local/bin/gymclaw /usr/local/bin/gymclaw
COPY assets/workout-guide ./assets/workout-guide
COPY deploy/entrypoint.sh deploy/backup.sh deploy/restore.sh /usr/local/bin/
RUN mkdir -p data /backups && chown gymclaw:gymclaw data /backups

USER gymclaw
ENV GYMCLAW_DATA_DIR=/opt/gymclaw/data \
    GYMCLAW_ASSETS_DIR=/opt/gymclaw/assets/workout-guide \
    GYMCLAW_TURN_LOG_DIR=/opt/gymclaw/data/turns \
    NO_PROXY=localhost,127.0.0.1,::1 \
    no_proxy=localhost,127.0.0.1,::1
ENTRYPOINT ["tini", "-s", "--", "entrypoint.sh"]
