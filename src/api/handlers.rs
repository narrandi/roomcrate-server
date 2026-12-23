use std::io;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::extract::{Extension, Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use futures_util::TryStreamExt;
use multer::{Constraints, Field, Multipart, SizeLimit};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::auth::normalize_invite_code;
use crate::context::AppContext;
use crate::error::ApiError;
use crate::http_util::{empty_response, json_response};
use crate::model::{Entry, EntryContent};
use crate::state::{AppState, UploadGuard};
use crate::store::is_storage_full;
use crate::validation::{
    FilenameError, LabelError, TextError, content_disposition, normalize_label, sanitize_filename,
    sniff_file_type, validate_text,
};

use super::middleware::ClientIp;

const MAX_TEXT_BODY_BYTES: usize = 128 * 1024;
const MAX_MULTIPART_PARTS: usize = 16;
const MAX_LABEL_FIELD_BYTES: usize = 4 * 1024;
const MAX_SNIFF_BYTES: usize = 8 * 1024;
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const UPLOAD_TOTAL_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Deserialize)]
struct TextRequest {
    text: String,
    #[serde(default)]
    sender_label: Option<String>,
}

pub async fn create_room(
    State(ctx): State<AppContext>,
    Extension(client): Extension<ClientIp>,
) -> Result<Response, ApiError> {
    let created = ctx.state.create_room(client.0).await?;
    Ok(json_response(StatusCode::CREATED, &created))
}

pub async fn snapshot(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    Extension(client): Extension<ClientIp>,
) -> Result<Response, ApiError> {
    let code = header_value(&headers, "x-room-code");
    let room_id = ctx.state.authenticate_room(code, client.0).await?;
    let snapshot = ctx.state.snapshot(&room_id).await?;
    Ok(json_response(StatusCode::OK, &snapshot))
}

pub async fn send_text(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    Extension(client): Extension<ClientIp>,
    body: Body,
) -> Result<Response, ApiError> {
    let code = header_value(&headers, "x-room-code");
    let room_id = ctx.state.authenticate_room(code, client.0).await?;
    require_json(&headers)?;
    let bytes = tokio::time::timeout(BODY_READ_TIMEOUT, to_bytes(body, MAX_TEXT_BODY_BYTES))
        .await
        .map_err(|_| ApiError::invalid_request("Request body read timed out"))?
        .map_err(|_| ApiError::content_too_large("Request body too large"))?;
    let request: TextRequest = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::invalid_request("Request body is not valid JSON"))?;
    let limits = ctx.state.limits();
    validate_text(&request.text, limits.max_text_bytes).map_err(|error| match error {
        TextError::Empty => ApiError::invalid_request("Text must not be empty"),
        TextError::TooLarge => ApiError::content_too_large("Text exceeds the maximum length"),
    })?;
    let label = normalize_label(request.sender_label.as_deref(), limits.max_label_chars)
        .map_err(label_error)?;
    let entry = ctx
        .state
        .create_text(&room_id, request.text, label, client.0)
        .await?;
    Ok(json_response(
        StatusCode::CREATED,
        &serde_json::json!({ "entry": entry.to_view() }),
    ))
}

pub async fn upload_file(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
    Extension(client): Extension<ClientIp>,
    body: Body,
) -> Result<Response, ApiError> {
    let code = header_value(&headers, "x-room-code");
    let room_id = ctx.state.authenticate_room(code, client.0).await?;
    let boundary = multipart_boundary(&headers)?;
    let limits = ctx.state.limits();
    let permit = ctx.state.start_upload(&room_id, client.0).await?;
    let mut guard = UploadGuard::new(ctx.state.clone(), permit);
    let result = match tokio::time::timeout(
        UPLOAD_TOTAL_TIMEOUT,
        process_multipart(ctx.state.as_ref(), &mut guard, boundary, body, &limits),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(ApiError::invalid_request("Upload timed out")),
    };
    match result {
        Ok(entry) => Ok(json_response(
            StatusCode::CREATED,
            &serde_json::json!({ "entry": entry.to_view() }),
        )),
        Err(error) => {
            guard.abort().await;
            Err(error)
        }
    }
}

async fn process_multipart(
    state: &AppState,
    guard: &mut UploadGuard,
    boundary: String,
    body: Body,
    limits: &crate::config::Limits,
) -> Result<Entry, ApiError> {
    let upload_id = guard.upload_id().to_owned();
    let cancel = guard.cancel_token();
    let final_path = guard
        .final_path()
        .ok_or_else(ApiError::internal_error)?
        .to_owned();
    let max_total = limits.max_file_size_bytes.saturating_add(64 * 1024);

    let stream = body
        .into_data_stream()
        .map_err(|error| io::Error::other(error.to_string()));
    let constraints = Constraints::new().size_limit(
        SizeLimit::new()
            .whole_stream(max_total)
            .per_field(limits.max_file_size_bytes)
            .for_field("sender_label", MAX_LABEL_FIELD_BYTES as u64),
    );
    let mut multipart = Multipart::with_constraints(stream, boundary, constraints);

    let mut file_seen = false;
    let mut file_name: Option<String> = None;
    let mut label_bytes: Option<Vec<u8>> = None;
    let mut field_count = 0_usize;
    let mut total_bytes = 0_u64;
    let mut sniff_bytes = Vec::with_capacity(MAX_SNIFF_BYTES);

    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ApiError::room_not_found()),
            result = tokio::time::timeout(UPLOAD_IDLE_TIMEOUT, multipart.next_field()) => result,
        };
        let mut field = match next {
            Ok(Ok(Some(field))) => field,
            Ok(Ok(None)) => break,
            Ok(Err(error)) => return Err(multipart_error(error)),
            Err(_) => return Err(ApiError::invalid_request("Upload timed out")),
        };
        field_count += 1;
        if field_count > MAX_MULTIPART_PARTS {
            return Err(ApiError::content_too_large("Too many multipart fields"));
        }
        let name = field.name().map(str::to_owned);
        let filename = field.file_name().map(str::to_owned);

        match name.as_deref() {
            Some("file") => {
                if file_seen {
                    return Err(ApiError::invalid_request("Only one file field is allowed"));
                }
                let Some(raw_name) = filename else {
                    return Err(ApiError::invalid_request(
                        "file field is missing a filename",
                    ));
                };
                if raw_name.is_empty() {
                    return Err(ApiError::invalid_request(
                        "file field is missing a filename",
                    ));
                }
                let clean_name = sanitize_filename(&raw_name, limits.max_filename_chars)
                    .map_err(filename_error)?;
                let (mut file, _temp_path) = state
                    .store
                    .create_temp_file(&upload_id)
                    .await
                    .map_err(|error| {
                        if is_storage_full(&error) {
                            ApiError::storage_exceeded("Insufficient disk space")
                        } else {
                            error!(%error, "failed to create upload temp file");
                            ApiError::internal_error()
                        }
                    })?;
                file_seen = true;
                file_name = Some(clean_name);
                while let Some(chunk) = next_chunk(&mut field, &cancel).await? {
                    let length = chunk.len() as u64;
                    total_bytes = total_bytes.saturating_add(length);
                    if total_bytes > max_total {
                        return Err(ApiError::content_too_large("Request body too large"));
                    }
                    state.reserve_upload_bytes(&upload_id, length).await?;
                    if let Err(error) = file.write_all(&chunk).await {
                        return Err(write_error(error));
                    }
                    if sniff_bytes.len() < MAX_SNIFF_BYTES {
                        let take = (MAX_SNIFF_BYTES - sniff_bytes.len()).min(chunk.len());
                        sniff_bytes.extend_from_slice(&chunk[..take]);
                    }
                }
                if let Err(error) = file.flush().await {
                    return Err(write_error(error));
                }
            }
            Some("sender_label") => {
                if filename.is_some() {
                    return Err(ApiError::invalid_request(
                        "sender_label must be a text field",
                    ));
                }
                if label_bytes.is_some() {
                    return Err(ApiError::invalid_request("Duplicate sender_label field"));
                }
                let mut label = Vec::new();
                while let Some(chunk) = next_chunk(&mut field, &cancel).await? {
                    let length = chunk.len() as u64;
                    total_bytes = total_bytes.saturating_add(length);
                    if total_bytes > max_total {
                        return Err(ApiError::content_too_large("Request body too large"));
                    }
                    if label.len().saturating_add(chunk.len()) > MAX_LABEL_FIELD_BYTES {
                        return Err(ApiError::content_too_large(
                            "sender_label field is too large",
                        ));
                    }
                    label.extend_from_slice(&chunk);
                }
                label_bytes = Some(label);
            }
            _ => {
                while let Some(chunk) = next_chunk(&mut field, &cancel).await? {
                    total_bytes = total_bytes.saturating_add(chunk.len() as u64);
                    if total_bytes > max_total {
                        return Err(ApiError::content_too_large("Request body too large"));
                    }
                }
            }
        }
    }

    if !file_seen {
        return Err(ApiError::invalid_request("Missing file field"));
    }
    let Some(key) = file_name else {
        return Err(ApiError::invalid_request("Missing file field"));
    };
    let label = match label_bytes {
        Some(bytes) => {
            let value = String::from_utf8(bytes)
                .map_err(|_| ApiError::invalid_request("sender_label is not valid UTF-8"))?;
            normalize_label(Some(&value), limits.max_label_chars).map_err(label_error)?
        }
        None => None,
    };
    let (mime, previewable) = sniff_file_type(&sniff_bytes);
    let temp_path = guard
        .temp_path()
        .ok_or_else(ApiError::internal_error)?
        .to_owned();
    match state.store.commit_temp(&temp_path, &final_path).await {
        Ok(()) => guard.mark_renamed(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ApiError::room_not_found());
        }
        Err(error) if is_storage_full(&error) => {
            return Err(ApiError::storage_exceeded("Insufficient disk space"));
        }
        Err(error) => {
            error!(%error, "failed to commit upload temp file");
            return Err(ApiError::internal_error());
        }
    }
    let entry = state
        .commit_upload(&upload_id, key, mime, previewable, label)
        .await?;
    guard.mark_committed();
    Ok(entry)
}

async fn next_chunk(
    field: &mut Field<'_>,
    cancel: &CancellationToken,
) -> Result<Option<Bytes>, ApiError> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(ApiError::room_not_found()),
        result = tokio::time::timeout(UPLOAD_IDLE_TIMEOUT, field.chunk()) => {
            match result {
                Ok(Ok(chunk)) => Ok(chunk),
                Ok(Err(error)) => Err(multipart_error(error)),
                Err(_) => Err(ApiError::invalid_request("Upload timed out")),
            }
        }
    }
}

pub async fn download_file(
    State(ctx): State<AppContext>,
    Path(entry_id): Path<String>,
    headers: HeaderMap,
    RawQuery(raw_query): RawQuery,
    Extension(client): Extension<ClientIp>,
) -> Result<Response, ApiError> {
    let code = file_code(&headers, raw_query.as_deref())?;
    let room_id = ctx
        .state
        .authenticate_room(code.as_deref(), client.0)
        .await?;
    let (path, entry) = ctx.state.find_download(&room_id, &entry_id).await?;
    let EntryContent::File(file) = &entry.content else {
        return Err(ApiError::entry_not_found());
    };
    let file_handle = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ApiError::entry_not_found());
        }
        Err(error) => {
            error!(path = %path.display(), %error, "failed to open download file");
            return Err(ApiError::internal_error());
        }
    };
    let content_type = if file.previewable {
        file.mime.as_str()
    } else {
        "application/octet-stream"
    };
    let disposition = HeaderValue::from_str(&content_disposition(&file.name, file.previewable))
        .map_err(|_| ApiError::internal_error())?;
    let content_length =
        HeaderValue::from_str(&file.size.to_string()).map_err(|_| ApiError::internal_error())?;
    let mut response = Response::new(Body::from_stream(ReaderStream::new(file_handle)));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(header::CONTENT_LENGTH, content_length);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub async fn delete_entry(
    State(ctx): State<AppContext>,
    Path(entry_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let token = header_value(&headers, "x-host-token");
    let room_id = ctx.state.authenticate_host(token).await?;
    ctx.state.delete_entry(&room_id, &entry_id).await?;
    Ok(empty_response(StatusCode::NO_CONTENT))
}

pub async fn close_room(
    State(ctx): State<AppContext>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let token = header_value(&headers, "x-host-token");
    let room_id = ctx.state.authenticate_host(token).await?;
    ctx.state.close_room(&room_id).await?;
    Ok(empty_response(StatusCode::NO_CONTENT))
}

pub async fn api_not_found() -> ApiError {
    ApiError::not_found()
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn require_json(headers: &HeaderMap) -> Result<(), ApiError> {
    let value = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(ApiError::unsupported_media_type)?;
    let media = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media == "application/json" {
        Ok(())
    } else {
        Err(ApiError::unsupported_media_type())
    }
}

fn multipart_boundary(headers: &HeaderMap) -> Result<String, ApiError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(ApiError::unsupported_media_type)?;
    multer::parse_boundary(content_type).map_err(|_| ApiError::unsupported_media_type())
}

fn file_code(headers: &HeaderMap, raw_query: Option<&str>) -> Result<Option<String>, ApiError> {
    let header = header_value(headers, "x-room-code").map(str::to_owned);
    let query = parse_code_query(raw_query)?;
    match (header, query) {
        (Some(header), Some(query)) => {
            match (
                normalize_invite_code(&header),
                normalize_invite_code(&query),
            ) {
                (Some(left), Some(right)) if left == right => Ok(Some(header)),
                (Some(_), Some(_)) => Err(ApiError::invalid_request(
                    "File authentication credentials do not match",
                )),
                (None, None) if header.trim().eq_ignore_ascii_case(query.trim()) => {
                    Ok(Some(header))
                }
                _ => Err(ApiError::invalid_request(
                    "File authentication credentials do not match",
                )),
            }
        }
        (Some(header), None) => Ok(Some(header)),
        (None, Some(query)) => Ok(Some(query)),
        (None, None) => Ok(None),
    }
}

fn parse_code_query(raw_query: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw_query) = raw_query else {
        return Ok(None);
    };
    let mut values = url::form_urlencoded::parse(raw_query.as_bytes())
        .filter_map(|(key, value)| (key == "code").then(|| value.into_owned()));
    let first = values.next();
    if values.next().is_some() {
        return Err(ApiError::invalid_request("Duplicate code query parameter"));
    }
    Ok(first)
}

fn label_error(_error: LabelError) -> ApiError {
    ApiError::invalid_request("Invalid sender_label")
}

fn filename_error(_error: FilenameError) -> ApiError {
    ApiError::invalid_request("Filename is too long")
}

fn write_error(error: io::Error) -> ApiError {
    if is_storage_full(&error) {
        ApiError::storage_exceeded("Insufficient disk space")
    } else {
        error!(%error, "upload write failed");
        ApiError::internal_error()
    }
}

fn multipart_error(error: multer::Error) -> ApiError {
    match error {
        multer::Error::StreamSizeExceeded { .. } | multer::Error::FieldSizeExceeded { .. } => {
            ApiError::content_too_large("Multipart request exceeds the size limit")
        }
        _ => ApiError::invalid_request("Malformed multipart request"),
    }
}
