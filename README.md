# Linger

Linger 是一款轻量、高速、兼容 **Emby** 客户端的视频媒体服务器，适合在 NAS 或个人服务器上自建影视库。

它专注于媒体库管理与客户端协议兼容，不内置网页播放器，配合你习惯的 Emby 客户端（如 CapyPlayer、Infuse、Hills、VidHub、SenPlayer 等）即可获得流畅的观影体验。

## 特点

- **开箱兼容 Emby 客户端**：支持主流第三方 Emby 播放器的浏览、搜索、筛选排序、合集、播放列表、演职员、章节与跳过片头、外挂/内嵌字幕及播放进度同步。
- **轻量且快速**：面向十万级以上影视库深度优化，响应快、内存占用低，普通 NAS 即可轻松运行。
- **灵活的媒体库与元数据**：支持电影、剧集、本地视频和 `.strm` 文件；支持本地 NFO 优先读取、自动刮削（TMDB / TVDB / Fanart），也支持从现有 Emby 服务器一键迁移媒体库与用户。
- **直放与可选转码**：默认支持原画直放与 `.strm` 播放，按需可开启软/硬解转码（VAAPI / Intel QSV / NVENC）。
- **自带中文 Web 管理端**：浏览器访问 `/web/` 即可完成初始化、媒体库管理、用户权限、元数据编辑与备份恢复。

---

## 快速部署（Docker Compose）

镜像发布在 GitHub Container Registry（支持 `amd64` / `arm64`）：

```text
ghcr.io/neverafraid1/linger:latest
```

### 1. 准备配置

下载仓库根目录的 [`docker-compose.yml`](docker-compose.yml) 和 [`.env.example`](.env.example)，在同目录创建 `.env`：

```env
# 必填：数据库密码（请改成你自己的随机密码）
POSTGRES_PASSWORD=change-me-please

# 必填：你的宿主机媒体目录（以只读方式挂载到容器内 /media）
MEDIA_PATH=/path/to/your/media

# 可选：宿主机访问端口，默认 8096
HOST_PORT=8096

# 可选：时区
TZ=Asia/Shanghai
```

### 2. 启动服务

```bash
docker compose up -d
```

### 3. 初始化并连接客户端

1. 浏览器打开 `http://<你的服务器IP>:8096/web/`，按页面提示创建管理员账号。
2. 在管理端添加媒体库（容器内路径对应 `/media/...`），或使用 **从 Emby 导入** 功能直接迁移现有 Emby 的媒体库与用户。
3. 在手机、电视或电脑上的 Emby 客户端中填入服务器地址 `http://<你的服务器IP>:8096` 并登录即可观影。

---

## 常见用法

- **网盘挂载目录（非 `.strm`）**：在 `.env` 中设置 `SCAN_EXTRACT_MEDIA_INFO=false`，扫描入库时跳过逐文件探测，改为播放时按需读取，大幅减少网盘请求。
- **开启硬件转码**：在 `docker-compose.yml` 中映射宿主机显卡设备（如 `/dev/dri`），并将 `.env` 中的 `HARDWARE_ACCELERATION` 设为 `auto`。
- **更新版本**：
  ```bash
  docker compose pull && docker compose up -d
  ```
- **从 Emby 迁移 / 备份与恢复**：详见 [从 Emby 迁移](docs/emby-migration.md) 与 [备份与恢复](docs/backup-and-restore.md)。
- **参与开发与源码构建**：详见 [开发指南](docs/development.md)。

---

## 开源协议

本项目基于 [Server Side Public License v1 (SSPL-1.0)](LICENSE) 开源：

- 允许个人与内部自由查看、编译、修改和自部署；
- 如修改本软件或将其作为服务对外提供，须遵守 SSPL-1.0 的相应开源义务。
