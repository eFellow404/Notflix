//! Git repository command runner, remote discovery, and commit-count helpers.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::updater::{UpdateResult, GIT_LOCAL_TIMEOUT_SEC};
use crate::util::{canonicalize_clean, expand_tilde, run_command_with_timeout, utc_now};

const NETWORK_ERROR_MARKERS: &[&str] = &[
    "could not resolve",
    "unable to access",
    "failed to connect",
    "couldn't connect",
    "could not connect",
    "unable to connect",
    "connection timed out",
    "connection refused",
    "connection was reset",
    "recv failure",
    "network is unreachable",
    "temporary failure in name resolution",
    "name or service not known",
    "timed out",
    "could not read from remote repository",
    "the remote end hung up",
    "ssl",
    "tls",
    "repository not found",
];

pub(super) struct GitOutput {
    pub(super) code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) timed_out: bool,
}

pub(super) struct GitRepo<'a> {
    bin: &'a OsStr,
    root: &'a Path,
}

impl<'a> GitRepo<'a> {
    pub(super) fn new(bin: &'a OsStr, root: &'a Path) -> Self {
        Self { bin, root }
    }

    pub(super) fn run(&self, args: &[&str], timeout_sec: f64) -> GitOutput {
        let timeout_secs = if timeout_sec.is_finite() && timeout_sec > 0.0 {
            timeout_sec
        } else {
            0.1
        };

        let mut cmd = Command::new(self.bin);
        cmd.args(args)
            .current_dir(self.root)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ASKPASS", "")
            .env("LC_ALL", "C");

        let outcome =
            run_command_with_timeout(&mut cmd, Duration::from_secs_f64(timeout_secs), true);
        if outcome.timed_out {
            let subcmd = args.first().copied().unwrap_or("command");
            return GitOutput {
                code: -1,
                stdout: String::new(),
                stderr: format!("git {subcmd} timed out after {timeout_secs:.1}s"),
                timed_out: true,
            };
        }

        GitOutput {
            code: outcome.code,
            stdout: outcome.stdout_lossy_trimmed(),
            stderr: outcome.stderr_lossy_trimmed(),
            timed_out: false,
        }
    }
}

pub(in crate::updater) struct RepoTarget {
    pub(in crate::updater) git_bin: PathBuf,
    pub(in crate::updater) branch: String,
    pub(in crate::updater) remote: String,
    pub(in crate::updater) remote_branch: String,
    pub(in crate::updater) local_sha: Option<String>,
}

/// Resolve the default repository directory for updates.
///
/// Prefers the directory containing `.git` if either the current working directory or
/// the executable's parent/ancestors contains one; otherwise falls back to the current
/// working directory or executable parent.
pub fn default_repo_dir() -> PathBuf {
    let cwd = std::env::current_dir().ok();
    if let Some(ref dir) = cwd {
        if dir.join(".git").exists() {
            return dir.clone();
        }
    }

    let exe_parent = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));

    if let Some(ref parent) = exe_parent {
        for ancestor in parent.ancestors() {
            if ancestor.join(".git").exists() {
                return ancestor.to_path_buf();
            }
        }
    }

    cwd.or(exe_parent).unwrap_or_else(|| PathBuf::from("."))
}

pub(super) fn looks_like_network_error(stderr: &str, timed_out: bool) -> bool {
    if timed_out {
        return true;
    }
    let low = stderr.to_ascii_lowercase();
    NETWORK_ERROR_MARKERS
        .iter()
        .any(|marker| low.contains(marker))
}

fn detect_git_remote(repo: &GitRepo<'_>, branch: &str) -> Option<(String, String)> {
    let upstream = repo.run(
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
        GIT_LOCAL_TIMEOUT_SEC,
    );
    if upstream.code == 0 {
        if let Some((rem, rem_br)) = upstream.stdout.split_once('/') {
            return Some((rem.to_string(), rem_br.to_string()));
        }
    }

    let remotes_out = repo.run(&["remote"], GIT_LOCAL_TIMEOUT_SEC);
    if remotes_out.code == 0 {
        let remotes: Vec<&str> = remotes_out
            .stdout
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        if remotes.contains(&"origin") {
            return Some(("origin".to_string(), branch.to_string()));
        }
        if let Some(&first) = remotes.first() {
            return Some((first.to_string(), branch.to_string()));
        }
    }

    None
}

pub(super) fn resolve_repo_target(
    repo_dir: &Path,
    git_bin: Option<PathBuf>,
) -> std::result::Result<RepoTarget, Box<UpdateResult>> {
    let now = utc_now();
    let Some(git_bin) = git_bin else {
        return Err(Box::new(UpdateResult::base(
            "no_git",
            "Git is not installed; automatic updates unavailable.",
            now,
        )));
    };

    if !repo_dir.is_dir() {
        return Err(Box::new(UpdateResult::base(
            "not_a_repo",
            "Application folder not found.",
            now,
        )));
    }

    let repo = GitRepo::new(git_bin.as_os_str(), repo_dir);

    let check_wt = repo.run(
        &["rev-parse", "--is-inside-work-tree"],
        GIT_LOCAL_TIMEOUT_SEC,
    );
    if check_wt.code != 0 || !check_wt.stdout.eq_ignore_ascii_case("true") {
        return Err(Box::new(UpdateResult::base(
            "not_a_repo",
            "Not a Git installation; automatic updates unavailable.",
            now,
        )));
    }

    let head = repo.run(&["rev-parse", "HEAD"], GIT_LOCAL_TIMEOUT_SEC);
    let local_sha = if head.code == 0 && !head.stdout.is_empty() {
        Some(head.stdout)
    } else {
        None
    };

    let br = repo.run(&["symbolic-ref", "--short", "HEAD"], GIT_LOCAL_TIMEOUT_SEC);
    if br.code != 0 || br.stdout.is_empty() {
        return Err(Box::new(
            UpdateResult::base(
                "error",
                "Detached HEAD; switch to a branch to enable automatic updates.",
                now,
            )
            .with_local_sha(local_sha),
        ));
    }
    let branch = br.stdout;

    let Some((remote, remote_branch)) = detect_git_remote(&repo, &branch) else {
        return Err(Box::new(
            UpdateResult::base("no_remote", "No Git remote configured for updates.", now)
                .with_local_sha(local_sha)
                .with_branch_remote(Some(branch), None),
        ));
    };

    Ok(RepoTarget {
        git_bin,
        branch,
        remote,
        remote_branch,
        local_sha,
    })
}

pub(in crate::updater) fn resolve_repo_root(repo_dir: Option<&Path>) -> PathBuf {
    let dir = repo_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_repo_dir);
    let expanded = expand_tilde(&dir);
    canonicalize_clean(&expanded).unwrap_or(expanded)
}

pub(super) fn resolve_remote_head_and_counts(
    repo: &GitRepo<'_>,
    target: &RepoTarget,
) -> Option<(String, usize, usize)> {
    let mut remote_ref = format!("refs/remotes/{}/{}", target.remote, target.remote_branch);
    let mut rsha = repo.run(&["rev-parse", &remote_ref], GIT_LOCAL_TIMEOUT_SEC);
    if rsha.code != 0 || rsha.stdout.is_empty() {
        rsha = repo.run(&["rev-parse", "FETCH_HEAD"], GIT_LOCAL_TIMEOUT_SEC);
        remote_ref = "FETCH_HEAD".to_string();
    }
    if rsha.code != 0 || rsha.stdout.is_empty() {
        return None;
    }
    let remote_sha = rsha.stdout;

    let rev_range = format!("HEAD...{remote_ref}");
    let cnt = repo.run(
        &["rev-list", "--left-right", "--count", &rev_range],
        GIT_LOCAL_TIMEOUT_SEC,
    );
    let (mut ahead, mut behind) = (0usize, 0usize);
    if cnt.code == 0 && !cnt.stdout.is_empty() {
        let mut parts = cnt.stdout.split_whitespace();
        if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
            ahead = a.parse().unwrap_or(0);
            behind = b.parse().unwrap_or(0);
        }
    }

    Some((remote_sha, ahead, behind))
}

pub(super) fn has_dirty_tracked_files(repo: &GitRepo<'_>) -> bool {
    let out = repo.run(
        &["status", "--porcelain", "--untracked-files=no"],
        GIT_LOCAL_TIMEOUT_SEC,
    );
    out.code != 0 || !out.stdout.is_empty()
}
