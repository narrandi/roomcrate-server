use serde::Serialize;
use time::OffsetDateTime;

use crate::clock::format_timestamp;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub previewable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryContent {
    Text(String),
    File(FileMeta),
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct SenderProfile {
    pub avatar: Option<u8>,
    pub is_host: bool,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub profile: SenderProfile,
    pub id: String,
    pub seq: u64,
    pub created_at: OffsetDateTime,
    pub sender_label: Option<String>,
    pub source_ip: String,
    pub content: EntryContent,
}

impl Entry {
    pub fn size_bytes(&self) -> u64 {
        match &self.content {
            EntryContent::Text(text) => text.len() as u64,
            EntryContent::File(file) => file.size,
        }
    }

    pub fn to_view(&self) -> EntryView {
        let (kind, text, file) = match &self.content {
            EntryContent::Text(text) => ("text", Some(text.clone()), None),
            EntryContent::File(file) => (
                "file",
                None,
                Some(FileView {
                    name: file.name.clone(),
                    size: file.size,
                    mime: file.mime.clone(),
                    previewable: file.previewable,
                    url: format!("/api/v1/files/{}", self.id),
                }),
            ),
        };
        EntryView {
            profile: self.profile.clone(),
            id: self.id.clone(),
            seq: self.seq,
            kind,
            created_at: format_timestamp(self.created_at),
            sender_label: self.sender_label.clone(),
            source_ip: self.source_ip.clone(),
            text,
            file,
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EntryView {
    #[serde(flatten)]
    pub profile: SenderProfile,
    pub id: String,
    pub seq: u64,
    pub kind: &'static str,
    pub created_at: String,
    pub sender_label: Option<String>,
    pub source_ip: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<FileView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileView {
    pub name: String,
    pub size: u64,
    pub mime: String,
    pub previewable: bool,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RoomInfo {
    pub created_at: String,
    pub expires_at: String,
    pub sender_profiles: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Snapshot {
    pub room: RoomInfo,
    pub entries: Vec<EntryView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CreateResponse {
    pub invite_code: String,
    pub host_token: String,
    pub created_at: String,
    pub expires_at: String,
    pub sender_profiles: bool,
}

pub fn make_room_info(created_at: OffsetDateTime, expires_at: OffsetDateTime) -> RoomInfo {
    RoomInfo {
        created_at: format_timestamp(created_at),
        expires_at: format_timestamp(expires_at),
        sender_profiles: true,
    }
}

pub fn make_create_response(
    invite_code: String,
    host_token: String,
    created_at: OffsetDateTime,
    expires_at: OffsetDateTime,
) -> CreateResponse {
    CreateResponse {
        invite_code,
        host_token,
        created_at: format_timestamp(created_at),
        expires_at: format_timestamp(expires_at),
        sender_profiles: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn text_entry_serializes_as_contract() {
        let entry = Entry {
            profile: Default::default(),
            id: "e_test".to_owned(),
            seq: 1,
            created_at: datetime!(2026-12-18 03:05:00 UTC),
            sender_label: Some("Alice".to_owned()),
            source_ip: "192.168.1.108".to_owned(),
            content: EntryContent::Text("hello".to_owned()),
        };
        let value = serde_json::to_value(entry.to_view()).expect("json");
        assert_eq!(value["kind"], "text");
        assert_eq!(value["text"], "hello");
        assert!(value.get("file").is_none());
        assert_eq!(value["created_at"], "2026-12-18T03:05:00Z");
    }

    #[test]
    fn file_entry_serializes_as_contract() {
        let entry = Entry {
            profile: Default::default(),
            id: "e_file".to_owned(),
            seq: 2,
            created_at: datetime!(2026-12-18 03:06:00 UTC),
            sender_label: None,
            source_ip: "192.168.1.108".to_owned(),
            content: EntryContent::File(FileMeta {
                name: "report.pdf".to_owned(),
                size: 123,
                mime: "application/pdf".to_owned(),
                previewable: false,
            }),
        };
        let value = serde_json::to_value(entry.to_view()).expect("json");
        assert_eq!(value["kind"], "file");
        assert_eq!(value["file"]["url"], "/api/v1/files/e_file");
        assert!(value.get("text").is_none());
        assert!(value["sender_label"].is_null());
    }
}
