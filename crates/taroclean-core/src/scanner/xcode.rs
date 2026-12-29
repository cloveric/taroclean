use crate::config::{Config, home_dir};
use crate::safety::ActivitySnapshot;
use crate::scanner::{ActionKind, Category, DiscoveredItem};
#[cfg(target_os = "macos")]
use serde_json::Value;
use std::fs;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Command;

/// Discover Xcode DerivedData / CoreSimulator caches (`Category::Xcode`) AND
/// individual iOS CoreSimulator devices + Android AVD snapshots (`Category::Simulators`).
pub fn discover_xcode_and_simulators(
    _cfg: &Config,
    include_xcode: bool,
    include_simulators: bool,
    activity: &ActivitySnapshot,
) -> Vec<DiscoveredItem> {
    let mut items = Vec::new();
    let home = home_dir();
    let xcode_busy = activity.has_any_builder(&["xcodebuild", "Xcode"]);

    if include_xcode {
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
                        consequence: "下次 Xcode 打开项目会重新编译索引".to_string(),
                        action: ActionKind::RemovePath { path: p.clone() },
                        path: Some(p),
                        hard_protection: if xcode_busy {
                            Some("active Xcode/xcodebuild running".to_string())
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
                    label: format!("CoreSimulator 缓存: {name}"),
                    consequence: "下次启动 iOS 模拟器时自动重建".to_string(),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection: if xcode_busy {
                        Some("active Xcode/xcodebuild running".to_string())
                    } else {
                        None
                    },
                    skip_min_age: false,
                    default_selected: true,
                    note: None,
                });
            }
        }

        // 3. ~/Library/Developer/Xcode/*DeviceSupport/* (opt-in)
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
                        label: format!("Xcode 真机符号: {name}"),
                        consequence: "重新连接对应版本真机时会自动提取".to_string(),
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
    }

    if include_simulators {
        // 4. Individual iOS CoreSimulator devices (listed per UDID, default UNCHECKED so user picks!)
        #[cfg(target_os = "macos")]
        {
            items.extend(discover_ios_simulators(&home));
        }

        // 5. Android Emulator AVD boot snapshots (`~/.android/avd/*.avd/snapshots/default_boot`)
        let avd_root = home.join(".android/avd");
        let emu_running = activity.has_any_builder(&["android-emulator"]);
        if avd_root.is_dir()
            && let Ok(rd) = fs::read_dir(&avd_root)
        {
            for entry in rd.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with(".avd") || !p.is_dir() || p.is_symlink() {
                    continue;
                }
                let snap = p.join("snapshots/default_boot");
                if snap.is_dir() && !snap.is_symlink() {
                    let avd_name = name.trim_end_matches(".avd");
                    items.push(DiscoveredItem {
                        category: Category::Simulators,
                        label: format!("Android 模拟器快照: {avd_name} (default_boot)"),
                        consequence: "清除快速启动快照；保留模拟器系统与数据，下次冷启动"
                            .to_string(),
                        action: ActionKind::RemovePath { path: snap.clone() },
                        path: Some(snap),
                        hard_protection: if emu_running {
                            Some("Android emulator currently running".to_string())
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
    }

    items
}

#[cfg(target_os = "macos")]
fn discover_ios_simulators(home: &std::path::Path) -> Vec<DiscoveredItem> {
    let mut items = Vec::new();
    let devices_root = home.join("Library/Developer/CoreSimulator/Devices");
    if !devices_root.is_dir() {
        return items;
    }

    let Ok(out) = Command::new("/usr/bin/xcrun")
        .args(["simctl", "list", "devices", "--json"])
        .output()
    else {
        return items;
    };
    if !out.status.success() {
        return items;
    }
    let Ok(val) = serde_json::from_slice::<Value>(&out.stdout) else {
        return items;
    };
    let Some(runtimes) = val.get("devices").and_then(|v| v.as_object()) else {
        return items;
    };

    for (runtime_key, list) in runtimes {
        let runtime_label = runtime_key
            .strip_prefix("com.apple.CoreSimulator.SimRuntime.")
            .unwrap_or(runtime_key)
            .replace('-', ".");
        let Some(arr) = list.as_array() else {
            continue;
        };
        for dev in arr {
            let Some(udid) = dev.get("udid").and_then(|v| v.as_str()) else {
                continue;
            };
            let name = dev
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("Simulator");
            let state = dev
                .get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("Shutdown");
            let available = dev
                .get("isAvailable")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            let dev_dir: PathBuf = devices_root.join(udid);
            if !dev_dir.is_dir() || dev_dir.is_symlink() {
                continue;
            }

            let hard_protection = if state.eq_ignore_ascii_case("Booted") {
                Some("simulator currently booted".to_string())
            } else {
                None
            };

            let status_tag = if !available { "不可用" } else { "已关机" };
            let label = format!("iOS 模拟器: {name} · {runtime_label} ({status_tag})");
            let consequence = if available {
                format!("通过 `simctl delete {udid}` 移除整台模拟器（含内部测试 App 数据）")
            } else {
                format!("不可用模拟器（可能对应旧运行时或运行时未挂载），按 UDID {udid} 删除")
            };

            items.push(DiscoveredItem {
                category: Category::Simulators,
                label,
                consequence,
                action: ActionKind::RemoveSimulatorDevice {
                    udid: udid.to_string(),
                    name: name.to_string(),
                },
                path: Some(dev_dir),
                hard_protection,
                skip_min_age: false,
                // Always opt-in: never bulk-deleted by `--all --apply` without explicit selection!
                default_selected: false,
                note: Some(format!("UDID: {udid}")),
            });
        }
    }

    items
}
