//! Minimal zero-dependency Protobuf wire codec and CloudDrive2 message types.
//!
//! Field tags mirror `cloudapi/proto/CloudDrive.proto` and the official Emby
//! plugin `CloudDriveMessages.cs`. Unknown fields are skipped for forward
//! compatibility.

use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WireType {
    Varint = 0,
    Fixed64 = 1,
    LengthDelimited = 2,
    StartGroup = 3,
    EndGroup = 4,
    Fixed32 = 5,
}

impl WireType {
    fn from_u8(value: u8) -> Result<Self, ProtoError> {
        match value {
            0 => Ok(Self::Varint),
            1 => Ok(Self::Fixed64),
            2 => Ok(Self::LengthDelimited),
            3 => Ok(Self::StartGroup),
            4 => Ok(Self::EndGroup),
            5 => Ok(Self::Fixed32),
            other => Err(ProtoError::UnknownWireType(other)),
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("malformed varint")]
    MalformedVarint,
    #[error("truncated protobuf message")]
    Truncated,
    #[error("invalid utf-8 string in protobuf message")]
    InvalidUtf8,
    #[error("unknown protobuf wire type: {0}")]
    UnknownWireType(u8),
    #[error("protobuf groups are not supported")]
    UnsupportedGroup,
}

#[derive(Debug, Default)]
pub struct ProtoWriter {
    buf: Vec<u8>,
}

impl ProtoWriter {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn write_string(&mut self, field: u32, value: &str) {
        if value.is_empty() {
            return;
        }
        self.write_bytes(field, value.as_bytes());
    }

    pub fn write_bool(&mut self, field: u32, value: bool) {
        if !value {
            return;
        }
        self.write_tag(field, WireType::Varint);
        self.write_raw_varint(1);
    }

    pub fn write_varint(&mut self, field: u32, value: u64) {
        if value == 0 {
            return;
        }
        self.write_tag(field, WireType::Varint);
        self.write_raw_varint(value);
    }

    pub fn write_bytes(&mut self, field: u32, value: &[u8]) {
        if value.is_empty() {
            return;
        }
        self.write_tag(field, WireType::LengthDelimited);
        self.write_raw_varint(value.len() as u64);
        self.buf.extend_from_slice(value);
    }

    fn write_tag(&mut self, field: u32, wire: WireType) {
        self.write_raw_varint(((field as u64) << 3) | (wire as u64));
    }

    fn write_raw_varint(&mut self, mut value: u64) {
        while value > 0x7f {
            self.buf.push(((value & 0x7f) as u8) | 0x80);
            value >>= 7;
        }
        self.buf.push(value as u8);
    }
}

pub struct ProtoReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ProtoReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub fn read_tag(&mut self) -> Result<Option<(u32, WireType)>, ProtoError> {
        if self.pos >= self.buf.len() {
            return Ok(None);
        }
        let tag = self.read_varint()?;
        let field = u32::try_from(tag >> 3).map_err(|_| ProtoError::MalformedVarint)?;
        if field == 0 {
            return Err(ProtoError::MalformedVarint);
        }
        let wire = WireType::from_u8((tag & 0x07) as u8)?;
        Ok(Some((field, wire)))
    }

    pub fn read_varint(&mut self) -> Result<u64, ProtoError> {
        let mut result: u64 = 0;
        let mut shift: u32 = 0;
        while self.pos < self.buf.len() {
            let byte = self.buf[self.pos];
            self.pos += 1;
            if shift == 63 && byte > 1 {
                return Err(ProtoError::MalformedVarint);
            }
            result |= u64::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift >= 64 {
                return Err(ProtoError::MalformedVarint);
            }
        }
        Err(ProtoError::Truncated)
    }

    pub fn read_bool(&mut self) -> Result<bool, ProtoError> {
        Ok(self.read_varint()? != 0)
    }

    pub fn read_i64(&mut self) -> Result<i64, ProtoError> {
        Ok(self.read_varint()? as i64)
    }

    pub fn read_bytes(&mut self) -> Result<&'a [u8], ProtoError> {
        let len = usize::try_from(self.read_varint()?).map_err(|_| ProtoError::Truncated)?;
        let end = self.pos.checked_add(len).ok_or(ProtoError::Truncated)?;
        if end > self.buf.len() {
            return Err(ProtoError::Truncated);
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    pub fn read_string(&mut self) -> Result<String, ProtoError> {
        let bytes = self.read_bytes()?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| ProtoError::InvalidUtf8)
    }

    pub fn skip_field(&mut self, wire: WireType) -> Result<(), ProtoError> {
        match wire {
            WireType::Varint => {
                self.read_varint()?;
                Ok(())
            }
            WireType::Fixed64 => self.advance(8),
            WireType::LengthDelimited => {
                let _ = self.read_bytes()?;
                Ok(())
            }
            WireType::Fixed32 => self.advance(4),
            WireType::StartGroup | WireType::EndGroup => Err(ProtoError::UnsupportedGroup),
        }
    }

    fn advance(&mut self, count: usize) -> Result<(), ProtoError> {
        let end = self.pos.checked_add(count).ok_or(ProtoError::Truncated)?;
        if end > self.buf.len() {
            return Err(ProtoError::Truncated);
        }
        self.pos = end;
        Ok(())
    }
}

pub trait ProtoEncode {
    fn encode(&self) -> Vec<u8>;
}

pub trait ProtoDecode: Sized {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError>;
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EmptyRequest;

impl ProtoEncode for EmptyRequest {
    fn encode(&self) -> Vec<u8> {
        Vec::new()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EmptyReply;

impl ProtoDecode for EmptyReply {
    fn decode(_bytes: &[u8]) -> Result<Self, ProtoError> {
        Ok(Self)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GetTokenRequest {
    pub user_name: String,
    pub password: String,
}

impl ProtoEncode for GetTokenRequest {
    fn encode(&self) -> Vec<u8> {
        let mut w = ProtoWriter::new();
        w.write_string(1, &self.user_name);
        w.write_string(2, &self.password);
        w.into_bytes()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FindFileByPathRequest {
    pub parent_path: String,
    pub path: String,
}

impl ProtoEncode for FindFileByPathRequest {
    fn encode(&self) -> Vec<u8> {
        let mut w = ProtoWriter::new();
        w.write_string(1, &self.parent_path);
        w.write_string(2, &self.path);
        w.into_bytes()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ListSubFileRequest {
    pub path: String,
    pub force_refresh: bool,
}

impl ProtoEncode for ListSubFileRequest {
    fn encode(&self) -> Vec<u8> {
        let mut w = ProtoWriter::new();
        w.write_string(1, &self.path);
        w.write_bool(2, self.force_refresh);
        w.into_bytes()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloudDriveSystemInfo {
    pub is_login: bool,
    pub user_name: String,
    pub system_ready: bool,
}

impl ProtoDecode for CloudDriveSystemInfo {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (1, WireType::Varint) => out.is_login = r.read_bool()?,
                (2, WireType::LengthDelimited) => out.user_name = r.read_string()?,
                (3, WireType::Varint) => out.system_ready = r.read_bool()?,
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct JwtToken {
    pub success: bool,
    pub error_message: String,
    pub token: String,
}

impl ProtoDecode for JwtToken {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (1, WireType::Varint) => out.success = r.read_bool()?,
                (2, WireType::LengthDelimited) => out.error_message = r.read_string()?,
                (3, WireType::LengthDelimited) => out.token = r.read_string()?,
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MountPoint {
    pub mount_path: String,
    pub source_dir: String,
    pub local_mount: bool,
    pub read_only: bool,
    pub is_mounted: bool,
}

impl ProtoDecode for MountPoint {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (1, WireType::LengthDelimited) => out.mount_path = r.read_string()?,
                (2, WireType::LengthDelimited) => out.source_dir = r.read_string()?,
                (3, WireType::Varint) => out.local_mount = r.read_bool()?,
                (4, WireType::Varint) => out.read_only = r.read_bool()?,
                (9, WireType::Varint) => out.is_mounted = r.read_bool()?,
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GetMountPointsResult {
    pub mount_points: Vec<MountPoint>,
}

impl ProtoDecode for GetMountPointsResult {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (1, WireType::LengthDelimited) => {
                    let slice = r.read_bytes()?;
                    out.mount_points.push(MountPoint::decode(slice)?);
                }
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloudApi {
    pub name: String,
    pub user_name: String,
    pub nick_name: String,
}

impl ProtoDecode for CloudApi {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (1, WireType::LengthDelimited) => out.name = r.read_string()?,
                (2, WireType::LengthDelimited) => out.user_name = r.read_string()?,
                (3, WireType::LengthDelimited) => out.nick_name = r.read_string()?,
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloudDriveFile {
    pub name: String,
    pub full_path_name: String,
    pub size: i64,
    pub is_directory: bool,
    pub cloud_api: Option<CloudApi>,
}

impl ProtoDecode for CloudDriveFile {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (2, WireType::LengthDelimited) => out.name = r.read_string()?,
                (3, WireType::LengthDelimited) => out.full_path_name = r.read_string()?,
                (4, WireType::Varint) => out.size = r.read_i64()?,
                (9, WireType::LengthDelimited) => {
                    let slice = r.read_bytes()?;
                    out.cloud_api = Some(CloudApi::decode(slice)?);
                }
                (30, WireType::Varint) => out.is_directory = r.read_bool()?,
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SubFilesReply {
    pub sub_files: Vec<CloudDriveFile>,
}

impl ProtoDecode for SubFilesReply {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (1, WireType::LengthDelimited) => {
                    let slice = r.read_bytes()?;
                    out.sub_files.push(CloudDriveFile::decode(slice)?);
                }
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum FileSystemChangeType {
    #[default]
    Create = 0,
    Delete = 1,
    Rename = 2,
}

impl FileSystemChangeType {
    fn from_i64(value: i64) -> Self {
        match value {
            1 => Self::Delete,
            2 => Self::Rename,
            _ => Self::Create,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileSystemChange {
    pub change_type: FileSystemChangeType,
    pub is_directory: bool,
    pub path: String,
    pub new_path: Option<String>,
}

impl ProtoDecode for FileSystemChange {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (1, WireType::Varint) => {
                    out.change_type = FileSystemChangeType::from_i64(r.read_i64()?)
                }
                (2, WireType::Varint) => out.is_directory = r.read_bool()?,
                (3, WireType::LengthDelimited) => out.path = r.read_string()?,
                (4, WireType::LengthDelimited) => out.new_path = Some(r.read_string()?),
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CloudDrivePushMessage {
    pub message_type: i32,
    pub file_system_change: Option<FileSystemChange>,
}

impl CloudDrivePushMessage {
    pub const FILE_SYSTEM_CHANGE_TYPE: i32 = 4;

    pub fn is_file_system_change(&self) -> bool {
        self.message_type == Self::FILE_SYSTEM_CHANGE_TYPE && self.file_system_change.is_some()
    }
}

impl ProtoDecode for CloudDrivePushMessage {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (1, WireType::Varint) => out.message_type = r.read_i64()? as i32,
                (5, WireType::LengthDelimited) => {
                    let slice = r.read_bytes()?;
                    out.file_system_change = Some(FileSystemChange::decode(slice)?);
                }
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub length: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PrefetchFileRangesRequest {
    pub path: String,
    pub ranges: Vec<ByteRange>,
    pub priority: u32,
    pub ttl_seconds: u32,
    pub replace_existing: bool,
}

impl PrefetchFileRangesRequest {
    pub const PRIORITY_LOW: u32 = 0;
    pub const PRIORITY_NORMAL: u32 = 1;
    pub const PRIORITY_HIGH: u32 = 2;
}

impl ProtoEncode for PrefetchFileRangesRequest {
    fn encode(&self) -> Vec<u8> {
        let mut w = ProtoWriter::new();
        w.write_string(1, &self.path);
        for range in &self.ranges {
            let mut nested = ProtoWriter::new();
            nested.write_varint(1, range.start);
            nested.write_varint(2, range.length);
            w.write_bytes(2, &nested.into_bytes());
        }
        w.write_varint(3, u64::from(self.priority));
        w.write_varint(5, u64::from(self.ttl_seconds));
        w.write_bool(6, self.replace_existing);
        w.into_bytes()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PrefetchFileRangesReply {
    pub hint_id: u64,
    pub accepted_range_count: u32,
    pub rejected_range_count: u32,
}

impl ProtoDecode for PrefetchFileRangesReply {
    fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        let mut out = Self::default();
        let mut r = ProtoReader::new(bytes);
        while let Some((field, wire)) = r.read_tag()? {
            match (field, wire) {
                (1, WireType::Varint) => out.hint_id = r.read_varint()?,
                (2, WireType::Varint) => out.accepted_range_count = r.read_varint()? as u32,
                (3, WireType::Varint) => out.rejected_range_count = r.read_varint()? as u32,
                _ => r.skip_field(wire)?,
            }
        }
        Ok(out)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CancelFilePrefetchRequest {
    pub path: String,
}

impl ProtoEncode for CancelFilePrefetchRequest {
    fn encode(&self) -> Vec<u8> {
        let mut w = ProtoWriter::new();
        w.write_string(1, &self.path);
        w.into_bytes()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FileRequest {
    pub path: String,
}

impl ProtoEncode for FileRequest {
    fn encode(&self) -> Vec<u8> {
        let mut w = ProtoWriter::new();
        w.write_string(1, &self.path);
        w.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_info_decodes_known_tags_and_skips_unknown_fields() {
        let mut w = ProtoWriter::new();
        w.write_bool(1, true);
        w.write_string(2, "user@example.com");
        w.write_bool(3, true);
        // Unknown future fields: varint (99), string (100)
        w.write_varint(99, 123456);
        w.write_string(100, "extra-field");

        let info = CloudDriveSystemInfo::decode(&w.into_bytes()).unwrap();
        assert!(info.is_login);
        assert_eq!(info.user_name, "user@example.com");
        assert!(info.system_ready);
    }

    #[test]
    fn mount_points_and_cloud_drive_file_decode_all_fields() {
        let mut mp = ProtoWriter::new();
        mp.write_string(1, "/CloudNAS");
        mp.write_string(2, "/115/Movies");
        mp.write_bool(3, true);
        mp.write_bool(4, true);
        mp.write_bool(9, true);

        let mut res = ProtoWriter::new();
        res.write_bytes(1, &mp.into_bytes());
        let decoded = GetMountPointsResult::decode(&res.into_bytes()).unwrap();
        assert_eq!(decoded.mount_points.len(), 1);
        assert_eq!(decoded.mount_points[0].mount_path, "/CloudNAS");
        assert_eq!(decoded.mount_points[0].source_dir, "/115/Movies");
        assert!(decoded.mount_points[0].local_mount);
        assert!(decoded.mount_points[0].read_only);
        assert!(decoded.mount_points[0].is_mounted);

        let mut api = ProtoWriter::new();
        api.write_string(1, "115open");
        api.write_string(2, "10000001");
        api.write_string(3, "My115");

        let mut file = ProtoWriter::new();
        file.write_string(2, "Inception.mkv");
        file.write_string(3, "/115/Movies/Inception.mkv");
        file.write_varint(4, 15_000_000_000);
        file.write_bytes(9, &api.into_bytes());
        file.write_bool(30, false);

        let parsed = CloudDriveFile::decode(&file.into_bytes()).unwrap();
        assert_eq!(parsed.name, "Inception.mkv");
        assert_eq!(parsed.full_path_name, "/115/Movies/Inception.mkv");
        assert_eq!(parsed.size, 15_000_000_000);
        assert!(!parsed.is_directory);
        let cloud_api = parsed.cloud_api.unwrap();
        assert_eq!(cloud_api.name, "115open");
        assert_eq!(cloud_api.user_name, "10000001");
        assert_eq!(cloud_api.nick_name, "My115");
    }

    #[test]
    fn push_message_decodes_rename_and_ignores_other_types() {
        let mut change = ProtoWriter::new();
        change.write_varint(1, FileSystemChangeType::Rename as u64);
        change.write_bool(2, false);
        change.write_string(3, "/115/Movies/old.mkv");
        change.write_string(4, "/115/Movies/new.mkv");
        // Field 5 (theFile) skipped cleanly
        change.write_bytes(5, &[0x12, 0x03, b'f', b'o', b'o']);

        let mut msg = ProtoWriter::new();
        msg.write_varint(1, CloudDrivePushMessage::FILE_SYSTEM_CHANGE_TYPE as u64);
        msg.write_bytes(5, &change.into_bytes());

        let parsed = CloudDrivePushMessage::decode(&msg.into_bytes()).unwrap();
        assert!(parsed.is_file_system_change());
        let fs = parsed.file_system_change.unwrap();
        assert_eq!(fs.change_type, FileSystemChangeType::Rename);
        assert!(!fs.is_directory);
        assert_eq!(fs.path, "/115/Movies/old.mkv");
        assert_eq!(fs.new_path.as_deref(), Some("/115/Movies/new.mkv"));
    }

    #[test]
    fn prefetch_request_encodes_exact_field_tags_and_reply_decodes() {
        let req = PrefetchFileRangesRequest {
            path: "/115/Movies/a.mkv".into(),
            ranges: vec![
                ByteRange {
                    start: 0,
                    length: 16 * 1024 * 1024,
                },
                ByteRange {
                    start: 100_000_000,
                    length: 2 * 1024 * 1024,
                },
            ],
            priority: PrefetchFileRangesRequest::PRIORITY_HIGH,
            ttl_seconds: 300,
            replace_existing: true,
        };
        let encoded = req.encode();
        let mut reader = ProtoReader::new(&encoded);
        let mut saw_path = false;
        let mut saw_ranges = 0usize;
        let mut saw_priority = 0u64;
        let mut saw_ttl = 0u64;
        let mut saw_replace = false;

        while let Some((field, wire)) = reader.read_tag().unwrap() {
            match (field, wire) {
                (1, WireType::LengthDelimited) => {
                    assert_eq!(reader.read_string().unwrap(), "/115/Movies/a.mkv");
                    saw_path = true;
                }
                (2, WireType::LengthDelimited) => {
                    let slice = reader.read_bytes().unwrap();
                    let mut nested = ProtoReader::new(slice);
                    let mut start = 0u64;
                    let mut length = 0u64;
                    while let Some((nf, nw)) = nested.read_tag().unwrap() {
                        match (nf, nw) {
                            (1, WireType::Varint) => start = nested.read_varint().unwrap(),
                            (2, WireType::Varint) => length = nested.read_varint().unwrap(),
                            _ => nested.skip_field(nw).unwrap(),
                        }
                    }
                    if saw_ranges == 0 {
                        assert_eq!((start, length), (0, 16 * 1024 * 1024));
                    } else {
                        assert_eq!((start, length), (100_000_000, 2 * 1024 * 1024));
                    }
                    saw_ranges += 1;
                }
                (3, WireType::Varint) => saw_priority = reader.read_varint().unwrap(),
                (5, WireType::Varint) => saw_ttl = reader.read_varint().unwrap(),
                (6, WireType::Varint) => saw_replace = reader.read_bool().unwrap(),
                _ => panic!("unexpected field {field} wire {wire:?}"),
            }
        }

        assert!(saw_path);
        assert_eq!(saw_ranges, 2);
        assert_eq!(saw_priority, 2);
        assert_eq!(saw_ttl, 300);
        assert!(saw_replace);

        let mut reply_w = ProtoWriter::new();
        reply_w.write_varint(1, 42);
        reply_w.write_varint(2, 2);
        reply_w.write_varint(3, 0);
        let reply = PrefetchFileRangesReply::decode(&reply_w.into_bytes()).unwrap();
        assert_eq!(reply.hint_id, 42);
        assert_eq!(reply.accepted_range_count, 2);
        assert_eq!(reply.rejected_range_count, 0);
    }

    #[test]
    fn reader_rejects_truncated_and_malformed_varint() {
        let truncated = [0x0a, 0x05, b'a', b'b']; // field 1 string len 5, only 2 bytes
        assert_eq!(
            CloudDriveSystemInfo::decode(&truncated),
            Err(ProtoError::Truncated)
        );

        let malformed = [0x80; 11];
        assert_eq!(
            CloudDriveSystemInfo::decode(&malformed),
            Err(ProtoError::MalformedVarint)
        );
    }
}
