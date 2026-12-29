use crate::config::{Config, home_dir};
use crate::scanner::{ActionKind, Category, DiscoveredItem};
use std::fs;
use std::path::PathBuf;

/// Discover safely regenerable developer toolchain and TaroBird application caches.
pub fn discover_caches(_cfg: &Config) -> Vec<DiscoveredItem> {
    let home = home_dir();
    let mut items = Vec::new();

    let fixed_targets: &[(&str, &str)] = &[
        (".cargo/registry/cache", "Cargo registry crate cache"),
        (".cargo/registry/src", "Cargo registry unpacked sources"),
        (".cargo/git/checkouts", "Cargo git checkouts cache"),
        (".gradle/caches", "Global Gradle caches"),
        (".npm/_cacache", "npm HTTP/package cache"),
        (".bun/install/cache", "Bun package install cache"),
        ("Library/Caches/pnpm", "pnpm cache"),
        ("Library/Caches/org.swift.swiftpm", "SwiftPM cache"),
        ("Library/Caches/com.apple.dt.Xcode", "Xcode app cache"),
        ("Library/Caches/ms-playwright", "Playwright browser cache"),
        (".cache/pip", "pip cache"),
        (".cache/uv", "uv Python cache"),
    ];

    for &(rel, label) in fixed_targets {
        let p = home.join(rel);
        if p.exists() && !p.is_symlink() {
            items.push(DiscoveredItem {
                category: Category::Caches,
                label: label.to_string(),
                action: ActionKind::RemovePath { path: p.clone() },
                path: Some(p),
                protection: None,
                skip_min_age: true,
            });
        }
    }

    // TaroBird / TaroCub macOS application caches under ~/Library/Caches/com.taro*
    let lib_caches = home.join("Library/Caches");
    if lib_caches.is_dir()
        && let Ok(rd) = fs::read_dir(&lib_caches)
    {
        for entry in rd.flatten() {
            let p: PathBuf = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let lower = name.to_ascii_lowercase();
            if !(lower.starts_with("com.tarobird.")
                || lower.starts_with("com.tarocub.")
                || lower.starts_with("com.tarobot."))
            {
                continue;
            }
            if p.is_symlink() || !p.is_dir() {
                continue;
            }
            items.push(DiscoveredItem {
                category: Category::Caches,
                label: format!("TaroBird app cache: {name}"),
                action: ActionKind::RemovePath { path: p.clone() },
                path: Some(p),
                protection: None,
                skip_min_age: false,
            });
        }
    }

    items
}
