use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Instant;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tracing::info;

use crate::context::AppContext;
use crate::error::ApiError;
use crate::http_util::{empty_response, is_api_path, is_api_v1_path};
use crate::net::resolve_client_ip;

const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
const REFERRER_POLICY: HeaderName = HeaderName::from_static("referrer-policy");

#[derive(Debug, Clone, Copy)]
pub struct ClientIp(pub IpAddr);

pub async fn request_middleware(
    State(ctx): State<AppContext>,
    mut request: Request,
    next: Next,
) -> Response {
    let started = Instant::now();
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let forwarded_for = request
        .headers()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok());
    let client_ip = resolve_client_ip(peer, forwarded_for, &ctx.state.config.trusted_proxies);
    request.extensions_mut().insert(ClientIp(client_ip));

    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let is_api = is_api_path(&path);
    let is_cors = is_api_v1_path(&path);
    let request_guard = ctx.state.try_enter_request();
    let shutting_down = request_guard.is_none();

    let is_preflight = is_cors && method == Method::OPTIONS && origin.is_some();
    let mut response = if shutting_down {
        if is_api {
            ApiError::server_busy(1).into_response()
        } else {
            let mut response = empty_response(StatusCode::SERVICE_UNAVAILABLE);
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
    } else if is_preflight {
        let mut response = empty_response(StatusCode::NO_CONTENT);
        if let Some(origin) = origin.as_deref() {
            apply_preflight_cors(&ctx, &mut response, origin);
        }
        response
    } else {
        next.run(request).await
    };

    if is_api {
        response = normalize_api_error(response);
        if is_cors
            && let Some(origin) = origin.as_deref()
            && !is_preflight
        {
            apply_actual_cors(&ctx, &mut response, origin);
        }
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    let headers = response.headers_mut();
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));

    let status = response.status().as_u16();
    let bytes = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    let duration_ms = started.elapsed().as_millis() as u64;
    info!(
        target: "access",
        source_ip = %client_ip,
        method = %method,
        path = %path,
        status,
        duration_ms,
        bytes,
        "request"
    );
    drop(request_guard);
    response
}

fn origin_allowed(ctx: &AppContext, origin: &str) -> bool {
    ctx.state
        .config
        .cors_origins
        .iter()
        .any(|allowed| allowed == origin)
}

fn apply_preflight_cors(ctx: &AppContext, response: &mut Response, origin: &str) {
    if !origin_allowed(ctx, origin) {
        return;
    }
    let Ok(origin_value) = HeaderValue::from_str(origin) else {
        return;
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_value);
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("X-Room-Code, X-Host-Token, Content-Type"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
}

fn apply_actual_cors(ctx: &AppContext, response: &mut Response, origin: &str) {
    if !origin_allowed(ctx, origin) {
        return;
    }
    let Ok(origin_value) = HeaderValue::from_str(origin) else {
        return;
    };
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_value);
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Disposition, Retry-After"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
}

fn normalize_api_error(response: Response) -> Response {
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if is_json {
        return response;
    }
    let allow = response.headers().get(header::ALLOW).cloned();
    let retry_after = response.headers().get(header::RETRY_AFTER).cloned();
    let error = match status {
        StatusCode::BAD_REQUEST => ApiError::invalid_request("Malformed request"),
        StatusCode::NOT_FOUND => ApiError::not_found(),
        StatusCode::METHOD_NOT_ALLOWED => ApiError::method_not_allowed(),
        StatusCode::PAYLOAD_TOO_LARGE => ApiError::content_too_large("Request body too large"),
        StatusCode::UNSUPPORTED_MEDIA_TYPE => ApiError::unsupported_media_type(),
        StatusCode::TOO_MANY_REQUESTS => ApiError::rate_limited(1),
        StatusCode::SERVICE_UNAVAILABLE => ApiError::server_busy(1),
        StatusCode::INSUFFICIENT_STORAGE => ApiError::storage_exceeded("Insufficient storage"),
        _ if status.is_client_error() => ApiError::invalid_request("Invalid request"),
        _ => ApiError::internal_error(),
    };
    let mut replacement = error.into_response();
    if let Some(value) = allow {
        replacement.headers_mut().insert(header::ALLOW, value);
    }
    if let Some(value) = retry_after {
        replacement.headers_mut().insert(header::RETRY_AFTER, value);
    }
    replacement
}
