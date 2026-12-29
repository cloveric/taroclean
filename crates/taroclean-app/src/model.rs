use std::path::Path;
use std::process::Command;
use taroclean_core::scanner::{ActionKind, Candidate, Category};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavTab {
    Overview,
    Builds,
    Simulators,
    Updates,
    Caches,
    Snapshots,
    OptIn,
    Insights,
}

impl NavTab {
    pub const CLEANABLE_TABS: &'static [NavTab] = &[
        NavTab::Overview,
        NavTab::Builds,
        NavTab::Simulators,
        NavTab::Updates,
        NavTab::Caches,
        NavTab::Snapshots,
        NavTab::OptIn,
    ];

    pub fn title(self) -> &'static str {
        match self {
            NavTab::Overview => "总览",
            NavTab::Builds => "编译产物",
            NavTab::Simulators => "模拟器与镜像",
            NavTab::Updates => "更新与发版",
            NavTab::Caches => "下载缓存",
            NavTab::Snapshots => "本地快照",
            NavTab::OptIn => "更多可选项",
            NavTab::Insights => "磁盘大户（只读）",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            NavTab::Overview => "聚焦明显的大块可重建缓存与冗余产物，所有条目默认不勾选",
            NavTab::Builds => "Rust Cargo、Swift、Gradle、Xcode DerivedData 与 Webpack 构建缓存",
            NavTab::Simulators => "iOS CoreSimulator 设备与 Android AVD 启动快照（按个单独确认）",
            NavTab::Updates => "TaroBird 更新沙箱与历史发布打包目录（自动保留最新回滚副本）",
            NavTab::Caches => "Cargo、pip、npm、Homebrew、Clang 等全局下载与编译器缓存",
            NavTab::Snapshots => "macOS APFS 本地快照与轮转自动备份（需与文件分批单独清理）",
            NavTab::OptIn => "临时 .noindex 沙箱、陈旧 node_modules 及离线大缓存（需手动确认）",
            NavTab::Insights => "聊天附件、AI 会话记录与本地模型权重，仅供查看占用，永不删除",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            NavTab::Overview => "sparkles",
            NavTab::Builds => "hammer",
            NavTab::Simulators => "smartphone",
            NavTab::Updates => "package",
            NavTab::Caches => "archive",
            NavTab::Snapshots => "clock",
            NavTab::OptIn => "layers",
            NavTab::Insights => "eye",
        }
    }

    pub fn matches_candidate(self, c: &Candidate) -> bool {
        match self {
            NavTab::Overview => !c.category.is_opt_in(),
            NavTab::Builds => matches!(c.category, Category::Builds | Category::Xcode),
            NavTab::Simulators => c.category == Category::Simulators,
            NavTab::Updates => c.category == Category::Updates,
            NavTab::Caches => c.category == Category::Caches,
            NavTab::Snapshots => c.category == Category::Snapshots,
            NavTab::OptIn => c.category.is_opt_in() || !c.default_selected,
            NavTab::Insights => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortMode {
    SizeDesc,
    AgeDesc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteMode {
    TwoStepUndo,
    Trash,
}

/// Translate core safety protection reasons into clear, reassuring Chinese explanations.
pub fn localize_protection_reason(raw: &str) -> String {
    if raw.contains("excluded by config") {
        return "已加入你的永久排除清单".to_string();
    }
    if raw.contains("mounted volume") {
        return "内部包含已挂载磁盘卷（禁止跨设备删除）".to_string();
    }
    if raw.contains("dirty git repo") {
        return "包含未提交改动或未跟踪文件的 Git 仓库".to_string();
    }
    if raw.contains("unpushed commit") {
        return "包含尚未推送到远程的本地 Git 提交（含游离 HEAD）".to_string();
    }
    if raw.contains("external linked worktree") {
        return "有外部进行中的 Git Worktree 依赖此仓库".to_string();
    }
    if raw.contains("linked git worktree") {
        return "正在使用中的 Git Worktree 附属产物".to_string();
    }
    if raw.contains("sensitive file") {
        let detail = raw.split(':').nth(1).unwrap_or("").trim();
        return if detail.is_empty() {
            "包含敏感密钥或环境变量文件".to_string()
        } else {
            format!("包含敏感密钥/凭据文件：{detail}")
        };
    }
    if raw.contains("signed/release artifact") {
        let detail = raw.split(':').nth(1).unwrap_or("").trim();
        return if detail.is_empty() {
            "包含已签名安装包或发布产物".to_string()
        } else {
            format!("包含安装包或签名发布产物：{detail}")
        };
    }
    if raw.contains("git-tracked files") {
        return "目录内存在被 Git 跟踪的源码或依赖文件".to_string();
    }
    if raw.contains("owner hold marker") {
        return "包含活跃进程/Agent 持有锁标记（.hold / .active）".to_string();
    }
    if raw.contains("manual backup") {
        return "手动创建的数据库备份（永远保留）".to_string();
    }
    if raw.contains("simulator is currently booted") {
        return "模拟器当前正在运行中".to_string();
    }
    if raw.contains("Android emulator is currently running") {
        return "Android 模拟器正在运行中".to_string();
    }
    if raw.contains("keep_updates") {
        return "保留最新更新沙箱作为回滚副本".to_string();
    }
    if raw.contains("keep_releases") {
        return "保留最新发版产物作为对照副本".to_string();
    }
    if raw.contains("keep_backups") {
        return "保留最新自动备份副本".to_string();
    }
    if raw.contains("open file(s) by active process") {
        return "目录内有文件正被活跃进程占用打开".to_string();
    }
    if raw.contains("active shell/process cwd") {
        return "有终端或进程当前工作目录位于此处".to_string();
    }
    if raw.contains("active builder running") {
        let detail = raw.split(':').nth(1).unwrap_or("").trim();
        return format!("检测到编译工具正在运行（{detail}）");
    }
    if raw.contains("active ") && raw.contains("ago") {
        return format!("近期仍有文件变更，处于活跃保护窗口（{raw}）");
    }
    if raw.contains("owning repo has uncommitted") {
        return "所属项目仓库当前有未提交的进行中改动".to_string();
    }
    raw.to_string()
}

/// Compact human-friendly category badge label.
pub fn category_badge(cat: Category) -> &'static str {
    cat.zh_title()
}

/// Reveal a path in macOS Finder (`open -R`), falling back cleanly on other OSes.
pub fn reveal_in_finder(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("/usr/bin/open").arg("-R").arg(path).spawn();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
    }
}

/// Return a crisp, scannable 1-line human title for a candidate row and inspector header,
/// putting the meaningful project/folder name up front while full paths live in the path subtitle.
pub fn candidate_display_title(c: &Candidate) -> String {
    match &c.action {
        ActionKind::RemoveLocalSnapshot { timestamp, .. } => {
            format!("APFS 本地快照 · {timestamp}")
        }
        ActionKind::RemoveSimulatorDevice { name, .. } => {
            format!("iOS 模拟器 · {name}")
        }
        ActionKind::RemovePath { path } => {
            if let Some((prefix, _)) = c.label.split_once(": ")
                && let Some(proj) = concise_project_name(path)
            {
                let short_kind = match prefix {
                    "Rust Cargo 编译产物" => "Cargo 编译产物",
                    "SwiftPM .build" => "SwiftPM .build",
                    "Gradle 构建产物" => "Gradle 构建产物",
                    "Gradle 项目缓存" => "Gradle 缓存",
                    "Xcode DerivedData" => "Xcode DerivedData",
                    "Webpack/Remotion 缓存" => "Webpack 缓存",
                    other => other,
                };
                return format!("{proj} · {short_kind}");
            }
            c.label.clone()
        }
    }
}

/// Extract a concise human project name (1-2 meaningful segments) from a build/cache path.
fn concise_project_name(path: &Path) -> Option<String> {
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| {
            let s = c.as_os_str().to_string_lossy();
            if s.is_empty() || s == "/" {
                None
            } else {
                Some(s.into_owned())
            }
        })
        .collect();
    if parts.is_empty() {
        return None;
    }

    // Strip trailing boilerplate cache/build directory names to find the owning project
    let generic_tail = |s: &str| {
        matches!(
            s,
            "target"
                | "target.noindex"
                | ".build"
                | "build"
                | ".gradle"
                | "node_modules"
                | ".cache"
                | "webpack"
                | "rm"
                | "proj"
                | "app"
                | "android"
                | "src"
        )
    };

    let mut end = parts.len();
    while end > 1 && generic_tail(&parts[end - 1]) {
        end -= 1;
    }

    let last = &parts[end - 1];
    // Include one parent segment when the leaf is still generic (e.g. `dd`, `windows`, `run`, `0`)
    let need_parent = end >= 2
        && (last.len() <= 5
            || matches!(
                last.as_str(),
                "windows"
                    | "macos"
                    | "linux"
                    | "ios"
                    | "derived"
                    | "dd"
                    | "dd-ios"
                    | "dd-dev"
                    | "dd-rel"
            ))
        && !matches!(
            parts[end - 2].as_str(),
            "work" | "gh" | "dev-cache" | "workspace" | "Users" | "Caches"
        );

    if need_parent {
        Some(format!("{}/{}", parts[end - 2], last))
    } else {
        Some(last.clone())
    }
}
