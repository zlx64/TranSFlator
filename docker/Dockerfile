# syntax=docker/dockerfile:1

# =====================================================================
#  Stage 1 — Rust backend (release)
# =====================================================================
# sqlx's `sqlite` feature bundles libsqlite3 by default, so a C compiler is
# required to compile SQLite into the binary. The result is self-contained
# (no libsqlite3 needed at runtime).
FROM rust:1.100-trixie AS rust
RUN apt-get update \
    && apt-get install -y --no-install-recommends build-essential \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY backend/ ./
RUN cargo build --release --bin transflator

# =====================================================================
#  Stage 2 — Frontend (static build)
# =====================================================================
FROM node:26-trixie AS frontend
WORKDIR /app
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend/ ./
RUN npm run build

# =====================================================================
#  Stage 3 — llm-subtrans checkout (pinned tag, D1)
# =====================================================================
# Cloned in its own stage so the final image doesn't need git installed.
FROM python:3.15-slim-trixie AS llm
ARG LLM_SUBTRANS_VERSION=1.8.0
ENV LLM_SUBTRANS_HOME=/opt/llm-subtrans
RUN apt-get update \
    && apt-get install -y --no-install-recommends git ca-certificates \
    && rm -rf /var/lib/apt/lists/*
RUN git clone --depth 1 --branch v${LLM_SUBTRANS_VERSION} \
        https://github.com/machinewrapped/llm-subtrans.git ${LLM_SUBTRANS_HOME}

# =====================================================================
#  Stage 4 — Runtime
# =====================================================================
FROM python:3.15-slim-trixie AS runtime

LABEL org.opencontainers.image.title="TranSFlator" \
      org.opencontainers.image.description="Self-hosted subtitle translator for Plex/Jellyfin libraries" \
      org.opencontainers.image.licenses="MIT"

# ffmpeg/ffprobe (extraction). The health check uses the app binary itself,
# so no curl is needed. git is not needed at runtime either: the
# llm-subtrans checkout is copied in from the `llm` stage.
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ffmpeg ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# llm-subtrans (pinned) + provider deps installed as extras: openai (covers
# openrouter/custom/deepseek), gemini, claude, mistral.
ENV LLM_SUBTRANS_HOME=/opt/llm-subtrans
COPY --from=llm ${LLM_SUBTRANS_HOME} ${LLM_SUBTRANS_HOME}
RUN pip install --no-cache-dir \
        "${LLM_SUBTRANS_HOME}[openai,gemini,claude,mistral]"

# Application.
ENV APP_HOME=/opt/transflator
WORKDIR ${APP_HOME}
COPY --from=rust /app/target/release/transflator ./transflator
COPY --from=frontend /app/dist ./frontend/dist

# On PATH so admin commands work: `docker exec -it transflator transflator reset-password admin`
ENV PATH=${APP_HOME}:${PATH} \
    WEB_ROOT=${APP_HOME}/frontend/dist \
    PYTHON_BIN=python3 \
    FFMPEG_BIN=ffmpeg \
    FFPROBE_BIN=ffprobe \
    MEDIA_ROOTS=/media \
    DATA_DIR=/data \
    DB_PATH=/data/transflator.db

# Run as an unprivileged user; /data holds the DB + translated output.
RUN useradd --create-home --uid 10001 appuser \
    && mkdir -p /data \
    && chown -R appuser:appuser /data ${APP_HOME}
USER appuser
VOLUME ["/data"]

EXPOSE 8080
# `transflator healthcheck` asks /api/healthz on the configured PORT and
# fails when the server or its database does not answer.
HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --start-interval=2s --retries=3 \
    CMD ["transflator", "healthcheck"]

CMD ["./transflator"]
