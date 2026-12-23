# 管理 CLI

`roomcrate` 单二进制同时提供 HTTP 服务和管理 CLI。管理命令不经过 HTTP，而是通过配置中的本机 Unix socket（`admin_socket`）与守护进程通信，用于查看运行状态、管理房间、清理数据和在线调整限额。

## 启动与管理命令

启动守护进程：

```bash
roomcrate serve --config /path/to/config.toml
```

管理命令格式：

```bash
roomcrate admin --config /path/to/config.toml [--json] <command> [args]
```

- `--config` 可省略，此时使用环境变量 `ROOMCRATE_CONFIG`；显式 `--config` 优先。
- 管理命令和守护进程必须使用同一份配置，才能连接到同一个 `admin_socket`。
- `--json` 放在子命令之前，输出原始 JSON 响应；其他情况输出便于阅读的文本。
- 管理接口失败时返回 `{"ok":false,"error":{"code":"...","message":"..."}}`；`message` 为英文兜底文案，调用方应以 `code` 判断错误。
- 可用 `roomcrate --help`、`roomcrate admin --help` 查看内置帮助。

## 命令

| 命令 | 作用 |
| --- | --- |
| `status` | 查看运行时间、房间数、条目数、已用/预约存储、活跃上传数和当前限额 |
| `rooms` | 列出活跃房间 |
| `close <room-id>` | 强制关闭指定房间 |
| `cleanup` | 清理过期房间、孤儿文件和临时文件 |
| `set-limit <key> <positive-integer>` | 在线修改一个限额 |

### status

```bash
roomcrate admin --config /path/to/config.toml status
roomcrate admin --config /path/to/config.toml --json status
```

文本输出包含 `uptime_seconds`、`rooms`、`entries`、`storage_committed_bytes`、`storage_reserved_bytes`、`active_uploads` 和各项 `limits`。JSON 输出与文本内容对应，便于脚本处理。

### rooms 与 close

```bash
roomcrate admin --config /path/to/config.toml rooms
roomcrate admin --config /path/to/config.toml close <room-id>
```

`rooms` 返回内部房间 ID（形如 `r_...`）、创建/到期时间、条目数和已用字节数；它不显示邀请码、管理 token、文本或文件名。`close` 使用这个内部房间 ID，而不是邀请码；房间不存在或已关闭时命令返回错误。

### cleanup

```bash
roomcrate admin --config /path/to/config.toml cleanup
```

清理已过期房间、孤儿文件和临时文件，并输出各类清理数量。清理不会关闭仍在有效期内的房间。

### set-limit

```bash
roomcrate admin --config /path/to/config.toml set-limit max_rooms 30
```

`set-limit` 接受配置中 `[limits]` 的全部键：

`max_rooms`、`max_file_size_bytes`、`max_room_storage_bytes`、`max_total_storage_bytes`、`max_entries_per_room`、`max_text_bytes`、`max_label_chars`、`max_filename_chars`、`max_concurrent_uploads`、`max_concurrent_uploads_per_room`、`create_rooms_per_hour_per_ip`、`guess_failures_per_minute_per_ip`、`guess_cooldown_seconds`。

- 值必须是正整数；未知键或零值会返回错误。
- 修改立即生效，但只保存在内存中，不写入配置文件；服务重启后恢复配置文件中的值。
- 降低限额不会删除已有内容。
- 持久修改请编辑配置文件的 `[limits]` 并重启服务。重启会清空所有房间和文件。

## 权限与容器内使用

- 服务创建的管理 socket 权限为 `0600`，只接受 root 或服务进程所属 UID 的连接。
- 原生部署时，以 root 或运行服务的用户身份执行管理命令。
- 容器部署时，通过 `docker exec` 在容器内执行即可；镜像默认把 `ROOMCRATE_CONFIG` 设置为 `/etc/roomcrate/config.toml`。`docker exec` 默认使用容器配置的用户，不需要在容器内切换为 root。

```bash
docker exec roomcrate /usr/local/bin/roomcrate admin --json status
docker compose exec roomcrate /usr/local/bin/roomcrate admin --json status
```

如果容器使用了其他配置路径，在 `admin` 后显式传入 `--config <path>`。宿主机执行 `docker` 命令通常需要 root 或 docker 组权限。

常用示例：

```bash
# 先看运行状态
docker exec roomcrate /usr/local/bin/roomcrate admin status

# 列出房间，找到内部房间 ID
docker exec roomcrate /usr/local/bin/roomcrate admin rooms

# 强制关闭房间
docker exec roomcrate /usr/local/bin/roomcrate admin close <room-id>

# 清理过期和孤儿数据
docker exec roomcrate /usr/local/bin/roomcrate admin cleanup

# 临时调整并发上传总名额，重启前有效
docker exec roomcrate /usr/local/bin/roomcrate admin set-limit max_concurrent_uploads 8
```

管理操作会在服务日志中记录调用者 UID 和命令名。
