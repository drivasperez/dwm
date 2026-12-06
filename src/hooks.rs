//! Lifecycle hooks: user-defined scripts dwm runs at points in a workspace's
//! life.
//!
//! - `setup` runs after `dwm new` (and `dwm lease` creating a new member)
//!   provisions a workspace, e.g. `npm install` or copying `.env`.
//! - `release` runs when a lease ends, e.g. `cargo clean` to free disk while
//!   keeping the checkout for the next lease. `dwm release` runs it in the
//!   foreground; a lease that ends because its Rex pane closed runs it in the
//!   background the first time dwm notices (see [`spawn_detached`]).
//! - `archive` runs before `dwm delete` or `dwm prune` removes a workspace.
//! - `run` is reserved: dwm has no "start the app" step to attach it to. It is
//!   parsed for Conductor compatibility and never invoked.
//!
//! ## Configuration sources, in precedence order
//!
//! 1. `<repo-root>/.dwm.toml` (canonical)
//!
//!    ```toml
//!    [scripts]
//!    setup = "npm install && cp ../main/.env .env"
//!    release = "cargo clean"
//!    archive = "..."
//!    ```
//!
//! 2. `<repo-root>/conductor.json` (drop-in compatibility with Conductor:
//!    <https://www.conductor.build/docs/reference/conductor-json>)
//!
//!    ```json
//!    {
//!      "scripts": {
//!        "setup": "npm install",
//!        "run": "npm run dev",
//!        "archive": "..."
//!      }
//!    }
//!    ```
//!
//!    Conductor has no lease concept, so `release` is read from `.dwm.toml`
//!    only. Other Conductor fields (`runScriptMode`, `enterpriseDataPrivacy`,
//!    etc.), including unknown keys inside `scripts`, are accepted and ignored
//!    so that an existing `conductor.json` "just works" without edits.
//!
//! In `.dwm.toml`, by contrast, unknown keys under `[scripts]` are an error,
//! like every other unknown key in that file: a misspelt `setpu = ...` would
//! otherwise silently never run.
//!
//! When neither file exists, an empty [`Hooks`] is returned and no script runs.
//! When a file exists but is malformed, [`load`] returns an error so that
//! `dwm new` surfaces it rather than silently skipping the hook.
//!
//! ## Environment variables
//!
//! Every hook runs with these env vars set on the child:
//!
//! - `DWM_WORKSPACE_PATH` — absolute path of the workspace
//! - `DWM_WORKSPACE_NAME` — workspace name
//! - `DWM_REPO_ROOT` — absolute path of the original repository root
//! - `DWM_VCS` — `"jj"` or `"git"`
//! - `DWM_FROM_WORKSPACE` — the `--from <name>` value, if provided (setup only)
//! - `CONDUCTOR_ROOT_PATH` — alias of `DWM_REPO_ROOT` (the original repo root).
//!   Matches Conductor's semantic so scripts like
//!   `cp $CONDUCTOR_ROOT_PATH/.env.local .env.local` Just Work.
//! - `CONDUCTOR_WORKSPACE_PATH` — alias of `DWM_WORKSPACE_PATH`
//! - `CONDUCTOR_WORKSPACE_NAME` — alias of `DWM_WORKSPACE_NAME`

use anyhow::{Context, Result};
use serde::Deserialize;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;

use crate::vcs::VcsType;

/// Lifecycle hook commands declared by the user. `run` is parsed for
/// Conductor compatibility but never invoked.
///
/// This is the strict `.dwm.toml` `[scripts]` shape; `conductor.json` is parsed
/// through its own lenient struct in [`crate::config::parse_conductor_json`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
    pub setup: Option<String>,
    pub release: Option<String>,
    pub run: Option<String>,
    pub archive: Option<String>,
}

/// Which lifecycle hook is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    Setup,
    Release,
    Archive,
}

impl HookKind {
    fn label(self) -> &'static str {
        match self {
            HookKind::Setup => "setup",
            HookKind::Release => "release",
            HookKind::Archive => "archive",
        }
    }

    /// What still happens despite the script failing.
    fn failure_consequence(self) -> &'static str {
        match self {
            HookKind::Setup => "workspace was created but is unconfigured",
            HookKind::Release => "the lease ends anyway",
            HookKind::Archive => "deleting the workspace anyway",
        }
    }
}

impl Hooks {
    /// The non-blank command configured for `kind`, if any.
    pub fn command(&self, kind: HookKind) -> Option<&str> {
        let cmd = match kind {
            HookKind::Setup => self.setup.as_deref(),
            HookKind::Release => self.release.as_deref(),
            HookKind::Archive => self.archive.as_deref(),
        }?;
        Some(cmd.trim()).filter(|c| !c.is_empty())
    }
}

/// Inputs needed to run a hook: where the workspace is, where the repo is, and
/// the optional `--from` source. Used to populate child-process env vars.
pub struct HookContext {
    pub workspace_path: PathBuf,
    pub workspace_name: String,
    pub repo_root: PathBuf,
    pub vcs_type: VcsType,
    pub from_workspace: Option<String>,
}

// Parsing helpers retained for focused compatibility tests.
#[cfg(test)]
fn parse_dwm_toml(s: &str) -> Result<Hooks> {
    Ok(crate::config::parse_toml(s)?.scripts)
}

#[cfg(test)]
fn parse_conductor_json(s: &str) -> Result<Hooks> {
    crate::config::parse_conductor_json(s)
}

#[cfg(test)]
pub fn load(repo_root: &Path) -> Result<Hooks> {
    Ok(crate::config::load(repo_root)?.scripts)
}

// ── Runner ──────────────────────────────────────────────────────────────────

/// `sh -c <cmd>` in the workspace, with the hook environment and no stdin.
fn hook_command(cmd: &str, ctx: &HookContext) -> Command {
    let mut builder = Command::new("sh");
    builder
        .arg("-c")
        .arg(cmd)
        .current_dir(&ctx.workspace_path)
        .env("DWM_WORKSPACE_PATH", &ctx.workspace_path)
        .env("DWM_WORKSPACE_NAME", &ctx.workspace_name)
        .env("DWM_REPO_ROOT", &ctx.repo_root)
        .env("DWM_VCS", ctx.vcs_type.to_string())
        .env("CONDUCTOR_ROOT_PATH", &ctx.repo_root)
        .env("CONDUCTOR_WORKSPACE_PATH", &ctx.workspace_path)
        .env("CONDUCTOR_WORKSPACE_NAME", &ctx.workspace_name)
        .stdin(Stdio::null());

    // Set DWM_FROM_WORKSPACE explicitly — never inherit from the parent. The
    // var must be present iff --from was passed, regardless of what the
    // calling process happens to have in its own env.
    match ctx.from_workspace.as_deref() {
        Some(f) => {
            builder.env("DWM_FROM_WORKSPACE", f);
        }
        None => {
            builder.env_remove("DWM_FROM_WORKSPACE");
        }
    }
    builder
}

/// Run the `kind` hook (if configured) in the foreground.
///
/// The script is invoked as `sh -c "<command>"` with cwd set to the workspace
/// path. Stdout and stderr from the child are streamed to the parent's
/// **stderr** (never stdout, which is reserved for the shell wrapper's `cd`
/// target).
///
/// A non-zero exit status is logged as a warning but does NOT propagate as an
/// error: the operation the hook belongs to goes ahead. Returns an error only
/// if the script could not be spawned at all (e.g. `sh` is unavailable).
pub fn run(kind: HookKind, hooks: &Hooks, ctx: &HookContext) -> Result<()> {
    let Some(cmd) = hooks.command(kind) else {
        return Ok(());
    };
    let label = kind.label();
    eprintln!("running {label} script: {cmd}");

    let mut child = hook_command(cmd, ctx)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning {label} script: sh -c {cmd:?}"))?;

    // Forward both child stdout and child stderr to parent stderr, so the
    // shell wrapper's stdout (the cd target) stays clean.
    let forward = |s: Option<Box<dyn std::io::Read + Send>>| {
        s.map(|s| {
            thread::spawn(move || {
                for line in BufReader::new(s).lines().map_while(Result::ok) {
                    eprintln!("{line}");
                }
            })
        })
    };
    let stdout_thread = forward(child.stdout.take().map(|s| Box::new(s) as _));
    let stderr_thread = forward(child.stderr.take().map(|s| Box::new(s) as _));

    let status = child
        .wait()
        .with_context(|| format!("waiting for {label} script"))?;
    for t in [stdout_thread, stderr_thread].into_iter().flatten() {
        let _ = t.join();
    }

    if !status.success() {
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        eprintln!(
            "warning: {label} script failed with exit code {code}; {}",
            kind.failure_consequence()
        );
    }

    Ok(())
}

/// Start the `kind` hook (if configured) in the background and return at once.
/// Returns whether a script was started.
///
/// The child runs in its own session, so closing the terminal or pane that
/// dwm ran in doesn't kill it. Its output is appended to `log`, after a header
/// naming the script.
///
/// `stdin` becomes the child's stdin. Callers pass a file they hold an
/// exclusive `flock` on: the lock belongs to the open file, which the child
/// (and everything it starts) inherits, so it stays held exactly as long as
/// the script runs and is released even if the script is killed.
pub fn spawn_detached(
    kind: HookKind,
    hooks: &Hooks,
    ctx: &HookContext,
    log: &std::path::Path,
    stdin: File,
) -> Result<bool> {
    let Some(cmd) = hooks.command(kind) else {
        return Ok(false);
    };
    let label = kind.label();
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let mut out = File::options()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("opening {}", log.display()))?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    writeln!(
        out,
        "--- {label} script for '{}' at {now} (unix time): {cmd}",
        ctx.workspace_name
    )?;
    let err = out.try_clone()?;

    let mut builder = hook_command(cmd, ctx);
    builder.stdin(stdin).stdout(out).stderr(err);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no memory.
        unsafe {
            builder.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = builder
        .spawn()
        .with_context(|| format!("spawning {label} script: sh -c {cmd:?}"))?;
    // Reap the child if dwm is still running when it finishes (the TUI can
    // be); otherwise it is reparented and reaped by init.
    thread::spawn(move || child.wait());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── TOML parsing ─────────────────────────────────────────────────────

    #[test]
    fn toml_parses_full_file() {
        let s = r#"
            [scripts]
            setup = "npm install"
            run = "npm run dev"
            archive = "rm -rf node_modules"
        "#;
        let h = parse_dwm_toml(s).unwrap();
        assert_eq!(h.setup.as_deref(), Some("npm install"));
        assert_eq!(h.run.as_deref(), Some("npm run dev"));
        assert_eq!(h.archive.as_deref(), Some("rm -rf node_modules"));
    }

    #[test]
    fn toml_parses_setup_only() {
        let s = r#"
            [scripts]
            setup = "echo hi"
        "#;
        let h = parse_dwm_toml(s).unwrap();
        assert_eq!(h.setup.as_deref(), Some("echo hi"));
        assert!(h.run.is_none());
        assert!(h.archive.is_none());
    }

    #[test]
    fn toml_missing_scripts_table_returns_empty_hooks() {
        let h = parse_dwm_toml("").unwrap();
        assert_eq!(h, Hooks::default());
    }

    #[test]
    fn toml_unrelated_top_level_keys_are_rejected() {
        let s = r#"
            other = "thing"
        "#;
        assert!(parse_dwm_toml(s).is_err());
    }

    /// `.dwm.toml` is dwm's own format, so a misspelt script key (e.g.
    /// `setpu`) is an error rather than a silently skipped hook. Conductor
    /// compatibility is handled by `conductor.json`, which stays lenient.
    #[test]
    fn toml_unknown_keys_in_scripts_are_rejected() {
        let s = r#"
            [scripts]
            setup = "x"
            mystery = "ignored"
        "#;
        let err = parse_dwm_toml(s).unwrap_err();
        assert!(format!("{err:#}").contains("mystery"));
    }

    #[test]
    fn conductor_unknown_script_keys_are_ignored() {
        let s = r#"{ "scripts": { "setup": "x", "someConductorHook": "y" } }"#;
        let h = parse_conductor_json(s).unwrap();
        assert_eq!(h.setup.as_deref(), Some("x"));
    }

    #[test]
    fn toml_malformed_errors() {
        let s = "this is not = valid toml [[[";
        assert!(parse_dwm_toml(s).is_err());
    }

    // ── JSON parsing (Conductor compat) ──────────────────────────────────

    #[test]
    fn conductor_parses_full_file() {
        let s = r#"{
            "scripts": {
                "setup": "npm install",
                "run": "npm run dev",
                "archive": "tar czf"
            },
            "runScriptMode": "concurrent",
            "enterpriseDataPrivacy": true
        }"#;
        let h = parse_conductor_json(s).unwrap();
        assert_eq!(h.setup.as_deref(), Some("npm install"));
        assert_eq!(h.run.as_deref(), Some("npm run dev"));
        assert_eq!(h.archive.as_deref(), Some("tar czf"));
    }

    #[test]
    fn conductor_parses_setup_only() {
        let s = r#"{ "scripts": { "setup": "yarn" } }"#;
        let h = parse_conductor_json(s).unwrap();
        assert_eq!(h.setup.as_deref(), Some("yarn"));
        assert!(h.run.is_none());
        assert!(h.archive.is_none());
    }

    #[test]
    fn conductor_unknown_top_level_keys_are_ignored() {
        let s = r#"{
            "scripts": { "setup": "x" },
            "someFutureField": { "nested": [1, 2, 3] },
            "anotherUnknown": "ok"
        }"#;
        let h = parse_conductor_json(s).unwrap();
        assert_eq!(h.setup.as_deref(), Some("x"));
    }

    #[test]
    fn conductor_no_scripts_returns_empty_hooks() {
        let s = r#"{ "runScriptMode": "concurrent" }"#;
        let h = parse_conductor_json(s).unwrap();
        assert_eq!(h, Hooks::default());
    }

    #[test]
    fn conductor_malformed_errors() {
        let s = "{ this is not valid json";
        assert!(parse_conductor_json(s).is_err());
    }

    // ── Loader / precedence ──────────────────────────────────────────────

    #[test]
    fn load_returns_empty_when_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let h = load(dir.path()).unwrap();
        assert_eq!(h, Hooks::default());
    }

    #[test]
    fn load_reads_dwm_toml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".dwm.toml"),
            r#"[scripts]
setup = "echo dwm"
"#,
        )
        .unwrap();
        let h = load(dir.path()).unwrap();
        assert_eq!(h.setup.as_deref(), Some("echo dwm"));
    }

    #[test]
    fn load_reads_conductor_json_fallback() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("conductor.json"),
            r#"{"scripts": {"setup": "echo conductor"}}"#,
        )
        .unwrap();
        let h = load(dir.path()).unwrap();
        assert_eq!(h.setup.as_deref(), Some("echo conductor"));
    }

    #[test]
    fn load_dwm_toml_wins_over_conductor_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".dwm.toml"),
            r#"[scripts]
setup = "from-dwm-toml"
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("conductor.json"),
            r#"{"scripts": {"setup": "from-conductor"}}"#,
        )
        .unwrap();
        let h = load(dir.path()).unwrap();
        assert_eq!(h.setup.as_deref(), Some("from-dwm-toml"));
    }

    #[test]
    fn load_propagates_malformed_dwm_toml() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".dwm.toml"), "broken [[ toml").unwrap();
        assert!(load(dir.path()).is_err());
    }

    #[test]
    fn load_propagates_malformed_conductor_json() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("conductor.json"), "{ broken json").unwrap();
        assert!(load(dir.path()).is_err());
    }

    // ── Runner integration ───────────────────────────────────────────────

    #[test]
    fn run_setup_no_setup_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = HookContext {
            workspace_path: dir.path().to_path_buf(),
            workspace_name: "ws".into(),
            repo_root: dir.path().to_path_buf(),
            vcs_type: VcsType::Jj,
            from_workspace: None,
        };
        run(HookKind::Setup, &Hooks::default(), &ctx).unwrap();
    }

    #[test]
    fn run_setup_executes_script_with_env() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&repo).unwrap();
        let hooks = Hooks {
            setup: Some(
                "echo \"$DWM_WORKSPACE_NAME|$DWM_VCS|$DWM_WORKSPACE_PATH|$DWM_REPO_ROOT\" > marker"
                    .to_string(),
            ),
            ..Hooks::default()
        };
        let ctx = HookContext {
            workspace_path: workspace.clone(),
            workspace_name: "feature-x".into(),
            repo_root: repo.clone(),
            vcs_type: VcsType::Git,
            from_workspace: None,
        };
        run(HookKind::Setup, &hooks, &ctx).unwrap();
        let marker = std::fs::read_to_string(workspace.join("marker")).unwrap();
        let marker = marker.trim();
        assert_eq!(
            marker,
            format!("feature-x|git|{}|{}", workspace.display(), repo.display())
        );
    }

    #[test]
    fn run_setup_conductor_root_path_points_at_repo_root_not_workspace() {
        // Regression: CONDUCTOR_ROOT_PATH was previously aliased to the
        // workspace path, but Conductor itself defines it as the original
        // repo root (e.g. so `cp $CONDUCTOR_ROOT_PATH/.env .env` works from
        // inside a new workspace). Setup scripts written for Conductor would
        // see both paths equal and silently misbehave.
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let repo = dir.path().join("repo");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&repo).unwrap();
        let hooks = Hooks {
            setup: Some(
                "echo \"$CONDUCTOR_ROOT_PATH|$CONDUCTOR_WORKSPACE_PATH|$CONDUCTOR_WORKSPACE_NAME\" \
                 > marker"
                    .to_string(),
            ),
            ..Hooks::default()
        };
        let ctx = HookContext {
            workspace_path: workspace.clone(),
            workspace_name: "feature-x".into(),
            repo_root: repo.clone(),
            vcs_type: VcsType::Git,
            from_workspace: None,
        };
        run(HookKind::Setup, &hooks, &ctx).unwrap();
        let marker = std::fs::read_to_string(workspace.join("marker")).unwrap();
        let marker = marker.trim();
        assert_eq!(
            marker,
            format!("{}|{}|feature-x", repo.display(), workspace.display())
        );
    }

    #[test]
    fn run_setup_runs_in_workspace_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = Hooks {
            setup: Some("pwd > where".to_string()),
            ..Hooks::default()
        };
        let ctx = HookContext {
            workspace_path: dir.path().to_path_buf(),
            workspace_name: "ws".into(),
            repo_root: dir.path().to_path_buf(),
            vcs_type: VcsType::Jj,
            from_workspace: None,
        };
        run(HookKind::Setup, &hooks, &ctx).unwrap();
        let where_ = std::fs::read_to_string(dir.path().join("where")).unwrap();
        let where_ = where_.trim();
        // canonicalize both because macOS /tmp -> /private/tmp
        let observed = std::fs::canonicalize(where_).unwrap();
        let expected = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(observed, expected);
    }

    #[test]
    fn run_setup_sets_from_workspace_env_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = Hooks {
            setup: Some("echo \"${DWM_FROM_WORKSPACE:-<unset>}\" > from".to_string()),
            ..Hooks::default()
        };
        let ctx = HookContext {
            workspace_path: dir.path().to_path_buf(),
            workspace_name: "ws".into(),
            repo_root: dir.path().to_path_buf(),
            vcs_type: VcsType::Jj,
            from_workspace: Some("source-ws".to_string()),
        };
        run(HookKind::Setup, &hooks, &ctx).unwrap();
        let v = std::fs::read_to_string(dir.path().join("from")).unwrap();
        assert_eq!(v.trim(), "source-ws");
    }

    #[test]
    fn run_setup_does_not_inherit_dwm_from_workspace() {
        // Regression: previously the runner only conditionally set
        // DWM_FROM_WORKSPACE, so when from_workspace was None the child would
        // silently inherit any value the parent process had.
        let dir = tempfile::tempdir().unwrap();
        let hooks = Hooks {
            setup: Some("echo \"${DWM_FROM_WORKSPACE:-<unset>}\" > from".to_string()),
            ..Hooks::default()
        };
        let ctx = HookContext {
            workspace_path: dir.path().to_path_buf(),
            workspace_name: "ws".into(),
            repo_root: dir.path().to_path_buf(),
            vcs_type: VcsType::Jj,
            from_workspace: None,
        };
        // SAFETY: nextest runs each test in its own process by default, so
        // setting a process-global env var here is safe and doesn't race with
        // other tests.
        unsafe { std::env::set_var("DWM_FROM_WORKSPACE", "leaked-value") };
        run(HookKind::Setup, &hooks, &ctx).unwrap();
        let v = std::fs::read_to_string(dir.path().join("from")).unwrap();
        assert_eq!(v.trim(), "<unset>");
    }

    #[test]
    fn run_setup_nonzero_exit_does_not_error() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = Hooks {
            setup: Some("exit 7".to_string()),
            ..Hooks::default()
        };
        let ctx = HookContext {
            workspace_path: dir.path().to_path_buf(),
            workspace_name: "ws".into(),
            repo_root: dir.path().to_path_buf(),
            vcs_type: VcsType::Jj,
            from_workspace: None,
        };
        // Should NOT propagate the failure.
        run(HookKind::Setup, &hooks, &ctx).unwrap();
    }

    #[test]
    fn run_setup_empty_command_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = Hooks {
            setup: Some("   ".to_string()),
            ..Hooks::default()
        };
        let ctx = HookContext {
            workspace_path: dir.path().to_path_buf(),
            workspace_name: "ws".into(),
            repo_root: dir.path().to_path_buf(),
            vcs_type: VcsType::Jj,
            from_workspace: None,
        };
        run(HookKind::Setup, &hooks, &ctx).unwrap();
    }

    fn ctx_in(dir: &Path) -> HookContext {
        HookContext {
            workspace_path: dir.to_path_buf(),
            workspace_name: "ws".into(),
            repo_root: dir.to_path_buf(),
            vcs_type: VcsType::Jj,
            from_workspace: None,
        }
    }

    #[test]
    fn toml_parses_release() {
        let h = parse_dwm_toml("[scripts]\nrelease = 'cargo clean'").unwrap();
        assert_eq!(h.command(HookKind::Release), Some("cargo clean"));
        assert_eq!(h.command(HookKind::Setup), None);
    }

    /// Conductor has no release hook, so a `release` key in conductor.json is
    /// one of the Conductor-side keys dwm ignores.
    #[test]
    fn conductor_release_key_is_ignored() {
        let h = parse_conductor_json(r#"{"scripts":{"release":"x","archive":"y"}}"#).unwrap();
        assert_eq!(h.command(HookKind::Release), None);
        assert_eq!(h.command(HookKind::Archive), Some("y"));
    }

    #[test]
    fn run_picks_the_script_for_its_kind() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = Hooks {
            setup: Some("touch setup".into()),
            release: Some("touch release".into()),
            archive: Some("touch archive; exit 3".into()),
            run: Some("touch run".into()),
        };
        run(HookKind::Release, &hooks, &ctx_in(dir.path())).unwrap();
        run(HookKind::Archive, &hooks, &ctx_in(dir.path())).unwrap();
        let mut made: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        made.sort();
        assert_eq!(made, ["archive", "release"]);
    }

    #[test]
    fn spawn_detached_logs_output_and_holds_the_lock_while_running() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = Hooks {
            release: Some(
                "echo out; echo err >&2; while [ ! -e go ]; do sleep 0.05; done; echo \"$DWM_WORKSPACE_NAME\""
                    .into(),
            ),
            ..Hooks::default()
        };
        let lock_path = dir.path().join("lock");
        let lock = File::create(&lock_path).unwrap();
        lock.lock().unwrap();
        let log = dir.path().join("logs/ws.log");
        assert!(
            spawn_detached(HookKind::Release, &hooks, &ctx_in(dir.path()), &log, lock).unwrap()
        );
        // Our copy of the file is gone, but the script still holds the lock.
        let probe = File::open(&lock_path).unwrap();
        assert!(
            probe.try_lock().is_err(),
            "lock is held while the script runs"
        );

        std::fs::write(dir.path().join("go"), "").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while probe.try_lock().is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "script never finished"
            );
            thread::sleep(std::time::Duration::from_millis(20));
        }
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.starts_with("--- release script for 'ws'"), "{text}");
        for line in ["out", "err", "ws"] {
            assert!(text.lines().any(|l| l == line), "{line} missing: {text}");
        }
    }

    #[test]
    fn spawn_detached_without_a_script_starts_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let lock = File::create(dir.path().join("lock")).unwrap();
        assert!(
            !spawn_detached(
                HookKind::Release,
                &Hooks::default(),
                &ctx_in(dir.path()),
                &log,
                lock
            )
            .unwrap()
        );
        assert!(!log.exists());
    }
}
