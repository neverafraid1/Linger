# Linger

Linger 是使用 **Rust 2024 + Axum + PostgreSQL 18** 编写、兼容 **Emby** 协议的轻量高性能视频媒体服务器，内置 React/Vite Web 管理端，面向电影、剧集、本地视频与 `.strm` 媒体库场景。

## 核心特性

- **Emby 4.10 客户端兼容**：兼容主流 Emby 第三方客户端（如 CapyPlayer、Infuse、Hills、VidHub、SenPlayer 等）的认证、媒体库浏览、多字段排序/筛选、合集、播放列表、演职员、章节与跳过片头、外挂/内嵌字幕、直放/转码与播放进度同步。
- **高性能、低内存**：面向 15 万+ 条目大库优化的 PostgreSQL 18 三层模型（`media_entities` / `media_presentations` / `media_versions`）与零扩展 CJK 二元组索引，单机无 Redis 即可维持低延迟与低内存常驻。
- **元数据与图片管线**：支持本地 NFO 优先读写、TMDB / TVDB / Fanart 刮削、内容寻址图片缓存与按需缩放/WebP、以及从现有 Emby 服务器一键迁移媒体库与用户。
- **灵活播放与转码**：支持本地文件 `Range` 直放、`.strm` 直连中继、以及可选的 FFmpeg 软/硬解 HLS 转码（VAAPI / Intel QSV / NVENC）。
- **开箱即用的 Web 管理端**：内置管理控制台（`/web/`），不提供 Web 播放器，专注媒体库与服务器管理。

## 快速开始（Docker Compose）

1. 复制环境变量模板并设置数据库密码和媒体目录：

```bash
cp .env.example .env
# 编辑 .env，至少填写 POSTGRES_PASSWORD 和 MEDIA_PATH
```

2. 启动服务（默认仅启动 `app` + `PostgreSQL 18`，可选 `--profile with-redis` 开启 Redis）：

```bash
docker compose up -d
```

3. 浏览器打开 `http://<你的主机IP>:8096/web/` 完成管理员初始化，即可在 Emby 客户端中添加服务器连接。

> 媒体目录通过 `.env` 中的 `MEDIA_PATH` 以只读挂载到容器 `/media`；应用数据与 PostgreSQL 数据分别保存在 Docker named volume（`linger-data`、`linger-postgres18-data`）中。外网多用户 302 直链等网盘能力建议由独立前置网关承担，Linger 专注媒体库核心能力。

## 项目结构

- `crates/emby-core`：配置、共享状态、并发原语与可选 Redis 缓存
- `crates/emby-dto`：Emby 兼容 API 数据模型
- `crates/emby-db`：PostgreSQL 18 数据访问层与仓储
- `crates/emby-media`：`ffmpeg-next` 探测、FFmpeg 转码、STRM 与字幕处理
- `crates/emby-scanner`：目录流式扫描、NFO 读写与文件监听
- `crates/emby-metadata`：TMDB / TVDB / Fanart 元数据与图片抓取
- `crates/emby-api`：Axum HTTP/WebSocket 路由、认证与 Public ID 中间件
- `crates/emby-server`：服务入口、后台任务调度与 LAN UDP 自动发现
- `admin-ui/`：React + TypeScript + Vite Web 管理端
- `migrations/`：PostgreSQL 数据库迁移脚本
- `tests/`：PostgreSQL 集成测试套件

## 本地构建与测试

```bash
cargo fmt --all
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets --locked
cargo test --workspace --exclude emby-integration-tests --locked

# 启动本地开发数据库并运行集成测试
docker compose -f docker/docker-compose.dev.yml up -d db
DATABASE_URL=postgres://linger:password@localhost:5432/linger_test \
  cargo test --package emby-integration-tests -- --include-ignored

# 构建管理端
(cd admin-ui && npm ci && npm run build)
```

更多开发、备份恢复与发布说明见：
- [开发指南](docs/development.md)
- [发布镜像说明](docs/releasing.md)
- [从 Emby 迁移](docs/emby-migration.md)
- [备份与恢复](docs/backup-and-restore.md)

## 许可证

本项目采用 [Server Side Public License v1 (SSPL-1.0)](LICENSE) 许可协议。你可以自由查看、构建、修改和自部署；如修改源码或将本软件作为服务向第三方提供，须遵守 SSPL-1.0 开源义务。
