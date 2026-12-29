use crate::config::{Config, home_dir};
use crate::safety::ActivitySnapshot;
use crate::scanner::{ActionKind, Category, DiscoveredItem};
#[cfg(target_os = "macos")]
use serde_json::Value;
use std::fs;
#[cfg(target_os = "macos")]
use std::process::Command;

/// Discover Xcode DerivedData, CoreSimulator caches, and unavailable simulator devices.
pub fn discover_xcode(_cfg: &Config, activity: &ActivitySnapshot) -> Vec<DiscoveredItem> {
    let mut items = Vec::new();
    let home = home_dir();
    let xcode_busy = activity.has_any_builder(&["xcodebuild"]);

    // 1. ~/Library/Developer/Xcode/DerivedData/*
    let derived = home.join("Library/Developer/Xcode/DerivedData");
    if derived.is_dir()
        && let Ok(rd) = fs::read_dir(&derived)
    {
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            if p.is_dir() && !p.is_symlink() {
                items.push(DiscoveredItem {
                    category: Category::Xcode,
                    label: format!("Xcode DerivedData: {name}"),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection: if xcode_busy {
                        Some("active xcodebuild running".to_string())
                    } else {
                        None
                    },
                    skip_min_age: false,
                    default_selected: true,
                    note: None,
                });
            }
        }
    }

    // 2. ~/Library/Developer/CoreSimulator/Caches/*
    let sim_caches = home.join("Library/Developer/CoreSimulator/Caches");
    if sim_caches.is_dir()
        && let Ok(rd) = fs::read_dir(&sim_caches)
    {
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || p.is_symlink() {
                continue;
            }
            items.push(DiscoveredItem {
                category: Category::Xcode,
                label: format!("CoreSimulator cache: {name}"),
                action: ActionKind::RemovePath { path: p.clone() },
                path: Some(p),
                hard_protection: if xcode_busy {
                    Some("active xcodebuild running".to_string())
                } else {
                    None
                },
                skip_min_age: false,
                default_selected: true,
                note: None,
            });
        }
    }

    // 3. ~/Library/Developer/Xcode/*DeviceSupport/* (safe to re-extract from device)
    for support_dir in [
        "Library/Developer/Xcode/iOS DeviceSupport",
        "Library/Developer/Xcode/watchOS DeviceSupport",
        "Library/Developer/Xcode/tvOS DeviceSupport",
    ] {
        let dir = home.join(support_dir);
        if dir.is_dir()
            && let Ok(rd) = fs::read_dir(&dir)
        {
            for entry in rd.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || !p.is_dir() || p.is_symlink() {
                    continue;
                }
                items.push(DiscoveredItem {
                    category: Category::Xcode,
                    label: format!("Xcode DeviceSupport: {name}"),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection: None,
                    skip_min_age: false,
                    default_selected: false,
                    note: Some("re-extracted when device reconnects".to_string()),
                });
            }
        }
    }

    // 4. Unavailable CoreSimulator devices via `xcrun simctl list devices --json`
    #[cfg(target_os = "macos")]
    {
        let unavail = count_unavailable_simulators();
        if unavail > 0 {
            items.push(DiscoveredItem {
                category: Category::Xcode,
                label: format!(
                    "CoreSimulator unavailable devices ({unavail} device{})",
                    if unavail == 1 { "" } else { "s" }
                ),
                action: ActionKind::PruneUnavailableSimulators { count: unavail },
                path: None,
                hard_protection: None,
                skip_min_age: true,
                default_selected: true,
                note: Some("runs `xcrun simctl delete unavailable`".to_string()),
            });
        }
    }

    items
}

#[cfg(target_os = "macos")]
fn count_unavailable_simulators() -> usize {
    let Ok(out) = Command::new("/usr/bin/xcrun")
        .args(["simctl", "list", "devices", "--json"])
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) else {
        return 0;
    };
    let Some(devices) = val.get("devices").and_then(|v| v.as_object()) else {
        return 0;
    };
    let mut count = 0usize;
    for (_runtime, list) in devices {
        if let Some(arr) = list.as_array() {
            for dev in arr {
                let available = dev
                    .get("isAvailable")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if !available {
                    count += 1;
                }
            }
        }
    }
    count
}
