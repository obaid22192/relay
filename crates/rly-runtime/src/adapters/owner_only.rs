//! The access list of a file that holds a token.

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr;

use windows_sys::Win32::Security::{
    AddAccessAllowedAce, GetLengthSid, GetTokenInformation, InitializeAcl,
    InitializeSecurityDescriptor, SetFileSecurityW, SetSecurityDescriptorControl,
    SetSecurityDescriptorDacl, TokenUser, ACCESS_ALLOWED_ACE, ACL, ACL_REVISION,
    DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSID, SECURITY_DESCRIPTOR,
    SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Replace the access list of `path` with one entry, full control for the user of this process,
/// and take nothing from its folder.
///
/// The whole list is written: a file can have entries that are not marked as inherited, which
/// turning inheritance off keeps. `SYSTEM` and `Administrators` are left out: no agent CLI runs as
/// either, and an administrator can take the file whatever the list says.
pub(super) fn set_owner_only(path: &Path) -> io::Result<()> {
    // The verbatim form, which is not held to `MAX_PATH`.
    let mut wide: Vec<u16> = std::fs::canonicalize(path)?
        .as_os_str()
        .encode_wide()
        .collect();
    wide.push(0);

    let user = token_user()?;
    // SAFETY: `token_user` filled the buffer, which is aligned for and starts with a `TOKEN_USER`.
    let sid: PSID = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };

    // SAFETY: `sid` points into `user`, which lives to the end of this function.
    let sid_len = unsafe { GetLengthSid(sid) } as usize;
    // An entry ends in the first four bytes of its SID, so this is four bytes more than needed.
    let acl_len = size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + sid_len;
    let mut acl_buffer = vec![0_u64; acl_len.div_ceil(size_of::<u64>())];
    let acl = acl_buffer.as_mut_ptr().cast::<ACL>();
    let acl_size = u32::try_from(acl_buffer.len() * size_of::<u64>()).map_err(io::Error::other)?;

    // SAFETY: an all-zero `SECURITY_DESCRIPTOR` is valid and is initialised below.
    let mut descriptor: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    let descriptor = (&raw mut descriptor).cast::<c_void>();

    // SAFETY: `acl` has `acl_size` bytes, `sid` is valid, and the descriptor, which keeps a
    // pointer to the list, is used only while the list is alive. `wide` ends in a NUL.
    unsafe {
        check(InitializeAcl(acl, acl_size, ACL_REVISION))?;
        check(AddAccessAllowedAce(acl, ACL_REVISION, FILE_ALL_ACCESS, sid))?;
        // 1 is `SECURITY_DESCRIPTOR_REVISION`.
        check(InitializeSecurityDescriptor(descriptor, 1))?;
        check(SetSecurityDescriptorDacl(descriptor, 1, acl, 0))?;
        check(SetSecurityDescriptorControl(
            descriptor,
            SE_DACL_PROTECTED,
            SE_DACL_PROTECTED,
        ))?;
        check(SetFileSecurityW(
            wide.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        ))
    }
}

/// The `TOKEN_USER` of this process, in a buffer aligned for it.
fn token_user() -> io::Result<Vec<u64>> {
    let mut token = ptr::null_mut();
    // SAFETY: the pseudo handle of this process needs no closing; `token` receives a new handle.
    check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) })?;
    // SAFETY: the handle was just opened and nothing else owns it.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };

    let mut len = 0;
    // SAFETY: with no buffer the call only reports the length, and fails.
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &raw mut len,
        );
    }
    let mut buffer = vec![0_u64; (len as usize).div_ceil(size_of::<u64>())];
    // SAFETY: `buffer` has at least `len` bytes.
    check(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            len,
            &raw mut len,
        )
    })?;
    Ok(buffer)
}

fn check(succeeded: i32) -> io::Result<()> {
    if succeeded == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
