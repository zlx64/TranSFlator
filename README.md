# TranSFlator

[![CI and container](https://github.com/zlx64/TranSFlator/actions/workflows/publish-container.yml/badge.svg?branch=main)](https://github.com/zlx64/TranSFlator/actions/workflows/publish-container.yml)
[![Rust](https://img.shields.io/badge/Rust-1.100-000000?logo=rust)](https://www.rust-lang.org)
[![React](https://img.shields.io/badge/React-19-61DAFB?logo=react&logoColor=black)](https://react.dev)
[![TypeScript](https://img.shields.io/badge/TypeScript-6.0-3178C6?logo=typescript&logoColor=white)](https://www.typescriptlang.org)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

A self-hosted web app that translates the subtitles inside your videos.

Browse your media library, pick a video, choose a language and a model.
TranSFlator pulls the subtitle track out with `ffmpeg`, fixes its text
encoding, translates it with
[llm-subtrans](https://github.com/machinewrapped/llm-subtrans) and saves the
result next to the video, where Plex and Jellyfin find it. You can also
download it from the web page.

It is built for a household or a small group of self-hosters who keep a
Plex/Jellyfin-style library and want foreign-language shows in their own
language without doing it by hand.

**Contents:** [Features](#features) · [Quick start](#quick-start) ·
[Configuration](#configuration) · [Login](#login) ·
[Plex and Jellyfin](#plex-and-jellyfin) · [Reverse proxy](#reverse-proxy) ·
[Health checks](#health-checks) · [Logs](#logs) ·
[Updating](#updating) · [Verifying the image](#verifying-the-image) ·
[Providers](#supported-providers) · [Troubleshooting](#troubleshooting) ·
[Development](#development) · [Architecture](#architecture)

## Features

- **Library browsing**: one or more media folders, with video thumbnails,
  subtitle badges per file and search by file name.
- **Smart track picking**: `ffprobe` sorts each subtitle track into text or
  image, with language, title and default/forced flags. A single text track is
  picked for you, several tracks get a picker, image-only tracks are marked
  "OCR required", and videos without subtitles accept an uploaded
  `.srt`/`.ass`/`.vtt`.
- **Lossless extraction**: only the subtitle stream is copied out; video and
  audio are never re-encoded.
- **Encoding repair**: subtitles in legacy encodings (CP1251 Cyrillic,
  Shift-JIS anime fansubs and so on) are detected and converted to UTF-8.
- **Live progress**: progress and the translator's log stream to the page as
  they happen. A reload or reconnect shows the full log without gaps or
  duplicates.
- **Reliable jobs**: jobs are stored in SQLite with a concurrency limit.
  Missing API keys fail fast, rate limits and timeouts are retried, and cancel
  really stops the translator. Jobs cut off by a restart are marked
  interrupted and can be resumed with one click. Finished jobs can be rerun,
  retranslated or re-parsed.
- **Your naming rules**: output file pattern, overwrite / add suffix / skip,
  and default language, all set in the web UI.
- **Plex and Jellyfin refresh**: when a job finishes, the server rescans just
  that video's folder, with path mapping if the server sees your files under
  different paths.
- **Login built in**: a local account created on first run, plus an optional
  API token for scripts. It can be turned off with `AUTH_ENABLED=false`. API
  keys are encrypted at rest and never logged or shown in full.
- **Container ready**: health check, non-root user, and published images with
  an SBOM and signed build provenance.

## How it works

```
Browser (React app) ──HTTP/WebSocket──► Rust server (axum)
                                          ├─ ffprobe / ffmpeg (with timeouts)
                                          ├─ SQLite: jobs, settings, accounts, cache
                                          ├─ job queue (limited concurrency)
                                          └─► llm-subtrans (Python) ──► LLM provider API
Media volume (read-write: subtitles are saved next to videos)
Data volume (database, logs, thumbnails, temporary files)
```

Each job runs: **probe** the video → **pick** the subtitle track →
**extract** it → **convert** it to UTF-8 → **translate** it → **write** the
result next to the video → **notify** Plex/Jellyfin. Every step is streamed to
the page and saved in the database.

## Quick start

You need Docker with Docker Compose, and a folder of videos.

### Run the published image

Images for `linux/amd64` are published to GitHub Container Registry after
every passing build of `main` (`latest`) and for each release tag (`1.2.3`,
`1.2`).

```yaml
# compose.yml
services:
  transflator:
    image: ghcr.io/zlx64/transflator:latest
    container_name: transflator
    ports:
      - "8080:8080"
    environment:
      MEDIA_ROOTS: /media
      APP_SECRET: change-me   # openssl rand -hex 32
    volumes:
      - /path/to/your/media:/media   # must be writable
      - transflator-data:/data
    restart: unless-stopped
volumes:
  transflator-data:
```

```bash
docker compose up -d
```

The health check is built into the image, so `docker ps` shows the container
as `healthy` once it is ready.

### Build it yourself

```bash
cp .env.example .env
# Edit .env: set APP_SECRET (openssl rand -hex 32) and point MEDIA_ROOT_HOST
# at your library. Provider keys can go here or in Settings later.
docker compose -f docker/docker-compose.yml up -d --build
```

### First steps

1. Open `http://localhost:8080`.
2. **Create the admin account right away.** Until it exists, anyone who can
   reach the page can create it.
3. Add a provider API key in **Settings** (or point the *Custom* provider at a
   local model server).
4. Pick a video in **Library** and start a translation.

The image is a multi-stage build on Debian trixie: Rust 1.100 for the server,
Node 26 for the frontend build, and a Python 3.15 runtime with `ffmpeg` and a
**pinned** `llm-subtrans` release (1.8.0 by default). It runs as an
unprivileged user (uid 10001).

## Configuration

Everything is set with environment variables. Provider keys, concurrency,
default language, output pattern, overwrite behavior and the API token can
also be changed in **Settings**. `.env.example` lists every variable with
notes. The main ones:

| Variable | Default | Description |
|---|---|---|
| `APP_SECRET` | *(insecure dev value)* | Encrypts stored API keys (AES-256-GCM). **Set a strong value.** Changing it later makes saved keys unreadable. |
| `AUTH_ENABLED` | `true` | Require login. `false` opens the app to anyone who can reach it. |
| `COOKIE_SECURE` | `false` | Mark the login cookie `Secure`. Set `true` behind HTTPS. |
| `ALLOWED_ORIGINS` | *(empty)* | Extra public addresses, comma-separated, for proxies that pass neither `Host` nor `X-Forwarded-Host`. See [Reverse proxy](#reverse-proxy). |
| `AUTH_TOKEN` | *(empty)* | API token for scripts (`Authorization: Bearer <token>`). Also in Settings. |
| `PORT` | `8080` | Port the server listens on (and, in the bundled compose file, the host port). |
| `LOG_LEVEL` | `info` | `error`, `warn`, `info`, `debug` or `trace`. |
| `MEDIA_ROOT_HOST` | `./media` | Host folder mounted at `/media` (bundled compose file). |
| `MEDIA_ROOTS` | `/media` | Media folders inside the container, separated by `;`. Mount more volumes to browse several libraries. |
| `DATA_DIR` / `DB_PATH` | `/data`, `/data/transflator.db` | Database, logs, thumbnails and temporary files. |
| `CONCURRENCY` | `1` | Translation jobs running at once. |
| `OUTPUT_PATTERN` | `{name}.{lang}.srt` | Output file name. Placeholders: `{name}` `{lang}` `{ext}`. |
| `OVERWRITE_BEHAVIOR` | `suffix` | `overwrite`, `suffix` (adds `-2`, `-3`, …) or `skip`. |
| `DEFAULT_TARGET_LANGUAGE` | `English` | Default language for new jobs. |
| `LLM_SUBTRANS_VERSION` | `1.8.0` | llm-subtrans release used by the build (build argument). |
| `FFPROBE_TIMEOUT_SECS` | `30` | `ffprobe` time limit. |
| `FFMPEG_TIMEOUT_SECS` | `300` | `ffmpeg` extraction time limit. |
| `OPENROUTER_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `ANTHROPIC_API_KEY`, `DEEPSEEK_API_KEY`, `MISTRAL_API_KEY` | *(empty)* | Optional provider keys. Usually set in Settings instead. |

### Volumes

| Mount | Container path | Purpose |
|---|---|---|
| Your library | `/media` | **Read-write**: translated subtitles are saved next to each video. Nothing else is changed. |
| `transflator-data` | `/data` | The SQLite database (settings, jobs, accounts), logs, thumbnails and temporary subtitle files (removed with their job). |

If the library is mounted read-only, jobs fail with a clear permission error.

## Login

Login is on by default. The first visit asks you to create the admin account;
after that you get a login page. Passwords are hashed with Argon2id. Sessions
are HttpOnly, SameSite=Strict cookies that last 30 days. Five wrong passwords
for one user lock it for 15 minutes. Change your password in **Settings**.

**Locked out or forgot the password?** Reset it from inside the container.
This also logs that user out everywhere and lifts the lockout:

```bash
docker exec -it transflator transflator reset-password admin   # asks for a new password (empty = random)
docker exec transflator transflator list-users                 # shows the account names
```

Scripts can use an API token instead: set `AUTH_TOKEN` (or the token in
Settings) and send `Authorization: Bearer <token>`. Tokens in the URL are not
accepted.

Requests from another site (a different `Origin`) are always refused, even with
login turned off.

Set `AUTH_ENABLED=false` only on a trusted network or behind a proxy that
already handles login.

## Plex and Jellyfin

In **Settings → Media server notifications**:

- **Plex**: click *Connect with Plex* to sign in through plex.tv, then pick
  your server from the list (or type its URL). *Test* checks the connection.
- **Jellyfin**: enter the server URL and an API key (Jellyfin dashboard → API
  Keys), then *Test*.

After each finished job only the video's folder is rescanned:

- **Plex** gets a partial scan (`/library/sections/{id}/refresh?path=…`) of the
  library that contains the folder.
- **Jellyfin** is told the folder changed (`POST /Library/Media/Updated`).

**Path mapping.** Plex or Jellyfin often see your files under a different path
than this container, for example `/media/Show` here and `/data/tv/Show` in
Plex. Add one rule per line in *Plex path mapping* or *Jellyfin path mapping*,
written as `path in this app=path on the server`:

```
/media=/data/tv
/media/movies=D:\Movies
```

The longest matching rule wins. A Windows server path (`D:\…` or `\\nas\…`)
gets backslashes. Leave the field empty when both see the same paths. If the
folder isn't inside any Plex library, the log lists Plex's library folders so
you can fix the mapping. A failed refresh never fails the job, and saved
tokens are only ever sent to the saved server URL.

## Reverse proxy

The app checks that browser requests come from the address you opened it at.
Behind a reverse proxy it reads that address from the `Host` header, or from
`X-Forwarded-Host` / `Forwarded` if the proxy rewrites `Host`. Caddy, Traefik
and Nginx Proxy Manager work out of the box. The proxy must also pass
WebSocket upgrades (live job progress).

```caddy
subs.example.com {
    reverse_proxy transflator:8080
}
```

```nginx
location / {
    proxy_pass http://transflator:8080;
    proxy_set_header Host $http_host;               # keeps the port too
    proxy_set_header X-Forwarded-Host $http_host;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_http_version 1.1;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection $http_connection;
    client_max_body_size 12m;   # subtitle uploads are up to 10 MB
}
```

When the proxy serves HTTPS, set `COOKIE_SECURE=true`. If your proxy can't
pass the host, list the public address in `ALLOWED_ORIGINS` (for example
`ALLOWED_ORIGINS=https://subs.example.com`). When a request is refused, the log
shows the `Origin`, `Host` and `X-Forwarded-Host` it saw.

## Health checks

`GET /api/healthz` needs no login. It returns `200` when the server answers
and its database responds, and `503` otherwise:

```json
{"status":"ok","service":"transflator","version":"0.1.0","database":"ok","time":"2026-12-10T08:00:00Z"}
```

The image has a Docker `HEALTHCHECK` that runs `transflator healthcheck`
inside the container. It calls that endpoint on the configured `PORT`, so no
`curl` is needed in the image. The bundled compose file uses the same check.
Use it to wait for the app to be ready:

```bash
docker inspect -f '{{.State.Health.Status}}' transflator   # starting / healthy / unhealthy
docker exec transflator transflator healthcheck            # run the check by hand
```

The **Health** page in the app also shows whether `ffmpeg`, `ffprobe`, Python
and llm-subtrans were found.

## Logs

Logs go to the container output (`docker logs transflator`) and to daily files
in `/data/logs` (15 days are kept). The **Health** page lists the files for
download. Each job's page shows the translator's own log live. Set
`LOG_LEVEL=debug` for more detail.

## Updating

```bash
docker compose pull && docker compose up -d     # published image
docker compose -f docker/docker-compose.yml up -d --build   # self-built
```

The database is upgraded automatically at startup. Your settings, accounts
and job history live in the `/data` volume and are kept.

Dependencies are kept current by Dependabot (`.github/dependabot.yml`). Each
week it opens pull requests for Rust crates, npm packages, Docker base images
and GitHub Actions. Minor and patch updates are grouped, and major updates
get their own pull request. Every pull request runs the full test suite.
llm-subtrans is pinned by `LLM_SUBTRANS_VERSION` and updated by hand.

## Verifying the image

Published images come with:

- **Build provenance** (SLSA) and an **SBOM** stored by BuildKit next to the
  image in GHCR.
- **Signed GitHub artifact attestations** for the provenance and an SPDX SBOM,
  created by the CI run that built the image. The SBOM is also attached to
  that run as a build artifact.

Check that an image was built by this repository's workflow:

```bash
gh attestation verify oci://ghcr.io/zlx64/transflator:latest --owner zlx64
```

Inspect the SBOM and provenance stored with the image:

```bash
docker buildx imagetools inspect ghcr.io/zlx64/transflator:latest --format '{{ json .SBOM }}'
docker buildx imagetools inspect ghcr.io/zlx64/transflator:latest --format '{{ json .Provenance }}'
```

## Supported providers

The same providers llm-subtrans supports:

| Provider | ID | API key variable | Notes |
|---|---|---|---|
| OpenAI | `openai` | `OPENAI_API_KEY` | supports a custom base URL |
| Google Gemini | `gemini` | `GEMINI_API_KEY` | |
| Anthropic Claude | `claude` | `ANTHROPIC_API_KEY` | |
| DeepSeek | `deepseek` | `DEEPSEEK_API_KEY` | supports a custom base URL |
| Mistral | `mistral` | `MISTRAL_API_KEY` | supports a custom server URL |
| OpenRouter | `openrouter` | `OPENROUTER_API_KEY` | automatic routing or a specific model |
| Custom (OpenAI-compatible) | `custom` | *(optional)* | any OpenAI-compatible server, such as a local model; no key needed for a local server |

Keys set in **Settings** are encrypted at rest. For the named providers the
key is passed to the translator in its environment, never on the command line.
The *Custom* provider has no fixed variable name, so its optional key is
passed with `-k`.

## Troubleshooting

| Problem | What to check |
|---|---|
| Container is `unhealthy` | `docker logs transflator`; run `docker exec transflator transflator healthcheck` to see the error. Usually `/data` isn't writable. |
| "cross-origin request refused" (403) behind a proxy | Pass `Host` or `X-Forwarded-Host` (see [Reverse proxy](#reverse-proxy)), or set `ALLOWED_ORIGINS`. |
| Login stops working after enabling HTTPS | Set `COOKIE_SECURE=true` only when the page is really served over HTTPS. |
| Jobs fail with a permission error | The media folder is mounted read-only or isn't writable by uid 10001. |
| Plex/Jellyfin don't show the subtitle | Check the job log for the refresh line and set a path mapping if the server sees other paths. |
| Saved API keys stopped working | `APP_SECRET` changed. Set the old value back or enter the keys again. |
| Locked out | `docker exec -it transflator transflator reset-password <user>` |

## Development

```bash
# Backend (Rust workspace)
cd backend
cargo build
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo run -p transflator-api   # needs the env vars; see .env.example

# Frontend
cd frontend
npm install            # Node 22.22+, 24 or 26
npm run dev            # dev server, proxies /api to the backend
npm run build          # production build -> frontend/dist
npm run lint           # ESLint (TypeScript + React hooks rules)
npm run typecheck      # tsc --noEmit
npm test               # Vitest
```

Some backend tests run real `ffmpeg`/`ffprobe`, so install them locally. For a
local run without Docker, point `MEDIA_ROOTS`, `DATA_DIR`, `DB_PATH`,
`LLM_SUBTRANS_HOME`, `PYTHON_BIN`, `FFMPEG_BIN` and `FFPROBE_BIN` at local
paths.

### CI

`.github/workflows/publish-container.yml` runs on every push and pull request
to `main`:

1. **Backend tests**: format, clippy and the test suite.
2. **Frontend tests**: lint, type check and tests.
3. **Container smoke test**: builds the image, starts it, waits for the health
   check to report `healthy`, and checks the web page, the API and the admin
   commands.
4. **Publish** (pushes to `main`, version tags and manual runs only): runs
   only when all three jobs above pass. It pushes the image to GHCR with SBOM
   and provenance and creates signed attestations.

Pull requests never publish an image.

### Adding a translation provider

Providers map one-to-one to llm-subtrans scripts, so a new one is a small
change in the `translate` crate:

1. Add a variant to `Provider` in `backend/crates/translate/src/provider.rs`
   and fill in `script_name()`, `env_key()`, `requires_api_key()`,
   `as_str()` / `label()` / `parse()`, and add it to `all()`. That list drives
   the provider menus in the UI.
2. Map its flags in `build_command()` in
   `backend/crates/translate/src/command.rs`. Pass the key as an environment
   variable, never on the command line.
3. Optionally add `MYPROV_API_KEY` to `.env.example` and the compose file.
4. Add a unit test in `command.rs` for the exact command line. A wrong flag
   quietly ruins translations, so this test matters most.

The queue, storage, progress parsing and UI need no changes.

## Architecture

Cargo workspace under `backend/`:

| Crate | Responsibility |
|---|---|
| `config` | Settings from the environment and the database, secret encryption, startup checks, SQLite setup and migrations. |
| `media` | `ffprobe`/`ffmpeg` wrappers with timeouts, track classification, the path guard that keeps requests inside the media folders, the media cache, encoding repair and disk-space checks. |
| `translate` | The llm-subtrans command builder, process handling (start, stream, kill), progress parsing and error classification. |
| `jobs` | Job states, storage, the queue, cancel and retry, live log history, Plex/Jellyfin notifications and the drain on shutdown. |
| `api` | The `transflator` binary: REST and WebSocket API, accounts and login, origin check, serving the frontend, `/api/healthz`, and the `healthcheck` / `reset-password` / `list-users` commands. |

Frontend: Vite 8, React 19, TypeScript 6, Tailwind CSS 4, Radix UI,
TanStack Query, Zustand and React Router 8, with a WebSocket hook for live
job events. Dark mode by default.

### API

All under `/api`:

- `GET /healthz`: health (no login)
- `GET /auth/status`, `POST /auth/setup`, `POST /auth/login`, `POST /auth/logout`, `POST /auth/password`: login
- `GET /library/roots`, `GET /library/tree?root=&path=`, `GET /library/search?q=`: browsing
- `GET /media/streams?root=&path=`, `GET /media/thumbnail?root=&path=`, `GET /media/file?root=&path=`: track info, thumbnail, raw file
- `GET /models?provider=`: models for a provider
- `POST /jobs` (`{root, path, stream_index, target_language, provider, model}`), `POST /jobs/upload`: start a job
- `GET /jobs`, `GET /jobs/{id}`, `DELETE /jobs/{id}`, `DELETE /jobs?filter=all|failed|done|interrupted`: list, inspect, delete
- `GET /jobs/{id}/download`: the translated subtitle
- `POST /jobs/{id}/cancel`, `POST /jobs/{id}/retry` (`{mode: rerun|retranslate|reparse}`)
- `WS /jobs/{id}/events`: status, progress, log history and live log lines
- `GET /settings`, `PUT /settings`: settings (keys are write-only)
- `POST /settings/plex/connect`, `GET /settings/plex/connect/{pin_id}`, `GET /settings/plex/servers`: Plex sign-in
- `POST /settings/plex/test`, `POST /settings/jellyfin/test`, `DELETE /settings/plex`, `DELETE /settings/jellyfin`: media servers
- `GET /health/logs`, `GET /health/logs/{name}`: log files

Everything except `/healthz` and `/auth/*` needs a login cookie or the API
token (unless `AUTH_ENABLED=false`).

Database tables: `media_cache`, `jobs`, `settings` (secrets encrypted),
`users` and `sessions` (only a hash of each session token is stored).

### Design decisions

- **llm-subtrans in the same image.** It is pinned to a release and run as a
  subprocess (`python scripts/<provider>-subtrans.py …`). A separate sidecar
  container was left out to keep operations simple.
- **API keys stay off the command line** for the named providers, so they
  never show up in process lists. They are passed as environment variables.
  Only the *Custom* provider uses `-k`.
- **Progress from the translator's log.** Lines such as
  `Translated batch 2.3: 90/240 lines (37%)` drive the progress bar, and every
  line is forwarded to the job log.
- **SQLite with plain runtime queries** and migrations at startup.
- **Local login with session cookies**, on by default, plus an optional API
  token for scripts.

### Project layout

```
TranSFlator/
├── backend/                  # Rust workspace
│   └── crates/
│       ├── api/              # server binary: REST + WebSocket, login, admin commands
│       ├── config/           # settings, secrets, startup checks, database
│       ├── jobs/             # queue, job states, storage, media server notifications
│       ├── media/            # ffprobe/ffmpeg, track classification, path guard, encoding
│       └── translate/        # llm-subtrans command builder, process, progress
├── frontend/                 # React + Vite + TypeScript + Tailwind
├── docker/
│   ├── Dockerfile            # multi-stage: Rust -> Node -> Python runtime
│   └── docker-compose.yml
├── .github/
│   ├── workflows/            # CI: tests, smoke test, publish with SBOM + provenance
│   └── dependabot.yml        # weekly dependency updates
├── .env.example
└── README.md
```

## License

[MIT](LICENSE)
