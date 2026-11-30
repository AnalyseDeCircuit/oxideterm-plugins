// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use oxideterm_atomic_file::durable_replace;
use tempfile::NamedTempFile;

use super::*;

pub(super) const ULTRAVNC_FILE_TRANSFER_MESSAGE_TYPE: u8 = 7;

const RFB_DIR_CONTENT_REQUEST: u8 = 1;
const RFB_DIR_PACKET: u8 = 2;
const RFB_FILE_TRANSFER_REQUEST: u8 = 3;
const RFB_FILE_HEADER: u8 = 4;
const RFB_FILE_PACKET: u8 = 5;
const RFB_END_OF_FILE: u8 = 6;
const RFB_ABORT_FILE_TRANSFER: u8 = 7;
const RFB_FILE_TRANSFER_OFFER: u8 = 8;
const RFB_FILE_ACCEPT_HEADER: u8 = 9;
const RFB_COMMAND: u8 = 10;
const RFB_COMMAND_RETURN: u8 = 11;
const RFB_FILE_TRANSFER_ACCESS: u8 = 14;
const RFB_FILE_TRANSFER_PROTOCOL_VERSION: u8 = 17;

const RFB_R_DIR_CONTENT: u8 = 1;
const RFB_R_DRIVES_LIST: u8 = 2;

const RFB_A_DIRECTORY: u8 = 1;
const RFB_A_DRIVES_LIST: u8 = 2;

const RFB_C_DIR_CREATE: u8 = 1;
const RFB_C_FILE_DELETE: u8 = 2;
const RFB_C_FILE_RENAME: u8 = 3;

const WIN32_FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
// Win32/RFB_FIND_DATA fixed header before cFileName:
// dwFileAttributes(4) + 3*FILETIME(24) + nFileSizeHigh(4) + nFileSizeLow(4) + 2*dwReserved(8) = 44.
const ULTRAVNC_FIND_DATA_HEADER_BYTES: usize = 44;
const MAX_ULTRAVNC_PAYLOAD_BYTES: usize = 256 * 1024;
const MAX_ULTRAVNC_FILE_COUNT: usize = 128;
const MAX_ULTRAVNC_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_ULTRAVNC_REMOTE_PATH_BYTES: usize = 4095;
const ULTRAVNC_FILE_CHUNK_BYTES: usize = 60 * 1024;
const ULTRAVNC_DOWNLOAD_PROGRESS_INTERVAL_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
struct UltraVncPacket {
    content_type: u8,
    content_param: u8,
    size: u32,
    payload: Vec<u8>,
}

fn encode_ultravnc_packet(
    content_type: u8,
    content_param: u8,
    size: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut message = Vec::with_capacity(12 + payload.len());
    message.push(ULTRAVNC_FILE_TRANSFER_MESSAGE_TYPE);
    message.push(content_type);
    message.push(content_param);
    message.push(0);
    push_be_u32(&mut message, size);
    push_be_u32(&mut message, payload.len() as u32);
    message.extend_from_slice(payload);
    message
}

fn read_ultravnc_packet(reader: &mut impl Read) -> Result<UltraVncPacket, String> {
    let header = read_exact_array::<11, _>(reader)
        .map_err(|error| format!("UltraVNC file transfer header read failed: {error}"))?;
    let content_type = header[0];
    let content_param = header[1];
    let size = be_u32(&header[3..7]);
    let length = usize::try_from(be_u32(&header[7..11]))
        .map_err(|_| "UltraVNC file transfer length overflowed.".to_string())?;
    if length > MAX_ULTRAVNC_PAYLOAD_BYTES {
        return Err("UltraVNC file transfer payload exceeds the helper limit.".to_string());
    }
    let payload = read_exact_vec(reader, length)
        .map_err(|error| format!("UltraVNC file transfer payload read failed: {error}"))?;
    Ok(UltraVncPacket {
        content_type,
        content_param,
        size,
        payload,
    })
}

fn validate_ultravnc_remote_path(path: &str) -> Result<(), String> {
    if path.is_empty() || path.len() > MAX_ULTRAVNC_REMOTE_PATH_BYTES {
        return Err("UltraVNC remote path length is outside the helper limit.".to_string());
    }
    if path.bytes().any(|byte| byte == 0 || byte < 0x20 || byte == 0x7f) {
        return Err("UltraVNC remote path contains control characters.".to_string());
    }
    for segment in path.split(['\\', '/']) {
        if segment == "." || segment == ".." {
            return Err("UltraVNC remote path contains traversal segments.".to_string());
        }
    }
    Ok(())
}

fn validate_ultravnc_entry_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 255
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.bytes().any(|byte| byte == 0 || byte < 0x20 || byte == 0x7f)
    {
        return Err("UltraVNC remote file name is invalid.".to_string());
    }
    Ok(())
}

fn ultravnc_child_path(parent: &str, name: &str) -> String {
    let trimmed = parent.trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        name.to_string()
    } else {
        format!("{trimmed}\\{name}")
    }
}

fn ultravnc_dir_request_path(path: &str) -> String {
    let normalized = path.replace('/', "\\");
    if normalized.ends_with('\\') {
        normalized
    } else {
        format!("{normalized}\\")
    }
}

pub(super) fn encode_ultravnc_mkdir(path: &str) -> Result<Vec<u8>, String> {
    validate_ultravnc_remote_path(path)?;
    let mut payload = path.as_bytes().to_vec();
    payload.push(0);
    Ok(encode_ultravnc_packet(RFB_COMMAND, RFB_C_DIR_CREATE, 0, &payload))
}

pub(super) fn encode_ultravnc_delete(path: &str) -> Result<Vec<u8>, String> {
    validate_ultravnc_remote_path(path)?;
    let mut payload = path.as_bytes().to_vec();
    payload.push(0);
    Ok(encode_ultravnc_packet(RFB_COMMAND, RFB_C_FILE_DELETE, 0, &payload))
}

pub(super) fn encode_ultravnc_rename(from: &str, to: &str) -> Result<Vec<u8>, String> {
    validate_ultravnc_remote_path(from)?;
    validate_ultravnc_remote_path(to)?;
    let mut payload = Vec::with_capacity(from.len() + to.len() + 2);
    payload.extend_from_slice(from.as_bytes());
    payload.push(0);
    payload.extend_from_slice(to.as_bytes());
    payload.push(0);
    Ok(encode_ultravnc_packet(RFB_COMMAND, RFB_C_FILE_RENAME, 0, &payload))
}

struct PendingUltraList {
    request_id: String,
    path: String,
    entries: Vec<RemoteDesktopRemoteFileEntry>,
}

struct UltraDownloadPlan {
    entry: RemoteDesktopRemoteFileEntry,
    target_path: PathBuf,
}

struct ActiveUltraDownloadFile {
    plan: UltraDownloadPlan,
    temporary_file: NamedTempFile,
    received_bytes: u64,
    expected_bytes: Option<u64>,
}

struct UltraDownloadBatch {
    transfer_id: String,
    pending: VecDeque<UltraDownloadPlan>,
    current: Option<ActiveUltraDownloadFile>,
    conflict_policy: RemoteDesktopFileConflictPolicy,
    total_bytes: u64,
    transferred_bytes: u64,
    total_files: u32,
    completed_files: u32,
    skipped_files: u32,
    completed_paths: Vec<PathBuf>,
    last_reported_bytes: u64,
}

impl UltraDownloadBatch {
    fn start_next(&mut self) -> Result<Option<Vec<u8>>, String> {
        let Some(plan) = self.pending.pop_front() else {
            return Ok(None);
        };
        let parent = plan
            .target_path
            .parent()
            .ok_or_else(|| "UltraVNC download target has no parent directory.".to_string())?;
        let temporary_file = tempfile::Builder::new()
            .prefix(".oxideterm-uvnc-")
            .suffix(".part")
            .tempfile_in(parent)
            .map_err(|error| format!("UltraVNC download temporary file creation failed: {error}"))?;
        let mut payload = plan.entry.path.as_bytes().to_vec();
        payload.push(0);
        // LibVNCServer enables zlib compression on server file packets when size == 1.
        let request = encode_ultravnc_packet(RFB_FILE_TRANSFER_REQUEST, 0, 1, &payload);
        self.current = Some(ActiveUltraDownloadFile {
            plan,
            temporary_file,
            received_bytes: 0,
            expected_bytes: None,
        });
        Ok(Some(request))
    }
}

struct UltraUploadItem {
    local_path: PathBuf,
    remote_path: String,
    size: u64,
}

struct UltraUploadBatch {
    transfer_id: String,
    pending: VecDeque<UltraUploadItem>,
    current: Option<UltraUploadItem>,
    completed_paths: Vec<PathBuf>,
}

impl UltraUploadBatch {
    fn offer_next(&mut self) -> Option<Vec<u8>> {
        let item = self.pending.pop_front()?;
        let mut payload = item.remote_path.as_bytes().to_vec();
        payload.push(0);
        let size_low = item.size as u32;
        let size_high = (item.size >> 32) as u32;
        self.current = Some(item);
        // UltraVNC/LibVNCServer rfbFileTransferOffer expects a 4-byte big-endian
        // high file size immediately after the length-prefixed path payload.
        let mut packet = encode_ultravnc_packet(RFB_FILE_TRANSFER_OFFER, 0, size_low, &payload);
        push_be_u32(&mut packet, size_high);
        Some(packet)
    }
}

#[derive(Default)]
enum UltraPermission {
    #[default]
    Unknown,
    Advertised,
    Requested { request_id: String, path: String },
    Granted,
    Denied,
}

#[derive(Default)]
pub(super) struct UltraVncFileSession {
    permission: UltraPermission,
    pending_list: Option<PendingUltraList>,
    listings: HashMap<String, Vec<RemoteDesktopRemoteFileEntry>>,
    active_download: Option<UltraDownloadBatch>,
    active_upload: Option<UltraUploadBatch>,
    canceling_download: Option<String>,
}

impl UltraVncFileSession {
    pub(super) fn is_enabled(&self) -> bool {
        matches!(self.permission, UltraPermission::Granted)
    }

    pub(super) fn can_request_permission(&self) -> bool {
        matches!(self.permission, UltraPermission::Advertised | UltraPermission::Requested { .. })
    }

    pub(super) fn advertise(&mut self) -> bool {
        if matches!(self.permission, UltraPermission::Unknown) {
            self.permission = UltraPermission::Advertised;
            return true;
        }
        false
    }

    pub(super) fn list_not_sent(&mut self) {
        if matches!(self.permission, UltraPermission::Requested { .. }) {
            self.permission = UltraPermission::Advertised;
        }
        self.pending_list = None;
    }

    pub(super) fn request_list(
        &mut self,
        request_id: String,
        path: String,
    ) -> Result<Vec<u8>, String> {
        if matches!(self.permission, UltraPermission::Advertised) {
            if !path.is_empty() && path != "/" {
                validate_ultravnc_remote_path(&path)?;
            }
            // Some servers disconnect on denied file access. Only ask on a user's first listing.
            self.permission = UltraPermission::Requested { request_id, path };
            return Ok(encode_ultravnc_packet(RFB_ABORT_FILE_TRANSFER, 2, 0, &[]));
        }
        if !self.is_enabled() {
            return Err("VNC server did not enable UltraVNC file transfer.".to_string());
        }
        if self.pending_list.is_some() {
            return Err("UltraVNC file listing request is already active.".to_string());
        }
        let message = if path.is_empty() || path == "/" {
            encode_ultravnc_packet(RFB_DIR_CONTENT_REQUEST, RFB_R_DRIVES_LIST, 0, &[])
        } else {
            validate_ultravnc_remote_path(&path)?;
            let wire_path = ultravnc_dir_request_path(&path);
            let mut payload = wire_path.into_bytes();
            payload.push(0);
            encode_ultravnc_packet(RFB_DIR_CONTENT_REQUEST, RFB_R_DIR_CONTENT, 0, &payload)
        };
        self.pending_list = Some(PendingUltraList {
            request_id,
            path,
            entries: Vec::new(),
        });
        Ok(message)
    }

    pub(super) fn start_download(
        &mut self,
        transfer_id: String,
        remote_paths: Vec<String>,
        destination: PathBuf,
        conflict_policy: RemoteDesktopFileConflictPolicy,
    ) -> Result<VncVendorFileActions, String> {
        if !self.is_enabled() {
            return Err("VNC server did not enable UltraVNC file transfer.".to_string());
        }
        if self.active_download.is_some() || self.canceling_download.is_some() {
            return Err("UltraVNC file download is already active.".to_string());
        }
        if remote_paths.is_empty() || remote_paths.len() > MAX_ULTRAVNC_FILE_COUNT {
            return Err("UltraVNC file download count is outside the helper limit.".to_string());
        }
        let destination = fs::canonicalize(&destination)
            .map_err(|error| format!("UltraVNC download destination resolution failed: {error}"))?;
        if !destination.is_dir() {
            return Err("UltraVNC download destination is not a directory.".to_string());
        }

        let mut requested_paths = HashSet::new();
        let mut reserved_targets = HashSet::new();
        let mut pending = VecDeque::new();
        let mut skipped_files = 0u32;
        let mut total_bytes = 0u64;
        for remote_path in remote_paths {
            if !requested_paths.insert(remote_path.clone()) {
                return Err("UltraVNC file download request contains a duplicate path.".to_string());
            }
            let entry = self
                .listings
                .values()
                .flatten()
                .find(|entry| entry.path == remote_path)
                .filter(|entry| entry.kind == RemoteDesktopRemoteFileKind::File)
                .cloned()
                .ok_or_else(|| {
                    "UltraVNC download path was not present in a listed directory.".to_string()
                })?;
            validate_ultravnc_entry_name(&entry.name)?;
            let requested_target = destination.join(&entry.name);
            let target_path = match conflict_policy {
                RemoteDesktopFileConflictPolicy::Overwrite => requested_target,
                RemoteDesktopFileConflictPolicy::Skip if requested_target.exists() => {
                    skipped_files = skipped_files.saturating_add(1);
                    continue;
                }
                RemoteDesktopFileConflictPolicy::Skip => requested_target,
                RemoteDesktopFileConflictPolicy::Rename => {
                    unique_ultra_download_target(&requested_target, &reserved_targets)?
                }
            };
            if !reserved_targets.insert(target_path.clone()) {
                return Err("UltraVNC download resolves to a duplicate local target.".to_string());
            }
            total_bytes = total_bytes
                .checked_add(entry.size.unwrap_or(0))
                .ok_or_else(|| "UltraVNC file download size overflowed.".to_string())?;
            pending.push_back(UltraDownloadPlan { entry, target_path });
        }

        let total_files = u32::try_from(pending.len())
            .unwrap_or(u32::MAX)
            .saturating_add(skipped_files);
        let mut batch = UltraDownloadBatch {
            transfer_id: transfer_id.clone(),
            pending,
            current: None,
            conflict_policy,
            total_bytes,
            transferred_bytes: 0,
            total_files,
            completed_files: 0,
            skipped_files,
            completed_paths: Vec::new(),
            last_reported_bytes: 0,
        };
        let mut actions = VncVendorFileActions::default();
        if let Some(message) = batch.start_next()? {
            actions.messages.push(message);
            self.active_download = Some(batch);
        } else {
            actions
                .events
                .push(RemoteDesktopHelperEvent::VncFileTransferCompleted {
                    transfer_id,
                    paths: Vec::new(),
                    skipped_files,
                });
        }
        Ok(actions)
    }

    pub(super) fn cancel_download(&mut self, transfer_id: String) -> VncVendorFileActions {
        let mut actions = VncVendorFileActions::default();
        if self
            .active_download
            .as_ref()
            .is_some_and(|download| download.transfer_id == transfer_id)
        {
            self.active_download = None;
            self.canceling_download = Some(transfer_id.clone());
            actions.messages.push(encode_ultravnc_packet(
                RFB_ABORT_FILE_TRANSFER,
                0,
                0,
                &[],
            ));
            actions
                .events
                .push(RemoteDesktopHelperEvent::VncFileTransferFailed {
                    transfer_id,
                    kind: RemoteDesktopFileTransferFailureKind::Canceled,
                });
        }
        actions
    }

    pub(super) fn start_upload(
        &mut self,
        transfer_id: &str,
        paths: &[PathBuf],
        remote_directory: Option<&str>,
    ) -> Result<Vec<u8>, String> {
        if !self.is_enabled() {
            return Err("VNC server did not enable UltraVNC file transfer.".to_string());
        }
        if self.active_upload.is_some() {
            return Err("UltraVNC file upload is already active.".to_string());
        }
        let dir = remote_directory.ok_or_else(|| {
            "UltraVNC file upload requires a listed remote destination directory.".to_string()
        })?;
        validate_ultravnc_remote_path(dir)?;
        if !self.listings.contains_key(dir) {
            return Err("Select a listed destination folder.".to_string());
        }
        if paths.is_empty() || paths.len() > MAX_ULTRAVNC_FILE_COUNT {
            return Err("UltraVNC file upload count is outside the helper limit.".to_string());
        }

        let mut chosen = HashSet::new();
        let mut pending = VecDeque::new();
        let mut total_size = 0u64;
        for path in paths {
            let meta = fs::symlink_metadata(path)
                .map_err(|error| format!("UltraVNC upload file metadata failed: {error}"))?;
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err("UltraVNC upload only supports regular local files.".to_string());
            }
            let name = path
                .file_name()
                .and_then(|value| value.to_str())
                .ok_or_else(|| "UltraVNC upload file name must be valid UTF-8.".to_string())?;
            validate_ultravnc_entry_name(name)?;
            if !chosen.insert(name.to_owned())
                || self
                    .listings
                    .get(dir)
                    .is_some_and(|entries| entries.iter().any(|entry| entry.name == name))
            {
                return Err("A destination with this name is already listed.".to_string());
            }
            let size = meta.len();
            total_size = total_size
                .checked_add(size)
                .ok_or_else(|| "UltraVNC upload size overflowed.".to_string())?;
            if total_size > MAX_ULTRAVNC_FILE_BYTES {
                return Err("UltraVNC file upload exceeds the 20 MiB total limit.".to_string());
            }
            let remote_path = ultravnc_child_path(dir, name);
            validate_ultravnc_remote_path(&remote_path)?;
            pending.push_back(UltraUploadItem {
                local_path: path.clone(),
                remote_path,
                size,
            });
        }

        let mut batch = UltraUploadBatch {
            transfer_id: transfer_id.to_string(),
            pending,
            current: None,
            completed_paths: Vec::new(),
        };
        let offer = batch
            .offer_next()
            .ok_or_else(|| "UltraVNC file upload list is empty.".to_string())?;
        self.active_upload = Some(batch);
        Ok(offer)
    }

    pub(super) fn cancel_upload(&mut self, transfer_id: &str) -> Option<Vec<u8>> {
        if self
            .active_upload
            .as_ref()
            .is_some_and(|upload| upload.transfer_id == transfer_id)
        {
            self.active_upload = None;
            return Some(encode_ultravnc_packet(RFB_ABORT_FILE_TRANSFER, 0, 0, &[]));
        }
        None
    }

    pub(super) fn observe_server_message(
        &mut self,
        reader: &mut impl Read,
    ) -> Result<VncVendorFileActions, String> {
        let packet = read_ultravnc_packet(reader)?;
        match packet.content_type {
            RFB_FILE_TRANSFER_PROTOCOL_VERSION if packet.content_param > 0 => {
                Ok(VncVendorFileActions {
                    capabilities_changed: self.advertise(),
                    ..Default::default()
                })
            }
            RFB_FILE_TRANSFER_ACCESS => {
                let mut actions = VncVendorFileActions::default();
                // LibVNCServer/UltraVNC signals permission via size (1 = permit, -1/0 = deny)
                // with content_param == 0.
                let next_enabled = packet.size == 1;
                let next = if next_enabled { UltraPermission::Granted } else { UltraPermission::Denied };
                let previous = std::mem::replace(&mut self.permission, next);
                actions.capabilities_changed = matches!(previous, UltraPermission::Granted) != next_enabled
                    || matches!(previous, UltraPermission::Requested { .. } | UltraPermission::Advertised);
                if let UltraPermission::Requested { request_id, path } = previous {
                    if next_enabled {
                        actions.messages.push(self.request_list(request_id, path)?);
                    } else {
                        actions.events.push(RemoteDesktopHelperEvent::VncRemoteFileListFailed { request_id });
                    }
                }
                Ok(actions)
            }
            RFB_DIR_PACKET => self.handle_dir_packet(packet),
            RFB_FILE_HEADER => {
                // On success (size != -1), LibVNCServer/UltraVNC writes a trailing 4-byte
                // big-endian high file size outside the packet length field.
                let size_high = if packet.size == u32::MAX {
                    None
                } else {
                    let bytes = read_exact_array::<4, _>(reader).map_err(|error| {
                        format!("UltraVNC file header high size read failed: {error}")
                    })?;
                    Some(be_u32(&bytes))
                };
                self.handle_file_header(packet, size_high)
            }
            RFB_FILE_PACKET => self.handle_file_packet(packet),
            RFB_END_OF_FILE => self.handle_end_of_file(),
            RFB_ABORT_FILE_TRANSFER => Ok(self.handle_abort()),
            RFB_FILE_ACCEPT_HEADER => self.handle_file_accept_header(packet),
            RFB_COMMAND_RETURN => Ok(VncVendorFileActions::default()),
            _ => Ok(VncVendorFileActions::default()),
        }
    }

    fn handle_dir_packet(&mut self, packet: UltraVncPacket) -> Result<VncVendorFileActions, String> {
        let Some(pending) = self.pending_list.as_mut() else {
            return Ok(VncVendorFileActions::default());
        };
        if packet.payload.is_empty() && packet.content_param != RFB_A_DRIVES_LIST {
            let finished = self.pending_list.take().unwrap();
            self.listings
                .insert(finished.path.clone(), finished.entries.clone());
            return Ok(VncVendorFileActions {
                messages: Vec::new(),
                events: vec![RemoteDesktopHelperEvent::VncRemoteFilesListed {
                    request_id: finished.request_id,
                    path: finished.path,
                    entries: finished.entries,
                }],
                capabilities_changed: false,
            });
        }

        match packet.content_param {
            RFB_A_DRIVES_LIST => {
                let mut entries = Vec::new();
                for token in packet.payload.split(|b| *b == 0) {
                    if token.len() < 2 {
                        continue;
                    }
                    let Ok(text) = std::str::from_utf8(token) else {
                        continue;
                    };
                    let drive = text.get(..2).unwrap_or("");
                    if drive.len() == 2
                        && drive.as_bytes()[0].is_ascii_alphabetic()
                        && drive.as_bytes()[1] == b':'
                    {
                        entries.push(RemoteDesktopRemoteFileEntry {
                            name: drive.to_string(),
                            path: format!("{drive}\\"),
                            kind: RemoteDesktopRemoteFileKind::Directory,
                            size: None,
                            modified_seconds: None,
                        });
                    }
                }
                let finished = self.pending_list.take().unwrap();
                self.listings.insert(finished.path.clone(), entries.clone());
                Ok(VncVendorFileActions {
                    messages: Vec::new(),
                    events: vec![RemoteDesktopHelperEvent::VncRemoteFilesListed {
                        request_id: finished.request_id,
                        path: finished.path,
                        entries,
                    }],
                    capabilities_changed: false,
                })
            }
            RFB_A_DIRECTORY => {
                if packet.payload.len() > ULTRAVNC_FIND_DATA_HEADER_BYTES {
                    // RFB_FIND_DATA uses Win32/Intel little-endian 32-bit fields.
                    let attrs = u32::from_le_bytes(packet.payload[0..4].try_into().unwrap());
                    let size_high =
                        u64::from(u32::from_le_bytes(packet.payload[28..32].try_into().unwrap()));
                    let size_low =
                        u64::from(u32::from_le_bytes(packet.payload[32..36].try_into().unwrap()));
                    let size = (size_high << 32) | size_low;
                    let name_bytes = &packet.payload[ULTRAVNC_FIND_DATA_HEADER_BYTES..];
                    let name_end = name_bytes
                        .iter()
                        .position(|b| *b == 0)
                        .unwrap_or(name_bytes.len());
                    if let Ok(name) = std::str::from_utf8(&name_bytes[..name_end])
                        && validate_ultravnc_entry_name(name).is_ok()
                        && pending.entries.len() < 10_000
                    {
                        let is_dir = attrs & WIN32_FILE_ATTRIBUTE_DIRECTORY != 0;
                        let child_path = ultravnc_child_path(&pending.path, name);
                        if validate_ultravnc_remote_path(&child_path).is_ok() {
                            pending.entries.push(RemoteDesktopRemoteFileEntry {
                                name: name.to_string(),
                                path: child_path,
                                kind: if is_dir {
                                    RemoteDesktopRemoteFileKind::Directory
                                } else {
                                    RemoteDesktopRemoteFileKind::File
                                },
                                size: (!is_dir).then_some(size),
                                modified_seconds: None,
                            });
                        }
                    }
                }
                Ok(VncVendorFileActions::default())
            }
            _ => Ok(VncVendorFileActions::default()),
        }
    }

    fn handle_file_header(
        &mut self,
        packet: UltraVncPacket,
        size_high: Option<u32>,
    ) -> Result<VncVendorFileActions, String> {
        let Some(download) = self.active_download.as_mut() else {
            return Ok(VncVendorFileActions::default());
        };
        let Some(size_high) = size_high else {
            return Ok(self.fail_active_download(RemoteDesktopFileTransferFailureKind::Remote));
        };
        let full_size = (u64::from(size_high) << 32) | u64::from(packet.size);
        if full_size > MAX_ULTRAVNC_FILE_BYTES {
            let mut actions = self.fail_active_download(RemoteDesktopFileTransferFailureKind::Remote);
            actions.messages.push(encode_ultravnc_packet(
                RFB_FILE_HEADER,
                0,
                u32::MAX,
                &[],
            ));
            return Ok(actions);
        }
        if let Some(current) = download.current.as_mut() {
            current.expected_bytes = Some(full_size);
        }
        // Acknowledge the server's file header so it starts streaming rfbFilePacket chunks.
        Ok(VncVendorFileActions {
            messages: vec![encode_ultravnc_packet(RFB_FILE_HEADER, 0, 0, &[])],
            events: Vec::new(),
            capabilities_changed: false,
        })
    }

    fn handle_file_packet(
        &mut self,
        packet: UltraVncPacket,
    ) -> Result<VncVendorFileActions, String> {
        if self.canceling_download.is_some() {
            return Ok(VncVendorFileActions::default());
        }
        let Some(download) = self.active_download.as_mut() else {
            return Ok(VncVendorFileActions::default());
        };
        let Some(current) = download.current.as_mut() else {
            return Ok(VncVendorFileActions::default());
        };
        let remaining = MAX_ULTRAVNC_FILE_BYTES.saturating_sub(current.received_bytes);
        // UltraVNC/LibVNCServer signals compressed file chunks via size != 0 (0 = raw, 1 = zlib).
        let decoded = if packet.size != 0 {
            let mut inflater = ZlibDecoder::new(packet.payload.as_slice()).take(remaining + 1);
            let mut out = Vec::new();
            if inflater.read_to_end(&mut out).is_err() {
                return Ok(self.fail_active_download(RemoteDesktopFileTransferFailureKind::Remote));
            }
            if out.len() as u64 > remaining {
                let mut actions =
                    self.fail_active_download(RemoteDesktopFileTransferFailureKind::Remote);
                actions.messages.push(encode_ultravnc_packet(
                    RFB_ABORT_FILE_TRANSFER,
                    0,
                    0,
                    &[],
                ));
                return Ok(actions);
            }
            out
        } else {
            if packet.payload.len() as u64 > remaining {
                let mut actions =
                    self.fail_active_download(RemoteDesktopFileTransferFailureKind::Remote);
                actions.messages.push(encode_ultravnc_packet(
                    RFB_ABORT_FILE_TRANSFER,
                    0,
                    0,
                    &[],
                ));
                return Ok(actions);
            }
            packet.payload
        };

        if current.temporary_file.write_all(&decoded).is_err() {
            return Ok(self.fail_active_download(RemoteDesktopFileTransferFailureKind::Local));
        }
        current.received_bytes = current.received_bytes.saturating_add(decoded.len() as u64);
        download.transferred_bytes = download
            .transferred_bytes
            .saturating_add(decoded.len() as u64);

        let mut actions = VncVendorFileActions::default();
        if download
            .transferred_bytes
            .saturating_sub(download.last_reported_bytes)
            >= ULTRAVNC_DOWNLOAD_PROGRESS_INTERVAL_BYTES
        {
            download.last_reported_bytes = download.transferred_bytes;
            actions
                .events
                .push(RemoteDesktopHelperEvent::VncFileTransferProgress {
                    transfer_id: download.transfer_id.clone(),
                    file_name: current.plan.entry.name.clone(),
                    transferred_bytes: download.transferred_bytes,
                    total_bytes: download.total_bytes,
                    completed_files: download.completed_files,
                    total_files: download.total_files,
                });
        }
        Ok(actions)
    }

    fn handle_end_of_file(&mut self) -> Result<VncVendorFileActions, String> {
        if self.canceling_download.take().is_some() {
            return Ok(VncVendorFileActions::default());
        }
        let Some(mut download) = self.active_download.take() else {
            return Ok(VncVendorFileActions::default());
        };
        let Some(current) = download.current.take() else {
            return Ok(VncVendorFileActions::default());
        };
        if let Some(expected) = current.expected_bytes
            && current.received_bytes != expected
        {
            return Ok(VncVendorFileActions {
                messages: Vec::new(),
                events: vec![RemoteDesktopHelperEvent::VncFileTransferFailed {
                    transfer_id: download.transfer_id,
                    kind: RemoteDesktopFileTransferFailureKind::Remote,
                }],
                capabilities_changed: false,
            });
        }
        let committed = match commit_ultra_download_file(current, download.conflict_policy) {
            Ok(path) => path,
            Err(_) => {
                return Ok(VncVendorFileActions {
                    messages: Vec::new(),
                    events: vec![RemoteDesktopHelperEvent::VncFileTransferFailed {
                        transfer_id: download.transfer_id,
                        kind: RemoteDesktopFileTransferFailureKind::Local,
                    }],
                    capabilities_changed: false,
                });
            }
        };
        download.completed_files = download.completed_files.saturating_add(1);
        download.completed_paths.push(committed);

        let mut actions = VncVendorFileActions::default();
        if let Some(next_request) = download.start_next()? {
            actions.messages.push(next_request);
            self.active_download = Some(download);
        } else {
            actions
                .events
                .push(RemoteDesktopHelperEvent::VncFileTransferCompleted {
                    transfer_id: download.transfer_id,
                    paths: download.completed_paths,
                    skipped_files: download.skipped_files,
                });
        }
        Ok(actions)
    }

    fn handle_file_accept_header(
        &mut self,
        packet: UltraVncPacket,
    ) -> Result<VncVendorFileActions, String> {
        let Some(mut batch) = self.active_upload.take() else {
            return Ok(VncVendorFileActions::default());
        };
        let Some(item) = batch.current.take() else {
            return Ok(VncVendorFileActions::default());
        };
        if packet.size == u32::MAX {
            return Ok(VncVendorFileActions {
                messages: Vec::new(),
                events: vec![RemoteDesktopHelperEvent::VncFileTransferFailed {
                    transfer_id: batch.transfer_id,
                    kind: RemoteDesktopFileTransferFailureKind::Remote,
                }],
                capabilities_changed: false,
            });
        }

        let mut actions = VncVendorFileActions::default();
        let Ok(mut file) = File::open(&item.local_path) else {
            actions.messages.push(encode_ultravnc_packet(
                RFB_ABORT_FILE_TRANSFER,
                0,
                0,
                &[],
            ));
            actions
                .events
                .push(RemoteDesktopHelperEvent::VncFileTransferFailed {
                    transfer_id: batch.transfer_id,
                    kind: RemoteDesktopFileTransferFailureKind::Local,
                });
            return Ok(actions);
        };
        let mut buffer = vec![0u8; ULTRAVNC_FILE_CHUNK_BYTES];
        loop {
            let read = match file.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    actions.messages.push(encode_ultravnc_packet(
                        RFB_ABORT_FILE_TRANSFER,
                        0,
                        0,
                        &[],
                    ));
                    actions
                        .events
                        .push(RemoteDesktopHelperEvent::VncFileTransferFailed {
                            transfer_id: batch.transfer_id,
                            kind: RemoteDesktopFileTransferFailureKind::Local,
                        });
                    return Ok(actions);
                }
            };
            let chunk = &buffer[..read];
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
            let compressed = encoder
                .write_all(chunk)
                .and_then(|()| encoder.finish())
                .ok()
                .filter(|c| c.len() < chunk.len());
            if let Some(compressed) = compressed {
                actions.messages.push(encode_ultravnc_packet(
                    RFB_FILE_PACKET,
                    0,
                    1,
                    &compressed,
                ));
            } else {
                actions.messages.push(encode_ultravnc_packet(
                    RFB_FILE_PACKET,
                    0,
                    0,
                    chunk,
                ));
            }
        }
        actions
            .messages
            .push(encode_ultravnc_packet(RFB_END_OF_FILE, 0, 0, &[]));
        batch.completed_paths.push(item.local_path);

        if let Some(next_offer) = batch.offer_next() {
            actions.messages.push(next_offer);
            self.active_upload = Some(batch);
        } else {
            actions
                .events
                .push(RemoteDesktopHelperEvent::VncFileTransferCompleted {
                    transfer_id: batch.transfer_id,
                    paths: batch.completed_paths,
                    skipped_files: 0,
                });
        }
        Ok(actions)
    }

    fn handle_abort(&mut self) -> VncVendorFileActions {
        let mut actions = VncVendorFileActions::default();
        if matches!(self.permission, UltraPermission::Requested { .. })
            && let UltraPermission::Requested { request_id, .. } =
                std::mem::replace(&mut self.permission, UltraPermission::Denied)
        {
            actions.capabilities_changed = true;
            actions.events.push(RemoteDesktopHelperEvent::VncRemoteFileListFailed { request_id });
        }
        self.canceling_download = None;
        if let Some(download) = self.active_download.take() {
            actions
                .events
                .push(RemoteDesktopHelperEvent::VncFileTransferFailed {
                    transfer_id: download.transfer_id,
                    kind: RemoteDesktopFileTransferFailureKind::Remote,
                });
        }
        if let Some(upload) = self.active_upload.take() {
            actions
                .events
                .push(RemoteDesktopHelperEvent::VncFileTransferFailed {
                    transfer_id: upload.transfer_id,
                    kind: RemoteDesktopFileTransferFailureKind::Remote,
                });
        }
        actions
    }

    fn fail_active_download(
        &mut self,
        kind: RemoteDesktopFileTransferFailureKind,
    ) -> VncVendorFileActions {
        let Some(download) = self.active_download.take() else {
            return VncVendorFileActions::default();
        };
        VncVendorFileActions {
            messages: Vec::new(),
            events: vec![RemoteDesktopHelperEvent::VncFileTransferFailed {
                transfer_id: download.transfer_id,
                kind,
            }],
            capabilities_changed: false,
        }
    }
}

fn commit_ultra_download_file(
    mut current: ActiveUltraDownloadFile,
    conflict_policy: RemoteDesktopFileConflictPolicy,
) -> Result<PathBuf, String> {
    current
        .temporary_file
        .as_file_mut()
        .flush()
        .map_err(|error| format!("UltraVNC download flush failed: {error}"))?;
    let target = match conflict_policy {
        RemoteDesktopFileConflictPolicy::Overwrite => current.plan.target_path,
        RemoteDesktopFileConflictPolicy::Skip | RemoteDesktopFileConflictPolicy::Rename => {
            unique_ultra_download_target(&current.plan.target_path, &HashSet::new())?
        }
    };
    let temp_path = current.temporary_file.into_temp_path();
    durable_replace(temp_path.as_ref(), &target)
        .map_err(|error| format!("UltraVNC download commit failed: {error}"))?;
    let _ = temp_path.keep();
    Ok(target)
}

fn unique_ultra_download_target(
    requested: &Path,
    reserved: &HashSet<PathBuf>,
) -> Result<PathBuf, String> {
    if !requested.exists() && !reserved.contains(requested) {
        return Ok(requested.to_path_buf());
    }
    let parent = requested
        .parent()
        .ok_or_else(|| "UltraVNC download target has no parent directory.".to_string())?;
    let stem = requested
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let ext = requested.extension().and_then(|e| e.to_str());
    for index in 1..=10_000u32 {
        let name = match ext {
            Some(ext) => format!("{stem} ({index}).{ext}"),
            None => format!("{stem} ({index})"),
        };
        let candidate = parent.join(name);
        if !candidate.exists() && !reserved.contains(&candidate) {
            return Ok(candidate);
        }
    }
    Err("UltraVNC download target conflict limit exceeded.".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn read_wire_after_type(bytes: &[u8]) -> UltraVncPacket {
        assert_eq!(bytes[0], ULTRAVNC_FILE_TRANSFER_MESSAGE_TYPE);
        read_ultravnc_packet(&mut Cursor::new(&bytes[1..])).unwrap()
    }

    #[test]
    fn ultravnc_access_activates_session_and_lists_drives_and_directory() {
        let mut session = UltraVncFileSession::default();
        assert!(!session.is_enabled());
        assert!(session.request_list("unknown".into(), String::new()).is_err());
        assert!(session.advertise());
        let probe = session.request_list("denied".into(), String::new()).unwrap();
        assert_eq!(probe, [7, 7, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0]);

        // Raw LibVNCServer rfbFileTransferAccess Deny packet: content_param=0, size=-1 (0xFFFFFFFF), len=0.
        let deny_wire: [u8; 11] = [
            RFB_FILE_TRANSFER_ACCESS,
            0,
            0,
            0xff,
            0xff,
            0xff,
            0xff,
            0,
            0,
            0,
            0,
        ];
        let deny_actions = session
            .observe_server_message(&mut Cursor::new(&deny_wire))
            .unwrap();
        assert!(deny_actions.capabilities_changed);
        assert!(matches!(deny_actions.events.as_slice(), [RemoteDesktopHelperEvent::VncRemoteFileListFailed { request_id }] if request_id == "denied"));
        assert!(!session.advertise());
        assert!(!session.is_enabled());

        let mut session = UltraVncFileSession::default();
        let version = [RFB_FILE_TRANSFER_PROTOCOL_VERSION, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(session.observe_server_message(&mut version.as_slice()).unwrap().capabilities_changed);
        session.request_list("req-1".into(), String::new()).unwrap();
        // Raw LibVNCServer rfbFileTransferAccess Permit packet: content_param=0, size=1, len=0.
        let permit_wire: [u8; 11] = [RFB_FILE_TRANSFER_ACCESS, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        let actions = session
            .observe_server_message(&mut Cursor::new(&permit_wire))
            .unwrap();
        assert!(actions.capabilities_changed);
        assert!(session.is_enabled());

        // Request root drives list.
        let [req] = actions.messages.as_slice() else { panic!("permission must resume the listing"); };
        let req_pkt = read_wire_after_type(req);
        assert_eq!(req_pkt.content_type, RFB_DIR_CONTENT_REQUEST);
        assert_eq!(req_pkt.content_param, RFB_R_DRIVES_LIST);

        let drives_pkt =
            encode_ultravnc_packet(RFB_DIR_PACKET, RFB_A_DRIVES_LIST, 0, b"C:l\0D:f\0");
        let actions = session
            .observe_server_message(&mut Cursor::new(&drives_pkt[1..]))
            .unwrap();
        assert_eq!(actions.events.len(), 1);
        let RemoteDesktopHelperEvent::VncRemoteFilesListed { entries, .. } = &actions.events[0]
        else {
            panic!("expected VncRemoteFilesListed");
        };
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, "C:\\");
        assert_eq!(entries[1].path, "D:\\");

        // Reject traversal path.
        assert!(session.request_list("req-bad".into(), "C:\\..\\Windows".into()).is_err());

        // List directory C:\Docs.
        let req = session.request_list("req-2".into(), "C:\\Docs".into()).unwrap();
        let req_pkt = read_wire_after_type(&req);
        assert_eq!(req_pkt.content_param, RFB_R_DIR_CONTENT);
        assert_eq!(req_pkt.payload, b"C:\\Docs\\\0");

        let mut entry_payload = vec![0u8; ULTRAVNC_FIND_DATA_HEADER_BYTES];
        entry_payload[32..36].copy_from_slice(&12u32.to_le_bytes());
        entry_payload.extend_from_slice(b"hello.txt\0");
        let item_pkt = encode_ultravnc_packet(RFB_DIR_PACKET, RFB_A_DIRECTORY, 0, &entry_payload);
        assert!(
            session
                .observe_server_message(&mut Cursor::new(&item_pkt[1..]))
                .unwrap()
                .events
                .is_empty()
        );
        let mut dir_payload = vec![0u8; ULTRAVNC_FIND_DATA_HEADER_BYTES];
        dir_payload[0..4].copy_from_slice(&WIN32_FILE_ATTRIBUTE_DIRECTORY.to_le_bytes());
        dir_payload.extend_from_slice(b"sub\0");
        let dir_pkt = encode_ultravnc_packet(RFB_DIR_PACKET, RFB_A_DIRECTORY, 0, &dir_payload);
        session
            .observe_server_message(&mut Cursor::new(&dir_pkt[1..]))
            .unwrap();
        let end_pkt = encode_ultravnc_packet(RFB_DIR_PACKET, 0, 0, &[]);
        let actions = session
            .observe_server_message(&mut Cursor::new(&end_pkt[1..]))
            .unwrap();
        let RemoteDesktopHelperEvent::VncRemoteFilesListed { entries, .. } = &actions.events[0]
        else {
            panic!("expected VncRemoteFilesListed");
        };
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "hello.txt");
        assert_eq!(entries[0].path, "C:\\Docs\\hello.txt");
        assert_eq!(entries[0].size, Some(12));
        assert_eq!(entries[1].name, "sub");
        assert_eq!(entries[1].kind, RemoteDesktopRemoteFileKind::Directory);
    }

    #[test]
    fn ultravnc_download_inflates_zlib_chunks_and_commits_atomically() {
        let mut session = UltraVncFileSession::default();
        let access: [u8; 11] = [RFB_FILE_TRANSFER_ACCESS, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        session
            .observe_server_message(&mut Cursor::new(&access))
            .unwrap();
        session.listings.insert(
            "C:\\Docs".into(),
            vec![RemoteDesktopRemoteFileEntry {
                name: "report.txt".into(),
                path: "C:\\Docs\\report.txt".into(),
                kind: RemoteDesktopRemoteFileKind::File,
                size: Some(11),
                modified_seconds: None,
            }],
        );

        let dest = tempfile::tempdir().unwrap();
        let start = session
            .start_download(
                "dl-1".into(),
                vec!["C:\\Docs\\report.txt".into()],
                dest.path().to_path_buf(),
                RemoteDesktopFileConflictPolicy::Overwrite,
            )
            .unwrap();
        assert_eq!(start.messages.len(), 1);
        let req_pkt = read_wire_after_type(&start.messages[0]);
        assert_eq!(req_pkt.content_type, RFB_FILE_TRANSFER_REQUEST);
        assert_eq!(req_pkt.size, 1);

        let mut hdr = encode_ultravnc_packet(RFB_FILE_HEADER, 0, 11, b"report.txt\0");
        push_be_u32(&mut hdr, 0);
        let hdr_actions = session
            .observe_server_message(&mut Cursor::new(&hdr[1..]))
            .unwrap();
        assert_eq!(hdr_actions.messages.len(), 1);
        let ack_pkt = read_wire_after_type(&hdr_actions.messages[0]);
        assert_eq!(ack_pkt.content_type, RFB_FILE_HEADER);
        assert_eq!(ack_pkt.size, 0);

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(b"hello world").unwrap();
        let compressed = enc.finish().unwrap();
        let data = encode_ultravnc_packet(RFB_FILE_PACKET, 0, 1, &compressed);
        session
            .observe_server_message(&mut Cursor::new(&data[1..]))
            .unwrap();

        let eof = encode_ultravnc_packet(RFB_END_OF_FILE, 0, 0, &[]);
        let done = session
            .observe_server_message(&mut Cursor::new(&eof[1..]))
            .unwrap();
        let [RemoteDesktopHelperEvent::VncFileTransferCompleted { paths, .. }] =
            done.events.as_slice()
        else {
            panic!("expected VncFileTransferCompleted");
        };
        assert_eq!(std::fs::read(&paths[0]).unwrap(), b"hello world");
    }

    #[test]
    fn ultravnc_upload_offers_streams_chunks_on_accept_and_completes() {
        let mut session = UltraVncFileSession::default();
        let access: [u8; 11] = [RFB_FILE_TRANSFER_ACCESS, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        session
            .observe_server_message(&mut Cursor::new(&access))
            .unwrap();
        session.listings.insert("C:\\Upload".into(), Vec::new());

        let src_dir = tempfile::tempdir().unwrap();
        let src_file = src_dir.path().join("payload.bin");
        let payload_bytes = vec![b'A'; 4096];
        std::fs::write(&src_file, &payload_bytes).unwrap();

        let offer = session
            .start_upload("up-1", &[src_file.clone()], Some("C:\\Upload"))
            .unwrap();
        let mut offer_cursor = Cursor::new(&offer[1..]);
        let offer_pkt = read_ultravnc_packet(&mut offer_cursor).unwrap();
        assert_eq!(offer_pkt.content_type, RFB_FILE_TRANSFER_OFFER);
        assert_eq!(offer_pkt.size, 4096);
        assert_eq!(offer_pkt.payload, b"C:\\Upload\\payload.bin\0");
        let high_size = read_exact_array::<4, _>(&mut offer_cursor).unwrap();
        assert_eq!(be_u32(&high_size), 0);
        assert_eq!(offer_cursor.position() as usize, offer.len() - 1);

        let accept = encode_ultravnc_packet(RFB_FILE_ACCEPT_HEADER, 0, 0, &[]);
        let actions = session
            .observe_server_message(&mut Cursor::new(&accept[1..]))
            .unwrap();
        assert!(actions.messages.len() >= 2);
        let data_pkt = read_wire_after_type(&actions.messages[0]);
        assert_eq!(data_pkt.content_type, RFB_FILE_PACKET);
        assert_eq!(data_pkt.content_param, 0);
        assert_eq!(data_pkt.size, 1); // compressible payload uses zlib (size == 1)
        let mut decoded = Vec::new();
        ZlibDecoder::new(data_pkt.payload.as_slice())
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, payload_bytes);
        let eof_pkt = read_wire_after_type(actions.messages.last().unwrap());
        assert_eq!(eof_pkt.content_type, RFB_END_OF_FILE);
        assert!(matches!(
            actions.events.as_slice(),
            [RemoteDesktopHelperEvent::VncFileTransferCompleted { .. }]
        ));

        // Remote command encoders validate paths.
        assert!(encode_ultravnc_mkdir("C:\\Upload\\New").is_ok());
        assert!(encode_ultravnc_delete("C:\\Upload\\old.txt").is_ok());
        assert!(encode_ultravnc_rename("C:\\Upload\\a", "C:\\Upload\\b").is_ok());
        assert!(encode_ultravnc_delete("C:\\..\\evil").is_err());
    }
}
