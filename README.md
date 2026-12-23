<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.png">
    <source media="(prefers-color-scheme: light)" srcset="docs/assets/banner-light.png">
    <img src="docs/assets/banner-light.png" alt="RoomCrate Server —— 无账户、凭邀请码访问的临时文本与文件投递服务" width="880">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/narrandi/roomcrate-server/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/narrandi/roomcrate-server/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/narrandi/roomcrate-server/releases"><img alt="Latest release" src="https://img.shields.io/github/v/release/narrandi/roomcrate-server?sort=semver&style=flat&color=bc490e"></a>
  <a href="https://hub.docker.com/r/slevdocker/roomcrate-server"><img alt="Docker Hub" src="https://img.shields.io/badge/Docker%20Hub-slevdocker%2Froomcrate--server-2496ED?style=flat&logo=docker&logoColor=white"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-222226?style=flat"></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-1.98.1-222226?style=flat&logo=rust&logoColor=white">
</p>

<p align="center">
  RoomCrate 的后端服务：一个无账户、凭邀请码访问的局域网临时投递房。房间内共享文本与文件，创建者手动关闭或最长 24 小时到期；关闭、到期或服务重启即清空。<br>
  服务同时提供 <code>/api/v1</code> HTTP API 和可选的前端静态资源托管；前端项目见
  <a href="https://github.com/narrandi/roomcrate-web">roomcrate-web</a>，容器镜像发布在
  <a href="https://hub.docker.com/r/slevdocker/roomcrate-server">Docker Hub</a>，静态二进制见
  <a href="https://github.com/narrandi/roomcrate-server/releases">GitHub Releases</a>。
</p>

## 功能

- **邀请码房间** — 6 位 Crockford Base32 邀请码；服务端只保存邀请码和管理 token 的摘要。
- **文本与文件** — 文本与文件条目共用房间内顺序；文件流式上传，完整接收后才可见。
- **配额与限速** — 文件大小、房间 / 全服存储、条目数、并发上传，以及每 IP 创建与猜码频率限制。
- **房主管理** — 创建者可用管理 token 删除条目或关闭房间；重启即清空，不落数据库。
- **静态托管** — 可选同源前端静态资源托管、SPA 回退与精确来源 CORS 白名单。
- **管理 CLI** — 本机 Unix socket 管理命令：`status`、`rooms`、`close`、`cleanup`、`set-limit`。
- **可观测性** — JSON 结构化日志，不记录邀请码、token、文本、文件名或文件内容；提供 `/healthz` 健康检查。

## 技术栈

Rust（stable `1.98.1`，固定于 `rust-toolchain.toml`；edition 2024）、`tokio`、`axum`、`serde`、`clap`、`tracing`；单二进制 `roomcrate` 同时作为守护进程和管理 CLI。

## 架构

```mermaid
flowchart LR
  web["RoomCrate Web<br/>浏览器界面"] -->|"HTTP /api/v1<br/>X-Room-Code / X-Host-Token"| server["roomcrate-server<br/>Rust · Axum"]
  admin["roomcrate admin<br/>本机管理 CLI"] -->|"Unix socket"| server
  server --> data["data_dir<br/>房间与临时文件"]
  server -. "static_dir（可选）" .-> web
```

## 配套前端

[roomcrate-web](https://github.com/narrandi/roomcrate-web) 是配合本服务的浏览器端界面（React + TypeScript + Vite），由本服务通过 `static_dir` 同源托管时：

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/screenshots/room-dark.png">
    <img src="docs/assets/screenshots/room-light.png" alt="RoomCrate Web 房间界面" width="820">
  </picture>
</p>

## 快速开始

需要 Linux 环境（管理 socket 与权限检查使用 Unix 特性）和 Rust stable 工具链。

```bash
cargo build --release
./target/release/roomcrate --help
```

创建配置（示例占位路径按实际部署替换）：

```toml
listen = "127.0.0.1:8080"            # required; use a LAN address for LAN access
data_dir = "/path/to/roomcrate-data" # required
admin_socket = "/path/to/roomcrate-admin.sock" # required
# static_dir = "/path/to/roomcrate-web"       # optional; must contain index.html
cors_origins = []                    # optional; exact origins, no wildcards
trusted_proxies = []                 # optional; CIDRs of reverse proxies
log_level = "info"                   # trace/debug/info/warn/error

[limits]
max_rooms = 20
max_file_size_bytes = 268435456       # 256 MiB
max_room_storage_bytes = 1073741824   # 1 GiB
max_total_storage_bytes = 21474836480 # 20 GiB
max_entries_per_room = 500
max_text_bytes = 16384
max_label_chars = 32
max_filename_chars = 255
max_concurrent_uploads = 4
max_concurrent_uploads_per_room = 2
create_rooms_per_hour_per_ip = 3
guess_failures_per_minute_per_ip = 5
guess_cooldown_seconds = 60
```

启动与检查：

```bash
./target/release/roomcrate serve --config /path/to/config.toml
curl http://127.0.0.1:8080/healthz
./target/release/roomcrate admin --config /path/to/config.toml status
```

- 配置也可由环境变量 `ROOMCRATE_CONFIG` 提供路径；`--config` 优先。
- 未知配置键、未知限额键、零值或非法值会阻止启动。
- `listen`、`data_dir`、`admin_socket` 必须显式配置。
- `static_dir` 配置后必须存在且包含 `index.html`。
- 除数值限额和限速外，配置修改需要重启；当前版本重启会清空所有房间。
- `data_dir` 是专用目录：服务使用 `.roomcrate` 标记和单实例锁；目录非空且无标记时拒绝启动，启动时只清理 `rooms/` 与 `tmp/`。

## Docker

仓库提供多阶段构建的容器镜像，运行时只包含静态 musl 二进制与非 root 用户（UID/GID `10001`），配置通过只读挂载提供。

```bash
docker build -t roomcrate:local .
docker run --rm roomcrate:local --version
```

发布镜像位于 [Docker Hub](https://hub.docker.com/r/slevdocker/roomcrate-server)（`slevdocker/roomcrate-server`）；版本标签形如 `x.x.x`，生产环境建议固定版本标签，不要依赖 `latest`。

运行要求：

- 配置文件仍由宿主机提供并挂载到 `/etc/roomcrate/config.toml`；镜像默认通过 `ROOMCRATE_CONFIG` 指向该路径。
- `/var/lib/roomcrate` 与 `/run/roomcrate` 需要可写容器卷；服务以 UID `10001` 运行。使用命名卷时属主由镜像目录初始化；使用宿主机目录时需确保其属主为 `10001:10001`、权限为 `0700`。
- 默认使用 Bridge 网络：容器内配置的 `listen` 应设为 `0.0.0.0:8080`，再通过 `ports` 发布到宿主机。例如 `8080:8080` 发布到全部接口，`192.168.1.10:8080:8080` 则只绑定指定宿主机地址。Docker 发布端口会绕过 UFW，需要用端口绑定和网络边界控制访问。
- 需要 UFW 继续约束端口或直接使用宿主机 LAN 地址时，可以改用 host 网络并让 `listen` 使用宿主机地址；该模式依赖 Linux 宿主网络栈，可移植性较低。
- 容器停止使用 `SIGTERM`，建议设置足够的停止宽限期（例如 Compose 中的 `stop_grace_period: 20s`），以便服务排空请求并清理数据目录。

完整 Compose 示例见 [compose.yaml.example](compose.yaml.example)。容器内管理 CLI 示例：

```bash
docker exec roomcrate /usr/local/bin/roomcrate admin --json status
```

直接使用 `docker run` 的示例：

```bash
docker run -d --name roomcrate \
  -p 8080:8080 \
  --read-only --tmpfs /tmp \
  --cap-drop ALL --security-opt no-new-privileges:true \
  -v /etc/roomcrate/config.toml:/etc/roomcrate/config.toml:ro \
  -v roomcrate-data:/var/lib/roomcrate \
  -v roomcrate-run:/run/roomcrate \
  roomcrate:local
```

`/healthz` 检查、数据清理与重启语义与原生二进制一致。镜像构建和发布由 `.github/workflows/ci.yml` 与 `.github/workflows/release.yml` 处理：PR / 主分支只构建验证；只有上游仓库推送 `v*` 发布标签且 Release 构建成功后，才推送到 Docker Hub。

## 管理 CLI

管理命令通过本机 Unix socket 执行；完整用法、权限说明和容器内示例见 [管理 CLI 文档](docs/admin-cli.md)。

```bash
roomcrate admin --config <path> status
roomcrate admin --config <path> rooms
roomcrate admin --config <path> close <room-id>
roomcrate admin --config <path> cleanup
roomcrate admin --config <path> set-limit <key> <positive-integer>
roomcrate admin --config <path> --json status
```

- 通过本机 Unix domain socket 与本机按行分隔 JSON 协议通信；socket 权限 `0600`，只接受 root 或服务用户连接。
- `rooms` 只显示内部房间 ID、时间、条目数和用量，不显示邀请码、管理 token、文本或文件名。
- `set-limit` 可在线修改所有 `[limits]` 键，立即生效但只存在内存中，不写配置文件；降低限额不删除已有内容。
- 管理操作日志记录调用者 UID。

## 静态前端托管

`static_dir` 可选。配置后，服务按以下优先级处理请求：`/healthz` → `/api/*` → 静态文件 → SPA 回退。

也可以不配置 `static_dir`，由前置反向代理托管前端，并仅将 `/api/*` 与 `/healthz` 转发到本服务；此时 SPA 回退、缓存与安全响应头由代理配置。

- 非 API 的 GET / HEAD 命中文件直接返回；无扩展名且不存在的路径返回 `index.html`；带扩展名但不存在返回 404。
- 不提供目录列表；阻止目录穿越和符号链接逃逸。
- 静态文件使用 ETag / Last-Modified、`Cache-Control: no-cache`，更新无需重启。
- 静态资源不应用 CORS；前端同源请求相对路径 `/api/v1`。
- 未配置 `static_dir` 时仅提供 API 与 `/healthz`。

## HTTP API

基础路径 `/api/v1`；完整字段、错误码和行为以 [API 契约](docs/api-contract.md) 为准。

| 方法与路径 | 认证 | 用途 |
| --- | --- | --- |
| `POST /api/v1/rooms` | 无 | 创建房间，返回原始邀请码、管理 token 和时间 |
| `GET /api/v1/room/entries` | `X-Room-Code` | 读取房间完整快照 |
| `POST /api/v1/room/text` | `X-Room-Code` | 发送文本条目 |
| `POST /api/v1/room/files` | `X-Room-Code` | 上传一个文件（multipart） |
| `DELETE /api/v1/room/entries/{entry_id}` | `X-Host-Token` | 删除单条内容 |
| `POST /api/v1/room/close` | `X-Host-Token` | 关闭并销毁房间 |
| `GET /api/v1/files/{entry_id}` | `X-Room-Code` 或 `?code=` | 下载 / 预览文件 |
| `GET /healthz` | 无 | 健康检查 |

所有错误使用 `{"error":{"code":"...","message":"..."}}`。`401` 不使用：邀请码认证失败统一 `404 room_not_found`，管理 token 失败统一 `403 invalid_host_token`。文件 GET 的查询参数 `?code=` 仅对该路径生效，应用日志不记录查询串。

## 安全边界

> [!WARNING]
> 服务自身不终止 HTTPS：它适合在受控局域网 / WireGuard 内使用明文 HTTP，或部署在提供 HTTPS 与访问控制的反向代理之后。跨不可信网络部署时，入口层的 TLS 与准入控制应由反向代理 / VPN / SSO 等提供，不要直接在公网使用明文 HTTP。

- 邀请码长度（6 位）和按 IP 限速已按局域网场景定案；不可信网络部署应在入口层提供认证与限速，并配置 `trusted_proxies` 保留真实客户端 IP，不能只依赖邀请码作为公网防线。
- 文件只有 JPEG / PNG / GIF / WebP 按嗅探类型内联；其他文件以附件 + `application/octet-stream` 下载，并带 `X-Content-Type-Options: nosniff`。
- API 与文件响应 `Cache-Control: no-store`；所有响应带 `Referrer-Policy: no-referrer`。
- 默认不信任 `X-Forwarded-For`；只有来自配置的 `trusted_proxies` CIDR 的连接才会被采信。
- 具体主机、部署路径、服务 / 容器配置和运维凭据属于内部信息，不写入本仓库。

## 开发与测试

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-targets --locked
```

测试覆盖：

- 单元测试：凭证、限速、配置、校验、MIME / 文件名、存储与状态机；
- 集成测试：HTTP API 契约、错误映射、静态托管、CORS、管理 socket 与 CLI 进程生命周期；
- 进程级测试：SIGTERM 清理、重启清空、单实例锁、管理 CLI 与日志脱敏；
- 属性测试：文件名 / 展示标识清洗不变量；
- 并发测试：配额预约、并发上传名额、关房取消上传与限额在线调整。

CI 与发布：

- `.github/workflows/ci.yml` 在 push / PR 上执行格式、Clippy、测试、release 构建、依赖安全审计和容器镜像构建检查。
- `.github/workflows/release.yml` 在 `v*` 标签或手动触发时构建 `x86_64-unknown-linux-musl` 静态二进制、生成 SHA-256 并上传发布制品；仅在上游仓库的 `v*` 标签且 Release 构建成功后，才由 `image` job 构建 `linux/amd64` 镜像并推送到 Docker Hub（`slevdocker/roomcrate-server`）。镜像发布需要上游仓库 Secrets `DOCKERHUB_USERNAME` 与 `DOCKERHUB_TOKEN`，fork 不会发布镜像。
- 部署可使用原生二进制或容器镜像；通用容器示例见 [compose.yaml.example](compose.yaml.example)，具体主机的运维文件与密钥由内部运维流程维护，不放在本仓库中。

## 文档

- [后端设计](docs/backend-design.md)
- [API 契约](docs/api-contract.md)（v1.0 定稿）
- [管理 CLI](docs/admin-cli.md)
- [贡献指南](CONTRIBUTING.md)
- [安全策略](SECURITY.md)
- 浏览器端项目：[roomcrate-web](https://github.com/narrandi/roomcrate-web)

## 项目状态

核心服务、测试和 CI 已实现。重启清空房间、无长期存储以及服务自身不终止 HTTPS 是设计边界而非缺陷。

## 许可证

本项目采用 [MIT 许可证](LICENSE)。
