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

# The release workflow overrides this named context with a small, versioned
# FFmpeg payload. Local builds reuse the FFmpeg bundled in the latest image.
# FFmpeg compilation lives exclusively in docker/Dockerfile.ffmpeg, so an
# ordinary Linlang image build can never compile codec/filter/scale sources.
FROM ${FFMPEG_RUNTIME_IMAGE} AS ffmpeg-runtime

# ============================================================
# Stage 2: Build the server
# ============================================================
FROM rust:1.100.1-slim-trixie AS builder

ARG BUILD_MODE

# Install build dependencies (links directly against /opt/ffmpeg rather than Debian libav*-dev)
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    pkg-config \
    libclang-dev \
    clang \
    mold \
    nasm \
    cmake \
    make \
    && rm -rf /var/lib/apt/lists/*

COPY --from=ffmpeg-runtime /opt/ffmpeg /opt/ffmpeg

# Prepare the FFmpeg 9+ CUDA bindgen shim and, when building locally from a
# headerless runtime image (e.g. `linlang:latest`), fetch only the matching
# upstream public headers + generate `.pc` files for `/opt/ffmpeg/lib`.
RUN printf '%s\n' \
    'typedef struct CUarray_st *CUarray;' \
    'typedef struct CUDA_ARRAY3D_DESCRIPTOR_st {' \
    '    unsigned long Width;' \
    '    unsigned long Height;' \
    '    unsigned long Depth;' \
    '    int Format;' \
    '    unsigned int NumChannels;' \
    '    unsigned int Flags;' \
    '} CUDA_ARRAY3D_DESCRIPTOR;' \
    > /tmp/ff9_cuda_shim.h \
    && if [ ! -d /opt/ffmpeg/include ]; then \
         ff_ver="$(grep -haoE 'FFmpeg version [0-9]+\.[0-9]+(\.[0-9]+)?' /opt/ffmpeg/lib/libavutil.so* | head -n 1 | awk '{print $3}')" && \
         test -n "$ff_ver" && \
         mkdir -p /tmp/ff-hdrs /opt/ffmpeg/include /opt/ffmpeg/lib/pkgconfig && \
         curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors \
           "https://codeload.github.com/FFmpeg/FFmpeg/tar.gz/refs/tags/n${ff_ver}" \
           | tar -xz -C /tmp/ff-hdrs --strip-components=1 \
               "FFmpeg-n${ff_ver}/libavutil" \
               "FFmpeg-n${ff_ver}/libavcodec" \
               "FFmpeg-n${ff_ver}/libavformat" && \
         for dir in libavutil libavcodec libavformat; do \
           mkdir -p "/opt/ffmpeg/include/${dir}" && \
           find "/tmp/ff-hdrs/${dir}" -maxdepth 1 -name '*.h' -exec cp {} "/opt/ffmpeg/include/${dir}/" \; ; \
         done && \
         rm -rf /tmp/ff-hdrs && \
         printf '%s\n' \
           '#ifndef AVUTIL_AVCONFIG_H' \
           '#define AVUTIL_AVCONFIG_H' \
           '#define AV_HAVE_BIGENDIAN 0' \
           '#define AV_HAVE_FAST_UNALIGNED 1' \
           '#endif' \
           > /opt/ffmpeg/include/libavutil/avconfig.h && \
         printf '#ifndef AVUTIL_FFVERSION_H\n#define AVUTIL_FFVERSION_H\n#define FFMPEG_VERSION "%s"\n#endif\n' "$ff_ver" \
           > /opt/ffmpeg/include/libavutil/ffversion.h && \
         for lib in avutil avcodec avformat; do \
           if [ ! -e "/opt/ffmpeg/lib/lib${lib}.so" ]; then \
             so_target="$(find /opt/ffmpeg/lib -maxdepth 1 -name "lib${lib}.so.*" | sort | head -n 1)" && \
             test -n "$so_target" && ln -s "$(basename "$so_target")" "/opt/ffmpeg/lib/lib${lib}.so"; \
           fi && \
           printf 'prefix=/opt/ffmpeg\nlibdir=${prefix}/lib\nincludedir=${prefix}/include\n\nName: lib%s\nDescription: FFmpeg %s\nVersion: %s\nLibs: -L${libdir} -l%s\nCflags: -I${includedir}\n' \
             "$lib" "$lib" "$ff_ver" "$lib" > "/opt/ffmpeg/lib/pkgconfig/lib${lib}.pc"; \
         done; \
       fi

ENV BINDGEN_EXTRA_CLANG_ARGS="-include /tmp/ff9_cuda_shim.h" \
    PKG_CONFIG_LIBDIR="/opt/ffmpeg/lib/pkgconfig" \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold -C link-arg=-Wl,-rpath,/opt/ffmpeg/lib -C link-arg=-Wl,--disable-new-dtags -C link-arg=-Wl,--allow-shlib-undefined" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-C link-arg=-fuse-ld=mold -C link-arg=-Wl,-rpath,/opt/ffmpeg/lib -C link-arg=-Wl,--disable-new-dtags -C link-arg=-Wl,--allow-shlib-undefined"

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
        "https://raw.githubusercontent.com/notofonts/noto-cjk/Sans2.004/Sans/OTF/SimplifiedChinese/NotoSansCJKsc-Black.otf" \
        -o /app/fonts/NotoSansCJKsc-Black.otf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://github.com/NightFurySL2001/WD-XL-font/releases/download/v2.100/WD-XLLubrifontSC-Regular.otf" \
        -o /app/fonts/WD-XLLubrifontSC-Regular.otf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/google/fonts/main/ofl/zcoolxiaowei/ZCOOLXiaoWei-Regular.ttf" \
        -o /app/fonts/ZCOOLXiaoWei-Regular.ttf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/google/fonts/main/ofl/zcoolkuaile/ZCOOLKuaiLe-Regular.ttf" \
        -o /app/fonts/ZCOOLKuaiLe-Regular.ttf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://github.com/lxgw/LxgwWenKai/releases/download/v1.330/LXGWWenKai-Bold.ttf" \
        -o /app/fonts/LXGWWenKai-Bold.ttf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/notofonts/noto-cjk/Serif2.003/Serif/OTF/SimplifiedChinese/NotoSerifCJKsc-Bold.otf" \
        -o /app/fonts/NotoSerifCJKsc-Bold.otf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/JulietaUla/Montserrat/v7.222/fonts/ttf/Montserrat-Bold.ttf" \
        -o /app/fonts/Montserrat-Bold.ttf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/google/fonts/main/ofl/bebasneue/BebasNeue-Regular.ttf" \
        -o /app/fonts/BebasNeue-Regular.ttf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/JulietaUla/Montserrat/v7.222/fonts/ttf/Montserrat-BlackItalic.ttf" \
        -o /app/fonts/Montserrat-BlackItalic.ttf \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/google/fonts/main/ofl/cinzeldecorative/CinzelDecorative-Bold.ttf" \
        -o /app/fonts/CinzelDecorative-Bold.ttf \
    && printf '%s\n' \
        'b447d7e781f08bc95c4c9f23ba71ed2b8ebb639aa7184485c71c4ca5afcd25c4  /app/fonts/SmileySans-Oblique.ttf' \
        '2267c4a0312d267dff8c0d1609948f7d949a3da8be3e126f5e2690cb9cc883b4  /app/fonts/NotoSansCJKsc-Black.otf' \
        '47e31f0e30ca527918e18b2e6e80d4bf84aa79880b4d916198da6e80929f65d8  /app/fonts/WD-XLLubrifontSC-Regular.otf' \
        'a42b620140f493db42f741351dfbf343c0936d58588ee8004b8b2a218d997ff1  /app/fonts/ZCOOLXiaoWei-Regular.ttf' \
        '812a6fc1fe54b6d73a419245c32dfeba8aa33104d5be90d1cf6af082007cb71d  /app/fonts/ZCOOLKuaiLe-Regular.ttf' \
        '7a356605eb36c92e29cc64090e2856e4675694572a2ae4da84adbadffecae907  /app/fonts/LXGWWenKai-Bold.ttf' \
        '8af07d4b6c2e82bcc72a30e066eaf295f11b9424f4aad2eaa9fe0e9c3b38fc73  /app/fonts/NotoSerifCJKsc-Bold.otf' \
        '4e6d93bc38122c371acb8dc0dbefbf2649c235191e1be136bb5720546d719808  /app/fonts/Montserrat-Bold.ttf' \
        '08e4623805102d819f58601e46e345648846075e363b2ceb23313c2d1c83ec73  /app/fonts/BebasNeue-Regular.ttf' \
        'f8d7786409215d1bc854622cd5484210a2d8ea9bbbecb4c6770707dff10bc42a  /app/fonts/Montserrat-BlackItalic.ttf' \
        'e854e68a388aa50d742a4415c1ae5c17a617ef7956c95a70021d0a4a44f20518  /app/fonts/CinzelDecorative-Bold.ttf' \
        | sha256sum -c - \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/atelier-anchor/smiley-sans/v2.0.1/LICENSE" \
        -o /app/fonts/licenses/SmileySans-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/google/fonts/main/ofl/wdxllubrifontsc/OFL.txt" \
        -o /app/fonts/licenses/WDXLLubrifontSC-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/google/fonts/main/ofl/zcoolxiaowei/OFL.txt" \
        -o /app/fonts/licenses/ZCOOLXiaoWei-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/google/fonts/main/ofl/zcoolkuaile/OFL.txt" \
        -o /app/fonts/licenses/ZCOOLKuaiLe-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/lxgw/LxgwWenKai/v1.330/OFL.txt" \
        -o /app/fonts/licenses/LXGWWenKai-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/notofonts/noto-cjk/Serif2.003/Serif/LICENSE" \
        -o /app/fonts/licenses/NotoSerifCJKsc-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/JulietaUla/Montserrat/v7.222/OFL.txt" \
        -o /app/fonts/licenses/Montserrat-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/google/fonts/main/ofl/bebasneue/OFL.txt" \
        -o /app/fonts/licenses/BebasNeue-OFL.txt \
    && curl -fsSL --retry 4 --retry-delay 2 --retry-all-errors --connect-timeout 15 \
        "https://raw.githubusercontent.com/google/fonts/main/ofl/cinzeldecorative/OFL.txt" \
        -o /app/fonts/licenses/CinzelDecorative-OFL.txt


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

# Single FFmpeg runtime stack: both `linlang-server` (`ffmpeg-sys-next`) and
# `/usr/local/bin/ffmpeg` share `/opt/ffmpeg/lib` without duplicating Debian's
# `libavcodec61`/`libavformat61`/`libavutil59`. Non-hardware software Vulkan
# drivers (`lvp`, `gfxstream`) are removed in the same layer while retaining
# 100% of Intel/AMD/Mesa/VAAPI/QSV/Vulkan hardware drivers.
RUN apt-get update && apt-get install -y --no-install-recommends \
    libaom3 \
    libass9 \
    libdav1d7 \
    libfontconfig1 \
    libfreetype6 \
    libfribidi0 \
    libgnutls30t64 \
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
    libwebpmux3 \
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
    && rm -f \
         /usr/lib/*/libvulkan_lvp.so \
         /usr/lib/*/libvulkan_gfxstream.so \
         /usr/share/vulkan/icd.d/lvp_icd*.json \
         /usr/share/vulkan/icd.d/gfxstream_vk_icd*.json \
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
RUN printf '%s\n' '/opt/ffmpeg/lib' > /etc/ld.so.conf.d/linlang-ffmpeg.conf \
    && ldconfig \
    && printf '%s\n' \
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
