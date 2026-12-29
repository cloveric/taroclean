use crate::config::Config;
use crate::format::shorten_home;
use crate::safety::ActivitySnapshot;
use crate::scanner::tarobird::bot_workspaces;
use crate::scanner::{ActionKind, Category, DiscoveredItem};
use std::fs;
use std::path::{Path, PathBuf};

const SKIP_DESCENT: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".Trash",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    "Pods",
];

const GRADLE_OUTPUT_MARKERS: &[&str] = &[
    "intermediates",
    "outputs",
    "generated",
    "tmp",
    "classes",
    "kotlin",
    "libs",
    "reports",
    ".transforms",
];

/// Discover Rust Cargo target dirs (including non-standard names via `.rustc_info.json`!),
/// Swift `.build/`, Android Gradle `build`/`.gradle`, custom Xcode `-derivedDataPath`,
/// Webpack/Remotion `node_modules/.cache/webpack`, and opt-in `node_modules/`.
pub fn discover_builds(
    cfg: &Config,
    include_builds: bool,
    include_node: bool,
    activity: &ActivitySnapshot,
) -> Vec<DiscoveredItem> {
    let mut roots: Vec<PathBuf> = cfg.dev_roots.clone();
    for ws in bot_workspaces(cfg) {
        if !roots.contains(&ws) {
            roots.push(ws);
        }
    }

    let mut out = Vec::new();
    for root in roots {
        if root.is_dir() {
            walk_dir(
                &root,
                0,
                cfg.max_depth,
                include_builds,
                include_node,
                activity,
                &mut out,
            );
        }
    }
    out
}

fn walk_dir(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    include_builds: bool,
    include_node: bool,
    activity: &ActivitySnapshot,
    out: &mut Vec<DiscoveredItem>,
) {
    if depth > max_depth {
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
        let name = entry.file_name().to_string_lossy().to_string();

        if SKIP_DESCENT.contains(&name.as_str()) {
            continue;
        }

        // 1. Rust Cargo target directories — detected by Cargo markers regardless of folder name!
        //    (Catches `target`, `target.noindex`, `*-target.noindex`, `target-dump`, `win-224`, etc.)
        if is_cargo_target_dir(&p, dir, &name) {
            if include_builds {
                out.push(DiscoveredItem {
                    category: Category::Builds,
                    label: format!("Rust Cargo 编译产物: {}", shorten_home(&p)),
                    consequence: "下次 `cargo build` 会重新编译，首次构建会稍慢".to_string(),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection: None,
                    skip_min_age: false,
                    default_selected: true,
                    note: None,
                });
            }
            continue;
        }

        // 2. SwiftPM `.build` (verified by sibling `Package.swift`)
        if name == ".build" && dir.join("Package.swift").is_file() {
            if include_builds {
                out.push(DiscoveredItem {
                    category: Category::Builds,
                    label: format!("SwiftPM .build: {}", shorten_home(&p)),
                    consequence: "下次 `swift build` 会自动重建".to_string(),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection: None,
                    skip_min_age: false,
                    default_selected: true,
                    note: None,
                });
            }
            continue;
        }

        // 3. Android / Gradle `.gradle` inside a project
        if name == ".gradle" && is_gradle_dir(dir) {
            if include_builds {
                let hard_protection = if activity.has_any_builder(&["gradle", "gradlew"]) {
                    Some("active GradleDaemon/gradle build running".to_string())
                } else {
                    None
                };
                out.push(DiscoveredItem {
                    category: Category::Builds,
                    label: format!("Gradle 项目缓存: {}", shorten_home(&p)),
                    consequence: "下次 Gradle 构建时自动重新生成".to_string(),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection,
                    skip_min_age: false,
                    default_selected: true,
                    note: None,
                });
            }
            continue;
        }

        // 4. Android / Gradle `build` directory (verified by BOTH sibling gradle config AND output markers)
        if name == "build" && is_gradle_dir(dir) && is_verified_gradle_output(&p) {
            if include_builds {
                let hard_protection = if activity.has_any_builder(&["gradle", "gradlew"]) {
                    Some("active GradleDaemon/gradle build running".to_string())
                } else {
                    None
                };
                out.push(DiscoveredItem {
                    category: Category::Builds,
                    label: format!("Gradle 构建产物: {}", shorten_home(&p)),
                    consequence: "下次 Android/Gradle 构建时自动重建".to_string(),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection,
                    skip_min_age: false,
                    default_selected: true,
                    note: None,
                });
            }
            continue;
        }

        // 5. Custom Xcode `-derivedDataPath` directories (e.g. `dd-ios`, `DerivedData`)
        if is_xcode_derived_data_dir(&p) {
            if include_builds {
                let hard_protection = if activity.has_any_builder(&["xcodebuild", "Xcode"]) {
                    Some("active Xcode/xcodebuild running".to_string())
                } else {
                    None
                };
                out.push(DiscoveredItem {
                    category: Category::Builds,
                    label: format!("Xcode DerivedData: {}", shorten_home(&p)),
                    consequence: "下次 Xcode 编译会重新索引和构建".to_string(),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection,
                    skip_min_age: false,
                    default_selected: true,
                    note: None,
                });
            }
            continue;
        }

        // 6. Node `node_modules` AND its inner `node_modules/.cache/webpack` (Remotion / bundler cache!)
        if name == "node_modules" {
            if include_builds {
                // Discover safe inner bundler caches WITHOUT deleting `node_modules` itself!
                let wp_cache = p.join(".cache/webpack");
                if wp_cache.is_dir() && !wp_cache.is_symlink() {
                    out.push(DiscoveredItem {
                        category: Category::Builds,
                        label: format!("Webpack/Remotion 缓存: {}", shorten_home(&wp_cache)),
                        consequence: "打包器编译缓存；保留 node_modules，下次打包略慢几秒"
                            .to_string(),
                        action: ActionKind::RemovePath {
                            path: wp_cache.clone(),
                        },
                        path: Some(wp_cache),
                        hard_protection: None,
                        skip_min_age: false,
                        default_selected: true,
                        note: None,
                    });
                }
            }
            if include_node && dir.join("package.json").is_file() {
                out.push(DiscoveredItem {
                    category: Category::Node,
                    label: format!("node_modules: {}", shorten_home(&p)),
                    consequence: "删除后需执行 npm/pnpm/bun install 恢复".to_string(),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection: None,
                    skip_min_age: false,
                    default_selected: false,
                    note: Some("restore via npm/pnpm/bun install".to_string()),
                });
            }
            // Never recurse deeply inside node_modules.
            continue;
        }

        if name.ends_with(".app")
            || name.ends_with(".xcarchive")
            || name.ends_with(".framework")
            || name.ends_with(".xcodeproj")
            || name.ends_with(".xcworkspace")
        {
            continue;
        }

        walk_dir(
            &p,
            depth + 1,
            max_depth,
            include_builds,
            include_node,
            activity,
            out,
        );
    }
}

fn is_cargo_target_dir(dir: &Path, parent: &Path, name: &str) -> bool {
    // Explicit Cargo signature works for ANY directory name (e.g. `target-dump`, `win-224`, etc.)
    if dir.join(".rustc_info.json").is_file()
        && (dir.join("CACHEDIR.TAG").is_file()
            || dir.join(".cargo-lock").exists()
            || dir.join("debug").is_dir()
            || dir.join("release").is_dir())
    {
        return true;
    }
    if (name == "target" || name == "target.noindex" || name.ends_with("-target.noindex"))
        && (dir.join("CACHEDIR.TAG").is_file()
            || dir.join(".cargo-lock").exists()
            || (parent.join("Cargo.toml").is_file()
                && (dir.join("debug").is_dir()
                    || dir.join("release").is_dir()
                    || dir.join("doc").is_dir())))
    {
        return true;
    }
    false
}

fn is_gradle_dir(parent: &Path) -> bool {
    parent.join("build.gradle").is_file()
        || parent.join("build.gradle.kts").is_file()
        || parent.join("settings.gradle").is_file()
        || parent.join("settings.gradle.kts").is_file()
}

fn is_verified_gradle_output(build_dir: &Path) -> bool {
    GRADLE_OUTPUT_MARKERS
        .iter()
        .any(|marker| build_dir.join(marker).exists())
}

fn is_xcode_derived_data_dir(dir: &Path) -> bool {
    dir.join("Build").is_dir()
        && (dir.join("ModuleCache.noindex").is_dir()
            || dir.join("SDKStatCaches.noindex").is_dir()
            || dir.join("CompilationCache.noindex").is_dir()
            || dir.join("Build/Intermediates.noindex").is_dir())
}
