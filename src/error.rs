use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// An error that can be returned from an API handler.
///
/// Internal details are logged by the producer; this type only carries the
/// stable code and user-facing message.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retry_after: Option<u64>,
}

impl ApiError {
    fn new(
        status: StatusCode,
        code: &'static str,
        message: impl Into<String>,
        retry_after: Option<u64>,
    ) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after,
        }
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message, None)
    }

    pub fn invalid_host_token() -> Self {
        Self::new(
            StatusCode::FORBIDDEN,
            "invalid_host_token",
            "Invalid host token",
            None,
        )
    }

    pub fn room_not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "room_not_found",
            "Room not found or already closed",
            None,
        )
    }

    pub fn entry_not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "entry_not_found",
            "Entry not found or already deleted",
            None,
        )
    }

    pub fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "Endpoint not found",
            None,
        )
    }

    pub fn method_not_allowed() -> Self {
        Self::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "Method not allowed",
            None,
        )
    }

    pub fn content_too_large(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "content_too_large",
            message,
            None,
        )
    }

    pub fn unsupported_media_type() -> Self {
        Self::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "Unsupported Content-Type",
            None,
        )
    }

    pub fn rate_limited(retry_after: u64) -> Self {
        Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many requests, please try again later",
            Some(retry_after.max(1)),
        )
    }

    pub fn server_busy(retry_after: u64) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_busy",
            "Server is temporarily unavailable, please try again later",
            Some(retry_after.max(1)),
        )
    }

    pub fn storage_exceeded(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::INSUFFICIENT_STORAGE,
            "storage_exceeded",
            message,
            None,
        )
    }

    pub fn internal_error() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Internal server error",
            None,
        )
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn retry_after(&self) -> Option<u64> {
        self.retry_after
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let payload = serde_json::json!({
            "error": {
                "code": self.code,
                "message": self.message,
            }
        });
        let body = serde_json::to_vec(&payload).unwrap_or_else(|_| {
            "{\"error\":{\"code\":\"internal_error\",\"message\":\"Internal server error\"}}"
                .as_bytes()
                .to_vec()
        });
        let length = body.len();
        let mut response = Response::new(Body::from(body));
        *response.status_mut() = self.status;
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
            headers.insert(header::CONTENT_LENGTH, value);
        }
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if let Some(retry_after) = self.retry_after
            && let Ok(value) = HeaderValue::from_str(&retry_after.to_string())
        {
            headers.insert(header::RETRY_AFTER, value);
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn error_response_has_contract_shape_and_headers() {
        let response = ApiError::rate_limited(7).into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "7");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = to_bytes(response.into_body(), 4096).await.expect("body");
        let value: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(value["error"]["code"], "rate_limited");
        assert_eq!(
            value["error"]["message"],
            "Too many requests, please try again later"
        );
    }

    #[test]
    fn fixed_error_messages_are_english_fallbacks() {
        let cases = [
            (ApiError::invalid_host_token(), "Invalid host token"),
            (
                ApiError::room_not_found(),
                "Room not found or already closed",
            ),
            (
                ApiError::entry_not_found(),
                "Entry not found or already deleted",
            ),
            (ApiError::not_found(), "Endpoint not found"),
            (ApiError::method_not_allowed(), "Method not allowed"),
            (
                ApiError::unsupported_media_type(),
                "Unsupported Content-Type",
            ),
            (
                ApiError::rate_limited(1),
                "Too many requests, please try again later",
            ),
            (
                ApiError::server_busy(1),
                "Server is temporarily unavailable, please try again later",
            ),
            (ApiError::internal_error(), "Internal server error"),
        ];
        for (error, expected) in cases {
            assert_eq!(error.message(), expected);
        }
    }
}
