use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Directories to recursively search for build artifacts (Cargo, Swift, Gradle, Xcode DerivedData, webpack, node_modules).
    pub dev_roots: Vec<PathBuf>,
    /// Directories containing `.noindex` or temporary dev scratch folders (e.g. `~/dev-cache`).
    pub scratch_roots: Vec<PathBuf>,
    /// TaroBird update sandbox root (default: `~/tarobird-update.noindex`).
    pub tarobird_update_root: Option<PathBuf>,
    /// TaroBird release staging root (default: `~/Library/Application Support/TaroBirdRelease.noindex`).
    pub tarobird_release_root: Option<PathBuf>,
    /// TaroBird maintenance cache root (default: `~/Library/Caches/tarobird-mbp-maintenance.noindex`).
    pub tarobird_maintenance_root: Option<PathBuf>,
    /// TaroBird host data root (default: `~/Library/Application Support/com.tarocub.client/host`).
    pub tarobird_host_root: Option<PathBuf>,
    /// Paths that taroclean must never touch — checked bidirectionally (both children AND parents of excluded paths are protected!).
    pub exclude_paths: Vec<PathBuf>,
    /// Minimum age before an item is eligible for cleanup (e.g. "24h", "6h", "0").
    pub min_age: String,
    /// Focus on obvious large targets; skip tiny items below this threshold (e.g. "100M", "50M", "0").
    pub min_size: String,
    /// Number of newest TaroBird update sandboxes to retain as rollback safety copies.
    pub keep_updates: usize,
    /// Number of newest TaroBird host SQLite auto-backups to retain.
    pub keep_backups: usize,
    /// Number of newest TaroBird release distribution folders to retain.
    pub keep_releases: usize,
    /// Maximum recursion depth when discovering build directories under `dev_roots`.
    pub max_depth: usize,
}

impl Default for Config {
    fn default() -> Self {
        let home = home_dir();
        let mut dev_roots = Vec::new();
        for rel in ["work", "projects", "dev", "src", "dev-cache"] {
            let p = home.join(rel);
            if p.is_dir() {
                dev_roots.push(p);
            }
        }

        let mut scratch_roots = Vec::new();
        let dev_cache = home.join("dev-cache");
        if dev_cache.is_dir() {
            scratch_roots.push(dev_cache);
        }

        Self {
            dev_roots,
            scratch_roots,
            tarobird_update_root: Some(home.join("tarobird-update.noindex")),
            tarobird_release_root: Some(
                home.join("Library/Application Support/TaroBirdRelease.noindex"),
            ),
            tarobird_maintenance_root: Some(
                home.join("Library/Caches/tarobird-mbp-maintenance.noindex"),
            ),
            tarobird_host_root: Some(
                home.join("Library/Application Support/com.tarocub.client/host"),
            ),
            exclude_paths: Vec::new(),
            min_age: "24h".to_string(),
            min_size: "100M".to_string(),
            keep_updates: 1,
            keep_backups: 2,
            keep_releases: 1,
            max_depth: 5,
        }
    }
}

impl Config {
    pub fn config_path() -> PathBuf {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("taroclean/config.toml");
        }
        home_dir().join(".config/taroclean/config.toml")
    }

    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        if !path.is_file() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read config at {}", path.display()))?;
        let mut cfg: Config = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML config at {}", path.display()))?;
        cfg.expand_all();
        Ok(cfg)
    }

    pub fn write_default(force: bool) -> Result<PathBuf> {
        let path = Self::config_path();
        if path.exists() && !force {
            anyhow::bail!(
                "config already exists at {} (pass --force to overwrite)",
                path.display()
            );
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = Self::default_template();
        std::fs::write(&path, content)?;
        Ok(path)
    }

    pub fn default_template() -> String {
        r#"# taroclean configuration
# Paths support leading `~` expansion.

# Directories to scan for Rust/Swift/Gradle/Xcode/webpack build caches
dev_roots = ["~/work", "~/projects", "~/dev-cache"]

# Directories to scan for stale *.noindex scratch sandboxes (opt-in only)
scratch_roots = ["~/dev-cache"]

# TaroBird lifecycle & staging roots
tarobird_update_root = "~/tarobird-update.noindex"
tarobird_release_root = "~/Library/Application Support/TaroBirdRelease.noindex"
tarobird_maintenance_root = "~/Library/Caches/tarobird-mbp-maintenance.noindex"
tarobird_host_root = "~/Library/Application Support/com.tarocub.client/host"

# Paths that taroclean will never delete (checked bidirectionally: protects both
# descendants AND ancestor directories containing an excluded path!)
exclude_paths = []

# Protect items modified/created more recently than this duration (e.g. "24h", "7d", "0")
min_age = "24h"

# Focus on obvious large targets; skip tiny items below this size (e.g. "100M", "50M", "0")
min_size = "100M"

# Retain newest rollback copies / backups / releases
keep_updates = 1
keep_backups = 2
keep_releases = 1

# Maximum directory recursion depth when searching build targets under dev_roots
max_depth = 5
"#
        .to_string()
    }

    fn expand_all(&mut self) {
        self.dev_roots = self.dev_roots.iter().map(|p| expand_tilde(p)).collect();
        self.scratch_roots = self.scratch_roots.iter().map(|p| expand_tilde(p)).collect();
        self.exclude_paths = self.exclude_paths.iter().map(|p| expand_tilde(p)).collect();
        self.tarobird_update_root = self.tarobird_update_root.as_ref().map(|p| expand_tilde(p));
        self.tarobird_release_root = self.tarobird_release_root.as_ref().map(|p| expand_tilde(p));
        self.tarobird_maintenance_root = self
            .tarobird_maintenance_root
            .as_ref()
            .map(|p| expand_tilde(p));
        self.tarobird_host_root = self.tarobird_host_root.as_ref().map(|p| expand_tilde(p));
    }

    /// Returns `Some(excluded_path)` if `path` matches, is inside, OR CONTAINS any excluded path.
    /// Bidirectional check guarantees excluding `box/keep` also blocks deleting `box`!
    pub fn matching_exclude(&self, path: &Path) -> Option<PathBuf> {
        let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        for ex in &self.exclude_paths {
            let ex_expanded = expand_tilde(ex);
            let ex_canon =
                std::fs::canonicalize(&ex_expanded).unwrap_or_else(|_| ex_expanded.clone());
            if path == ex_expanded
                || path.starts_with(&ex_expanded)
                || ex_expanded.starts_with(path)
                || canon == ex_canon
                || canon.starts_with(&ex_canon)
                || ex_canon.starts_with(&canon)
            {
                return Some(ex_canon);
            }
        }
        None
    }

    pub fn is_excluded(&self, path: &Path) -> bool {
        self.matching_exclude(path).is_some()
    }

    /// Permanently add a path to `exclude_paths` and persist `~/.config/taroclean/config.toml`.
    pub fn add_exclude(&mut self, path: &Path) -> Result<PathBuf> {
        let expanded = expand_tilde(path);
        let canon = std::fs::canonicalize(&expanded).unwrap_or(expanded);
        if !self.exclude_paths.iter().any(|p| p == &canon) {
            self.exclude_paths.push(canon);
        }
        let cfg_path = Self::config_path();
        if let Some(parent) = cfg_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let serialized = toml::to_string_pretty(self)?;
        std::fs::write(&cfg_path, serialized)?;
        Ok(cfg_path)
    }
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn expand_tilde(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s == "~" {
        return home_dir();
    }
    if let Some(rest) = s.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    path.to_path_buf()
}
