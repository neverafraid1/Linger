# 极简单 Cookie 115 302 直链网关

给不想折腾复杂反代、只想用**一个 115 Cookie** 快速在 Linlang 上开启 302 直链播放的用户准备的极简伴生网关。

- **零第三方依赖**：纯 Python 3 标准库单文件（[gateway.py](gateway.py)），无需编译、无需安装依赖，代码透明可随时自查。
- **开箱即用**：配合 [docker-compose.yml](docker-compose.yml) 直接使用官方 `python:3.13-alpine` 镜像秒启，同时支持 `amd64` / `arm64`。
- **安全与防风控内置**：
  - 按 `(路径, 客户端 User-Agent)` 缓存 302 直链，并免费缓存同目录兄弟文件 `pickcode`（追剧切集零额外列表请求）；
  - 请求并发去重（Single-Flight）+ 最小请求间隔节流（默认 `300ms`）；
  - 遇到 115 返回 `401 / 403 / 405 / 429` 或异常拒绝时自动进入 30 分钟冷却熔断并返回 `204` 让 Linlang 平滑回退，绝不死循环刷接口；
  - 默认仅在 Docker 内网监听，不暴露公网端口；日志绝不输出 Cookie 或完整签名直链。

---

## 三步快速上手

### 第 1 步：准备 115 Cookie

在浏览器登录 115 网页版后，按 `F12` 打开开发者工具 → `Network`（网络）→ 任选一个发往 `115.com` 的请求，复制请求头里的 `Cookie`，确保包含 `UID`、`CID`、`SEID` 三个字段，例如：

```text
UID=123456_A1_1700000000; CID=xxxxxxxx; SEID=yyyyyyyy
```

### 第 2 步：启动网关容器

进入本目录，新建 `.env` 文件（**切勿提交到公开仓库**）：

```bash
cat > .env <<'EOF'
COOKIE_115="UID=...; CID=...; SEID=..."
# 改成 Linlang 容器内看到的 115 挂载路径前缀
PATH_PREFIX="/CloudNAS/CloudDrive/115"
EOF

docker compose up -d
```

> 如果你的 Linlang 不是用仓库默认的 `name: linlang` 启动的，先运行 `docker network ls` 确认 Linlang 所在的网络名，把 `docker-compose.yml` 底部的 `linlang_default` 改成对应网络名即可。

验证健康状态：

```bash
docker logs --tail 10 linlang-115-gateway
```

看到 `listening on 0.0.0.0:19803 ...` 即启动成功。

### 第 3 步：在 Linlang 管理端启用 302 直链

打开 Linlang Web 管理端 → **「扩展 → 302 直链」**：

1. 开启 **「启用 302 直链」**；
2. **Resolver URL** 填写：
   ```text
   http://linlang-115-gateway:19803/resolve
   ```
3. **网络范围** 建议选 **「仅外网」**（内网继续走 NAS 本地/FUSE 直放，外网走 115 CDN 302 不占家庭上行带宽）；
4. **路径前缀** 填写与上面一致的挂载前缀（例如 `/CloudNAS/CloudDrive/115`）；
5. **允许回退到本机直出** 按需勾选（建议开启，避免 Cookie 过期时完全无法播放）；
6. 保存后，在下方 **「测试解析」** 里粘贴一条实际媒体文件路径，看到返回 `cdn...115cdn.net` 即配置完成！

---

## 环境变量一览

| 变量名 | 必填 | 默认值 | 说明 |
|---|---:|---|---|
| `COOKIE_115` | 是* | — | 115 Cookie（至少含 `UID`、`CID`、`SEID`） |
| `COOKIE_115_FILE` | 是* | — | 从只读挂载文件读取 Cookie（与 `COOKIE_115` 二选一） |
| `PATH_PREFIX` | 否 | `/CloudNAS/CloudDrive/115` | Linlang 容器内看到的 115 挂载前缀，支持英文逗号分隔多个前缀 |
| `REMOTE_PREFIX` | 否 | 空（115 根目录） | 若挂载的是 115 子目录（例如只挂了 `/影视库`），在此填 `/影视库` |
| `AUTH_TOKEN` | 否 | 空（不校验） | 如需鉴权，设置后在 Linlang 302 页面「鉴权令牌」填相同值 |
| `LISTEN_ADDR` | 否 | `0.0.0.0:19803` | 容器内监听地址 |
| `LINK_CACHE_TTL_SEC` | 否 | `900` | 直链缓存秒数上限（30～1800），自动不超过链接自身过期时间减 60 秒 |
| `FILE_CACHE_TTL_SEC` | 否 | `21600` | 路径 → `pickcode` 缓存秒数（默认 6 小时） |
| `MIN_REQUEST_INTERVAL_MS` | 否 | `300` | 发往 115 接口的最小间隔毫秒数 |
| `COOLDOWN_MINUTES` | 否 | `30` | 遇 401/403/405/429 或异常拒访后的熔断冷却分钟数 |

## 不使用 Docker 直接运行

```bash
COOKIE_115="UID=...; CID=...; SEID=..." \
PATH_PREFIX="/CloudNAS/CloudDrive/115" \
python3 gateway.py
```

## 注意事项

- 本示例采用**单 Cookie 直出**设计，适合个人或家庭小范围使用，不含多账号转存分流，请勿用于高并发多人共享以免触发 115 风控。
- 115 直链与播放器 `User-Agent` 强绑定，Linlang 会自动透传客户端原 `User-Agent`，本网关已按 `(路径, UA)` 隔离缓存。
- Cookie 失效或触发风控冷却时，网关会返回 `204 No Content`，在 Linlang 勾选「允许回退到本机直出」时会自动回退播放，不会卡死。
