# API 契约

> 配套：[README](../README.md) · [后端设计](backend-design.md) · 前端设计见 [roomcrate-web](https://github.com/narrandi/roomcrate-web)
>
> 状态：**定稿 v1.0（2026-12-18）**。本文定义 HTTP API 的公开行为；实现与测试以本文和后端设计为准。

## 1. 约定

- 基础路径 `/api/v1`；JSON 使用 UTF-8，时间使用 RFC 3339 UTC、无小数秒（如 `2026-12-18T03:05:00Z`）。
- 不使用 Cookie/Session；无账户；房间的唯一外部标识是邀请码，没有单独的公开 room id。
- 认证请求头：
  - `X-Room-Code`：邀请码；用于读取快照、发文本、上传、下载文件。
  - `X-Host-Token`：删除条目和关闭房间时必需。发文本和上传文件时可选，服务端仅在凭证属于本房间时将条目标记为房主发送。缺失、无效或跨房间的凭证按普通成员处理。
  - `X-Room-Avatar` 为可选头像编号，0 至 5 依次代表猫、熊猫、狐狸、企鹅、鲸、仙人掌。未知或未设置时返回 null。
- 文件 GET 额外接受查询参数 `?code=`（仅此路径）；其他端点上的 `code` 查询参数不参与认证。文件 GET 的请求头与查询参数同时存在且值不一致时返回 400。
- `?code=` 不得被写入日志；服务端不记录查询串。
- 请求中的 JSON/multipart 未知字段忽略，以便向前兼容；已知字段缺失、类型错误或重复出现（多个 `file`、多个 `sender_label` 等）返回 400。
- 客户端应忽略响应中的未知字段。错误消息 `message` 仅作展示兜底，客户端必须依据 `code` 判断错误类型。
- 服务端支持 CORS 预检，默认关闭；详见第 4 节。不使用 Cookie 凭据。
- 所有内容与限额规则由服务端权威执行；客户端提交的长度、类型、大小都可能被拒绝。

### 1.1 请求体限制

- 文本 JSON 请求解析上限为 128 KiB（包含 JSON 转义开销）。
- multipart 请求总字节上限为“单文件大小上限 + 64 KiB”（包含 part 头部与分隔符），字段总数上限 16，`sender_label` 字段上限 4 KiB；未知字段同样计入总字节数。
- 文本与文件条目的具体上限由服务端配置决定，默认值见后端设计。

## 2. 数据形状

创建响应与快照的 room 对象均包含 `sender_profiles: true`。文字和文件条目新增 `avatar`（编号或 null）及 `is_host`（布尔值），记录发送时的头像及房主身份，刷新时保持不变。

文本条目：

```json
{
  "id": "e_...",
  "seq": 1,
  "kind": "text",
  "created_at": "2026-12-18T03:05:00Z",
  "sender_label": "可选展示标识",
  "source_ip": "192.168.1.108",
  "text": "分享的内容"
}
```

文件条目：

```json
{
  "id": "e_...",
  "seq": 2,
  "kind": "file",
  "created_at": "2026-12-18T03:06:00Z",
  "sender_label": null,
  "source_ip": "192.168.1.108",
  "file": {
    "name": "report.pdf",
    "size": 123456,
    "mime": "application/pdf",
    "previewable": false,
    "url": "/api/v1/files/e_..."
  }
}
```

字段：

- `id`：服务端随机生成的条目标识，以 `e_` 为前缀；不可推断、不可由客户端提交。
- `seq`：房间内服务端分配的顺序号，从 1 递增；删除后允许空缺，不重排。
- `kind`：`text` 或 `file`。
- `created_at`：条目产生时间（上传完成并提交时）。
- `sender_label`：`null` 或字符串；服务端去除首尾空白，空则视为 `null`，最多 32 个 Unicode 字符，不接受控制字符（含换行/回车）或 Unicode 行/段分隔符（U+2028、U+2029）。
- `source_ip`：服务端从连接对端记录的地址（可按可信代理配置解析）；不接受客户端提交。
- 文本条目包含 `text`；`trim` 后为空拒绝；超过 16 KiB（UTF-8 字节）拒绝；服务端保留原始内容，不做 Unicode 归一化或换行转换。
- 文件条目包含 `file`：
  - `name`：原始文件名的 basename，去掉路径分隔符和 ASCII 控制字符，保留 Unicode；清洗后为空时使用 `file`；超过 255 个字符拒绝；
  - `size`：字节数；
  - `mime`：服务端按魔数嗅探出的类型，未知为 `application/octet-stream`；
  - `previewable`：仅当嗅探结果为 JPEG/PNG/GIF/WebP 时为 `true`；
  - `url`：相对路径 `/api/v1/files/{entry_id}`，不包含邀请码。
- 0 字节文件允许上传，`previewable` 为 `false`，`mime` 为 `application/octet-stream`。
- `entries` 按 `seq` 升序返回；每次手动刷新获取完整快照，不提供增量、分页或实时通道。

## 3. 端点

### 3.1 创建房间

`POST /api/v1/rooms`，无认证；不需要请求体，请求体被忽略。

成功 `201`：

```json
{
  "invite_code": "K7Q2M9",
  "host_token": "随机字符串",
  "created_at": "2026-12-18T03:00:00Z",
  "expires_at": "2026-12-19T03:00:00Z"
}
```

- 邀请码为 6 位 Crockford Base32，生成和展示大写；输入不区分大小写，去除首尾空白，按 O→0、I/L→1 归一化。
- 原始邀请码和管理 token 只在此响应中返回，客户端自行保存；服务端只保存摘要。
- 受每 IP 创建频率和最大活跃房间数限制。达到房间上限返回 `503 server_busy`；创建频率超限返回 `429 rate_limited`。创建频率按成功创建计数，因房间上限或存储错误失败的创建不消耗配额。

### 3.2 读取房间快照

`GET /api/v1/room/entries`，认证 `X-Room-Code`。

成功 `200`：

```json
{
  "room": {
    "created_at": "2026-12-18T03:00:00Z",
    "expires_at": "2026-12-19T03:00:00Z"
  },
  "entries": []
}
```

房间不存在、已关闭、已过期或重启后丢失时统一返回 `404 room_not_found`。

### 3.3 发送文本

`POST /api/v1/room/text`，认证 `X-Room-Code`，`Content-Type: application/json`。

```json
{
  "text": "分享的内容",
  "sender_label": "可选展示标识"
}
```

- `text` 必填；`sender_label` 可省略或为 `null`。
- 成功 `201`：`{ "entry": { 文本条目 } }`。
- 文本内容、展示标识或房间容量不合法/超限时拒绝且不产生条目；具体状态码见第 6 节。
- 缺少或不支持 `Content-Type` 返回 `415 unsupported_media_type`。

### 3.4 上传文件

`POST /api/v1/room/files`，认证 `X-Room-Code`，`Content-Type: multipart/form-data`。

- `file`：一个文件；每个请求只允许一个，必须带非空 `filename` 属性；字段顺序任意。
- `sender_label`：可选文本字段，最多一个。
- 其他未知字段忽略，但计入请求体总大小限制。

成功 `201`：`{ "entry": { 文件条目 } }`。

- 上传完整接收后才产生条目；失败或超限不留下可见内容或残余文件。
- 文件大小超过单文件上限返回 `413 content_too_large`；房间/全服配额不足、房间条目数满或磁盘满返回 `507 storage_exceeded`；并发上传已满返回 `503 server_busy`。
- 上传过程中配额按已接收字节实时占用；客户端断开或房间关闭会清理临时文件。
- 上传有 60 秒分块空闲超时与 30 分钟总时长上限；超时返回 `400 invalid_request`，并清理临时文件和预约名额。
- 缺少 `Content-Type`、不是 `multipart/form-data` 或缺少 boundary 返回 `415 unsupported_media_type`；缺少 `file`、重复 `file`、缺少/空 `filename` 或畸形 multipart 返回 `400 invalid_request`。

### 3.5 删除条目

`DELETE /api/v1/room/entries/{entry_id}`，认证 `X-Host-Token`。

- 成功 `204`；条目及其文件立即删除，顺序号不重排。
- 仅创建者可用；普通邀请码持有者无权删除。
- 条目不存在或已删除返回 `404 entry_not_found`。

### 3.6 关闭房间

`POST /api/v1/room/close`，认证 `X-Host-Token`。

- 成功 `204`；房间、条目、文件立即删除，邀请码与管理 token 失效。
- 不需要请求体，请求体被忽略。
- 房间关闭后再次使用原管理 token 返回 `403 invalid_host_token`；原邀请码返回 `404 room_not_found`。

### 3.7 下载/预览文件

`GET /api/v1/files/{entry_id}`，认证：`X-Room-Code` 或查询参数 `?code=`。

- 请求头与查询参数同时存在且不一致时返回 `400 invalid_request`；其他端点上的 `code` 查询参数不生效。
- 文件必须属于邀请码对应的房间；否则返回 `404 room_not_found` 或 `404 entry_not_found`。
- 响应：
  - 可预览位图：`Content-Type` 为嗅探出的图片类型，`Content-Disposition: inline`；
  - 其他文件：`Content-Type: application/octet-stream`，`Content-Disposition: attachment`；
  - 均带 `Content-Length`、`X-Content-Type-Options: nosniff` 和 `Cache-Control: no-store`；`Content-Disposition` 对非 ASCII 文件名使用 RFC 5987 编码。
- 不实现 `Range`/断点续传；返回完整内容。
- 已开始的下载在条目删除或房间关闭后允许完成；之后的新下载返回对应 404。

### 3.8 健康检查

`GET /healthz`，无认证，不在 `/api/v1` 下。

成功 `200`：`{"status":"ok"}`。不读取房间状态，不参与 CORS。

## 4. CORS

- 默认关闭（白名单为空）；仅对 `/api/v1` 生效。
- 配置项为完整 origin（`scheme://host[:port]`），精确匹配；不接受 `*`、通配符、路径或查询串。
- 允许方法：`GET`、`POST`、`DELETE`、`OPTIONS`。
- 允许请求头：`X-Room-Code`、`X-Host-Token`、`X-Room-Avatar`、`Content-Type`。
- 暴露响应头：`Content-Disposition`、`Retry-After`。
- 不发送 `Access-Control-Allow-Credentials`；预检缓存 600 秒。
- 预检请求（`OPTIONS`）不要求认证；允许的来源返回 204 及相应 CORS 头，不允许的来源返回 204 但不带允许头。非预检请求只有来源在白名单中时才附加 CORS 响应头。

## 5. 缓存与安全响应头

- 所有 `/api/v1` 响应与文件 GET 响应：`Cache-Control: no-store`。
- 所有响应：`X-Content-Type-Options: nosniff`、`Referrer-Policy: no-referrer`。
- 静态文件响应：`Cache-Control: no-cache`，使用 ETag/Last-Modified 支持条件请求；受安全响应头约束。
- 错误响应与 429/503 的 `Retry-After` 同样遵循上述头规则。

## 6. 错误响应

成功响应可能返回 200/201/204；所有非 2xx API 错误使用统一结构：

```json
{
  "error": {
    "code": "room_not_found",
    "message": "房间不存在或已关闭"
  }
}
```

错误码表：

| HTTP | code | 含义 |
|---|---|---|
| 400 | `invalid_request` | JSON/multipart 格式错误、已知字段缺失/类型错误/重复、字段校验失败、文件名超长、文件 GET 凭证冲突 |
| 403 | `invalid_host_token` | 管理 token 缺失或无效（含房间已关闭/到期后的旧 token） |
| 404 | `room_not_found` | 邀请码缺失、格式不符、未知、关闭、过期或重启后丢失 |
| 404 | `entry_not_found` | 条目不存在或已删除 |
| 404 | `not_found` | 未知 `/api/` 路径 |
| 405 | `method_not_allowed` | 请求方法不被支持，响应带 `Allow` |
| 413 | `content_too_large` | 文本、文件或请求体超过限制 |
| 415 | `unsupported_media_type` | 需要的 Content-Type 缺失或不符 |
| 429 | `rate_limited` | 创建房间或猜码频率限制，带 `Retry-After` |
| 500 | `internal_error` | 服务端错误 |
| 503 | `server_busy` | 活跃房间数已满或并发上传已满，带 `Retry-After` |
| 507 | `storage_exceeded` | 房间/全服存储不足、单房间条目数已满或磁盘空间不足 |

错误语义约定：

- 认证先于请求体处理；邀请码认证失败统一返回 `404 room_not_found`，不区分缺少、格式错误、关闭、过期；管理 token 认证失败统一返回 `403 invalid_host_token`。
- 没有 `401`。
- HEAD 不属于 API 支持的方法；对 GET 路由的 HEAD 请求返回 `405 method_not_allowed`，并带 `Allow: GET`。
- 猜码冷却在查码前生效：冷却期内该 IP 使用任何格式正确邀请码的请求（即使邀请码有效）都返回 `429 rate_limited`。
- 单条大小超限优先于存储配额判断；协商或同步限制由服务端决定并以相应错误码返回。
- 未要求的请求体被忽略；未知字段被忽略；已知字段重复或非法类型被拒绝。
- 未知请求方法返回 405 并带 `Allow`；未知 API 路径返回 404 `not_found`。
- `Retry-After` 单位为秒；429 给出窗口/冷却剩余时间，503 给出估算等待时间。
- 请求体读取错误、客户端断开不保证收到响应；服务端仍需清理临时文件与预约额度。

## 7. 限额与配置

房间 TTL 固定为创建后 24 小时，不续期，不提供配置。其他限额由服务器配置决定并在管理 CLI 中可查看/在线修改；默认值：

| 限额 | 默认值 |
|---|---|
| 最大活跃房间数 | 20 |
| 单文件大小 | 256 MiB |
| 单房间存储 | 1 GiB |
| 全服存储 | 20 GiB |
| 每房间条目数 | 500（文本与文件合计） |
| 文本长度 | 16 KiB（UTF-8 字节） |
| 展示标识长度 | 32 个 Unicode 字符 |
| 文件名长度 | 255 个 Unicode 字符 |
| 并发上传 | 全服 4，单房间 2 |
| 创建房间 | 每 IP 3 次/小时 |
| 猜码失败 | 每 IP 5 次/分钟，触发后冷却 60 秒 |

降低限额不会删除已有内容，只拒绝新的写入/预约。服务重启后限额回退到配置文件值；`set-limit` 只修改运行中的内存状态。

## 8. 静态前端路由

静态托管是可选能力；未配置时非 API 请求返回 404。配置后启动时要求静态目录存在，且 `index.html` 是位于该根目录内的真实文件：

- 路由优先级：`/healthz` → `/api/*`（含 API 404）→ 静态文件 → SPA 回退；
- GET/HEAD 命中实际文件直接返回；无扩展名且不存在的路径返回 `index.html`；带扩展名但不存在返回 404；不提供目录列表；
- 不参与 CORS；使用 `Cache-Control: no-cache`、ETag/Last-Modified 与安全响应头。

## 9. 不在本契约内

- 管理 CLI 与 Unix socket 协议（仅本机，不通过 HTTP 暴露）；
- 静态前端内部的页面路由与前端本地存储；
- 账户、成员、在线状态、实时事件、分页/增量拉取、房间搜索、断点续传、文件夹上传；
- HTTPS/TLS 终止、反向代理配置；
- 管理 Web 接口。
