use crate::config::Config;
use crate::scanner::{ActionKind, Category, DiscoveredItem};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::SystemTime;

#[derive(Debug, Clone, Serialize)]
pub struct LocalSnapshot {
    pub name: String,
    pub timestamp: String,
    pub volume: String,
    pub source: String,
}

/// List macOS APFS / Time Machine local snapshots on `/` and `/System/Volumes/Data`.
#[cfg(target_os = "macos")]
pub fn list_local_snapshots() -> Vec<LocalSnapshot> {
    let mut results = Vec::new();
    let mut seen = std::collections::HashSet::new();

    // 1. `tmutil listlocalsnapshots /`
    if let Ok(out) = Command::new("/usr/bin/tmutil")
        .args(["listlocalsnapshots", "/"])
        .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(ts) = parse_tmutil_snapshot_line(trimmed)
                && seen.insert(trimmed.to_string())
            {
                results.push(LocalSnapshot {
                    name: trimmed.to_string(),
                    timestamp: ts,
                    volume: "/".to_string(),
                    source: "tmutil".to_string(),
                });
            }
        }
    }

    // 2. `diskutil apfs listSnapshots /System/Volumes/Data` (catches non-TM APFS snapshots too)
    if let Ok(out) = Command::new("/usr/sbin/diskutil")
        .args(["apfs", "listSnapshots", "/System/Volumes/Data"])
        .output()
        && out.status.success()
    {
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("Name:") {
                let name = rest.trim().to_string();
                if !name.is_empty() && seen.insert(name.clone()) {
                    let ts = parse_tmutil_snapshot_line(&name).unwrap_or_else(|| name.clone());
                    results.push(LocalSnapshot {
                        name,
                        timestamp: ts,
                        volume: "/System/Volumes/Data".to_string(),
                        source: "apfs".to_string(),
                    });
                }
            }
        }
    }

    results
}

#[cfg(not(target_os = "macos"))]
pub fn list_local_snapshots() -> Vec<LocalSnapshot> {
    Vec::new()
}

pub fn parse_tmutil_snapshot_line(line: &str) -> Option<String> {
    // e.g. `com.apple.TimeMachine.2026-12-28-235959.local`
    if let Some(rest) = line.strip_prefix("com.apple.TimeMachine.") {
        let ts = rest.strip_suffix(".local").unwrap_or(rest);
        if !ts.is_empty() {
            return Some(ts.to_string());
        }
    }
    None
}

/// Delete a single macOS Time Machine local snapshot by timestamp (e.g. `2026-12-28-235959`).
#[cfg(target_os = "macos")]
pub fn delete_local_snapshot(timestamp: &str) -> Result<()> {
    let out = Command::new("/usr/bin/tmutil")
        .args(["deletelocalsnapshots", timestamp])
        .output()
        .context("failed to run tmutil deletelocalsnapshots")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "tmutil deletelocalsnapshots {} failed: {}",
            timestamp,
            stderr.trim()
        );
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
pub fn delete_local_snapshot(_timestamp: &str) -> Result<()> {
    bail!("APFS local snapshot deletion is only supported on macOS");
}

/// Ask macOS APFS to thin local snapshots on `/` by `purge_bytes` with urgency `urgency` (1..=4).
#[cfg(target_os = "macos")]
pub fn thin_local_snapshots(purge_bytes: u64, urgency: u8) -> Result<String> {
    let urgency = urgency.clamp(1, 4);
    let out = Command::new("/usr/bin/tmutil")
        .args([
            "thinlocalsnapshots",
            "/",
            &purge_bytes.to_string(),
            &urgency.to_string(),
        ])
        .output()
        .context("failed to run tmutil thinlocalsnapshots")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("tmutil thinlocalsnapshots failed: {}", stderr.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(not(target_os = "macos"))]
pub fn thin_local_snapshots(_purge_bytes: u64, _urgency: u8) -> Result<String> {
    bail!("APFS local snapshot thinning is only supported on macOS");
}

/// Discover local APFS snapshots + old TaroBird host SQLite backups (`host/backups/*`).
pub fn discover_snapshot_items(
    cfg: &Config,
    local_snapshots: &[LocalSnapshot],
) -> Vec<DiscoveredItem> {
    let mut items = Vec::new();

    for snap in local_snapshots {
        if snap.source == "tmutil" {
            items.push(DiscoveredItem {
                category: Category::Snapshots,
                label: format!("APFS local snapshot: {}", snap.name),
                action: ActionKind::RemoveLocalSnapshot {
                    timestamp: snap.timestamp.clone(),
                    volume: snap.volume.clone(),
                },
                path: None,
                protection: None,
                skip_min_age: true,
            });
        }
    }

    // TaroBird host SQLite backups: keep newest `cfg.keep_backups` entries.
    if let Some(host_root) = &cfg.tarobird_host_root {
        let backups_dir = host_root.join("backups");
        if backups_dir.is_dir()
            && let Ok(rd) = fs::read_dir(&backups_dir)
        {
            let mut entries: Vec<(SystemTime, PathBuf, String)> = Vec::new();
            for entry in rd.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let Ok(meta) = fs::symlink_metadata(&p) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                entries.push((mtime, p, name));
            }
            entries.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (idx, (_mtime, p, name)) in entries.into_iter().enumerate() {
                let protection = if idx < cfg.keep_backups {
                    Some(format!("kept latest {} backup", cfg.keep_backups))
                } else {
                    None
                };
                items.push(DiscoveredItem {
                    category: Category::Snapshots,
                    label: format!("TaroBird host backup: {name}"),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    protection,
                    skip_min_age: true,
                });
            }
        }
    }

    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tmutil_snapshot_timestamp() {
        assert_eq!(
            parse_tmutil_snapshot_line("com.apple.TimeMachine.2026-12-28-235959.local").as_deref(),
            Some("2026-12-28-235959")
        );
        assert_eq!(parse_tmutil_snapshot_line("Snapshots for disk /:"), None);
    }
}
