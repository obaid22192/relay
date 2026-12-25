use std::fs;
use std::path::{Component, Path, PathBuf};

use rly_core::{RelayConfig, Result, RlyError};

#[cfg(windows)]
use crate::sandbox;

/// Ensure `shadow_path` has all configured `copy_ignored` files/directories and
/// `link_dependencies` junctions/symlinks without disturbing existing ignored caches.
pub fn apply_workspace_extras(
    repo_root: &Path,
    shadow_path: &Path,
    config: &RelayConfig,
) -> Result<()> {
    let target = Target {
        repo_root,
        shadow_path,
        dependencies: &config.workspace.link_dependencies,
    };
    copy_ignored_entries(
        repo_root,
        shadow_path,
        &config.workspace.copy_ignored,
        &target,
    )?;
    link_dependency_entries(repo_root, shadow_path, &target)?;
    Ok(())
}

/// The shadow workspace as a place to write into, after a command that may have planted links
/// in it has run.
// Only Windows has the sandbox, so elsewhere the two paths are not read.
#[cfg_attr(not(windows), allow(dead_code))]
struct Target<'a> {
    repo_root: &'a Path,
    shadow_path: &'a Path,
    dependencies: &'a [String],
}

impl Target<'_> {
    /// Remove every link on the way to `dst` except the dependency links made here. `false`:
    /// the way goes through one of those, so `dst` is the repository's own file already.
    #[cfg(windows)]
    fn clear_way(&self, dst: &Path) -> Result<bool> {
        let Ok(rel) = dst.strip_prefix(self.shadow_path) else {
            return Ok(true);
        };
        let mut step = self.shadow_path.to_path_buf();
        let mut rel_step = PathBuf::new();
        for part in rel.components() {
            step.push(part);
            rel_step.push(part);
            if !sandbox::is_link(&step) {
                continue;
            }
            if self.is_dependency_link(&step, &rel_step) {
                return Ok(false);
            }
            sandbox::remove_link(&step)?;
        }
        Ok(true)
    }

    #[cfg(not(windows))]
    fn clear_way(&self, _dst: &Path) -> Result<bool> {
        Ok(true)
    }

    #[cfg(windows)]
    fn is_dependency_link(&self, link: &Path, rel: &Path) -> bool {
        self.dependencies
            .iter()
            .any(|dep| matches!(validate_relative_path(dep), Ok(Some(dep)) if dep == rel))
            && matches!(
                (fs::canonicalize(link), fs::canonicalize(self.repo_root.join(rel))),
                (Ok(found), Ok(expected)) if found == expected
            )
    }
}

/// Validate that `rel` is a safe relative path (no root, drive prefix, or `..` traversal)
/// across both Windows and Unix path separator conventions.
fn validate_relative_path(raw: &str) -> Result<Option<PathBuf>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let slash_normalized = trimmed.replace('\\', "/");
    if slash_normalized.starts_with('/')
        || (slash_normalized.len() >= 2
            && slash_normalized.as_bytes()[0].is_ascii_alphabetic()
            && slash_normalized.as_bytes()[1] == b':')
    {
        return Err(RlyError::Config(format!(
            "configured path `{raw}` must be relative to repository root without `..`"
        )));
    }
    let path = Path::new(&slash_normalized);
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => normalized.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RlyError::Config(format!(
                    "configured path `{raw}` must be relative to repository root without `..`"
                )));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Ok(None);
    }
    Ok(Some(normalized))
}

fn copy_ignored_entries(
    repo_root: &Path,
    shadow_path: &Path,
    patterns: &[String],
    target: &Target<'_>,
) -> Result<Vec<PathBuf>> {
    let mut copied = Vec::new();
    for pattern in patterns {
        let Some(rel) = validate_relative_path(pattern)? else {
            continue;
        };

        // Support simple wildcard filename matching (e.g. `.env.*`) as well as exact paths.
        if pattern.contains('*') {
            if let Some(file_pattern) = rel.file_name().and_then(|s| s.to_str()) {
                let rel_parent = rel.parent().unwrap_or_else(|| Path::new(""));
                let search_dir = repo_root.join(rel_parent);
                if search_dir.is_dir() {
                    for entry in fs::read_dir(&search_dir)? {
                        let entry = entry?;
                        let name = entry.file_name();
                        if let Some(name_str) = name.to_str() {
                            if wildcard_match(file_pattern, name_str) {
                                let src = entry.path();
                                let dst = shadow_path.join(rel_parent).join(&name);
                                copy_path_preserving_unrelated(&src, &dst, target, &mut copied)?;
                            }
                        }
                    }
                }
            }
            continue;
        }

        let src = repo_root.join(&rel);
        if !src.exists() {
            continue;
        }
        let dst = shadow_path.join(&rel);
        copy_path_preserving_unrelated(&src, &dst, target, &mut copied)?;
    }
    Ok(copied)
}

fn copy_path_preserving_unrelated(
    src: &Path,
    dst: &Path,
    target: &Target<'_>,
    copied: &mut Vec<PathBuf>,
) -> Result<()> {
    if !target.clear_way(dst)? {
        return Ok(());
    }
    if src.is_file() {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        // Writing over a hard link would write into its other names. A copy keeps the source's
        // modification time, so nothing is rebuilt for this.
        if cfg!(windows) {
            let _ = fs::remove_file(dst);
        }
        fs::copy(src, dst)?;
        copied.push(dst.to_path_buf());
    } else if src.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            copy_path_preserving_unrelated(&child_src, &child_dst, target, copied)?;
        }
    }
    Ok(())
}

fn link_dependency_entries(
    repo_root: &Path,
    shadow_path: &Path,
    target: &Target<'_>,
) -> Result<()> {
    for dep in target.dependencies {
        let Some(rel) = validate_relative_path(dep)? else {
            continue;
        };
        let src = repo_root.join(&rel);
        if !src.is_dir() {
            continue;
        }
        let dst = shadow_path.join(&rel);
        // The folders above it first; the dependency's own link is looked at below.
        if let Some(parent) = dst.parent() {
            if !target.clear_way(parent)? {
                continue;
            }
        }
        // A link that leads somewhere else was not made here.
        #[cfg(windows)]
        if sandbox::is_link(&dst) && !target.is_dependency_link(&dst, &rel) {
            sandbox::remove_link(&dst)?;
        }
        // Preserve existing directory, cache, symlink, or junction in `.relay/shadow/`.
        if dst.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        create_dir_link(&src, &dst)?;
    }
    Ok(())
}

#[cfg(windows)]
fn create_dir_link(source_dir: &Path, target_dir: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    let src_clean = strip_extended_prefix(source_dir);
    let dst_clean = strip_extended_prefix(target_dir);

    let output = Command::new("cmd")
        .raw_arg(format!("/C \"mklink /J \"{dst_clean}\" \"{src_clean}\"\""))
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(RlyError::Driver(format!(
            "failed to create NTFS junction `{dst_clean}` -> `{src_clean}`: {} {}",
            stderr.trim(),
            stdout.trim()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn strip_extended_prefix(path: &Path) -> String {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{stripped}")
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        stripped.to_string()
    } else {
        s.into_owned()
    }
}

#[cfg(unix)]
fn create_dir_link(source_dir: &Path, target_dir: &Path) -> Result<()> {
    // Resolve relative `source_dir` against cwd so the symlink does not depend on `target_dir`'s
    // parent directory.
    let abs_source = std::path::absolute(source_dir).unwrap_or_else(|_| source_dir.to_path_buf());
    std::os::unix::fs::symlink(&abs_source, target_dir).map_err(|e| {
        RlyError::Driver(format!(
            "failed to create symlink `{}` -> `{}`: {e}",
            target_dir.display(),
            abs_source.display()
        ))
    })
}

#[cfg(not(any(windows, unix)))]
fn create_dir_link(source_dir: &Path, target_dir: &Path) -> Result<()> {
    let mut copied = Vec::new();
    let nothing_linked = Target {
        repo_root: source_dir,
        shadow_path: target_dir,
        dependencies: &[],
    };
    copy_path_preserving_unrelated(source_dir, target_dir, &nothing_linked, &mut copied)
}

/// Simple `*` wildcard matcher for filenames.
fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}
