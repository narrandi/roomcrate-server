mod common;

use std::time::Duration;

use common::{Options, TestServer, admin_request, create_room, start_server};
use reqwest::Response;
use reqwest::multipart::{Form, Part};
use roomcrate::admin::AdminRequest;
use roomcrate::config::Limits;
use serde_json::{Value, json};

async fn error_code(response: Response) -> (u16, String, Value) {
    let status = response.status().as_u16();
    let value: Value = response.json().await.expect("error json");
    let code = value["error"]["code"]
        .as_str()
        .expect("error code")
        .to_owned();
    (status, code, value)
}

async fn send_text(server: &TestServer, code: &str, body: Value) -> Response {
    server
        .client
        .post(server.url("/api/v1/room/text"))
        .header("X-Room-Code", code)
        .json(&body)
        .send()
        .await
        .expect("send text")
}

async fn upload_bytes(
    server: &TestServer,
    code: &str,
    file_name: &str,
    bytes: Vec<u8>,
    label: Option<&str>,
) -> Response {
    let mut form = Form::new().part("file", Part::bytes(bytes).file_name(file_name.to_owned()));
    if let Some(label) = label {
        form = form.text("sender_label", label.to_owned());
    }
    server
        .client
        .post(server.url("/api/v1/room/files"))
        .header("X-Room-Code", code)
        .multipart(form)
        .send()
        .await
        .expect("upload")
}

#[tokio::test]
async fn room_flow_and_sequence_gaps() {
    let server = start_server(Options::default()).await;
    let (code, host_token) = create_room(&server).await;
    assert_eq!(code.len(), 6);
    assert_eq!(host_token.len(), 43);

    let snapshot = server
        .client
        .get(server.url("/api/v1/room/entries"))
        .header("X-Room-Code", code.to_lowercase())
        .send()
        .await
        .expect("snapshot");
    assert_eq!(snapshot.status(), 200);
    let body: Value = snapshot.json().await.expect("json");
    assert_eq!(body["entries"], json!([]));
    assert!(
        body["room"]["created_at"]
            .as_str()
            .expect("created")
            .ends_with('Z')
    );

    let first = send_text(
        &server,
        &code,
        json!({"text": "hello\nworld", "sender_label": "  Alice  "}),
    )
    .await;
    assert_eq!(first.status(), 201);
    let first: Value = first.json().await.expect("json");
    assert_eq!(first["entry"]["seq"], 1);
    assert_eq!(first["entry"]["kind"], "text");
    assert_eq!(first["entry"]["text"], "hello\nworld");
    assert_eq!(first["entry"]["sender_label"], "Alice");
    assert_eq!(first["entry"]["source_ip"], "127.0.0.1");
    let first_id = first["entry"]["id"].as_str().expect("id").to_owned();

    let second = send_text(
        &server,
        &code,
        json!({"text": "second", "sender_label": null}),
    )
    .await;
    assert_eq!(second.status(), 201);
    let second: Value = second.json().await.expect("json");
    assert_eq!(second["entry"]["seq"], 2);
    assert!(second["entry"]["sender_label"].is_null());

    let deleted = server
        .client
        .delete(server.url(&format!("/api/v1/room/entries/{first_id}")))
        .header("X-Host-Token", &host_token)
        .send()
        .await
        .expect("delete");
    assert_eq!(deleted.status(), 204);

    let snapshot = server
        .client
        .get(server.url("/api/v1/room/entries"))
        .header("X-Room-Code", &code)
        .send()
        .await
        .expect("snapshot");
    let body: Value = snapshot.json().await.expect("json");
    assert_eq!(body["entries"].as_array().expect("entries").len(), 1);
    assert_eq!(body["entries"][0]["seq"], 2);

    let closed = server
        .client
        .post(server.url("/api/v1/room/close"))
        .header("X-Host-Token", &host_token)
        .send()
        .await
        .expect("close");
    assert_eq!(closed.status(), 204);
    let (status, code_name, _) = error_code(
        server
            .client
            .get(server.url("/api/v1/room/entries"))
            .header("X-Room-Code", &code)
            .send()
            .await
            .expect("snapshot after close"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(code_name, "room_not_found");
    let (status, code_name, _) = error_code(
        server
            .client
            .post(server.url("/api/v1/room/close"))
            .header("X-Host-Token", &host_token)
            .send()
            .await
            .expect("close again"),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(code_name, "invalid_host_token");
}

#[tokio::test]
async fn auth_errors_and_request_validation() {
    let server = start_server(Options::default()).await;
    let (code, host_token) = create_room(&server).await;

    for request in [
        server.client.get(server.url("/api/v1/room/entries")),
        server
            .client
            .get(server.url("/api/v1/room/entries"))
            .header("X-Room-Code", "ABC"),
        server
            .client
            .get(server.url("/api/v1/room/entries"))
            .header("X-Room-Code", "ZZZZZZ"),
    ] {
        let (status, error, _) = error_code(request.send().await.expect("response")).await;
        assert_eq!(status, 404);
        assert_eq!(error, "room_not_found");
    }

    // Query parameters are not a credential on endpoints other than file GET.
    let (status, error, _) = error_code(
        server
            .client
            .get(server.url(&format!("/api/v1/room/entries?code={code}")))
            .send()
            .await
            .expect("response"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(error, "room_not_found");

    // Authentication runs before body/media validation.
    let response = server
        .client
        .post(server.url("/api/v1/room/text"))
        .header("X-Room-Code", "ZZZZZZ")
        .header("Content-Type", "text/plain")
        .body("not json")
        .send()
        .await
        .expect("response");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 404);
    assert_eq!(error, "room_not_found");

    let response = server
        .client
        .post(server.url("/api/v1/room/text"))
        .header("X-Room-Code", &code)
        .header("Content-Type", "text/plain")
        .body("not json")
        .send()
        .await
        .expect("response");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 415);
    assert_eq!(error, "unsupported_media_type");

    let response = server
        .client
        .post(server.url("/api/v1/room/text"))
        .header("X-Room-Code", &code)
        .header("Content-Type", "application/json")
        .body("{not json")
        .send()
        .await
        .expect("response");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 400);
    assert_eq!(error, "invalid_request");

    // Unknown fields are ignored; duplicate known JSON fields are rejected.
    let response = send_text(
        &server,
        &code,
        json!({"text": "ok", "sender_label": "x", "extra": true}),
    )
    .await;
    assert_eq!(response.status(), 201);
    let response = server
        .client
        .post(server.url("/api/v1/room/text"))
        .header("X-Room-Code", &code)
        .header("Content-Type", "application/json")
        .body(r#"{"text":"a","text":"b"}"#)
        .send()
        .await
        .expect("response");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 400);
    assert_eq!(error, "invalid_request");

    // Host token failures are 403 regardless of the request body.
    let (status, error, _) = error_code(
        server
            .client
            .post(server.url("/api/v1/room/close"))
            .send()
            .await
            .expect("response"),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(error, "invalid_host_token");
    let (status, error, _) = error_code(
        server
            .client
            .delete(server.url("/api/v1/room/entries/e_missing"))
            .header("X-Host-Token", "wrong")
            .send()
            .await
            .expect("response"),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(error, "invalid_host_token");
    let (status, error, _) = error_code(
        server
            .client
            .delete(server.url("/api/v1/room/entries/e_missing"))
            .header("X-Host-Token", &host_token)
            .send()
            .await
            .expect("response"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(error, "entry_not_found");

    // Method and route errors use the JSON envelope and preserve Allow.
    let response = server
        .client
        .put(server.url("/api/v1/room/entries"))
        .header("X-Room-Code", &code)
        .send()
        .await
        .expect("response");
    assert_eq!(response.status(), 405);
    assert!(
        response
            .headers()
            .get("allow")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.contains("GET"))
    );
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 405);
    assert_eq!(error, "method_not_allowed");

    let (status, error, _) = error_code(
        server
            .client
            .get(server.url("/api/v1/unknown"))
            .send()
            .await
            .expect("response"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(error, "not_found");

    // HEAD is not part of the API contract even though GET routes exist.
    let response = server
        .client
        .head(server.url("/api/v1/room/entries"))
        .header("X-Room-Code", &code)
        .send()
        .await
        .expect("head");
    assert_eq!(response.status(), 405);
    assert_eq!(
        response
            .headers()
            .get("allow")
            .and_then(|value| value.to_str().ok()),
        Some("GET")
    );

    // Duplicate file credentials in the query are rejected before lookup.
    let response = server
        .client
        .get(server.url("/api/v1/files/e_missing?code=AAAAAA&code=BBBBBB"))
        .send()
        .await
        .expect("duplicate query");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 400);
    assert_eq!(error, "invalid_request");
}

#[tokio::test]
async fn text_validation_rules() {
    let server = start_server(Options::default()).await;
    let (code, _) = create_room(&server).await;

    for body in [
        json!({"text": ""}),
        json!({"text": "   \n"}),
        json!({"text": "ok", "sender_label": "a\nb"}),
        json!({"text": "ok", "sender_label": "123456789012345678901234567890123"}),
        json!({"text": "ok", "sender_label": 123}),
        json!({"text": "ok", "sender_label": "a\u{2028}b"}),
        json!({}),
    ] {
        let (status, error, _) = error_code(send_text(&server, &code, body).await).await;
        assert_eq!(status, 400, "body: {error}");
        assert_eq!(error, "invalid_request");
    }

    let long_text = "a".repeat(16 * 1024 + 1);
    let (status, error, _) =
        error_code(send_text(&server, &code, json!({"text": long_text})).await).await;
    assert_eq!(status, 413);
    assert_eq!(error, "content_too_large");

    // The stored text is not trimmed or normalized.
    let response = send_text(&server, &code, json!({"text": "  keep me  "})).await;
    assert_eq!(response.status(), 201);
    let value: Value = response.json().await.expect("json");
    assert_eq!(value["entry"]["text"], "  keep me  ");
}

#[tokio::test]
async fn per_ip_creation_and_guess_limits() {
    let server = start_server(Options {
        manual_clock: true,
        limits: Limits {
            create_rooms_per_hour_per_ip: 3,
            guess_failures_per_minute_per_ip: 5,
            guess_cooldown_seconds: 60,
            ..Limits::default()
        },
        ..Options::default()
    })
    .await;
    let (code, _) = create_room(&server).await;
    let _ = create_room(&server).await;
    let _ = create_room(&server).await;
    let response = server
        .client
        .post(server.url("/api/v1/rooms"))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), 429);
    assert!(response.headers().get("retry-after").is_some());
    let (_, error, _) = error_code(response).await;
    assert_eq!(error, "rate_limited");

    for _ in 0..5 {
        let response = server
            .client
            .get(server.url("/api/v1/room/entries"))
            .header("X-Room-Code", "ZZZZZZ")
            .send()
            .await
            .expect("guess");
        let (status, error, _) = error_code(response).await;
        assert_eq!(status, 404);
        assert_eq!(error, "room_not_found");
    }
    let response = server
        .client
        .get(server.url("/api/v1/room/entries"))
        .header("X-Room-Code", &code)
        .send()
        .await
        .expect("guess");
    assert_eq!(response.status(), 429);
    assert_eq!(
        response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok()),
        Some("60")
    );
    let (_, error, _) = error_code(response).await;
    assert_eq!(error, "rate_limited");

    server
        .manual_clock
        .as_ref()
        .expect("manual clock")
        .advance(Duration::from_secs(60));
    let response = server
        .client
        .get(server.url("/api/v1/room/entries"))
        .header("X-Room-Code", &code)
        .send()
        .await
        .expect("snapshot");
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn quota_and_capacity_errors() {
    let limits = Limits {
        max_rooms: 1,
        max_file_size_bytes: 2,
        max_room_storage_bytes: 2,
        max_total_storage_bytes: 2,
        max_entries_per_room: 2,
        max_text_bytes: 16,
        create_rooms_per_hour_per_ip: 10,
        ..Limits::default()
    };
    let server = start_server(Options {
        limits,
        ..Options::default()
    })
    .await;
    let (code, _) = create_room(&server).await;
    let response = server
        .client
        .post(server.url("/api/v1/rooms"))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), 503);
    assert!(response.headers().get("retry-after").is_some());
    let (_, error, _) = error_code(response).await;
    assert_eq!(error, "server_busy");

    let response = send_text(&server, &code, json!({"text": "abc"})).await;
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 507);
    assert_eq!(error, "storage_exceeded");

    let response = upload_bytes(&server, &code, "big.bin", vec![b'x'; 3], None).await;
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 413);
    assert_eq!(error, "content_too_large");

    let status = admin_request(&server, &AdminRequest::Status).await;
    let data = status.data.expect("data");
    assert_eq!(data["storage_reserved_bytes"], 0);
    assert_eq!(data["active_uploads"], 0);
}

#[tokio::test]
async fn file_upload_download_preview_and_multipart_rules() {
    let server = start_server(Options::default()).await;
    let (code, host_token) = create_room(&server).await;

    let png = b"\x89PNG\r\n\x1a\nrest-of-image".to_vec();
    let response = upload_bytes(
        &server,
        &code,
        "C:\\fakepath\\pic.png",
        png.clone(),
        Some("  Bob  "),
    )
    .await;
    assert_eq!(response.status(), 201);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["entry"]["kind"], "file");
    assert_eq!(body["entry"]["sender_label"], "Bob");
    assert_eq!(body["entry"]["file"]["name"], "pic.png");
    assert_eq!(body["entry"]["file"]["mime"], "image/png");
    assert_eq!(body["entry"]["file"]["previewable"], true);
    let url = body["entry"]["file"]["url"]
        .as_str()
        .expect("url")
        .to_owned();
    let entry_id = body["entry"]["id"].as_str().expect("id").to_owned();

    let response = server
        .client
        .get(server.url(&format!("{url}?code={}", code.to_lowercase())))
        .send()
        .await
        .expect("download");
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert!(
        response.headers()["content-disposition"]
            .to_str()
            .expect("disposition")
            .starts_with("inline;")
    );
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        response.bytes().await.expect("bytes").as_ref(),
        png.as_slice()
    );

    // Header and query must agree when both are supplied.
    let response = server
        .client
        .get(server.url(&format!("{url}?code=AAAAAA")))
        .header("X-Room-Code", &code)
        .send()
        .await
        .expect("download");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 400);
    assert_eq!(error, "invalid_request");
    let response = server
        .client
        .get(server.url(&format!("{url}?code={}", code.to_lowercase())))
        .header("X-Room-Code", &code)
        .send()
        .await
        .expect("download");
    assert_eq!(response.status(), 200);
    let _ = response.bytes().await.expect("bytes");
    let (status, error, _) = error_code(
        server
            .client
            .get(server.url(&url))
            .send()
            .await
            .expect("download"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(error, "room_not_found");

    // Non-preview files always download as attachments with an opaque type.
    let html = b"<!doctype html><script>alert(1)</script>".to_vec();
    let response = upload_bytes(&server, &code, "page.html", html, None).await;
    assert_eq!(response.status(), 201);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["entry"]["file"]["previewable"], false);
    let html_url = body["entry"]["file"]["url"].as_str().expect("url");
    let response = server
        .client
        .get(server.url(&format!("{html_url}?code={code}")))
        .send()
        .await
        .expect("download");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert!(
        response.headers()["content-disposition"]
            .to_str()
            .expect("disposition")
            .starts_with("attachment;")
    );
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    let _ = response.bytes().await.expect("bytes");

    // Zero-byte files are allowed.
    let response = upload_bytes(&server, &code, "empty.bin", Vec::new(), None).await;
    assert_eq!(response.status(), 201);
    let body: Value = response.json().await.expect("json");
    assert_eq!(body["entry"]["file"]["size"], 0);
    assert_eq!(body["entry"]["file"]["previewable"], false);
    assert_eq!(body["entry"]["file"]["mime"], "application/octet-stream");

    // Multipart structural errors.
    let response = server
        .client
        .post(server.url("/api/v1/room/files"))
        .header("X-Room-Code", &code)
        .multipart(Form::new().text("sender_label", "no file"))
        .send()
        .await
        .expect("upload");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 400);
    assert_eq!(error, "invalid_request");

    let duplicate_files = Form::new()
        .part("file", Part::bytes(b"a".to_vec()).file_name("a.txt"))
        .part("file", Part::bytes(b"b".to_vec()).file_name("b.txt"));
    let response = server
        .client
        .post(server.url("/api/v1/room/files"))
        .header("X-Room-Code", &code)
        .multipart(duplicate_files)
        .send()
        .await
        .expect("upload");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 400);
    assert_eq!(error, "invalid_request");

    let no_name = Form::new().part("file", Part::bytes(b"a".to_vec()));
    let response = server
        .client
        .post(server.url("/api/v1/room/files"))
        .header("X-Room-Code", &code)
        .multipart(no_name)
        .send()
        .await
        .expect("upload");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 400);
    assert_eq!(error, "invalid_request");

    let long_name = format!("{}.txt", "a".repeat(256));
    let response = upload_bytes(&server, &code, &long_name, b"x".to_vec(), None).await;
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 400);
    assert_eq!(error, "invalid_request");

    // A text entry is not downloadable as a file.
    let text = send_text(&server, &code, json!({"text": "hi"})).await;
    let text: Value = text.json().await.expect("json");
    let text_id = text["entry"]["id"].as_str().expect("id");
    let (status, error, _) = error_code(
        server
            .client
            .get(server.url(&format!("/api/v1/files/{text_id}?code={code}")))
            .send()
            .await
            .expect("download"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(error, "entry_not_found");

    // Deleting the file entry makes its download disappear.
    let response = server
        .client
        .delete(server.url(&format!("/api/v1/room/entries/{entry_id}")))
        .header("X-Host-Token", &host_token)
        .send()
        .await
        .expect("delete");
    assert_eq!(response.status(), 204);
    let response = server
        .client
        .get(server.url(&format!("{url}?code={code}")))
        .send()
        .await
        .expect("download after delete");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 404);
    assert_eq!(error, "entry_not_found");
}

#[tokio::test]
async fn expiry_is_lazy_and_files_are_removed() {
    let server = start_server(Options {
        manual_clock: true,
        ..Options::default()
    })
    .await;
    let (code, _) = create_room(&server).await;
    let uploaded = upload_bytes(&server, &code, "a.bin", b"abc".to_vec(), None).await;
    assert_eq!(uploaded.status(), 201);
    let rooms = admin_request(&server, &AdminRequest::Rooms).await;
    let room_id = rooms.data.expect("data")[0]["room_id"]
        .as_str()
        .expect("room id")
        .to_owned();
    let room_dir = server.state.store.room_dir(&room_id);
    assert!(room_dir.exists());

    server
        .manual_clock
        .as_ref()
        .expect("manual clock")
        .advance(Duration::from_secs(24 * 60 * 60));
    let (status, error, _) = error_code(
        server
            .client
            .get(server.url("/api/v1/room/entries"))
            .header("X-Room-Code", &code)
            .send()
            .await
            .expect("snapshot"),
    )
    .await;
    assert_eq!(status, 404);
    assert_eq!(error, "room_not_found");
    assert!(!room_dir.exists());
    let status = admin_request(&server, &AdminRequest::Status).await;
    assert_eq!(status.data.expect("data")["room_count"], 0);
}

#[tokio::test]
async fn trusted_proxy_controls_reported_source_ip() {
    let trusted = start_server(Options {
        trusted_proxies: vec!["127.0.0.1/32".to_owned()],
        ..Options::default()
    })
    .await;
    let (code, _) = create_room(&trusted).await;
    let response = trusted
        .client
        .post(trusted.url("/api/v1/room/text"))
        .header("X-Room-Code", &code)
        .header("X-Forwarded-For", "203.0.113.9")
        .json(&json!({"text": "from proxy"}))
        .send()
        .await
        .expect("text");
    assert_eq!(response.status(), 201);
    let value: Value = response.json().await.expect("json");
    assert_eq!(value["entry"]["source_ip"], "203.0.113.9");

    let untrusted = start_server(Options::default()).await;
    let (code, _) = create_room(&untrusted).await;
    let response = untrusted
        .client
        .post(untrusted.url("/api/v1/room/text"))
        .header("X-Room-Code", &code)
        .header("X-Forwarded-For", "203.0.113.9")
        .json(&json!({"text": "direct"}))
        .send()
        .await
        .expect("text");
    assert_eq!(response.status(), 201);
    let value: Value = response.json().await.expect("json");
    assert_eq!(value["entry"]["source_ip"], "127.0.0.1");
}

#[tokio::test]
async fn request_size_field_count_and_multipart_media_errors() {
    let server = start_server(Options {
        limits: Limits {
            max_file_size_bytes: 10,
            max_room_storage_bytes: 1024 * 1024,
            max_total_storage_bytes: 1024 * 1024,
            create_rooms_per_hour_per_ip: 10,
            ..Limits::default()
        },
        ..Options::default()
    })
    .await;
    let (code, _) = create_room(&server).await;

    let huge_json = format!("{{\"text\":\"{}\"}}", "a".repeat(130 * 1024));
    let (status, error, _) = error_code(
        server
            .client
            .post(server.url("/api/v1/room/text"))
            .header("X-Room-Code", &code)
            .header("Content-Type", "application/json")
            .body(huge_json)
            .send()
            .await
            .expect("huge json"),
    )
    .await;
    assert_eq!(status, 413);
    assert_eq!(error, "content_too_large");

    let response = server
        .client
        .post(server.url("/api/v1/room/files"))
        .header("X-Room-Code", &code)
        .header("Content-Type", "application/json")
        .body("{}")
        .send()
        .await
        .expect("wrong media");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 415);
    assert_eq!(error, "unsupported_media_type");

    // Unknown multipart fields are ignored, but their bytes count toward the
    // request body limit.
    let oversized = Form::new()
        .part("file", Part::bytes(b"x".to_vec()).file_name("a.txt"))
        .text("unknown_field", "z".repeat(70 * 1024));
    let (status, error, _) = error_code(
        server
            .client
            .post(server.url("/api/v1/room/files"))
            .header("X-Room-Code", &code)
            .multipart(oversized)
            .send()
            .await
            .expect("oversized multipart"),
    )
    .await;
    assert_eq!(status, 413);
    assert_eq!(error, "content_too_large");

    let mut too_many_fields = Form::new();
    for index in 0..17 {
        too_many_fields = too_many_fields.text(format!("field{index}"), "x");
    }
    let (status, error, _) = error_code(
        server
            .client
            .post(server.url("/api/v1/room/files"))
            .header("X-Room-Code", &code)
            .multipart(too_many_fields)
            .send()
            .await
            .expect("too many fields"),
    )
    .await;
    assert_eq!(status, 413);
    assert_eq!(error, "content_too_large");

    let duplicate_label = Form::new()
        .part("file", Part::bytes(b"x".to_vec()).file_name("a.txt"))
        .text("sender_label", "one")
        .text("sender_label", "two");
    let (status, error, _) = error_code(
        server
            .client
            .post(server.url("/api/v1/room/files"))
            .header("X-Room-Code", &code)
            .multipart(duplicate_label)
            .send()
            .await
            .expect("duplicate label"),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(error, "invalid_request");

    // Unknown fields with small content are accepted.
    let accepted = Form::new()
        .part("file", Part::bytes(b"x".to_vec()).file_name("a.txt"))
        .text("unknown_field", "ignored");
    let response = server
        .client
        .post(server.url("/api/v1/room/files"))
        .header("X-Room-Code", &code)
        .multipart(accepted)
        .send()
        .await
        .expect("accepted");
    assert_eq!(response.status(), 201);

    // Part headers and framing count toward the stream limit as well.
    let boundary = "BOUNDARY";
    let mut raw = Vec::new();
    raw.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    raw.extend_from_slice(b"Content-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n");
    raw.extend_from_slice(b"X-Pad: ");
    raw.extend(std::iter::repeat_n(b'a', 100 * 1024));
    raw.extend_from_slice(b"\r\n\r\nx\r\n");
    raw.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let response = server
        .client
        .post(server.url("/api/v1/room/files"))
        .header("X-Room-Code", &code)
        .header(
            "Content-Type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(raw)
        .send()
        .await
        .expect("huge part header");
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 413);
    assert_eq!(error, "content_too_large");
    let status = admin_request(&server, &AdminRequest::Status).await;
    let data = status.data.expect("data");
    assert_eq!(data["storage_reserved_bytes"], 0);
    assert_eq!(data["active_uploads"], 0);
}

#[tokio::test]
async fn entry_count_limit_is_enforced_via_http() {
    let server = start_server(Options {
        limits: Limits {
            max_entries_per_room: 2,
            max_room_storage_bytes: 1024 * 1024,
            max_total_storage_bytes: 1024 * 1024,
            create_rooms_per_hour_per_ip: 10,
            ..Limits::default()
        },
        ..Options::default()
    })
    .await;
    let (code, _) = create_room(&server).await;
    for value in ["one", "two"] {
        let response = send_text(&server, &code, json!({"text": value})).await;
        assert_eq!(response.status(), 201);
    }
    let (status, error, _) =
        error_code(send_text(&server, &code, json!({"text": "three"})).await).await;
    assert_eq!(status, 507);
    assert_eq!(error, "storage_exceeded");
    let response = upload_bytes(&server, &code, "a.txt", b"x".to_vec(), None).await;
    let (status, error, _) = error_code(response).await;
    assert_eq!(status, 507);
    assert_eq!(error, "storage_exceeded");
}

#[tokio::test]
async fn shutdown_rejects_new_http_requests() {
    let server = start_server(Options::default()).await;
    server.state.begin_shutdown();
    let response = server
        .client
        .post(server.url("/api/v1/rooms"))
        .send()
        .await
        .expect("create during shutdown");
    assert_eq!(response.status(), 503);
    let (_, error, _) = error_code(response).await;
    assert_eq!(error, "server_busy");
    let response = server
        .client
        .get(server.url("/healthz"))
        .send()
        .await
        .expect("health during shutdown");
    assert_eq!(response.status(), 503);
    assert!(response.headers().get("retry-after").is_some());
}

#[tokio::test]
async fn message_roles_are_bound_to_the_authenticated_room() {
    let server = start_server(Options::default()).await;
    let (code, host) = create_room(&server).await;
    let (_, foreign) = create_room(&server).await;
    for (token, expected) in [(&host, true), (&foreign, false)] {
        let response: Value = server
            .client
            .post(server.url("/api/v1/room/text"))
            .header("X-Room-Code", &code)
            .header("X-Host-Token", token)
            .header("X-Room-Avatar", "3")
            .json(&json!({"text": "test", "sender_label": "same", "is_host": true}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(response["entry"]["is_host"], expected);
        assert_eq!(response["entry"]["avatar"], 3);
    }
    let snapshot: Value = server
        .client
        .get(server.url("/api/v1/room/entries"))
        .header("X-Room-Code", &code)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snapshot["entries"][0]["is_host"], true);
    assert_eq!(snapshot["entries"][1]["is_host"], false);
    assert!(!snapshot.to_string().contains(&host));
}
