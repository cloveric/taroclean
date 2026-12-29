use crate::config::{Config, home_dir};
use crate::safety::ActivitySnapshot;
use crate::scanner::{ActionKind, Category, DiscoveredItem};

struct CacheRule {
    rel: &'static str,
    label: &'static str,
    guard_builders: &'static [&'static str],
    heavy_opt_in: bool,
    note: Option<&'static str>,
}

const FIXED_CACHES: &[CacheRule] = &[
    CacheRule {
        rel: ".cargo/registry/cache",
        label: "Cargo registry crate cache",
        guard_builders: &["cargo", "rustc"],
        heavy_opt_in: false,
        note: Some("re-downloaded on demand by cargo"),
    },
    CacheRule {
        rel: ".cargo/registry/src",
        label: "Cargo registry unpacked sources",
        guard_builders: &["cargo", "rustc"],
        heavy_opt_in: true,
        note: Some("unpacked crate sources (used by rust-analyzer)"),
    },
    CacheRule {
        rel: ".cargo/git/checkouts",
        label: "Cargo git checkouts cache",
        guard_builders: &["cargo", "rustc"],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: ".gradle/caches",
        label: "Global Gradle caches",
        guard_builders: &["gradle", "gradlew"],
        heavy_opt_in: false,
        note: Some("re-downloaded on next Gradle build"),
    },
    CacheRule {
        rel: ".npm/_cacache",
        label: "npm HTTP/package cache",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: ".bun/install/cache",
        label: "Bun package install cache",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/pnpm",
        label: "pnpm cache",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/org.swift.swiftpm",
        label: "SwiftPM cache",
        guard_builders: &["swiftc", "swift-build"],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/com.apple.dt.Xcode",
        label: "Xcode app cache",
        guard_builders: &["xcodebuild"],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/ms-playwright",
        label: "Playwright browser cache",
        guard_builders: &[],
        heavy_opt_in: true,
        note: Some("requires re-download via `npx playwright install`"),
    },
    CacheRule {
        rel: ".cache/pip",
        label: "pip cache",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: ".cache/uv",
        label: "uv Python cache",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
];

/// Discover high-confidence, safely regenerable developer toolchain caches.
/// Skips live application runtime caches (`~/Library/Caches/com.taro*`) to avoid
/// disturbing running apps for only a few megabytes.
pub fn discover_caches(
    _cfg: &Config,
    activity: &ActivitySnapshot,
    include_heavy: bool,
) -> Vec<DiscoveredItem> {
    let home = home_dir();
    let mut items = Vec::new();

    for rule in FIXED_CACHES {
        if rule.heavy_opt_in && !include_heavy {
            continue;
        }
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
                default_selected: !rule.heavy_opt_in,
                note: rule.note.map(ToString::to_string),
            });
        }
    }

    items
}
