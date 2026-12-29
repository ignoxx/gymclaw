# syntax=docker/dockerfile:1
# gymclaw: one Blood binary (bot, agent, scheduler, dashboard) on Debian trixie-slim
# (ships SQLite >= 3.46 with sqlite3session_* + modern libheif1/libde265 out of the box).
# Build from repo root: docker build -f deploy/Dockerfile .
FROM debian:trixie-slim AS build
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl git clang lld libsqlite3-dev libheif-dev \
    && rm -rf /var/lib/apt/lists/*

# Install pinned Blood v0.0.26 toolchain with SHA-256 verification.
ARG BLOOD_VERSION=0.0.26
RUN set -eu; \
    arch="$(dpkg --print-architecture)"; \
    case "$arch" in \
      amd64) target="linux-x86_64"; sha="48d8559540831112ae35d5699db990eec5176566eee8e3ac29505fd34e62c1e6" ;; \
      arm64) target="linux-arm64";  sha="5dfb7513c951b806aa32caf6c2bfedefd07e509571634624f5f27062ad219870" ;; \
      *) echo "Unsupported architecture: $arch" >&2; exit 1 ;; \
    esac; \
    tarball="blood-${BLOOD_VERSION}-${target}.tar.gz"; \
    curl -fsSL --retry 3 --retry-delay 2 "https://github.com/anomalyco/blood/releases/download/v${BLOOD_VERSION}/${tarball}" -o "/tmp/${tarball}"; \
    echo "${sha}  /tmp/${tarball}" | sha256sum -c -; \
    mkdir -p /opt/blood; \
    tar -xzf "/tmp/${tarball}" -C /opt/blood; \
    rm -f "/tmp/${tarball}"
ENV PATH="/opt/blood:${PATH}"

WORKDIR /src
COPY workspace.blood package.lock ./
COPY lib/package.blood ./lib/package.blood
COPY cli/package.blood ./cli/package.blood
RUN blood pkg fetch

COPY lib ./lib
COPY cli ./cli
COPY web ./web
ARG GYMCLAW_COMMIT=dev
RUN printf '/// Build metadata stamped at compile time (`GYMCLAW_COMMIT` in Docker/CI).\nnamespace gymclaw.build_info\n\npub const COMMIT: str = "%s"\n' "${GYMCLAW_COMMIT}" > lib/src/build_info.blood \
    && BLOOD_CPU=generic blood build --frozen gymclaw_cli.main -o /usr/local/bin/gymclaw

FROM debian:trixie-slim
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates tini curl libsqlite3-0 libheif1 libheif-plugin-libde265 tzdata \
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
