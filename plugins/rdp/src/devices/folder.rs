// Copyright (C) 2026 AnalyseDeCircuit
// SPDX-License-Identifier: GPL-3.0-only

use super::*;
use cap_std::fs::{Dir, File, Metadata, OpenOptions, ReadDir};
use std::{
    collections::HashMap,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

enum OpenNode {
    File(File),
    Directory {
        dir: Dir,
        search: Option<(ReadDir, String)>,
    },
}
impl OpenNode {
    fn metadata(&self) -> io::Result<Metadata> {
        match self {
            Self::File(f) => f.metadata(),
            Self::Directory { dir, .. } => dir.dir_metadata(),
        }
    }

}

struct OpenHandle {
    node: OpenNode,
    path: PathBuf,
    delete_on_close: bool,
}

pub(super) struct SharedFolder {
    root: Dir,
    writable: bool,
    handles: HashMap<u32, OpenHandle>,
    next: u32,
}

fn is_root(path: &Path) -> bool {
    path == Path::new(".")
}

const DELETE_SLOT_PREFIX: &str = ".oxideterm-delete-";

fn is_delete_slot(name: &str) -> bool {
    cfg!(unix) && name.get(..DELETE_SLOT_PREFIX.len()).is_some_and(|prefix|
        prefix.eq_ignore_ascii_case(DELETE_SLOT_PREFIX)
            && uuid::Uuid::try_parse(&name[DELETE_SLOT_PREFIX.len()..]).is_ok())
}

#[cfg(windows)]
fn windows_handle_identity(
    raw_handle: std::os::windows::io::RawHandle,
) -> io::Result<(u32, u32, u32)> {
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(raw_handle as _, &mut info) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

#[cfg(windows)]
fn delete_open_node(root: &Dir, node: OpenNode, path: &Path) -> io::Result<()> {
    use cap_std::fs::OpenOptionsExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo,
        SetFileInformationByHandle,
    };

    let mut options = OpenOptions::new();
    options.custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    let pin = match node {
        OpenNode::File(file) => file,
        OpenNode::Directory { dir, search } => {
            // cap-std directory and enumeration handles deny delete sharing. Keep
            // the same object alive with a metadata handle while releasing them.
            let pin = root.open_with(path, options.access_mode(FILE_READ_ATTRIBUTES))?;
            if windows_handle_identity(pin.as_raw_handle())?
                != windows_handle_identity(dir.as_raw_handle())?
            {
                return Ok(());
            }
            drop(search);
            drop(dir);
            pin
        }
    };
    options
        .access_mode(DELETE | FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
    let target = root.open_with(path, &options)?;
    if windows_handle_identity(target.as_raw_handle())? != windows_handle_identity(pin.as_raw_handle())?
    {
        return Ok(());
    }
    let disposition = FILE_DISPOSITION_INFO { DeleteFile: true };
    // The verified handle is the deletion target; there is no final lookup by name.
    let ok = unsafe {
        SetFileInformationByHandle(
            target.as_raw_handle().cast(),
            FileDispositionInfo,
            (&raw const disposition).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
fn delete_open_node(root: &Dir, node: OpenNode, path: &Path) -> io::Result<()> {
    use cap_std::fs::{DirBuilder, DirBuilderExt as _, MetadataExt as _};
    use rustix::fs::{renameat_with, RenameFlags};
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let parent = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => root.open_dir(parent)?,
        None => root.try_clone()?,
    };
    let open = node.metadata()?;
    let current = parent.symlink_metadata(name)?;
    if (current.dev(), current.ino()) != (open.dev(), open.ino()) {
        return Ok(());
    }

    // POSIX unlinkat has no expected-inode parameter. Move the candidate away
    // from the editor's live pathname before deciding which object to unlink.
    let slot = format!("{DELETE_SLOT_PREFIX}{}", uuid::Uuid::new_v4());
    parent.create_dir_with(&slot, DirBuilder::new().mode(0o700))?;
    let result = (|| -> io::Result<()> {
        let private = parent.open_dir(&slot)?;
        renameat_with(&parent, name, &private, name, RenameFlags::NOREPLACE)?;
        finish_staged_delete(&parent, &private, name, &open)
    })();
    // Only remove an empty slot; a failed rollback must not discard its contents.
    let cleanup = parent.remove_dir(&slot);
    result.and(cleanup)
}

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
fn finish_staged_delete(
    parent: &Dir, private: &Dir, name: &std::ffi::OsStr, open: &Metadata,
) -> io::Result<()> {
    use cap_std::fs::MetadataExt as _;
    use rustix::fs::{renameat_with, RenameFlags};
    let removed = private.symlink_metadata(name).and_then(|meta| {
        if (meta.dev(), meta.ino()) != (open.dev(), open.ino()) {
            return Ok(false);
        }
        if open.is_dir() {
            private.remove_dir(name)?;
        } else {
            private.remove_file(name)?;
        }
        Ok(true)
    });
    if matches!(removed, Ok(true)) {
        return Ok(());
    }
    // On a rollback collision, both the new save and the staged file keep their contents.
    renameat_with(private, name, parent, name, RenameFlags::NOREPLACE)?;
    removed.map(|_| ())
}

#[cfg(not(any(windows, target_vendor = "apple", target_os = "linux", target_os = "android")))]
fn delete_open_node(_: &Dir, _: OpenNode, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

impl SharedFolder {
    pub(super) fn open(path: &Path, writable: bool) -> io::Result<Self> {
        if !path.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            root: Dir::open_ambient_dir(path, cap_std::ambient_authority())?,
            writable,
            handles: HashMap::new(),
            next: 1,
        })
    }
    pub(super) fn reset(&mut self) {
        self.handles.clear();
    }

    fn open_node(&mut self, r: &DeviceCreateRequest) -> Result<(u32, Information), NtStatus> {
        if self.handles.len() >= 512 {
            return Err(NtStatus::UNSUCCESSFUL);
        }
        let relative = relative_path(&r.path)?;
        let delete_on_close = r
            .create_options
            .contains(CreateOptions::FILE_DELETE_ON_CLOSE);
        if !self.writable {
            if !(r.create_disposition == CreateDisposition::FILE_OPEN
                || r.create_disposition == CreateDisposition::FILE_OPEN_IF)
                || delete_on_close
                || r.desired_access.intersects(
                    DesiredAccess::GENERIC_WRITE
                        | DesiredAccess::GENERIC_ALL
                        | DesiredAccess::DELETE
                        | DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
                        | DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY
                        | DesiredAccess::FILE_WRITE_ATTRIBUTES
                        | DesiredAccess::FILE_WRITE_EA
                        | DesiredAccess::WRITE_DAC
                        | DesiredAccess::WRITE_OWNER
                        | DesiredAccess::FILE_DELETE_CHILD,
                )
            {
                return Err(NtStatus::ACCESS_DENIED);
            }
        } else if delete_on_close && is_root(&relative) {
            return Err(NtStatus::ACCESS_DENIED);
        }

        let want_dir = r.create_options.contains(CreateOptions::FILE_DIRECTORY_FILE);
        let want_non_dir = r
            .create_options
            .contains(CreateOptions::FILE_NON_DIRECTORY_FILE);
        if want_dir && want_non_dir {
            return Err(NtStatus::INVALID_PARAMETER);
        }

        let existing = match self.root.symlink_metadata(&relative) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(status(err)),
        };
        if let Some(meta) = existing.as_ref()
            && !meta.is_file()
            && !meta.is_dir()
        {
            return Err(NtStatus::ACCESS_DENIED);
        }

        let (node, info) = if existing.as_ref().is_some_and(Metadata::is_dir)
            || (existing.is_none() && want_dir)
        {
            if want_non_dir {
                return Err(NtStatus::FILE_IS_A_DIRECTORY);
            }
            let info = match r.create_disposition {
                CreateDisposition::FILE_OPEN => {
                    if existing.is_none() {
                        return Err(NtStatus::NO_SUCH_FILE);
                    }
                    Information::FILE_OPENED
                }
                CreateDisposition::FILE_CREATE => {
                    if existing.is_some() {
                        return Err(NtStatus::OBJECT_NAME_COLLISION);
                    }
                    self.root.create_dir(&relative).map_err(status)?;
                    Information::FILE_CREATED
                }
                CreateDisposition::FILE_OPEN_IF => {
                    if existing.is_none() {
                        if !self.writable {
                            return Err(NtStatus::ACCESS_DENIED);
                        }
                        self.root.create_dir(&relative).map_err(status)?;
                        Information::FILE_CREATED
                    } else {
                        Information::FILE_OPENED
                    }
                }
                _ => return Err(NtStatus::FILE_IS_A_DIRECTORY),
            };
            (
                OpenNode::Directory {
                    dir: self.root.open_dir(&relative).map_err(status)?,
                    search: None,
                },
                info,
            )
        } else {
            if want_dir {
                return Err(NtStatus::NOT_A_DIRECTORY);
            }
            let mut opts = OpenOptions::new();
            opts.read(true);
            let needs_write = self.writable
                && r.desired_access.intersects(
                    DesiredAccess::GENERIC_WRITE
                        | DesiredAccess::GENERIC_ALL
                        | DesiredAccess::FILE_WRITE_DATA_OR_FILE_ADD_FILE
                        | DesiredAccess::FILE_APPEND_DATA_OR_FILE_ADD_SUBDIRECTORY,
                );
            let info = match r.create_disposition {
                CreateDisposition::FILE_OPEN => {
                    if existing.is_none() {
                        return Err(NtStatus::NO_SUCH_FILE);
                    }
                    if needs_write {
                        opts.write(true);
                    }
                    Information::FILE_OPENED
                }
                CreateDisposition::FILE_CREATE => {
                    if existing.is_some() {
                        return Err(NtStatus::OBJECT_NAME_COLLISION);
                    }
                    opts.write(true).create_new(true);
                    Information::FILE_CREATED
                }
                CreateDisposition::FILE_OPEN_IF => {
                    if existing.is_none() {
                        if !self.writable {
                            return Err(NtStatus::NO_SUCH_FILE);
                        }
                        opts.write(true).create(true);
                        Information::FILE_CREATED
                    } else {
                        if needs_write {
                            opts.write(true);
                        }
                        Information::FILE_OPENED
                    }
                }
                CreateDisposition::FILE_OVERWRITE => {
                    if existing.is_none() {
                        return Err(NtStatus::NO_SUCH_FILE);
                    }
                    opts.write(true).truncate(true);
                    Information::FILE_OVERWRITTEN
                }
                CreateDisposition::FILE_OVERWRITE_IF => {
                    opts.write(true).create(true).truncate(true);
                    if existing.is_some() {
                        Information::FILE_OVERWRITTEN
                    } else {
                        Information::FILE_CREATED
                    }
                }
                CreateDisposition::FILE_SUPERSEDE => {
                    opts.write(true).create(true).truncate(true);
                    if existing.is_some() {
                        Information::FILE_SUPERSEDED
                    } else {
                        Information::FILE_CREATED
                    }
                }
                _ => return Err(NtStatus::INVALID_PARAMETER),
            };
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt as _;
                opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
            }
            let file = self.root.open_with(&relative, &opts).map_err(status)?;
            if !file.metadata().map_err(status)?.is_file() {
                return Err(NtStatus::ACCESS_DENIED);
            }
            (OpenNode::File(file), info)
        };
        while self.handles.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1).max(1);
        }
        let id = self.next;
        self.next = self.next.wrapping_add(1).max(1);
        self.handles.insert(
            id,
            OpenHandle {
                node,
                path: relative,
                delete_on_close,
            },
        );
        Ok((id, info))
    }

    fn entry(
        &mut self,
        r: &ServerDriveQueryDirectoryRequest,
    ) -> Result<FileInformationClass, NtStatus> {
        let Some(OpenHandle {
            node: OpenNode::Directory { dir, search },
            ..
        }) = self.handles.get_mut(&r.device_io_request.file_id)
        else {
            return Err(NtStatus::INVALID_HANDLE);
        };
        if r.initial_query != 0 {
            let pattern = r.path.rsplit(['\\', '/']).next().unwrap_or("*");
            *search = Some((dir.entries().map_err(status)?, pattern.to_lowercase()));
        }
        let (entries, pattern) = search.as_mut().ok_or(NtStatus::NO_MORE_FILES)?;
        for item in entries {
            let item = item.map_err(status)?;
            let Ok(name) = item.file_name().into_string() else {
                continue;
            };
            if is_delete_slot(&name) || !name_matches(pattern, &name.to_lowercase()) {
                continue;
            }
            let Ok(meta) = dir.symlink_metadata(&name) else {
                continue;
            };
            if !meta.is_file() && !meta.is_dir() {
                continue;
            }
            let (creation, access, modified) = times(&meta);
            let size = meta.len().min(i64::MAX as u64) as i64;
            let a = attrs(&meta, self.writable);
            return Ok(match r.file_info_class_lvl {
                FileInformationClassLevel::FILE_BOTH_DIRECTORY_INFORMATION => {
                    FileInformationClass::BothDirectory(FileBothDirectoryInformation::new(
                        creation, access, modified, modified, size, a, name,
                    ))
                }
                FileInformationClassLevel::FILE_FULL_DIRECTORY_INFORMATION => {
                    FileInformationClass::FullDirectory(FileFullDirectoryInformation::new(
                        creation, access, modified, modified, size, a, name,
                    ))
                }
                FileInformationClassLevel::FILE_DIRECTORY_INFORMATION => {
                    FileInformationClass::Directory(FileDirectoryInformation::new(
                        creation, access, modified, modified, size, a, name,
                    ))
                }
                FileInformationClassLevel::FILE_NAMES_INFORMATION => {
                    FileInformationClass::Names(FileNamesInformation::new(name))
                }
                _ => return Err(NtStatus::NOT_SUPPORTED),
            });
        }
        Err(if r.initial_query == 0 {
            NtStatus::NO_MORE_FILES
        } else {
            NtStatus::NO_SUCH_FILE
        })
    }

    fn set_information(&mut self, r: &ServerDriveSetInformationRequest) -> NtStatus {
        if !self.writable {
            return NtStatus::ACCESS_DENIED;
        }
        let file_id = r.device_io_request.file_id;
        match &r.set_buffer {
            FileInformationClass::EndOfFile(info) => {
                let Ok(len) = u64::try_from(info.end_of_file) else {
                    return NtStatus::INVALID_PARAMETER;
                };
                let Some(OpenHandle {
                    node: OpenNode::File(file),
                    ..
                }) = self.handles.get_mut(&file_id)
                else {
                    return NtStatus::INVALID_HANDLE;
                };
                file.set_len(len)
                    .map(|()| NtStatus::SUCCESS)
                    .unwrap_or_else(status)
            }
            FileInformationClass::Allocation(info) => {
                let Ok(len) = u64::try_from(info.allocation_size) else {
                    return NtStatus::INVALID_PARAMETER;
                };
                let Some(OpenHandle {
                    node: OpenNode::File(file),
                    ..
                }) = self.handles.get_mut(&file_id)
                else {
                    return NtStatus::INVALID_HANDLE;
                };
                let current_len = match file.metadata() {
                    Ok(meta) => meta.len(),
                    Err(err) => return status(err),
                };
                // Per NT FileAllocationInformation semantics, shrinking allocation
                // truncates EOF, while growing allocation must never extend EOF.
                if len < current_len {
                    file.set_len(len)
                        .map(|()| NtStatus::SUCCESS)
                        .unwrap_or_else(status)
                } else {
                    NtStatus::SUCCESS
                }
            }
            FileInformationClass::Disposition(info) => {
                let Some(handle) = self.handles.get_mut(&file_id) else {
                    return NtStatus::INVALID_HANDLE;
                };
                if is_root(&handle.path) {
                    return NtStatus::ACCESS_DENIED;
                }
                handle.delete_on_close = info.delete_pending != 0;
                NtStatus::SUCCESS
            }
            FileInformationClass::Rename(info) => {
                let Some(old_path) = self.handles.get(&file_id).map(|h| h.path.clone()) else {
                    return NtStatus::INVALID_HANDLE;
                };
                if is_root(&old_path) {
                    return NtStatus::ACCESS_DENIED;
                }
                let new_path = match relative_path(&info.file_name) {
                    Ok(path) if !is_root(&path) => path,
                    Ok(_) => return NtStatus::ACCESS_DENIED,
                    Err(code) => return code,
                };
                if old_path == new_path {
                    return NtStatus::SUCCESS;
                }
                match self.root.symlink_metadata(&new_path) {
                    Ok(meta) => {
                        if !meta.is_file() && !meta.is_dir() {
                            return NtStatus::ACCESS_DENIED;
                        }
                        if info.replace_if_exists == Boolean::False {
                            return NtStatus::OBJECT_NAME_COLLISION;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return status(err),
                }
                if let Err(err) = self.root.rename(&old_path, &self.root, &new_path) {
                    return status(err);
                }
                if let Some(handle) = self.handles.get_mut(&file_id) {
                    handle.path = new_path;
                }
                NtStatus::SUCCESS
            }
            FileInformationClass::Basic(info) => {
                if !self.handles.contains_key(&file_id) {
                    NtStatus::INVALID_HANDLE
                } else if info.creation_time == 0
                    && info.last_access_time == 0
                    && info.last_write_time == 0
                    && info.change_time == 0
                    && info.file_attributes.is_empty()
                {
                    NtStatus::SUCCESS
                } else {
                    NtStatus::NOT_SUPPORTED
                }
            }
            _ => NtStatus::NOT_SUPPORTED,
        }
    }

    pub(super) fn request(&mut self, req: ServerDriveIoRequest) -> PduResult<Vec<SvcMessage>> {
        use ServerDriveIoRequest::*;
        let pdu = match req {
            ServerCreateDriveRequest(r) => {
                let (id, info, code) = match self.open_node(&r) {
                    Ok((id, info)) => (id, info, NtStatus::SUCCESS),
                    Err(code) => (0, Information::empty(), code),
                };
                RdpdrPdu::DeviceCreateResponse(DeviceCreateResponse {
                    device_io_reply: DeviceIoResponse::new(r.device_io_request, code),
                    file_id: id,
                    information: info,
                })
            }
            DeviceCloseRequest(r) => {
                let code = if let Some(handle) = self.handles.remove(&r.device_io_request.file_id) {
                    if self.writable && handle.delete_on_close && !is_root(&handle.path) {
                        match delete_open_node(&self.root, handle.node, &handle.path) {
                            Ok(()) => NtStatus::SUCCESS,
                            Err(err) if err.kind() == io::ErrorKind::NotFound => NtStatus::SUCCESS,
                            Err(err) => status(err),
                        }
                    } else {
                        NtStatus::SUCCESS
                    }
                } else {
                    NtStatus::INVALID_HANDLE
                };
                RdpdrPdu::DeviceCloseResponse(DeviceCloseResponse {
                    device_io_response: DeviceIoResponse::new(r.device_io_request, code),
                })
            }
            DeviceReadRequest(r) => {
                let data = (|| {
                    if r.length > 8 * 1024 * 1024 {
                        return Err(NtStatus::INVALID_PARAMETER);
                    }
                    let Some(OpenHandle {
                        node: OpenNode::File(f),
                        ..
                    }) = self.handles.get_mut(&r.device_io_request.file_id)
                    else {
                        return Err(NtStatus::INVALID_HANDLE);
                    };
                    f.seek(SeekFrom::Start(r.offset)).map_err(status)?;
                    let mut bytes = vec![0; r.length as usize];
                    let mut read = 0;
                    while read < bytes.len() {
                        match f.read(&mut bytes[read..]) {
                            Ok(0) => break,
                            Ok(n) => read += n,
                            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(err) => return Err(status(err)),
                        }
                    }
                    bytes.truncate(read);
                    Ok(bytes)
                })();
                let (status, read_data) = match data {
                    Ok(data) => (NtStatus::SUCCESS, data),
                    Err(s) => (s, Vec::new()),
                };
                RdpdrPdu::DeviceReadResponse(DeviceReadResponse {
                    device_io_reply: DeviceIoResponse::new(r.device_io_request, status),
                    read_data,
                })
            }
            ServerDriveQueryInformationRequest(r) => {
                let info = (|| {
                    let handle = self
                        .handles
                        .get(&r.device_io_request.file_id)
                        .ok_or(NtStatus::INVALID_HANDLE)?;
                    let m = handle.node.metadata().map_err(status)?;
                    let (creation_time, last_access_time, last_write_time) = times(&m);
                    let size = m.len().min(i64::MAX as u64) as i64;
                    Ok(match r.file_info_class_lvl {
                        FileInformationClassLevel::FILE_BASIC_INFORMATION => {
                            FileInformationClass::Basic(FileBasicInformation {
                                creation_time,
                                last_access_time,
                                last_write_time,
                                change_time: last_write_time,
                                file_attributes: attrs(&m, self.writable),
                            })
                        }
                        FileInformationClassLevel::FILE_STANDARD_INFORMATION => {
                            FileInformationClass::Standard(FileStandardInformation {
                                allocation_size: size,
                                end_of_file: size,
                                number_of_links: 1,
                                delete_pending: if handle.delete_on_close {
                                    Boolean::True
                                } else {
                                    Boolean::False
                                },
                                directory: if m.is_dir() {
                                    Boolean::True
                                } else {
                                    Boolean::False
                                },
                            })
                        }
                        FileInformationClassLevel::FILE_ATTRIBUTE_TAG_INFORMATION => {
                            FileInformationClass::AttributeTag(FileAttributeTagInformation {
                                file_attributes: attrs(&m, self.writable),
                                reparse_tag: 0,
                            })
                        }
                        _ => return Err(NtStatus::NOT_SUPPORTED),
                    })
                })();
                let (code, buffer) = optional(info);
                RdpdrPdu::ClientDriveQueryInformationResponse(ClientDriveQueryInformationResponse {
                    device_io_response: DeviceIoResponse::new(r.device_io_request, code),
                    buffer,
                })
            }
            ServerDriveQueryDirectoryRequest(r) => {
                let (code, buffer) = optional(self.entry(&r));
                RdpdrPdu::ClientDriveQueryDirectoryResponse(ClientDriveQueryDirectoryResponse {
                    device_io_reply: DeviceIoResponse::new(r.device_io_request, code),
                    buffer,
                })
            }
            ServerDriveQueryVolumeInformationRequest(r) => {
                let buffer = match r.fs_info_class_lvl {
                    FileSystemInformationClassLevel::FILE_FS_VOLUME_INFORMATION => {
                        Some(FileSystemInformationClass::FileFsVolumeInformation(
                            FileFsVolumeInformation {
                                volume_creation_time: 0,
                                volume_serial_number: 0,
                                supports_objects: Boolean::False,
                                volume_label: "Shared".into(),
                            },
                        ))
                    }
                    FileSystemInformationClassLevel::FILE_FS_ATTRIBUTE_INFORMATION => {
                        let fs_attrs = if self.writable {
                            FileSystemAttributes::FILE_UNICODE_ON_DISK
                        } else {
                            FileSystemAttributes::FILE_READ_ONLY_VOLUME
                                | FileSystemAttributes::FILE_UNICODE_ON_DISK
                        };
                        Some(FileSystemInformationClass::FileFsAttributeInformation(
                            FileFsAttributeInformation {
                                file_system_attributes: fs_attrs,
                                max_component_name_len: 255,
                                file_system_name: "Shared".into(),
                            },
                        ))
                    }
                    _ => None,
                };
                RdpdrPdu::ClientDriveQueryVolumeInformationResponse(
                    ClientDriveQueryVolumeInformationResponse::new(
                        r.device_io_request,
                        if buffer.is_some() {
                            NtStatus::SUCCESS
                        } else {
                            NtStatus::NOT_SUPPORTED
                        },
                        buffer,
                    ),
                )
            }
            DeviceWriteRequest(r) => {
                let result = (|| -> Result<u32, NtStatus> {
                    if !self.writable {
                        return Err(NtStatus::ACCESS_DENIED);
                    }
                    if r.write_data.len() > 8 * 1024 * 1024 {
                        return Err(NtStatus::INVALID_PARAMETER);
                    }
                    let Some(OpenHandle {
                        node: OpenNode::File(f),
                        ..
                    }) = self.handles.get_mut(&r.device_io_request.file_id)
                    else {
                        return Err(NtStatus::INVALID_HANDLE);
                    };
                    f.seek(SeekFrom::Start(r.offset)).map_err(status)?;
                    f.write_all(&r.write_data).map_err(status)?;
                    Ok(r.write_data.len() as u32)
                })();
                let (code, length) = match result {
                    Ok(len) => (NtStatus::SUCCESS, len),
                    Err(code) => (code, 0),
                };
                RdpdrPdu::DeviceWriteResponse(DeviceWriteResponse {
                    device_io_reply: DeviceIoResponse::new(r.device_io_request, code),
                    length,
                })
            }
            ServerDriveSetInformationRequest(r) => {
                let code = self.set_information(&r);
                RdpdrPdu::ClientDriveSetInformationResponse(
                    ClientDriveSetInformationResponse::new(&r, code)
                        .map_err(|e| ironrdp::pdu::encode_err!(e))?,
                )
            }
            ServerDriveSetSecurityRequest(r) => RdpdrPdu::ClientDriveSetSecurityResponse(
                ClientDriveSetSecurityResponse::new(&r, NtStatus::ACCESS_DENIED)
                    .map_err(|e| ironrdp::pdu::encode_err!(e))?,
            ),
            ServerDriveQuerySecurityRequest(r) => {
                RdpdrPdu::ClientDriveQuerySecurityResponse(ClientDriveQuerySecurityResponse {
                    device_io_response: DeviceIoResponse::new(
                        r.device_io_request,
                        NtStatus::NOT_SUPPORTED,
                    ),
                    security_descriptor: None,
                })
            }
            DeviceControlRequest(r) => RdpdrPdu::DeviceControlResponse(DeviceControlResponse {
                device_io_reply: DeviceIoResponse::new(r.header, NtStatus::NOT_SUPPORTED),
                output_buffer: None,
            }),
            DeviceFlushBuffersRequest(r) => {
                let code = if let Some(handle) = self.handles.get(&r.device_io_request.file_id) {
                    if self.writable
                        && let OpenNode::File(file) = &handle.node
                    {
                        file.sync_data()
                            .map(|()| NtStatus::SUCCESS)
                            .unwrap_or_else(status)
                    } else {
                        NtStatus::SUCCESS
                    }
                } else {
                    NtStatus::INVALID_HANDLE
                };
                RdpdrPdu::DeviceFlushBuffersResponse(DeviceFlushBuffersResponse {
                    device_io_response: DeviceIoResponse::new(r.device_io_request, code),
                })
            }
            ServerDriveLockControlRequest(r) => RdpdrPdu::ClientDriveLockControlResponse(
                ClientDriveLockControlResponse::new(r.device_io_request, NtStatus::NOT_SUPPORTED),
            ),
            ServerDriveNotifyChangeDirectoryRequest(r) => {
                RdpdrPdu::ClientDriveNotifyChangeDirectoryResponse(
                    ClientDriveNotifyChangeDirectoryResponse::new(
                        r.device_io_request,
                        NtStatus::NOT_SUPPORTED,
                        Vec::new(),
                    ),
                )
            }
        };
        Ok(vec![pdu.into()])
    }
}
fn optional<T>(value: Result<T, NtStatus>) -> (NtStatus, Option<T>) {
    match value {
        Ok(value) => (NtStatus::SUCCESS, Some(value)),
        Err(status) => (status, None),
    }
}
fn status(e: io::Error) -> NtStatus {
    match e.kind() {
        io::ErrorKind::NotFound => NtStatus::NO_SUCH_FILE,
        io::ErrorKind::PermissionDenied => NtStatus::ACCESS_DENIED,
        io::ErrorKind::AlreadyExists => NtStatus::OBJECT_NAME_COLLISION,
        io::ErrorKind::DirectoryNotEmpty => NtStatus::DIRECTORY_NOT_EMPTY,
        _ => NtStatus::UNSUCCESSFUL,
    }
}
fn attrs(m: &Metadata, writable: bool) -> FileAttributes {
    if m.is_dir() {
        if writable {
            FileAttributes::FILE_ATTRIBUTE_DIRECTORY
        } else {
            FileAttributes::FILE_ATTRIBUTE_DIRECTORY | FileAttributes::FILE_ATTRIBUTE_READONLY
        }
    } else if writable {
        FileAttributes::FILE_ATTRIBUTE_NORMAL
    } else {
        FileAttributes::FILE_ATTRIBUTE_READONLY
    }
}
fn times(m: &Metadata) -> (i64, i64, i64) {
    let windows = |ts: io::Result<cap_std::time::SystemTime>| {
        ts.ok()
            .and_then(|t| t.into_std().duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| {
                (116444736000000000u128 + d.as_nanos() / 100).min(i64::MAX as u128) as i64
            })
    };
    (
        windows(m.created()),
        windows(m.accessed()),
        windows(m.modified()),
    )
}
fn relative_path(wire: &str) -> Result<PathBuf, NtStatus> {
    let wire = wire.strip_prefix('\\').unwrap_or(wire);
    if wire.is_empty() {
        return Ok(PathBuf::from("."));
    }
    let mut path = PathBuf::new();
    for part in wire.split('\\') {
        if part.is_empty() || part == "." || part == ".." || is_delete_slot(part) || part.contains(['/', ':', '\0']) {
            return Err(NtStatus::OBJECT_NAME_INVALID);
        }
        path.push(part);
    }
    Ok(path)
}
fn name_matches(pattern: &str, name: &str) -> bool {
    if matches!(pattern, "" | "*" | "*.*") {
        return true;
    }
    let p: Vec<_> = pattern.chars().collect();
    let n: Vec<_> = name.chars().collect();
    let (mut i, mut j, mut star, mut back) = (0, 0, None, 0);
    while j < n.len() {
        match p.get(i) {
            Some('*') => {
                star = Some(i);
                i += 1;
                back = j;
            }
            Some(c) if *c == '?' || *c == n[j] => {
                i += 1;
                j += 1;
            }
            _ => {
                if let Some(s) = star {
                    back += 1;
                    j = back;
                    i = s + 1;
                } else {
                    return false;
                }
            }
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn io_req(file_id: u32) -> DeviceIoRequest {
        DeviceIoRequest {
            device_id: 2,
            file_id,
            completion_id: 1,
            major_function: MajorFunction::Create,
            minor_function: MinorFunction::from(0),
        }
    }

    fn create_req(
        path: &str,
        desired_access: DesiredAccess,
        create_disposition: CreateDisposition,
        create_options: CreateOptions,
    ) -> DeviceCreateRequest {
        DeviceCreateRequest {
            device_io_request: io_req(0),
            desired_access,
            allocation_size: 0,
            file_attributes: FileAttributes::empty(),
            shared_access: SharedAccess::empty(),
            create_disposition,
            create_options,
            path: path.into(),
        }
    }

    #[test]
    fn read_only_shared_folder_rejects_write_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), b"hello").unwrap();
        let mut folder = SharedFolder::open(dir.path(), false).unwrap();

        let err = folder
            .open_node(&create_req(
                "\\new.txt",
                DesiredAccess::GENERIC_WRITE,
                CreateDisposition::FILE_CREATE,
                CreateOptions::FILE_NON_DIRECTORY_FILE,
            ))
            .unwrap_err();
        assert_eq!(err, NtStatus::ACCESS_DENIED);

        let (id, info) = folder
            .open_node(&create_req(
                "\\note.txt",
                DesiredAccess::GENERIC_READ,
                CreateDisposition::FILE_OPEN,
                CreateOptions::FILE_NON_DIRECTORY_FILE,
            ))
            .unwrap();
        assert_eq!(info, Information::FILE_OPENED);
        assert_eq!(
            folder.set_information(&ServerDriveSetInformationRequest {
                device_io_request: io_req(id),
                set_buffer: FileInformationClass::Disposition(FileDispositionInformation {
                    delete_pending: 1,
                }),
            }),
            NtStatus::ACCESS_DENIED
        );
    }

    #[test]
    fn writable_shared_folder_supports_create_write_truncate_rename_and_delete() {
        let dir = tempfile::tempdir().unwrap();
        let mut folder = SharedFolder::open(dir.path(), true).unwrap();

        // Create subdirectory and file inside it.
        let (dir_id, dir_info) = folder
            .open_node(&create_req(
                "\\sub",
                DesiredAccess::GENERIC_WRITE,
                CreateDisposition::FILE_CREATE,
                CreateOptions::FILE_DIRECTORY_FILE,
            ))
            .unwrap();
        assert_eq!(dir_info, Information::FILE_CREATED);
        assert!(dir.path().join("sub").is_dir());

        let (file_id, file_info) = folder
            .open_node(&create_req(
                "\\sub\\data.txt",
                DesiredAccess::GENERIC_READ | DesiredAccess::GENERIC_WRITE,
                CreateDisposition::FILE_CREATE,
                CreateOptions::FILE_NON_DIRECTORY_FILE,
            ))
            .unwrap();
        assert_eq!(file_info, Information::FILE_CREATED);

        // Write and truncate via RDPDR requests.
        folder
            .request(ServerDriveIoRequest::DeviceWriteRequest(
                DeviceWriteRequest {
                    device_io_request: io_req(file_id),
                    offset: 0,
                    write_data: b"hello world".to_vec(),
                },
            ))
            .unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("sub/data.txt")).unwrap(),
            b"hello world"
        );
        assert_eq!(
            folder.set_information(&ServerDriveSetInformationRequest {
                device_io_request: io_req(file_id),
                set_buffer: FileInformationClass::EndOfFile(FileEndOfFileInformation {
                    end_of_file: 5,
                }),
            }),
            NtStatus::SUCCESS
        );
        assert_eq!(
            std::fs::read(dir.path().join("sub/data.txt")).unwrap(),
            b"hello"
        );

        // Rename file and verify replace_if_exists=false collision guard.
        std::fs::write(dir.path().join("sub/other.txt"), b"x").unwrap();
        assert_eq!(
            folder.set_information(&ServerDriveSetInformationRequest {
                device_io_request: io_req(file_id),
                set_buffer: FileInformationClass::Rename(FileRenameInformation {
                    replace_if_exists: Boolean::False,
                    file_name: "\\sub\\other.txt".into(),
                }),
            }),
            NtStatus::OBJECT_NAME_COLLISION
        );
        assert_eq!(
            folder.set_information(&ServerDriveSetInformationRequest {
                device_io_request: io_req(file_id),
                set_buffer: FileInformationClass::Rename(FileRenameInformation {
                    replace_if_exists: Boolean::True,
                    file_name: "\\sub\\other.txt".into(),
                }),
            }),
            NtStatus::SUCCESS
        );
        assert!(!dir.path().join("sub/data.txt").exists());
        assert_eq!(
            std::fs::read(dir.path().join("sub/other.txt")).unwrap(),
            b"hello"
        );

        // Delete-on-close removes renamed file, then empty dir; root cannot be deleted.
        assert_eq!(
            folder.set_information(&ServerDriveSetInformationRequest {
                device_io_request: io_req(file_id),
                set_buffer: FileInformationClass::Disposition(FileDispositionInformation {
                    delete_pending: 1,
                }),
            }),
            NtStatus::SUCCESS
        );
        folder
            .request(ServerDriveIoRequest::DeviceCloseRequest(
                DeviceCloseRequest {
                    device_io_request: io_req(file_id),
                },
            ))
            .unwrap();
        assert!(!dir.path().join("sub/other.txt").exists());

        assert_eq!(
            folder.set_information(&ServerDriveSetInformationRequest {
                device_io_request: io_req(dir_id),
                set_buffer: FileInformationClass::Disposition(FileDispositionInformation {
                    delete_pending: 1,
                }),
            }),
            NtStatus::SUCCESS
        );
        folder
            .request(ServerDriveIoRequest::DeviceCloseRequest(
                DeviceCloseRequest {
                    device_io_request: io_req(dir_id),
                },
            ))
            .unwrap();
        assert!(!dir.path().join("sub").exists());

        // Root cannot be marked delete-on-close.
        let (root_id, _) = folder
            .open_node(&create_req(
                "\\",
                DesiredAccess::GENERIC_READ | DesiredAccess::DELETE,
                CreateDisposition::FILE_OPEN,
                CreateOptions::FILE_DIRECTORY_FILE,
            ))
            .unwrap();
        assert_eq!(
            folder.set_information(&ServerDriveSetInformationRequest {
                device_io_request: io_req(root_id),
                set_buffer: FileInformationClass::Disposition(FileDispositionInformation {
                    delete_pending: 1,
                }),
            }),
            NtStatus::ACCESS_DENIED
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn unix_delete_preserves_replacements_and_restores_nonempty_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Dir::open_ambient_dir(tmp.path(), cap_std::ambient_authority()).unwrap();
        let name = Path::new("report");
        root.write(name, b"first").unwrap();
        let old = OpenNode::File(root.open(name).unwrap());
        root.rename(name, &root, "saved").unwrap();
        root.write(name, b"later").unwrap();
        delete_open_node(&root, old, name).unwrap();
        assert_eq!(root.read(name).unwrap(), b"later");
        assert_eq!(root.read("saved").unwrap(), b"first");

        root.create_dir("folder").unwrap();
        root.write("folder/keep", b"keep").unwrap();
        let dir = OpenNode::Directory { dir: root.open_dir("folder").unwrap(), search: None };
        assert_eq!(delete_open_node(&root, dir, Path::new("folder")).unwrap_err().kind(),
                   io::ErrorKind::DirectoryNotEmpty);
        assert_eq!(root.read("folder/keep").unwrap(), b"keep");
        assert!(!root.entries().unwrap().any(|e| is_delete_slot(&e.unwrap().file_name().to_string_lossy())));

        // Recreate the two names after a save won the race at rename, followed
        // by another save to the original name before rollback.
        let pinned = root.open("saved").unwrap();
        root.create_dir("staging").unwrap();
        let staging = root.open_dir("staging").unwrap();
        root.rename(name, &staging, name).unwrap();
        root.write(name, b"newest").unwrap();
        let error = finish_staged_delete(&root, &staging, name.as_os_str(), &pinned.metadata().unwrap())
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(staging.read(name).unwrap(), b"later");
        assert_eq!(root.read(name).unwrap(), b"newest");
    }
}
