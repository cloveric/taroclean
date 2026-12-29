use crate::apfs::path_identity;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Default)]
pub struct ActivitySnapshot {
    pub active_builders: Vec<String>,
    pub active_builder_names: Vec<String>,
    pub command_lines: Vec<String>,
    /// Canonicalized open CWDs and mapped executable/library paths from `lsof -d cwd,txt`.
    pub open_paths: Vec<PathBuf>,
}

const BUILDER_BINS: &[&str] = &[
    "cargo",
    "rustc",
    "swiftc",
    "swift-build",
    "xcodebuild",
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

        // 1. Inspect running processes via `/bin/ps`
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
                    if !snap.active_builder_names.iter().any(|b| b == base) {
                        snap.active_builder_names.push(base.to_string());
                    }
                }
                snap.command_lines.push(args);
            }
        }

        // 2. Inspect active process working directories & executing binaries via `lsof -d cwd,txt`
        //    Fast (~0.25s on macOS) and catches shells, editors, and daemons whose CWD is inside a target.
        let uid = unsafe { libc::getuid() };
        let lsof_bin = if Path::new("/usr/sbin/lsof").is_file() {
            "/usr/sbin/lsof"
        } else {
            "lsof"
        };
        if let Ok(out) = Command::new(lsof_bin)
            .args([
                "-n",
                "-P",
                "-a",
                "-u",
                &uid.to_string(),
                "-d",
                "cwd,txt",
                "-F",
                "pn",
            ])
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
                    let full = PathBuf::from(format!("/{path_str}"));
                    snap.open_paths.push(full);
                }
            }
        }

        snap
    }

    pub fn has_any_builder(&self, names: &[&str]) -> bool {
        self.active_builder_names
            .iter()
            .any(|b| names.contains(&b.as_str()))
    }

    /// Returns a reason string if any running process has an open CWD/binary inside `path`
    /// or references `path` on its command line (respecting path boundaries).
    pub fn active_usage_reason(&self, path: &Path) -> Option<String> {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let canon_lower = canon.to_string_lossy().to_ascii_lowercase();
        let raw_lower = path.to_string_lossy().to_ascii_lowercase();
        if canon_lower.len() < 4 {
            return None;
        }

        // Check lsof open CWDs and mapped binaries
        for open in &self.open_paths {
            let open_lower = open.to_string_lossy().to_ascii_lowercase();
            if path_matches_or_inside(&open_lower, &canon_lower)
                || path_matches_or_inside(&open_lower, &raw_lower)
            {
                return Some("in use by active process (cwd/open binary)".to_string());
            }
        }

        // Check command lines with path-boundary awareness (avoid `/foo/bar` matching `/foo/bar2`)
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

/// Returns true if `OWNER-HOLD.json` exists in `path`, within 2 levels inside `path`,
/// or in any ancestor up to 3 levels above `path`.
pub fn has_owner_hold(path: &Path) -> bool {
    let mut cur = Some(path);
    for _ in 0..4 {
        let Some(p) = cur else { break };
        if p.join("OWNER-HOLD.json").exists() {
            return true;
        }
        cur = p.parent();
    }
    if path.is_dir() {
        for entry in walkdir::WalkDir::new(path)
            .max_depth(2)
            .follow_links(false)
            .into_iter()
            .flatten()
        {
            if entry.file_name() == "OWNER-HOLD.json" {
                return true;
            }
        }
    }
    false
}

/// Returns true if `path` contains an unfinished TaroBird `activation.json` / `activation-job.json`.
pub fn has_pending_activation(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let act = path.join("activation.json");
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
        if !complete {
            return true;
        }
    } else if path.join("activation-job.json").is_file() {
        return true;
    }
    false
}

#[derive(Debug, Clone, Default)]
pub struct GitSafetyReport {
    pub repo_count: usize,
    pub linked_worktrees: usize,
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

/// Walk up from a build directory (e.g. `target/`, `.build/`) to locate its owning Git repo/worktree.
pub fn find_owning_git_repo(path: &Path) -> Option<PathBuf> {
    let mut cur = path.parent();
    for _ in 0..4 {
        let p = cur?;
        if p.join(".git").exists() {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

/// Fast check whether a single Git repo/worktree currently has uncommitted changes.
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

/// Recursively inspect `dir` (up to depth 3) for ANY Git repository/worktree and verify
/// active linked worktrees, uncommitted changes, unpushed commits, and stashes so local
/// work is never lost.
pub fn inspect_git_safety(dir: &Path) -> GitSafetyReport {
    let mut report = GitSafetyReport::default();
    if !dir.is_dir() {
        return report;
    }

    let mut repos: Vec<PathBuf> = Vec::new();
    find_git_repos(dir, 0, 3, &mut repos);
    report.repo_count = repos.len();

    for repo in repos {
        if is_active_linked_worktree(&repo) {
            report.linked_worktrees += 1;
        }
        // 1. Check dirty working tree / untracked files
        match Command::new("git")
            .arg("-C")
            .arg(&repo)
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

        // 2. Check unpushed local commits across all local branches
        match Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["rev-list", "--count", "--branches", "--not", "--remotes"])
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
                report.unreadable_repos += 1;
            }
        }

        // 3. Check stashes
        if let Ok(out) = Command::new("git")
            .arg("-C")
            .arg(&repo)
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

fn find_git_repos(dir: &Path, depth: usize, max_depth: usize, out: &mut Vec<PathBuf>) {
    if dir.join(".git").exists() {
        out.push(dir.to_path_buf());
        return;
    }
    if depth >= max_depth {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some("node_modules" | "target" | ".build" | ".gradle" | "Pods")
        ) {
            continue;
        }
        find_git_repos(&p, depth + 1, max_depth, out);
    }
}

/// Hard safety invariants: refuse to delete system paths, `$HOME`, user personal folders,
/// `/Applications`, credentials, or symlinks.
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

    // Never delete top-level personal folders or credential stores inside $HOME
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

/// TOCTOU pre-delete re-verification right before deleting a path.
pub fn verify_before_delete(
    path: &Path,
    expected_identity: Option<(u64, u64)>,
    activity: &ActivitySnapshot,
) -> Result<()> {
    assert_safe_to_delete(path)?;

    if let Some(expected) = expected_identity {
        let current = path_identity(path)
            .with_context(|| format!("path vanished before deletion: {}", path.display()))?;
        if current != expected {
            bail!(
                "refusing to delete {}: inode changed after scan (possible concurrent replacement)",
                path.display()
            );
        }
    }

    if has_owner_hold(path) {
        bail!("skipped: OWNER-HOLD.json present");
    }

    if has_pending_activation(path) {
        bail!("skipped: activation.json indicates activation is not complete");
    }

    if let Some(reason) = activity.active_usage_reason(path) {
        bail!("skipped: {reason}");
    }

    Ok(())
}

/// Delete a file or directory, either permanently or via macOS Trash.
pub fn remove_path(path: &Path, use_trash: bool) -> Result<()> {
    assert_safe_to_delete(path)?;

    if use_trash {
        return move_to_trash(path);
    }

    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        if let Err(first_err) = fs::remove_dir_all(path) {
            // Some caches (Cargo, Go, Gradle) contain read-only files/dirs; relax permissions and retry once.
            make_writable_recursive(path);
            fs::remove_dir_all(path).with_context(|| {
                format!(
                    "failed to remove directory {} (initial error: {first_err})",
                    path.display()
                )
            })?;
        }
    } else {
        fs::remove_file(path)
            .with_context(|| format!("failed to remove file {}", path.display()))?;
    }
    Ok(())
}

fn make_writable_recursive(root: &Path) {
    for entry in walkdir::WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if entry.file_type().is_symlink() {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            let mut perms = meta.permissions();
            let mode = perms.mode();
            let add = if meta.is_dir() { 0o700 } else { 0o200 };
            if (mode & add) != add {
                perms.set_mode(mode | add);
                let _ = fs::set_permissions(entry.path(), perms);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn move_to_trash(path: &Path) -> Result<()> {
    use std::time::SystemTime;
    // If trashing a `.app` bundle, wrap it in a same-volume `.noindex` envelope so
    // Spotlight does not re-index the retired bundle inside ~/.Trash.
    let target_to_trash: PathBuf;
    let mut envelope_info: Option<(PathBuf, PathBuf)> = None;

    if path.extension().and_then(|e| e.to_str()) == Some("app") {
        let parent = path
            .parent()
            .context("cannot trash .app without parent directory")?;
        let stamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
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
    fn detects_owner_hold_nested_and_removes_readonly_trees() {
        let dir = TempDir::new().unwrap();
        let held = dir.path().join("held-task/sub");
        fs::create_dir_all(&held).unwrap();
        fs::write(dir.path().join("held-task/OWNER-HOLD.json"), "{}").unwrap();
        assert!(has_owner_hold(&held));
        assert!(has_owner_hold(dir.path()));

        let ro_dir = dir.path().join("ro-cache");
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_file = ro_dir.join("locked.dat");
        fs::write(&ro_file, b"hello").unwrap();
        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();

        remove_path(&ro_dir, false).unwrap();
        assert!(!ro_dir.exists());
    }

    #[test]
    fn detects_nested_git_unpushed_and_dirty_repos() {
        let dir = TempDir::new().unwrap();
        let nested = dir.path().join("repo");
        fs::create_dir_all(&nested).unwrap();

        let ok = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&nested)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return;
        }
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&nested)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&nested)
            .status()
            .unwrap();

        fs::write(nested.join("a.txt"), "hello").unwrap();
        // Dirty untracked file
        let rep = inspect_git_safety(dir.path());
        assert_eq!(rep.repo_count, 1);
        assert_eq!(rep.dirty_repos, 1);
        assert!(rep.protection_reason().is_some());

        // Commit locally without pushing -> clean working tree, 1 unpushed commit!
        Command::new("git")
            .args(["add", "."])
            .current_dir(&nested)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "local work"])
            .current_dir(&nested)
            .status()
            .unwrap();

        let rep2 = inspect_git_safety(dir.path());
        assert_eq!(rep2.dirty_repos, 0);
        assert_eq!(rep2.unpushed_commits, 1);
        assert!(
            rep2.protection_reason()
                .unwrap()
                .contains("unpushed commit")
        );
    }
}
