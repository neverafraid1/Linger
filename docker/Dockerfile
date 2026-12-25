# syntax=docker/dockerfile:1.7

# `release` is the publishing default. Use `debug` for fast local container
# iterations: docker build --build-arg BUILD_MODE=debug ...
ARG BUILD_MODE=release
ARG FFMPEG_RUNTIME_IMAGE=ghcr.io/neverafraid1/linlang:latest

# ============================================================
# Stage 1: Build the bundled Web UI
# ============================================================
FROM node:24-trixie-slim AS web-builder

WORKDIR /app/admin-ui

COPY admin-ui/package.json admin-ui/package-lock.json ./
RUN npm ci

COPY admin-ui ./
RUN npm run build

# ============================================================
# Stage 2: Build the server
# ============================================================
FROM rust:1.100.1-slim-trixie AS builder

ARG BUILD_MODE

# Install build dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libclang-dev \
    clang \
    mold \
    nasm \
    cmake \
    make \
    libavcodec-dev \
    libavformat-dev \
    libavutil-dev \
    && rm -rf /var/lib/apt/lists/*

ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold"

WORKDIR /app

# Cache dependencies layer - copy manifests first
COPY Cargo.toml Cargo.lock ./
COPY crates/emby-core/Cargo.toml crates/emby-core/
COPY crates/emby-dto/Cargo.toml crates/emby-dto/
COPY crates/emby-db/Cargo.toml crates/emby-db/
COPY crates/emby-media/Cargo.toml crates/emby-media/
COPY crates/emby-scanner/Cargo.toml crates/emby-scanner/
COPY crates/emby-metadata/Cargo.toml crates/emby-metadata/
COPY crates/emby-clouddrive/Cargo.toml crates/emby-clouddrive/
COPY crates/emby-app/Cargo.toml crates/emby-app/
COPY crates/emby-api/Cargo.toml crates/emby-api/
COPY crates/emby-server/Cargo.toml crates/emby-server/
COPY tests/Cargo.toml tests/

# Create dummy source files to cache dependencies. These artifacts deliberately
# remain in the intermediate layer so an external registry cache can restore
# them on GitHub's ephemeral runners; cache mounts would not survive a runner.
RUN mkdir -p crates/emby-core/src crates/emby-dto/src crates/emby-db/src \
    crates/emby-media/src crates/emby-scanner/src crates/emby-metadata/src \
    crates/emby-clouddrive/src crates/emby-app/src crates/emby-api/src crates/emby-server/src tests && \
    echo "pub fn placeholder() {}" > crates/emby-core/src/lib.rs && \
    echo "pub fn placeholder() {}" > crates/emby-dto/src/lib.rs && \
    echo "pub fn placeholder() {}" > crates/emby-db/src/lib.rs && \
    echo "pub fn placeholder() {}" > crates/emby-media/src/lib.rs && \
    echo "pub fn placeholder() {}" > crates/emby-scanner/src/lib.rs && \
    echo "pub fn placeholder() {}" > crates/emby-metadata/src/lib.rs && \
    echo "pub fn placeholder() {}" > crates/emby-clouddrive/src/lib.rs && \
    echo "pub fn placeholder() {}" > crates/emby-app/src/lib.rs && \
    echo "pub fn placeholder() {}" > crates/emby-api/src/lib.rs && \
    echo "fn main() {}" > crates/emby-server/src/main.rs && \
    echo "" > tests/integration.rs && \
    if [ "$BUILD_MODE" = "debug" ]; then cargo build --bin linlang-server; \
    elif [ "$BUILD_MODE" = "release" ]; then cargo build --release --bin linlang-server; \
    else echo "Unsupported BUILD_MODE: $BUILD_MODE" >&2; exit 1; fi

# Copy actual source code
COPY . .

# Only the final binary depends on the release tag. Keeping this below the
# dependency cache stages avoids rebuilding Debian packages for each release.
ARG LINLANG_VERSION=dev
ENV LINLANG_VERSION=${LINLANG_VERSION}
ARG LINLANG_GIT_REVISION=local
ENV LINLANG_GIT_REVISION=${LINLANG_GIT_REVISION}

# Pin the compiler used for the server build. Formatting belongs to local/CI
# validation and is intentionally not installed into the image build stage.
ENV RUSTUP_TOOLCHAIN=1.100.1

# Build against the Debian FFmpeg shared libraries installed in the runtime
# stage. Keeping the binary and FFmpeg in the same image avoids brittle static
# linking across every codec dependency while preserving the release profile.
# Optional BuildKit secrets inject compile-time OAuth client IDs without ever
# embedding them into image build-arg history or Git source.
# Bump this non-secret revision when rotating either ID to invalidate the layer.
ARG OAUTH_CONFIG_REV=0
RUN --mount=type=secret,id=linlang_trakt_client_id \
    --mount=type=secret,id=linlang_ducklog_client_id \
    : "$OAUTH_CONFIG_REV" && \
    find crates tests -type f -name '*.rs' -exec touch {} + && \
    mkdir -p /out && \
    export LINLANG_TRAKT_CLIENT_ID="$(cat /run/secrets/linlang_trakt_client_id 2>/dev/null || true)" && \
    export LINLANG_DUCKLOG_CLIENT_ID="$(cat /run/secrets/linlang_ducklog_client_id 2>/dev/null || true)" && \
    if [ "$BUILD_MODE" = "debug" ]; then cargo build --bin linlang-server && cp target/debug/linlang-server /out/linlang-server; \
    elif [ "$BUILD_MODE" = "release" ]; then cargo build --release --bin linlang-server && cp target/release/linlang-server /out/linlang-server; \
    else echo "Unsupported BUILD_MODE: $BUILD_MODE" >&2; exit 1; fi

# Local builds compile `web-builder` and `builder` automatically.
# CI release builds override `server-bin` and `web-assets` via BuildKit
# `--build-context` to inject host-cached artifacts while keeping Stage 4
# (runtime) as a single source of truth.
FROM scratch AS server-bin
COPY --from=builder /out/linlang-server /linlang-server

FROM scratch AS web-assets
COPY --from=web-builder /app/web /web

# The release workflow overrides this named context with a small, versioned
# FFmpeg payload. Local builds reuse the FFmpeg bundled in the latest image.
# FFmpeg compilation lives exclusively in docker/Dockerfile.ffmpeg, so an
# ordinary Linlang image build can never compile codec/filter/scale sources.
FROM ${FFMPEG_RUNTIME_IMAGE} AS ffmpeg-runtime

FROM pgvector/pgvector:pg18-trixie AS postgres-tools

# ============================================================
# Stage 3: Bundled SIL OFL 1.1 cover generator fonts
# ============================================================
FROM debian:trixie-slim AS fonts-assets

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    unzip \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /app/fonts/licenses \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://github.com/atelier-anchor/smiley-sans/releases/download/v2.0.1/smiley-sans-v2.0.1.zip" \
        -o /tmp/smiley-sans.zip \
    && unzip -j -o /tmp/smiley-sans.zip "SmileySans-Oblique.ttf" -d /app/fonts \
    && rm -f /tmp/smiley-sans.zip \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://github.com/lxgw/LxgwWenKai/releases/download/v1.330/LXGWWenKai-Bold.ttf" \
        -o /app/fonts/LXGWWenKai-Bold.ttf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/notofonts/noto-cjk/Serif2.003/Serif/OTF/SimplifiedChinese/NotoSerifCJKsc-Bold.otf" \
        -o /app/fonts/NotoSerifCJKsc-Bold.otf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/JulietaUla/Montserrat/v7.222/fonts/ttf/Montserrat-Bold.ttf" \
        -o /app/fonts/Montserrat-Bold.ttf \
    && printf '%s\n' \
        'b447d7e781f08bc95c4c9f23ba71ed2b8ebb639aa7184485c71c4ca5afcd25c4  /app/fonts/SmileySans-Oblique.ttf' \
        '7a356605eb36c92e29cc64090e2856e4675694572a2ae4da84adbadffecae907  /app/fonts/LXGWWenKai-Bold.ttf' \
        '8af07d4b6c2e82bcc72a30e066eaf295f11b9424f4aad2eaa9fe0e9c3b38fc73  /app/fonts/NotoSerifCJKsc-Bold.otf' \
        '4e6d93bc38122c371acb8dc0dbefbf2649c235191e1be136bb5720546d719808  /app/fonts/Montserrat-Bold.ttf' \
        | sha256sum -c - \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/atelier-anchor/smiley-sans/v2.0.1/LICENSE" \
        -o /app/fonts/licenses/SmileySans-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/lxgw/LxgwWenKai/v1.330/OFL.txt" \
        -o /app/fonts/licenses/LXGWWenKai-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/notofonts/noto-cjk/Serif2.003/Serif/LICENSE" \
        -o /app/fonts/licenses/NotoSerifCJKsc-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/JulietaUla/Montserrat/v7.222/OFL.txt" \
        -o /app/fonts/licenses/Montserrat-OFL.txt


# ============================================================
# Stage 4: Runtime
# ============================================================
FROM debian:trixie-slim AS runtime

# BuildKit provides the target architecture for multi-platform release builds.
# Intel's Media SDK/oneVPL runtime is only packaged for x86_64 Debian; VAAPI
# and Vulkan remain available on ARM through the generic dependencies below.
ARG TARGETARCH

LABEL org.opencontainers.image.title="Linlang" \
      org.opencontainers.image.description="Linlang 是使用 Rust 编写、兼容 Emby 客户端的视频媒体服务器，支持电影、剧集、本地视频和 STRM 媒体库。" \
      org.opencontainers.image.licenses="SSPL-1.0" \
      org.opencontainers.image.source="https://github.com/neverafraid1/Linlang"

# Keep only the Debian libav ABI required by in-process format/codec probing and
# the shared codec libraries used by the independently built current FFmpeg.
# Installing Debian's `ffmpeg` meta-package would add a second CLI plus GUI,
# capture-device and other unused runtime packages. Hardware transcoding
# dependencies are deliberately retained: they are activated only after the
# startup self-test confirms a mounted, working device.
RUN apt-get update && apt-get install -y --no-install-recommends \
    libavcodec61 \
    libavformat61 \
    libavutil59 \
    libaom3 \
    libass9 \
    libdav1d7 \
    libfontconfig1 \
    libfreetype6 \
    libfribidi0 \
    liblcms2-2 \
    libmp3lame0 \
    libdrm2 \
    libopenjp2-7 \
    libopus0 \
    libtheora0 \
    libva-drm2 \
    libva2 \
    libvorbis0a \
    libvorbisenc2 \
    libvpx9 \
    libwebp7 \
    libx264-164 \
    libx265-215 \
    libzimg2 \
    libzmq5 \
    libvulkan1 \
    libshaderc1 \
    libpq5 \
    ca-certificates \
    mesa-va-drivers \
    mesa-vulkan-drivers \
    tzdata \
    curl \
    tar \
    gzip \
    && if [ "$TARGETARCH" = "amd64" ]; then \
         apt-get install -y --no-install-recommends \
           libmfx-gen1.2 \
           libvpl2 \
           intel-media-va-driver; \
       fi \
    && rm -rf /var/lib/apt/lists/*

# Create non-root user
RUN useradd -m -u 1000 -s /bin/bash linlang

WORKDIR /app

# Copy compiled binary
COPY --from=server-bin --chown=linlang:linlang /linlang-server /app/linlang-server

# Copy migrations
COPY --chown=linlang:linlang migrations /app/migrations

# Copy the upstream FFmpeg executables and runtime libraries through stable
# command paths. Headers, examples, and pkg-config files stay in the builder.
COPY --from=ffmpeg-runtime /opt/ffmpeg/bin /opt/ffmpeg/bin
COPY --from=ffmpeg-runtime /opt/ffmpeg/lib /opt/ffmpeg/lib
COPY --from=postgres-tools /usr/lib/postgresql/18/bin/pg_dump /usr/local/bin/pg_dump
COPY --from=postgres-tools /usr/lib/postgresql/18/bin/pg_restore /usr/local/bin/pg_restore
RUN printf '%s\n' \
    '#!/bin/sh' \
    'exec env LD_LIBRARY_PATH=/opt/ffmpeg/lib${LD_LIBRARY_PATH:+:${LD_LIBRARY_PATH}} /opt/ffmpeg/bin/ffmpeg "$@"' \
    > /usr/local/bin/ffmpeg \
    && printf '%s\n' \
    '#!/bin/sh' \
    'exec env LD_LIBRARY_PATH=/opt/ffmpeg/lib${LD_LIBRARY_PATH:+:${LD_LIBRARY_PATH}} /opt/ffmpeg/bin/ffprobe "$@"' \
    > /usr/local/bin/ffprobe \
    && chmod 755 /usr/local/bin/ffmpeg /usr/local/bin/ffprobe

# Copy the bundled Web UI. The server exposes it at /web/.
COPY --from=web-assets --chown=linlang:linlang /web /app/web

# Copy the bundled SIL OFL 1.1 cover generator fonts.
COPY --from=fonts-assets --chown=linlang:linlang /app/fonts /app/fonts

# License text is part of the distribution. Documentation and source files are
# intentionally omitted from the runtime image.
COPY --chown=linlang:linlang LICENSE /usr/share/doc/linlang/LICENSE

# Create data directories
RUN mkdir -p /data/config /data/cache /data/transcodes /data/images /data/fonts \
    && chown -R linlang:linlang /data

USER linlang

# Default environment
ENV SERVER_HOST=0.0.0.0
ENV SERVER_PORT=8096
ENV RUST_LOG=info
ENV TRANSCODE_DIR=/data/transcodes
ENV CACHE_DIR=/data/cache
ENV CONFIG_DIR=/data/config
ENV DATA_DIR=/data
ENV WEB_DIR=/app/web
ENV LINLANG_FONTS_DIR=/app/fonts
ENV FFMPEG_PATH=/usr/local/bin/ffmpeg
ENV FFPROBE_PATH=/usr/local/bin/ffprobe

EXPOSE 8096

HEALTHCHECK --interval=30s --timeout=10s --start-period=30s --retries=3 \
    CMD curl -f "http://localhost:${SERVER_PORT}/System/Info/Public" || exit 1

ENTRYPOINT ["/app/linlang-server"]
