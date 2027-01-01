//! The access rights of a file or folder that holds a token: the user of this process, and
//! nobody else.
//!
//! One function for every such file (`.relay/daemon.json`, the operator file and its folder, an
//! agent's token files, the link file of `rly ui --open`), so that they cannot drift apart.

use std::io;
use std::path::Path;

/// Leave `path` to the user of this process alone.
///
/// On Windows the whole access list is replaced by one entry, full control for the user, and
/// nothing is taken from the folder above. Turning inheritance off is not enough: a file can
/// have entries of its own, which that keeps (a new file in a folder that passes nothing on gets
/// the account's default list, with `SYSTEM` and, on an elevated account, `Administrators`).
/// Both are left out: no agent CLI runs as either, and an administrator can take the file
/// whatever the list says. A folder passes its one entry on to what is made in it later.
///
/// Elsewhere the mode becomes `0600`, or `0700` for a folder.
pub fn restrict_to_owner(path: &Path) -> io::Result<()> {
    imp::restrict_to_owner(path)
}

#[cfg(unix)]
mod imp {
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    pub(super) fn restrict_to_owner(path: &Path) -> io::Result<()> {
        let mode = if fs::metadata(path)?.is_dir() {
            0o700
        } else {
            0o600
        };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use std::io;
    use std::path::Path;

    pub(super) fn restrict_to_owner(_path: &Path) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Security::{
        AddAccessAllowedAceEx, GetLengthSid, GetTokenInformation, InitializeAcl,
        InitializeSecurityDescriptor, SetFileSecurityW, SetSecurityDescriptorControl,
        SetSecurityDescriptorDacl, TokenUser, ACCESS_ALLOWED_ACE, ACL, ACL_REVISION,
        CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE,
        PROTECTED_DACL_SECURITY_INFORMATION, PSID, SECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    pub(super) fn restrict_to_owner(path: &Path) -> io::Result<()> {
        // The verbatim form, which is not held to `MAX_PATH`.
        let resolved = std::fs::canonicalize(path)?;
        // What is made in a folder later gets the same one entry.
        let passed_on = if resolved.is_dir() {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        };
        let mut wide: Vec<u16> = resolved.as_os_str().encode_wide().collect();
        wide.push(0);

        let user = token_user()?;
        // SAFETY: `token_user` filled the buffer, which is aligned for and starts with a
        // `TOKEN_USER`.
        let sid: PSID = unsafe { (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid };

        // SAFETY: `sid` points into `user`, which lives to the end of this function.
        let sid_len = unsafe { GetLengthSid(sid) } as usize;
        // An entry ends in the first four bytes of its SID, so this is four bytes more than
        // needed.
        let acl_len = size_of::<ACL>() + size_of::<ACCESS_ALLOWED_ACE>() + sid_len;
        let mut acl_buffer = vec![0_u64; acl_len.div_ceil(size_of::<u64>())];
        let acl = acl_buffer.as_mut_ptr().cast::<ACL>();
        let acl_size =
            u32::try_from(acl_buffer.len() * size_of::<u64>()).map_err(io::Error::other)?;

        // SAFETY: an all-zero `SECURITY_DESCRIPTOR` is valid and is initialised below.
        let mut descriptor: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let descriptor = (&raw mut descriptor).cast::<c_void>();

        // SAFETY: `acl` has `acl_size` bytes, `sid` is valid, and the descriptor, which keeps a
        // pointer to the list, is used only while the list is alive. `wide` ends in a NUL.
        unsafe {
            check(InitializeAcl(acl, acl_size, ACL_REVISION))?;
            check(AddAccessAllowedAceEx(
                acl,
                ACL_REVISION,
                passed_on,
                FILE_ALL_ACCESS,
                sid,
            ))?;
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
        // SAFETY: the pseudo handle of this process needs no closing; `token` receives a new
        // handle.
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// The entries of the access list of `path`, one line each as `icacls` prints them, in
    /// lower case.
    #[cfg(windows)]
    fn entries(path: &Path) -> Vec<String> {
        let output = std::process::Command::new("icacls")
            .arg(path)
            .output()
            .unwrap();
        let listed = String::from_utf8_lossy(&output.stdout).to_lowercase();
        // The first entry follows the path on its line; a blank line ends the list.
        listed
            .lines()
            .take_while(|line| !line.trim().is_empty())
            .filter_map(|line| line.rfind(' ').map(|at| line[at + 1..].to_string()))
            .filter(|entry| entry.contains(":("))
            .collect()
    }

    /// Give `path` entries of its own for Everyone and Users, by SID: their names are
    /// translated.
    #[cfg(windows)]
    fn grant_to_others(path: &Path, rights: &str) {
        let granted = std::process::Command::new("icacls")
            .arg(path)
            .args([
                "/grant",
                &format!("*S-1-1-0:{rights}"),
                &format!("*S-1-5-32-545:{rights}"),
            ])
            .output()
            .unwrap();
        assert!(granted.status.success(), "{granted:?}");
    }

    /// An entry of the file's own survives turning inheritance off. CI's runner gives a new
    /// file such entries.
    #[cfg(windows)]
    #[test]
    fn a_file_loses_the_entries_it_already_had() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");
        fs::write(&path, "").unwrap();
        grant_to_others(&path, "(R)");
        assert!(entries(&path).len() > 2, "{:?}", entries(&path));

        restrict_to_owner(&path).unwrap();

        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        let left = entries(&path);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].ends_with(&format!("{user}:(f)")), "{left:?}");
        // Still the user's to write and delete.
        fs::write(&path, "token").unwrap();
        fs::remove_file(&path).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_folder_loses_its_entries_and_passes_the_one_left_on() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("operator");
        fs::create_dir(&folder).unwrap();
        grant_to_others(&folder, "(OI)(CI)(R)");

        restrict_to_owner(&folder).unwrap();

        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        let left = entries(&folder);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(
            left[0].ends_with(&format!("{user}:(oi)(ci)(f)")),
            "{left:?}"
        );

        let inside = folder.join("rlyd-1-2.json");
        fs::write(&inside, "token").unwrap();
        let passed_on = entries(&inside);
        assert_eq!(passed_on.len(), 1, "{passed_on:?}");
        // CI's runner (Windows Server) lists the entry without the mark for "taken from the
        // folder"; who may do what is the same.
        assert!(
            passed_on[0].ends_with(&format!("{user}:(i)(f)"))
                || passed_on[0].ends_with(&format!("{user}:(f)")),
            "{passed_on:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_and_a_folder_are_left_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secret.json");
        fs::write(&file, "").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let folder = dir.path().join("operator");
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();

        restrict_to_owner(&file).unwrap();
        restrict_to_owner(&folder).unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&folder), 0o700);
    }

    #[test]
    fn a_path_that_is_not_there_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(restrict_to_owner(&dir.path().join("missing")).is_err());
    }
}
