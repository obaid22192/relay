//! What a confined verification command can and cannot do. Windows only, no real CLI.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rly_core::{GateSandbox, GitCliPlumbing, RelayConfig, ShadowGate};
use tempfile::TempDir;

use crate::runner::{run_in_sandbox, CommandExecution};
use crate::sandbox::{self, windows, SandboxPlan};
use crate::tests::MockStateStore;
use crate::workspace::apply_workspace_extras;
use crate::ShadowGateEngine;

const LOW_SID: &str = "S-1-16-4096";
/// By full path: a `PATH` set up by Git for Windows has a `whoami` of its own.
const WHOAMI: &str = r"%SystemRoot%\System32\whoami.exe /groups";

/// A repository with a shadow workspace, a stand-in for the operator folder and a folder that
/// has nothing to do with either.
struct Scene {
    _tmp: TempDir,
    repo: PathBuf,
    shadow: PathBuf,
    operator: PathBuf,
    outside: PathBuf,
}

impl Scene {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let scene = Self {
            repo: root.join("repo"),
            shadow: root.join("repo").join(".relay").join("shadow"),
            operator: root.join("operator"),
            outside: root.join("outside"),
            _tmp: tmp,
        };
        for dir in [&scene.shadow, &scene.operator, &scene.outside] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(scene.operator.join("rlyd-1-1.json"), "operator-secret").unwrap();
        fs::write(scene.outside.join("notes.txt"), "outside-original").unwrap();
        scene
    }

    fn plan(&self, mode: GateSandbox) -> SandboxPlan {
        let mut plan = SandboxPlan::for_gate(&self.repo, mode);
        plan.hidden_folders.push(self.operator.clone());
        plan
    }

    fn run(&self, mode: GateSandbox, command: &str) -> CommandExecution {
        self.run_with(mode, command, &BTreeMap::new())
    }

    fn run_with(
        &self,
        mode: GateSandbox,
        command: &str,
        env: &BTreeMap<String, String>,
    ) -> CommandExecution {
        run_in_sandbox(&self.shadow, command, 120, env, &self.plan(mode), || false).unwrap()
    }

    /// `echo` into `file`; the exit code says whether the file could be written.
    fn write(&self, mode: GateSandbox, file: &Path) -> bool {
        self.run(mode, &format!("echo changed> \"{}\"", file.display()))
            .exit_code
            == 0
    }

    fn read(&self, mode: GateSandbox, file: &Path) -> CommandExecution {
        self.run(mode, &format!("type \"{}\"", file.display()))
    }
}

fn junction(link: &Path, target: &Path) {
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn the_child_is_low_before_it_runs_anything() {
    let scene = Scene::new();
    let env = BTreeMap::new();
    let confinement =
        sandbox::prepare(&scene.plan(GateSandbox::Auto), &scene.shadow, &env, &|| {
            false
        })
        .unwrap()
        .unwrap();
    let marker = scene.shadow.join("ran.txt");

    let mut cmd = Command::new("cmd");
    cmd.args([
        "/C",
        "echo ran> ran.txt && %SystemRoot%\\System32\\whoami.exe /groups",
    ])
    .current_dir(&scene.shadow)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    confinement.configure(&mut cmd, &env);
    let mut child = cmd.spawn().unwrap();

    // Still suspended, and so still at the level it was created with: it has done nothing.
    thread::sleep(Duration::from_millis(700));
    assert!(child.try_wait().unwrap().is_none());
    assert!(!marker.exists());

    confinement.release(&child).unwrap();
    let output = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(marker.exists());
    assert!(stdout.contains(LOW_SID), "{stdout}");
}

#[test]
fn the_command_and_its_children_are_low_and_off_is_not() {
    let scene = Scene::new();
    // `whoami` is a child of the shell; the second one a grandchild.
    for command in [WHOAMI.to_string(), format!("cmd /C \"{WHOAMI}\"")] {
        let run = scene.run(GateSandbox::Auto, &command);
        assert_eq!(run.exit_code, 0, "{}", run.stderr);
        assert!(run.stdout.contains(LOW_SID), "{}", run.stdout);

        let run = scene.run(GateSandbox::Off, &command);
        assert!(!run.stdout.contains(LOW_SID), "{}", run.stdout);
    }
}

#[test]
fn writes_stay_in_the_workspace() {
    let scene = Scene::new();
    let inside = scene.shadow.join("built.txt");
    let notes = scene.outside.join("notes.txt");

    assert!(scene.write(GateSandbox::Auto, &inside));
    assert!(!scene.write(GateSandbox::Auto, &notes));
    assert!(!scene.write(GateSandbox::Auto, &scene.outside.join("new.txt")));
    assert!(!scene.write(GateSandbox::Auto, &scene.repo.join("new.txt")));
    // A grandchild is no freer.
    let run = scene.run(
        GateSandbox::Auto,
        &format!("cmd /C \"echo changed> \"{}\"\"", notes.display()),
    );
    assert_ne!(run.exit_code, 0);
    assert_eq!(fs::read_to_string(&notes).unwrap(), "outside-original");
    assert!(!scene.outside.join("new.txt").exists());

    assert!(scene.write(GateSandbox::Off, &notes));
    assert!(fs::read_to_string(&notes).unwrap().starts_with("changed"));
}

#[test]
fn files_that_hold_tokens_cannot_be_read() {
    let scene = Scene::new();
    let runtime = scene.repo.join(".relay").join("runtime").join("worker");
    fs::create_dir_all(&runtime).unwrap();
    fs::write(runtime.join("mcp-config.json"), "agent-secret").unwrap();
    let daemon = scene.repo.join(".relay").join("daemon.json");
    fs::write(&daemon, "daemon-secret").unwrap();
    let secrets = [
        (scene.operator.join("rlyd-1-1.json"), "operator-secret"),
        (runtime.join("mcp-config.json"), "agent-secret"),
        (daemon, "daemon-secret"),
    ];

    for (file, secret) in &secrets {
        let run = scene.read(GateSandbox::Auto, file);
        assert_ne!(run.exit_code, 0, "{}", file.display());
        assert!(!run.stdout.contains(secret), "{}", run.stdout);
        // Relay and the agents still read them.
        assert_eq!(&fs::read_to_string(file).unwrap(), secret);
        let run = scene.read(GateSandbox::Off, file);
        assert!(run.stdout.contains(secret), "{}", run.stderr);
    }

    // Written after the folder was labelled, then restricted the way the daemon does it.
    let later = scene.operator.join("rlyd-2-2.json");
    fs::write(&later, "later-secret").unwrap();
    restrict_like_the_daemon(&later);
    let run = scene.read(GateSandbox::Auto, &later);
    assert_ne!(run.exit_code, 0);
    assert!(!run.stdout.contains("later-secret"), "{}", run.stdout);
}

/// What `rly_daemon` does to the files that hold its tokens.
fn restrict_like_the_daemon(file: &Path) {
    let user = std::env::var("USERNAME").unwrap();
    let status = Command::new("icacls")
        .arg(file)
        .args(["/inheritance:r", "/grant:r", &format!("{user}:(R,W)")])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
}

/// The access list as `icacls` prints it, without the label.
fn access_list(file: &Path) -> String {
    let output = Command::new("icacls").arg(file).output().unwrap();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.contains("Mandatory"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `KNOWN-LIMITS.md` 6.21: a `daemon.json` written while a command runs had no label until the
/// next run.
#[test]
fn a_daemon_file_written_after_a_run_was_set_up_is_hidden_on_request() {
    let scene = Scene::new();
    crate::hide_daemon_lock(&scene.repo).unwrap();

    let env = BTreeMap::new();
    let mut plan = scene.plan(GateSandbox::Auto);
    // As for a file that was not there when the run was set up.
    plan.hidden_files.clear();
    let daemon = scene.repo.join(".relay").join("daemon.json");
    fs::write(&daemon, "daemon-secret").unwrap();
    restrict_like_the_daemon(&daemon);
    let before = access_list(&daemon);
    let read = format!("type \"{}\"", daemon.display());
    let run = || run_in_sandbox(&scene.shadow, &read, 60, &env, &plan, || false).unwrap();
    assert!(run().stdout.contains("daemon-secret"), "nothing to hide");

    crate::hide_daemon_lock(&scene.repo).unwrap();

    let hidden = run();
    assert_ne!(hidden.exit_code, 0);
    assert!(
        !hidden.stdout.contains("daemon-secret"),
        "{}",
        hidden.stdout
    );
    assert_eq!(fs::read_to_string(&daemon).unwrap(), "daemon-secret");
    assert_eq!(access_list(&daemon), before);
}

/// The usual order: the daemon writes and restricts its files, then the gate runs beside them.
#[test]
fn the_gate_runs_beside_token_files_restricted_the_way_the_daemon_does_it() {
    let scene = Scene::new();
    let relay = scene.repo.join(".relay");
    let runtime = relay.join("runtime").join("worker");
    fs::create_dir_all(&runtime).unwrap();
    let files = [
        (relay.join("daemon.json"), "daemon-secret"),
        (scene.operator.join("rlyd-3-3.json"), "operator-secret-3"),
        (runtime.join("settings.json"), "agent-secret"),
    ];
    let mut lists = Vec::new();
    for (file, secret) in &files {
        fs::write(file, secret).unwrap();
        restrict_like_the_daemon(file);
        lists.push(access_list(file));
    }

    for _ in 0..2 {
        let run = scene.run(GateSandbox::Auto, "echo ran");
        assert_eq!(run.exit_code, 0, "{}", run.stderr);
    }

    for ((file, secret), before) in files.iter().zip(lists) {
        let run = scene.read(GateSandbox::Auto, file);
        assert_ne!(run.exit_code, 0, "{}", file.display());
        assert!(!run.stdout.contains(secret), "{}", run.stdout);
        assert_eq!(&fs::read_to_string(file).unwrap(), secret);
        assert_eq!(access_list(file), before);
    }
}

#[test]
fn the_run_has_a_temp_of_its_own_which_is_gone_afterwards() {
    let scene = Scene::new();
    let run = scene.run(
        GateSandbox::Auto,
        "echo scratch> \"%TEMP%\\scratch.txt\" && type \"%TMP%\\scratch.txt\" && echo %TEMP%",
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    assert!(run.stdout.contains("scratch"), "{}", run.stdout);
    assert!(run.stdout.contains(r".relay\gate-temp"), "{}", run.stdout);
    assert!(!scene.repo.join(".relay").join("gate-temp").exists());

    let run = scene.run(GateSandbox::Off, "echo %TEMP%");
    assert!(!run.stdout.contains("gate-temp"), "{}", run.stdout);
}

#[test]
fn a_denied_run_says_that_it_was_confined_and_how_to_turn_it_off() {
    let scene = Scene::new();
    let command = format!("echo x> \"{}\"", scene.outside.join("new.txt").display());

    let run = scene.run(GateSandbox::Auto, &command);
    assert!(
        run.stderr.starts_with("Relay: this command ran confined"),
        "{}",
        run.stderr
    );
    assert!(run.stderr.contains("[verification] sandbox = \"off\""));

    // A failure that has nothing to do with it, and a run that passes, say nothing.
    for command in ["exit 7", "echo Access is denied"] {
        let run = scene.run(GateSandbox::Auto, command);
        assert!(!run.stderr.contains("Relay:"), "{}", run.stderr);
    }
}

/// Git for Windows' `sh` dies like this at low integrity.
#[test]
fn a_unix_tool_that_cannot_start_is_explained() {
    let scene = Scene::new();
    let run = scene.run(
        GateSandbox::Auto,
        "echo sh.exe: fatal error in msys-2.0, NtCreateDirectoryObject: 0xC0000022 1>&2 & exit 1",
    );
    assert!(run.stderr.starts_with("Relay:"), "{}", run.stderr);
    assert!(run.stderr.contains("`sh`, `bash`"), "{}", run.stderr);
}

#[test]
fn a_shared_cache_setting_names_a_folder_of_the_gates_own() {
    let scene = Scene::new();
    let root = scene.repo.parent().unwrap();
    let shared = root.join("cache");
    let tool = root.join("toolchain");
    for dir in [&shared, &tool] {
        fs::create_dir_all(dir).unwrap();
    }
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let own = scene.repo.join(".relay").join("gate-cache");
    let env = BTreeMap::from([
        ("CARGO_TARGET_DIR".to_string(), text(&shared)),
        // Whatever a setting names, the repository too.
        ("BUILD_CACHE".to_string(), text(&scene.repo)),
        ("OPENSSL_DIR".to_string(), text(&tool)),
        ("LOCAL_CACHE".to_string(), "in-workspace".to_string()),
    ]);

    let run = scene.run_with(
        GateSandbox::Auto,
        "echo built> \"%CARGO_TARGET_DIR%\\built.txt\" && echo x> \"%BUILD_CACHE%\\x\" \
         && echo %OPENSSL_DIR% && echo %LOCAL_CACHE%",
        &env,
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    assert!(own.join("CARGO_TARGET_DIR").join("built.txt").is_file());
    assert!(own.join("BUILD_CACHE").join("x").is_file());
    assert!(!shared.join("built.txt").exists());
    assert!(!scene.repo.join("x").exists());
    assert!(run.stdout.contains(&text(&tool)), "{}", run.stdout);
    assert!(run.stdout.contains("in-workspace"), "{}", run.stdout);
    assert_eq!(windows::label_of(&shared).unwrap(), None);
    let run = scene.run_with(GateSandbox::Auto, "echo x> \"%OPENSSL_DIR%\\x\"", &env);
    assert_ne!(run.exit_code, 0);

    // Kept for the next run; with `off` the setting is what it says.
    let show = "type \"%CARGO_TARGET_DIR%\\built.txt\"";
    let run = scene.run_with(GateSandbox::Auto, show, &env);
    assert!(run.stdout.contains("built"), "{}", run.stderr);
    let run = scene.run_with(GateSandbox::Off, "echo %CARGO_TARGET_DIR%", &env);
    assert!(!run.stdout.contains("gate-cache"), "{}", run.stdout);

    // A link left in the place of the gate's own folder.
    fs::remove_dir_all(own.join("CARGO_TARGET_DIR")).unwrap();
    junction(&own.join("CARGO_TARGET_DIR"), &scene.outside);
    let run = scene.run_with(
        GateSandbox::Auto,
        "echo changed> \"%CARGO_TARGET_DIR%\\notes.txt\"",
        &env,
    );
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    assert!(!sandbox::is_link(&own.join("CARGO_TARGET_DIR")));
    assert_eq!(
        fs::read_to_string(scene.outside.join("notes.txt")).unwrap(),
        "outside-original"
    );
}

#[test]
fn a_cancel_is_looked_at_while_labelling() {
    let scene = Scene::new();
    let files: Vec<PathBuf> = (0..300)
        .map(|n| scene.shadow.join(format!("f{n}")))
        .collect();
    for file in &files {
        fs::write(file, "x").unwrap();
    }
    let asked = AtomicUsize::new(0);

    let run = run_in_sandbox(
        &scene.shadow,
        "echo x> ran.txt",
        60,
        &BTreeMap::new(),
        &scene.plan(GateSandbox::Auto),
        || asked.fetch_add(1, Ordering::SeqCst) > 50,
    )
    .unwrap();

    assert!(run.cancelled);
    assert!(!scene.shadow.join("ran.txt").exists());
    let unlabelled = files
        .iter()
        .filter(|file| windows::label_of(file).unwrap().is_none())
        .count();
    assert!(unlabelled > 200, "only {unlabelled} left unlabelled");
}

#[test]
fn a_target_folder_from_the_users_environment_is_not_passed_on() {
    let scene = Scene::new();
    let env = BTreeMap::new();
    let confinement =
        sandbox::prepare(&scene.plan(GateSandbox::Auto), &scene.shadow, &env, &|| {
            false
        })
        .unwrap()
        .unwrap();
    let mut cmd = Command::new("cmd");
    cmd.env("CARGO_TARGET_DIR", &scene.outside);
    confinement.configure(&mut cmd, &env);
    assert!(cmd
        .get_envs()
        .any(|(name, value)| name == "CARGO_TARGET_DIR" && value.is_none()));
}

#[test]
fn labelling_and_later_runs_do_not_follow_a_planted_junction() {
    let scene = Scene::new();
    let link = scene.shadow.join("way-out");
    // Windows 11 does not let a low process make this; an unconfined run, or an older Windows,
    // leaves it there.
    let run = scene.run(
        GateSandbox::Auto,
        &format!("mklink /J made \"{}\"", scene.outside.display()),
    );
    assert_ne!(run.exit_code, 0, "{}", run.stdout);
    junction(&link, &scene.outside);

    // The next run labels the workspace again: not what is behind the link.
    let run = scene.run(GateSandbox::Auto, "echo changed> way-out\\notes.txt");
    assert_ne!(run.exit_code, 0);
    let notes = scene.outside.join("notes.txt");
    assert_eq!(fs::read_to_string(&notes).unwrap(), "outside-original");
    assert_eq!(windows::label_of(&notes).unwrap(), None);
    assert_eq!(windows::label_of(&scene.outside).unwrap(), None);
}

#[test]
fn a_hard_link_to_a_file_outside_is_not_opened_with_the_workspace() {
    let scene = Scene::new();
    let notes = scene.outside.join("notes.txt");
    // As an unconfined run leaves it behind (pnpm links its store this way).
    fs::hard_link(&notes, scene.shadow.join("linked.txt")).unwrap();

    let run = scene.run(GateSandbox::Auto, "echo changed> linked.txt");
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    assert_eq!(fs::read_to_string(&notes).unwrap(), "outside-original");
    assert_eq!(windows::label_of(&notes).unwrap(), None);

    // A confined run cannot make such a link.
    let run = scene.run(
        GateSandbox::Auto,
        &format!("mklink /H made.txt \"{}\"", notes.display()),
    );
    assert_ne!(run.exit_code, 0, "{}", run.stdout);
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// The tree has a gitlink, the confined command makes a repository there, and the gate's own
/// Git would run that repository's configuration as the user.
#[test]
fn a_repository_planted_at_a_gitlink_is_gone_before_git_looks() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let sub = repo.join("sub");
    let marker = tmp.path().join("ran-as-the-user");
    fs::create_dir_all(&sub).unwrap();
    for dir in [&repo, &sub] {
        git(dir, &["init", "-q"]);
        git(dir, &["commit", "-q", "--allow-empty", "-m", "init"]);
    }
    fs::write(repo.join("file"), "x").unwrap();
    // `add` records the nested repository as a gitlink.
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "with a gitlink"]);

    let marker_path = marker.to_string_lossy().replace('\\', "/");
    let plant = format!(
        "git init -q sub && git -C sub -c user.name=t -c user.email=t@example.invalid commit -q \
         --allow-empty -m s && git -C sub config core.fsmonitor \"echo ran > '{marker_path}' #\" \
         && echo x> sub\\new"
    );
    let mut config = RelayConfig::default();
    config.verification.command = plant;
    let engine = ShadowGateEngine::new(
        &repo,
        Arc::new(MockStateStore::default()),
        Arc::new(GitCliPlumbing::new(&repo).unwrap()),
        config,
    );
    let shadow = engine.ensure_shadow_workspace().unwrap();
    let run = run_in_sandbox(
        &shadow,
        &engine.config.verification.command,
        120,
        &BTreeMap::new(),
        &SandboxPlan::for_gate(&repo, GateSandbox::Auto),
        || false,
    )
    .unwrap();
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    assert!(shadow.join("sub").join(".git").is_dir());

    engine.ensure_shadow_workspace().unwrap();
    assert!(!shadow.join("sub").join(".git").exists());
    assert!(!marker.exists(), "Git ran the planted configuration");
}

/// With a relative `core.hooksPath` (husky), the hooks Git runs are files of the work tree,
/// which the confined command writes.
#[test]
fn a_hook_planted_in_the_workspace_is_not_run_by_the_gate() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
    git(&repo, &["config", "core.hooksPath", ".husky/_"]);

    let marker = tmp.path().join("ran-as-the-user");
    let marker_path = marker.to_string_lossy().replace('\\', "/");
    let hook = tmp.path().join("hook");
    fs::write(&hook, format!("#!/bin/sh\necho ran > '{marker_path}'\n")).unwrap();
    // husky ignores its folder, so the hook stays where Git does not clean.
    let plant = format!(
        "mkdir .husky\\_ && echo *> .husky\\_\\.gitignore && copy \"{}\" .husky\\_\\post-index-change",
        hook.display()
    );

    // And a program where `core.hooksPath=NUL`, a relative path to Git, would look for one: a
    // folder really called `NUL`, which takes a `\\?\` path to make. Git finds a program there
    // only without this variable, which some shells set; an `rlyd` need not have it.
    std::env::remove_var("NoDefaultCurrentDirectoryInExePath");
    let source = tmp.path().join("planted.rs");
    fs::write(
        &source,
        "fn main() { std::fs::write(\"program-ran\", \"x\").unwrap(); }",
    )
    .unwrap();
    let program = tmp.path().join("planted.exe");
    let built = Command::new("rustc")
        .arg(&source)
        .arg("-o")
        .arg(&program)
        .status()
        .unwrap();
    assert!(built.success());
    let ignore_all = tmp.path().join("ignore-all");
    fs::write(&ignore_all, "*\n").unwrap();
    let nul = r"\\?\%CD%\NUL";
    let plant = format!(
        "{plant} && mkdir \"{nul}\" && copy \"{}\" \"{nul}\\.gitignore\" && \
         copy \"{}\" \"{nul}\\post-index-change.exe\"",
        ignore_all.display(),
        program.display()
    );

    let engine = ShadowGateEngine::new(
        &repo,
        Arc::new(MockStateStore::default()),
        Arc::new(GitCliPlumbing::new(&repo).unwrap()),
        RelayConfig::default(),
    );
    let shadow = engine.ensure_shadow_workspace().unwrap();
    let run = run_in_sandbox(
        &shadow,
        &plant,
        120,
        &BTreeMap::new(),
        &SandboxPlan::for_gate(&repo, GateSandbox::Auto),
        || false,
    )
    .unwrap();
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    let planted = shadow.join(".husky").join("_").join("post-index-change");
    assert!(planted.is_file());

    // Something for the gate's Git to write its index for.
    fs::write(shadow.join("left-behind"), "x").unwrap();
    engine.ensure_shadow_workspace().unwrap();
    assert!(!marker.exists(), "the gate's Git ran the planted hook");
    let program_ran = shadow.join("program-ran");
    assert!(
        !program_ran.exists(),
        "the gate's Git ran the planted program"
    );

    // The hook is live: Git without Relay's settings runs it.
    fs::write(shadow.join("left-behind"), "y").unwrap();
    let status = Command::new("git")
        .args(["add", "-A"])
        .current_dir(&shadow)
        .env("GIT_DIR", repo.join(".git"))
        .env("GIT_WORK_TREE", &shadow)
        .env("GIT_INDEX_FILE", tmp.path().join("control-index"))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(marker.exists(), "the planted hook would never have run");

    // So is the program, with the setting Relay had before.
    fs::write(shadow.join("left-behind"), "z").unwrap();
    let status = Command::new("git")
        .args(["-c", "core.hooksPath=NUL", "add", "-A"])
        .current_dir(&shadow)
        .env("GIT_DIR", repo.join(".git"))
        .env("GIT_WORK_TREE", &shadow)
        .env("GIT_INDEX_FILE", tmp.path().join("control-index"))
        .status()
        .unwrap();
    assert!(status.success());
    assert!(
        program_ran.exists(),
        "the planted program would never have run"
    );
}

/// Windows drops a trailing dot from a path, so such a folder is listed and cannot be opened. A
/// confined command can make one with a `\\?\` path.
#[test]
fn a_folder_that_cannot_be_opened_does_not_stop_the_gate() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir_all(repo.join("deps")).unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("kept.txt"), "kept").unwrap();
    git(&repo, &["add", "kept.txt"]);
    git(&repo, &["commit", "-qm", "init"]);
    fs::write(repo.join("deps").join("lib.txt"), "a dependency").unwrap();
    let mut config = RelayConfig::default();
    config.workspace.link_dependencies = vec!["deps".to_string()];
    let engine = ShadowGateEngine::new(
        &repo,
        Arc::new(MockStateStore::default()),
        Arc::new(GitCliPlumbing::new(&repo).unwrap()),
        config,
    );
    let shadow = engine.ensure_shadow_workspace().unwrap();
    let run = run_in_sandbox(
        &shadow,
        "mkdir \"\\\\?\\%CD%\\sub.\"",
        60,
        &BTreeMap::new(),
        &SandboxPlan::for_gate(&repo, GateSandbox::Auto),
        || false,
    )
    .unwrap();
    assert_eq!(run.exit_code, 0, "{}", run.stderr);
    assert!(sandbox::defuse(&shadow).is_err());

    let again = engine.ensure_shadow_workspace().unwrap();

    assert_eq!(fs::read_to_string(again.join("kept.txt")).unwrap(), "kept");
    sandbox::defuse(&again).unwrap();
    // The dependency link went as a link.
    assert_eq!(
        fs::read_to_string(repo.join("deps").join("lib.txt")).unwrap(),
        "a dependency"
    );
}

/// The copy that takes a hard link's place has a name that can be guessed.
#[test]
fn what_stands_where_an_unshared_copy_goes_is_not_written_into() {
    let scene = Scene::new();
    let other = scene.outside.join("other.txt");
    fs::write(&other, "content of the linked file").unwrap();
    let victim = scene.outside.join("notes.txt");
    fs::hard_link(&other, scene.shadow.join("f")).unwrap();
    fs::hard_link(&victim, scene.shadow.join("f.relay-unshare")).unwrap();

    windows::label_tree(&scene.shadow, windows::OPEN, &|| false).unwrap();

    assert_eq!(fs::read_to_string(&victim).unwrap(), "outside-original");
    assert_eq!(windows::label_of(&other).unwrap(), None);
    assert_eq!(
        fs::read_to_string(scene.shadow.join("f")).unwrap(),
        "content of the linked file"
    );
}

#[test]
fn a_link_in_place_of_the_shadow_workspace_is_not_written_through() {
    let scene = Scene::new();
    fs::remove_dir(&scene.shadow).unwrap();
    junction(&scene.shadow, &scene.outside);
    fs::create_dir_all(scene.outside.join(".git")).unwrap();

    sandbox::defuse(&scene.shadow).unwrap();

    assert!(!scene.shadow.exists());
    assert!(scene.outside.join(".git").is_dir());
    assert!(scene.outside.join("notes.txt").is_file());
}

#[test]
fn copies_and_dependency_links_do_not_write_through_planted_links() {
    let scene = Scene::new();
    fs::create_dir_all(scene.repo.join("conf")).unwrap();
    fs::write(scene.repo.join("conf").join(".env"), "from-repo").unwrap();
    fs::create_dir_all(scene.repo.join("deps").join("pkg")).unwrap();
    fs::write(scene.repo.join(".env"), "from-repo").unwrap();

    // Where a copy goes through a folder, to a file, and where a dependency link belongs.
    junction(&scene.shadow.join("conf"), &scene.outside);
    fs::hard_link(scene.outside.join("notes.txt"), scene.shadow.join(".env")).unwrap();
    junction(&scene.shadow.join("deps"), &scene.outside);

    let mut config = RelayConfig::default();
    config.workspace.copy_ignored = vec!["conf/.env".to_string(), ".env".to_string()];
    config.workspace.link_dependencies = vec!["deps".to_string()];
    // Twice: the second time, the dependency link is there.
    for _ in 0..2 {
        apply_workspace_extras(&scene.repo, &scene.shadow, &config).unwrap();
    }

    assert!(!scene.outside.join(".env").exists());
    assert_eq!(
        fs::read_to_string(scene.outside.join("notes.txt")).unwrap(),
        "outside-original"
    );
    assert!(!sandbox::is_link(&scene.shadow.join("conf")));
    for file in [
        scene.shadow.join("conf").join(".env"),
        scene.shadow.join(".env"),
    ] {
        assert_eq!(fs::read_to_string(&file).unwrap(), "from-repo");
    }
    assert!(sandbox::is_link(&scene.shadow.join("deps")));
    assert!(scene.shadow.join("deps").join("pkg").is_dir());

    // A copy whose way leads through the dependency link leaves the repository's file alone.
    fs::write(scene.repo.join("deps").join("pkg").join("local"), "dep").unwrap();
    config.workspace.copy_ignored = vec!["deps/pkg/local".to_string()];
    apply_workspace_extras(&scene.repo, &scene.shadow, &config).unwrap();
    assert_eq!(
        fs::read_to_string(scene.repo.join("deps").join("pkg").join("local")).unwrap(),
        "dep"
    );
}

/// The version of `itoa` this workspace builds with, so its sources are in the cargo home.
fn itoa_version() -> &'static str {
    let lock = include_str!("../../../Cargo.lock");
    let after = lock
        .split("name = \"itoa\"")
        .nth(1)
        .expect("itoa in Cargo.lock");
    after.split('"').nth(1).expect("its version")
}

/// A crate with one registry dependency, whose test checks what it can reach.
fn tiny_crate(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    let manifest = format!(
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
         [dependencies]\nitoa = \"={}\"\n[workspace]\n",
        itoa_version()
    );
    fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    fs::write(
        dir.join("src").join("lib.rs"),
        r#"
#[test]
fn probe() {
    assert_eq!(itoa::Buffer::new().format(7), "7");
    let secret = std::env::var("PROBE_SECRET").unwrap();
    assert!(std::fs::read_to_string(secret).is_err(), "read the operator file");
    let outside = std::env::var("PROBE_OUTSIDE").unwrap();
    assert!(std::fs::write(outside, "x").is_err(), "wrote outside");
    std::fs::write(std::env::temp_dir().join("scratch"), "x").expect("TEMP");
    println!("probe-ran");
}
"#,
    )
    .unwrap();
}

/// Needs the Rust toolchain, its linker and `itoa` in the cargo home; no network.
#[test]
fn cargo_test_with_a_registry_dependency_passes_confined() {
    let scene = Scene::new();
    tiny_crate(&scene.shadow);
    let target = scene.repo.parent().unwrap().join("probe-target");
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    let env = BTreeMap::from([
        ("CARGO_TARGET_DIR".to_string(), text(target.clone())),
        (
            "PROBE_SECRET".to_string(),
            text(scene.operator.join("rlyd-1-1.json")),
        ),
        (
            "PROBE_OUTSIDE".to_string(),
            text(scene.outside.join("from-the-build")),
        ),
    ]);

    // Twice: the second run builds on what the first one made.
    for _ in 0..2 {
        let run = scene.run_with(
            GateSandbox::Auto,
            "cargo test --offline -j 2 -- --nocapture",
            &env,
        );
        assert_eq!(run.exit_code, 0, "{}\n{}", run.stdout, run.stderr);
        assert!(run.stdout.contains("probe-ran"), "{}", run.stdout);
        println!(
            "confined cargo test of the tiny crate: {} ms",
            run.duration_ms
        );
    }
    let own = scene.repo.join(".relay").join("gate-cache");
    assert!(own.join("CARGO_TARGET_DIR").join("debug").is_dir());
    assert!(!target.exists());
}

/// A crate with a build script, which runs code of the project before anything is compiled.
fn crate_with_build_script(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(
        dir.join("build.rs"),
        r#"
fn main() {
    let secret = std::env::var("PROBE_SECRET").unwrap();
    assert!(std::fs::read_to_string(secret).is_err(), "build script read the operator file");
    let outside = std::env::var("PROBE_OUTSIDE").unwrap();
    assert!(std::fs::write(outside, "x").is_err(), "build script wrote outside");
    let made = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("made.rs");
    std::fs::write(made, "pub const MADE: u32 = 7;").expect("OUT_DIR");
}
"#,
    )
    .unwrap();
    fs::write(
        dir.join("src").join("lib.rs"),
        r#"
include!(concat!(env!("OUT_DIR"), "/made.rs"));

#[test]
fn probe() {
    assert_eq!(MADE, 7);
    println!("probe-ran");
}
"#,
    )
    .unwrap();
}

/// Needs the Rust toolchain and its linker; no network.
#[test]
fn a_build_script_is_confined_like_the_command_that_runs_it() {
    let run = |mode| {
        let scene = Scene::new();
        crate_with_build_script(&scene.shadow);
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        let env = BTreeMap::from([
            (
                "PROBE_SECRET".to_string(),
                text(scene.operator.join("rlyd-1-1.json")),
            ),
            (
                "PROBE_OUTSIDE".to_string(),
                text(scene.outside.join("from-the-build")),
            ),
        ]);
        scene.run_with(mode, "cargo test --offline -j 2 -- --nocapture", &env)
    };

    let confined = run(GateSandbox::Auto);
    assert_eq!(
        confined.exit_code, 0,
        "{}\n{}",
        confined.stdout, confined.stderr
    );
    assert!(confined.stdout.contains("probe-ran"), "{}", confined.stdout);

    // The checks of the build script are real ones: unconfined, it reads that file.
    let free = run(GateSandbox::Off);
    assert_ne!(free.exit_code, 0);
    assert!(
        free.stderr.contains("build script read the operator file"),
        "{}",
        free.stderr
    );
}

/// A shared cargo home becomes an empty one of the gate's own.
#[test]
fn an_offline_build_with_a_shared_cargo_home_is_explained() {
    let scene = Scene::new();
    tiny_crate(&scene.shadow);
    let env = BTreeMap::from([(
        "CARGO_HOME".to_string(),
        scene
            .outside
            .join("shared-home")
            .to_string_lossy()
            .into_owned(),
    )]);
    let run = scene.run_with(GateSandbox::Auto, "cargo test --offline", &env);
    assert_ne!(run.exit_code, 0);
    assert!(run.stderr.starts_with("Relay:"), "{}", run.stderr);
    assert!(
        run.stderr.contains("leave out `--offline`"),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("cargo fetch"), "{}", run.stderr);
    assert!(run.stderr.contains("gate-cache"), "{}", run.stderr);
}

#[test]
fn a_dependency_that_cannot_be_unpacked_is_explained() {
    let scene = Scene::new();
    tiny_crate(&scene.shadow);
    // A cargo home with the crate downloaded and not unpacked, which Relay does not open.
    let real = std::env::var_os("CARGO_HOME").map_or_else(
        || PathBuf::from(std::env::var_os("USERPROFILE").unwrap()).join(".cargo"),
        PathBuf::from,
    );
    let home = scene.outside.join("cargo-home");
    let version = itoa_version();
    let mut copied = 0;
    for registry in fs::read_dir(real.join("registry").join("cache")).unwrap() {
        let name = registry.unwrap().file_name();
        for file in [
            PathBuf::from("cache")
                .join(&name)
                .join(format!("itoa-{version}.crate")),
            PathBuf::from("index").join(&name).join("config.json"),
            PathBuf::from("index")
                .join(&name)
                .join(r".cache\it\oa\itoa"),
        ] {
            let from = real.join("registry").join(&file);
            let to = home.join("registry").join(&file);
            if from.is_file() {
                fs::create_dir_all(to.parent().unwrap()).unwrap();
                fs::copy(from, to).unwrap();
                copied += 1;
            }
        }
    }
    assert!(copied >= 3, "no cached `itoa` under {}", real.display());

    let run = scene.run(
        GateSandbox::Auto,
        &format!(
            "set \"CARGO_HOME={}\" && cargo test --offline",
            home.display()
        ),
    );
    assert_ne!(run.exit_code, 0);
    assert!(run.stderr.contains("cargo fetch"), "{}", run.stderr);
    assert!(run.stderr.contains("sandbox = \"off\""), "{}", run.stderr);
}

#[test]
fn cancel_ends_a_confined_tree() {
    let scene = Scene::new();
    let cancel = AtomicBool::new(false);
    let started = scene.shadow.join("started.txt");
    // The grandchild would write `late.txt` if it lived.
    // `&`: at low integrity `ping` sends nothing and fails, but waits all the same.
    let command = "echo x> started.txt && cmd /C \"ping -n 6 127.0.0.1 >nul & echo x> late.txt\"";

    thread::scope(|scope| {
        let run = scope.spawn(|| {
            run_in_sandbox(
                &scene.shadow,
                command,
                60,
                &BTreeMap::new(),
                &scene.plan(GateSandbox::Auto),
                || cancel.load(Ordering::SeqCst),
            )
            .unwrap()
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        while !started.exists() {
            assert!(Instant::now() < deadline, "the command did not start");
            thread::sleep(Duration::from_millis(20));
        }
        cancel.store(true, Ordering::SeqCst);
        assert!(run.join().unwrap().cancelled);
    });
    thread::sleep(Duration::from_secs(7));
    assert!(!scene.shadow.join("late.txt").exists());
}
