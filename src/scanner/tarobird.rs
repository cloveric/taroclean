use crate::config::Config;
use crate::format::shorten_home;
use crate::safety::{is_git_dirty, is_lockfile_held};
use crate::scanner::{ActionKind, Category, DiscoveredItem};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Discover TaroBird update sandboxes, release staging folders, and maintenance caches.
pub fn discover_updates_and_releases(cfg: &Config) -> Vec<DiscoveredItem> {
    let mut items = Vec::new();

    // 1. ~/tarobird-update.noindex/* (excluding .maintenance.lock)
    if let Some(root) = &cfg.tarobird_update_root
        && root.is_dir()
    {
        let lock_held = is_lockfile_held(&root.join(".maintenance.lock"));
        if let Ok(rd) = fs::read_dir(root) {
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
                items.push(DiscoveredItem {
                    category: Category::Updates,
                    label: format!("TaroBird update sandbox: {name}"),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    protection: if lock_held {
                        Some("update .maintenance.lock active".to_string())
                    } else {
                        None
                    },
                    skip_min_age: false,
                });
            }
        }
    }

    // 2. ~/Library/Application Support/TaroBirdRelease.noindex/{distribution-*,preflight-*,scripts-rc*}
    //    Preserves bin/, config/, profiles/, receipts/, and newest `keep_releases` distributions.
    if let Some(root) = &cfg.tarobird_release_root
        && root.is_dir()
        && let Ok(rd) = fs::read_dir(root)
    {
        let mut distributions: Vec<(SystemTime, PathBuf, String)> = Vec::new();
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                continue;
            }
            if name.starts_with("distribution-") {
                let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                distributions.push((mtime, p, name));
            } else if name.starts_with("preflight-") || name.starts_with("scripts-rc") {
                items.push(DiscoveredItem {
                    category: Category::Updates,
                    label: format!("TaroBird release staging: {name}"),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    protection: None,
                    skip_min_age: false,
                });
            }
        }

        // Keep newest `cfg.keep_releases` distribution-* directories.
        distributions.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (idx, (_mtime, p, name)) in distributions.into_iter().enumerate() {
            let protection = if idx < cfg.keep_releases {
                Some(format!("kept latest {} release", cfg.keep_releases))
            } else {
                None
            };
            items.push(DiscoveredItem {
                category: Category::Updates,
                label: format!("TaroBird release dist: {name}"),
                action: ActionKind::RemovePath { path: p.clone() },
                path: Some(p),
                protection,
                skip_min_age: false,
            });
        }
    }

    // 3. ~/Library/Caches/tarobird-mbp-maintenance.noindex/*
    if let Some(root) = &cfg.tarobird_maintenance_root
        && root.is_dir()
        && let Ok(rd) = fs::read_dir(root)
    {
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
            items.push(DiscoveredItem {
                category: Category::Updates,
                label: format!("TaroBird maintenance cache: {name}"),
                action: ActionKind::RemovePath { path: p.clone() },
                path: Some(p),
                protection: None,
                skip_min_age: false,
            });
        }
    }

    items
}

/// Discover stale `*.noindex` scratch sandboxes under `scratch_roots` and TaroBird bot workspaces.
/// Never removes dirty git repositories; those are flagged as protected.
pub fn discover_scratch(cfg: &Config) -> Vec<DiscoveredItem> {
    let mut items = Vec::new();

    for root in &cfg.scratch_roots {
        if !root.is_dir() {
            continue;
        }
        scan_noindex_children(root, "Scratch sandbox", &mut items);
    }

    // Also inspect *.noindex scratch dirs inside TaroBird bot workspaces.
    for ws in bot_workspaces(cfg) {
        scan_noindex_children(&ws, "Bot workspace scratch", &mut items);
    }

    items
}

fn scan_noindex_children(root: &Path, prefix: &str, out: &mut Vec<DiscoveredItem>) {
    let Ok(rd) = fs::read_dir(root) else {
        return;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".noindex") {
            continue;
        }
        // `*-target.noindex` is handled by `builds` category with higher specificity.
        if name.ends_with("-target.noindex") || name == "target.noindex" {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let protection = if is_git_dirty(&p) {
            Some("git repo with uncommitted changes".to_string())
        } else {
            None
        };
        out.push(DiscoveredItem {
            category: Category::Scratch,
            label: format!("{prefix}: {}", shorten_home(&p)),
            action: ActionKind::RemovePath { path: p.clone() },
            path: Some(p),
            protection,
            skip_min_age: false,
        });
    }
}

/// Enumerate `~/Library/Application Support/com.tarocub.client/host/bots/*/workspace` directories.
pub fn bot_workspaces(cfg: &Config) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Some(host_root) = &cfg.tarobird_host_root else {
        return out;
    };
    let bots_dir = host_root.join("bots");
    let Ok(rd) = fs::read_dir(&bots_dir) else {
        return out;
    };
    for entry in rd.flatten() {
        let ws = entry.path().join("workspace");
        if ws.is_dir() {
            out.push(ws);
        }
    }
    out
}
