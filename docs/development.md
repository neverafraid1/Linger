# Linlang 开发指南

本文面向贡献者。项目简介与快速部署见仓库根目录的 [`README.md`](../README.md)。

## 架构与目录

Linlang 是 Rust 2024 工作区：`emby-core` 负责配置和共享状态，`emby-dto` 定义 API 类型，
`emby-db` 封装 PostgreSQL，`emby-api` 提供 Axum 路由；扫描、元数据、媒体处理和服务入口
分别位于 `crates/` 下的对应 crate。集成测试在 `tests/`，数据库迁移在 `migrations/`。

管理端使用 React、TypeScript 和 Vite，源码位于 `admin-ui/src/`。Docker 定义在 `docker/`，
使用与运维专题文档位于 `docs/`。

```text
Emby 客户端或 Web 管理端
            |
            v
       Axum API 层
            |
   +--------+---------+
   |        |         |
PostgreSQL Redis  扫描/元数据/FFmpeg
```

## 本地环境

使用仓库固定的 Rust 工具链，并安装 Node.js LTS、npm、PostgreSQL 和 FFmpeg 开发库。先启动
开发数据库和 Redis：

```sh
docker compose -f docker/docker-compose.dev.yml up -d db redis
```

启动后端：

```sh
DATABASE_URL=postgres://linlang:password@localhost:5432/linlang \
REDIS_URL=redis://localhost:6379/0 \
WEB_DIR=web \
cargo run --package linlang-server
```

启动或构建管理端：

```sh
cd admin-ui
npm ci
npm run dev
# 生产静态资源：npm run build
```

## 验证

```sh
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked
cargo test --workspace --exclude emby-integration-tests --locked

DATABASE_URL=postgres://linlang:password@localhost:5432/linlang_test \
  cargo test --package emby-integration-tests -- --include-ignored
```

管理端使用 `npm run build` 同时进行 TypeScript 检查。变更公开 API 时，还应针对真实 Emby
核对请求、状态码、响应结构和副作用；不能仅以路由存在或 OpenAPI 字段相似作为兼容依据。

## Docker 调试

本地迭代使用 debug 构建：

```sh
docker build --build-arg BUILD_MODE=debug \
  -f docker/Dockerfile \
  -t ghcr.io/neverafraid1/linlang:latest .
```

贡献规范见根目录 `AGENTS.md`。

## 封面字体与授权文件

`docker/fonts.sha256` 每行记录最终文件的 SHA-256、相对路径和固定版本的下载地址。
更新字体时同时核对授权文件。Google Fonts 使用完整提交 SHA，其他上游使用版本标签。
ZIP 地址可用 `#路径` 指定成员，默认成员名与目标路径相同。摘要针对解压后的文件。

主分支 CI 按清单摘要预热 Actions 缓存。发版时 `fonts` 任务逐个核验缓存，缺失或损坏的
文件由 `docker/prepare-fonts.sh` 补齐。两个架构共用该任务上传的一份产物，通过
`fonts-assets` 构建上下文注入，镜像内的 `/app/fonts` 会再次核验。普通本地
`docker build` 由 Dockerfile 在构建机架构下执行同一脚本，无需预备目录。
