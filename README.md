# Linlang

Linlang 是一款轻量、高速、兼容 **Emby** 客户端的视频媒体服务器，适合在 NAS 或个人服务器上自建影视库。

它专注于媒体库管理与客户端协议兼容，不内置网页播放器，配合你习惯的 Emby 客户端（如 CapyPlayer、Infuse、Hills、SenPlayer 等）即可获得流畅的观影体验。

## 特点

- **开箱兼容 Emby 客户端**：支持主流第三方 Emby 播放器的浏览、搜索、筛选排序、合集、播放列表、演职员、章节与跳过片头、外挂/内嵌字幕、HTTP ETag/304 缓存及播放进度同步。
- **轻量且快速**：面向十万级以上影视库深度优化，内置 SIMD 加速海报墙渲染与内存/磁盘多级缓存，响应快、内存占用低，普通 NAS 即可轻松运行。
- **灵活的媒体库与安全防护**：支持电影、剧集、本地视频和 `.strm` 文件；内置网盘掉盘探活与防误删熔断保护；支持本地 NFO 优先读取、自动刮削（TMDB / TVDB / Fanart），以及从现有 Emby 服务器免预扫描直接导入（支持随时停止）。
- **直放、302 直链与可选转码**：默认支持原画直放与 `.strm` 播放，内置外部 **302 直链解析 Webhook**（含透明缓存与并发 Range 合并），按需可开启软/硬解转码（VAAPI / Intel QSV / NVENC）。
- **丰富扩展与中文管理端**：浏览器访问 `/web/` 即可管理媒体库、用户权限、元数据编辑、备份恢复，以及 **302 直链、CloudDrive2 协同预取、Trakt/DuckLog 双向同步、Webhooks 通知与播放统计**。

---

## 快速部署（Docker Compose）

镜像发布在 GitHub Container Registry（支持 `amd64` / `arm64`）：

```text
ghcr.io/neverafraid1/linlang:latest
```

### 1. 创建 `docker-compose.yml`

直接新建目录并保存以下 `docker-compose.yml`，只需修改顶部的数据库密码和媒体目录 `/path/to/your/media` 即可（如需 `.env` 分离配置，也可直接使用仓库根目录的 [`docker-compose.yml`](docker-compose.yml) 与 [`.env.example`](.env.example)）：

```yaml
# 公共配置定义在顶部，下方 app 与 db 会自动引用，无需重复填写
x-db-auth: &db-auth
  POSTGRES_USER: linlang
  POSTGRES_PASSWORD: change-me-please   # 请改成你自己的数据库密码（只需改这一处）
  POSTGRES_DB: linlang

x-common-env: &common-env
  TZ: Asia/Shanghai

services:
  app:
    container_name: linlang
    image: ghcr.io/neverafraid1/linlang:latest
    ports:
      - "8096:8096"
    environment:
      <<: [*common-env, *db-auth]
      POSTGRES_HOST: db
      # 启用下方可选 Redis 缓存时取消这一行注释
      # REDIS_URL: redis://redis:6379
    volumes:
      - /path/to/your/media:/media:ro   # 宿主机媒体目录（只读挂载）
      - linlang-data:/data
    # 开启硬件转码时取消下方注释，映射宿主机显卡设备后再到 Web 管理端开启
    # devices:
    #   - /dev/dri:/dev/dri
    # 单容器允许同时打开的最大文件句柄数（仅计算同时打开的“网络连接 + 正在读写的媒体/海报文件”，
    # 不按媒体库总文件数或总目录数计算；目录实时监听受宿主机 fs.inotify.max_user_watches 控制，与本项无关）。
    # 默认 65536 已远高于日常需求，一般无需调整；仅当宿主机限制较严导致启动报错时调低至 16384。
    ulimits:
      nofile:
        soft: 65536
        hard: 65536
    depends_on:
      db:
        condition: service_healthy
      # 启用下方 Redis 服务时取消这两行注释
      # redis:
      #   condition: service_started
    restart: unless-stopped

  db:
    container_name: linlang-db
    image: postgres:18-trixie
    environment:
      <<: [*common-env, *db-auth]
    volumes:
      - linlang-postgres18-data:/var/lib/postgresql
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U $$POSTGRES_USER -d $$POSTGRES_DB"]
      interval: 5s
      timeout: 5s
      retries: 10
      start_period: 10s
    restart: unless-stopped

  # 可选：共享 Redis 缓存（单机小库无需开启；大库或高并发时取消下方整段注释，并同步取消 app 中 REDIS_URL 与 depends_on 的注释）
  # redis:
  #   container_name: linlang-redis
  #   image: redis:8-alpine
  #   environment:
  #     <<: *common-env
  #   command: redis-server --save "" --appendonly no --maxmemory 512mb --maxmemory-policy allkeys-lru
  #   restart: unless-stopped

volumes:
  linlang-data:
  linlang-postgres18-data:
```

### 2. 启动服务

```bash
docker compose up -d
```

### 3. 访问 Web 管理端与连接客户端

1. **打开管理端**：在浏览器访问 `http://<你的服务器IP>:8096/`（会自动跳转到 `/web/`），按提示创建首个管理员账号。
   - 如通过 **Lucky / Nginx / Caddy** 等反向代理公网访问，直接打开 `https://<你的域名>/` 或 `https://<你的域名>/web/` 即可；建议在反代中开启 **WebSocket 透传**，以获得实时日志与后台导入/刮削进度推送。
2. **添加媒体库**：登录后进入 **「媒体库」** 添加目录（容器内路径对应 `/media/...`），或点击 **「从 Emby 导入」** 一键迁移现有 Emby 的媒体库与用户；如需在线刮削，可在 **「系统设置 → 元数据与字幕」** 中填写 TMDB / TVDB / Fanart API Key。
3. **连接客户端**：在手机、电视或电脑上的 Emby 客户端中填入服务器地址（局域网 `http://<IP>:8096` 或你的反代地址）并登录即可观影。

---

## 常见用法

- **302 外部直链解析（Webhook）**：
  1. 进入 Web 管理端 **「扩展 → 302 直链」**，开启开关并填写外部解析服务地址（`ResolverUrl`，支持自建 115 / 夸克 / 阿里云盘等直链解析器），按需填写认证令牌与自定义请求头。
  2. 配置生效范围：支持**仅外网（局域网保持本机直放）或全部网络**、是否接管下载、按媒体库或路径前缀过滤，以及**是否允许回退本机直出**（关闭后解析失败直接返回 `502`，避免低上传带宽 NAS 被打满）。
  3. 协议格式：Linlang 向 `ResolverUrl` 发送 `POST application/json`，包含 `event: "resolve_direct_link"`、`request_type`（`stream`/`download`/`test`）、`path`、`raw_path`、`item_id`、`library_id`、`user_id`、`username`、`client_ip`、`is_lan`、`user_agent`、`device_id`、`play_session_id`、`range`；外部服务返回 `200` JSON `{"url": "https://...", "ttl_seconds": 300, "headers": {}}` 即可完成 302 重定向（返回 `204` 或 `{"fallback": true}` 表示回退）。
  4. 内置按用户/片源/UA/IP 隔离的透明 LRU 缓存与并发 Range 合并（不返回 `ttl_seconds` 时默认 300 秒，管理端支持一键测试解析、查看解析记录与清空缓存），本地 302 命中时自动抑制 CloudDrive2 预取。
- **网盘挂载与 `.strm` 优化**：入库扫描默认不逐文件探测媒体信息（播放时按需获取），避免网盘风控；内置挂载掉盘保护与批量删除熔断机制；如需入库自动探测/刮削/片头检测/缩略图，可在 **「媒体增强」** 页面统一控制并发并按库开关。
- **性能与海报墙缓存**：支持在 **「系统设置」** 调整海报墙渲染并发与内存 LRU 缓存，大库/多端访问可启用 `docker-compose.yml` 中的可选 Redis 共享缓存。
- **开启硬件转码**：在 `docker-compose.yml` 中映射宿主机显卡设备（如 `/dev/dri`），然后在 Web 管理端 **「系统设置 → 转码 → 硬件加速」** 中选择自动检测或指定驱动保存即可生效。
- **扩展集成**：在管理端 **「扩展」** 菜单中可按需配置 CloudDrive2 预取、Trakt / DuckLog 观影双向同步、Emby 兼容 Webhooks 通知与播放统计。
- **更新版本**：
  ```bash
  docker compose pull && docker compose up -d
  ```
- **从 Emby 迁移 / 备份与恢复**：详见 [从 Emby 迁移](docs/emby-migration.md) 与 [备份与恢复](docs/backup-and-restore.md)。
- **参与开发与源码构建**：详见 [开发指南](docs/development.md)。

---

## 问题反馈

使用过程中遇到 Bug、客户端兼容性问题或有功能建议，欢迎直接提交 [GitHub Issue](https://github.com/neverafraid1/Linlang/issues/new/choose)。

---

## 开源协议

本项目基于 [Server Side Public License v1 (SSPL-1.0)](LICENSE) 开源：

- 允许个人与内部自由查看、编译、修改和自部署；
- 如修改本软件或将其作为服务对外提供，须遵守 SSPL-1.0 的相应开源义务。
