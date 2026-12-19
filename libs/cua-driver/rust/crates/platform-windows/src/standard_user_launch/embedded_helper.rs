// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Materialize only the image baked into this SDK. The destination is never a
//! package, PATH, current-directory or environment-selected executable.
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows::core::{w, PWSTR};
use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    NtCreateFile, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_SYNCHRONOUS_IO_NONALERT,
};
use windows::Win32::Foundation::{LocalFree, HANDLE, HLOCAL, UNICODE_STRING};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    SetKernelObjectSecurity, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
};
use windows::Win32::Storage::FileSystem::{
    FileDispositionInfo, FileDispositionInfoEx, GetFinalPathNameByHandleW,
    SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK,
    FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_GENERIC_READ, FILE_LIST_DIRECTORY, FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
    VOLUME_NAME_GUID, WRITE_DAC,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;

use crate::browser_standard_user::OwnedHandle;

static IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/shell-launch.exe"));

pub(super) struct PreparedImage {
    path: PathBuf,
    image: Option<File>,
    _directory: PrivateDirectory,
    _temp: File,
}

impl PreparedImage {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

// Unlink only an object opened by this launch. POSIX disposition lets a
// cooperating reader finish without keeping our directory entry alive. Never
// force unlink of a still-mapped image; use classic disposition on filesystems
// without the extended class and report any cleanup we could not complete.
fn unlink(handle: HANDLE) -> windows::core::Result<()> {
    let delete = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0
                | FILE_DISPOSITION_FLAG_FORCE_IMAGE_SECTION_CHECK.0,
        ),
    };
    unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfoEx,
            std::ptr::addr_of!(delete).cast(),
            std::mem::size_of_val(&delete) as u32,
        )
        .or_else(|_| {
            let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                std::ptr::addr_of!(delete).cast(),
                std::mem::size_of_val(&delete) as u32,
            )
        })
    }
}

struct PrivateDirectory(OwnedHandle);

impl Drop for PrivateDirectory {
    fn drop(&mut self) {
        if let Err(error) = unlink(self.0.raw()) {
            tracing::warn!(%error, "could not remove private shell helper directory");
        }
    }
}

impl Drop for PreparedImage {
    fn drop(&mut self) {
        let removed = if let Some(image) = self.image.take() {
            unlink(HANDLE(image.as_raw_handle())).map_err(io::Error::other)
        } else {
            // Staging failed before the verified handle took over. At this
            // point only administrators and SYSTEM can read/write the image.
            fs::remove_file(&self.path)
        };
        if let Err(error) = removed {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(%error, path = %self.path.display(), "could not remove staged shell helper");
            }
        }
    }
}

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0 .0)));
        }
    }
}

pub(super) fn prepare() -> io::Result<PreparedImage> {
    if IMAGE.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "this build has no embedded shell helper. Run this host without elevation or use an executable path with start_minimized",
        ));
    }
    // The kernel's SystemRoot, not a drive-letter alias or the caller's TEMP.
    // Hold Temp without delete sharing; refuse junctions/mount points.
    let temp = OpenOptions::new()
        .read(true)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(r"\\?\GLOBALROOT\SystemRoot\Temp")?;
    let metadata = temp.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::other("system Temp is not a regular directory"));
    }
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|e| io::Error::other(e.to_string()))?;
    let mut name: Vec<u16> = format!("cua-shell-{:032x}", u128::from_le_bytes(random))
        .encode_utf16()
        .collect();
    let name = UNICODE_STRING {
        Length: (name.len() * 2) as u16,
        MaximumLength: (name.len() * 2) as u16,
        Buffer: PWSTR(name.as_mut_ptr()),
    };
    // Set ownership and permissions *at creation*. Inherited OWNER RIGHTS
    // prevents a split-token user from rewriting the child file's DACL merely
    // because its default owner SID is their user SID. No writable directory
    // beside the image means no DLL/manifest/.local planting at process start.
    // Users can traverse the directory, but the BU read/execute ACE is not
    // inherited. Do not publish file read permission until verification owns
    // DELETE and excludes writers/renames. This closes the writer/reopen gap.
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("O:BAG:BAD:P(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)(A;;GRGX;;;BU)(A;OICI;RC;;;OW)"),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }
    .map_err(io::Error::other)?;
    let descriptor = Descriptor(descriptor);
    let attrs = OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: HANDLE(temp.as_raw_handle()),
        ObjectName: &name,
        SecurityDescriptor: descriptor.0 .0.cast(),
        ..Default::default()
    };
    let mut directory = HANDLE::default();
    // Win32 CreateDirectory + reopen leaves a substitution window. FILE_CREATE
    // on the pinned parent atomically returns the new directory, never an old
    // one, with a handle that denies rename/delete until the helper exits.
    let status = unsafe {
        NtCreateFile(
            &mut directory,
            FILE_LIST_DIRECTORY | DELETE | SYNCHRONIZE,
            &attrs,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ,
            FILE_CREATE,
            FILE_DIRECTORY_FILE | FILE_SYNCHRONOUS_IO_NONALERT,
            None,
            0,
        )
    };
    if status.0 < 0 {
        return Err(io::Error::other(format!(
            "could not create private helper directory: NTSTATUS {:#x}",
            status.0
        )));
    }
    let directory = PrivateDirectory(OwnedHandle::new(directory));
    let mut path = [0u16; 1024];
    let n = unsafe { GetFinalPathNameByHandleW(directory.0.raw(), &mut path, VOLUME_NAME_GUID) }
        as usize;
    if n == 0 {
        return Err(io::Error::last_os_error());
    }
    if n >= path.len() {
        return Err(io::Error::other("system helper directory path too long"));
    }
    let path = PathBuf::from(OsString::from_wide(&path[..n])).join("cua-driver-shell-launch.exe");
    let mut prepared = PreparedImage {
        _directory: directory,
        _temp: temp,
        path,
        image: None,
    };
    File::create_new(&prepared.path)?.write_all(IMAGE)?;
    let image = verified_image(&prepared.path, IMAGE)?;
    let handle = HANDLE(image.as_raw_handle());
    prepared.image = Some(image);
    // Apply the same DACL directly: BU may now read/execute *this* image.
    unsafe { SetKernelObjectSecurity(handle, DACL_SECURITY_INFORMATION, descriptor.0) }
        .map_err(io::Error::other)?;
    Ok(prepared)
}

// Open, verify, *keep* this handle: no writes, replacements or renames may
// intervene between verification and CreateProcessAsUserW's image open.
fn verified_image(path: &Path, expected: &[u8]) -> io::Result<File> {
    let mut file = OpenOptions::new()
        .access_mode((FILE_GENERIC_READ | WRITE_DAC | DELETE).0)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let metadata = file.metadata()?;
    if metadata.is_file()
        && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
        && metadata.len() == expected.len() as u64
    {
        let mut bytes = Vec::with_capacity(expected.len());
        (&mut file)
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes == expected {
            return Ok(file);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "staged shell helper does not match the embedded image",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loader_and_timeout_release_the_verified_image_despite_a_reader() {
        use std::os::windows::process::CommandExt;
        use std::process::Command;
        use std::time::Duration;
        use windows::Win32::System::Threading::CREATE_SUSPENDED;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fixture.exe");
        let image = fs::read(r"\\?\GLOBALROOT\SystemRoot\System32\cmd.exe").unwrap();
        fs::write(&path, &image).unwrap();
        let verified = verified_image(&path, &image).unwrap();
        // An ordinary viewer that would block cleanup cannot acquire a read
        // handle. A well-behaved reader can remain open across image removal.
        assert_eq!(
            OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&path)
                .unwrap_err()
                .raw_os_error(),
            Some(32)
        );
        let reader = File::open(&path).unwrap();
        let mut command = Command::new(&path);
        command.args(["/d", "/c", "exit 0"]);
        assert!(command.status().unwrap().success());
        let child = command.creation_flags(CREATE_SUSPENDED.0).spawn().unwrap();
        let result =
            super::super::wait_for_shell_helper(HANDLE(child.as_raw_handle()), Duration::ZERO);
        assert_eq!(result.unwrap_err(), "the standard-user launch helper did not finish within 0s; a blocking shell dialog likely appeared on the session desktop");
        drop(child);
        unlink(HANDLE(verified.as_raw_handle())).unwrap();
        drop(verified);
        assert!(!path.try_exists().unwrap());
        drop(reader);
        dir.close().unwrap();
    }

    #[test]
    fn refuses_substitution_and_pins_verified_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper.exe");
        assert_eq!(
            verified_image(&path, b"valid").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        fs::write(&path, b"other").unwrap();
        assert_eq!(
            verified_image(&path, b"valid").unwrap_err().to_string(),
            "staged shell helper does not match the embedded image"
        );
        fs::write(&path, b"valid").unwrap();
        let verified = verified_image(&path, b"valid").unwrap();
        assert_eq!(
            fs::write(&path, b"other").unwrap_err().raw_os_error(),
            Some(32)
        ); // ERROR_SHARING_VIOLATION
        assert_eq!(
            fs::rename(&path, dir.path().join("replaced"))
                .unwrap_err()
                .raw_os_error(),
            Some(32)
        );
        drop(verified);
        fs::write(&path, b"other").unwrap();
    }
}
