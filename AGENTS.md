# Repository Guidelines

## 项目结构与模块组织

Linlang 是一个 Rust 2024 工作区，实现兼容 Emby 的视频媒体服务器。工作区 crate 位于
`crates/`：`emby-core` 负责配置与共享状态，`emby-dto` 定义 API 数据类型，`emby-db`
负责 PostgreSQL 数据访问，`emby-api` 提供 Axum 路由；扫描、元数据、媒体和服务器功能各自
位于对应 crate。`tests/` 是唯一的 `emby-integration-tests` 包。数据库变更放在
`migrations/`，使用递增编号和描述性名称，例如 `027_descriptive_change.sql`。

React/Vite 管理端源码在 `admin-ui/src/`，构建产物为 `admin-ui/dist/`，不应提交。Docker
定义位于 `docker/`，运维文档在 `docs/`，一次性的兼容性验证与审计工具在 `scripts/`。

## 容器验证与本地部署

隔离开发与集成验证使用 `docker/docker-compose.eval.yml` 或本地 Docker 环境，默认不改动宿主机生产服务。构建本地镜像可在仓库根目录执行 `docker build -f docker/Dockerfile -t ghcr.io/neverafraid1/linlang:latest .`（本地迭代可加 `--build-arg BUILD_MODE=debug`）。保留持久化数据卷，不得使用 `down -v` 或重置共享数据库。

## 构建、测试与开发命令

- `cargo fmt --all`：格式化全部 Rust crate；提交前必须运行。
- `cargo check --workspace`：快速检查整个 Rust 工作区的类型和编译错误。
- `cargo test --workspace --exclude emby-integration-tests`：运行不需要数据库的单元测试。
- `docker compose -f docker/docker-compose.dev.yml up -d db`：启动本地 PostgreSQL；随后使用
  `DATABASE_URL=postgres://linlang:password@localhost:5432/linlang_test cargo test --package emby-integration-tests -- --include-ignored`
  运行集成测试。
- `DATABASE_URL=... WEB_DIR=web cargo run --package linlang-server`：启动后端。在
  `admin-ui/` 中使用 `npm ci`、`npm run dev` 或 `npm run build`。

## 编码风格与命名

遵循 `rustfmt` 默认格式与惯用 Rust：模块、函数、文件使用 `snake_case`，类型使用
`PascalCase`，常量使用 `SCREAMING_SNAKE_CASE`。路由处理、DTO、持久化代码和媒体逻辑应留在
各自职责所属的 crate，避免跨层依赖。TypeScript 使用两个空格缩进；React 组件使用
`PascalCase`，变量使用 camelCase。仓库未配置独立 lint 命令，`npm run build` 会进行
TypeScript 类型检查。

## 测试要求

需要 PostgreSQL 的端点测试应放入对应的 `tests/*_test.rs`，在 `tests/integration.rs` 注册，
并标记 `#[ignore]`。复用会执行迁移并启动进程内服务的 `common::TestApp`。测试应验证状态码及
Emby 响应结构或副作用；聚焦运行时，在 `-- --include-ignored` 前附加测试名称。

## 提交与拉取请求

提交历史采用简洁的 Conventional Commit 风格，如 `feat: add first-run administrator setup`
和 `ci: ship current FFmpeg with releases`。使用 `feat`、`fix`、`docs`、`ci` 或 `chore`
前缀，并用祈使句概述变更。拉取请求需说明行为变化、列出验证命令、关联相关 issue；涉及管理端
可见变更时附截图。禁止提交 `.env`、API 密钥、本地媒体、数据库、缓存或生成的 `web/` 资源。
