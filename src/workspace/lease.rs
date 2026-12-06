use anyhow::{Context, Result};
use owo_colors::OwoColorize;
use std::fs;
use std::path::{Path, PathBuf};

use crate::names::WorkspaceName;
use crate::rex::{self};
use crate::workspace::layout::{
    self, dwm_dir, workspace_entry_name, workspace_path, worktrees_dir,
};
use crate::workspace::types::{Placement, WorkspaceDeps, resolve_repo_root};
use crate::{hooks, pool, vcs};

/// Lease a workspace from `pool_name` and print its path to stdout.
pub fn lease_workspace(pool_name: &str, at: Option<&str>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let backend = vcs::detect(&cwd)?;
    let deps = WorkspaceDeps {
        backend,
        cwd,
        rex: crate::rex::connect(),
    };
    let path = lease_workspace_inner(&deps, pool_name, at)?;
    println!("{}", path.display());
    Ok(())
}

/// Testable core of [`lease_workspace`]. Reuses the lowest-numbered member of
/// the pool that is not leased, not open in a Rex pane, and has nothing to
/// lose, moving it to a fresh change on `at` (trunk by default). When none
/// qualifies, creates the next member. Returns the leased workspace's path.
pub(crate) fn lease_workspace_inner(
    deps: &WorkspaceDeps,
    pool_name: &str,
    at: Option<&str>,
) -> Result<PathBuf> {
    let pool_name = WorkspaceName::parse(pool_name)?;
    let root = resolve_repo_root(deps)?;
    let dwm = dwm_dir(&root);
    let worktrees = worktrees_dir(&root);
    fs::create_dir_all(&worktrees)?;
    let _lock = pool::lock(&dwm)?;

    let rex = deps.rex.as_deref();
    let panes = rex.and_then(|r| r.panes().ok());
    let holder = rex.and_then(|r| r.current_block());
    let revision = match at {
        Some(rev) => rev.to_string(),
        None => deps.backend.trunk_revision(&root),
    };

    let mut names = Vec::new();
    for entry in fs::read_dir(&worktrees)? {
        let entry = entry?;
        if entry.path().is_dir()
            && let Some(name) = workspace_entry_name(&entry)
        {
            names.push(name);
        }
    }
    let members = pool::members(&pool_name, names);

    for (_, name) in &members {
        let ws_path = workspace_path(&worktrees, name);
        let state = pool::read_lease(&dwm, name).map(|l| pool::lease_state(&l, panes.as_deref()));
        let busy = if state == Some(pool::LeaseState::Held) {
            Some("leased".to_string())
        } else if pool::release_running(&dwm, name) {
            Some("release script still running".to_string())
        } else if let Some(p) = panes.as_deref()
            && let Some(pane) = rex::panes_inside(p, &ws_path, None).first()
        {
            Some(format!("open in Rex {}", pane.describe()))
        } else {
            match deps.backend.prune_verdict(&root, &ws_path, name.as_str()) {
                vcs::PruneVerdict::Prunable => None,
                vcs::PruneVerdict::Keep(reason) => Some(reason),
            }
        };
        if let Some(reason) = busy {
            eprintln!("{} {}: {}", "skip ".dimmed(), name, reason.dimmed());
            if state == Some(pool::LeaseState::Ended) {
                end_lapsed_lease(
                    &_lock,
                    &dwm,
                    &root,
                    name,
                    deps.backend.vcs_type(),
                    panes.as_deref(),
                );
            }
            continue;
        }
        // A lapsed lease on the member we reuse is simply replaced: running
        // its release script now would only race the reset and the next
        // agent, who wants the workspace as it is.
        deps.backend
            .reset_workspace(&root, &ws_path, name.as_str(), &revision)
            .with_context(|| format!("resetting '{name}' to {revision}"))?;
        pool::write_lease(&dwm, &pool::Lease::new(name, holder))?;
        eprintln!("{} leased '{}' at {}", "✓".green(), name.bold(), revision);
        return Ok(ws_path);
    }

    let name = pool::next_member_name(&pool_name, &members)?;
    let created = super::new::create_workspace(
        deps,
        Some(name),
        Some(&revision),
        None,
        Placement::Here,
        &[],
    )?;
    pool::write_lease(&dwm, &pool::Lease::new(&created.name, holder))?;
    eprintln!(
        "{} leased new workspace '{}'",
        "✓".green(),
        created.name.bold()
    );
    Ok(workspace_path(&worktrees, &created.name))
}

/// End the lease on a pool workspace, named or inferred from the current
/// directory, so the next `dwm lease` can reuse it.
pub fn release_workspace(name: Option<String>) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let backend = vcs::detect(&cwd)?;
    let deps = WorkspaceDeps {
        backend,
        cwd,
        rex: None,
    };
    release_workspace_inner(&deps, name)
}

pub(crate) fn release_workspace_inner(deps: &WorkspaceDeps, name: Option<String>) -> Result<()> {
    let (root, name) = match name {
        Some(n) => (resolve_repo_root(deps)?, WorkspaceName::try_from(n)?),
        None => {
            let (root, ws, _) = layout::find_dwm_workspace(&deps.cwd)
                .context("not inside a dwm workspace; provide a workspace name")?;
            (root, ws)
        }
    };
    // The name becomes a file path under leases/.
    let dwm = dwm_dir(&root);
    // Run the release script while the lease still holds, so nobody leases
    // the workspace halfway through it, and without the pool lock, so other
    // leasers don't wait for it.
    if pool::read_lease(&dwm, &name).is_some() {
        let ws_path = workspace_path(&worktrees_dir(&root), &name);
        if ws_path.is_dir() {
            let ctx = hook_context(&root, &name, ws_path, deps.backend.vcs_type());
            if let Err(e) = hooks::run(hooks::HookKind::Release, &release_hooks(&root), &ctx) {
                eprintln!("{} {e:#}; the lease ends anyway", "warning:".yellow());
            }
        }
    }
    let _lock = pool::lock(&dwm)?;
    if pool::remove_lease(&dwm, &name)? {
        eprintln!("{} released '{}'", "✓".green(), name.bold());
    } else {
        eprintln!("'{}' was not leased", name);
    }
    Ok(())
}

fn hook_context(
    root: &Path,
    name: &WorkspaceName,
    ws_path: PathBuf,
    vcs_type: vcs::VcsType,
) -> hooks::HookContext {
    hooks::HookContext {
        workspace_path: ws_path,
        workspace_name: name.to_string(),
        repo_root: root.to_path_buf(),
        vcs_type,
        from_workspace: None,
    }
}

/// The repo's scripts, or none (with a warning) if its config is broken: a
/// typo in `.dwm.toml` must not keep a lease from ending.
fn release_hooks(root: &Path) -> hooks::Hooks {
    crate::config::load(root)
        .map(|c| c.scripts)
        .unwrap_or_else(|e| {
            eprintln!(
                "{} {e:#}; not running the release script",
                "warning:".yellow()
            );
            hooks::Hooks::default()
        })
}

/// If the lease on `name` ended because its Rex pane closed, end it for good:
/// start its release script in the background and remove the lease. Removing
/// the lease under the pool lock is the record that this happened, so the
/// script runs at most once per lease however many commands notice.
///
/// Silent, because it runs inside the `dwm list` picker too; problems are
/// written to the release log. The script's output goes to that log as well.
pub(crate) fn end_lapsed_lease(
    _lock: &pool::PoolLock,
    dwm: &Path,
    root: &Path,
    name: &WorkspaceName,
    vcs_type: vcs::VcsType,
    panes: Option<&[rex::Pane]>,
) {
    let Some(lease) = pool::read_lease(dwm, name) else {
        return;
    };
    if pool::lease_state(&lease, panes) != pool::LeaseState::Ended {
        return;
    }
    let log = pool::release_log_path(dwm, name);
    let note = |msg: String| {
        let _ = fs::create_dir_all(log.parent().unwrap_or(dwm));
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .and_then(|mut f| std::io::Write::write_all(&mut f, format!("{msg}\n").as_bytes()));
    };
    let ws_path = workspace_path(&worktrees_dir(root), name);
    if ws_path.is_dir() {
        let started = crate::config::load(root)
            .map(|c| c.scripts)
            .and_then(|scripts| {
                if scripts.command(hooks::HookKind::Release).is_none() {
                    return Ok(false);
                }
                let marker = pool::lock_releasing(dwm, name)?;
                let ctx = hook_context(root, name, ws_path, vcs_type);
                hooks::spawn_detached(hooks::HookKind::Release, &scripts, &ctx, &log, marker)
            });
        if let Err(e) = started {
            note(format!(
                "--- lease on '{name}' ended, but its release script could not start: {e:#}"
            ));
        }
    }
    if let Err(e) = pool::remove_lease(dwm, name) {
        note(format!(
            "--- could not remove the ended lease on '{name}': {e:#}"
        ));
    }
}

/// [`end_lapsed_lease`] for commands that don't hold the pool lock. Skips the
/// work if another dwm holds it; a later command will notice instead.
pub(crate) fn notice_lapsed_lease(
    dwm: &Path,
    root: &Path,
    name: &WorkspaceName,
    vcs_type: vcs::VcsType,
    panes: Option<&[rex::Pane]>,
) {
    if let Ok(Some(lock)) = pool::try_lock(dwm) {
        end_lapsed_lease(&lock, dwm, root, name, vcs_type, panes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rex::tests::{FakeRex, pane};
    use crate::workspace::layout::{dwm_dir, worktrees_dir};
    use crate::workspace::list::list_workspace_entries_inner;
    use crate::workspace::test_utils::{
        MockCall, git_available, make_repo_with_vcs, pool_fixture, run_ok, wait_for_release,
        with_data_dir, write_scripts, ws, ws_name,
    };

    fn lease(tmp: &Path, deps: &WorkspaceDeps, at: Option<&str>) -> PathBuf {
        with_data_dir(tmp, || lease_workspace_inner(deps, "agents", at).unwrap())
    }

    #[test]
    fn e2e_git_lease_reuses_and_resets_members() {
        assert!(git_available(), "git must be installed to run this test");
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote.git");
        run_ok(
            tmp.path(),
            "git",
            &["init", "-q", "--bare", remote.to_str().unwrap()],
        );
        let repo_path = tmp.path().join("repo");
        fs::create_dir_all(&repo_path).unwrap();
        run_ok(&repo_path, "git", &["init", "-q", "-b", "main"]);
        let repo = repo_path.canonicalize().unwrap();
        run_ok(
            &repo,
            "git",
            &["commit", "-q", "--allow-empty", "-m", "base"],
        );
        run_ok(
            &repo,
            "git",
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run_ok(&repo, "git", &["push", "-q", "-u", "origin", "main"]);
        let deps = WorkspaceDeps {
            backend: Box::new(crate::git::GitBackend::default()),
            cwd: repo.clone(),
            rex: None,
        };
        let lease = || {
            with_data_dir(tmp.path(), || {
                lease_workspace_inner(&deps, "agents", None).unwrap()
            })
        };

        let first = lease();
        assert_eq!(first, worktrees_dir(&repo).join("agents-1"));
        // Work that reached the remote is safe to discard on reuse, even on a
        // branch of the agent's own.
        run_ok(&first, "git", &["checkout", "-q", "-b", "fix-123"]);
        run_ok(
            &first,
            "git",
            &["commit", "-q", "--allow-empty", "-m", "pushed work"],
        );
        run_ok(&first, "git", &["push", "-q", "-u", "origin", "fix-123"]);
        let fix_before = run_ok(&repo, "git", &["rev-parse", "fix-123"]);
        run_ok(
            &repo,
            "git",
            &["commit", "-q", "--allow-empty", "-m", "trunk moves"],
        );
        release_workspace_inner(&deps, Some("agents-1".into())).unwrap();

        assert_eq!(lease(), first, "the released member is reused");
        let head = run_ok(&first, "git", &["log", "-1", "--format=%s"]);
        assert_eq!(head.trim(), "trunk moves", "reset to the current trunk");
        let branch = run_ok(&first, "git", &["branch", "--show-current"]);
        assert_eq!(branch.trim(), "agents-1", "back on its own branch");
        // Regression: the reset used to move whatever branch was checked out.
        let fix_after = run_ok(&repo, "git", &["rev-parse", "fix-123"]);
        assert_eq!(fix_before, fix_after, "the agent's branch is untouched");

        // An uncommitted change makes a released member unusable.
        fs::write(first.join("wip.txt"), "wip").unwrap();
        release_workspace_inner(&deps, Some("agents-1".into())).unwrap();
        assert_eq!(lease(), worktrees_dir(&repo).join("agents-2"));
        assert!(
            first.join("wip.txt").exists(),
            "the dirty member was left alone"
        );
    }

    #[test]
    fn lease_creates_the_first_member_from_trunk() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeRex::new(vec![], true).in_block("block:me");
        let (main_repo, deps, calls) = pool_fixture(tmp.path(), Some(&fake), &[]);

        let path = lease(tmp.path(), &deps, None);
        assert_eq!(path, ws(&main_repo, "agents-1"));
        match &calls.lock().unwrap()[..] {
            [MockCall::Add { name, at, .. }] => {
                assert_eq!(name, "agents-1");
                assert_eq!(at.as_deref(), Some("trunk()"));
            }
            other => panic!("expected one Add, got {other:?}"),
        }
        let lease = pool::read_lease(&dwm_dir(&main_repo), &ws_name("agents-1")).unwrap();
        assert_eq!(lease.rex_block.as_deref(), Some("block:me"));
    }

    #[test]
    fn lease_reuses_a_free_member_and_resets_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (main_repo, deps, calls) = pool_fixture(
            tmp.path(),
            None,
            &[
                ("agents-1", vcs::PruneVerdict::Prunable),
                ("agents-2", vcs::PruneVerdict::Prunable),
            ],
        );

        let path = lease(tmp.path(), &deps, Some("main"));
        assert_eq!(path, ws(&main_repo, "agents-1"));
        match &calls.lock().unwrap()[..] {
            [MockCall::Reset { name, revision }] => {
                assert_eq!((name.as_str(), revision.as_str()), ("agents-1", "main"))
            }
            other => panic!("expected one Reset, got {other:?}"),
        }
        assert!(pool::read_lease(&dwm_dir(&main_repo), &ws_name("agents-1")).is_some());

        // The next lease skips the member now on loan.
        let path = lease(tmp.path(), &deps, None);
        assert_eq!(path, ws(&main_repo, "agents-2"));
    }

    #[test]
    fn lease_skips_busy_members_and_creates_the_next() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = make_repo_with_vcs(tmp.path());
        let open = ws(&main_repo, "agents-2");
        fs::create_dir_all(&open).unwrap();
        let fake =
            FakeRex::new(vec![pane("block:other", "x", &open, &[])], true).in_block("block:me");
        let (main_repo, deps, calls) = pool_fixture(
            tmp.path(),
            Some(&fake),
            &[
                ("agents-1", vcs::PruneVerdict::Prunable), // leased below
                ("agents-2", vcs::PruneVerdict::Prunable), // open in Rex
                (
                    "agents-3",
                    vcs::PruneVerdict::Keep("1 unpushed commit".into()),
                ),
                ("other-9", vcs::PruneVerdict::Prunable), // not in the pool
            ],
        );
        pool::write_lease(
            &dwm_dir(&main_repo),
            &pool::Lease::new(&ws_name("agents-1"), Some("block:other")),
        )
        .unwrap();

        let path = lease(tmp.path(), &deps, None);
        assert_eq!(path, ws(&main_repo, "agents-4"));
        assert!(
            matches!(&calls.lock().unwrap()[..], [MockCall::Add { name, .. }] if name == "agents-4"),
            "nothing reset"
        );
    }

    #[test]
    fn lease_reclaims_a_member_whose_rex_pane_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeRex::new(vec![], true).in_block("block:me");
        let (main_repo, deps, _) = pool_fixture(
            tmp.path(),
            Some(&fake),
            &[("agents-1", vcs::PruneVerdict::Prunable)],
        );
        let dwm = dwm_dir(&main_repo);
        pool::write_lease(
            &dwm,
            &pool::Lease::new(&ws_name("agents-1"), Some("block:gone")),
        )
        .unwrap();

        assert_eq!(lease(tmp.path(), &deps, None), ws(&main_repo, "agents-1"));
        let lease = pool::read_lease(&dwm, &ws_name("agents-1")).unwrap();
        assert_eq!(
            lease.rex_block.as_deref(),
            Some("block:me"),
            "re-leased to us"
        );
    }

    #[test]
    fn lease_rejects_bad_pool_names() {
        let tmp = tempfile::tempdir().unwrap();
        let (_, deps, _) = pool_fixture(tmp.path(), None, &[]);
        assert!(lease_workspace_inner(&deps, "a/b", None).is_err());
        assert!(lease_workspace_inner(&deps, "..", None).is_err());
    }

    #[test]
    fn release_ends_a_lease_by_name_or_from_cwd() {
        let tmp = tempfile::tempdir().unwrap();
        let (main_repo, mut deps, _) = pool_fixture(
            tmp.path(),
            None,
            &[("agents-1", vcs::PruneVerdict::Prunable)],
        );
        let dwm = dwm_dir(&main_repo);
        pool::write_lease(&dwm, &pool::Lease::new(&ws_name("agents-1"), None)).unwrap();

        deps.cwd = ws(&main_repo, "agents-1");
        release_workspace_inner(&deps, None).unwrap();
        assert!(pool::read_lease(&dwm, &ws_name("agents-1")).is_none());
        // Releasing again is harmless.
        release_workspace_inner(&deps, Some("agents-1".into())).unwrap();
    }

    #[test]
    fn release_rejects_names_that_escape_the_leases_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let (main_repo, deps, _) = pool_fixture(tmp.path(), None, &[]);
        let victim = dwm_dir(&main_repo).join("victim.json");
        fs::create_dir_all(dwm_dir(&main_repo)).unwrap();
        fs::write(&victim, "{}").unwrap();
        for bad in ["../victim", "a/b", ".."] {
            assert!(
                release_workspace_inner(&deps, Some(bad.into())).is_err(),
                "{bad}"
            );
        }
        assert!(victim.exists());
    }

    // ── Release script ───────────────────────────────────────────────────

    /// One pool member, `agents-1`, leased by `block`, in a repo whose release
    /// script appends a line to `<repo>/released`.
    fn leased_member(
        tmp: &Path,
        fake: Option<&FakeRex>,
        block: Option<&str>,
        script: &str,
    ) -> (PathBuf, WorkspaceDeps) {
        let (main_repo, deps, _) =
            pool_fixture(tmp, fake, &[("agents-1", vcs::PruneVerdict::Prunable)]);
        write_scripts(&main_repo, &format!("release = {script:?}"));
        pool::write_lease(
            &dwm_dir(&main_repo),
            &pool::Lease::new(&ws_name("agents-1"), block),
        )
        .unwrap();
        (main_repo, deps)
    }

    fn released_lines(main_repo: &Path) -> Vec<String> {
        fs::read_to_string(main_repo.join("released"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    const RECORD: &str =
        r#"echo "$DWM_WORKSPACE_NAME $(basename "$PWD")" >> "$DWM_REPO_ROOT/released""#;

    #[test]
    fn release_runs_the_release_script_in_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let (main_repo, deps) = leased_member(tmp.path(), None, None, RECORD);
        release_workspace_inner(&deps, Some("agents-1".into())).unwrap();
        assert_eq!(released_lines(&main_repo), ["agents-1 agents-1"]);
        assert!(pool::read_lease(&dwm_dir(&main_repo), &ws_name("agents-1")).is_none());

        // Not leased any more, so a second release runs nothing.
        release_workspace_inner(&deps, Some("agents-1".into())).unwrap();
        assert_eq!(released_lines(&main_repo).len(), 1);
    }

    #[test]
    fn release_ends_the_lease_even_when_the_script_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let (main_repo, deps) = leased_member(tmp.path(), None, None, "exit 9");
        release_workspace_inner(&deps, Some("agents-1".into())).unwrap();
        assert!(pool::read_lease(&dwm_dir(&main_repo), &ws_name("agents-1")).is_none());
    }

    #[test]
    fn release_ends_the_lease_even_when_the_config_is_broken() {
        let tmp = tempfile::tempdir().unwrap();
        let (main_repo, deps) = leased_member(tmp.path(), None, None, RECORD);
        fs::write(main_repo.join(".dwm.toml"), "[scripts]\nreleese = 'x'").unwrap();
        release_workspace_inner(&deps, Some("agents-1".into())).unwrap();
        assert!(pool::read_lease(&dwm_dir(&main_repo), &ws_name("agents-1")).is_none());
    }

    #[test]
    fn closed_pane_runs_the_release_script_once_in_the_background() {
        let tmp = tempfile::tempdir().unwrap();
        // The pane that took the lease is gone.
        let fake = FakeRex::new(vec![], true);
        let (main_repo, deps) = leased_member(tmp.path(), Some(&fake), Some("block:gone"), RECORD);
        let dwm = dwm_dir(&main_repo);
        let name = ws_name("agents-1");

        let entries = list_workspace_entries_inner(&deps).unwrap();
        let entry = entries.iter().find(|e| e.name == "agents-1").unwrap();
        assert!(entry.lease.is_none(), "an ended lease isn't shown");
        assert!(
            pool::read_lease(&dwm, &name).is_none(),
            "lease is closed out"
        );
        wait_for_release(&dwm, &name);
        assert_eq!(released_lines(&main_repo), ["agents-1 agents-1"]);
        let log = fs::read_to_string(pool::release_log_path(&dwm, &name)).unwrap();
        assert!(log.contains("release script for 'agents-1'"), "{log}");

        // The next status doesn't run it again.
        list_workspace_entries_inner(&deps).unwrap();
        wait_for_release(&dwm, &name);
        assert_eq!(released_lines(&main_repo).len(), 1);
    }

    #[test]
    fn a_held_lease_runs_no_release_script_on_status() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = make_repo_with_vcs(tmp.path());
        let fake = FakeRex::new(vec![pane("block:a", "s", &main_repo, &[])], true);
        let (main_repo, deps) = leased_member(tmp.path(), Some(&fake), Some("block:a"), RECORD);
        list_workspace_entries_inner(&deps).unwrap();
        wait_for_release(&dwm_dir(&main_repo), &ws_name("agents-1"));
        assert!(released_lines(&main_repo).is_empty());
        assert!(pool::read_lease(&dwm_dir(&main_repo), &ws_name("agents-1")).is_some());
    }

    #[test]
    fn reusing_a_member_runs_no_release_script() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeRex::new(vec![], true).in_block("block:me");
        let (main_repo, deps) = leased_member(tmp.path(), Some(&fake), Some("block:gone"), RECORD);
        // Released normally first: the script runs once, at release.
        release_workspace_inner(&deps, Some("agents-1".into())).unwrap();
        assert_eq!(released_lines(&main_repo).len(), 1);

        assert_eq!(lease(tmp.path(), &deps, None), ws(&main_repo, "agents-1"));
        // And a lapsed lease on the member being reused is just replaced.
        pool::write_lease(
            &dwm_dir(&main_repo),
            &pool::Lease::new(&ws_name("agents-1"), Some("block:gone")),
        )
        .unwrap();
        assert_eq!(lease(tmp.path(), &deps, None), ws(&main_repo, "agents-1"));
        wait_for_release(&dwm_dir(&main_repo), &ws_name("agents-1"));
        assert_eq!(released_lines(&main_repo).len(), 1);
    }

    #[test]
    fn lease_skips_a_member_whose_release_script_is_running() {
        let tmp = tempfile::tempdir().unwrap();
        let (main_repo, deps, _) = pool_fixture(
            tmp.path(),
            None,
            &[("agents-1", vcs::PruneVerdict::Prunable)],
        );
        let _running = pool::lock_releasing(&dwm_dir(&main_repo), &ws_name("agents-1")).unwrap();
        assert_eq!(lease(tmp.path(), &deps, None), ws(&main_repo, "agents-2"));
    }

    #[test]
    fn lease_runs_the_release_script_of_a_lapsed_member_it_skips() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = FakeRex::new(vec![], true).in_block("block:me");
        let (main_repo, deps, _) = pool_fixture(
            tmp.path(),
            Some(&fake),
            &[(
                "agents-1",
                vcs::PruneVerdict::Keep("1 unpushed commit".into()),
            )],
        );
        write_scripts(&main_repo, &format!("release = {RECORD:?}"));
        let dwm = dwm_dir(&main_repo);
        pool::write_lease(
            &dwm,
            &pool::Lease::new(&ws_name("agents-1"), Some("block:gone")),
        )
        .unwrap();

        assert_eq!(lease(tmp.path(), &deps, None), ws(&main_repo, "agents-2"));
        wait_for_release(&dwm, &ws_name("agents-1"));
        assert_eq!(released_lines(&main_repo), ["agents-1 agents-1"]);
        assert!(pool::read_lease(&dwm, &ws_name("agents-1")).is_none());
    }
}
