use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::cli::AdminCommand;
use crate::config::Config;
use crate::state::{AppState, CleanupSummary, CoreStatus, RoomSummary};

const ADMIN_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANUP_CLIENT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ADMIN_REQUEST_BYTES: usize = 16 * 1024;
const MAX_ADMIN_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum AdminRequest {
    Status,
    Rooms,
    Close { room_id: String },
    Cleanup,
    SetLimit { key: String, value: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminErrorBody {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AdminResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<AdminErrorBody>,
}

impl AdminResponse {
    pub fn success(data: serde_json::Value) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn failure(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(AdminErrorBody {
                code: code.into(),
                message: message.into(),
            }),
        }
    }
}

#[derive(Debug, Error)]
pub enum AdminCliError {
    #[error("cannot connect to admin socket: {0}")]
    Connect(#[source] io::Error),
    #[error("admin communication failed: {0}")]
    Io(#[from] io::Error),
    #[error("admin protocol error: {0}")]
    Protocol(String),
    #[error("admin request failed: {0}")]
    Server(String),
    #[error("invalid admin response: {0}")]
    Serialization(#[from] serde_json::Error),
}

pub struct AdminServer {
    listener: UnixListener,
    path: PathBuf,
    owner_uid: u32,
}

impl AdminServer {
    pub async fn bind(state: &AppState) -> io::Result<Self> {
        let path = state.config.admin_socket.clone();
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.file_type().is_socket() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "admin socket path exists and is not a socket",
                    ));
                }
                match UnixStream::connect(&path).await {
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::AddrInUse,
                            "admin socket is already in use",
                        ));
                    }
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                        return Err(error);
                    }
                    Err(_) => {
                        let _ = fs::remove_file(&path);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(&path)?;
        if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        let owner_uid = fs::metadata(&path)?.uid();
        Ok(Self {
            listener,
            path,
            owner_uid,
        })
    }

    pub async fn run(self, state: Arc<AppState>, shutdown: CancellationToken) -> io::Result<()> {
        let Self {
            listener,
            path,
            owner_uid,
        } = self;
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let state = state.clone();
                            tokio::spawn(async move {
                                if let Err(error) = handle_connection(state, stream, owner_uid).await {
                                    warn!(%error, "admin connection failed");
                                }
                            });
                        }
                        Err(error) => {
                            warn!(%error, "admin accept failed");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            }
        }
        match tokio::fs::remove_file(&path).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }
}

async fn handle_connection(
    state: Arc<AppState>,
    mut stream: UnixStream,
    owner_uid: u32,
) -> io::Result<()> {
    let peer_uid = stream.peer_cred()?.uid();
    if peer_uid != 0 && peer_uid != owner_uid {
        warn!(
            peer_uid,
            owner_uid, "rejected unauthorized admin connection"
        );
        return Ok(());
    }
    let request = match tokio::time::timeout(
        ADMIN_TIMEOUT,
        read_admin_line(&mut stream, MAX_ADMIN_REQUEST_BYTES),
    )
    .await
    {
        Ok(Ok(Some(request))) => request,
        Ok(Ok(None)) => return Ok(()),
        Ok(Err(error)) => {
            warn!(%error, "failed to read admin request");
            return Ok(());
        }
        Err(_) => {
            warn!("admin request timed out");
            return Ok(());
        }
    };
    let response = match serde_json::from_slice::<AdminRequest>(&request) {
        Ok(request) => execute_admin_request(&state, request, peer_uid).await,
        Err(_) => AdminResponse::failure("invalid_request", "Invalid admin request"),
    };
    let mut line = serde_json::to_vec(&response)?;
    line.push(b'\n');
    match tokio::time::timeout(ADMIN_TIMEOUT, async {
        stream.write_all(&line).await?;
        stream.flush().await
    })
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(_) => {
            warn!("admin response timed out");
            Ok(())
        }
    }
}

async fn read_admin_line(stream: &mut UnixStream, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            if position > max {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "admin request is too large",
                ));
            }
            buffer.truncate(position);
            if buffer.last() == Some(&b'\r') {
                buffer.pop();
            }
            return Ok(Some(buffer));
        }
        if buffer.len() > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "admin request is too large",
            ));
        }
    }
    if buffer.last() == Some(&b'\r') {
        buffer.pop();
    }
    Ok(Some(buffer))
}

async fn execute_admin_request(
    state: &Arc<AppState>,
    request: AdminRequest,
    uid: u32,
) -> AdminResponse {
    let Some(_request_guard) = state.try_enter_request() else {
        return AdminResponse::failure("server_busy", "Server is shutting down");
    };
    info!(uid, command = request_name(&request), "admin command");
    match request {
        AdminRequest::Status => {
            state.sweep_expired().await;
            success_with(state.status_snapshot())
        }
        AdminRequest::Rooms => {
            state.sweep_expired().await;
            success_with(state.room_summaries())
        }
        AdminRequest::Close { room_id } => {
            if state.force_close_room(&room_id).await {
                AdminResponse::success(serde_json::json!({ "room_id": room_id }))
            } else {
                AdminResponse::failure("room_not_found", "Room not found or already closed")
            }
        }
        AdminRequest::Cleanup => {
            let summary = state.cleanup_orphans().await;
            success_with(summary)
        }
        AdminRequest::SetLimit { key, value } => match state.set_limit(&key, value) {
            Ok(value) => AdminResponse::success(serde_json::json!({ "key": key, "value": value })),
            Err(message) => AdminResponse::failure("invalid_limit", message),
        },
    }
}

fn request_name(request: &AdminRequest) -> &'static str {
    match request {
        AdminRequest::Status => "status",
        AdminRequest::Rooms => "rooms",
        AdminRequest::Close { .. } => "close",
        AdminRequest::Cleanup => "cleanup",
        AdminRequest::SetLimit { .. } => "set-limit",
    }
}

fn success_with<T: Serialize>(value: T) -> AdminResponse {
    match serde_json::to_value(value) {
        Ok(data) => AdminResponse::success(data),
        Err(error) => {
            error!(%error, "failed to serialize admin response");
            AdminResponse::failure("internal_error", "Internal error")
        }
    }
}

pub async fn run_cli(
    config: &Config,
    json: bool,
    command: AdminCommand,
) -> Result<(), AdminCliError> {
    let request = match command {
        AdminCommand::Status => AdminRequest::Status,
        AdminCommand::Rooms => AdminRequest::Rooms,
        AdminCommand::Close { room_id } => AdminRequest::Close { room_id },
        AdminCommand::Cleanup => AdminRequest::Cleanup,
        AdminCommand::SetLimit { key, value } => AdminRequest::SetLimit { key, value },
    };
    let response = send_request(config, &request).await?;
    if !response.ok {
        let message = match response.error {
            Some(error) => format!("{} ({})", error.message, error.code),
            None => "unknown error".to_owned(),
        };
        return Err(AdminCliError::Server(message));
    }
    let data = response.data.unwrap_or(serde_json::Value::Null);
    if json {
        println!("{}", serde_json::to_string(&data)?);
        return Ok(());
    }
    match request {
        AdminRequest::Status => {
            let status: CoreStatus = serde_json::from_value(data)?;
            println!("uptime_seconds: {}", status.uptime_seconds);
            println!("rooms: {}", status.room_count);
            println!("entries: {}", status.entry_count);
            println!(
                "storage_committed_bytes: {}",
                status.storage_committed_bytes
            );
            println!("storage_reserved_bytes: {}", status.storage_reserved_bytes);
            println!("active_uploads: {}", status.active_uploads);
            println!("limits:");
            for (key, value) in status.limits.values() {
                println!("  {key} = {value}");
            }
        }
        AdminRequest::Rooms => {
            let rooms: Vec<RoomSummary> = serde_json::from_value(data)?;
            if rooms.is_empty() {
                println!("no active rooms");
            } else {
                for room in rooms {
                    println!(
                        "{} created={} expires={} entries={} used_bytes={}",
                        room.room_id,
                        room.created_at,
                        room.expires_at,
                        room.entry_count,
                        room.used_bytes
                    );
                }
            }
        }
        AdminRequest::Close { room_id } => {
            println!("closed room {room_id}");
        }
        AdminRequest::Cleanup => {
            let summary: CleanupSummary = serde_json::from_value(data)?;
            println!(
                "removed_rooms: {}, removed_files: {}, removed_temp_files: {}, errors: {}",
                summary.removed_rooms,
                summary.removed_files,
                summary.removed_temp_files,
                summary.errors
            );
        }
        AdminRequest::SetLimit { key, value } => {
            println!("updated {key} = {value}");
        }
    }
    Ok(())
}

async fn send_request(
    config: &Config,
    request: &AdminRequest,
) -> Result<AdminResponse, AdminCliError> {
    let stream = UnixStream::connect(&config.admin_socket)
        .await
        .map_err(AdminCliError::Connect)?;
    let (reader, mut writer) = stream.into_split();
    let mut payload = serde_json::to_vec(request)?;
    payload.push(b'\n');
    let timeout = if matches!(request, AdminRequest::Cleanup) {
        CLEANUP_CLIENT_TIMEOUT
    } else {
        ADMIN_TIMEOUT
    };
    let response_line = tokio::time::timeout(timeout, async move {
        writer.write_all(&payload).await?;
        writer.flush().await?;
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        let read = reader.read_line(&mut line).await?;
        if read == 0 {
            return Err(AdminCliError::Protocol(
                "admin server closed the connection".to_owned(),
            ));
        }
        if line.len() > MAX_ADMIN_RESPONSE_BYTES {
            return Err(AdminCliError::Protocol(
                "admin response is too large".to_owned(),
            ));
        }
        Ok::<String, AdminCliError>(line)
    })
    .await
    .map_err(|_| AdminCliError::Protocol("admin request timed out".to_owned()))??;
    let response: AdminResponse = serde_json::from_str(&response_line)?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_use_documented_wire_shape() {
        let value = serde_json::to_value(AdminRequest::Status).expect("json");
        assert_eq!(value, serde_json::json!({ "cmd": "status" }));
        let value = serde_json::to_value(AdminRequest::Close {
            room_id: "r_test".to_owned(),
        })
        .expect("json");
        assert_eq!(
            value,
            serde_json::json!({ "cmd": "close", "room_id": "r_test" })
        );
    }

    #[test]
    fn responses_have_ok_and_error_shape() {
        let response = AdminResponse::failure("invalid_limit", "bad");
        let value = serde_json::to_value(response).expect("json");
        assert_eq!(value["ok"], false);
        assert_eq!(value["error"]["code"], "invalid_limit");
        assert!(value.get("data").is_none());
    }

    #[tokio::test]
    async fn read_admin_line_enforces_limit_when_newline_is_read() {
        use tokio::io::AsyncWriteExt;

        let (mut client, mut server) = UnixStream::pair().expect("pair");
        client.write_all(b"123456789\n").await.expect("write");
        let error = read_admin_line(&mut server, 8)
            .await
            .expect_err("oversized line");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);

        let (mut client, mut server) = UnixStream::pair().expect("pair");
        client.write_all(b"12345678\n").await.expect("write");
        let line = read_admin_line(&mut server, 8)
            .await
            .expect("read")
            .expect("line");
        assert_eq!(line, b"12345678");
    }
}
