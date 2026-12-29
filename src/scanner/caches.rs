use crate::config::{Config, home_dir};
use crate::safety::ActivitySnapshot;
use crate::scanner::{ActionKind, Category, DiscoveredItem};
use std::fs;
use std::path::PathBuf;

struct CacheRule {
    rel: &'static str,
    label: &'static str,
    guard_builders: &'static [&'static str],
    default_selected: bool,
    note: Option<&'static str>,
}

const FIXED_CACHES: &[CacheRule] = &[
    CacheRule {
        rel: ".cargo/registry/cache",
        label: "Cargo registry crate cache",
        guard_builders: &["cargo", "rustc"],
        default_selected: true,
        note: Some("re-downloaded on demand by cargo"),
    },
    CacheRule {
        rel: ".cargo/registry/src",
        label: "Cargo registry unpacked sources",
        guard_builders: &["cargo", "rustc"],
        default_selected: false,
        note: Some("unpacked crate sources (used by rust-analyzer)"),
    },
    CacheRule {
        rel: ".cargo/git/checkouts",
        label: "Cargo git checkouts cache",
        guard_builders: &["cargo", "rustc"],
        default_selected: true,
        note: None,
    },
    CacheRule {
        rel: ".gradle/caches",
        label: "Global Gradle caches",
        guard_builders: &["gradle", "gradlew"],
        default_selected: true,
        note: Some("re-downloaded on next Gradle build"),
    },
    CacheRule {
        rel: ".npm/_cacache",
        label: "npm HTTP/package cache",
        guard_builders: &[],
        default_selected: true,
        note: None,
    },
    CacheRule {
        rel: ".bun/install/cache",
        label: "Bun package install cache",
        guard_builders: &[],
        default_selected: true,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/pnpm",
        label: "pnpm cache",
        guard_builders: &[],
        default_selected: true,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/org.swift.swiftpm",
        label: "SwiftPM cache",
        guard_builders: &["swiftc", "swift-build"],
        default_selected: true,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/com.apple.dt.Xcode",
        label: "Xcode app cache",
        guard_builders: &["xcodebuild"],
        default_selected: true,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/ms-playwright",
        label: "Playwright browser cache",
        guard_builders: &[],
        default_selected: false,
        note: Some("requires re-download via `npx playwright install`"),
    },
    CacheRule {
        rel: ".cache/pip",
        label: "pip cache",
        guard_builders: &[],
        default_selected: true,
        note: None,
    },
    CacheRule {
        rel: ".cache/uv",
        label: "uv Python cache",
        guard_builders: &[],
        default_selected: true,
        note: None,
    },
];

/// Discover safely regenerable developer toolchain and TaroBird application caches.
pub fn discover_caches(_cfg: &Config, activity: &ActivitySnapshot) -> Vec<DiscoveredItem> {
    let home = home_dir();
    let mut items = Vec::new();

    for rule in FIXED_CACHES {
        let p = home.join(rule.rel);
        if p.exists() && !p.is_symlink() {
            let hard_protection = if !rule.guard_builders.is_empty()
                && activity.has_any_builder(rule.guard_builders)
            {
                Some(format!(
                    "active {} build running",
                    rule.guard_builders.join("/")
                ))
            } else {
                None
            };
            items.push(DiscoveredItem {
                category: Category::Caches,
                label: rule.label.to_string(),
                action: ActionKind::RemovePath { path: p.clone() },
                path: Some(p),
                hard_protection,
                skip_min_age: true,
                default_selected: rule.default_selected,
                note: rule.note.map(ToString::to_string),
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
                hard_protection: None,
                skip_min_age: false,
                default_selected: true,
                note: None,
            });
        }
    }

    items
}
