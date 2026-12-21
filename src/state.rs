use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use time::Duration as TimeDuration;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::auth::{
    generate_entry_id, generate_host_token, generate_invite_code, generate_room_id,
    generate_upload_id, host_digest, invite_digest, normalize_invite_code,
};
use crate::clock::Clock;
use crate::config::{Config, Limits, ROOM_TTL_SECS};
use crate::error::ApiError;
use crate::model::{
    CreateResponse, Entry, EntryContent, FileMeta, SenderProfile, Snapshot, make_create_response,
    make_room_info,
};
use crate::net::canonical_ip;
use crate::rate_limit::{RateLimiter, retry_after_seconds};
use crate::store::{DataStore, is_storage_full};

const CONCURRENCY_RETRY_AFTER_SECS: u64 = 1;
const SHUTDOWN_BIT: usize = 1 << (usize::BITS - 1);

pub struct ActiveRequestGuard {
    state: Arc<AppState>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.state.active_or_shutdown.fetch_sub(1, Ordering::SeqCst);
    }
}

struct Core {
    rooms: HashMap<String, Room>,
    invite_index: HashMap<[u8; 32], String>,
    host_index: HashMap<[u8; 32], String>,
    uploads: HashMap<String, UploadState>,
    limits: Limits,
    total_committed_bytes: u64,
    total_reserved_bytes: u64,
}

struct Room {
    id: String,
    invite_digest: [u8; 32],
    host_digest: [u8; 32],
    created_at: OffsetDateTime,
    expires_at: OffsetDateTime,
    expires_mono: Instant,
    entries: BTreeMap<u64, Entry>,
    entry_by_id: HashMap<String, u64>,
    next_seq: u64,
    committed_bytes: u64,
    reserved_bytes: u64,
    pending_entries: u64,
    active_uploads: u64,
    cancel: CancellationToken,
}

struct UploadState {
    room_id: String,
    entry_id: String,
    temp_path: PathBuf,
    reserved_bytes: u64,
    source_ip: String,
}

struct RoomRemoval {
    room_id: String,
    temp_paths: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct UploadPermit {
    pub upload_id: String,
    pub room_id: String,
    pub entry_id: String,
    pub temp_path: PathBuf,
    pub final_path: PathBuf,
    pub cancel: CancellationToken,
}

pub struct UploadGuard {
    state: Arc<AppState>,
    upload_id: String,
    cancel: CancellationToken,
    temp_path: Option<PathBuf>,
    final_path: Option<PathBuf>,
    committed: bool,
}

impl UploadGuard {
    pub fn new(state: Arc<AppState>, permit: UploadPermit) -> Self {
        Self {
            state,
            upload_id: permit.upload_id,
            cancel: permit.cancel,
            temp_path: Some(permit.temp_path),
            final_path: Some(permit.final_path),
            committed: false,
        }
    }

    pub fn upload_id(&self) -> &str {
        &self.upload_id
    }

    pub fn temp_path(&self) -> Option<&std::path::Path> {
        self.temp_path.as_deref()
    }

    pub fn final_path(&self) -> Option<&std::path::Path> {
        self.final_path.as_deref()
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Mark that the temporary file has been renamed to its final path.
    pub fn mark_renamed(&mut self) {
        self.temp_path = None;
    }

    /// Mark the upload as committed so the final file is preserved.
    pub fn mark_committed(&mut self) {
        self.committed = true;
        self.temp_path = None;
        self.final_path = None;
    }

    /// Release reservations and remove any uncommitted files.
    pub async fn abort(mut self) {
        self.state.release_upload(&self.upload_id);
        if let Some(path) = self.temp_path.take() {
            remove_file_quietly(&path).await;
        }
        if let Some(path) = self.final_path.take() {
            remove_file_quietly(&path).await;
        }
    }
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        self.state.release_upload(&self.upload_id);
        let mut paths = Vec::new();
        if let Some(path) = self.temp_path.take() {
            paths.push(path);
        }
        if let Some(path) = self.final_path.take() {
            paths.push(path);
        }
        if paths.is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                for path in paths {
                    remove_file_quietly(&path).await;
                }
            });
        } else {
            for path in paths {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

async fn remove_file_quietly(path: &PathBuf) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => warn!(path = %path.display(), %error, "failed to remove uploaded file"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreStatus {
    pub uptime_seconds: u64,
    pub room_count: usize,
    pub entry_count: usize,
    pub storage_committed_bytes: u64,
    pub storage_reserved_bytes: u64,
    pub active_uploads: usize,
    pub limits: Limits,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSummary {
    pub room_id: String,
    pub created_at: String,
    pub expires_at: String,
    pub entry_count: usize,
    pub used_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CleanupSummary {
    pub removed_rooms: u64,
    pub removed_files: u64,
    pub removed_temp_files: u64,
    pub errors: u64,
}

pub struct AppState {
    pub config: Config,
    pub store: DataStore,
    pub clock: Arc<dyn Clock>,
    rate_limiter: RateLimiter,
    core: RwLock<Core>,
    started_mono: Instant,
    active_or_shutdown: AtomicUsize,
    shutdown: CancellationToken,
}

impl AppState {
    pub fn new(config: Config, store: DataStore, clock: Arc<dyn Clock>) -> Arc<Self> {
        let started_mono = clock.now_mono();
        let limits = config.limits.clone();
        Arc::new(Self {
            config,
            store,
            clock,
            rate_limiter: RateLimiter::new(),
            core: RwLock::new(Core {
                rooms: HashMap::new(),
                invite_index: HashMap::new(),
                host_index: HashMap::new(),
                uploads: HashMap::new(),
                limits,
                total_committed_bytes: 0,
                total_reserved_bytes: 0,
            }),
            started_mono,
            active_or_shutdown: AtomicUsize::new(0),
            shutdown: CancellationToken::new(),
        })
    }

    /// Stop accepting new work and cancel all in-flight uploads.
    pub fn begin_shutdown(&self) {
        self.active_or_shutdown
            .fetch_or(SHUTDOWN_BIT, Ordering::SeqCst);
        self.shutdown.cancel();
    }

    /// Track an HTTP or admin request. Returns `None` once shutdown has begun.
    pub fn try_enter_request(self: &Arc<Self>) -> Option<ActiveRequestGuard> {
        let mut current = self.active_or_shutdown.load(Ordering::SeqCst);
        loop {
            if current & SHUTDOWN_BIT != 0 {
                return None;
            }
            let next = current.checked_add(1)?;
            if next & SHUTDOWN_BIT != 0 {
                return None;
            }
            match self.active_or_shutdown.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    return Some(ActiveRequestGuard {
                        state: Arc::clone(self),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }

    pub fn active_requests(&self) -> usize {
        self.active_or_shutdown.load(Ordering::SeqCst) & (SHUTDOWN_BIT - 1)
    }

    /// Wait for tracked handlers to finish, or until the grace period expires.
    pub async fn wait_for_requests_to_drain(&self, timeout: Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while self.active_requests() > 0 && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub async fn create_room(&self, ip: IpAddr) -> Result<CreateResponse, ApiError> {
        let now_mono = self.clock.now_mono();
        let now_wall = self.clock.now_wall();
        let limits = { self.core.read().limits.clone() };
        let create_token =
            match self
                .rate_limiter
                .check_create(ip, limits.create_rooms_per_hour_per_ip, now_mono)
            {
                Ok(token) => token,
                Err(wait) => return Err(ApiError::rate_limited(retry_after_seconds(wait))),
            };
        // Reclaim expired rooms before enforcing the active-room cap.
        self.sweep_expired().await;

        let room_id = match generate_room_id() {
            Ok(room_id) => room_id,
            Err(error) => {
                self.rate_limiter.refund_create(ip, create_token);
                return Err(internal_random_error(error));
            }
        };

        let expires_at = now_wall + TimeDuration::seconds(ROOM_TTL_SECS as i64);
        let expires_mono = now_mono + Duration::from_secs(ROOM_TTL_SECS);
        let result = loop {
            let invite_code = match generate_invite_code() {
                Ok(code) => code,
                Err(error) => break Err(internal_random_error(error)),
            };
            let host_token = match generate_host_token() {
                Ok(token) => token,
                Err(error) => break Err(internal_random_error(error)),
            };
            let invite_digest_value = invite_digest(&invite_code);
            let host_digest_value = host_digest(&host_token);
            let mut core = self.core.write();
            if core.rooms.len() as u64 >= core.limits.max_rooms {
                let retry = core
                    .rooms
                    .values()
                    .filter(|room| room.expires_mono > now_mono)
                    .map(|room| room.expires_mono.saturating_duration_since(now_mono))
                    .min()
                    .unwrap_or(Duration::from_secs(1));
                drop(core);
                break Err(ApiError::server_busy(retry_after_seconds(retry)));
            }
            if core.invite_index.contains_key(&invite_digest_value)
                || core.host_index.contains_key(&host_digest_value)
            {
                continue;
            }
            // Create the room directory while holding the state lock so an
            // admin orphan cleanup cannot mistake a newly-created room for an
            // unreferenced directory.
            if let Err(error) = self.store.create_room_dir(&room_id) {
                if is_storage_full(&error) {
                    break Err(ApiError::storage_exceeded("磁盘空间不足"));
                }
                error!(%error, "failed to create room directory");
                break Err(ApiError::internal_error());
            }
            let room = Room {
                id: room_id.clone(),
                invite_digest: invite_digest_value,
                host_digest: host_digest_value,
                created_at: now_wall,
                expires_at,
                expires_mono,
                entries: BTreeMap::new(),
                entry_by_id: HashMap::new(),
                next_seq: 1,
                committed_bytes: 0,
                reserved_bytes: 0,
                pending_entries: 0,
                active_uploads: 0,
                cancel: self.shutdown.child_token(),
            };
            core.invite_index
                .insert(invite_digest_value, room_id.clone());
            core.host_index.insert(host_digest_value, room_id.clone());
            core.rooms.insert(room_id.clone(), room);
            break Ok((invite_code, host_token));
        };

        match result {
            Ok((invite_code, host_token)) => {
                info!(
                    room_id = %room_id,
                    source_ip = %canonical_ip(ip),
                    "room created"
                );
                Ok(make_create_response(
                    invite_code,
                    host_token,
                    now_wall,
                    expires_at,
                ))
            }
            Err(error) => {
                self.rate_limiter.refund_create(ip, create_token);
                Err(error)
            }
        }
    }

    pub async fn authenticate_room(
        &self,
        code: Option<&str>,
        ip: IpAddr,
    ) -> Result<String, ApiError> {
        let Some(code) = code.and_then(normalize_invite_code) else {
            return Err(ApiError::room_not_found());
        };
        let now = self.clock.now_mono();
        let limits = { self.core.read().limits.clone() };
        if let Err(wait) = self.rate_limiter.check_guess(ip, now) {
            return Err(ApiError::rate_limited(retry_after_seconds(wait)));
        }
        let digest = invite_digest(&code);
        let mut removal = None;
        let found = {
            let mut core = self.core.write();
            match core.invite_index.get(&digest).cloned() {
                None => None,
                Some(room_id) => {
                    let expired = core
                        .rooms
                        .get(&room_id)
                        .is_none_or(|room| room.expires_mono <= now);
                    if expired {
                        removal = remove_room_locked(&mut core, &room_id);
                        None
                    } else {
                        Some(room_id)
                    }
                }
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        match found {
            Some(room_id) => Ok(room_id),
            None => {
                self.rate_limiter.record_guess_failure(
                    ip,
                    limits.guess_failures_per_minute_per_ip,
                    Duration::from_secs(limits.guess_cooldown_seconds),
                    now,
                );
                Err(ApiError::room_not_found())
            }
        }
    }

    pub async fn authenticate_host(&self, token: Option<&str>) -> Result<String, ApiError> {
        let Some(token) = token else {
            return Err(ApiError::invalid_host_token());
        };
        let digest = host_digest(token);
        let now = self.clock.now_mono();
        let mut removal = None;
        let found = {
            let mut core = self.core.write();
            match core.host_index.get(&digest).cloned() {
                None => None,
                Some(room_id) => {
                    let expired = core
                        .rooms
                        .get(&room_id)
                        .is_none_or(|room| room.expires_mono <= now);
                    if expired {
                        removal = remove_room_locked(&mut core, &room_id);
                        None
                    } else {
                        Some(room_id)
                    }
                }
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        found.ok_or_else(ApiError::invalid_host_token)
    }

    pub async fn snapshot(&self, room_id: &str) -> Result<Snapshot, ApiError> {
        let now = self.clock.now_mono();
        let mut removal = None;
        let snapshot = {
            let mut core = self.core.write();
            match core.rooms.get(room_id) {
                None => return Err(ApiError::room_not_found()),
                Some(room) if room.expires_mono <= now => {
                    removal = remove_room_locked(&mut core, room_id);
                    None
                }
                Some(room) => Some(Snapshot {
                    room: make_room_info(room.created_at, room.expires_at),
                    entries: room.entries.values().map(Entry::to_view).collect(),
                }),
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        snapshot.ok_or_else(ApiError::room_not_found)
    }

    pub async fn create_text(
        &self,
        room_id: &str,
        text: String,
        profile: SenderProfile,
        sender_label: Option<String>,
        source_ip: IpAddr,
    ) -> Result<Entry, ApiError> {
        let now_wall = self.clock.now_wall();
        let now_mono = self.clock.now_mono();
        let bytes = text.len() as u64;
        let entry_id = generate_entry_id().map_err(internal_random_error)?;
        let (result, removal) = {
            let mut core = self.core.write();
            let limits = core.limits.clone();
            let room_state = match core.rooms.get(room_id) {
                None => return Err(ApiError::room_not_found()),
                Some(room) => (
                    room.expires_mono,
                    room.entries.len() as u64,
                    room.pending_entries,
                    room.committed_bytes,
                    room.reserved_bytes,
                ),
            };
            if room_state.0 <= now_mono {
                (
                    Err(ApiError::room_not_found()),
                    remove_room_locked(&mut core, room_id),
                )
            } else {
                let slot_exhausted =
                    room_state.1.saturating_add(room_state.2) >= limits.max_entries_per_room;
                if slot_exhausted {
                    return Err(ApiError::storage_exceeded("房间条目数已达上限"));
                }
                let room_after = room_state
                    .3
                    .saturating_add(room_state.4)
                    .saturating_add(bytes);
                let global_after = core
                    .total_committed_bytes
                    .saturating_add(core.total_reserved_bytes)
                    .saturating_add(bytes);
                if room_after > limits.max_room_storage_bytes
                    || global_after > limits.max_total_storage_bytes
                {
                    return Err(ApiError::storage_exceeded("房间或服务器存储空间不足"));
                }
                let Some(room) = core.rooms.get_mut(room_id) else {
                    return Err(ApiError::room_not_found());
                };
                let seq = room.next_seq;
                room.next_seq += 1;
                let entry = Entry {
                    profile,
                    id: entry_id.clone(),
                    seq,
                    created_at: now_wall,
                    sender_label,
                    source_ip: canonical_ip(source_ip).to_string(),
                    content: EntryContent::Text(text),
                };
                room.entries.insert(seq, entry.clone());
                room.entry_by_id.insert(entry_id, seq);
                room.committed_bytes = room.committed_bytes.saturating_add(bytes);
                core.total_committed_bytes = core.total_committed_bytes.saturating_add(bytes);
                debug!(room_id, seq, "text entry committed");
                (Ok(entry), None)
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        result
    }

    pub async fn start_upload(
        &self,
        room_id: &str,
        source_ip: IpAddr,
    ) -> Result<UploadPermit, ApiError> {
        let now = self.clock.now_mono();
        let upload_id = generate_upload_id().map_err(internal_random_error)?;
        let entry_id = generate_entry_id().map_err(internal_random_error)?;
        let temp_path = self.store.temp_path(&upload_id);
        let final_path = self.store.final_path(room_id, &entry_id);
        let (result, removal) = {
            let mut core = self.core.write();
            let limits = core.limits.clone();
            let room_state = match core.rooms.get(room_id) {
                None => return Err(ApiError::room_not_found()),
                Some(room) => (
                    room.expires_mono,
                    room.entries.len() as u64,
                    room.pending_entries,
                    room.active_uploads,
                    room.cancel.clone(),
                ),
            };
            if room_state.0 <= now {
                (
                    Err(ApiError::room_not_found()),
                    remove_room_locked(&mut core, room_id),
                )
            } else {
                if core.uploads.len() as u64 >= limits.max_concurrent_uploads
                    || room_state.3 >= limits.max_concurrent_uploads_per_room
                {
                    return Err(ApiError::server_busy(CONCURRENCY_RETRY_AFTER_SECS));
                }
                if room_state.1.saturating_add(room_state.2) >= limits.max_entries_per_room {
                    return Err(ApiError::storage_exceeded("房间条目数已达上限"));
                }
                let Some(room) = core.rooms.get_mut(room_id) else {
                    return Err(ApiError::room_not_found());
                };
                room.active_uploads += 1;
                room.pending_entries += 1;
                let cancel = room.cancel.clone();
                core.uploads.insert(
                    upload_id.clone(),
                    UploadState {
                        room_id: room_id.to_owned(),
                        entry_id: entry_id.clone(),
                        temp_path: temp_path.clone(),
                        reserved_bytes: 0,
                        source_ip: canonical_ip(source_ip).to_string(),
                    },
                );
                (
                    Ok(UploadPermit {
                        upload_id,
                        room_id: room_id.to_owned(),
                        entry_id,
                        temp_path,
                        final_path,
                        cancel,
                    }),
                    None,
                )
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        result
    }

    pub async fn reserve_upload_bytes(&self, upload_id: &str, bytes: u64) -> Result<(), ApiError> {
        if bytes == 0 {
            return Ok(());
        }
        let now = self.clock.now_mono();
        let (result, removal) = {
            let mut core = self.core.write();
            let limits = core.limits.clone();
            let upload_info = core
                .uploads
                .get(upload_id)
                .map(|upload| (upload.room_id.clone(), upload.reserved_bytes));
            let Some((room_id, reserved_bytes)) = upload_info else {
                return Err(ApiError::room_not_found());
            };
            let room_state = match core.rooms.get(&room_id) {
                None => {
                    if let Some(upload) = core.uploads.remove(upload_id) {
                        core.total_reserved_bytes = core
                            .total_reserved_bytes
                            .saturating_sub(upload.reserved_bytes);
                    }
                    return Err(ApiError::room_not_found());
                }
                Some(room) => (room.expires_mono, room.committed_bytes, room.reserved_bytes),
            };
            if room_state.0 <= now {
                (
                    Err(ApiError::room_not_found()),
                    remove_room_locked(&mut core, &room_id),
                )
            } else {
                let file_after = reserved_bytes.saturating_add(bytes);
                if file_after > limits.max_file_size_bytes {
                    return Err(ApiError::content_too_large("文件超过单文件大小限制"));
                }
                let room_after = room_state
                    .1
                    .saturating_add(room_state.2)
                    .saturating_add(bytes);
                let global_after = core
                    .total_committed_bytes
                    .saturating_add(core.total_reserved_bytes)
                    .saturating_add(bytes);
                if room_after > limits.max_room_storage_bytes
                    || global_after > limits.max_total_storage_bytes
                {
                    return Err(ApiError::storage_exceeded("房间或服务器存储空间不足"));
                }
                let Some(upload) = core.uploads.get_mut(upload_id) else {
                    return Err(ApiError::room_not_found());
                };
                upload.reserved_bytes = file_after;
                let Some(room) = core.rooms.get_mut(&room_id) else {
                    return Err(ApiError::room_not_found());
                };
                room.reserved_bytes = room.reserved_bytes.saturating_add(bytes);
                core.total_reserved_bytes = core.total_reserved_bytes.saturating_add(bytes);
                (Ok(()), None)
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        result
    }

    pub async fn commit_upload(
        &self,
        upload_id: &str,
        name: String,
        mime: String,
        previewable: bool,
        profile: SenderProfile,
        sender_label: Option<String>,
    ) -> Result<Entry, ApiError> {
        let now_wall = self.clock.now_wall();
        let now_mono = self.clock.now_mono();
        let (result, removal) = {
            let mut core = self.core.write();
            let upload_info = core.uploads.get(upload_id).map(|upload| {
                (
                    upload.room_id.clone(),
                    upload.entry_id.clone(),
                    upload.reserved_bytes,
                )
            });
            let Some((room_id, entry_id, size)) = upload_info else {
                return Err(ApiError::room_not_found());
            };
            let expires_mono = core.rooms.get(&room_id).map(|room| room.expires_mono);
            if expires_mono.is_none_or(|expires| expires <= now_mono) {
                let removal = remove_room_locked(&mut core, &room_id);
                if removal.is_none()
                    && let Some(upload) = core.uploads.remove(upload_id)
                {
                    core.total_reserved_bytes = core
                        .total_reserved_bytes
                        .saturating_sub(upload.reserved_bytes);
                }
                (Err(ApiError::room_not_found()), removal)
            } else {
                let Some(upload) = core.uploads.remove(upload_id) else {
                    return Err(ApiError::room_not_found());
                };
                core.total_reserved_bytes = core
                    .total_reserved_bytes
                    .saturating_sub(upload.reserved_bytes);
                let Some(room) = core.rooms.get_mut(&room_id) else {
                    return Err(ApiError::room_not_found());
                };
                room.reserved_bytes = room.reserved_bytes.saturating_sub(upload.reserved_bytes);
                room.active_uploads = room.active_uploads.saturating_sub(1);
                room.pending_entries = room.pending_entries.saturating_sub(1);
                room.committed_bytes = room.committed_bytes.saturating_add(size);
                let seq = room.next_seq;
                room.next_seq += 1;
                let entry = Entry {
                    profile,
                    id: entry_id.clone(),
                    seq,
                    created_at: now_wall,
                    sender_label,
                    source_ip: upload.source_ip,
                    content: EntryContent::File(FileMeta {
                        name,
                        size,
                        mime,
                        previewable,
                    }),
                };
                room.entries.insert(seq, entry.clone());
                room.entry_by_id.insert(entry_id, seq);
                core.total_committed_bytes = core.total_committed_bytes.saturating_add(size);
                debug!(%room_id, seq, "file entry committed");
                (Ok(entry), None)
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        result
    }

    /// Release an upload reservation. Idempotent; safe to call from `Drop`.
    pub fn release_upload(&self, upload_id: &str) {
        let mut core = self.core.write();
        let Some(upload) = core.uploads.remove(upload_id) else {
            return;
        };
        core.total_reserved_bytes = core
            .total_reserved_bytes
            .saturating_sub(upload.reserved_bytes);
        if let Some(room) = core.rooms.get_mut(&upload.room_id) {
            room.reserved_bytes = room.reserved_bytes.saturating_sub(upload.reserved_bytes);
            room.active_uploads = room.active_uploads.saturating_sub(1);
            room.pending_entries = room.pending_entries.saturating_sub(1);
        }
    }

    pub async fn find_download(
        &self,
        room_id: &str,
        entry_id: &str,
    ) -> Result<(PathBuf, Entry), ApiError> {
        let now = self.clock.now_mono();
        let mut removal = None;
        let result = {
            let mut core = self.core.write();
            match core.rooms.get(room_id) {
                None => return Err(ApiError::room_not_found()),
                Some(room) if room.expires_mono <= now => {
                    removal = remove_room_locked(&mut core, room_id);
                    None
                }
                Some(room) => {
                    let Some(seq) = room.entry_by_id.get(entry_id).copied() else {
                        return Err(ApiError::entry_not_found());
                    };
                    let Some(entry) = room.entries.get(&seq) else {
                        return Err(ApiError::entry_not_found());
                    };
                    if !matches!(entry.content, EntryContent::File(_)) {
                        return Err(ApiError::entry_not_found());
                    }
                    Some((self.store.final_path(room_id, entry_id), entry.clone()))
                }
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        result.ok_or_else(ApiError::room_not_found)
    }

    pub async fn delete_entry(&self, room_id: &str, entry_id: &str) -> Result<(), ApiError> {
        let now = self.clock.now_mono();
        let (result, file_path, removal) = {
            let mut core = self.core.write();
            let Some(room) = core.rooms.get(room_id) else {
                return Err(ApiError::invalid_host_token());
            };
            if room.expires_mono <= now {
                (
                    Err(ApiError::invalid_host_token()),
                    None,
                    remove_room_locked(&mut core, room_id),
                )
            } else {
                let Some(seq) = core
                    .rooms
                    .get(room_id)
                    .and_then(|room| room.entry_by_id.get(entry_id).copied())
                else {
                    return Err(ApiError::entry_not_found());
                };
                let Some(entry) = core
                    .rooms
                    .get_mut(room_id)
                    .and_then(|room| room.entries.remove(&seq))
                else {
                    return Err(ApiError::entry_not_found());
                };
                let size = entry.size_bytes();
                if let Some(room) = core.rooms.get_mut(room_id) {
                    room.entry_by_id.remove(entry_id);
                    room.committed_bytes = room.committed_bytes.saturating_sub(size);
                }
                core.total_committed_bytes = core.total_committed_bytes.saturating_sub(size);
                let file_path = matches!(entry.content, EntryContent::File(_))
                    .then(|| self.store.final_path(room_id, entry_id));
                (Ok(()), file_path, None)
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        if let Some(path) = file_path
            && let Err(error) = tokio::fs::remove_file(&path).await
            && error.kind() != io::ErrorKind::NotFound
        {
            warn!(path = %path.display(), %error, "failed to delete entry file");
        }
        if result.is_ok() {
            info!(%room_id, %entry_id, "entry deleted");
        }
        result
    }

    pub async fn close_room(&self, room_id: &str) -> Result<(), ApiError> {
        let now = self.clock.now_mono();
        let mut removal = None;
        let result = {
            let mut core = self.core.write();
            match core.rooms.get(room_id) {
                None => Err(ApiError::invalid_host_token()),
                Some(room) if room.expires_mono <= now => {
                    removal = remove_room_locked(&mut core, room_id);
                    Err(ApiError::invalid_host_token())
                }
                Some(_) => {
                    removal = remove_room_locked(&mut core, room_id);
                    Ok(())
                }
            }
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
        }
        match result {
            Ok(()) => {
                info!(%room_id, "room closed");
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Force-close a room for the admin CLI. Returns false when it was not found.
    pub async fn force_close_room(&self, room_id: &str) -> bool {
        let removal = {
            let mut core = self.core.write();
            remove_room_locked(&mut core, room_id)
        };
        if let Some(removal) = removal {
            self.cleanup_removal(removal).await;
            info!(%room_id, "room force-closed by admin");
            true
        } else {
            false
        }
    }

    pub async fn sweep_expired(&self) {
        let now = self.clock.now_mono();
        let removals = {
            let mut core = self.core.write();
            let expired: Vec<String> = core
                .rooms
                .iter()
                .filter(|(_, room)| room.expires_mono <= now)
                .map(|(room_id, _)| room_id.clone())
                .collect();
            let mut removals = Vec::new();
            for room_id in expired {
                if let Some(removal) = remove_room_locked(&mut core, &room_id) {
                    removals.push(removal);
                }
            }
            removals
        };
        for removal in removals {
            info!(room_id = %removal.room_id, "room expired");
            self.cleanup_removal(removal).await;
        }
        self.rate_limiter.cleanup(now);
    }

    pub fn set_limit(&self, key: &str, value: u64) -> Result<u64, String> {
        let mut core = self.core.write();
        core.limits
            .set_limit(key, value)
            .map_err(|error| error.to_string())?;
        Ok(value)
    }

    pub fn limits(&self) -> Limits {
        self.core.read().limits.clone()
    }

    pub fn status_snapshot(&self) -> CoreStatus {
        let core = self.core.read();
        let entry_count = core.rooms.values().map(|room| room.entries.len()).sum();
        CoreStatus {
            uptime_seconds: self
                .clock
                .now_mono()
                .saturating_duration_since(self.started_mono)
                .as_secs(),
            room_count: core.rooms.len(),
            entry_count,
            storage_committed_bytes: core.total_committed_bytes,
            storage_reserved_bytes: core.total_reserved_bytes,
            active_uploads: core.uploads.len(),
            limits: core.limits.clone(),
        }
    }

    pub fn room_summaries(&self) -> Vec<RoomSummary> {
        let core = self.core.read();
        let mut summaries: Vec<RoomSummary> = core
            .rooms
            .values()
            .map(|room| RoomSummary {
                room_id: room.id.clone(),
                created_at: crate::clock::format_timestamp(room.created_at),
                expires_at: crate::clock::format_timestamp(room.expires_at),
                entry_count: room.entries.len(),
                used_bytes: room.committed_bytes,
            })
            .collect();
        summaries.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.room_id.cmp(&right.room_id))
        });
        summaries
    }

    /// Clean expired rooms plus orphaned files and temporary files.
    ///
    /// The filesystem scan holds the state lock so active uploads and new rooms
    /// cannot race with orphan detection. This runs in a blocking worker and
    /// is only triggered by the admin CLI.
    pub async fn cleanup_orphans(self: &Arc<Self>) -> CleanupSummary {
        self.sweep_expired().await;
        let state = Arc::clone(self);
        match tokio::task::spawn_blocking(move || state.cleanup_orphans_blocking()).await {
            Ok(summary) => summary,
            Err(error) => {
                error!(%error, "orphan cleanup task failed");
                CleanupSummary {
                    errors: 1,
                    ..CleanupSummary::default()
                }
            }
        }
    }

    fn cleanup_orphans_blocking(&self) -> CleanupSummary {
        let mut summary = CleanupSummary::default();
        match std::fs::read_dir(self.store.rooms_dir()) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name();
                    let Some(room_id) = name.to_str() else {
                        remove_candidate(&path, &mut summary.removed_rooms, &mut summary.errors);
                        continue;
                    };
                    let active = { self.core.read().rooms.contains_key(room_id) };
                    if !active {
                        remove_candidate(&path, &mut summary.removed_rooms, &mut summary.errors);
                        continue;
                    }
                    // Revalidate before each unlink. The state lock is only held
                    // briefly; room IDs and entry IDs are random and never
                    // reused, so a candidate that is still unreferenced after
                    // revalidation cannot become referenced later.
                    match std::fs::symlink_metadata(&path) {
                        Ok(metadata) if metadata.is_dir() => match std::fs::read_dir(&path) {
                            Ok(files) => {
                                for file in files.flatten() {
                                    let file_name = file.file_name();
                                    let Some(file_name) = file_name.to_str() else {
                                        remove_candidate(
                                            &file.path(),
                                            &mut summary.removed_files,
                                            &mut summary.errors,
                                        );
                                        continue;
                                    };
                                    let expected = {
                                        let core = self.core.read();
                                        let by_entry =
                                            core.rooms.get(room_id).is_some_and(|room| {
                                                room.entries.values().any(|entry| {
                                                    matches!(entry.content, EntryContent::File(_))
                                                        && entry.id == file_name
                                                })
                                            });
                                        let by_upload = core.uploads.values().any(|upload| {
                                            upload.room_id == room_id
                                                && upload.entry_id == file_name
                                        });
                                        by_entry || by_upload
                                    };
                                    if !expected {
                                        remove_candidate(
                                            &file.path(),
                                            &mut summary.removed_files,
                                            &mut summary.errors,
                                        );
                                    }
                                }
                            }
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => {
                                summary.errors += 1;
                                warn!(path = %path.display(), %error, "failed to scan room directory");
                            }
                        },
                        Ok(_) => {
                            remove_candidate(&path, &mut summary.removed_rooms, &mut summary.errors)
                        }
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Err(error) => {
                            summary.errors += 1;
                            warn!(path = %path.display(), %error, "failed to stat room directory");
                        }
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                summary.errors += 1;
                warn!(%error, "failed to scan rooms directory");
            }
        }

        match std::fs::read_dir(self.store.tmp_dir()) {
            Ok(entries) => {
                for entry in entries.flatten() {
                    let path = entry.path();
                    let active = {
                        self.core
                            .read()
                            .uploads
                            .values()
                            .any(|upload| upload.temp_path == path)
                    };
                    if active {
                        continue;
                    }
                    remove_candidate(&path, &mut summary.removed_temp_files, &mut summary.errors);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                summary.errors += 1;
                warn!(%error, "failed to scan tmp directory");
            }
        }
        summary
    }

    async fn cleanup_removal(&self, removal: RoomRemoval) {
        if let Err(error) = self.store.remove_room_dir(&removal.room_id).await {
            warn!(room_id = %removal.room_id, %error, "failed to remove room directory");
        }
        for temp_path in removal.temp_paths {
            remove_file_quietly(&temp_path).await;
        }
    }
}

fn remove_room_locked(core: &mut Core, room_id: &str) -> Option<RoomRemoval> {
    let room = core.rooms.remove(room_id)?;
    core.invite_index.remove(&room.invite_digest);
    core.host_index.remove(&room.host_digest);
    core.total_committed_bytes = core
        .total_committed_bytes
        .saturating_sub(room.committed_bytes);
    let upload_ids: Vec<String> = core
        .uploads
        .iter()
        .filter(|(_, upload)| upload.room_id == room_id)
        .map(|(upload_id, _)| upload_id.clone())
        .collect();
    let mut temp_paths = Vec::new();
    for upload_id in upload_ids {
        if let Some(upload) = core.uploads.remove(&upload_id) {
            core.total_reserved_bytes = core
                .total_reserved_bytes
                .saturating_sub(upload.reserved_bytes);
            temp_paths.push(upload.temp_path);
        }
    }
    room.cancel.cancel();
    Some(RoomRemoval {
        room_id: room_id.to_owned(),
        temp_paths,
    })
}

fn remove_candidate(path: &Path, removed: &mut u64, errors: &mut u64) {
    let is_dir = std::fs::symlink_metadata(path)
        .map(|metadata| metadata.is_dir())
        .unwrap_or(false);
    let result = if is_dir {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match result {
        Ok(()) => *removed += 1,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            *errors += 1;
            warn!(path = %path.display(), %error, "failed to remove orphan path");
        }
    }
}

fn internal_random_error(error: getrandom::Error) -> ApiError {
    error!(%error, "random generation failed");
    ApiError::internal_error()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::INVITE_CODE_LEN;
    use crate::clock::ManualClock;
    use time::macros::datetime;
    use tokio::io::AsyncWriteExt;

    fn test_state(limits: Limits) -> (Arc<AppState>, tempfile::TempDir, Arc<ManualClock>) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = DataStore::prepare(dir.path()).expect("store");
        let clock = Arc::new(ManualClock::new(datetime!(2026-12-18 03:00:00 UTC)));
        let config = Config {
            listen: "127.0.0.1:0".parse().expect("addr"),
            data_dir: dir.path().to_owned(),
            admin_socket: dir.path().join("admin.sock"),
            static_dir: None,
            cors_origins: Vec::new(),
            trusted_proxies: Vec::new(),
            log_level: "info".to_owned(),
            limits,
        };
        let state = AppState::new(config, store, clock.clone());
        (state, dir, clock)
    }

    fn ip() -> IpAddr {
        "192.168.1.10".parse().expect("ip")
    }

    #[tokio::test]
    async fn create_authenticate_and_snapshot_room() {
        let (state, _dir, _clock) = test_state(Limits::default());
        let created = state.create_room(ip()).await.expect("create");
        assert_eq!(created.invite_code.len(), INVITE_CODE_LEN);
        assert!(created.host_token.len() >= 32);
        let room_id = state
            .authenticate_room(Some(&created.invite_code), ip())
            .await
            .expect("auth");
        let snapshot = state.snapshot(&room_id).await.expect("snapshot");
        assert!(snapshot.entries.is_empty());
        let _ = state
            .authenticate_host(Some(&created.host_token))
            .await
            .expect("host auth");
    }

    #[tokio::test]
    async fn malformed_and_unknown_codes_are_not_found() {
        let (state, _dir, _clock) = test_state(Limits::default());
        let created = state.create_room(ip()).await.expect("create");
        assert_eq!(
            state
                .authenticate_room(Some("BAD"), ip())
                .await
                .unwrap_err()
                .code(),
            "room_not_found"
        );
        assert_eq!(
            state
                .authenticate_room(Some("ZZZZZZ"), ip())
                .await
                .unwrap_err()
                .code(),
            "room_not_found"
        );
        assert!(
            state
                .authenticate_room(Some(&created.invite_code.to_lowercase()), ip())
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn text_and_file_entries_share_sequence_and_gaps_remain() {
        let (state, _dir, _clock) = test_state(Limits::default());
        let created = state.create_room(ip()).await.expect("create");
        let room_id = state
            .authenticate_room(Some(&created.invite_code), ip())
            .await
            .expect("auth");
        let first = state
            .create_text(&room_id, "hello".to_owned(), Default::default(), None, ip())
            .await
            .expect("text");
        assert_eq!(first.seq, 1);
        let permit = state.start_upload(&room_id, ip()).await.expect("upload");
        let (mut file, _) = state
            .store
            .create_temp_file(&permit.upload_id)
            .await
            .expect("temp");
        file.write_all(b"abc").await.expect("write");
        file.shutdown().await.expect("shutdown");
        drop(file);
        state
            .reserve_upload_bytes(&permit.upload_id, 3)
            .await
            .expect("reserve");
        state
            .store
            .commit_temp(&permit.temp_path, &permit.final_path)
            .await
            .expect("rename");
        let second = state
            .commit_upload(
                &permit.upload_id,
                "a.txt".to_owned(),
                "text/plain".to_owned(),
                false,
                Default::default(),
                None,
            )
            .await
            .expect("commit");
        assert_eq!(second.seq, 2);
        state
            .delete_entry(&room_id, &first.id)
            .await
            .expect("delete");
        let snapshot = state.snapshot(&room_id).await.expect("snapshot");
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].seq, 2);
    }

    #[tokio::test]
    async fn expiry_removes_room_and_files() {
        let (state, _dir, clock) = test_state(Limits::default());
        let created = state.create_room(ip()).await.expect("create");
        let room_id = state
            .authenticate_room(Some(&created.invite_code), ip())
            .await
            .expect("auth");
        let permit = state.start_upload(&room_id, ip()).await.expect("upload");
        let (mut file, _) = state
            .store
            .create_temp_file(&permit.upload_id)
            .await
            .expect("temp");
        file.write_all(b"abc").await.expect("write");
        file.shutdown().await.expect("shutdown");
        drop(file);
        state
            .reserve_upload_bytes(&permit.upload_id, 3)
            .await
            .expect("reserve");
        state
            .store
            .commit_temp(&permit.temp_path, &permit.final_path)
            .await
            .expect("rename");
        state
            .commit_upload(
                &permit.upload_id,
                "a.txt".to_owned(),
                "text/plain".to_owned(),
                false,
                Default::default(),
                None,
            )
            .await
            .expect("commit");
        clock.advance(Duration::from_secs(ROOM_TTL_SECS));
        assert_eq!(
            state.snapshot(&room_id).await.unwrap_err().code(),
            "room_not_found"
        );
        assert!(!state.store.room_dir(&room_id).exists());
        assert_eq!(
            state
                .authenticate_host(Some(&created.host_token))
                .await
                .unwrap_err()
                .code(),
            "invalid_host_token"
        );
    }

    #[tokio::test]
    async fn quotas_and_rate_limits_are_enforced() {
        let limits = Limits {
            max_rooms: 1,
            max_file_size_bytes: 2,
            max_room_storage_bytes: 2,
            max_total_storage_bytes: 2,
            max_text_bytes: 16,
            max_entries_per_room: 2,
            create_rooms_per_hour_per_ip: 1,
            ..Limits::default()
        };
        let (state, _dir, _clock) = test_state(limits);
        let created = state.create_room(ip()).await.expect("create");
        assert_eq!(
            state.create_room(ip()).await.unwrap_err().code(),
            "rate_limited"
        );
        let room_id = state
            .authenticate_room(Some(&created.invite_code), ip())
            .await
            .expect("auth");
        assert_eq!(
            state
                .create_text(&room_id, "abc".to_owned(), Default::default(), None, ip())
                .await
                .unwrap_err()
                .code(),
            "storage_exceeded"
        );
        let permit = state.start_upload(&room_id, ip()).await.expect("upload");
        assert_eq!(
            state
                .reserve_upload_bytes(&permit.upload_id, 3)
                .await
                .unwrap_err()
                .code(),
            "content_too_large"
        );
        state.release_upload(&permit.upload_id);
    }

    #[tokio::test]
    async fn concurrent_upload_permits_are_limited_and_released() {
        let limits = Limits {
            max_concurrent_uploads: 1,
            max_concurrent_uploads_per_room: 1,
            create_rooms_per_hour_per_ip: 10,
            ..Limits::default()
        };
        let (state, _dir, _clock) = test_state(limits);
        let created = state.create_room(ip()).await.expect("create");
        let room_id = state
            .authenticate_room(Some(&created.invite_code), ip())
            .await
            .expect("auth");
        let first = state.start_upload(&room_id, ip()).await.expect("first");
        let error = state
            .start_upload(&room_id, ip())
            .await
            .expect_err("second must be busy");
        assert_eq!(error.code(), "server_busy");
        state
            .reserve_upload_bytes(&first.upload_id, 3)
            .await
            .expect("reserve");
        let status = state.status_snapshot();
        assert_eq!(status.active_uploads, 1);
        assert_eq!(status.storage_reserved_bytes, 3);
        state.release_upload(&first.upload_id);
        let status = state.status_snapshot();
        assert_eq!(status.active_uploads, 0);
        assert_eq!(status.storage_reserved_bytes, 0);
        let second = state.start_upload(&room_id, ip()).await.expect("second");
        state.release_upload(&second.upload_id);
    }

    #[tokio::test]
    async fn close_room_cancels_uploads_and_releases_reservations() {
        let (state, _dir, _clock) = test_state(Limits {
            create_rooms_per_hour_per_ip: 10,
            ..Limits::default()
        });
        let created = state.create_room(ip()).await.expect("create");
        let room_id = state
            .authenticate_room(Some(&created.invite_code), ip())
            .await
            .expect("auth");
        let permit = state.start_upload(&room_id, ip()).await.expect("upload");
        let cancel = permit.cancel.clone();
        state
            .reserve_upload_bytes(&permit.upload_id, 3)
            .await
            .expect("reserve");
        state.close_room(&room_id).await.expect("close");
        assert!(cancel.is_cancelled());
        let status = state.status_snapshot();
        assert_eq!(status.room_count, 0);
        assert_eq!(status.active_uploads, 0);
        assert_eq!(status.storage_reserved_bytes, 0);
        assert_eq!(status.storage_committed_bytes, 0);
    }

    #[tokio::test]
    async fn live_limit_changes_affect_new_writes_only() {
        let (state, _dir, _clock) = test_state(Limits {
            create_rooms_per_hour_per_ip: 10,
            ..Limits::default()
        });
        let created = state.create_room(ip()).await.expect("create");
        let room_id = state
            .authenticate_room(Some(&created.invite_code), ip())
            .await
            .expect("auth");
        state
            .create_text(&room_id, "hello".to_owned(), Default::default(), None, ip())
            .await
            .expect("text");
        state
            .set_limit("max_room_storage_bytes", 1)
            .expect("set limit");
        assert_eq!(
            state
                .create_text(&room_id, "x".to_owned(), Default::default(), None, ip())
                .await
                .unwrap_err()
                .code(),
            "storage_exceeded"
        );
        let snapshot = state.snapshot(&room_id).await.expect("snapshot");
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(state.status_snapshot().limits.max_room_storage_bytes, 1);
        state
            .set_limit("max_room_storage_bytes", 1024)
            .expect("raise limit");
        state
            .create_text(&room_id, "x".to_owned(), Default::default(), None, ip())
            .await
            .expect("new write allowed");
    }

    #[tokio::test]
    async fn failed_creation_does_not_consume_rate_limit() {
        let (state, _dir, _clock) = test_state(Limits {
            max_rooms: 1,
            create_rooms_per_hour_per_ip: 2,
            ..Limits::default()
        });
        let first = state.create_room(ip()).await.expect("first room");
        let first_id = state
            .authenticate_room(Some(&first.invite_code), ip())
            .await
            .expect("auth");
        let error = state.create_room(ip()).await.expect_err("room cap");
        assert_eq!(error.code(), "server_busy");
        state.close_room(&first_id).await.expect("close");

        let second = state.create_room(ip()).await.expect("refunded attempt");
        let second_id = state
            .authenticate_room(Some(&second.invite_code), ip())
            .await
            .expect("auth");
        state.close_room(&second_id).await.expect("close");

        let error = state.create_room(ip()).await.expect_err("rate limited");
        assert_eq!(error.code(), "rate_limited");
    }

    #[tokio::test]
    async fn shutdown_rejects_new_requests_and_cancels_uploads() {
        let (state, _dir, _clock) = test_state(Limits {
            create_rooms_per_hour_per_ip: 10,
            ..Limits::default()
        });
        let created = state.create_room(ip()).await.expect("create");
        let room_id = state
            .authenticate_room(Some(&created.invite_code), ip())
            .await
            .expect("auth");
        let permit = state.start_upload(&room_id, ip()).await.expect("upload");
        let guard = state.try_enter_request().expect("request guard");
        state.begin_shutdown();
        assert!(permit.cancel.is_cancelled());
        assert!(state.try_enter_request().is_none());

        let waiter_state = Arc::clone(&state);
        let waiter = tokio::spawn(async move {
            waiter_state
                .wait_for_requests_to_drain(Duration::from_secs(2))
                .await;
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("drain timeout")
            .expect("join");
        state.release_upload(&permit.upload_id);
    }
}
