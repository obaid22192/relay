//! Small compiled programs for tests, where a script will not do.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The Windows mocks are batch files, which cannot take an argument with a line break in it, and a
/// handoff passes the new process a multi-line system prompt. This puts a small executable in front
/// of the same PowerShell script; it logs each argument on one line. Unix mocks need none of this.
pub fn take_any_argument(mock: PathBuf, args_log: &Path) -> PathBuf {
    if !cfg!(windows) {
        return mock;
    }
    let script = mock.with_extension("ps1");
    let source = mock.with_extension("rs");
    let exe = mock.with_extension("exe");
    let code = format!(
        r#"use std::io::Write;
fn main() {{
    let mut log = std::fs::OpenOptions::new().append(true).create(true).open({args_log:?}).expect("log");
    for arg in std::env::args().skip(1) {{
        writeln!(log, "{{}}", arg.replace(['\r', '\n'], " ")).expect("log");
    }}
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", {script:?}])
        .status()
        .expect("powershell");
    std::process::exit(status.code().unwrap_or(1));
}}
"#
    );
    fs::write(&source, code).expect("write mock source");
    build_exe(&source, &exe);
    exe
}

pub fn build_exe(source: &Path, exe: &Path) {
    let built = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--edition", "2021", "-o"])
        .arg(exe)
        .arg(source)
        .status()
        .expect("run rustc");
    assert!(built.success(), "cannot build {}", exe.display());
}

/// A harmless stand-in for a program that must not be started: all it does is leave a marker file.
/// Returns the program and the marker.
pub fn marker_exe(dir: &Path) -> (PathBuf, PathBuf) {
    let marker = dir.join("started.marker");
    let source = dir.join("marker.rs");
    let exe = dir.join(if cfg!(windows) {
        "marker.exe"
    } else {
        "marker"
    });
    let code =
        format!("fn main() {{ std::fs::write({marker:?}, \"started\").expect(\"marker\"); }}");
    fs::write(&source, code).expect("write marker source");
    build_exe(&source, &exe);
    (exe, marker)
}
