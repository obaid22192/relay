//! Confinement of the verification command (`KNOWN-LIMITS.md` 6.1 a).
//!
//! The command runs code that agents wrote. On Windows, with [`GateSandbox::Auto`], it runs at
//! **low integrity**: it writes only where a file or folder is labelled low (the shadow
//! workspace, a `TEMP` of its own, folders of the gate's own that stand in for the shared caches
//! the settings name, and whatever else on the machine is already low, such as
//! `AppData\LocalLow`), and it cannot read the operator
//! folder, `.relay/runtime/` or `.relay/daemon.json`, which hold tokens. It still reads everything
//! else the user can. On other platforms, and with [`GateSandbox::Off`], it runs as the user.
//!
//! Whatever such a run leaves behind is read and written later by Relay at the user's own level,
//! so links it planted must not be followed: see [`remove_link`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use rly_core::{GateSandbox, RelayConfig, Result};

/// `[verification] sandbox`.
pub(crate) fn mode_of(config: &RelayConfig) -> GateSandbox {
    config.verification.sandbox
}

/// What one run may touch.
// Only Windows has the sandbox, so elsewhere the plan is made and not read.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct SandboxPlan {
    pub(crate) mode: GateSandbox,
    /// The run's own `TEMP`, emptied before and removed after each run.
    pub(crate) temp: PathBuf,
    /// Where the gate keeps its own folder for each shared cache setting, between runs. A shared
    /// cache itself is never opened: a program in a low folder runs at low integrity even when
    /// the user starts it, and what the command puts there the agents would build from.
    pub(crate) cache: PathBuf,
    /// Folders the command may neither read nor write. Created when missing.
    pub(crate) hidden_folders: Vec<PathBuf>,
    /// Files it may neither read nor write, when they exist.
    pub(crate) hidden_files: Vec<PathBuf>,
    /// The repository, whose own folders no cache setting may open.
    pub(crate) repo_root: Option<PathBuf>,
}

impl SandboxPlan {
    /// The plan for a run of the Shadow Gate of the repository at `repo_root`.
    pub(crate) fn for_gate(repo_root: &Path, mode: GateSandbox) -> Self {
        let relay = rly_core::relay_dir(repo_root);
        let mut hidden_folders = vec![rly_core::runtime_dir(repo_root)];
        hidden_folders.extend(operator_folder());
        Self {
            mode,
            temp: relay.join(TEMP_FOLDER),
            cache: relay.join(CACHE_FOLDER),
            hidden_folders,
            hidden_files: vec![rly_core::daemon_lock_path(repo_root)],
            repo_root: Some(repo_root.to_path_buf()),
        }
    }

    /// The plan when all that is known is the folder the command runs in.
    #[cfg(test)]
    pub(crate) fn for_working_dir(working_dir: &Path) -> Self {
        Self {
            mode: GateSandbox::default(),
            temp: working_dir.join(".gate-temp"),
            cache: working_dir.join(".gate-cache"),
            hidden_folders: operator_folder().into_iter().collect(),
            hidden_files: Vec::new(),
            repo_root: None,
        }
    }
}

const TEMP_FOLDER: &str = "gate-temp";
const CACHE_FOLDER: &str = "gate-cache";

fn operator_folder() -> Option<PathBuf> {
    // Unit tests leave the folder of the person who runs them alone.
    if cfg!(test) && std::env::var_os(rly_core::ENV_OPERATOR_DIR).is_none() {
        return Some(std::env::temp_dir().join("relay-gate-tests-operator"));
    }
    rly_core::operator_dir().ok()
}

/// Remove `path` when it is a junction or a symbolic link: the link only, never what it points
/// to. A confined command can put one wherever it may write.
#[cfg(windows)]
pub(crate) fn remove_link(path: &Path) -> std::io::Result<()> {
    if !is_link(path) {
        return Ok(());
    }
    // A junction and a directory link go with `remove_dir`, a file link with `remove_file`.
    std::fs::remove_dir(path).or_else(|_| std::fs::remove_file(path))
}

#[cfg(windows)]
pub(crate) fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// Make `shadow` safe for Git to work on after a confined command has written into it: the
/// folder itself must not be a link, and nothing in it may be a repository. Git looks into a
/// nested repository where the tree has a gitlink, and obeys that repository's configuration,
/// as the user. (`rly-core` turns hooks and `core.fsmonitor` off for its work-tree commands;
/// filters and the rest of a configuration it cannot list.)
#[cfg(windows)]
pub(crate) fn defuse(shadow: &Path) -> Result<()> {
    remove_link(shadow)
        .and_then(|()| match std::fs::symlink_metadata(shadow) {
            Ok(_) => remove_repositories(shadow),
            Err(_) => Ok(()),
        })
        .map_err(|err| {
            rly_core::RlyError::Verification(format!(
                "cannot make the shadow workspace safe to use: {err}. If this comes back, delete \
                 `{}`; the next run makes it again",
                shadow.display()
            ))
        })
}

#[cfg(not(windows))]
pub(crate) fn defuse(_shadow: &Path) -> Result<()> {
    Ok(())
}

/// Remove the shadow workspace altogether, so that the next checkout starts from nothing. Links
/// in it go as links: `remove_dir_all` does not follow one. It also takes what cannot be opened by
/// its path, such as a folder whose name ends in a dot.
pub(crate) fn remove_shadow(shadow: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    remove_link(shadow)?;
    match std::fs::remove_dir_all(shadow) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        done => done,
    }
}

/// Remove every `.git` below `folder`, without following links. A folder that cannot be listed
/// is an error: what is in it could still be opened by name.
#[cfg(windows)]
fn remove_repositories(folder: &Path) -> std::io::Result<()> {
    let at = |path: &Path, err: std::io::Error| {
        std::io::Error::new(err.kind(), format!("`{}`: {err}", path.display()))
    };
    for entry in std::fs::read_dir(folder).map_err(|e| at(folder, e))? {
        let entry = entry.map_err(|e| at(folder, e))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|e| at(&path, e))?;
        if entry.file_name().eq_ignore_ascii_case(".git") {
            if kind.is_symlink() {
                remove_link(&path).map_err(|e| at(&path, e))?;
            } else if kind.is_dir() {
                std::fs::remove_dir_all(&path).map_err(|e| at(&path, e))?;
            } else {
                std::fs::remove_file(&path).map_err(|e| at(&path, e))?;
            }
        } else if kind.is_dir() {
            remove_repositories(&path)?;
        }
    }
    Ok(())
}

/// Label `.relay/daemon.json`, which holds a token, so that a confined verification command
/// cannot read it. Each gate run does this for the file that is there; whoever writes a new one
/// calls this, because a command may be running then (`KNOWN-LIMITS.md` 6.21). No file: nothing
/// to do. Without a sandbox (anywhere but Windows) it does nothing.
pub fn hide_daemon_lock(repo_root: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        windows::hide_file(&rly_core::daemon_lock_path(repo_root)).map_err(|err| {
            rly_core::RlyError::Verification(format!(
                "cannot keep .relay/daemon.json from the verification command: {err}"
            ))
        })
    }
    #[cfg(not(windows))]
    {
        let _ = repo_root;
        Ok(())
    }
}

/// A confined run that has been set up. Never made on platforms without a sandbox.
pub(crate) struct Confinement {
    #[cfg(windows)]
    inner: windows::Prepared,
    #[cfg(not(windows))]
    never: std::convert::Infallible,
}

/// Label what the run in `working_dir` may write and may not read. `None`: it runs as the user.
///
/// Fails rather than let the command run less confined than the plan says, and when
/// `is_cancelled` turns true while a large folder is being labelled.
pub(crate) fn prepare(
    plan: &SandboxPlan,
    working_dir: &Path,
    extra_env: &BTreeMap<String, String>,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<Confinement>> {
    if plan.mode == GateSandbox::Off {
        return Ok(None);
    }
    #[cfg(windows)]
    {
        windows::prepare(plan, working_dir, extra_env, is_cancelled)
            .map(|inner| Some(Confinement { inner }))
            .map_err(|err| confine_error(&err))
    }
    #[cfg(not(windows))]
    {
        let _ = (working_dir, extra_env, is_cancelled);
        Ok(None)
    }
}

#[cfg(windows)]
fn confine_error(err: &dyn std::fmt::Display) -> rly_core::RlyError {
    rly_core::RlyError::Verification(format!(
        "cannot confine the verification command, so it was not run: {err}. To run it as your \
         user instead, set `[verification] sandbox = \"off\"` in relay.toml"
    ))
}

/// Make `cmd` start its process suspended, so that it can be put into a job before it runs
/// anything. Windows only; [`resume_suspended`] lets it run.
#[cfg(windows)]
pub(crate) fn start_suspended(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(::windows_sys::Win32::System::Threading::CREATE_SUSPENDED);
}

#[cfg(not(windows))]
pub(crate) fn start_suspended(_cmd: &mut Command) {}

/// Let a `child` of [`start_suspended`] run.
#[cfg(windows)]
pub(crate) fn resume_suspended(child: &Child) -> std::io::Result<()> {
    windows::resume(child.id())
}

#[cfg(not(windows))]
pub(crate) fn resume_suspended(_child: &Child) -> std::io::Result<()> {
    Ok(())
}

#[cfg(windows)]
impl Confinement {
    /// Environment and creation flags. The process it starts is suspended: [`Self::release`].
    pub(crate) fn configure(&self, cmd: &mut Command, extra_env: &BTreeMap<String, String>) {
        self.inner.configure(cmd, extra_env);
    }

    /// Lower the integrity level of the suspended `child`, then let it run.
    pub(crate) fn release(&self, child: &Child) -> Result<()> {
        windows::release(child).map_err(|err| confine_error(&err))
    }

    /// After the whole process tree has ended. Returns what to tell whoever reads a failed run.
    pub(crate) fn finish(self, exit_code: i32, stdout: &str, stderr: &str) -> Option<String> {
        self.inner.finish(exit_code, stdout, stderr)
    }
}

#[cfg(not(windows))]
impl Confinement {
    pub(crate) fn configure(&self, _cmd: &mut Command, _extra_env: &BTreeMap<String, String>) {
        match self.never {}
    }

    pub(crate) fn release(&self, _child: &Child) -> Result<()> {
        match self.never {}
    }

    pub(crate) fn finish(self, _exit_code: i32, _stdout: &str, _stderr: &str) -> Option<String> {
        match self.never {}
    }
}

#[cfg(windows)]
pub(crate) mod windows {
    use std::collections::BTreeMap;
    use std::ffi::{c_void, OsString};
    use std::fs;
    use std::io;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command};
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::{
        AddAccessAllowedAce, AddAce, AddMandatoryAce, CreateWellKnownSid, GetAce, GetFileSecurityW,
        GetLengthSid, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
        GetSecurityDescriptorSacl, InitializeAcl, InitializeSecurityDescriptor, SetFileSecurityW,
        SetSecurityDescriptorDacl, SetSecurityDescriptorSacl, SetTokenInformation,
        TokenIntegrityLevel, WinLowLabelSid, WinMediumLabelSid, ACCESS_ALLOWED_ACE, ACE_HEADER,
        ACL, DACL_SECURITY_INFORMATION, LABEL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PSID, SECURITY_DESCRIPTOR, SID_AND_ATTRIBUTES, TOKEN_ADJUST_DEFAULT, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY, WELL_KNOWN_SID_TYPE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcessToken, OpenThread, ResumeThread, CREATE_NO_WINDOW, CREATE_SUSPENDED,
        THREAD_SUSPEND_RESUME,
    };

    use super::{remove_link, SandboxPlan};

    const ACL_REVISION: u32 = 2;
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const OBJECT_AND_CONTAINER_INHERIT: u8 = 0x1 | 0x2;
    const MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;
    const NO_WRITE_UP: u32 = 0x1;
    const NO_READ_UP: u32 = 0x2;
    const LOW_RID: u32 = 0x1000;
    const MEDIUM_RID: u32 = 0x2000;
    const SE_GROUP_INTEGRITY: u32 = 0x20;
    const WRITE_OWNER: u32 = 0x0008_0000;
    /// Room for any SID.
    const SID_WORDS: usize = 17;

    /// A mandatory label.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct Label {
        pub(crate) rid: u32,
        pub(crate) policy: u32,
    }

    /// Low integrity processes may write it.
    pub(crate) const OPEN: Label = Label {
        rid: LOW_RID,
        policy: NO_WRITE_UP,
    };
    /// Low integrity processes may neither read nor write it.
    pub(crate) const HIDDEN: Label = Label {
        rid: MEDIUM_RID,
        policy: NO_WRITE_UP | NO_READ_UP,
    };

    pub(super) struct Prepared {
        temp: PathBuf,
        /// Everything this run was given to write, the workspace first.
        writable: Vec<PathBuf>,
        /// Cache settings and the folder of the gate's own that each one names instead.
        own: Vec<(String, PathBuf)>,
    }

    pub(super) fn prepare(
        plan: &SandboxPlan,
        working_dir: &Path,
        extra_env: &BTreeMap<String, String>,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<Prepared> {
        let working_dir = std::path::absolute(working_dir)?;
        let temp = std::path::absolute(&plan.temp)?;

        // Hidden first: a failure further down must not leave a token readable to a later run.
        for folder in &plan.hidden_folders {
            if inside_any(folder, plan.repo_root.as_deref())
                && !inside(folder, plan.repo_root.as_deref().map(rly_core::relay_dir))
            {
                // The daemon refuses such an operator folder.
                continue;
            }
            fs::create_dir_all(folder).map_err(|e| at(folder, e))?;
            label_tree(folder, HIDDEN, cancel).map_err(|e| at(folder, e))?;
        }
        for file in &plan.hidden_files {
            hide_file(file)?;
        }

        // What an earlier run could have replaced with a link to somewhere else.
        remove_link(&temp)?;
        match fs::remove_dir_all(&temp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                // Something still holds a file there. It is reused, links and all excluded.
                let _ = e;
            }
            _ => {}
        }
        fs::create_dir_all(&temp).map_err(|e| at(&temp, e))?;
        label_tree(&temp, OPEN, cancel).map_err(|e| at(&temp, e))?;

        remove_link(&working_dir)?;
        label_tree(&working_dir, OPEN, cancel).map_err(|e| at(&working_dir, e))?;

        let mut writable = vec![working_dir.clone(), temp.clone()];
        let mut own = Vec::new();
        let cache = std::path::absolute(&plan.cache)?;
        for (name, value) in extra_env {
            let Some(folder) = cache_folder(name, value, &working_dir) else {
                continue;
            };
            if folder.starts_with(&working_dir) {
                remove_links_below(&working_dir, &folder)?;
                continue;
            }
            let mine = cache.join(name.to_ascii_uppercase());
            remove_link(&cache)?;
            remove_link(&mine)?;
            fs::create_dir_all(&mine).map_err(|e| at(&mine, e))?;
            label_tree(&mine, OPEN, cancel).map_err(|e| at(&mine, e))?;
            writable.push(mine.clone());
            own.push((name.clone(), mine));
        }

        Ok(Prepared {
            temp,
            writable,
            own,
        })
    }

    /// [`HIDDEN`] on `file`, when there is one.
    pub(super) fn hide_file(file: &Path) -> io::Result<()> {
        if file.is_file() {
            set_label(file, HIDDEN, false).map_err(|e| at(file, e))?;
        }
        Ok(())
    }

    fn at(path: &Path, err: io::Error) -> io::Error {
        io::Error::new(err.kind(), format!("`{}`: {err}", path.display()))
    }

    impl Prepared {
        pub(super) fn configure(&self, cmd: &mut Command, extra_env: &BTreeMap<String, String>) {
            let set_by_config =
                |name: &str| extra_env.keys().any(|key| key.eq_ignore_ascii_case(name));
            cmd.env("TEMP", &self.temp).env("TMP", &self.temp);
            // A target folder from the user's environment serves their own builds; without it
            // cargo builds inside the workspace.
            for name in ["CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"] {
                if !set_by_config(name) {
                    cmd.env_remove(name);
                }
            }
            cmd.envs(self.own.iter().map(|(name, folder)| (name, folder)));
            // `TEMP` is inside the repository, which `git init`-less test folders must not find.
            cmd.env("GIT_CEILING_DIRECTORIES", &self.temp);
            // A console of its own: a process that shares the terminal can type into it.
            cmd.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        }

        pub(super) fn finish(self, exit_code: i32, stdout: &str, stderr: &str) -> Option<String> {
            // Before Relay touches the workspace again.
            for folder in &self.writable {
                let _ = remove_link(folder);
            }
            let _ = fs::remove_dir_all(&self.temp);

            // An empty cargo home of the gate's own fails an offline build without a refusal.
            let own_cargo_home = self
                .own
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("CARGO_HOME"));
            let offline = own_cargo_home && stderr.contains("offline");
            if exit_code == 0 || !(offline || looks_denied(stdout, stderr)) {
                return None;
            }
            let folders: Vec<String> = self
                .writable
                .iter()
                .map(|folder| format!("`{}`", folder.display()))
                .collect();
            let mut note = format!(
                "Relay: this command ran confined (low integrity). It can write only {}, and \
                 cannot read the operator folder. If it has to write elsewhere (a tool cache \
                 under your profile, for one), set `[verification] sandbox = \"off\"` in \
                 relay.toml.",
                folders.join(", ")
            );
            if ["failed to unpack", "failed to download", ".package-cache"]
                .iter()
                .any(|sign| stderr.contains(sign))
            {
                note.push_str(
                    " Cargo could not write its home: a dependency that is not unpacked there \
                     yet must be fetched first, with `cargo fetch` in a checkout of your own \
                     (not one under `.relay/`).",
                );
            }
            if stderr.contains("msys-2.0") {
                note.push_str(
                    " The Unix tools of Git for Windows and MSYS2 (`sh`, `bash`, `grep` and the \
                     like) cannot start at low integrity: a command that needs one needs \
                     `sandbox = \"off\"`.",
                );
            }
            for (name, folder) in &self.own {
                note.push_str(&format!(
                    " `{name}` names the gate's own `{}`, not the shared folder.",
                    folder.display()
                ));
            }
            if offline {
                note.push_str(
                    " An offline build finds only what is in there: leave out `--offline` for \
                     one run, which fetches inside the sandbox. Do not run cargo yourself with \
                     that folder as its home: the confined command writes it.",
                );
            }
            Some(note)
        }
    }

    fn looks_denied(stdout: &str, stderr: &str) -> bool {
        // Rust and Node name the error code; the rest is what Windows and tools say in English.
        const SIGNS: [&str; 8] = [
            // `STATUS_ACCESS_DENIED`, as a program that crashes on it prints it.
            "0xC0000022",
            "os error 5)",
            "Access is denied",
            "access is denied",
            "Permission denied",
            "EACCES",
            "EPERM",
            "0x80070005",
        ];
        SIGNS
            .iter()
            .any(|sign| stderr.contains(sign) || stdout.contains(sign))
    }

    /// The folder a shared cache setting names, if its name says it is one that gets written.
    /// Settings that name a tool or a library (`PROTOC`, `OPENSSL_DIR`, `JAVA_HOME`) must not
    /// become writable.
    fn cache_folder(name: &str, value: &str, working_dir: &Path) -> Option<PathBuf> {
        let name = name.to_ascii_uppercase();
        // `SCCACHE_ERROR_LOG` and `SCCACHE_CONF` name files.
        let written =
            (name.contains("CACHE") && !name.ends_with("_LOG") && !name.ends_with("_CONF"))
                || name.ends_with("TARGET_DIR")
                || [
                    "CARGO_HOME",
                    "GOTMPDIR",
                    "GRADLE_USER_HOME",
                    "NPM_CONFIG_STORE_DIR",
                ]
                .contains(&name.as_str());
        let value = value.trim();
        if !written || value.is_empty() || value.contains(';') {
            return None;
        }
        let path = Path::new(value);
        // A relative value without `..` stays inside the workspace; `1` or `true` do too.
        let folder = std::path::absolute(working_dir.join(path)).ok()?;
        (!folder.is_file()).then_some(folder)
    }

    /// Links at any step from `root` down to `folder`.
    fn remove_links_below(root: &Path, folder: &Path) -> io::Result<()> {
        let Ok(rest) = folder.strip_prefix(root) else {
            return Ok(());
        };
        let mut step = root.to_path_buf();
        for part in rest.components() {
            step.push(part);
            remove_link(&step)?;
        }
        Ok(())
    }

    /// `path` with links, short names and case resolved as far as it exists.
    fn resolved(path: &Path) -> PathBuf {
        let mut missing = Vec::new();
        for existing in path.ancestors() {
            if let Ok(real) = existing.canonicalize() {
                return missing.iter().rev().fold(real, |acc, part| acc.join(part));
            }
            missing.extend(existing.file_name());
        }
        path.to_path_buf()
    }

    fn inside_any(path: &Path, root: Option<&Path>) -> bool {
        root.is_some_and(|root| resolved(path).starts_with(resolved(root)))
    }

    fn inside(path: &Path, root: Option<PathBuf>) -> bool {
        inside_any(path, root.as_deref())
    }

    /// Label the folder `root` and everything in it, without following links. Items made later
    /// inherit the label, and items that have it already are left alone, so this is cheap after
    /// the first time.
    ///
    /// Whatever cannot be [`HIDDEN`] is an error, since it would stay readable. What cannot be
    /// [`OPEN`]ed below `root` is passed over: it stays as closed as it was.
    pub(crate) fn label_tree(
        root: &Path,
        label: Label,
        cancel: &dyn Fn() -> bool,
    ) -> io::Result<()> {
        let below = label_below(root, label, cancel);
        if cancel() {
            return Err(cancelled());
        }
        if !has_label(root, label, true) {
            set_label(root, label, true)?;
        }
        if label == HIDDEN {
            below?;
        }
        Ok(())
    }

    /// Everything below `folder`; the first failure, after trying the rest.
    fn label_below(folder: &Path, label: Label, cancel: &dyn Fn() -> bool) -> io::Result<()> {
        let entries = match fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(err) => return gone(Err(err)).map_err(|err| at(folder, err)),
        };
        let mut first_failure = Ok(());
        for entry in entries {
            if cancel() {
                return Err(cancelled());
            }
            let entry = match entry {
                Ok(entry) => entry,
                // The rest of the listing is lost with it.
                Err(err) => {
                    first_failure = first_failure.and(Err(at(folder, err)));
                    break;
                }
            };
            let path = entry.path();
            // Neither call follows a link.
            let done = entry.metadata().and_then(|meta| {
                if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    Ok(())
                } else if meta.is_dir() {
                    let below = label_below(&path, label, cancel);
                    label_item(&path, label, true).and(below)
                } else {
                    label_item(&path, label, false)
                }
            });
            first_failure = first_failure.and(gone(done).map_err(|err| at(&path, err)));
        }
        first_failure
    }

    fn cancelled() -> io::Error {
        io::Error::new(io::ErrorKind::Interrupted, "cancelled")
    }

    /// A file that has gone since it was listed needs no label.
    fn gone(result: io::Result<()>) -> io::Result<()> {
        match result {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }

    fn label_item(path: &Path, label: Label, folder: bool) -> io::Result<()> {
        if has_label(path, label, folder) {
            return Ok(());
        }
        // A hard link shares its label with its other names, which may be anywhere.
        if !folder && label == OPEN && link_count(path) != Some(1) {
            unshare(path)?;
        }
        set_label(path, label, folder)
    }

    fn link_count(path: &Path) -> Option<u32> {
        let file = fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        // SAFETY: a zeroed struct is valid output storage, and the handle is open.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut info) };
        (ok != 0).then_some(info.nNumberOfLinks)
    }

    /// Give `path` a file of its own with the same content.
    fn unshare(path: &Path) -> io::Result<()> {
        let mut copy = path.as_os_str().to_owned();
        copy.push(".relay-unshare");
        let copy = PathBuf::from(copy);
        // The name can be guessed, and a command may have put a link there: whatever stands
        // there goes, and the copy is a file that did not exist.
        remove_link(&copy)?;
        gone(fs::remove_file(&copy))?;
        copy_to_new_file(path, &copy)
            .and_then(|()| fs::rename(&copy, path))
            .inspect_err(|_| {
                let _ = fs::remove_file(&copy);
            })
    }

    /// The content and the modification time, which build tools compare.
    fn copy_to_new_file(from: &Path, to: &Path) -> io::Result<()> {
        let mut from = fs::File::open(from)?;
        let mut to = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)?;
        io::copy(&mut from, &mut to)?;
        to.set_modified(from.metadata()?.modified()?)
    }

    /// `path` as a NUL-terminated `\\?\` string, so that long paths work.
    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let full: Vec<u16> = std::path::absolute(path)?
            .as_os_str()
            .encode_wide()
            .collect();
        let text = OsString::from_wide(&full).to_string_lossy().into_owned();
        let (prefix, skip) = if text.starts_with(r"\\?\") {
            ("", 0)
        } else if text.starts_with(r"\\") {
            (r"\\?\UNC\", 2)
        } else {
            (r"\\?\", 0)
        };
        Ok(prefix
            .encode_utf16()
            .chain(full.into_iter().skip(skip))
            .chain(std::iter::once(0))
            .collect())
    }

    fn label_sid(kind: WELL_KNOWN_SID_TYPE) -> io::Result<[u32; SID_WORDS]> {
        let mut sid = [0u32; SID_WORDS];
        let mut size = std::mem::size_of_val(&sid) as u32;
        // SAFETY: `sid` is writable for `size` bytes and aligned for a SID.
        let ok = unsafe {
            CreateWellKnownSid(kind, ptr::null_mut(), sid.as_mut_ptr().cast(), &mut size)
        };
        check(ok)?;
        Ok(sid)
    }

    fn check(ok: BOOL) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub(crate) fn set_label(path: &Path, label: Label, folder: bool) -> io::Result<()> {
        let kind = if label.rid == LOW_RID {
            WinLowLabelSid
        } else {
            WinMediumLabelSid
        };
        let mut sid = label_sid(kind)?;
        let name = wide(path)?;
        let flags = if folder {
            u32::from(OBJECT_AND_CONTAINER_INHERIT)
        } else {
            0
        };
        // Room for an ACL with the one label entry, aligned as an ACL has to be.
        let mut acl = [0u32; 32];
        let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
        // SAFETY: every pointer refers to a local that outlives the calls; the descriptor only
        // borrows the ACL, which only borrows the SID.
        unsafe {
            check(InitializeAcl(
                acl_ptr,
                std::mem::size_of_val(&acl) as u32,
                ACL_REVISION,
            ))?;
            check(AddMandatoryAce(
                acl_ptr,
                ACL_REVISION,
                flags,
                label.policy,
                sid.as_mut_ptr().cast(),
            ))?;
            let mut descriptor: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let descriptor_ptr = (&raw mut descriptor).cast::<c_void>();
            check(InitializeSecurityDescriptor(
                descriptor_ptr,
                SECURITY_DESCRIPTOR_REVISION,
            ))?;
            check(SetSecurityDescriptorSacl(descriptor_ptr, 1, acl_ptr, 0))?;
            let apply = || {
                check(SetFileSecurityW(
                    name.as_ptr(),
                    LABEL_SECURITY_INFORMATION,
                    descriptor_ptr,
                ))
            };
            match apply() {
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    with_write_owner(&name, apply).map_err(|_| err)
                }
                done => done,
            }
        }
    }

    /// Run `apply` while the owner of `name` holds `WRITE_OWNER` on it.
    ///
    /// Setting a label needs that right, and a file restricted to `(R,W)`, as the daemon leaves
    /// the files that hold its tokens, grants it to nobody. The owner may always change the
    /// access list, so the right is added, and the list put back as it was.
    fn with_write_owner(name: &[u16], apply: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        let wanted = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
        let mut size = 0u32;
        // SAFETY: with no buffer, only the size needed is written.
        unsafe { GetFileSecurityW(name.as_ptr(), wanted, ptr::null_mut(), 0, &mut size) };
        let mut original = vec![0u32; (size as usize).div_ceil(4).max(1)];
        let original_ptr = original.as_mut_ptr().cast::<c_void>();
        let mut owner: PSID = ptr::null_mut();
        let mut list: *mut ACL = ptr::null_mut();
        let (mut present, mut defaulted): (BOOL, BOOL) = (0, 0);
        // SAFETY: `original` is as large as the call asked for; `owner` and `list` point into it
        // and are used while it lives. `wider` has room for the old entries and the new one.
        unsafe {
            check(GetFileSecurityW(
                name.as_ptr(),
                wanted,
                original_ptr,
                size,
                &mut size,
            ))?;
            check(GetSecurityDescriptorOwner(
                original_ptr,
                &mut owner,
                &mut defaulted,
            ))?;
            check(GetSecurityDescriptorDacl(
                original_ptr,
                &mut present,
                &mut list,
                &mut defaulted,
            ))?;
            if owner.is_null() || present == 0 || list.is_null() {
                return Err(io::Error::other("no owner or access list to widen"));
            }
            let revision = u32::from((*list).AclRevision);
            let length = usize::from((*list).AclSize)
                + std::mem::size_of::<ACCESS_ALLOWED_ACE>()
                + GetLengthSid(owner) as usize;
            let mut wider = vec![0u32; length.div_ceil(4)];
            let wider_ptr = wider.as_mut_ptr().cast::<ACL>();
            check(InitializeAcl(wider_ptr, (wider.len() * 4) as u32, revision))?;
            for index in 0..u32::from((*list).AceCount) {
                let mut entry: *mut c_void = ptr::null_mut();
                check(GetAce(list, index, &mut entry))?;
                let header = entry.cast::<ACE_HEADER>().read_unaligned();
                check(AddAce(
                    wider_ptr,
                    revision,
                    u32::MAX,
                    entry,
                    u32::from(header.AceSize),
                ))?;
            }
            check(AddAccessAllowedAce(wider_ptr, revision, WRITE_OWNER, owner))?;
            let mut descriptor: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let descriptor_ptr = (&raw mut descriptor).cast::<c_void>();
            check(InitializeSecurityDescriptor(
                descriptor_ptr,
                SECURITY_DESCRIPTOR_REVISION,
            ))?;
            check(SetSecurityDescriptorDacl(descriptor_ptr, 1, wider_ptr, 0))?;
            check(SetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                descriptor_ptr,
            ))?;
            let applied = apply();
            check(SetFileSecurityW(
                name.as_ptr(),
                DACL_SECURITY_INFORMATION,
                original_ptr,
            ))?;
            applied
        }
    }

    /// The label of `path` and the inheritance flags of its entry; `None` when it has none.
    pub(crate) fn label_of(path: &Path) -> io::Result<Option<(Label, u8)>> {
        let name = wide(path)?;
        let mut buffer = [0u32; 64];
        let descriptor = buffer.as_mut_ptr().cast::<c_void>();
        let mut needed = 0u32;
        let mut present: BOOL = 0;
        let mut defaulted: BOOL = 0;
        let mut acl: *mut ACL = ptr::null_mut();
        // SAFETY: `buffer` holds the descriptor, which the ACL and its entries point into, and
        // all of them are read while it lives.
        unsafe {
            check(GetFileSecurityW(
                name.as_ptr(),
                LABEL_SECURITY_INFORMATION,
                descriptor,
                std::mem::size_of_val(&buffer) as u32,
                &mut needed,
            ))?;
            check(GetSecurityDescriptorSacl(
                descriptor,
                &mut present,
                &mut acl,
                &mut defaulted,
            ))?;
            if present == 0 || acl.is_null() {
                return Ok(None);
            }
            for index in 0..u32::from((*acl).AceCount) {
                let mut entry: *mut c_void = ptr::null_mut();
                check(GetAce(acl, index, &mut entry))?;
                let header = entry.cast::<ACE_HEADER>().read_unaligned();
                if header.AceType != MANDATORY_LABEL_ACE_TYPE {
                    continue;
                }
                // Header, mask, then the SID, whose last part is the level.
                let words = entry.cast::<u32>();
                let policy = words.add(1).read_unaligned();
                let sid = words.add(2).cast::<u8>();
                let parts = GetLengthSid(sid.cast()) as usize / 4;
                let rid = words.add(2).add(parts - 1).read_unaligned();
                return Ok(Some((Label { rid, policy }, header.AceFlags)));
            }
        }
        Ok(None)
    }

    fn has_label(path: &Path, label: Label, folder: bool) -> bool {
        label_of(path).is_ok_and(|found| {
            found.is_some_and(|(found, flags)| {
                found == label
                    && (!folder
                        || flags & OBJECT_AND_CONTAINER_INHERIT == OBJECT_AND_CONTAINER_INHERIT)
            })
        })
    }

    pub(super) fn release(child: &Child) -> io::Result<()> {
        lower(child.as_raw_handle() as HANDLE)?;
        resume(child.id())
    }

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle is open and owned by `self`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// Set the integrity level of the token of `process` to low. What it starts inherits it.
    fn lower(process: HANDLE) -> io::Result<()> {
        let mut sid = label_sid(WinLowLabelSid)?;
        let mut token: HANDLE = ptr::null_mut();
        // SAFETY: `process` is the live handle of the child.
        check(unsafe {
            OpenProcessToken(process, TOKEN_ADJUST_DEFAULT | TOKEN_QUERY, &mut token)
        })?;
        let token = Handle(token);
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: sid.as_mut_ptr().cast(),
                Attributes: SE_GROUP_INTEGRITY,
            },
        };
        // SAFETY: `label` and the SID it points to live through the call.
        check(unsafe {
            let length = std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32
                + GetLengthSid(sid.as_mut_ptr().cast());
            SetTokenInformation(
                token.0,
                TokenIntegrityLevel,
                (&raw const label).cast::<c_void>(),
                length,
            )
        })
    }

    // The standard library's handle of the main thread is not stable, and `windows-sys` puts
    // these three behind a feature the workspace does not enable.
    #[repr(C)]
    struct ThreadEntry {
        size: u32,
        usage: u32,
        thread_id: u32,
        owner_process_id: u32,
        base_priority: i32,
        delta_priority: i32,
        flags: u32,
    }

    const SNAPSHOT_THREADS: u32 = 0x4;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> HANDLE;
        fn Thread32First(snapshot: HANDLE, entry: *mut ThreadEntry) -> BOOL;
        fn Thread32Next(snapshot: HANDLE, entry: *mut ThreadEntry) -> BOOL;
    }

    /// Resume the threads of the process `pid`, which was started suspended and so has one.
    pub(super) fn resume(pid: u32) -> io::Result<()> {
        // SAFETY: no preconditions.
        let snapshot = unsafe { CreateToolhelp32Snapshot(SNAPSHOT_THREADS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = Handle(snapshot);
        let mut entry = ThreadEntry {
            size: std::mem::size_of::<ThreadEntry>() as u32,
            usage: 0,
            thread_id: 0,
            owner_process_id: 0,
            base_priority: 0,
            delta_priority: 0,
            flags: 0,
        };
        let mut resumed = false;
        // SAFETY: the snapshot is open and `entry.size` says what may be written.
        let mut more = unsafe { Thread32First(snapshot.0, &mut entry) };
        while more != 0 {
            if entry.owner_process_id == pid {
                // SAFETY: a failed open returns null, which is checked.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.thread_id) };
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let thread = Handle(thread);
                // SAFETY: the handle is open with the right to resume.
                if unsafe { ResumeThread(thread.0) } == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                resumed = true;
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot.0, &mut entry) };
        }
        if resumed {
            Ok(())
        } else {
            Err(io::Error::other("the suspended process has no thread"))
        }
    }
}
