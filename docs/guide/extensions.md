# 扩展功能大全

> 上一章：[播放、转码、字幕与片头片尾](playback-and-transcoding.md) · 返回 [Linlang 文档首页](../../README.md) · 下一章：[用户权限、统计观测与系统运维](users-and-system.md)

所有扩展均位于 Web 管理端左侧导航栏的 **「扩展」** 分组下，全部按需启用，互不干扰。

- [1. 302 直链](#1-302-直链)
- [2. Posterizarr（自动定制海报与背景图）](#2-posterizarr自动定制海报与背景图)
- [3. CloudDrive2（网盘变更推送与播放预取）](#3-clouddrive2网盘变更推送与播放预取)
- [4. Webhooks（事件通知与外部联动）](#4-webhooks事件通知与外部联动)
- [5. DuckLog 与 Trakt（观影记录双向同步）](#5-ducklog-与-trakt观影记录双向同步)

---

## 1. 302 直链

入口：**「扩展 → 302 直链」**

适合挂载了 115、夸克、阿里云盘等网盘并自建了直链解析服务（如自定义脚本、网盘适配服务）的用户：客户端播放时，Linlang 向外部解析服务请求真实下载地址，直接返回 `302` 重定向，让客户端直连网盘 CDN，不占用 NAS 上行带宽。

> **新手开箱即用**：如果你使用 **115 网盘** 且不想折腾复杂反代，仓库已提供零依赖的极简单 Cookie 伴生网关示例（只需填一个 `COOKIE_115` 即可启动），详见 [examples/directlink-115-gateway/README.md](../../examples/directlink-115-gateway/README.md)。

### 配置步骤

1. 打开 **「启用 302 直链」**，填写外部解析服务的 **Resolver URL**（例如 `http://host.docker.internal:9000/resolve`）。
2. 按需填写 **鉴权令牌**（通过 `Authorization: Bearer <token>` 发送）及 **自定义请求头**。
3. 设置生效范围：
   - **网络范围**：选择「仅外网」或「全部网络」；
   - **适用媒体库 / 路径前缀**：留空表示全部生效，也可精确限定只对网盘目录生效；
   - **接管下载请求**：开启后客户端发起的下载请求同样走 302 解析。
4. **回退与缓存策略**：
   - **允许回退到本机直出**：开启时，解析超时/失败或返回 `204` 会自动回退为 Linlang 本机直放；**关闭后**，解析失败将直接返回 `502`，避免公网流量意外打满家中上传带宽。
   - **直链缓存**：自动缓存解析结果以加快起播和拖动进度条（默认 TTL 300 秒，可调上限或设为 `0` 关闭缓存），页面提供 **清空缓存** 按钮。
5. 使用页面自带的 **测试解析** 工具输入条目路径验证，并在 **最近解析记录** 查看每次命中、回退或异常状态。

### 外部解析服务协议说明

Linlang 会向 Resolver URL 发送 `Content-Type: application/json` 的 `POST` 请求：

```json
{
  "event": "resolve_direct_link",
  "request_type": "stream",
  "item_id": "12345",
  "library_id": "10",
  "user_id": "46b09750-ae43-49b5-b945-61eedb98f10c",
  "username": "alice",
  "path": "/CloudNAS/115/电影/盗梦空间 (2010)/Inception.mkv",
  "raw_path": "/CloudNAS/115/电影/盗梦空间 (2010)/Inception.mkv",
  "size": 15234567890,
  "container": "mkv",
  "etag": "abc123",
  "client_ip": "203.0.113.8",
  "is_lan": false,
  "user_agent": "Infuse-Direct/8.0",
  "device_id": "device-1",
  "play_session_id": "session-1",
  "range": "bytes=0-"
}
```

解析服务响应约定：

- **返回 302 跳转地址**（HTTP `200` + JSON）：
  ```json
  {
    "url": "https://cdn.example.com/signed-video-url",
    "ttl_seconds": 300
  }
  ```
  `ttl_seconds` 可省略（省略时采用 Linlang 配置的默认缓存时长）。
- **要求回退到本机直放**：返回 HTTP `204 No Content`，或返回 `{"fallback": true}`。

---

## 2. Posterizarr（自动定制海报与背景图）

入口：**「扩展 → Posterizarr」**

Posterizarr 本身自带定时任务，会按计划扫描媒体库补齐封面；Linlang 的双向联动在此基础上让体验**更快、更无感**：新片入库或刷新图片时，优先秒取 Posterizarr 已有定制封面；未命中时立即按你的媒体库顺序先用其他图片源兜底（不卡刮削、不空海报），同时后台事件驱动异步通知 Posterizarr 制作，制作完成后自动回写并通知客户端刷新，无需干等下一次定时扫库。

### 配置步骤

1. **在 Posterizarr 侧**：
   - 在 Posterizarr 设置中启用 Emby 联动，填写 Linlang 地址（例如 `http://<Linlang主机>:8096/emby`）以及在 Linlang **「系统 → API 密钥」** 中新建的专用密钥。
   - 在 Posterizarr 生成一个 API Key 供 Linlang 调用。
   - *提示*：如果 Posterizarr 运行在 Docker 中，请将其 `AssetPath` / `ManualAssetPath` / `BackupPath` 保持为默认的 `/assets` / `/manualassets` / `/assetsbackup`（与容器挂载一致）。Posterizarr 容器后端的 `/api/provider/v1/asset/...` 与 `/poster_assets/` 只读取 `/assets`，若改成 `/config/emby-assets` 等自定义路径会导致 Linlang 在线取图与 WebSocket 实时同步报错 `Asset response is not an image`。
2. **在 Linlang 侧**：
   - 打开 **「扩展 → Posterizarr」**，开启扩展，填写 Posterizarr 地址和 API Key，点击 **「测试连接」**。
   - 按需开启 **「自动请求生成」**（未命中时异步通知 Posterizarr 制图；默认仅按电影/剧集/季派发并在 **120 秒** 内自动合并去重，防止批量入库刷爆队列）和 **「实时同步」**（长连接监听 Posterizarr 出图事件自动入库），保存设置。
3. **在媒体库中按需开启**：
   - 进入 **「管理 → 媒体库」** 编辑目标库，在 **「图片 → 图像获取器」** 中勾选 `Posterizarr` 并拖动调整顺序（优先使用定制封面可排在第一位）。
   - **剧集库建议**：通常只需在「剧集」和「季」中勾选 `Posterizarr`；仅当你在 Posterizarr 中开启了单集标题卡（`TitleCards`）时，再勾选「单集」。

> **排查要点**：
> - 未命中时，Linlang 会严格按照该媒体库配置的图像获取器顺序继续兜底；已锁定元数据的条目不会被自动覆盖。
> - 媒体目录中已自带本地 `poster.jpg` 的老片初次刮削时会保留本地图，如需改用 Posterizarr 封面，对条目执行 **「刷新元数据 → 替换现有图像」** 即可。
> - 若同时使用其他整理/追更工具，建议关闭其向 Posterizarr 发送单集 `Import` 触发，避免单集积压阻塞新片制图；手动清理 Posterizarr `/config/watcher/` 后需重启 Posterizarr 容器以刷新队列。

---

## 3. CloudDrive2（网盘变更推送与播放预取）

入口：**「扩展 → CloudDrive2」**

适用于通过 CloudDrive2 挂载网盘（如 115、夸克、阿里云盘等）到宿主机的用户。**核心价值在于替代媒体库本地「实时监控」**：

- **免开媒体库实时监控，精准增量入库**：Linlang 通过 CloudDrive2 的 gRPC 文件变更推送流直接感知网盘目录的新增、移动、重命名与删除事件，仅对发生变动的那几个具体文件/目录执行毫秒级增量扫描——**媒体库里无需开启「启用实时监控」**，也不需要频繁全库扫盘或折腾 `.strm` 中转，彻底避免对 FUSE 网盘做高开销目录遍历和触发网盘风控。
- **可选播放预取（默认关闭）**：仅针对本机直放 FUSE 文件的场景，可按需开启起播头尾预热与剧集下一集预取（如果已开启 302 直链，外网直连网盘 CDN 不经过本机，无需开启预取）。

### 配置步骤

1. 打开 **「扩展 → CloudDrive2」**，填写 Linlang 容器可访问的 CloudDrive2 gRPC/服务地址（例如 `http://host.docker.internal:19798`）。
2. 选择 **API Token** 或 **账号密码** 认证，点击 **「测试连接」**。
3. 开启 **「实时同步媒体库」**，如容器内外路径不一致则在 **「路径前缀覆盖」** 中填写映射（每行一条 `CD2路径=>服务器路径`，例如 `/CloudNAS=>/media`），保存后即可关闭对应网盘媒体库设置里的本地「实时监控」。
4. **「播放预取」** 默认关闭；如内网走本机直放且有起播缓冲需求，再按需开启并调节预热大小。

---

## 4. Webhooks（事件通知与外部联动）

入口：**「扩展 → Webhooks」**

支持向任意外部服务（如 MoviePilot、通知机器人、自建脚本）推送实时事件，原生兼容 **Emby Webhook** 数据格式。

### 配置与使用

1. 点击新增 Webhook，填写名称、目标 URL，按需添加自定义请求头，并选择是否使用表单（Multipart）或纯 JSON 发送。
2. 按分类勾选需要订阅的事件：
   - **媒体库**：新增媒体入库、媒体已删除；
   - **播放**：开始播放、暂停播放、恢复播放、停止播放；
   - **用户状态**：标记已看、标记未看、收藏状态变更；
   - **用户账号**：登录成功、登录失败、创建/删除用户、修改密码、权限策略变更；
   - **计划任务**：任务完成、失败、取消；
   - **系统**：服务器启动、测试事件、管理员通知。
3. 可按需限定触发该 Webhook 的 **用户**、**设备** 或 **媒体库**（留空表示全部）。
4. 点击 **「发送测试」** 验证收件正常后保存，在页面下方 **「最近投递记录」** 中查看每次推送结果与耗时。

---

## 5. DuckLog 与 Trakt（观影记录双向同步）

入口：**「扩展 → DuckLog」**、**「扩展 → Trakt」**

该扩展按**当前登录账号独立绑定**（普通用户也可在自己的账号下绑定，无需管理员权限），支持观影进度与已看记录自动双向同步。

### 配置步骤

1. 使用你自己的 Linlang 账号登录管理端，进入 **「扩展 → DuckLog」** 或 **「扩展 → Trakt」**。
2. 点击 **「连接 DuckLog」** 或 **「连接 Trakt」** 获取设备配对码，点击 **「打开授权页」** 完成确认授权（DuckLog 会自动填入配对码）。
3. 在 **「同步选项」** 中开启同步，勾选需要同步的内容（已看记录、续播进度等）并保存：
   - 后续在任意 Emby 客户端观影时会自动实时上报播放状态与已看记录；
   - 首次绑定后可点击 **「立即从云端拉取」** 导入历史记录，或点击 **「立即推送到云端」** 导出本地记录；
   - 定时同步周期可在 **「系统 → 计划任务」** 中分别配置对应导入/导出任务的执行计划。

---

> 上一章：[播放、转码、字幕与片头片尾](playback-and-transcoding.md) · 返回 [Linlang 文档首页](../../README.md) · 下一章：[用户权限、统计观测与系统运维](users-and-system.md)
