mod common;

use std::os::unix::fs::PermissionsExt;

use common::{Options, admin_request, create_room, start_server};
use roomcrate::admin::{AdminRequest, AdminResponse};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

fn data_value(response: &AdminResponse) -> &Value {
    assert!(response.ok, "admin request failed: {:?}", response.error);
    response.data.as_ref().expect("admin data")
}

#[tokio::test]
async fn admin_lists_rooms_sets_limits_and_closes_rooms() {
    let server = start_server(Options::default()).await;
    let status = admin_request(&server, &AdminRequest::Status).await;
    let data = data_value(&status);
    assert_eq!(data["room_count"], 0);
    assert_eq!(data["limits"]["max_rooms"], 20);

    let (code, host_token) = create_room(&server).await;
    let rooms = admin_request(&server, &AdminRequest::Rooms).await;
    let data = data_value(&rooms);
    let rooms_array = data.as_array().expect("rooms array");
    assert_eq!(rooms_array.len(), 1);
    let room_id = rooms_array[0]["room_id"]
        .as_str()
        .expect("room id")
        .to_owned();
    assert!(room_id.starts_with("r_"));
    assert!(data.to_string().find(&code).is_none());
    assert!(data.to_string().find(&host_token).is_none());

    let response = admin_request(
        &server,
        &AdminRequest::SetLimit {
            key: "max_rooms".to_owned(),
            value: 1,
        },
    )
    .await;
    assert_eq!(data_value(&response)["value"], 1);
    let status = admin_request(&server, &AdminRequest::Status).await;
    assert_eq!(data_value(&status)["limits"]["max_rooms"], 1);

    let response = server
        .client
        .post(server.url("/api/v1/rooms"))
        .send()
        .await
        .expect("create");
    assert_eq!(response.status(), 503);

    for (key, value) in [("does_not_exist", 1), ("max_rooms", 0)] {
        let response = admin_request(
            &server,
            &AdminRequest::SetLimit {
                key: key.to_owned(),
                value,
            },
        )
        .await;
        assert!(!response.ok);
        assert_eq!(response.error.expect("error").code, "invalid_limit");
    }

    let response = admin_request(
        &server,
        &AdminRequest::Close {
            room_id: room_id.clone(),
        },
    )
    .await;
    assert!(response.ok);
    let status = admin_request(&server, &AdminRequest::Status).await;
    assert_eq!(data_value(&status)["room_count"], 0);
    let response = server
        .client
        .get(server.url("/api/v1/room/entries"))
        .header("X-Room-Code", &code)
        .send()
        .await
        .expect("snapshot");
    assert_eq!(response.status(), 404);

    let response = admin_request(
        &server,
        &AdminRequest::Close {
            room_id: "r_missing".to_owned(),
        },
    )
    .await;
    assert!(!response.ok);
    assert_eq!(response.error.expect("error").code, "room_not_found");
}

#[tokio::test]
async fn admin_cleanup_removes_only_orphans() {
    let server = start_server(Options::default()).await;
    let (code, _) = create_room(&server).await;
    let upload = server
        .client
        .post(server.url("/api/v1/room/files"))
        .header("X-Room-Code", &code)
        .multipart(reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(b"kept".to_vec()).file_name("kept.bin"),
        ))
        .send()
        .await
        .expect("upload");
    assert_eq!(upload.status(), 201);
    let upload: Value = upload.json().await.expect("json");
    let entry_id = upload["entry"]["id"].as_str().expect("entry id").to_owned();
    let rooms = admin_request(&server, &AdminRequest::Rooms).await;
    let room_id = data_value(&rooms)[0]["room_id"]
        .as_str()
        .expect("room id")
        .to_owned();

    let active_file = server.state.store.final_path(&room_id, &entry_id);
    assert!(active_file.exists());
    let orphan_room = server.state.store.rooms_dir().join("r_orphan");
    std::fs::create_dir_all(&orphan_room).expect("orphan room");
    std::fs::write(orphan_room.join("file"), "orphan").expect("orphan file");
    let orphan_in_room = server.state.store.room_dir(&room_id).join("e_orphan");
    std::fs::write(&orphan_in_room, "orphan").expect("orphan in room");
    let orphan_temp = server.state.store.tmp_dir().join("u_orphan.part");
    std::fs::write(&orphan_temp, "orphan").expect("orphan temp");

    let permit = server
        .state
        .start_upload(&room_id, "127.0.0.1".parse().expect("ip"))
        .await
        .expect("active upload");
    let (_file, active_temp) = server
        .state
        .store
        .create_temp_file(&permit.upload_id)
        .await
        .expect("active temp");

    let response = admin_request(&server, &AdminRequest::Cleanup).await;
    let data = data_value(&response);
    assert!(data["removed_rooms"].as_u64().expect("rooms") >= 1);
    assert!(data["removed_files"].as_u64().expect("files") >= 1);
    assert!(data["removed_temp_files"].as_u64().expect("temps") >= 1);
    assert_eq!(data["errors"], 0);
    assert!(!orphan_room.exists());
    assert!(!orphan_in_room.exists());
    assert!(!orphan_temp.exists());
    assert!(active_file.exists());
    assert!(active_temp.exists());

    server.state.release_upload(&permit.upload_id);
    std::fs::remove_file(&active_temp).expect("cleanup active temp");
}

#[tokio::test]
async fn lowering_storage_limit_keeps_existing_content() {
    let server = start_server(Options::default()).await;
    let (code, _) = create_room(&server).await;
    let response = server
        .client
        .post(server.url("/api/v1/room/text"))
        .header("X-Room-Code", &code)
        .json(&json!({"text": "hello"}))
        .send()
        .await
        .expect("text");
    assert_eq!(response.status(), 201);

    let response = admin_request(
        &server,
        &AdminRequest::SetLimit {
            key: "max_room_storage_bytes".to_owned(),
            value: 1,
        },
    )
    .await;
    assert!(response.ok);
    let response = server
        .client
        .post(server.url("/api/v1/room/text"))
        .header("X-Room-Code", &code)
        .json(&json!({"text": "x"}))
        .send()
        .await
        .expect("text");
    assert_eq!(response.status(), 507);
    let response = server
        .client
        .get(server.url("/api/v1/room/entries"))
        .header("X-Room-Code", &code)
        .send()
        .await
        .expect("snapshot");
    assert_eq!(response.status(), 200);
    let snapshot: Value = response.json().await.expect("json");
    assert_eq!(snapshot["entries"].as_array().expect("entries").len(), 1);

    let response = admin_request(
        &server,
        &AdminRequest::SetLimit {
            key: "max_room_storage_bytes".to_owned(),
            value: 1024,
        },
    )
    .await;
    assert!(response.ok);
    let response = server
        .client
        .post(server.url("/api/v1/room/text"))
        .header("X-Room-Code", &code)
        .json(&json!({"text": "x"}))
        .send()
        .await
        .expect("text");
    assert_eq!(response.status(), 201);
}

#[tokio::test]
async fn admin_socket_is_private_and_rejects_malformed_requests() {
    let server = start_server(Options::default()).await;
    let mode = std::fs::metadata(&server.admin_socket)
        .expect("socket metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    let stream = UnixStream::connect(&server.admin_socket)
        .await
        .expect("connect");
    let (reader, mut writer) = stream.into_split();
    writer
        .write_all(b"not-json\n")
        .await
        .expect("write malformed");
    writer.flush().await.expect("flush");
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    reader.read_line(&mut line).await.expect("read");
    let response: AdminResponse = serde_json::from_str(&line).expect("json");
    assert!(!response.ok);
    let error = response.error.expect("error");
    assert_eq!(error.code, "invalid_request");
    assert_eq!(error.message, "Invalid admin request");
}

#[tokio::test]
async fn admin_status_reports_expired_rooms_as_removed() {
    let server = start_server(Options {
        manual_clock: true,
        ..Options::default()
    })
    .await;
    let _ = create_room(&server).await;
    server
        .manual_clock
        .as_ref()
        .expect("manual clock")
        .advance(std::time::Duration::from_secs(24 * 60 * 60));
    let status = admin_request(&server, &AdminRequest::Status).await;
    assert_eq!(data_value(&status)["room_count"], 0);
    let rooms = admin_request(&server, &AdminRequest::Rooms).await;
    assert_eq!(data_value(&rooms).as_array().expect("rooms").len(), 0);
}
