//! Never inherit permissions from arbitrary removable media or a shared
//! parent for a rollback point. Create the directory with a protected DACL
//! and check what the filesystem actually persisted before copying any file.

use anyhow::{Result, ensure};
use std::io;
use std::mem::{size_of, size_of_val};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT}, *},
    Storage::FileSystem::{CreateDirectoryW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT},
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

const PRIVATE: &str = "Не удалось подтвердить приватный доступ к папке восстановления.";
const FLAGS: u32 = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;

fn checked(success: i32) -> io::Result<()> {
    if success != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn user<T>(path: &Path, apply: impl FnOnce(*const u16, PSID) -> Result<T>) -> Result<T> {
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    // TOKEN_USER is followed by a variable-length SID. Keep this buffer
    // aligned for pointers and alive through the callback.
    let mut buffer = [0usize; 32];
    let mut bytes = 0;
    let mut token = null_mut();
    // SAFETY: the token is opened for query only and released by OwnedHandle.
    // The returned SID points into buffer and never escapes the callback.
    unsafe {
        checked(OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token))?;
        let token = OwnedHandle::from_raw_handle(token);
        checked(GetTokenInformation(token.as_raw_handle(), TokenUser, buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32, &mut bytes))?;
        let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
        ensure!(!sid.is_null() && IsValidSid(sid) != 0, PRIVATE);
        apply(wide.as_ptr(), sid)
    }
}

pub(super) fn create(path: &Path) -> Result<()> {
    user(path, |name, sid| {
        // Absolute descriptor and ACL storage need only outlive CreateDirectoryW.
        let mut descriptor = SECURITY_DESCRIPTOR::default();
        let mut bytes = [0u32; 32];
        let acl = bytes.as_mut_ptr().cast::<ACL>();
        let sd = (&raw mut descriptor).cast();
        // SAFETY: all pointers are aligned, the ACL buffer accommodates the
        // header, one access-allowed ACE and a maximum-length Windows SID.
        unsafe {
            checked(InitializeAcl(acl, size_of_val(&bytes) as u32, ACL_REVISION))?;
            checked(AddAccessAllowedAceEx(acl, ACL_REVISION, FLAGS, FILE_ALL_ACCESS, sid))?;
            checked(InitializeSecurityDescriptor(sd, 1))?;
            checked(SetSecurityDescriptorOwner(sd, sid, 0))?;
            checked(SetSecurityDescriptorDacl(sd, 1, acl, 0))?;
            checked(SetSecurityDescriptorControl(sd, SE_DACL_PROTECTED, SE_DACL_PROTECTED))?;
            let attrs = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd, bInheritHandle: 0 };
            checked(CreateDirectoryW(name, &attrs))?;
        }
        Ok(())
    })?;
    verify(path)
}

pub(super) fn verify(path: &Path) -> Result<()> {
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0, PRIVATE);
    user(path, |name, sid| {
        let mut owner = null_mut();
        let mut acl = null_mut();
        let mut sd = null_mut();
        // SAFETY: owner and acl are interior pointers into the returned
        // descriptor. Free the descriptor exactly once after all comparisons.
        unsafe {
            let status = GetNamedSecurityInfoW(name, SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION, &mut owner, null_mut(), &mut acl, null_mut(), &mut sd);
            if status != 0 { return Err(io::Error::from_raw_os_error(status as i32).into()); }
            let mut ace = null_mut();
            let mut control = 0;
            let mut revision = 0;
            let private = !sd.is_null() && !owner.is_null() && !acl.is_null()
                && EqualSid(owner, sid) != 0 && IsValidAcl(acl) != 0 && (*acl).AceCount == 1
                && GetSecurityDescriptorControl(sd, &mut control, &mut revision) != 0
                && control & SE_DACL_PROTECTED != 0
                && GetAce(acl, 0, &mut ace) != 0 && !ace.is_null()
                && (*ace.cast::<ACE_HEADER>()).AceType == 0
                && (*ace.cast::<ACE_HEADER>()).AceSize as usize >= size_of::<ACCESS_ALLOWED_ACE>()
                && {
                    let entry = ace.cast::<ACCESS_ALLOWED_ACE>();
                    let granted = (&raw mut (*entry).SidStart).cast();
                    (*entry).Header.AceFlags as u32 == FLAGS && (*entry).Mask == FILE_ALL_ACCESS
                        && IsValidSid(granted) != 0 && EqualSid(granted, sid) != 0
                };
            LocalFree(sd);
            ensure!(private, PRIVATE);
        }
        Ok(())
    })
}
