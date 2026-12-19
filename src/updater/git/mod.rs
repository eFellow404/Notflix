//! Offline-safe Git repository inspection, fetching, and fast-forward updating.

mod repo;

use std::path::{Path, PathBuf};

use crate::updater::backup::run_pre_update_backup;
use crate::updater::{short_sha, UpdateResult, GIT_LOCAL_TIMEOUT_SEC, GIT_MERGE_MIN_TIMEOUT_SEC};
use crate::util::utc_now;

pub use repo::default_repo_dir;
use repo::{
    has_dirty_tracked_files, looks_like_network_error, resolve_remote_head_and_counts,
    resolve_repo_target, GitOutput, GitRepo,
};
pub(super) use repo::{resolve_repo_root, RepoTarget};

fn classify_fetch_failure(fetch: &GitOutput, now: String, target: &RepoTarget) -> UpdateResult {
    if looks_like_network_error(&fetch.stderr, fetch.timed_out) {
        return UpdateResult::from_target(
            "offline",
            "Could not reach update server; continuing offline.",
            now,
            target,
        );
    }
    let detail = if fetch.stderr.is_empty() {
        "git fetch returned an error"
    } else {
        fetch.stderr.as_str()
    };
    UpdateResult::from_target(
        "error",
        format!("Update check failed: {detail}"),
        now,
        target,
    )
}

fn check_for_updates_with_git(
    repo_dir: Option<&Path>,
    timeout_sec: f64,
    git_bin: Option<PathBuf>,
) -> UpdateResult {
    let now = utc_now();
    let root = resolve_repo_root(repo_dir);
    let target = match resolve_repo_target(&root, git_bin) {
        Ok(t) => t,
        Err(res) => return *res,
    };

    let repo = GitRepo::new(target.git_bin.as_os_str(), &root);

    let fetch = repo.run(
        &["fetch", "--quiet", &target.remote, &target.remote_branch],
        timeout_sec,
    );
    if fetch.code != 0 {
        return classify_fetch_failure(&fetch, now, &target);
    }

    let Some((remote_sha, ahead, behind)) = resolve_remote_head_and_counts(&repo, &target) else {
        return UpdateResult::from_target(
            "error",
            "Could not determine remote commit.",
            now,
            &target,
        );
    };

    if behind == 0 {
        let short = short_sha(target.local_sha.as_deref()).unwrap_or_else(|| "unknown".to_string());
        let mut res = UpdateResult::from_target(
            "up_to_date",
            format!("Notflix is up to date ({short})."),
            now,
            &target,
        )
        .with_remote_sha(Some(remote_sha));
        res.ahead_count = ahead;
        return res;
    }

    if ahead > 0 {
        let mut res = UpdateResult::from_target(
            "diverged",
            format!(
                "Local branch has {ahead} unpushed commit(s) and is {behind} behind {}/{}; skipping automatic merge.",
                target.remote, target.remote_branch
            ),
            now,
            &target,
        )
        .with_remote_sha(Some(remote_sha));
        res.behind_count = behind;
        res.ahead_count = ahead;
        return res;
    }

    let noun = if behind == 1 { "commit" } else { "commits" };
    let mut res = UpdateResult::from_target(
        "update_available",
        format!(
            "Update available: {behind} new {noun} on {}/{}.",
            target.remote, target.remote_branch
        ),
        now,
        &target,
    )
    .with_remote_sha(Some(remote_sha));
    res.behind_count = behind;
    res
}

/// Return local commit and branch info without making any network requests.
pub fn get_local_repo_info(repo_dir: Option<&Path>) -> UpdateResult {
    let root = resolve_repo_root(repo_dir);
    let target = match resolve_repo_target(&root, which::which("git").ok()) {
        Ok(t) => t,
        Err(res) => return *res,
    };

    let short = short_sha(target.local_sha.as_deref()).unwrap_or_else(|| "unknown".to_string());
    UpdateResult::from_target(
        "idle",
        format!("Running {} ({short})", target.branch),
        utc_now(),
        &target,
    )
}

/// Fetch remote branch metadata and report whether the local repository is behind.
///
/// Guaranteed never to panic even when offline, timed out, or misconfigured.
pub fn check_for_updates(repo_dir: Option<&Path>, timeout_sec: f64) -> UpdateResult {
    check_for_updates_with_git(repo_dir, timeout_sec, which::which("git").ok())
}

/// Safely back up user data and fast-forward the repository if behind remote.
///
/// Never overwrites uncommitted tracked edits, never touches untracked user files,
/// and never fails destructively if the remote is unreachable.
pub fn apply_update(
    repo_dir: Option<&Path>,
    db_path: Option<&Path>,
    timeout_sec: f64,
) -> UpdateResult {
    let now = utc_now();
    let root = resolve_repo_root(repo_dir);
    let git_bin = which::which("git").ok();
    let check = check_for_updates_with_git(Some(&root), timeout_sec, git_bin.clone());
    if check.status != "update_available" {
        return check;
    }

    let Some(git_bin) = git_bin else {
        return UpdateResult::base(
            "no_git",
            "Git is not installed; automatic updates unavailable.",
            now,
        );
    };

    let repo = GitRepo::new(git_bin.as_os_str(), &root);

    if has_dirty_tracked_files(&repo) {
        return UpdateResult::from_check(
            "dirty",
            "Local uncommitted changes detected; skipping automatic update to protect your edits.",
            now,
            &check,
        );
    }

    let backup_str = match run_pre_update_backup(db_path, "update", &check) {
        Ok(path) => path,
        Err(res) => return *res,
    };

    let target_ref = check.remote_sha.as_deref().unwrap_or("FETCH_HEAD");
    let merge = repo.run(
        &["merge", "--ff-only", target_ref],
        timeout_sec.max(GIT_MERGE_MIN_TIMEOUT_SEC),
    );
    if merge.code != 0 {
        let detail = if merge.stderr.is_empty() {
            "git merge failed"
        } else {
            merge.stderr.as_str()
        };
        let mut res = UpdateResult::from_check(
            "error",
            format!("Fast-forward update failed safely: {detail}"),
            now,
            &check,
        );
        res.backup_path = backup_str;
        return res;
    }

    let new_head = repo.run(&["rev-parse", "HEAD"], GIT_LOCAL_TIMEOUT_SEC);
    let final_sha = if new_head.code == 0 && !new_head.stdout.is_empty() {
        Some(new_head.stdout)
    } else {
        check.remote_sha.clone()
    };

    let from_short = check.local_short_sha.as_deref().unwrap_or("unknown");
    let to_short = short_sha(final_sha.as_deref()).unwrap_or_else(|| "unknown".to_string());
    let plural = if check.behind_count == 1 { "" } else { "s" };

    let mut res = UpdateResult::base(
        "updated",
        format!(
            "Updated Notflix from {from_short} to {to_short} ({} commit{plural}).",
            check.behind_count
        ),
        now,
    )
    .with_local_sha(final_sha)
    .with_remote_sha(check.remote_sha)
    .with_old_sha(check.local_sha)
    .with_branch_remote(check.branch, check.remote);
    res.updated = true;
    res.restart_required = true;
    res.backup_path = backup_str;
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_git_binary_reports_no_git() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let res = check_for_updates_with_git(Some(tmp.path()), 1.0, None);
        assert_eq!(res.status, "no_git");
        assert!(!res.updated);
    }
}
