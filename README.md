# Linlang

Linlang 是一款轻量、高速、兼容 **Emby** 客户端的视频媒体服务器，适合在 NAS 或个人服务器上自建影视库。

它专注于媒体库管理与客户端协议兼容，不内置网页播放器，配合你习惯的 Emby 客户端（如 CapyPlayer、Infuse、Hills、SenPlayer 等）即可获得流畅的观影体验。

## 特点

- **开箱兼容 Emby 客户端**：支持主流第三方 Emby 播放器的浏览、搜索、筛选排序、合集、播放列表、演职员、章节与跳过片头、外挂/内嵌字幕及播放进度同步。
- **轻量且快速**：面向十万级以上影视库优化，海报墙加载流畅、响应快、内存占用低，普通 NAS 即可轻松运行。
- **媒体库管理**支持电影、剧集、本地视频和 `.strm` 文件。可优先读取本地 NFO，使用 TMDB / TVDB / Fanart 自动刮削，或从 Emby 一键迁移媒体库与用户。网盘异常断连时会保护已有条目，防止误删。
- **直放、302 直链与可选转码**：默认支持原画直放与 `.strm` 播放，支持接入外部 **302 直链解析服务**，按需可开启软/硬解转码（VAAPI / Intel QSV / NVENC）。
- **中文管理端与扩展**。访问 `/web/` 即可管理媒体库和用户、编辑元数据、查看播放统计或备份恢复。可接入 **Posterizarr** 自动更新封面，使用 CloudDrive2 预热播放，通过 DuckLog / Trakt 双向同步观影记录，并用 Webhooks 接收通知。

---

## 快速部署（Docker Compose）

镜像发布在 GitHub Container Registry（支持 `amd64` / `arm64`）：

```text
ghcr.io/neverafraid1/linlang:latest
```

### 1. 创建 `docker-compose.yml`

新建目录，保存下面的 `docker-compose.yml`，将顶部的数据库密码和 `/path/to/your/media` 换成自己的密码和媒体目录。需要更多可选配置或想用 `.env` 单独管理设置，可使用完整的 [`docker-compose.yml`](docker-compose.yml) 和 [`.env.example`](.env.example)。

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

- **补全或纠正元数据**。打开「元数据」，按媒体库筛选「未匹配」「无结果」「刮削失败」或「缺简介」。点击「识别」，按片名和年份搜索并应用正确结果。点击条目可直接编辑简介、替换图片或锁定元数据。
- **重试刮削**。扫描时遇到网络故障会自动重试，服务重启后会继续未完成的刮削。没有匹配结果时，24 小时内自动扫描会跳过该项。修正片名或服务配置后，可立即手动刷新。要批量重试，可选好媒体库后点击「重试失败项」，或筛选「无结果」后点击「重试无结果项」。
- **开启硬件转码**。在 `docker-compose.yml` 中映射宿主机显卡设备（如 `/dev/dri`），然后在「系统设置 → 转码 → 硬件加速」中选择自动检测或指定驱动并保存。
- **迁移与备份**。详见 [从 Emby 迁移](docs/emby-migration.md) 与 [备份与恢复](docs/backup-and-restore.md)。
- **更新版本**。在部署目录运行 `docker compose pull && docker compose up -d`。

## 扩展使用说明

在 Web 管理端打开「扩展」，选择要配置的功能。

### 媒体增强

按媒体库开启入库时自动提取媒体信息、自动刮削元数据与图片。剧集库的片头片尾探测和各库的视频预览缩略图可选「关闭」「仅计划任务」或「计划任务及入库时」。

在「并发与限流」中分别调节媒体探测、元数据刮削和视频分析的并发数。网盘或 `.strm` 媒体库建议先保留默认的按需探测，遇到限流时降低并发或延长远程探测间隔。

### CloudDrive2

填写 Linlang 能访问的服务地址，输入 API Token 或账号和密码，点击「测试连接」并核对挂载点映射。开启「播放预取」，按需调节起播预热大小并保存。播放网盘视频时会预读文件头尾，剧集播放到 90% 时会预热下一集。

### 302 直链

1. 启用直链，填写外部解析服务地址，按需配置认证令牌和自定义请求头。可接入自建的 115、夸克、阿里云盘等解析服务。
2. 选择仅外网或全部网络，按媒体库或路径前缀限定范围，设置是否接管下载。关闭「允许回退到本机直出」后，解析失败会返回 `502`，避免占用服务器上行带宽。
3. 测试解析并查看最近记录。外部服务会收到包含文件路径、用户、客户端 IP 和 `User-Agent` 的 JSON `POST` 请求。返回 `{"url": "https://...", "ttl_seconds": 300}` 即可跳转，返回 `204` 表示回退。

### Posterizarr

1. 启用 Posterizarr，填写服务器地址和 API 密钥（API Key），点击「测试连接」。
2. 开启「自动请求生成」以便缺少主图时自动派单，开启「实时同步」并保存更改。
3. 编辑对应媒体库，在「图片 → 图像获取器」中为需要的媒体类型分别勾选 `Posterizarr`，拖动调整顺序并保存。想优先使用定制封面，可将它排在首位。剧集库通常只需在「剧集」和「季」中勾选；仅当 Posterizarr 开启了单集标题卡（TitleCards）时再勾选「单集」。

未命中时，Linlang 会按媒体库配置的顺序继续尝试其他图像获取器。Posterizarr 渲染完成后，实时同步会自动更新未锁定条目的封面。

### Webhooks

新增 Webhook，填写名称和接收通知的目标 URL，选择接收方支持的请求格式。支持 Emby Webhook 格式。勾选入库、播放开始或停止等订阅事件，可限定用户和媒体库。点击「发送测试」，确认收件后启用并保存，在「最近投递记录」查看结果。

### DuckLog / Trakt

使用自己的 Linlang 账号打开相应扩展，点击「连接 DuckLog」或「连接 Trakt」，再点击「打开授权页」。确认设备配对码并授权绑定，DuckLog 会自动填入配对码。

在「同步选项」中启用同步，选择已看记录、续播进度等项目并保存，即可自动双向同步观影记录。首次使用可点击「立即从云端拉取」导入记录，或点击「立即推送到云端」导出本地记录。可在「计划任务」中调整导入与导出周期。

---

## 问题反馈

使用过程中遇到 Bug、客户端兼容性问题或有功能建议，欢迎直接提交 [GitHub Issue](https://github.com/neverafraid1/Linlang/issues/new/choose)。

---

## 开源协议

本项目基于 [Server Side Public License v1 (SSPL-1.0)](LICENSE) 开源：

- 允许个人与内部自由查看、编译、修改和自部署；
- 如修改本软件或将其作为服务对外提供，须遵守 SSPL-1.0 的相应开源义务。
