use anyhow::{Context, Result, bail};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

#[derive(Debug, Clone, Default)]
pub struct ActivitySnapshot {
    pub active_builders: Vec<String>,
    pub command_lines: Vec<String>,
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
        let Ok(out) = Command::new("/bin/ps")
            .args(["-axo", "pid=,comm=,args="])
            .output()
        else {
            return snap;
        };
        if !out.status.success() {
            return snap;
        }
        let my_pid = std::process::id().to_string();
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
            }
            snap.command_lines.push(args);
        }
        snap
    }

    pub fn references_path(&self, path: &Path) -> bool {
        let needle = path.to_string_lossy().to_ascii_lowercase();
        if needle.len() < 4 {
            return false;
        }
        self.command_lines
            .iter()
            .any(|cmd| cmd.to_ascii_lowercase().contains(&needle))
    }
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

/// Returns true if `path` or any ancestor up to 3 levels holds an `OWNER-HOLD.json`.
pub fn has_owner_hold(path: &Path) -> bool {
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

/// Returns true if `dir` is a Git worktree/repo with uncommitted changes or untracked files.
pub fn is_git_dirty(dir: &Path) -> bool {
    if !dir.join(".git").exists() {
        return false;
    }
    let Ok(out) = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .output()
    else {
        // Conservatively treat unreadable git repo as dirty.
        return true;
    };
    if !out.status.success() {
        return true;
    }
    !out.stdout.is_empty()
}

/// Compute the age of `path` using the newest mtime among `path` and its direct children.
pub fn newest_age(path: &Path) -> Option<Duration> {
    let now = SystemTime::now();
    let mut newest = fs::symlink_metadata(path).ok()?.modified().ok()?;
    if path.is_dir()
        && let Ok(rd) = fs::read_dir(path)
    {
        for entry in rd.flatten().take(256) {
            if let Ok(m) = entry.metadata()
                && let Ok(t) = m.modified()
                && t > newest
            {
                newest = t;
            }
        }
    }
    Some(now.duration_since(newest).unwrap_or(Duration::ZERO))
}

/// Hard safety invariants: refuse to delete system paths, `$HOME`, `/Applications`, or symlinks.
pub fn assert_safe_to_delete(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("target does not exist: {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("refusing to delete symlink: {}", path.display());
    }
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let home = crate::config::home_dir();
    let canon_home = fs::canonicalize(&home).unwrap_or(home);

    if canon == Path::new("/") || canon == canon_home {
        bail!(
            "refusing to delete root or home directory: {}",
            canon.display()
        );
    }

    let forbidden_prefixes = [
        "/Applications",
        "/System",
        "/usr",
        "/bin",
        "/sbin",
        "/etc",
        "/Library",
    ];
    let s = canon.to_string_lossy();
    let lower = s.to_ascii_lowercase();
    for prefix in forbidden_prefixes {
        let lp = prefix.to_ascii_lowercase();
        if lower == lp || lower.starts_with(&format!("{lp}/")) {
            bail!(
                "refusing to delete protected system path: {}",
                canon.display()
            );
        }
    }

    if canon.components().count() < 3 {
        bail!("refusing to delete shallow path: {}", canon.display());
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
    fn refuses_system_and_home_paths() {
        assert!(assert_safe_to_delete(Path::new("/")).is_err());
        assert!(assert_safe_to_delete(Path::new("/System")).is_err());
        assert!(assert_safe_to_delete(&crate::config::home_dir()).is_err());
    }

    #[test]
    fn detects_owner_hold_and_removes_readonly_trees() {
        let dir = TempDir::new().unwrap();
        let held = dir.path().join("held-task/sub");
        fs::create_dir_all(&held).unwrap();
        fs::write(dir.path().join("held-task/OWNER-HOLD.json"), "{}").unwrap();
        assert!(has_owner_hold(&held));

        let ro_dir = dir.path().join("ro-cache");
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_file = ro_dir.join("locked.dat");
        fs::write(&ro_file, b"hello").unwrap();
        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();

        remove_path(&ro_dir, false).unwrap();
        assert!(!ro_dir.exists());
    }
}
