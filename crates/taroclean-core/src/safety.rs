use crate::apfs::{TreeFacts, path_identity, scan_tree_facts_fast};
use crate::config::Config;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Default)]
pub struct ActivitySnapshot {
    pub active_builders: Vec<String>,
    pub active_builder_tags: Vec<String>,
    pub command_lines: Vec<String>,
    /// All open files/CWDs/mapped libraries from `lsof -n -P -a -u <uid> -F pn`.
    pub open_paths: Vec<PathBuf>,
}

const BUILDER_BINS: &[&str] = &[
    "cargo",
    "rustc",
    "swiftc",
    "swift-build",
    "swift-frontend",
    "clang",
    "xcodebuild",
    "Xcode",
    "gradle",
    "gradlew",
    "tauri",
    "codesign",
    "notarytool",
    "hdiutil",
];

impl ActivitySnapshot {
    pub fn capture() -> Self {
        let mut snap = Self::default();
        let my_pid = std::process::id().to_string();

        // 1. Inspect running processes via `/bin/ps` (catching GradleDaemon under java, Xcode GUI, Android emulator, etc.)
        if let Ok(out) = Command::new("/bin/ps")
            .args(["-axo", "pid=,comm=,args="])
            .output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let mut parts = trimmed.split_whitespace();
                let Some(pid) = parts.next() else { continue };
                if pid == my_pid {
                    continue;
                }
                let Some(comm) = parts.next() else { continue };
                let args: String = parts.collect::<Vec<_>>().join(" ");
                let base = Path::new(comm)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(comm);

                if BUILDER_BINS.contains(&base) {
                    snap.active_builders.push(format!("{base} (pid {pid})"));
                    push_unique(&mut snap.active_builder_tags, base);
                } else if args.contains("GradleDaemon") || args.contains("org.gradle.launcher") {
                    snap.active_builders
                        .push(format!("GradleDaemon (pid {pid})"));
                    push_unique(&mut snap.active_builder_tags, "gradle");
                } else if base.starts_with("qemu-system") || base == "emulator" {
                    snap.active_builders
                        .push(format!("AndroidEmulator (pid {pid})"));
                    push_unique(&mut snap.active_builder_tags, "android-emulator");
                }

                snap.command_lines.push(args);
            }
        }

        // 2. Inspect ALL open files & CWDs via full `lsof -n -P -a -u <uid> -F pn` (~0.27s on macOS).
        let uid = unsafe { libc::getuid() };
        let lsof_bin = if Path::new("/usr/sbin/lsof").is_file() {
            "/usr/sbin/lsof"
        } else {
            "lsof"
        };
        if let Ok(out) = Command::new(lsof_bin)
            .args(["-n", "-P", "-a", "-u", &uid.to_string(), "-F", "pn"])
            .output()
            && (out.status.success() || out.status.code() == Some(1))
        {
            let mut cur_pid = String::new();
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some(p) = line.strip_prefix('p') {
                    cur_pid.clear();
                    cur_pid.push_str(p);
                } else if let Some(path_str) = line.strip_prefix("n/")
                    && cur_pid != my_pid
                {
                    snap.open_paths.push(PathBuf::from(format!("/{path_str}")));
                }
            }
        }

        snap
    }

    pub fn has_any_builder(&self, names: &[&str]) -> bool {
        self.active_builder_tags
            .iter()
            .any(|b| names.iter().any(|n| n.eq_ignore_ascii_case(b)))
    }

    /// Returns a reason string if any running process has an open file/CWD/binary inside `path`
    /// or references `path` on its command line (respecting path boundaries).
    pub fn active_usage_reason(&self, path: &Path) -> Option<String> {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let canon_lower = canon.to_string_lossy().to_ascii_lowercase();
        let raw_lower = path.to_string_lossy().to_ascii_lowercase();
        if canon_lower.len() < 4 {
            return None;
        }

        for open in &self.open_paths {
            let open_lower = open.to_string_lossy().to_ascii_lowercase();
            if path_matches_or_inside(&open_lower, &canon_lower)
                || path_matches_or_inside(&open_lower, &raw_lower)
            {
                return Some("in use by active process (open file/cwd)".to_string());
            }
        }

        for cmd in &self.command_lines {
            let cmd_lower = cmd.to_ascii_lowercase();
            if contains_path_token(&cmd_lower, &canon_lower)
                || contains_path_token(&cmd_lower, &raw_lower)
            {
                return Some("referenced by running command".to_string());
            }
        }

        None
    }
}

fn push_unique(vec: &mut Vec<String>, val: &str) {
    if !vec.iter().any(|x| x == val) {
        vec.push(val.to_string());
    }
}

fn path_matches_or_inside(candidate: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    if candidate == root {
        return true;
    }
    candidate
        .strip_prefix(root)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn contains_path_token(haystack: &str, needle: &str) -> bool {
    let needle = needle.trim_end_matches('/');
    if needle.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + needle.len();
        let after_ok = match haystack[end..].chars().next() {
            None => true,
            Some(c) => matches!(c, '/' | ' ' | '\t' | '"' | '\'' | ':' | '=' | ')' | ']'),
        };
        let before_ok = match haystack[..idx].chars().next_back() {
            None => true,
            Some(c) => matches!(c, ' ' | '\t' | '"' | '\'' | '=' | ':' | '(' | '['),
        };
        if before_ok && after_ok {
            return true;
        }
        start = end;
    }
    false
}

/// Check if a `.maintenance.lock` file is actively locked via `flock(LOCK_EX | LOCK_NB)`.
pub fn is_lockfile_held(lock_path: &Path) -> bool {
    let Ok(file) = fs::OpenOptions::new().read(true).open(lock_path) else {
        return false;
    };
    use std::os::unix::io::AsRawFd;
    let fd = file.as_raw_fd();
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe {
            libc::flock(fd, libc::LOCK_UN);
        }
        false
    } else {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        err == libc::EWOULDBLOCK || err == libc::EAGAIN
    }
}

/// Check `OWNER-HOLD.json` in ancestors up to 4 levels above `path` (nested holds come from `TreeFacts`).
pub fn has_ancestor_owner_hold(path: &Path) -> bool {
    let mut cur = Some(path);
    for _ in 0..4 {
        let Some(p) = cur else { break };
        if p.join("OWNER-HOLD.json").exists() {
            return true;
        }
        cur = p.parent();
    }
    false
}

/// Check whether `dir` has an unfinished TaroBird `activation.json` / `activation-job.json`.
pub fn is_activation_pending(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let act = dir.join("activation.json");
    if act.is_file() {
        let Ok(raw) = fs::read_to_string(&act) else {
            return true;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            return true;
        };
        let status = val.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let complete = matches!(status, "complete" | "completed" | "verified")
            || (status.starts_with("installed")
                && val.get("guiWindowVerified").and_then(|v| v.as_bool()) == Some(true)
                && val
                    .get("realInstalledModelResponseVerified")
                    .and_then(|v| v.as_bool())
                    == Some(true));
        return !complete;
    }
    dir.join("activation-job.json").is_file()
}

#[derive(Debug, Clone, Default)]
pub struct GitSafetyReport {
    pub repo_count: usize,
    pub linked_worktrees: usize,
    pub external_dependent_worktrees: usize,
    pub dirty_repos: usize,
    pub unpushed_commits: usize,
    pub stash_count: usize,
    pub unreadable_repos: usize,
}

impl GitSafetyReport {
    pub fn protection_reason(&self) -> Option<String> {
        let mut reasons = Vec::new();
        if self.linked_worktrees > 0 {
            reasons.push(format!("{} active git worktree(s)", self.linked_worktrees));
        }
        if self.external_dependent_worktrees > 0 {
            reasons.push(format!(
                "{} external linked worktree(s) depend on this repo",
                self.external_dependent_worktrees
            ));
        }
        if self.dirty_repos > 0 {
            reasons.push(format!("{} dirty git repo(s)", self.dirty_repos));
        }
        if self.unpushed_commits > 0 {
            reasons.push(format!("{} unpushed commit(s)", self.unpushed_commits));
        }
        if self.stash_count > 0 {
            reasons.push(format!("{} git stash(es)", self.stash_count));
        }
        if self.unreadable_repos > 0 {
            reasons.push("unverifiable git repo".to_string());
        }
        if reasons.is_empty() {
            None
        } else {
            Some(reasons.join(", "))
        }
    }
}

/// Returns true if `dir` is an active linked `git worktree` (its `.git` file points to a
/// live `.../worktrees/<name>` directory in the main repository).
pub fn is_active_linked_worktree(dir: &Path) -> bool {
    let dot_git = dir.join(".git");
    let Ok(meta) = fs::symlink_metadata(&dot_git) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(content) = fs::read_to_string(&dot_git) else {
        return false;
    };
    let Some(rest) = content.trim().strip_prefix("gitdir:") else {
        return false;
    };
    let gitdir_raw = PathBuf::from(rest.trim());
    let gitdir = if gitdir_raw.is_absolute() {
        gitdir_raw
    } else {
        dir.join(gitdir_raw)
    };
    let s = gitdir.to_string_lossy();
    (s.contains("/.git/worktrees/") || s.contains("/worktrees/")) && gitdir.is_dir()
}

/// Walk up from a build directory (e.g. `target/`, `.build/`, `build/`) to locate its owning Git repo.
pub fn find_owning_git_repo(path: &Path) -> Option<PathBuf> {
    let mut cur = path.parent();
    for _ in 0..5 {
        let p = cur?;
        if p.join(".git").exists() {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

/// Fast check whether a Git repo has uncommitted tracked modifications.
pub fn is_git_repo_dirty(repo: &Path) -> bool {
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["status", "--porcelain", "--untracked-files=no"])
        .output()
    else {
        return false;
    };
    out.status.success() && !out.stdout.is_empty()
}

/// Returns true if any file inside `candidate` is tracked by its owning Git repository!
pub fn has_git_tracked_files(candidate: &Path) -> bool {
    let Some(repo) = find_owning_git_repo(candidate) else {
        return false;
    };
    let canon_repo = fs::canonicalize(&repo).unwrap_or_else(|_| repo.clone());
    let canon_cand = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    let Ok(rel) = canon_cand.strip_prefix(&canon_repo) else {
        return false;
    };
    if rel.as_os_str().is_empty() {
        return false;
    }
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(&canon_repo)
        .arg("ls-files")
        .arg("--")
        .arg(rel)
        .output()
    else {
        // Conservatively assume tracked if git failed inside a repo
        return true;
    };
    out.status.success() && !out.stdout.is_empty()
}

/// Audit a list of Git repositories found anywhere inside `candidate_root`:
/// checks linked worktrees, external worktrees depending on a main repo, dirty status,
/// unpushed commits (INCLUDING detached `HEAD`!), and stashes.
pub fn inspect_git_repos(repos: &[PathBuf], candidate_root: &Path) -> GitSafetyReport {
    let mut report = GitSafetyReport {
        repo_count: repos.len(),
        ..Default::default()
    };
    if repos.is_empty() {
        return report;
    }

    let canon_root =
        fs::canonicalize(candidate_root).unwrap_or_else(|_| candidate_root.to_path_buf());

    for repo in repos {
        if is_active_linked_worktree(repo) {
            report.linked_worktrees += 1;
        }

        // 1. Check if this repo hosts external worktrees outside `candidate_root`
        if let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some(wt_raw) = line.strip_prefix("worktree ") {
                    let wt_path = PathBuf::from(wt_raw.trim());
                    let wt_canon = fs::canonicalize(&wt_path).unwrap_or(wt_path);
                    if !wt_canon.starts_with(&canon_root) {
                        report.external_dependent_worktrees += 1;
                    }
                }
            }
        }

        // 2. Check dirty working tree / untracked files
        match Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["status", "--porcelain", "--untracked-files=normal"])
            .output()
        {
            Ok(out) if out.status.success() => {
                if !out.stdout.is_empty() {
                    report.dirty_repos += 1;
                }
            }
            _ => {
                report.unreadable_repos += 1;
                continue;
            }
        }

        // 3. Check unpushed commits across ALL branches AND detached HEAD (`HEAD --branches --not --remotes`)
        match Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "rev-list",
                "--count",
                "HEAD",
                "--branches",
                "--not",
                "--remotes",
            ])
            .output()
        {
            Ok(out) if out.status.success() => {
                let count: usize = String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .parse()
                    .unwrap_or(0);
                report.unpushed_commits = report.unpushed_commits.saturating_add(count);
            }
            _ => {
                // Brand-new empty repo with unborn HEAD returns non-zero for `HEAD`; fallback to `--branches`.
                if let Ok(out2) = Command::new("git")
                    .arg("-C")
                    .arg(repo)
                    .args(["rev-list", "--count", "--branches", "--not", "--remotes"])
                    .output()
                    && out2.status.success()
                {
                    let count: usize = String::from_utf8_lossy(&out2.stdout)
                        .trim()
                        .parse()
                        .unwrap_or(0);
                    report.unpushed_commits = report.unpushed_commits.saturating_add(count);
                }
            }
        }

        // 4. Check stashes
        if let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["stash", "list"])
            .output()
            && out.status.success()
        {
            let stashes = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .count();
            report.stash_count = report.stash_count.saturating_add(stashes);
        }
    }

    report
}

/// Evaluate tree-wide hard safety locks from `TreeFacts` (shared between scan AND pre-delete TOCTOU check!).
pub fn evaluate_tree_hard_locks(
    path: &Path,
    facts: &TreeFacts,
    check_release_artifacts: bool,
    check_secrets: bool,
    check_git_repos: bool,
) -> Option<String> {
    if facts.has_mountpoint {
        return Some("contains mounted volume (cross-device refusal)".to_string());
    }
    if facts.has_owner_hold || has_ancestor_owner_hold(path) {
        return Some("OWNER-HOLD.json".to_string());
    }
    if is_activation_pending(path)
        || facts
            .activation_dirs
            .iter()
            .any(|d| is_activation_pending(d))
    {
        return Some("activation not yet complete".to_string());
    }
    if check_secrets && !facts.secret_files.is_empty() {
        let preview = facts
            .secret_files
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return Some(format!("contains sensitive file(s): {preview}"));
    }
    if check_release_artifacts && !facts.release_artifacts.is_empty() {
        let preview = facts
            .release_artifacts
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        return Some(format!("contains signed/release artifact(s): {preview}"));
    }
    if check_git_repos && !facts.git_repos.is_empty() {
        let git_rep = inspect_git_repos(&facts.git_repos, path);
        if let Some(reason) = git_rep.protection_reason() {
            return Some(reason);
        }
    }
    None
}

/// Hard filesystem invariants: refuse to delete system paths, `$HOME`, personal folders,
/// credentials, `/Applications`, or symlinks.
pub fn assert_safe_to_delete(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("target does not exist: {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("refusing to delete symlink: {}", path.display());
    }
    let canon = fs::canonicalize(path)
        .with_context(|| format!("failed to canonicalize path: {}", path.display()))?;
    let home = crate::config::home_dir();
    let canon_home = fs::canonicalize(&home).unwrap_or(home);

    if canon == Path::new("/") || canon == canon_home {
        bail!(
            "refusing to delete root or home directory: {}",
            canon.display()
        );
    }

    let forbidden_system_prefixes = [
        "/Applications",
        "/System",
        "/usr",
        "/bin",
        "/sbin",
        "/etc",
        "/Library",
        "/opt",
        "/dev",
        "/proc",
        "/sys",
    ];
    let s = canon.to_string_lossy();
    let lower = s.to_ascii_lowercase();
    for prefix in forbidden_system_prefixes {
        let lp = prefix.to_ascii_lowercase();
        if lower == lp || lower.starts_with(&format!("{lp}/")) {
            bail!(
                "refusing to delete protected system path: {}",
                canon.display()
            );
        }
    }

    let exact_forbidden_home = [
        "Desktop",
        "Documents",
        "Downloads",
        "Pictures",
        "Movies",
        "Music",
        "Public",
        "Applications",
        "Library",
        "Library/Application Support",
        "Library/Caches",
        "Library/Developer",
        "Library/Preferences",
        ".config",
        ".cargo",
        ".gradle",
        ".npm",
        ".rustup",
    ];
    for rel in exact_forbidden_home {
        if canon == canon_home.join(rel) {
            bail!(
                "refusing to delete protected home directory: {}",
                canon.display()
            );
        }
    }

    let subtree_forbidden_home = [".ssh", ".gnupg", "Library/Keychains"];
    for rel in subtree_forbidden_home {
        let guarded = canon_home.join(rel);
        if canon == guarded || canon.starts_with(&guarded) {
            bail!(
                "refusing to delete credential/keychain path: {}",
                canon.display()
            );
        }
    }

    if canon.components().count() < 3 {
        bail!("refusing to delete shallow path: {}", canon.display());
    }

    Ok(())
}

/// Full per-item TOCTOU pre-delete re-verification right before staging/deleting a path!
#[allow(clippy::too_many_arguments)]
pub fn verify_before_delete_full(
    path: &Path,
    expected_identity: Option<(u64, u64)>,
    cfg: &Config,
    check_release_artifacts: bool,
    check_secrets: bool,
    check_git_repos: bool,
    check_git_tracked: bool,
    enforce_min_age: Option<Duration>,
) -> Result<()> {
    assert_safe_to_delete(path)?;

    // 1. Bidirectional exclude re-check
    if let Some(ex) = cfg.matching_exclude(path) {
        bail!("skipped: overlaps excluded path {}", ex.display());
    }

    // 2. Inode identity unchanged
    if let Some(expected) = expected_identity {
        let current = path_identity(path)
            .with_context(|| format!("path vanished before deletion: {}", path.display()))?;
        if current != expected {
            bail!("skipped: inode changed after scan ({})", path.display());
        }
    }

    // 3. Maintenance lock check if under tarobird_update_root
    if let Some(upd_root) = &cfg.tarobird_update_root {
        let canon_upd = fs::canonicalize(upd_root).unwrap_or_else(|_| upd_root.clone());
        let canon_p = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if canon_p.starts_with(&canon_upd) && is_lockfile_held(&upd_root.join(".maintenance.lock"))
        {
            bail!("skipped: update .maintenance.lock became active");
        }
    }

    // 4. Fresh activity snapshot (per item!)
    let fresh_activity = ActivitySnapshot::capture();
    if let Some(reason) = fresh_activity.active_usage_reason(path) {
        bail!("skipped: {reason}");
    }

    // 5. Fresh tree facts re-walk (mountpoints, HOLD, activation, git repos, secrets, artifacts, max(mtime, ctime)!)
    let (facts, newest) = scan_tree_facts_fast(path);
    if let Some(reason) = evaluate_tree_hard_locks(
        path,
        &facts,
        check_release_artifacts,
        check_secrets,
        check_git_repos,
    ) {
        bail!("skipped: {reason}");
    }

    if check_git_tracked && has_git_tracked_files(path) {
        bail!("skipped: contains git-tracked files");
    }

    // 6. Fresh age check (catches files written while confirmation dialog was open!)
    if let Some(min_age) = enforce_min_age
        && !min_age.is_zero()
        && let Some(t) = newest
    {
        let age = SystemTime::now()
            .duration_since(t)
            .unwrap_or(Duration::ZERO);
        if age < min_age {
            bail!(
                "skipped: modified {} ago while confirmation was open (< {})",
                crate::format::format_age(age),
                crate::format::format_age(min_age)
            );
        }
    }

    Ok(())
}

/// Atomically stage a path into a same-volume sibling `.noindex` envelope for 10-second Undo.
#[derive(Debug, Clone)]
pub struct StagedItem {
    pub label: String,
    pub original_path: PathBuf,
    pub envelope_dir: PathBuf,
    pub staged_path: PathBuf,
}

pub fn stage_path_for_delete(label: String, path: &Path) -> Result<StagedItem> {
    assert_safe_to_delete(path)?;
    let parent = path
        .parent()
        .context("cannot stage target without parent directory")?;
    let file_name = path
        .file_name()
        .context("cannot stage target without file name")?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let envelope = parent.join(format!(".taroclean-stage-{stamp}-{seq}.noindex"));
    fs::create_dir(&envelope)
        .with_context(|| format!("failed to create staging envelope {}", envelope.display()))?;
    let staged = envelope.join(file_name);
    if let Err(err) = fs::rename(path, &staged) {
        let _ = fs::remove_dir(&envelope);
        return Err(err).with_context(|| format!("failed to stage {}", path.display()));
    }
    Ok(StagedItem {
        label,
        original_path: path.to_path_buf(),
        envelope_dir: envelope,
        staged_path: staged,
    })
}

pub fn restore_staged_item(staged: &StagedItem) -> Result<()> {
    if staged.staged_path.exists() {
        fs::rename(&staged.staged_path, &staged.original_path).with_context(|| {
            format!(
                "failed to restore {} -> {}",
                staged.staged_path.display(),
                staged.original_path.display()
            )
        })?;
    }
    if staged.envelope_dir.exists() {
        let _ = fs::remove_dir(&staged.envelope_dir);
    }
    Ok(())
}

pub fn commit_staged_item(staged: &StagedItem) -> Result<()> {
    if staged.envelope_dir.exists() {
        remove_tree_same_dev(&staged.envelope_dir)?;
    }
    Ok(())
}

/// Remove a file or directory permanently WITHOUT ever crossing mountpoints (`st_dev`),
/// OR move it to macOS Trash (`/usr/bin/trash`).
pub fn remove_path(path: &Path, use_trash: bool) -> Result<()> {
    assert_safe_to_delete(path)?;

    if use_trash {
        return move_to_trash(path);
    }

    remove_tree_same_dev(path)
}

/// Recursively remove a path strictly on a single filesystem (`st_dev == root_dev`),
/// refusing to descend into mounted volumes and only relaxing directory (never file!) permissions.
pub fn remove_tree_same_dev(root: &Path) -> Result<()> {
    let root_meta = fs::symlink_metadata(root)
        .with_context(|| format!("target does not exist: {}", root.display()))?;
    if root_meta.file_type().is_symlink() {
        bail!("refusing to delete symlink: {}", root.display());
    }
    if !root_meta.is_dir() {
        fs::remove_file(root)
            .with_context(|| format!("failed to remove file {}", root.display()))?;
        return Ok(());
    }

    let root_dev = root_meta.dev();
    remove_dir_recursive_same_dev(root, root_dev)
}

fn ensure_dir_writable(dir: &Path, meta: &fs::Metadata) {
    let mut perms = meta.permissions();
    let mode = perms.mode();
    if (mode & 0o700) != 0o700 {
        perms.set_mode(mode | 0o700);
        let _ = fs::set_permissions(dir, perms);
    }
}

fn remove_dir_recursive_same_dev(dir: &Path, root_dev: u64) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.dev() != root_dev {
        bail!(
            "refusing to cross filesystem mount boundary at {}",
            dir.display()
        );
    }
    ensure_dir_writable(dir, &meta);

    let rd =
        fs::read_dir(dir).with_context(|| format!("failed to read directory {}", dir.display()))?;
    for entry in rd {
        let ent = entry?;
        let p = ent.path();
        let em = fs::symlink_metadata(&p)?;
        let ft = em.file_type();
        if ft.is_symlink() || ft.is_file() {
            fs::remove_file(&p)
                .with_context(|| format!("failed to remove file {}", p.display()))?;
        } else if ft.is_dir() {
            if em.dev() != root_dev {
                bail!("refusing to delete into mounted volume at {}", p.display());
            }
            remove_dir_recursive_same_dev(&p, root_dev)?;
        } else {
            let _ = fs::remove_file(&p);
        }
    }

    fs::remove_dir(dir).with_context(|| format!("failed to remove directory {}", dir.display()))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn move_to_trash(path: &Path) -> Result<()> {
    let target_to_trash: PathBuf;
    let mut envelope_info: Option<(PathBuf, PathBuf)> = None;

    if path.extension().and_then(|e| e.to_str()) == Some("app") {
        let parent = path
            .parent()
            .context("cannot trash .app without parent directory")?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let envelope = parent.join(format!(".taroclean-retired-{stamp}.noindex"));
        fs::create_dir(&envelope)?;
        let moved = envelope.join(path.file_name().context("missing .app name")?);
        if let Err(err) = fs::rename(path, &moved) {
            let _ = fs::remove_dir(&envelope);
            return Err(err.into());
        }
        envelope_info = Some((envelope.clone(), moved));
        target_to_trash = envelope;
    } else {
        target_to_trash = path.to_path_buf();
    }

    let status = Command::new("/usr/bin/trash")
        .arg(&target_to_trash)
        .status()
        .context("failed to execute /usr/bin/trash")?;

    if !status.success() {
        if let Some((env, moved)) = envelope_info {
            let _ = fs::rename(&moved, path);
            let _ = fs::remove_dir(&env);
        }
        bail!(
            "/usr/bin/trash failed for {} (exit {:?})",
            target_to_trash.display(),
            status.code()
        );
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn move_to_trash(path: &Path) -> Result<()> {
    bail!(
        "--trash is currently supported on macOS via /usr/bin/trash (target: {})",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn refuses_system_home_and_sensitive_paths() {
        assert!(assert_safe_to_delete(Path::new("/")).is_err());
        assert!(assert_safe_to_delete(Path::new("/System")).is_err());
        assert!(assert_safe_to_delete(&crate::config::home_dir()).is_err());
        let ssh = crate::config::home_dir().join(".ssh");
        if ssh.exists() {
            assert!(assert_safe_to_delete(&ssh).is_err());
        }
    }

    #[test]
    fn path_boundary_matching_avoids_prefix_collisions() {
        assert!(path_matches_or_inside("/tmp/foo/bar", "/tmp/foo"));
        assert!(path_matches_or_inside("/tmp/foo", "/tmp/foo"));
        assert!(!path_matches_or_inside("/tmp/foobar", "/tmp/foo"));

        assert!(contains_path_token(
            "cargo build --target-dir=/tmp/foo/target",
            "/tmp/foo"
        ));
        assert!(!contains_path_token(
            "cargo build --target-dir=/tmp/foobar/target",
            "/tmp/foo"
        ));
    }

    #[test]
    fn remove_tree_does_not_mutate_external_hardlink_file_perms() {
        let dir = TempDir::new().unwrap();
        let ro_dir = dir.path().join("ro-cache");
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_file = ro_dir.join("locked.dat");
        let external = dir.path().join("external.dat");
        fs::write(&ro_file, b"hello").unwrap();
        fs::hard_link(&ro_file, &external).unwrap();
        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();

        remove_tree_same_dev(&ro_dir).unwrap();
        assert!(!ro_dir.exists());
        assert!(external.exists());
        assert_eq!(
            fs::metadata(&external).unwrap().permissions().mode() & 0o777,
            0o444,
            "external hardlink permissions must remain untouched"
        );
    }

    #[test]
    fn staging_and_undo_restores_atomically() {
        let dir = TempDir::new().unwrap();
        let victim = dir.path().join("cache-dir");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("a.bin"), b"payload").unwrap();

        let staged = stage_path_for_delete("test".into(), &victim).unwrap();
        assert!(!victim.exists());
        assert!(staged.staged_path.exists());

        restore_staged_item(&staged).unwrap();
        assert!(victim.join("a.bin").exists());
        assert!(!staged.envelope_dir.exists());
    }
}
