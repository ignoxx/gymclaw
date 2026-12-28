# syntax=docker/dockerfile:1
# gymclaw: one Blood binary (bot, agent, scheduler, dashboard) on Debian slim.
# Build from repo root: docker build -f deploy/Dockerfile .
FROM debian:bookworm-slim AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl clang lld libsqlite3-dev \
    && rm -rf /var/lib/apt/lists/*

# Install Blood v0.0.25 toolchain
RUN curl -fsSL https://blood-lang.org/install.sh | sh
ENV PATH="/root/.blood/bin:${PATH}"

WORKDIR /src
COPY package.blood package.lock ./
RUN blood pkg fetch --frozen

COPY src ./src
COPY web ./web
ARG GYMCLAW_COMMIT=dev
RUN BLOOD_CPU=generic blood build --frozen -o /usr/local/bin/gymclaw

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates tini curl libsqlite3-0 tzdata \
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
