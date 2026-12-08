// Copyright (c) 2026 Costas Kirgoussios
//
// This software is licensed under the PolyForm Noncommercial License 1.0.0.
// You may obtain a copy of the License at:
// https://polyformproject.org/licenses/noncommercial/1.0.0/

//! The Windows `DirHandle`: `NtCreateFile` with `OBJECT_ATTRIBUTES.RootDirectory`.
//!
//! This arm is NOT a transliteration of the POSIX one, and the difference is the
//! thing most likely to be "simplified" back into a defect.
//!
//! MEASURED: `NtCreateFile` with `FILE_OPEN_REPARSE_POINT` SUCCEEDS on a junction
//! and returns a handle TO the junction. There is no Win32 or NT flag that makes
//! the open FAIL on a reparse point, so this arm must open and then INSPECT.
//! Dropping the flag is not an alternative -- without it `NtCreateFile` FOLLOWS
//! the junction, which is the traversal §149.7 forbids.

use flux_fs::{
    Code, DirHandle, FsError, Link, LinkKind, Metadata, MountRoot, Result, check_component,
};
use std::ffi::OsStr;
use std::fs::File;
use std::ops::ControlFlow;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DELETE_ON_CLOSE, FILE_DIRECTORY_FILE, FILE_DISPOSITION_DELETE,
    FILE_DISPOSITION_INFORMATION, FILE_DISPOSITION_INFORMATION_EX,
    FILE_DISPOSITION_POSIX_SEMANTICS, FILE_LINK_INFORMATION, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
    FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_RENAME_POSIX_SEMANTICS,
    FILE_RENAME_REPLACE_IF_EXISTS, FileDispositionInformation, FileDispositionInformationEx,
    FileLinkInformation, FileRenameInformation, FileRenameInformationEx, NtCreateFile,
    NtSetInformationFile,
};
use windows_sys::Win32::Foundation::{
    HANDLE, STATUS_DELETE_PENDING, STATUS_INVALID_DEVICE_REQUEST, STATUS_INVALID_INFO_CLASS,
    STATUS_INVALID_PARAMETER, STATUS_NOT_SAME_DEVICE, STATUS_NOT_SUPPORTED, STATUS_TOO_MANY_LINKS,
    UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_GENERIC_WRITE, FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, GetFinalPathNameByHandleW, SYNCHRONIZE, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_LIST_DIRECTORY: u32 = 0x1;
const FILE_ADD_FILE: u32 = 0x2;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;

const STATUS_NOT_A_DIRECTORY: i32 = 0xC000_0103u32 as i32;
const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034u32 as i32;
const STATUS_OBJECT_PATH_NOT_FOUND: i32 = 0xC000_003Au32 as i32;
const STATUS_ACCESS_DENIED: i32 = 0xC000_0022u32 as i32;
const STATUS_OBJECT_NAME_COLLISION: i32 = 0xC000_0035u32 as i32;
const STATUS_FILE_IS_A_DIRECTORY: i32 = 0xC000_00BAu32 as i32;
const STATUS_DIRECTORY_NOT_EMPTY: i32 = 0xC000_0101u32 as i32;
const STATUS_DISK_FULL: i32 = 0xC000_007Fu32 as i32;

/// An `NTSTATUS` as a `std::io::Error` that KEEPS its kind.
///
/// `std::io::Error::other` hardcodes `ErrorKind::Other`, which silently destroyed
/// the one distinction a caller needs most: MEASURED, a `create_new` collision came
/// back `kind=Other` through this arm while the path-based arm reported
/// `kind=AlreadyExists` for the very same event. `create_new` and
/// `rename_no_replace` both exist to report occupancy, so an occupied name must
/// arrive as `AlreadyExists` on every arm or the engine cannot branch on it.
fn nt_io_error(what: &str, status: i32) -> std::io::Error {
    let kind = match status {
        // Both mean THE NAME IS TAKEN. The kernel distinguishes them -- COLLISION
        // when a file occupies the name, FILE_IS_A_DIRECTORY when a directory does --
        // and to a caller of `create_new` that is one situation. MEASURED: POSIX
        // answers AlreadyExists for both, while this arm reported the directory case
        // as ErrorKind::Other, because only the first status was mapped. Round 1
        // fixed the collision and missed its twin.
        //
        // Mapping FILE_IS_A_DIRECTORY globally is safe HERE rather than merely
        // convenient: it can only be returned to a call that asked for a
        // non-directory. `create_new_at` passes FILE_NON_DIRECTORY_FILE, and so do
        // `open_lock_at`, `open_existing_at` and `open_read_at`; each of those three
        // answers STATUS_FILE_IS_A_DIRECTORY itself (the lock, for an OPEN), before
        // calling this. If another call ever passes it, this mapping needs
        // revisiting with it.
        STATUS_OBJECT_NAME_COLLISION | STATUS_FILE_IS_A_DIRECTORY => {
            std::io::ErrorKind::AlreadyExists
        }
        STATUS_ACCESS_DENIED => std::io::ErrorKind::PermissionDenied,
        STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => std::io::ErrorKind::NotFound,
        // The name's file was deleted while some handle still holds it open and the volume keeps legacy delete
        // semantics: the object is logically gone. A CREATE path answers this as AlreadyExists before calling here,
        // because to a create the name is still occupied (cut 7a Part 1 capstone).
        STATUS_DELETE_PENDING => std::io::ErrorKind::NotFound,
        _ => std::io::ErrorKind::Other,
    };
    std::io::Error::new(kind, format!("{what}: 0x{:08X}", status as u32))
}

/// `IsReparseTagNameSurrogate`. A surrogate stands in for another NAME -- a symlink
/// or a junction -- and is what §149.7 refuses. Everything else that merely carries
/// `FILE_ATTRIBUTE_REPARSE_POINT` must be TRAVERSED.
///
/// MEASURED on a real machine: 14 reparse points exist under `C:\` and the user
/// profile, and three of them -- OneDrive, Dropbox, MagentaCLOUD -- are cloud-sync
/// placeholders that are neither junctions nor symlinks. OneDrive's tag is
/// 0x9000701A with this bit CLEAR; a junction's is 0xA0000003 with it SET.
/// Rejecting on the attribute bit instead would refuse to write into the user's
/// OneDrive folder.
const fn is_name_surrogate(tag: u32) -> bool {
    tag & 0x2000_0000 != 0
}

/// `IO_REPARSE_TAG_AF_UNIX`: an AF_UNIX socket file (Windows 10 and later). Its name-surrogate bit is clear, so the
/// checks above would treat it as an ordinary file. MEASURED (cut 7a Part 3a capstone, NTFS): read, it gives 0 bytes.
/// It is a socket, not a regular file, and the POSIX arm refuses a socket through `fstat`.
const IO_REPARSE_TAG_AF_UNIX: u32 = 0x8000_0023;

/// A `CreateSymbolicLinkW` failure (`GetLastError`) as the trait's error (spec 3.1, 3.7, ruling R15). Error 87 (an
/// OS that does not know the unprivileged flag) never reaches here as such: `create_symlink` retries without the flag
/// first, and a retry that still answers 87 is a genuine invalid parameter, mapped generically below.
fn map_symlink_error(code: u32) -> FsError {
    use windows_sys::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED,
        ERROR_PRIVILEGE_NOT_HELD,
    };
    match code {
        ERROR_PRIVILEGE_NOT_HELD => FsError::new(
            Code::SymlinkCreationUnavailable,
            std::io::Error::other(
                "symlink creation needs Developer Mode or the SeCreateSymbolicLinkPrivilege right",
            ),
        ),
        // The filesystem case (FAT32, exFAT, a share that refuses reparse points).
        ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION => FsError::new(
            Code::SymlinkCreationUnavailable,
            std::io::Error::other("the destination filesystem cannot hold a symlink"),
        ),
        ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS => FsError::from_io(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            std::io::Error::from_raw_os_error(code as i32),
        )),
        _ => FsError::from_io(std::io::Error::from_raw_os_error(code as i32)),
    }
}

/// `Debug` is required, not decorative: the tests call `.unwrap_err()` on a
/// `Result<StdDir, _>`, which needs `StdDir: Debug` to compile.
#[derive(Debug)]
pub struct StdDir(OwnedHandle);

impl StdDir {
    pub(crate) fn from_handle(h: OwnedHandle) -> Self {
        Self(h)
    }
}

impl DirHandle for StdDir {
    type Writer = crate::StdFile;
    type Reader = crate::StdReader;
    type Lock = crate::StdLock;
    type Claims = crate::RedbClaimStore;
    type Index = crate::RedbHardlinkIndex;

    /// Always `No`: a mounted-volume folder is a name-surrogate reparse point, which `open_dir` already refuses
    /// (see its reparse-point check), so no handle this arm holds can be the root of a mount.
    fn mount_root(&self, _parent: &Self) -> Result<MountRoot> {
        Ok(MountRoot::No)
    }

    fn canonical_path(&self) -> Result<std::path::PathBuf> {
        use std::os::windows::ffi::OsStringExt;
        let mut buf = vec![0u16; 512];
        loop {
            // SAFETY: `buf` is a live, writable buffer of `buf.len()` u16s and the handle is open for `self`'s life.
            let n = unsafe {
                GetFinalPathNameByHandleW(
                    self.0.as_raw_handle() as HANDLE,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
                )
            } as usize;
            if n == 0 {
                let e = std::io::Error::last_os_error();
                // 1 is ERROR_INVALID_FUNCTION.
                return Err(if e.raw_os_error() == Some(1) {
                    FsError::new(
                        Code::IoError,
                        std::io::Error::new(std::io::ErrorKind::Unsupported, e),
                    )
                } else {
                    FsError::from_io(e)
                });
            }
            if n >= buf.len() {
                // Too small: `n` is the needed length including the terminator.
                buf.resize(n, 0);
                continue;
            }
            return Ok(std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..n])));
        }
    }

    fn open_dir(&self, name: &OsStr) -> Result<Self> {
        check_component(name)?;

        let mut wide: Vec<u16> = name.encode_wide().collect();
        let bytes = (wide.len() * 2) as u16;
        let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
        let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
        oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
        oa.RootDirectory = self.0.as_raw_handle() as HANDLE;
        oa.ObjectName = &raw const us;

        let mut h: HANDLE = std::ptr::null_mut();
        let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };

        // SAFETY: every pointer is to a live local that outlives the call, and
        // `wide` outlives `us` which borrows it.
        //
        // ShareAccess is NOT a free choice: 0 would take every directory the
        // writer walks EXCLUSIVELY, so any other process merely reading the tree
        // would fail the copy.
        let status = unsafe {
            NtCreateFile(
                &raw mut h,
                FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
                &raw const oa,
                &raw mut iosb,
                std::ptr::null(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                FILE_OPEN,
                FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                std::ptr::null(),
                0,
            )
        };

        if status != 0 {
            // STATUS_NOT_A_DIRECTORY CONFLATES two things, exactly as POSIX's
            // ENOTDIR does: a plain file, and a symlink whose target is a file.
            // FILE_DIRECTORY_FILE rejects the second before the reparse-tag check
            // further down can ever see it, so without this the arms disagree on
            // the same object -- POSIX answers SafetyRejected (its ENOTDIR path
            // runs statat to separate them) while this one answered
            // DestinationError. Inspecting here is the same second look POSIX
            // already takes, and it is equally racy for the same reason: the name
            // may be gone by now, in which case there is nothing to refuse and the
            // original status stands.
            if status == STATUS_NOT_A_DIRECTORY
                && let Some(tag) = surrogate_tag_at(&self.0, name)
            {
                return Err(FsError::new(
                    Code::SafetyRejected,
                    std::io::Error::other(format!("name-surrogate reparse point, tag 0x{tag:08X}")),
                ));
            }
            let code = match status {
                STATUS_NOT_A_DIRECTORY
                | STATUS_OBJECT_NAME_NOT_FOUND
                | STATUS_OBJECT_PATH_NOT_FOUND => Code::DestinationError,
                STATUS_ACCESS_DENIED => Code::PermissionDenied,
                _ => Code::IoError,
            };
            return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
        }

        // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `h` is a valid handle we own.
        let opened = unsafe { OwnedHandle::from_raw_handle(h as _) };

        // THE STEP THAT HAS NO POSIX COUNTERPART. The open succeeded even if this
        // is a junction, so ask what it is. Dropping `opened` on the reject path
        // closes the handle, which matters: a refused directory must not leave a
        // sharing constraint behind for a later operation on the same tree.
        let tag = crate::dir_windows::reparse_tag_of(&opened)?;
        if let Some(tag) = tag
            && is_name_surrogate(tag)
        {
            return Err(FsError::new(
                Code::SafetyRejected,
                std::io::Error::other(format!("name-surrogate reparse point, tag 0x{tag:08X}")),
            ));
        }

        Ok(Self(opened))
    }

    fn identity(&self) -> Result<flux_fs::FileIdentity> {
        Ok(crate::std_fs::identity_of_handle(&self.0))
    }

    fn create_dir(&self, name: &OsStr) -> Result<Self> {
        check_component(name)?;
        Ok(Self(crate::dir_windows::create_dir_at(&self.0, name)?))
    }

    fn create_new(&self, name: &OsStr) -> Result<Self::Writer> {
        check_component(name)?;
        crate::dir_windows::create_new_at(&self.0, name)
    }

    fn open_existing(
        &self,
        name: &OsStr,
        expected: &flux_fs::FileIdentity,
    ) -> Result<Self::Writer> {
        use flux_fs::FileHandle;
        check_component(name)?;
        if *expected == flux_fs::FileIdentity::Unavailable {
            return Err(crate::std_fs::unavailable_expectation());
        }
        let handle = open_existing_at(&self.0, name)?;
        if handle.identity()? != *expected {
            return Err(crate::std_fs::identity_mismatch());
        }
        Ok(handle)
    }

    fn metadata(&self, name: &OsStr) -> Result<Metadata> {
        check_component(name)?;
        crate::dir_windows::metadata_at(&self.0, name)
    }

    fn remove_file(&self, name: &OsStr) -> Result<()> {
        check_component(name)?;
        crate::dir_windows::remove_file_at(&self.0, name)
    }

    fn read_link(&self, name: &OsStr) -> Result<Link> {
        check_component(name)?;
        crate::dir_windows::read_link_at(&self.0, name)
    }

    /// `CreateSymbolicLinkW` with the unprivileged flag (measured: works under Developer Mode, 1314 without it); an
    /// ERROR_INVALID_PARAMETER is retried once without the flag (ruling R15).
    /// `LinkKind::Unspecified` creates a FILE link (spec D9). Exclusive: an occupied name, a dangling link included,
    /// is `AlreadyExists`.
    fn create_symlink(&self, name: &OsStr, link: &Link) -> Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            CreateSymbolicLinkW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE, SYMBOLIC_LINK_FLAG_DIRECTORY,
        };

        check_component(name)?;
        let dir_path = self.canonical_path()?;

        // SAFETY/RESIDUAL: this is the ONE path-based destination write the Windows arm makes (spec 3.7,
        // candidate (b)); `CreateSymbolicLinkW` takes no directory handle. The residual is the window between
        // this identity re-check and the call. The re-check refuses when the path no longer names the object
        // this handle holds. A volume with no file ids (FAT32, exFAT: the handle's identity is `Unavailable`)
        // cannot be re-checked, so the check is skipped as `rename_no_replace` does; such a volume cannot hold a
        // symlink in practice and the call below then fails through `map_symlink_error`. A Strong handle against
        // an `Unavailable` path identity is still refused.
        let held = crate::std_fs::identity_of_handle(&self.0);
        if !matches!(held, flux_fs::FileIdentity::Unavailable) {
            // Query-only access, as the arm's metadata path does, so a write-only directory still opens.
            let at_path = std::fs::OpenOptions::new()
                .access_mode(0)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&dir_path)
                .map_err(FsError::from_io)?;
            if crate::std_fs::identity_of_handle(&at_path) != held {
                return Err(FsError::new(
                    Code::SafetyRejected,
                    std::io::Error::other(
                        "the directory handle no longer names the path it was opened at",
                    ),
                ));
            }
        }

        let link_path: Vec<u16> =
            dir_path.join(name).as_os_str().encode_wide().chain(Some(0)).collect();
        let payload: Vec<u16> = link.payload.encode_wide().chain(Some(0)).collect();
        // An interior NUL would silently truncate the payload at the API boundary.
        if payload[..payload.len() - 1].contains(&0) {
            return Err(FsError::new(
                Code::DestinationError,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "a symlink payload cannot contain NUL",
                ),
            ));
        }
        let mut flags = SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE;
        if link.kind == LinkKind::Dir {
            flags |= SYMBOLIC_LINK_FLAG_DIRECTORY;
        }
        let last_error = || std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
        // SAFETY: both buffers are live NUL-terminated UTF-16 strings that outlive the call.
        let mut ok = unsafe { CreateSymbolicLinkW(link_path.as_ptr(), payload.as_ptr(), flags) };
        let mut code = if ok != 0 { 0 } else { last_error() };
        // Ruling R15: ERROR_INVALID_PARAMETER is what an OS that does not know the unprivileged flag answers (as
        // Rust std handles it): retry ONCE without that flag, and map the retry's error if it fails too.
        if ok == 0 && code == windows_sys::Win32::Foundation::ERROR_INVALID_PARAMETER {
            let without = flags & !SYMBOLIC_LINK_FLAG_ALLOW_UNPRIVILEGED_CREATE;
            // SAFETY: as above.
            ok = unsafe { CreateSymbolicLinkW(link_path.as_ptr(), payload.as_ptr(), without) };
            code = if ok != 0 { 0 } else { last_error() };
        }
        if ok == 0 {
            // ERROR_ACCESS_DENIED is what Windows answers when the name is held by a DIRECTORY (measured on
            // the hosted runner). The trait contract is AlreadyExists when anything holds the name, so look
            // through the handle (no-follow) and report that; a name that is not there keeps the denial.
            if code == 5 && metadata_at(&self.0, name).is_ok() {
                return Err(FsError::from_io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    std::io::Error::from_raw_os_error(code as i32),
                )));
            }
            return Err(map_symlink_error(code));
        }
        Ok(())
    }

    /// `NtSetInformationFile(FileLinkInformation)` on a handle to `existing` (opened relative to `other`, with
    /// `FILE_OPEN_REPARSE_POINT` so a link is linked, not followed). UNMEASURED: see `link_at`.
    fn create_hardlink(&self, name: &OsStr, other: &Self, existing: &OsStr) -> Result<()> {
        check_component(name)?;
        check_component(existing)?;
        crate::dir_windows::link_at(&other.0, existing, &self.0, name)
    }

    fn rename_no_replace(&self, from: &OsStr, other: &Self, to: &OsStr) -> Result<()> {
        check_component(from)?;
        check_component(to)?;
        crate::dir_windows::rename_at(&self.0, from, &other.0, to, false)
    }

    fn rename_replace(&self, from: &OsStr, other: &Self, to: &OsStr) -> Result<()> {
        check_component(from)?;
        check_component(to)?;
        // The TARGET lives in `other`. See `is_write_protected_at`.
        if crate::dir_windows::is_write_protected_at(&other.0, to) {
            return Err(FsError::new(
                Code::PermissionDenied,
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "destination is read-only",
                ),
            ));
        }
        crate::dir_windows::rename_at(&self.0, from, &other.0, to, true)
    }

    fn create_lock(&self, name: &OsStr) -> Result<Self::Lock> {
        check_component(name)?;
        open_lock_at(&self.0, name, FILE_CREATE)
    }

    fn open_lock(&self, name: &OsStr) -> Result<Self::Lock> {
        check_component(name)?;
        open_lock_at(&self.0, name, FILE_OPEN)
    }

    fn create_claim_store(
        &self,
        name: &OsStr,
        durability: flux_fs::Durability,
    ) -> Result<Self::Claims> {
        check_component(name)?;
        // The same exclusive, reparse-point-refusing create as `create_lock`; only the wrapper differs.
        let file = open_file_at(&self.0, name, FILE_CREATE)?;
        crate::RedbClaimStore::create_file(file, durability)
    }

    fn create_scratch(&self) -> Result<File> {
        create_scratch_at(&self.0)
    }

    fn create_hardlink_index(&self, name: &OsStr) -> Result<Self::Index> {
        check_component(name)?;
        // The same exclusive, reparse-point-refusing create as `create_claim_store`; only the wrapper differs.
        let file = open_file_at(&self.0, name, FILE_CREATE)?;
        crate::RedbHardlinkIndex::create_file(file)
    }

    fn open_claim_store(
        &self,
        name: &OsStr,
        durability: flux_fs::Durability,
    ) -> Result<Self::Claims> {
        check_component(name)?;
        // The same reparse-point-refusing open as `open_lock`; only the wrapper differs.
        let file = open_file_at(&self.0, name, FILE_OPEN)?;
        crate::RedbClaimStore::open_file(file, durability)
    }

    fn lock_capability(&self) -> Result<flux_fs::LockCapability> {
        crate::lock_file::capability_of(&self.0)
    }

    fn read_dir(&self) -> Result<Vec<flux_fs::DirEntry>> {
        let mut out = Vec::new();
        read_dir_each_at(&self.0, &mut |e| {
            out.push(e);
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(out)
    }

    fn read_dir_each(
        &self,
        visit: &mut dyn FnMut(flux_fs::DirEntry) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        read_dir_each_at(&self.0, visit)
    }

    fn read_file(&self, name: &OsStr, limit: usize) -> Result<Vec<u8>> {
        check_component(name)?;
        read_file_at(&self.0, name, limit)
    }

    fn open_read(&self, name: &OsStr) -> Result<Self::Reader> {
        check_component(name)?;
        let opened = open_read_at(&self.0, name)?;
        Ok(crate::std_fs::std_reader_from(File::from(opened)))
    }

    fn remove_dir(&self, name: &OsStr) -> Result<()> {
        check_component(name)?;
        remove_dir_at(&self.0, name)
    }

    fn sync(&self) -> Result<()> {
        sync_at(&self.0)
    }
}

/// The directory `p` holds, opened AGAIN relative to itself (an empty name), with `access`. The fresh handle carries
/// the access this caller needs and an enumeration cursor of its own. MEASURED on NTFS and ReFS (cut 7a Part 3a): the
/// empty-name open succeeds, the new handle lists the directory, and with `FILE_ADD_FILE` it can be flushed.
fn reopen(p: &OwnedHandle, access: u32) -> Result<OwnedHandle> {
    let us = UNICODE_STRING { Length: 0, MaximumLength: 0, Buffer: std::ptr::null_mut() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;
    let mut h: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live local that outlives the call. ShareAccess matches `open_dir`'s reasoning.
    let status = unsafe {
        NtCreateFile(
            &raw mut h,
            access | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        let code =
            if status == STATUS_ACCESS_DENIED { Code::PermissionDenied } else { Code::IoError };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `h` is a valid handle we own.
    Ok(unsafe { OwnedHandle::from_raw_handle(h as _) })
}

fn read_dir_each_at(
    p: &OwnedHandle,
    visit: &mut dyn FnMut(flux_fs::DirEntry) -> Result<ControlFlow<()>>,
) -> Result<()> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::ERROR_NO_MORE_FILES;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FULL_DIR_INFO, FileFullDirectoryInfo, FileFullDirectoryRestartInfo,
        GetFileInformationByHandleEx,
    };
    let h = reopen(p, FILE_LIST_DIRECTORY)?;
    // `u64` words, not bytes: each record starts 8-byte aligned inside the buffer (`NextEntryOffset` keeps it so), so
    // the buffer itself must be, for the reason `rename_at` records.
    let mut buf: Vec<u64> = vec![0u64; 8192];
    let mut class = FileFullDirectoryRestartInfo;
    loop {
        // SAFETY: `buf` is live and writable for exactly the size given, and the handle outlives the call.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                h.as_raw_handle() as _,
                class,
                buf.as_mut_ptr().cast(),
                (buf.len() * size_of::<u64>()) as u32,
            )
        };
        if ok == 0 {
            let e = std::io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                break;
            }
            return Err(FsError::from_io(e));
        }
        class = FileFullDirectoryInfo;
        let base: *const u8 = buf.as_ptr().cast();
        let mut off = 0usize;
        loop {
            // SAFETY: the call filled `buf` with a chain of FILE_FULL_DIR_INFO records. `off` is 0 or a sum of
            // `NextEntryOffset`s, each landing on the next record inside the buffer, and each name is
            // `FileNameLength` bytes long.
            let (next, attributes, tag, name) = unsafe {
                let info = base.add(off).cast::<FILE_FULL_DIR_INFO>();
                let units = (*info).FileNameLength as usize / 2;
                let name =
                    std::slice::from_raw_parts((&raw const (*info).FileName).cast::<u16>(), units);
                (
                    (*info).NextEntryOffset,
                    (*info).FileAttributes,
                    (*info).EaSize,
                    std::ffi::OsString::from_wide(name),
                )
            };
            if name != "." && name != ".." {
                let entry =
                    flux_fs::DirEntry { name, file_type: entry_type(attributes, tag), ino: None };
                if visit(entry)?.is_break() {
                    return Ok(());
                }
            }
            if next == 0 {
                break;
            }
            off += next as usize;
        }
    }
    Ok(())
}

/// An entry's type from what enumeration reports. On a reparse point `EaSize` carries the reparse TAG, not an EA size.
/// MEASURED (cut 7a Part 3a, NTFS and ReFS): a junction lists as `0x410` with `EaSize` `0xA0000003`, while a plain
/// entry's `EaSize` is a real size (`0xDC` for `..` on NTFS), so it is read as a tag only when the bit is set. A
/// name-surrogate is a link, and an AF_UNIX socket file is `Other`, as POSIX lists a socket. Any other reparse point on a
/// directory is a directory, as `open_dir` treats it.
fn entry_type(attributes: u32, ea_size: u32) -> flux_fs::FileType {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    let reparse = attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if reparse && is_name_surrogate(ea_size) {
        flux_fs::FileType::Symlink
    } else if reparse && ea_size == IO_REPARSE_TAG_AF_UNIX {
        flux_fs::FileType::Other
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        flux_fs::FileType::Dir
    } else {
        flux_fs::FileType::File
    }
}

/// A child regular file, read. Opened as `open_lock_at` opens one (`FILE_OPEN_REPARSE_POINT`, so a link is the object
/// opened and then refused), for reading only.
fn read_file_at(p: &OwnedHandle, n: &OsStr, limit: usize) -> Result<Vec<u8>> {
    use std::os::windows::fs::FileExt;
    let file = File::from(open_read_at(p, n)?);
    crate::lock_file::read_loop(limit, |buf, at| file.seek_read(buf, at))
}

/// The open half of `read_file_at`: a child regular file, read-only, a name-surrogate refused. Shared with `open_read`.
fn open_read_at(p: &OwnedHandle, n: &OsStr) -> Result<OwnedHandle> {
    use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;
    let mut h: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live local that outlives the call, and `wide` outlives `us`.
    let status = unsafe {
        NtCreateFile(
            &raw mut h,
            FILE_GENERIC_READ | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        // Answered first: `nt_io_error` maps FILE_IS_A_DIRECTORY to AlreadyExists, for `create_new_at`'s sake.
        if status == STATUS_FILE_IS_A_DIRECTORY {
            return Err(FsError::new(
                Code::DestinationError,
                std::io::Error::new(
                    std::io::ErrorKind::IsADirectory,
                    "a directory is not a state file",
                ),
            ));
        }
        let code = match status {
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Code::IoError,
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `h` is a valid handle we own.
    let opened = unsafe { OwnedHandle::from_raw_handle(h as _) };
    if let Some(tag) = reparse_tag_of(&opened)? {
        if is_name_surrogate(tag) {
            return Err(FsError::new(
                Code::SafetyRejected,
                std::io::Error::other(format!("name-surrogate reparse point, tag 0x{tag:08X}")),
            ));
        }
        // Any other reparse point is read, since a cloud placeholder file (OneDrive, 0x9000701A) is a regular file.
        // A socket is not one (capstone round 1).
        if tag == IO_REPARSE_TAG_AF_UNIX {
            return Err(FsError::new(
                Code::DestinationError,
                std::io::Error::other("not a regular file (an AF_UNIX socket)"),
            ));
        }
    }
    Ok(opened)
}

fn create_dir_at(p: &OwnedHandle, n: &OsStr) -> Result<OwnedHandle> {
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;

    let mut h: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };

    // SAFETY: every pointer is to a live local that outlives the call, and `wide`
    // outlives `us` which borrows it. ShareAccess is not a free choice, for the
    // reason `open_dir` records: 0 would lock the object against every other
    // process.
    let status = unsafe {
        NtCreateFile(
            &raw mut h,
            // Matches `open_dir`'s mask exactly, because this handle is now
            // RETURNED to the caller rather than closed, and must be as usable as
            // one `open_dir` hands back.
            FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_CREATE,
            FILE_DIRECTORY_FILE,
            std::ptr::null(),
            0,
        )
    };

    if status != 0 {
        let code = match status {
            // Aligned with metadata_at, remove_file_at and rename_at, and with POSIX,
            // which answers IoError/NotFound. Only open_dir keeps DestinationError, for
            // the reason recorded there. This one is CONSISTENCY rather than an observed
            // failure: the parent here is a HANDLE, not a path, so there is no
            // intermediate element left to be missing and the arm is close to
            // unreachable. It is aligned anyway, because the next reader should not have
            // to work out which of five near-identical match arms was left behind.
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Code::IoError,
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }

    // RETURN the handle rather than closing it and re-opening the NAME.
    //
    // It used to drop this and let `DirHandle::create_dir` call `open_dir(name)`, so
    // that the reparse-tag check ran on the thing just created. That was
    // check-then-act on a name -- the exact pattern this cut exists to remove --
    // and it bought nothing: `FILE_CREATE` with no EA buffer cannot produce a
    // reparse point, so the tag check had no question to answer. What the re-open
    // DID add was a window in which another process could rename the fresh directory
    // away and leave a different one in its place, and `open_dir` would have accepted
    // that one and handed it back as the directory we had just made.
    //
    // A surrogate substituted into that window was never the danger, since `open_dir`
    // refuses those; a PLAIN directory was, and nothing refuses that. Returning the
    // handle closes the window rather than narrowing it, and costs one syscall less.
    // The POSIX arm cannot do the same -- `mkdirat` returns no descriptor, so it must
    // re-open by name and keeps the race by necessity.
    //
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `h` is a valid handle we own.
    Ok(unsafe { OwnedHandle::from_raw_handle(h as _) })
}

/// The open half of `DirHandle::open_existing`: a child regular file for writing, no truncation, a name-surrogate refused.
/// `create_new_at`'s access, share and flags, with `FILE_OPEN` for the disposition.
fn open_existing_at(p: &OwnedHandle, n: &OsStr) -> Result<crate::StdFile> {
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;
    let mut h: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live local that outlives the call, and `wide` outlives `us`.
    let status = unsafe {
        NtCreateFile(
            &raw mut h,
            FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        // Answered first: `nt_io_error` maps FILE_IS_A_DIRECTORY to AlreadyExists, for `create_new_at`'s sake.
        if status == STATUS_FILE_IS_A_DIRECTORY {
            return Err(FsError::new(
                Code::DestinationError,
                std::io::Error::new(
                    std::io::ErrorKind::IsADirectory,
                    "a directory is not a state file",
                ),
            ));
        }
        let code = match status {
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Code::IoError,
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `h` is a valid handle we own.
    let opened = unsafe { OwnedHandle::from_raw_handle(h as _) };
    // Dropping `opened` on the reject path closes the handle, so a refused name leaves no sharing constraint behind.
    if let Some(tag) = reparse_tag_of(&opened)?
        && is_name_surrogate(tag)
    {
        return Err(FsError::new(
            Code::SafetyRejected,
            std::io::Error::other(format!("name-surrogate reparse point, tag 0x{tag:08X}")),
        ));
    }
    // A hard link to another file: writing through this handle would change the bytes behind the other name too.
    if let Some(n) = crate::std_fs::link_count_of_handle(&opened)
        && n != 1
    {
        return Err(FsError::new(
            Code::SafetyRejected,
            std::io::Error::other(format!("the file has {n} hard links, not 1")),
        ));
    }
    Ok(crate::std_fs::std_file_from(File::from(opened)))
}

fn create_new_at(p: &OwnedHandle, n: &OsStr) -> Result<crate::StdFile> {
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;

    let mut h: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };

    // SAFETY: every pointer is to a live local that outlives the call, and `wide`
    // outlives `us` which borrows it. ShareAccess matches `open_dir`'s reasoning.
    let status = unsafe {
        NtCreateFile(
            &raw mut h,
            // FILE_READ_ATTRIBUTES because set_permissions reads the handle's
            // attributes before changing the read-only bit; FILE_GENERIC_WRITE alone
            // made that fail with ACCESS_DENIED (MEASURED, cut 4a Task 5). Not
            // FILE_GENERIC_READ: nothing reads the data back.
            FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_CREATE,
            // FILE_OPEN_REPARSE_POINT even though this CREATES. Without it the
            // existence check follows a surrogate sitting on the name, and a dangling
            // one would have the kernel create the file at the LINK'S TARGET instead
            // of refusing -- a write outside the destination tree, which is the whole
            // thing this cut prevents. With it, the link itself is what occupies the
            // name, so FILE_CREATE reports a collision, matching POSIX, where
            // openat(O_CREAT | O_EXCL) refuses a symlinked final component with
            // EEXIST.
            //
            // Measured with a junction, dangling and not, since a file symlink needs
            // a privilege this account lacks: both already answered AlreadyExists, so
            // this closes the case that could NOT be measured rather than one that was
            // observed failing. Every other NtCreateFile in this file already passes
            // the flag; this was the one that did not.
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };

    if status != 0 {
        // As in `open_lock_at`: a create at a delete-pending name finds it occupied.
        if status == STATUS_DELETE_PENDING {
            return Err(FsError::new(
                Code::IoError,
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("NtCreateFile: 0x{:08X}", status as u32),
                ),
            ));
        }
        let code = match status {
            // Aligned with metadata_at, remove_file_at and rename_at, and with POSIX,
            // which answers IoError/NotFound. Only open_dir keeps DestinationError, for
            // the reason recorded there. This one is CONSISTENCY rather than an observed
            // failure: the parent here is a HANDLE, not a path, so there is no
            // intermediate element left to be missing and the arm is close to
            // unreachable. It is aligned anyway, because the next reader should not have
            // to work out which of five near-identical match arms was left behind.
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Code::IoError,
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }

    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `h` is a valid handle we own.
    let opened = unsafe { OwnedHandle::from_raw_handle(h as _) };
    Ok(crate::std_fs::std_file_from(std::fs::File::from(opened)))
}

/// The lock file, created (`FILE_CREATE`) or opened (`FILE_OPEN`) relative to `p`, for reading AND writing.
///
/// `FILE_OPEN_REPARSE_POINT` for both, as `create_new_at` explains: a create through a dangling link must collide,
/// and an open must get the LINK, which is then refused below rather than followed. Share modes: read, write and
/// DELETE, because another process must be able to open the lock to classify it, and §240.3 renames a dead owner's
/// lock aside while it is open.
fn open_lock_at(p: &OwnedHandle, n: &OsStr, disposition: u32) -> Result<crate::StdLock> {
    Ok(crate::StdLock::new(open_file_at(p, n, disposition)?))
}

/// `open_lock_at`'s open, returning the bare `File` (the claim store takes the same file the lock wraps).
fn open_file_at(p: &OwnedHandle, n: &OsStr, disposition: u32) -> Result<File> {
    use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;
    let mut h: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live local that outlives the call, and `wide` outlives `us`.
    let status = unsafe {
        NtCreateFile(
            &raw mut h,
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            disposition,
            FILE_NON_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        // An OPEN that meets a directory is not a name collision: `nt_io_error` maps FILE_IS_A_DIRECTORY to
        // AlreadyExists for `create_new_at`'s sake, so answer it here first.
        if disposition == FILE_OPEN && status == STATUS_FILE_IS_A_DIRECTORY {
            return Err(FsError::new(
                Code::DestinationError,
                std::io::Error::new(
                    std::io::ErrorKind::IsADirectory,
                    "a directory is not a lock file",
                ),
            ));
        }
        // A CREATE at a name whose file is being deleted (legacy semantics, still open elsewhere): the name is
        // occupied until that handle closes, which is AlreadyExists to a create. An OPEN falls through to
        // `nt_io_error`, which answers NotFound.
        if disposition == FILE_CREATE && status == STATUS_DELETE_PENDING {
            return Err(FsError::new(
                Code::IoError,
                std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    format!("NtCreateFile: 0x{:08X}", status as u32),
                ),
            ));
        }
        let code = match status {
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Code::IoError,
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `h` is a valid handle we own.
    let opened = unsafe { OwnedHandle::from_raw_handle(h as _) };
    // The open succeeded even on a surrogate; refuse it, as `open_dir` does. A created file cannot be one.
    if disposition == FILE_OPEN
        && let Some(tag) = reparse_tag_of(&opened)?
        && is_name_surrogate(tag)
    {
        return Err(FsError::new(
            Code::SafetyRejected,
            std::io::Error::other(format!("name-surrogate reparse point, tag 0x{tag:08X}")),
        ));
    }
    Ok(File::from(opened))
}

/// A file in `p` that deletes itself when its last handle closes. `FILE_DELETE_ON_CLOSE` needs `DELETE` access, and
/// the share mode is 0, so no other process can open it at all (not for reading, writing or deletion: another process
/// with access to the directory cannot read or alter the spilled listing, and a walk that meets the name cannot open
/// it), and the name is gone when this handle drops, including when the process dies. The 24-hour sweep only queries
/// attributes, which sharing does not restrict. Created exclusively (`FILE_CREATE`) under a random name,
/// retried on a collision, and never through a reparse point (`FILE_OPEN_REPARSE_POINT`).
fn create_scratch_at(p: &OwnedHandle) -> Result<File> {
    use windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let pid = u64::from(std::process::id());
    for attempt in 0..16u64 {
        let name = format!(".flux-scratch-{:016x}", nanos ^ pid ^ attempt);
        let mut wide: Vec<u16> = OsStr::new(&name).encode_wide().collect();
        let bytes = (wide.len() * 2) as u16;
        let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
        let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
        oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
        oa.RootDirectory = p.as_raw_handle() as HANDLE;
        oa.ObjectName = &raw const us;
        let mut h: HANDLE = std::ptr::null_mut();
        let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        // SAFETY: every pointer is to a live local that outlives the call, and `wide` outlives `us`.
        let status = unsafe {
            NtCreateFile(
                &raw mut h,
                FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE | SYNCHRONIZE,
                &raw const oa,
                &raw mut iosb,
                std::ptr::null(),
                0,
                // No sharing: this handle is the only one.
                0,
                FILE_CREATE,
                FILE_NON_DIRECTORY_FILE
                    | FILE_OPEN_REPARSE_POINT
                    | FILE_SYNCHRONOUS_IO_NONALERT
                    | FILE_DELETE_ON_CLOSE,
                std::ptr::null(),
                0,
            )
        };
        if status == 0 {
            // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `h` is a valid handle we own.
            return Ok(File::from(unsafe { OwnedHandle::from_raw_handle(h as _) }));
        }
        if status == STATUS_OBJECT_NAME_COLLISION || status == STATUS_DELETE_PENDING {
            continue;
        }
        let code =
            if status == STATUS_ACCESS_DENIED { Code::PermissionDenied } else { Code::IoError };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    Err(FsError::from_io(std::io::Error::from(std::io::ErrorKind::AlreadyExists)))
}

fn metadata_at(p: &OwnedHandle, n: &OsStr) -> Result<Metadata> {
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;

    let mut h: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };

    // SAFETY: every pointer is to a live local that outlives the call, and `wide`
    // outlives `us` which borrows it. ShareAccess matches `open_dir`'s reasoning.
    let status = unsafe {
        NtCreateFile(
            &raw mut h,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };

    if status != 0 {
        let code = match status {
            // A missing TARGET is not a broken DESTINATION. MEASURED on both arms:
            // POSIX answers IoError/NotFound here while this arm answered
            // DestinationError, because open_dir's mapping was copied in. open_dir
            // KEEPS DestinationError -- a missing component of the destination path
            // IS a destination problem, and both arms' tests pin that -- but a
            // missing file to remove, stat or rename is an ordinary not-found, and
            // the engine must not read it as a broken tree.
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Code::IoError,
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }

    // Once the handle is open the object is already pinned -- the open is the only
    // part of this that had to be handle-relative. Build the `Metadata` exactly as
    // the path-based Windows `metadata` does at `std_fs.rs:221`, reusing its three
    // helpers rather than re-deriving the mapping, which is what makes the two
    // Windows arms agree by construction instead of by inspection.
    //
    // SAFETY: NtCreateFile returned this handle and nothing else owns it.
    let f = File::from(unsafe { OwnedHandle::from_raw_handle(h as _) });
    let m = f.metadata().map_err(FsError::from_io)?;
    Ok(Metadata {
        len: m.len(),
        file_type: crate::std_fs::type_of(&m),
        permissions: Some(crate::std_fs::perms_of(&m)),
        modified: m.modified().ok(),
        identity: crate::std_fs::identity_of_handle(&f),
        nlink: crate::std_fs::link_count_of_handle(&f),
    })
}

/// `IO_REPARSE_TAG_SYMLINK`.
const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;

/// A symlink's payload, read without following it: open the name with `FILE_OPEN_REPARSE_POINT`, judge the tag with
/// `reparse_tag_of`, then `FSCTL_GET_REPARSE_POINT`.
///
/// The payload is the PrintName (the user-visible text), falling back to the SubstituteName through
/// `substitute_to_payload` when the print name is empty. `kind` is `Dir` when the link object carries `FILE_ATTRIBUTE_DIRECTORY`.
fn read_link_at(p: &OwnedHandle, n: &OsStr) -> Result<Link> {
    use std::os::windows::ffi::OsStringExt;
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;
    let mut h: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live local that outlives the call, and `wide` outlives `us`.
    let status = unsafe {
        NtCreateFile(
            &raw mut h,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        let code = match status {
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    // SAFETY: NtCreateFile returned this handle and nothing else owns it.
    let opened = unsafe { OwnedHandle::from_raw_handle(h as _) };

    match reparse_tag_of(&opened)? {
        None => {
            return Err(FsError::new(
                Code::IoError,
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a symbolic link"),
            ));
        }
        Some(IO_REPARSE_TAG_SYMLINK) => {}
        Some(_) => {
            return Err(FsError::new(
                Code::SpecialFileUnsupported,
                std::io::Error::other("a junction or mounted-volume folder is not a symlink"),
            ));
        }
    }

    let file = File::from(opened);
    let is_dir = file.metadata().map_err(FsError::from_io)?.file_attributes()
        & FILE_ATTRIBUTE_DIRECTORY
        != 0;

    // MAXIMUM_REPARSE_DATA_BUFFER_SIZE.
    let mut buf = vec![0u8; 16 * 1024];
    let mut returned = 0u32;
    // SAFETY: `buf` is a live writable buffer of the stated length, `returned` a live u32, the handle outlives the
    // call, and there is no OVERLAPPED (the handle is synchronous).
    let ok = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as HANDLE,
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(FsError::from_io(std::io::Error::last_os_error()));
    }
    let buf = &buf[..returned as usize];

    // REPARSE_DATA_BUFFER, symlink arm: ReparseTag u32, ReparseDataLength u16, Reserved u16, then
    // SubstituteNameOffset/Length u16, PrintNameOffset/Length u16, Flags u32, PathBuffer. Offsets are in bytes from
    // the start of PathBuffer (byte 20).
    const PATH_BUFFER: usize = 20;
    let malformed =
        || FsError::new(Code::IoError, std::io::Error::other("malformed symlink reparse buffer"));
    let field = |at: usize| -> Result<usize> {
        let b = buf.get(at..at + 2).ok_or_else(malformed)?;
        Ok(u16::from_le_bytes([b[0], b[1]]) as usize)
    };
    let name_at = |offset_at: usize| -> Result<std::ffi::OsString> {
        let (off, len) = (field(offset_at)?, field(offset_at + 2)?);
        let start = PATH_BUFFER + off;
        let raw = buf.get(start..start + len).ok_or_else(malformed)?;
        let units: Vec<u16> =
            raw.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        Ok(std::ffi::OsString::from_wide(&units))
    };
    let print = name_at(12)?;
    let payload = if print.is_empty() {
        let units: Vec<u16> = name_at(8)?.encode_wide().collect();
        std::ffi::OsString::from_wide(&substitute_to_payload(&units))
    } else {
        print
    };
    Ok(Link { payload, kind: if is_dir { LinkKind::Dir } else { LinkKind::File } })
}

/// A symlink's SubstituteName (NT namespace) as the user-visible payload, for a link whose PrintName is empty:
/// `\??\UNC\srv\sh` is `\\srv\sh` and `\??\C:\x` is `C:\x`; anything else (a relative payload) is unchanged. Stripping
/// the bare `\??\` from a UNC name would yield `UNC\srv\sh`, a different, relative payload (invariant I1).
fn substitute_to_payload(units: &[u16]) -> Vec<u16> {
    let nt: Vec<u16> = "\\??\\".encode_utf16().collect();
    let unc: Vec<u16> = "\\??\\UNC\\".encode_utf16().collect();
    if let Some(rest) = units.strip_prefix(unc.as_slice()) {
        let mut out: Vec<u16> = "\\\\".encode_utf16().collect();
        out.extend_from_slice(rest);
        out
    } else if let Some(rest) = units.strip_prefix(nt.as_slice()) {
        rest.to_vec()
    } else {
        units.to_vec()
    }
}

fn remove_file_at(p: &OwnedHandle, n: &OsStr) -> Result<()> {
    // Open the name with DELETE | SYNCHRONIZE and FILE_OPEN_REPARSE_POINT, so a
    // link is removed rather than followed -- the same reasoning `open_dir`
    // records for opening the object itself rather than what it points to.
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;

    let mut raw: HANDLE = std::ptr::null_mut();
    let mut open_iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };

    // SAFETY: every pointer is to a live local that outlives the call, and `wide`
    // outlives `us` which borrows it. ShareAccess matches `open_dir`'s reasoning.
    let status = unsafe {
        NtCreateFile(
            &raw mut raw,
            // FILE_READ_ATTRIBUTES is not decoration: the directory guard below
            // queries this handle, and DELETE alone does not grant that query.
            DELETE | SYNCHRONIZE | FILE_READ_ATTRIBUTES,
            &raw const oa,
            &raw mut open_iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        let code = match status {
            // A missing TARGET is not a broken DESTINATION. MEASURED on both arms:
            // POSIX answers IoError/NotFound here while this arm answered
            // DestinationError, because open_dir's mapping was copied in. open_dir
            // KEEPS DestinationError -- a missing component of the destination path
            // IS a destination problem, and both arms' tests pin that -- but a
            // missing file to remove, stat or rename is an ordinary not-found, and
            // the engine must not read it as a broken tree.
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Code::IoError,
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `raw` is a valid handle we own.
    let h = unsafe { OwnedHandle::from_raw_handle(raw as _) };

    // REMOVE_FILE MUST NOT REMOVE A DIRECTORY, and without this it did.
    //
    // MEASURED, both arms, before this guard: POSIX `unlinkat(AtFlags::empty())`
    // refuses an ordinary directory with EISDIR (IoError / IsADirectory), while this
    // arm opened it and FileDispositionInformation DELETED it, returning Ok. The
    // open omits FILE_NON_DIRECTORY_FILE on purpose -- a junction is a directory and
    // must stay removable -- so the constraint the open cannot express is applied
    // here instead.
    //
    // A reparse-point directory (a junction, a directory symlink) is still removed,
    // which MATCHES POSIX: `unlinkat` unlinks a symlink whatever it points at. Only
    // a PLAIN directory is refused.
    if !may_remove(&h) {
        return Err(FsError::new(
            Code::IoError,
            std::io::Error::new(
                std::io::ErrorKind::IsADirectory,
                "remove_file refuses a directory, or could not determine that it is not one",
            ),
        ));
    }

    let status = delete_open(&h);
    if status != 0 {
        return Err(FsError::new(Code::IoError, nt_io_error("NtSetInformationFile", status)));
    }
    drop(h);
    Ok(())
}

/// Mark the object `h` holds deleted; the final `NTSTATUS`, 0 on success. Shared by `remove_file_at` and
/// `remove_dir_at`.
///
/// POSIX delete first: the NAME goes at once, as `unlinkat` does and as the test fake models, even while other handles
/// hold the file open - the lock's release unlinks and THEN closes (spec S99_release). Legacy semantics leave the name
/// "delete pending" until the last handle closes, and every create or open of it meanwhile fails with
/// STATUS_DELETE_PENDING (measured on NTFS, cut 7a Part 1 capstone). A volume or system without POSIX delete (FAT,
/// exFAT, some redirectors, Windows before 10 1709) refuses the class or the flag; only then fall back to the legacy
/// call, and `nt_io_error` / the create paths map the pending state for whoever meets it.
fn delete_open(h: &OwnedHandle) -> i32 {
    let mut posix = FILE_DISPOSITION_INFORMATION_EX {
        Flags: FILE_DISPOSITION_DELETE | FILE_DISPOSITION_POSIX_SEMANTICS,
    };
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `posix` is a live FILE_DISPOSITION_INFORMATION_EX of the size given, and the handle outlives the call.
    let status = unsafe {
        NtSetInformationFile(
            h.as_raw_handle() as _,
            &raw mut iosb,
            (&raw mut posix).cast(),
            size_of::<FILE_DISPOSITION_INFORMATION_EX>() as u32,
            FileDispositionInformationEx,
        )
    };
    // Success, or a failure the legacy call would not cure.
    if !matches!(
        status,
        STATUS_INVALID_PARAMETER
            | STATUS_NOT_SUPPORTED
            | STATUS_INVALID_INFO_CLASS
            | STATUS_INVALID_DEVICE_REQUEST
    ) {
        return status;
    }
    let mut info = FILE_DISPOSITION_INFORMATION { DeleteFile: 1 };
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a live FILE_DISPOSITION_INFORMATION of the size given, and the handle outlives the call.
    unsafe {
        NtSetInformationFile(
            h.as_raw_handle() as _,
            &raw mut iosb,
            (&raw mut info).cast(),
            size_of::<FILE_DISPOSITION_INFORMATION>() as u32,
            FileDispositionInformation,
        )
    }
}

/// `rmdir`, relative to `p`. Opened for DELETE as a DIRECTORY with `FILE_OPEN_REPARSE_POINT`, so a junction or directory
/// symlink is the object opened - and then refused, as `unlinkat(AT_REMOVEDIR)` refuses a symlink. A file is refused
/// by the open itself. A non-surrogate reparse point (a cloud placeholder) is a real directory and is removed.
fn remove_dir_at(p: &OwnedHandle, n: &OsStr) -> Result<()> {
    let not_a_directory = || {
        FsError::new(
            Code::IoError,
            std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "remove_dir refuses what is not a directory",
            ),
        )
    };
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;
    let mut raw: HANDLE = std::ptr::null_mut();
    let mut open_iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live local that outlives the call, and `wide` outlives `us`. FILE_READ_ATTRIBUTES
    // because the reparse check below queries this handle.
    let status = unsafe {
        NtCreateFile(
            &raw mut raw,
            DELETE | SYNCHRONIZE | FILE_READ_ATTRIBUTES,
            &raw const oa,
            &raw mut open_iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        if status == STATUS_NOT_A_DIRECTORY {
            return Err(not_a_directory());
        }
        let code = match status {
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Code::IoError,
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `raw` is a valid handle we own.
    let h = unsafe { OwnedHandle::from_raw_handle(raw as _) };
    if let Some(tag) = reparse_tag_of(&h)?
        && is_name_surrogate(tag)
    {
        return Err(not_a_directory());
    }
    let status = delete_open(&h);
    if status == STATUS_DIRECTORY_NOT_EMPTY {
        return Err(FsError::new(
            Code::IoError,
            std::io::Error::new(
                std::io::ErrorKind::DirectoryNotEmpty,
                format!("NtSetInformationFile: 0x{:08X}", status as u32),
            ),
        ));
    }
    if status != 0 {
        return Err(FsError::new(Code::IoError, nt_io_error("NtSetInformationFile", status)));
    }
    drop(h);
    Ok(())
}

/// Flush the directory `p` holds. MEASURED (cut 7a Part 3a, NTFS and ReFS): `FlushFileBuffers` on a directory needs
/// write access - `FILE_ADD_FILE` suffices, and the list-only handle a `StdDir` holds answers ACCESS_DENIED - so the
/// flush goes through a reopened handle.
fn sync_at(p: &OwnedHandle) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::FlushFileBuffers;
    let h = reopen(p, FILE_ADD_FILE)?;
    // SAFETY: the handle is live for the call.
    if unsafe { FlushFileBuffers(h.as_raw_handle() as _) } == 0 {
        return Err(FsError::from_io(std::io::Error::last_os_error()));
    }
    Ok(())
}

/// The handle-relative twin of `destination_is_write_protected` in `std_fs.rs`
/// (Windows half), asking the same two questions of a NAME inside `p`.
///
/// Both halves, because the path version MEASURED that neither alone is enough: the
/// read-only ATTRIBUTE is set while a DELETE-access open succeeds, and an ACL denying
/// (W,D,DC) leaves the attribute unset while the DELETE open fails with ACCESS_DENIED.
/// DELETE, not write, because rename needs DELETE on the target, and a write-intent
/// open would ask a cloud-sync filter to hydrate an offline file. Only
/// STATUS_ACCESS_DENIED counts: a sharing violation is someone else holding the file,
/// not a protection, and the rename reports it itself. A symlink or junction is
/// replaced as a name, never followed, so its target is never consulted.
fn is_write_protected_at(p: &OwnedHandle, n: &OsStr) -> bool {
    match metadata_at(p, n) {
        // Nothing occupies the name, so there is nothing to protect.
        Err(e) if e.source.kind() == std::io::ErrorKind::NotFound => false,
        // The attributes could not be read. Unlike POSIX -- where the stat and the
        // rename need the SAME search permission on the same directory, so a denied
        // stat means a denied rename -- Windows opens for attributes and for DELETE
        // separately. So still ask whether DELETE is denied, rather than treating an
        // uninspectable file as writable. (Panel round 2.)
        Err(_) => delete_access_denied_at(p, n),
        Ok(m) if m.file_type == flux_fs::FileType::Symlink => false,
        Ok(m) => {
            m.permissions == Some(flux_fs::Perms::ReadOnly(true)) || delete_access_denied_at(p, n)
        }
    }
}

/// Whether a handle-relative open of `n` for DELETE is refused with ACCESS_DENIED.
/// Same object attributes and share mode as `remove_file_at`'s open, and
/// FILE_OPEN_REPARSE_POINT so a link is probed as the link.
fn delete_access_denied_at(p: &OwnedHandle, n: &OsStr) -> bool {
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;
    let mut raw: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live local that outlives the call, and `wide`
    // outlives `us` which borrows it.
    let status = unsafe {
        NtCreateFile(
            &raw mut raw,
            DELETE | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    if status == 0 {
        // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `raw` is a handle we own.
        drop(unsafe { OwnedHandle::from_raw_handle(raw as _) });
        return false;
    }
    status == STATUS_ACCESS_DENIED
}

fn rename_at(fd: &OwnedHandle, f: &OsStr, td: &OwnedHandle, t: &OsStr, r: bool) -> Result<()> {
    // Open `from` in `from_dir` with DELETE | SYNCHRONIZE and
    // FILE_OPEN_REPARSE_POINT, so a link is renamed rather than followed.
    let mut wide_from: Vec<u16> = f.encode_wide().collect();
    let bytes = (wide_from.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide_from.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = fd.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;

    let mut raw: HANDLE = std::ptr::null_mut();
    let mut open_iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };

    // SAFETY: every pointer is to a live local that outlives the call, and
    // `wide_from` outlives `us` which borrows it. ShareAccess matches `open_dir`'s
    // reasoning.
    let status = unsafe {
        NtCreateFile(
            &raw mut raw,
            DELETE | SYNCHRONIZE,
            &raw const oa,
            &raw mut open_iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        let code = match status {
            // A missing TARGET is not a broken DESTINATION. MEASURED on both arms:
            // POSIX answers IoError/NotFound here while this arm answered
            // DestinationError, because open_dir's mapping was copied in. open_dir
            // KEEPS DestinationError -- a missing component of the destination path
            // IS a destination problem, and both arms' tests pin that -- but a
            // missing file to remove, stat or rename is an ordinary not-found, and
            // the engine must not read it as a broken tree.
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND => Code::IoError,
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `raw` is a valid handle we own.
    let h = unsafe { OwnedHandle::from_raw_handle(raw as _) };

    let wide: Vec<u16> = t.encode_wide().collect();
    let name_bytes = wide.len() * 2;
    let total = size_of::<FILE_RENAME_INFORMATION>() + name_bytes;

    // A `u64` buffer, NOT a `Vec<u8>`, and the difference is soundness rather than
    // taste. An earlier version allocated `vec![0u8; total]` under a SAFETY comment
    // asserting "a Vec<u8> allocation is at least pointer-aligned". Rust guarantees
    // no such thing: `Vec<u8>` carries `align_of::<u8>()`, which is 1. MEASURED, the
    // system allocator happens to return 16-byte-aligned blocks, so the write worked
    // -- but a SAFETY comment that rests on what an allocator HAPPENS to do is not a
    // proof, and both the field writes and the `copy_nonoverlapping` of a `[u16]`
    // below carry their own alignment requirements. Allocating `u64` satisfies all of
    // them by construction. The const assertion below is what keeps that true if the
    // struct ever changes.
    const {
        assert!(align_of::<FILE_RENAME_INFORMATION>() <= align_of::<u64>());
    }
    let mut buf: Vec<u64> = vec![0u64; total.div_ceil(size_of::<u64>())];
    let base: *mut u8 = buf.as_mut_ptr().cast();

    // SAFETY: `base` addresses at least `total` zeroed bytes, aligned to 8, which the
    // assertion above pins as no weaker than this struct needs. The name is written
    // into the trailing space the `[u16; 1]` placeholder stands for.
    unsafe {
        let info = base.cast::<FILE_RENAME_INFORMATION>();
        (&raw mut (*info).Anonymous.ReplaceIfExists).write(if r { 1u8 } else { 0u8 });
        (&raw mut (*info).RootDirectory).write(td.as_raw_handle() as HANDLE);
        (&raw mut (*info).FileNameLength).write(name_bytes as u32);
        std::ptr::copy_nonoverlapping(
            wide.as_ptr(),
            (&raw mut (*info).FileName).cast::<u16>(),
            wide.len(),
        );
    }

    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `base` holds a fully-initialized FILE_RENAME_INFORMATION plus its
    // trailing name, and `total` -- passed below, not
    // size_of::<FILE_RENAME_INFORMATION>() alone -- is exactly its size. It is NOT
    // `buf.len()`: `buf` counts u64 WORDS and is rounded up, so its length is both
    // the wrong unit and, for a name whose bytes do not fill the last word, too long.
    // `buf` outlives `base`, and `h` outlives the call.
    let status = unsafe {
        NtSetInformationFile(
            h.as_raw_handle() as _,
            &raw mut iosb,
            base.cast(),
            total as u32,
            FileRenameInformation,
        )
    };
    // Replacing an existing DIRECTORY LINK by anything but a directory link: plain
    // `FileRenameInformation` answers STATUS_ACCESS_DENIED (spec 3.7, "Replacing an
    // existing DIRECTORY link"; MEASURED on Windows 11 by the owner:
    // `FileRenameInformationEx` with REPLACE_IF_EXISTS | POSIX_SEMANTICS succeeds in
    // both directions). So retry ONCE, and only when replacing, when the failure is
    // ACCESS_DENIED, and when the existing target is a SYMLINK reparse point (R13). Only a
    // directory symlink was measured; a junction (tag 0xA0000003) and any other surrogate are
    // unmeasured and keep the plain denial, pinned by the test
    // `a_file_over_a_junction_at_the_destination_name`.
    // Any other status, or a failing retry, is reported exactly as before.
    let mut status = status;
    if status != 0
        && r
        && status == STATUS_ACCESS_DENIED
        && surrogate_tag_at(td, t) == Some(IO_REPARSE_TAG_SYMLINK)
    {
        // SAFETY: same buffer, same `total`, same live `h`/`buf` as the call above. The
        // `Anonymous` union is u32-sized at the same offset for the classic and the Ex
        // layout; the Ex class reads it as `Flags`, so it is overwritten whole (this also
        // clears the classic `ReplaceIfExists` byte). The other fields are unchanged.
        status = unsafe {
            let info = base.cast::<FILE_RENAME_INFORMATION>();
            (&raw mut (*info).Anonymous.Flags)
                .write(FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS);
            NtSetInformationFile(
                h.as_raw_handle() as _,
                &raw mut iosb,
                base.cast(),
                total as u32,
                FileRenameInformationEx,
            )
        };
    }
    if status != 0 {
        return Err(FsError::new(Code::IoError, nt_io_error("NtSetInformationFile", status)));
    }
    drop(h);
    Ok(())
}

/// A failed `FileLinkInformation` call as the trait's error. "This destination cannot hold the link" is
/// `HardlinkUnavailable`; a taken name is `AlreadyExists` (through `nt_io_error`); a full volume is `DiskFull`;
/// the rest goes through `FsError::from_io`.
///
/// UNMEASURED: written from the status list in the plan (NTFS and ReFS on a hosted runner have not answered
/// yet). A status that turns up there and is not listed is to be added with its measured value, never guessed.
fn map_link_status(status: i32) -> FsError {
    match status {
        // A different volume, a filesystem or object that cannot hold a link, and the per-file link limit.
        s if s == STATUS_NOT_SAME_DEVICE
            || s == STATUS_INVALID_DEVICE_REQUEST
            || s == STATUS_NOT_SUPPORTED
            || s == STATUS_TOO_MANY_LINKS =>
        {
            FsError::new(
                Code::HardlinkUnavailable,
                std::io::Error::new(
                    std::io::ErrorKind::Unsupported,
                    nt_io_error("NtSetInformationFile(FileLinkInformation)", s),
                ),
            )
        }
        STATUS_DISK_FULL => FsError::new(
            Code::DiskFull,
            nt_io_error("NtSetInformationFile(FileLinkInformation)", status),
        ),
        // STATUS_OBJECT_NAME_COLLISION is AlreadyExists by `nt_io_error`.
        _ => FsError::from_io(nt_io_error("NtSetInformationFile(FileLinkInformation)", status)),
    }
}

/// Open `n` relative to `p` for `link_at`: `FILE_OPEN_REPARSE_POINT` (a link is opened, never followed), the
/// same share mode and statuses as `rename_at`'s open of its source.
fn open_for_link(p: &OwnedHandle, n: &OsStr, access: u32) -> Result<OwnedHandle> {
    let mut wide: Vec<u16> = n.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = p.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;

    let mut raw: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: every pointer is to a live local that outlives the call, and `wide` outlives `us` which borrows it.
    let status = unsafe {
        NtCreateFile(
            &raw mut raw,
            access,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        // As `rename_at`: a missing source is an ordinary not-found (`IoError`), not a broken destination.
        let code = match status {
            STATUS_ACCESS_DENIED => Code::PermissionDenied,
            _ => Code::IoError,
        };
        return Err(FsError::new(code, nt_io_error("NtCreateFile", status)));
    }
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `raw` is a valid handle we own.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw as _) })
}

/// Create `t` in `td` as a new name of the object `f` names in `fd`, never replacing.
///
/// UNMEASURED: compile-checked for x86_64-pc-windows-gnu, never run. Modelled on
/// `rename_at`. Opens `f` with `FILE_READ_ATTRIBUTES | SYNCHRONIZE` (no `DELETE`: a link needs no right on the
/// source handle in the documentation, which is the thing to confirm) and, if the link call answers
/// `STATUS_ACCESS_DENIED`, reopens with `DELETE | SYNCHRONIZE`, the access `rename_at` asks for, and tries once
/// more. The access that worked on the hosted runner (NTFS) and on ReFS belongs in this comment.
fn link_at(fd: &OwnedHandle, f: &OsStr, td: &OwnedHandle, t: &OsStr) -> Result<()> {
    let wide: Vec<u16> = t.encode_wide().collect();
    let name_bytes = wide.len() * 2;
    let total = size_of::<FILE_LINK_INFORMATION>() + name_bytes;

    // A `u64` buffer for the alignment reasons `rename_at` records.
    const {
        assert!(align_of::<FILE_LINK_INFORMATION>() <= align_of::<u64>());
    }
    let mut buf: Vec<u64> = vec![0u64; total.div_ceil(size_of::<u64>())];
    let base: *mut u8 = buf.as_mut_ptr().cast();
    // SAFETY: `base` addresses at least `total` zeroed bytes aligned to 8; the name is written into the trailing
    // space the `[u16; 1]` placeholder stands for. ReplaceIfExists stays false (zeroed): never replace.
    unsafe {
        let info = base.cast::<FILE_LINK_INFORMATION>();
        (&raw mut (*info).Anonymous.ReplaceIfExists).write(0u8);
        (&raw mut (*info).RootDirectory).write(td.as_raw_handle() as HANDLE);
        (&raw mut (*info).FileNameLength).write(name_bytes as u32);
        std::ptr::copy_nonoverlapping(
            wide.as_ptr(),
            (&raw mut (*info).FileName).cast::<u16>(),
            wide.len(),
        );
    }

    let mut status = 0;
    for access in [FILE_READ_ATTRIBUTES | SYNCHRONIZE, DELETE | SYNCHRONIZE] {
        let h = open_for_link(fd, f, access)?;
        let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
        // SAFETY: `base` holds a fully-initialized FILE_LINK_INFORMATION plus its trailing name and `total` is
        // exactly its size (not `buf.len()`, which counts u64 words); `buf` and `h` outlive the call.
        status = unsafe {
            NtSetInformationFile(
                h.as_raw_handle() as _,
                &raw mut iosb,
                base.cast(),
                total as u32,
                FileLinkInformation,
            )
        };
        if status != STATUS_ACCESS_DENIED {
            break;
        }
    }
    if status != 0 {
        return Err(map_link_status(status));
    }
    Ok(())
}

/// The name-surrogate reparse tag of a child (a file link or a directory link), or `None`.
///
/// Opens with no `FILE_DIRECTORY_FILE` and no `FILE_NON_DIRECTORY_FILE`, so it
/// accepts whatever the name is, plus `FILE_OPEN_REPARSE_POINT` so it sees the LINK
/// and never its target. Every failure answers `None`: this runs only on a path that
/// is already returning an error, and its single job is to decide whether that error
/// should be reclassified as a refusal. It must never invent a new failure of its own.
fn surrogate_tag_at(parent: &OwnedHandle, name: &OsStr) -> Option<u32> {
    let mut wide: Vec<u16> = name.encode_wide().collect();
    let bytes = (wide.len() * 2) as u16;
    let us = UNICODE_STRING { Length: bytes, MaximumLength: bytes, Buffer: wide.as_mut_ptr() };
    let mut oa: OBJECT_ATTRIBUTES = unsafe { std::mem::zeroed() };
    oa.Length = size_of::<OBJECT_ATTRIBUTES>() as u32;
    oa.RootDirectory = parent.as_raw_handle() as HANDLE;
    oa.ObjectName = &raw const us;

    let mut h: HANDLE = std::ptr::null_mut();
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };

    // SAFETY: every pointer is to a live local that outlives the call, and `wide`
    // outlives `us` which borrows it. ShareAccess matches `open_dir`'s reasoning.
    let status = unsafe {
        NtCreateFile(
            &raw mut h,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &raw const oa,
            &raw mut iosb,
            std::ptr::null(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    // SAFETY: NtCreateFile returned STATUS_SUCCESS, so `h` is a valid handle we own.
    let opened = unsafe { OwnedHandle::from_raw_handle(h as _) };
    match reparse_tag_of(&opened) {
        Ok(Some(tag)) if is_name_surrogate(tag) => Some(tag),
        // An Err here is `reparse_tag_of` saying THERE IS a reparse point and its tag
        // cannot be read. Folding that into `None` would quietly downgrade a refusal
        // that function had already decided it could not justify allowing -- the same
        // fork shape as the three defects this review found, one level up. Judge it
        // the way it judged itself: unreadable means refuse.
        //
        // This cannot over-refuse an ordinary file. `reparse_tag_of` answers Err only
        // when the reparse ATTRIBUTE is set, or when neither query answers at all; a
        // plain file has the attribute clear and comes back Ok(None), which is still
        // `None` here and still DESTINATION_ERROR at the call site.
        // `a_plain_file_component_is_a_destination_error` is what holds that.
        Err(_) => Some(0),
        _ => None,
    }
}

/// WHAT THE TWO ATTRIBUTE QUERIES ANSWERED, as data rather than as control flow.
///
/// This type and the two functions below exist so the DECISIONS can be tested
/// without a filesystem that has the property being decided about. A test audit
/// measured the problem: the fail-closed branches below -- the ones that refuse when
/// a reparse point is present but its tag cannot be read -- are unreachable on every
/// filesystem available here, because NTFS always answers the tag query and FAT32 has
/// no reparse points to make the fallback matter. Flipping either of them to
/// fail-open left the entire suite green. They were correct, load-bearing, and
/// guarded by nothing.
///
/// Separating the judgement from the syscalls that feed it makes every branch
/// reachable from a unit test, including the ones no volume here can produce.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttrQuery {
    /// `FileAttributeTagInformation` answered AND the reparse attribute is SET, so
    /// `tag` is meaningful.
    ///
    /// Build this ONLY with the bit set. The NT ABI says the tag member is to be
    /// ignored when the attribute is clear, so a `Tagged` carrying a tag nobody may
    /// read would be a lie the judges below have no way to detect. Constructing
    /// `Untagged` in that case keeps the type honest and means neither judge has to
    /// re-check the bit before trusting the tag.
    Tagged { attributes: u32, tag: u32 },
    /// Only `FileBasicInformation` answered: attributes, no tag. A volume that
    /// cannot report tags at all reaches this.
    Untagged { attributes: u32 },
    /// Neither answered.
    Unanswered,
}

/// May this object be TRAVERSED, and with what tag? `Ok(None)` means it is not a
/// reparse point at all.
///
/// The asymmetry is the point and it is not arbitrary: a CLEAR reparse attribute
/// proves there is nothing to judge, so `None` is the true answer; a SET one whose
/// tag cannot be read cannot be told apart from a junction, so it is refused.
/// Answering `None` there would traverse a surrogate, which is the single thing
/// §149.7 exists to prevent.
#[cfg(windows)]
pub(crate) fn judge_reparse(q: AttrQuery) -> flux_fs::Result<Option<u32>> {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    let refuse = || {
        Err(flux_fs::FsError::new(
            flux_fs::Code::SafetyRejected,
            std::io::Error::other("cannot read a reparse tag to judge this name"),
        ))
    };
    match q {
        AttrQuery::Tagged { attributes, tag } => {
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                Ok(None)
            } else {
                Ok(Some(tag))
            }
        }
        AttrQuery::Untagged { attributes } => {
            if attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                Ok(None)
            } else {
                refuse()
            }
        }
        AttrQuery::Unanswered => refuse(),
    }
}

/// May `remove_file` remove this object?
///
/// POSIX is the specification: `unlinkat` refuses a DIRECTORY and unlinks a SYMLINK
/// whatever it points at. So a name surrogate is removable and a real directory is
/// not -- including one carrying a NON-surrogate reparse point, such as a cloud
/// placeholder, which is a directory with extra metadata rather than a link.
///
/// Without a tag a junction cannot be told from a plain directory, so the untagged
/// case refuses every directory; nothing is lost, because a volume that cannot answer
/// the tag query has no reparse points to distinguish. Unanswered refuses outright:
/// this guard protects against destroying a tree, so being unable to tell is a reason
/// to stop, not a reason to proceed.
#[cfg(windows)]
pub(crate) fn judge_removable(q: AttrQuery) -> bool {
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    match q {
        AttrQuery::Tagged { attributes, tag } => {
            if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
                is_name_surrogate(tag)
            } else {
                true
            }
        }
        AttrQuery::Untagged { attributes } => attributes & FILE_ATTRIBUTE_DIRECTORY == 0,
        AttrQuery::Unanswered => false,
    }
}

/// Read a handle's reparse tag, or `None` when it is not a reparse point.
#[cfg(windows)]
pub(crate) fn reparse_tag_of(
    h: &std::os::windows::io::OwnedHandle,
) -> flux_fs::Result<Option<u32>> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_BASIC_INFORMATION, FileAttributeTagInformation, FileBasicInformation,
        NtQueryInformationFile,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    #[repr(C)]
    struct FileAttributeTagInfo {
        file_attributes: u32,
        reparse_tag: u32,
    }

    let mut info = FileAttributeTagInfo { file_attributes: 0, reparse_tag: 0 };
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a live, correctly sized FILE_ATTRIBUTE_TAG_INFORMATION and
    // the handle outlives the call.
    let status = unsafe {
        NtQueryInformationFile(
            h.as_raw_handle() as _,
            &raw mut iosb,
            (&raw mut info).cast(),
            size_of::<FileAttributeTagInfo>() as u32,
            FileAttributeTagInformation,
        )
    };
    if status == 0 {
        // The bit decides which variant this is: see `AttrQuery::Tagged`.
        return judge_reparse(if info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            AttrQuery::Tagged { attributes: info.file_attributes, tag: info.reparse_tag }
        } else {
            AttrQuery::Untagged { attributes: info.file_attributes }
        });
    }

    // THE TAG QUERY DOES NOT ANSWER EVERYWHERE, and failing the call outright broke
    // an entire class of volume. MEASURED on a real FAT32 volume: this returned
    // NtQueryInformationFile 0xC000000D, and because `open_dir` asks for the tag on
    // EVERY directory it opens, directory traversal on that volume failed completely.
    // `FileBasicInformation` is the most basic class there is and answers where the
    // tag query does not.
    //
    // What to DO with each outcome is `judge_reparse`'s job, not this function's, so
    // that every branch of it is reachable from a unit test rather than only from a
    // filesystem nobody here has.
    let mut basic: FILE_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let mut iosb2: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `basic` is a live, correctly sized FILE_BASIC_INFORMATION and the
    // handle outlives the call.
    let fallback = unsafe {
        NtQueryInformationFile(
            h.as_raw_handle() as _,
            &raw mut iosb2,
            (&raw mut basic).cast(),
            size_of::<FILE_BASIC_INFORMATION>() as u32,
            FileBasicInformation,
        )
    };
    judge_reparse(if fallback == 0 {
        AttrQuery::Untagged { attributes: basic.FileAttributes }
    } else {
        AttrQuery::Unanswered
    })
    .map_err(|e| {
        // Put the STATUS back on the message. `judge_reparse` is pure and knows
        // nothing about NTSTATUS, which is what makes its branches testable -- but
        // the hex is how this failure gets diagnosed at all. 0xC000000D on a FAT32
        // volume is what identified the traversal break this fallback exists for, and
        // an extraction that quietly dropped it would have made the next one harder
        // to find than the last.
        flux_fs::FsError::new(
            e.code,
            std::io::Error::other(format!(
                "cannot read a reparse tag to judge this name: NtQueryInformationFile:                  tag query 0x{:08X}, attribute query 0x{:08X}",
                status as u32, fallback as u32
            )),
        )
    })
}

/// May `remove_file` remove what this handle addresses?
///
/// POSIX is the specification: `unlinkat(AtFlags::empty())` refuses a DIRECTORY with
/// EISDIR, and unlinks a SYMLINK whatever it points at. So a name surrogate -- a
/// junction or a directory symlink -- is removable, and a real directory is not.
///
/// Two earlier versions of this were both wrong, in opposite directions, and both
/// were caught by review of the fix rather than of the original code.
///
/// It first returned a bare `bool` that answered "not a directory" when the query
/// FAILED, so the guard FAILED OPEN: an unanswered query let the delete proceed,
/// which is the defect the guard exists to stop.
///
/// Fixing that by refusing whenever the answer was unknown broke the ordinary case
/// instead. MEASURED on a real FAT32 volume: `FileAttributeTagInformation` does not
/// answer there, so `remove_file` on an ordinary FILE came back `IsADirectory` and
/// no file on that volume could be deleted at all.
///
/// So the question is asked twice, narrowing what each answer has to carry.
/// `FileBasicInformation` is the most basic class there is and reports
/// `FILE_ATTRIBUTE_DIRECTORY` without any tag; without a tag a junction cannot be
/// told from a plain directory, so that fallback refuses every directory. Nothing is
/// lost by that: a volume that cannot answer the tag query has no reparse points to
/// distinguish. Only if BOTH queries fail does this refuse outright, which keeps the
/// fail-closed property for the case that actually motivated it.
#[cfg(windows)]
fn may_remove(h: &std::os::windows::io::OwnedHandle) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Wdk::Storage::FileSystem::{
        FILE_BASIC_INFORMATION, FileAttributeTagInformation, FileBasicInformation,
        NtQueryInformationFile,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
    use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

    #[repr(C)]
    struct FileAttributeTagInfo {
        file_attributes: u32,
        reparse_tag: u32,
    }

    let mut tag_info = FileAttributeTagInfo { file_attributes: 0, reparse_tag: 0 };
    let mut iosb: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `tag_info` is a live, correctly sized FILE_ATTRIBUTE_TAG_INFORMATION
    // and the handle outlives the call.
    let status = unsafe {
        NtQueryInformationFile(
            h.as_raw_handle() as _,
            &raw mut iosb,
            (&raw mut tag_info).cast(),
            size_of::<FileAttributeTagInfo>() as u32,
            FileAttributeTagInformation,
        )
    };
    if status == 0 {
        // The bit decides which variant this is: see `AttrQuery::Tagged`.
        return judge_removable(if tag_info.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            AttrQuery::Tagged { attributes: tag_info.file_attributes, tag: tag_info.reparse_tag }
        } else {
            AttrQuery::Untagged { attributes: tag_info.file_attributes }
        });
    }

    let mut basic: FILE_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let mut iosb2: IO_STATUS_BLOCK = unsafe { std::mem::zeroed() };
    // SAFETY: `basic` is a live, correctly sized FILE_BASIC_INFORMATION and the
    // handle outlives the call.
    let status = unsafe {
        NtQueryInformationFile(
            h.as_raw_handle() as _,
            &raw mut iosb2,
            (&raw mut basic).cast(),
            size_of::<FILE_BASIC_INFORMATION>() as u32,
            FileBasicInformation,
        )
    };
    judge_removable(if status == 0 {
        AttrQuery::Untagged { attributes: basic.FileAttributes }
    } else {
        AttrQuery::Unanswered
    })
}

#[cfg(all(test, windows))]
mod judge_tests {
    use super::*;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    };

    // Measured on this machine during the design of this cut.
    const JUNCTION: u32 = 0xA000_0003;
    const ONEDRIVE: u32 = 0x9000_701A;

    // THE TWO CASES NO FILESYSTEM HERE CAN PRODUCE, and the reason this layer exists.
    // A test audit measured that flipping either of them to fail-open left the entire
    // suite green: NTFS always answers the tag query, so the untagged path never runs,
    // and FAT32 has no reparse points, so the one branch it does reach is the other
    // one. They are the most safety-critical branches in the cut and nothing guarded
    // them until these tests.

    #[test]
    fn an_unreadable_tag_on_a_reparse_point_is_refused_rather_than_traversed() {
        let q = AttrQuery::Untagged { attributes: FILE_ATTRIBUTE_REPARSE_POINT };
        let err = judge_reparse(q).unwrap_err();
        assert_eq!(err.code, flux_fs::Code::SafetyRejected);
    }

    #[test]
    fn no_answer_at_all_is_refused_rather_than_traversed() {
        let err = judge_reparse(AttrQuery::Unanswered).unwrap_err();
        assert_eq!(err.code, flux_fs::Code::SafetyRejected);
    }

    #[test]
    fn an_unreadable_tag_on_a_reparse_point_is_not_removable() {
        // Cannot tell a junction from a cloud placeholder, so it must not be deleted.
        let q = AttrQuery::Untagged {
            attributes: FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT,
        };
        assert!(!judge_removable(q));
    }

    #[test]
    fn no_answer_at_all_is_not_removable() {
        assert!(!judge_removable(AttrQuery::Unanswered));
    }

    // The reachable branches, pinned here too so the table is exhaustive and a reader
    // can see the whole decision in one place.

    #[test]
    fn a_clear_reparse_attribute_is_not_a_reparse_point() {
        assert_eq!(judge_reparse(AttrQuery::Tagged { attributes: 0, tag: 0 }).unwrap(), None);
        assert_eq!(
            judge_reparse(AttrQuery::Untagged { attributes: FILE_ATTRIBUTE_NORMAL }).unwrap(),
            None
        );
    }

    #[test]
    fn a_readable_tag_is_returned_whatever_it_is() {
        let q = AttrQuery::Tagged { attributes: FILE_ATTRIBUTE_REPARSE_POINT, tag: JUNCTION };
        assert_eq!(judge_reparse(q).unwrap(), Some(JUNCTION));
        let q = AttrQuery::Tagged { attributes: FILE_ATTRIBUTE_REPARSE_POINT, tag: ONEDRIVE };
        assert_eq!(judge_reparse(q).unwrap(), Some(ONEDRIVE));
    }

    #[test]
    fn only_a_surrogate_directory_is_removable() {
        let dir_attrs = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
        // A junction IS a link, so it goes -- matching POSIX, where unlinkat unlinks
        // a symlink whatever it points at.
        assert!(judge_removable(AttrQuery::Tagged { attributes: dir_attrs, tag: JUNCTION }));
        // A OneDrive placeholder is a real directory carrying cloud metadata.
        assert!(!judge_removable(AttrQuery::Tagged { attributes: dir_attrs, tag: ONEDRIVE }));
        // A plain directory has tag 0, which is not a surrogate.
        assert!(!judge_removable(AttrQuery::Tagged {
            attributes: FILE_ATTRIBUTE_DIRECTORY,
            tag: 0
        }));
        // Anything that is not a directory is removable.
        assert!(judge_removable(AttrQuery::Tagged { attributes: FILE_ATTRIBUTE_NORMAL, tag: 0 }));
        assert!(judge_removable(AttrQuery::Untagged { attributes: FILE_ATTRIBUTE_NORMAL }));

        // THE FAT32 CASE THAT MOTIVATED THE FALLBACK, and it was the one row of
        // this table with no unit test: a plain directory on a volume that cannot
        // report tags. The integration test covers it against a real volume, but
        // only when FLUX_FAT32_ROOT is set, so without this the row is unguarded
        // on every machine that lacks one.
        assert!(!judge_removable(AttrQuery::Untagged { attributes: FILE_ATTRIBUTE_DIRECTORY }));
    }

    #[test]
    fn a_tag_is_never_consulted_when_the_reparse_attribute_is_clear() {
        // The NT ABI says the tag member is to be IGNORED when the attribute is
        // clear, and the wrappers keep that promise by building `Untagged` in that
        // case rather than a `Tagged` carrying a value nobody may read.
        //
        // A review argued this could delete a plain directory, on the theory that
        // the kernel might copy uninitialised pool memory into the tag and that the
        // garbage might match the surrogate mask. That mechanism does not hold
        // here: both wrappers zero-initialise the struct before the call, so an
        // unwritten tag reads 0 and `is_name_surrogate(0)` is false, which refuses.
        // The STRUCTURAL point stands on its own though -- consulting a field the
        // ABI says to ignore is relying on unspecified behaviour, whatever today's
        // kernel happens to write -- so the variant now ENCODES the bit, and the
        // case below cannot carry a tag at all. That is the guarantee: with the
        // attribute clear there is no `Tagged` to construct, so there is no tag
        // for either judge to consult, correct or garbage.
        //
        // (A review read the earlier wording here as claiming this passes a tag
        // that would be a surrogate. It does not -- `Untagged` has no tag field.
        // The comment was wrong, not the test.)
        let clear = AttrQuery::Untagged { attributes: FILE_ATTRIBUTE_DIRECTORY };
        assert!(!judge_removable(clear), "a directory with no readable tag is not removable");
        assert_eq!(judge_reparse(clear).unwrap(), None, "no reparse bit means nothing to judge");

        // And the mask that a `Tagged` value WOULD be judged by, shown here so the
        // two halves of the rule sit together: a junction is a surrogate, a plain
        // directory's 0 is not, and a cloud placeholder's tag is not either.
        assert!(is_name_surrogate(JUNCTION));
        assert!(!is_name_surrogate(0));
        assert!(!is_name_surrogate(ONEDRIVE));
    }

    #[test]
    fn a_listed_entry_type_reads_the_tag_only_on_a_reparse_point() {
        // Measured (cut 7a Part 3a): a junction lists as 0x410 with EaSize 0xA0000003.
        assert_eq!(entry_type(0x410, JUNCTION), flux_fs::FileType::Symlink);
        // A cloud placeholder directory is a directory, as `open_dir` treats it.
        assert_eq!(
            entry_type(FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT, ONEDRIVE),
            flux_fs::FileType::Dir
        );
        // EaSize is a real EA size when the reparse bit is clear, even one with the surrogate bit set.
        assert_eq!(entry_type(FILE_ATTRIBUTE_DIRECTORY, JUNCTION), flux_fs::FileType::Dir);
        assert_eq!(entry_type(FILE_ATTRIBUTE_NORMAL, JUNCTION), flux_fs::FileType::File);
    }

    #[test]
    fn an_af_unix_socket_file_lists_as_other() {
        // Measured (cut 7a Part 3a capstone): a socket file is ARCHIVE | REPARSE_POINT with tag 0x80000023.
        assert_eq!(
            entry_type(0x20 | FILE_ATTRIBUTE_REPARSE_POINT, IO_REPARSE_TAG_AF_UNIX),
            flux_fs::FileType::Other
        );
        // The tag counts only with the reparse bit: otherwise EaSize is a real size.
        assert_eq!(
            entry_type(FILE_ATTRIBUTE_NORMAL, IO_REPARSE_TAG_AF_UNIX),
            flux_fs::FileType::File
        );
    }
}

#[cfg(test)]
#[cfg(windows)]
mod substitute_tests {
    use super::substitute_to_payload;

    fn conv(s: &str) -> String {
        let units: Vec<u16> = s.encode_utf16().collect();
        String::from_utf16(&substitute_to_payload(&units)).unwrap()
    }

    #[test]
    fn a_substitute_name_maps_to_the_payload_without_rewriting_it() {
        assert_eq!(conv(r"\??\UNC\srv\sh"), r"\\srv\sh");
        assert_eq!(conv(r"\??\UNC\srv\sh\dir"), r"\\srv\sh\dir");
        assert_eq!(conv(r"\??\C:\x"), r"C:\x");
        assert_eq!(conv(r"sub\x"), r"sub\x");
        assert_eq!(conv(r"..\up"), r"..\up");
        assert_eq!(conv(r"\abs\no\drive"), r"\abs\no\drive");
        assert_eq!(conv(""), "");
    }
}
