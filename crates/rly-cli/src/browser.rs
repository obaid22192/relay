//! Opening the web page in the default browser.
//!
//! Other local users can read the command line of every process, so the operator token must not be
//! on one. It goes into a file only the user can read, whose page leads the browser to the link.
//! That file lies beside the operator file, in the one folder that agents are kept out of.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use rly_core::{new_ulid, Result, RlyError};

/// How long the browser has to read the file.
pub const REDIRECT_LIFETIME: Duration = Duration::from_secs(15);

const FILE_PREFIX: &str = "rly-ui-";
const FILE_SUFFIX: &str = ".html";

/// Where a redirect file can be put so that the user's browser can read it, but no other user and
/// no confined agent: the folder of `operator_file`. Never the temporary folder, which confined
/// agents can read.
///
/// `None` on Linux: browsers installed as Snap or Flatpak packages see no hidden folders, so there
/// is no place that is known to work.
pub fn redirect_dir(operator_file: Option<&Path>) -> Option<PathBuf> {
    if cfg!(any(windows, target_os = "macos")) {
        operator_file?.parent().map(Path::to_path_buf)
    } else {
        None
    }
}

/// A page that leads to `url`; deleted when dropped.
#[derive(Debug)]
pub struct RedirectFile {
    path: PathBuf,
}

impl RedirectFile {
    pub fn create(dir: &Path, url: &str) -> Result<Self> {
        let path = dir.join(format!("{FILE_PREFIX}{}{FILE_SUFFIX}", new_ulid()));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        let redirect = Self { path };
        // While it is still empty.
        #[cfg(windows)]
        restrict_to_user(&redirect.path)?;
        file.write_all(redirect_page(url)?.as_bytes())?;
        Ok(redirect)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RedirectFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Leave `path` with no rights but the current user's, whatever its folder passes on and whatever
/// the file started with. The folder is private if `rlyd` made it, but `RLY_OPERATOR_DIR` can name
/// one that was there before.
#[cfg(windows)]
fn restrict_to_user(path: &Path) -> Result<()> {
    rly_core::restrict_to_owner(path).map_err(|err| {
        RlyError::Runtime(format!(
            "cannot restrict {} to the current user: {err}",
            path.display()
        ))
    })
}

fn redirect_page(url: &str) -> Result<String> {
    // A JSON string is a JavaScript string; without `<` it cannot end the script element.
    let url = serde_json::to_string(url)?.replace('<', "\\u003c");
    // `replace` leaves no history entry for this file.
    Ok(format!(
        "<!doctype html>\n<meta charset=\"utf-8\">\n<title>Relay</title>\n\
         <script>location.replace({url});</script>\n"
    ))
}

/// Delete files that an interrupted run left behind.
pub fn remove_leftovers(dir: &Path, older_than: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with(FILE_PREFIX) && name.ends_with(FILE_SUFFIX)) {
            continue;
        }
        let modified = entry.metadata().and_then(|meta| meta.modified());
        // A younger one may belong to another `rly ui --open` that is still running.
        if modified.is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= older_than)) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Open a file or address with the program the user has chosen for it.
pub fn open(target: impl AsRef<std::ffi::OsStr>) -> Result<()> {
    let mut command = if cfg!(windows) {
        // Not `cmd /c start`, which would interpret special characters in the address.
        let mut command = Command::new("rundll32");
        command.arg("url.dll,FileProtocolHandler");
        command
    } else if cfg!(target_os = "macos") {
        Command::new("open")
    } else {
        Command::new("xdg-open")
    };
    command
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            RlyError::Runtime(format!(
                "cannot open a browser ({e}); open the address that `rly ui` prints yourself"
            ))
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "http://127.0.0.1:7501/ui#token=ab-1_2.C%26d";

    #[test]
    fn the_redirect_file_leads_to_the_link_and_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let file = RedirectFile::create(dir.path(), LINK).unwrap();
        let path = file.path().to_path_buf();
        let page = fs::read_to_string(&path).unwrap();
        assert!(
            page.contains(&format!("location.replace(\"{LINK}\")")),
            "{page}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        #[cfg(windows)]
        assert_user_alone(&path);
        drop(file);
        assert!(!path.exists());
    }

    /// The entries of the access list of `path`, as `icacls` prints them, in lower case.
    #[cfg(windows)]
    fn entries(path: &Path) -> Vec<String> {
        let listed = Command::new("icacls").arg(path).output().unwrap().stdout;
        let listed = String::from_utf8_lossy(&listed).to_lowercase();
        listed
            .lines()
            .take_while(|line| !line.trim().is_empty())
            .filter_map(|line| line.rfind(' ').map(|at| line[at + 1..].to_string()))
            .filter(|entry| entry.contains(":("))
            .collect()
    }

    #[cfg(windows)]
    fn assert_user_alone(path: &Path) {
        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        let left = entries(path);
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].ends_with(&format!("{user}:(f)")), "{left:?}");
    }

    /// In a folder that passes nothing on, a new file gets the account's default list: entries of
    /// its own, which turning inheritance off keeps. A CI runner's files start like that.
    #[cfg(windows)]
    #[test]
    fn the_redirect_file_keeps_no_entry_it_started_with() {
        let dir = tempfile::tempdir().unwrap();
        let user = std::env::var("USERNAME").unwrap();
        let done = Command::new("icacls")
            .arg(dir.path())
            .args(["/inheritance:r", "/grant:r", &format!("{user}:F")])
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
        let probe = dir.path().join("probe");
        fs::write(&probe, "").unwrap();
        assert!(entries(&probe).len() > 1, "{:?}", entries(&probe));

        let file = RedirectFile::create(dir.path(), LINK).unwrap();

        assert_user_alone(file.path());
        assert!(fs::read_to_string(file.path()).unwrap().contains(LINK));
    }

    #[test]
    fn the_redirect_file_goes_beside_the_operator_file_or_nowhere() {
        let operator_file = Path::new("state").join("operator").join("rlyd-1-2.json");
        let expected =
            cfg!(any(windows, target_os = "macos")).then(|| Path::new("state").join("operator"));
        assert_eq!(redirect_dir(Some(&operator_file)), expected);
        assert_eq!(redirect_dir(None), None);
    }

    #[test]
    fn the_address_cannot_break_out_of_the_script() {
        let page = redirect_page("http://x/\"</script><b>").unwrap();
        assert_eq!(page.matches("</script>").count(), 1, "{page}");
        assert!(page.contains(r#"http://x/\"\u003c/script>"#), "{page}");
    }

    #[test]
    fn leftovers_are_deleted_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let left = RedirectFile::create(dir.path(), LINK).unwrap();
        let other = dir.path().join("rly-ui-notes.txt");
        fs::write(&other, "mine").unwrap();
        remove_leftovers(dir.path(), Duration::from_secs(60));
        assert!(left.path().exists(), "it may still be in use");
        remove_leftovers(dir.path(), Duration::ZERO);
        assert!(!left.path().exists());
        assert!(other.exists());
    }
}
