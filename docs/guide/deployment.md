# 部署、反向代理与升级

> 返回 [Linlang 文档首页](../../README.md) · 下一章：[媒体库、刮削与元数据管理](libraries-and-metadata.md)

---

## 1. Docker Compose 部署

Linlang 官方镜像发布在 GitHub Container Registry，同时支持 `amd64` 与 `arm64`：

```text
ghcr.io/neverafraid1/linlang:latest
```

### 基础部署

新建部署目录，保存以下 `docker-compose.yml` 并修改数据库密码与媒体路径（完整模板见仓库根目录 [`docker-compose.yml`](../../docker-compose.yml) 与 [`.env.example`](../../.env.example)）：

```yaml
x-db-auth: &db-auth
  POSTGRES_USER: linlang
  POSTGRES_PASSWORD: change-me-please   # 请改成你自己的数据库密码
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
      # 启用可选 Redis 缓存时取消下面一行注释
      # REDIS_URL: redis://redis:6379
    volumes:
      - /path/to/your/media:/media:ro
      - linlang-data:/data
    # 开启硬件转码时取消下方注释，映射宿主机显卡设备
    # devices:
    #   - /dev/dri:/dev/dri
    ulimits:
      nofile:
        soft: 65536
        hard: 65536
    depends_on:
      db:
        condition: service_healthy
      # 启用可选 Redis 时取消下面两行注释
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

  # 可选：大库或高并发场景可启用 Redis 缓存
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

启动服务：

```bash
docker compose up -d
```

### 常用环境变量

| 变量名 | 说明 | 默认值 |
| --- | --- | --- |
| `POSTGRES_USER` | PostgreSQL 用户名 | `linlang` |
| `POSTGRES_PASSWORD` | PostgreSQL 密码（必填） | — |
| `POSTGRES_DB` | PostgreSQL 数据库名 | `linlang` |
| `POSTGRES_HOST` | 数据库主机名 | `db` |
| `SERVER_PORT` | 容器内服务监听端口 | `8096` |
| `TZ` | 容器时区 | `Asia/Shanghai` |
| `DATABASE_MAX_CONNECTIONS` | 数据库连接池上限 | `20` |
| `REDIS_URL` | 可选 Redis 地址（如 `redis://redis:6379`） | 未启用 |

### 挂载目录与网盘挂载注意事项

- **`/data`（持久化数据卷）**：存放服务器配置、刮削图片与缓存文件，请务必持久化，更新版本时**不要**使用 `docker compose down -v`。
- **`linlang-postgres18-data`**：存放全部媒体库索引、元数据、用户与播放记录，同样需要持久保留。
- **媒体目录**：默认建议只读挂载（`:ro`）；如需在客户端删除媒体或允许 Linlang 往媒体目录回写 NFO 文件，再改为读写挂载。
- **CloudDrive2 / Rclone 等网盘挂载目录**：建议在卷挂载参数中添加 `:ro,rslave`（例如 `/path/to/CloudNAS:/CloudNAS:ro,rslave`），确保宿主机网盘重新挂载后容器内能立即感知，不必重启容器。
- **`ulimits.nofile`**：如果宿主机对容器文件描述符上限较低导致启动报错，可将 `soft` 和 `hard` 调整为 `16384`。

---

## 2. 首次启动与初始化

1. 浏览器打开 `http://<服务器IP>:8096/`（会自动跳转至 `/web/`）。
2. 按首次初始化向导创建首个**管理员账号**并设置密码。
3. 登录后可选择：
   - 在 **「管理 → 媒体库」** 中新建媒体库并扫描；
   - 或在 **「系统 → Emby 迁移」** 中从现有 Emby 服务器一键迁移媒体库、用户与观影记录（详见 [从 Emby 一键迁移](../emby-migration.md)）。
4. 在手机、平板、电视或电脑上的 Emby 客户端中填入 `http://<服务器IP>:8096`（或反代域名）并使用账号登录即可观影。

---

## 3. 反向代理与公网访问

使用 **Lucky / Nginx / Caddy** 等反向代理将 Linlang 暴露到域名时，建议注意以下配置：

- **开启 WebSocket 透传**：管理端的实时日志、扫描进度与迁移进度依赖 WebSocket 连接。
- **放宽请求体与超时限制**：避免上传高清封面、恢复备份包或长时间直放/转码连接被反代提前断开。
- **透传客户端真实 IP**：开启 `X-Forwarded-For` / `X-Real-IP`，便于播放会话、活动日志以及「302 直链」正确区分内网与外网访问。

Nginx 参考片段：

```nginx
location / {
    proxy_pass http://127.0.0.1:8096;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_buffering off;
    client_max_body_size 0;
}
```

---

## 4. 局域网自动发现

Linlang 默认监听 UDP `7359` 端口，支持 Emby 客户端在同一局域网内自动发现服务器：

- 如需使用局域网自动发现，可在 `docker-compose.yml` 中额外映射 `7359:7359/udp`（或使用 `host` 网络）。
- 可在 **「系统 → 系统设置 → 扫描与网络」** 中开关局域网自动发现，并填写希望客户端连接到的广播地址（例如 `http://192.168.1.10:8096`）。

---

## 5. 版本更新

在部署目录执行以下命令即可平滑升级并保留全部数据：

```bash
docker compose pull
docker compose up -d
```

升级前如需稳妥留底，可在 **「系统 → 系统设置 → 备份与恢复」** 下载一份完整备份归档（详见 [备份与恢复](../backup-and-restore.md)）。

---

> 返回 [Linlang 文档首页](../../README.md) · 下一章：[媒体库、刮削与元数据管理](libraries-and-metadata.md)
