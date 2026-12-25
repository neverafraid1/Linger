# Linlang

Linlang 是一款**完全免费**、轻量高速、兼容 **Emby** 客户端的视频媒体服务器，适合在 NAS 或个人服务器上自建影视库。

它专注于媒体库管理与客户端协议兼容，不内置网页视频播放器，配合你习惯的第三方 Emby 客户端（如 CapyPlayer、Infuse、VidHub、Yamby、Hills、SenPlayer、爆米花、Emby 官方客户端等）即可获得流畅的观影体验。

> **免费与隐私说明**：本项目所有功能与扩展均**完全免费**，无付费分级、无授权卡密、无媒体库或设备数量限制；**当前不包含任何遥测或数据上报**（除你主动配置的元数据源、字幕源与同步扩展外），后续可能会加入基础统计数据，届时会提前说明。

---

## 核心特性

- **开箱兼容主流 Emby 客户端**：完整支持浏览、全局搜索、筛选排序、多版本切换、合集、播放列表、演职员联动、章节与跳过片头片尾、内嵌/外挂字幕以及跨端播放进度同步。
- **轻量且快速**：面向十万级以上影视库优化，海报墙加载流畅、内存占用低，普通家用 NAS 即可轻松运行。
- **灵活的媒体库与元数据治理**：支持电影、剧集、本地视频和 `.strm` 文件；优先读取本地 NFO 与本地图片，支持 TMDB / TVDB / Fanart 在线刮削、自动追更补全、断点续刮、异常集中筛选与在线识别，以及网盘断连防误删保护。
- **直放、302 直链与硬件转码**：默认原画直放与 `.strm` 播放，支持接入外部 **302 直链解析服务**，按需开启软/硬解转码（Intel QSV / VAAPI / NVIDIA NVENC）。
- **开放可扩展**：自带中文 Web 管理端（`/web/`），提供 **媒体增强**、**CloudDrive2 实时变更推送（免开本地监控）**、**302 直链**（附零依赖单 Cookie 115 网关示例）、**Posterizarr 海报联动**、**Emby 格式 Webhooks**、**DuckLog / Trakt 双向同步**、**从 Emby 一键迁移** 以及 **完整备份与恢复**。

---

## 文档目录（Wiki）

按章节查阅全部功能与配置说明：

| 章节 | 内容概览 |
| --- | --- |
| **[1. 部署、反向代理与升级](docs/guide/deployment.md)** | Docker Compose 部署、环境变量、网盘挂载建议、反向代理（WebSocket 透传）、局域网发现与版本升级 |
| **[2. 媒体库、刮削与元数据管理](docs/guide/libraries-and-metadata.md)** | 电影/剧集/视频/`.strm` 库、命名与 ID 标记、多版本聚合、NFO 读写与锁定、在线刮削、异常治理与在线识别、合集与播放列表 |
| **[3. 播放、转码、字幕与片头片尾](docs/guide/playback-and-transcoding.md)** | 客户端兼容能力、原画直放与 `.strm`、硬件转码（QSV/VAAPI/NVENC）、字幕与 OpenSubtitles、媒体增强（媒体探测/片头片尾/预览图/并发限流） |
| **[4. 扩展功能大全](docs/guide/extensions.md)** | **302 直链**（含解析接口协议与极简 115 伴生网关）、**Posterizarr**、**CloudDrive2 变更推送与播放预取**、**Webhooks**、**DuckLog / Trakt 双向同步** |
| **[5. 用户权限、统计观测与系统运维](docs/guide/users-and-system.md)** | 控制台、播放统计、活跃会话、设备与在线日志、用户分级与媒体库权限、9 项内置计划任务、API 密钥与防误删保护 |
| **[6. 从 Emby 一键迁移](docs/emby-migration.md)** | 免重扫迁移媒体库、合集、用户账号、观影记录与收藏、播放列表及播放统计历史 |
| **[7. 完整备份与恢复](docs/backup-and-restore.md)** | 一键导出与上传恢复完整归档（数据库、配置与持久化图片），轻松完成灾备与跨机迁移 |

---

## 快速部署（Docker Compose）

镜像发布在 GitHub Container Registry（支持 `amd64` / `arm64`）：

```text
ghcr.io/neverafraid1/linlang:latest
```

### 1. 创建 `docker-compose.yml`

新建目录并保存下面的 `docker-compose.yml`，将顶部的数据库密码和 `/path/to/your/media` 替换为自己的配置（完整模板见 [`docker-compose.yml`](docker-compose.yml) 与 [`.env.example`](.env.example)）：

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
      - /path/to/your/media:/media:ro   # 宿主机媒体目录（只读挂载；网盘挂载建议改为 :ro,rslave）
      - linlang-data:/data
    # 开启硬件转码时取消下方注释，映射宿主机显卡设备后再到 Web 管理端开启
    # devices:
    #   - /dev/dri:/dev/dri
    # 通常无需调整。若启动时提示超出宿主机的文件数限制，可将两项都调低至 16384。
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

### 2. 启动与初始化

```bash
docker compose up -d
```

1. **打开管理端**：访问 `http://<服务器IP>:8096/`（自动跳转到 `/web/`），按引导创建首个管理员账号。
2. **导入或新建媒体库**：在 **「管理 → 媒体库」** 添加目录，或通过 **「系统 → Emby 迁移」** 一键迁移现有 Emby；如需在线刮削，在 **「系统 → 系统设置 → 元数据与字幕」** 填写 TMDB / TVDB / Fanart API Key。
3. **连接客户端**：在手机、电视或电脑上的 Emby 客户端中填入服务器地址并登录即可观影。

### 3. 日常更新

```bash
docker compose pull && docker compose up -d
```

> 更多反代配置、网盘挂载、硬件转码与环境变量说明，请参阅 [第 1 章：部署、反向代理与升级](docs/guide/deployment.md)。

---

## 功能总览

### 媒体库与元数据（[详见第 2 章](docs/guide/libraries-and-metadata.md)）
- **多类型媒体库**：电影、剧集、本地视频与 `.strm`，支持多路径与分库独立语言/分级/刮削器顺序。
- **自动识别与多版本聚合**：支持 `[tmdbid-...]` / `{tmdb-...}` / `imdb` / `tvdb` 路径标记、本地 NFO 与本地侧车图片优先、多分辨率版本自动归并、NFO 安全回写与字段锁定。
- **异常治理与自动恢复**：提供「未匹配 / 无结果 / 刮削失败 / 缺简介」筛选、在线手动「识别」、批量「重试失败项 / 重试无结果项」、服务重启自动续刮及连载剧集定时追更补全。
- **内容组织**：手动合集与 TMDB 自动合集、个人播放列表、全局搜索、自定义首页媒体库显示顺序。

### 播放、转码与增强（[详见第 3 章](docs/guide/playback-and-transcoding.md)）
- **原画直放与按需转码**：默认原画直放与 `.strm` 播放，按需开启软件转码或硬件加速（Intel QSV / VAAPI / NVIDIA NVENC），可设并发转码上限。
- **字幕与章节**：自动识别内封与多语言外挂字幕，支持 OpenSubtitles 在线搜索下载；支持章节跳转、剧集片头片尾探测与视频预览缩略图。
- **按库媒体增强与限流**：按库分别配置入库探测、自动刮削、片头片尾与预览图时机，并可独立调节探测/刮削/分析并发数与远程探测间隔，友好适配网盘媒体库。

### 扩展生态（[详见第 4 章](docs/guide/extensions.md)）
- **302 直链**：接入自建网盘解析服务（115 / 夸克 / 阿里云盘等），按内外网、媒体库、路径前缀与下载场景精细生效，支持缓存管理与关闭回退保护上行带宽；仓库另附开箱即用的 [极简单 Cookie 115 302 网关](examples/directlink-115-gateway/README.md)。
- **Posterizarr**：优先读取定制海报与背景图，未命中时按媒体库顺序自动兜底并异步派单制图（120 秒去重降噪），渲染完成后通过实时同步自动更新封面。
- **CloudDrive2**：通过 gRPC 实时接收网盘文件新增/移动/删除推送并精准增量入库，**无需为网盘媒体库开启本地实时监控**，避免遍历 FUSE 挂载目录与触发风控；另提供默认关闭的可选播放预取。
- **Webhooks**：支持 Emby Webhook 格式与自定义请求头，覆盖入库、播放、用户状态、计划任务与系统事件，可按用户/设备/媒体库过滤并查看投递记录。
- **DuckLog & Trakt**：按个人账号独立授权绑定，支持播放实时同步、手动云端拉取/推送与计划任务定时双向同步。

### 权限、观测与运维（[详见第 5 章](docs/guide/users-and-system.md)）
- **用户与权限**：多用户隔离、媒体库访问白名单、最高分级家长控制、标签过滤、设备白名单、下载/删除/转码权限控制。
- **统计与观测**：控制台总览、播放统计（趋势/排行/保留天数清理）、活跃播放会话、设备管理、操作活动审计、在线实时日志。
- **安全运维**：网盘断连防误删保护、9 项内置可调度的计划任务、独立 API 密钥管理、[从 Emby 一键迁移](docs/emby-migration.md) 以及 [完整备份与恢复](docs/backup-and-restore.md)。

---

## 问题反馈

使用过程中遇到 Bug、客户端兼容性问题或有功能建议，欢迎直接提交 [GitHub Issue](https://github.com/neverafraid1/Linlang/issues/new/choose)。

---

## 开源协议

本项目基于 [Server Side Public License v1 (SSPL-1.0)](LICENSE) 开源：

- 允许个人与内部自由查看、编译、修改和自部署；
- 如修改本软件或将其作为服务对外提供，须遵守 SSPL-1.0 的相应开源义务。
