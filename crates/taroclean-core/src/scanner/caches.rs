use crate::config::{Config, home_dir};
use crate::safety::ActivitySnapshot;
use crate::scanner::{ActionKind, Category, DiscoveredItem};
#[cfg(target_os = "macos")]
use std::fs;
#[cfg(target_os = "macos")]
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Command;

struct CacheRule {
    rel: &'static str,
    label: &'static str,
    consequence: &'static str,
    guard_builders: &'static [&'static str],
    heavy_opt_in: bool,
    note: Option<&'static str>,
}

const FIXED_CACHES: &[CacheRule] = &[
    CacheRule {
        rel: ".cargo/registry/cache",
        label: "Cargo Crate 下载缓存",
        consequence: "下次拉取依赖时按需重新下载",
        guard_builders: &["cargo", "rustc"],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: ".cargo/registry/src",
        label: "Cargo 解压源码缓存",
        consequence: "rust-analyzer 跳转源码与离线编译会重新解压",
        guard_builders: &["cargo", "rustc"],
        heavy_opt_in: true,
        note: Some("unpacked crate sources (used by rust-analyzer)"),
    },
    CacheRule {
        rel: ".cargo/git/checkouts",
        label: "Cargo Git 依赖检出缓存",
        consequence: "下次编译 git 依赖时重新拉取",
        guard_builders: &["cargo", "rustc"],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: ".gradle/caches",
        label: "全局 Gradle 缓存",
        consequence: "下次 Android/Gradle 构建时重新下载依赖",
        guard_builders: &["gradle", "gradlew"],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: ".npm/_cacache",
        label: "npm 下载缓存",
        consequence: "包管理器 HTTP 缓存，按需重新下载",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: ".bun/install/cache",
        label: "Bun 包下载缓存",
        consequence: "下次 `bun install` 时按需下载",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/pnpm",
        label: "pnpm 缓存",
        consequence: "下次 `pnpm install` 时按需下载",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/org.swift.swiftpm",
        label: "SwiftPM 下载缓存",
        consequence: "下次解析 Swift 包依赖时按需下载",
        guard_builders: &["swiftc", "swift-build", "Xcode", "xcodebuild"],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/com.apple.dt.Xcode",
        label: "Xcode 应用缓存",
        consequence: "Xcode 运行缓存，下次启动自动重建",
        guard_builders: &["xcodebuild", "Xcode"],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/pip",
        label: "pip 下载缓存 (macOS)",
        consequence: "Python wheel 下载缓存，按需重新拉取",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: ".cache/pip",
        label: "pip 下载缓存",
        consequence: "Python wheel 下载缓存，按需重新拉取",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: ".cache/uv",
        label: "uv Python 缓存",
        consequence: "下次 `uv` 安装包时按需重新下载",
        guard_builders: &[],
        heavy_opt_in: false,
        note: None,
    },
    CacheRule {
        rel: "Library/Caches/cargo-xwin",
        label: "cargo-xwin Windows SDK 缓存",
        consequence: "跨平台编译 Windows 时需重新下载 MSVC SDK（约 1 GB）",
        guard_builders: &["cargo", "rustc"],
        heavy_opt_in: true,
        note: Some("re-downloaded on next Windows cross-compile"),
    },
    CacheRule {
        rel: "Library/Caches/ms-playwright",
        label: "Playwright 浏览器内核缓存",
        consequence: "删除后需执行 `npx playwright install` 重新下载",
        guard_builders: &[],
        heavy_opt_in: true,
        note: Some("requires `npx playwright install`"),
    },
];

/// Discover high-confidence, safely regenerable developer toolchain & temp build caches.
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
                consequence: rule.consequence.to_string(),
                action: ActionKind::RemovePath { path: p.clone() },
                path: Some(p),
                hard_protection,
                skip_min_age: true,
                default_selected: !rule.heavy_opt_in,
                note: rule.note.map(ToString::to_string),
            });
        }
    }

    // macOS Darwin user cache `clang` (ModuleCache, often 1.5–3 GiB)
    #[cfg(target_os = "macos")]
    {
        if let Some(cache_dir) = darwin_confstr_dir("DARWIN_USER_CACHE_DIR") {
            let clang_cache = cache_dir.join("clang");
            if clang_cache.is_dir() && !clang_cache.is_symlink() {
                let busy = activity.has_any_builder(&[
                    "clang",
                    "swiftc",
                    "swift-frontend",
                    "xcodebuild",
                    "Xcode",
                    "cargo",
                    "rustc",
                ]);
                items.push(DiscoveredItem {
                    category: Category::Caches,
                    label: "系统 Clang 模块缓存".to_string(),
                    consequence: "macOS Clang/Swift 预编译头缓存，下次编译自动重建".to_string(),
                    action: ActionKind::RemovePath {
                        path: clang_cache.clone(),
                    },
                    path: Some(clang_cache),
                    hard_protection: if busy {
                        Some("active C/Swift/Xcode/Rust compiler running".to_string())
                    } else {
                        None
                    },
                    skip_min_age: false,
                    default_selected: true,
                    note: None,
                });
            }
        }

        // $TMPDIR/*-ipa-* / ipa-* temporary IPA export staging directories
        if let Some(tmp_dir) = darwin_confstr_dir("DARWIN_USER_TEMP_DIR")
            && let Ok(rd) = fs::read_dir(&tmp_dir)
        {
            for entry in rd.flatten() {
                let p = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                let lower = name.to_ascii_lowercase();
                let is_ipa_tmp = lower.starts_with("ipa-") || lower.contains("-ipa-");
                if !is_ipa_tmp || !p.is_dir() || p.is_symlink() {
                    continue;
                }
                items.push(DiscoveredItem {
                    category: Category::Caches,
                    label: format!("临时 IPA 打包目录: {name}"),
                    consequence: "临时导出包暂存目录；确认已上传后可清理".to_string(),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection: None,
                    skip_min_age: false,
                    default_selected: false,
                    note: None,
                });
            }
        }
    }

    items
}

#[cfg(target_os = "macos")]
fn darwin_confstr_dir(key: &str) -> Option<PathBuf> {
    let out = Command::new("/usr/bin/getconf").arg(key).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}
