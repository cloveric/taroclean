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

/// Discover Rust `target/`, Swift `.build/`, Android Gradle `build`/`.gradle`,
/// custom Xcode `-derivedDataPath`, and `node_modules/`.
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

        // 1. Rust Cargo targets: `target`, `target.noindex`, or `*-target.noindex`
        if (name == "target" || name == "target.noindex" || name.ends_with("-target.noindex"))
            && is_cargo_target_dir(&p, dir)
        {
            if include_builds {
                out.push(DiscoveredItem {
                    category: Category::Builds,
                    label: format!("Rust target: {}", shorten_home(&p)),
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
                    label: format!("Swift .build: {}", shorten_home(&p)),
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

        // 3. Android / Gradle `.gradle` inside a project (verified by gradle marker)
        if name == ".gradle" && is_gradle_dir(dir) {
            if include_builds {
                let hard_protection = if activity.has_any_builder(&["gradle", "gradlew"]) {
                    Some("active gradle build running".to_string())
                } else {
                    None
                };
                out.push(DiscoveredItem {
                    category: Category::Builds,
                    label: format!("Gradle cache: {}", shorten_home(&p)),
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

        // 4. Android / Gradle `build` directory (verified by BOTH sibling gradle config AND Gradle output markers)
        if name == "build" && is_gradle_dir(dir) && is_verified_gradle_output(&p) {
            if include_builds {
                let hard_protection = if activity.has_any_builder(&["gradle", "gradlew"]) {
                    Some("active gradle build running".to_string())
                } else {
                    None
                };
                out.push(DiscoveredItem {
                    category: Category::Builds,
                    label: format!("Gradle build: {}", shorten_home(&p)),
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
                let hard_protection = if activity.has_any_builder(&["xcodebuild"]) {
                    Some("active xcodebuild running".to_string())
                } else {
                    None
                };
                out.push(DiscoveredItem {
                    category: Category::Builds,
                    label: format!("Xcode DerivedData: {}", shorten_home(&p)),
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

        // 6. Node `node_modules` (verified by sibling `package.json`)
        if name == "node_modules" {
            if include_node && dir.join("package.json").is_file() {
                out.push(DiscoveredItem {
                    category: Category::Node,
                    label: format!("node_modules: {}", shorten_home(&p)),
                    action: ActionKind::RemovePath { path: p.clone() },
                    path: Some(p),
                    hard_protection: None,
                    skip_min_age: false,
                    default_selected: false,
                    note: Some("restore via npm/pnpm/bun install".to_string()),
                });
            }
            // Never recurse inside node_modules.
            continue;
        }

        // Don't descend into .app / .xcarchive / .framework bundles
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

fn is_cargo_target_dir(target_dir: &Path, parent: &Path) -> bool {
    if target_dir.join(".rustc_info.json").is_file()
        || target_dir.join("CACHEDIR.TAG").is_file()
        || target_dir.join(".cargo-lock").exists()
    {
        return true;
    }
    if parent.join("Cargo.toml").is_file()
        && (target_dir.join("debug").is_dir()
            || target_dir.join("release").is_dir()
            || target_dir.join("doc").is_dir())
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
