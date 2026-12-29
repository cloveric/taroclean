use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::Serialize;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_FACT_LIST: usize = 32;

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct SpaceStats {
    /// Sum of allocated block bytes (`st_blocks * 512`) across all walked files, like `du`.
    pub apparent_bytes: u64,
    /// Bytes guaranteed to be freed if the entire walked set is deleted together
    /// (accounting for APFS copy-on-write clones and hardlinks).
    pub reclaimable_bytes: u64,
    /// Allocated bytes shared with files outside the walked set (clones or hardlinks
    /// that survive deletion, plus partially diverged APFS extents).
    pub shared_bytes: u64,
    /// Regular files inspected.
    pub file_count: u64,
    /// Metadata/getattrlist read failures (e.g. permission denied or vanished file).
    pub read_errors: u64,
    /// Newest activity timestamp `max(mtime, ctime)` (Unix seconds) observed across the entire tree.
    pub newest_activity_secs: Option<u64>,
}

/// Safety-relevant facts collected in a single pass during the APFS tree walk (zero extra I/O).
#[derive(Debug, Clone, Default, Serialize)]
pub struct TreeFacts {
    /// True if any nested directory/entry lives on a different device (`st_dev != root_dev`), i.e. a mountpoint.
    pub has_mountpoint: bool,
    /// True if `OWNER-HOLD.json` was seen anywhere inside the walked tree.
    pub has_owner_hold: bool,
    /// True if `activation.json` or `activation-job.json` was seen inside the tree.
    pub activation_dirs: Vec<PathBuf>,
    /// Any directory containing a `.git` file or directory at ANY depth.
    pub git_repos: Vec<PathBuf>,
    /// Sensitive credential/secret files found inside (e.g. `.env`, `*.jks`, `*.keystore`, `*.p12`, `*.p8`).
    pub secret_files: Vec<String>,
    /// Signed/distributable release artifacts found inside (`.dmg`, `.pkg`, `.ipa`, `.aab`, `.apk`, `.xcarchive`, `.dSYM`, `mapping.txt`).
    pub release_artifacts: Vec<String>,
}

impl TreeFacts {
    pub fn merge(&mut self, other: &TreeFacts) {
        self.has_mountpoint |= other.has_mountpoint;
        self.has_owner_hold |= other.has_owner_hold;
        for d in &other.activation_dirs {
            if self.activation_dirs.len() < MAX_FACT_LIST && !self.activation_dirs.contains(d) {
                self.activation_dirs.push(d.clone());
            }
        }
        for r in &other.git_repos {
            if self.git_repos.len() < MAX_FACT_LIST && !self.git_repos.contains(r) {
                self.git_repos.push(r.clone());
            }
        }
        for s in &other.secret_files {
            if self.secret_files.len() < MAX_FACT_LIST && !self.secret_files.contains(s) {
                self.secret_files.push(s.clone());
            }
        }
        for a in &other.release_artifacts {
            if self.release_artifacts.len() < MAX_FACT_LIST && !self.release_artifacts.contains(a) {
                self.release_artifacts.push(a.clone());
            }
        }
    }

    fn observe_entry(&mut self, path: &Path, is_dir: bool) {
        let Some(name_os) = path.file_name() else {
            return;
        };
        let name = name_os.to_string_lossy();
        let lower = name.to_ascii_lowercase();

        if name == ".git" {
            if let Some(parent) = path.parent()
                && self.git_repos.len() < MAX_FACT_LIST
                && !self.git_repos.iter().any(|p| p == parent)
            {
                self.git_repos.push(parent.to_path_buf());
            }
            return;
        }
        if name == "OWNER-HOLD.json" {
            self.has_owner_hold = true;
            return;
        }
        if name == "activation.json" || name == "activation-job.json" {
            if let Some(parent) = path.parent()
                && self.activation_dirs.len() < MAX_FACT_LIST
                && !self.activation_dirs.iter().any(|p| p == parent)
            {
                self.activation_dirs.push(parent.to_path_buf());
            }
            return;
        }

        if is_dir {
            if (lower.ends_with(".xcarchive") || lower.ends_with(".dsym"))
                && self.release_artifacts.len() < MAX_FACT_LIST
            {
                self.release_artifacts.push(name.into_owned());
            }
            return;
        }

        // File checks: secrets & release artifacts
        if is_secret_filename(&lower) && self.secret_files.len() < MAX_FACT_LIST {
            self.secret_files.push(name.to_string());
        }
        if is_release_artifact_filename(&lower) && self.release_artifacts.len() < MAX_FACT_LIST {
            self.release_artifacts.push(name.to_string());
        }
    }
}

fn is_secret_filename(lower: &str) -> bool {
    matches!(
        lower,
        ".env"
            | ".env.local"
            | ".env.production"
            | ".env.prod"
            | ".env.secret"
            | "id_rsa"
            | "id_ed25519"
            | "id_ecdsa"
    ) || lower.ends_with(".jks")
        || lower.ends_with(".keystore")
        || lower.ends_with(".p12")
        || lower.ends_with(".p8")
        || lower.ends_with(".mobileprovision")
}

fn is_release_artifact_filename(lower: &str) -> bool {
    lower.ends_with(".dmg")
        || lower.ends_with(".pkg")
        || lower.ends_with(".ipa")
        || lower.ends_with(".aab")
        || lower.ends_with(".apk")
        || lower == "mapping.txt"
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct VolumeSpace {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub used_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct HardlinkEntry {
    alloc: u64,
    nlink: u32,
    seen: u32,
    apfs_known: bool,
    priv_size: u64,
    clone_id: u64,
    clone_refcnt: u32,
}

#[derive(Debug, Clone, Copy)]
struct CloneEntry {
    max_shared: u64,
    priv_sum: u64,
    refcnt: u32,
    seen: u32,
}

/// Exact clone- and hardlink-aware disk space accumulator with single-pass safety facts.
#[derive(Debug, Clone, Default)]
pub struct SpaceAccumulator {
    apparent_bytes: u64,
    file_count: u64,
    read_errors: u64,
    direct_reclaimable: u64,
    direct_shared: u64,
    newest_activity: Option<SystemTime>,
    facts: TreeFacts,
    hardlinks: FxHashMap<(u64, u64), HardlinkEntry>,
    clones: FxHashMap<(u64, u64), CloneEntry>,
}

impl SpaceAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn newest_activity(&self) -> Option<SystemTime> {
        self.newest_activity
    }

    pub fn facts(&self) -> &TreeFacts {
        &self.facts
    }

    /// Return the set of APFS clone group IDs `(dev, cid)` that appear inside this accumulator
    /// and still have external references (`seen < refcnt`). Used for Clone Family grouping!
    pub fn external_clone_keys(&self) -> Vec<(u64, u64)> {
        let mut out = Vec::new();
        for (&k, &c) in &self.clones {
            if c.seen < c.refcnt && c.max_shared > 0 {
                out.push(k);
            }
        }
        out
    }

    #[inline]
    fn observe_time(&mut self, t: SystemTime) {
        match self.newest_activity {
            Some(cur) if cur >= t => {}
            _ => self.newest_activity = Some(t),
        }
    }

    #[inline]
    fn observe_meta_times(&mut self, meta: &std::fs::Metadata) {
        if let Ok(m) = meta.modified() {
            self.observe_time(m);
        }
        // Include ctime so `cp -p` / `rsync -a` preserving old mtime cannot bypass age guards!
        let csec = meta.ctime();
        if csec > 0 {
            let cnsec = meta.ctime_nsec().clamp(0, 999_999_999) as u32;
            let ct = UNIX_EPOCH + Duration::new(csec as u64, cnsec);
            self.observe_time(ct);
        }
    }

    #[inline]
    fn record_unlinked_inode(
        &mut self,
        dev: u64,
        alloc: u64,
        apfs_known: bool,
        priv_size: u64,
        clone_id: u64,
        clone_refcnt: u32,
    ) {
        if !apfs_known {
            self.direct_reclaimable = self.direct_reclaimable.saturating_add(alloc);
            return;
        }

        if clone_refcnt > 1 && clone_id != 0 {
            let shared_part = alloc.saturating_sub(priv_size);
            let entry = self
                .clones
                .entry((dev, clone_id))
                .or_insert_with(|| CloneEntry {
                    max_shared: shared_part,
                    priv_sum: 0,
                    refcnt: clone_refcnt,
                    seen: 0,
                });
            if shared_part > entry.max_shared {
                entry.max_shared = shared_part;
            }
            if clone_refcnt > entry.refcnt {
                entry.refcnt = clone_refcnt;
            }
            entry.priv_sum = entry.priv_sum.saturating_add(priv_size);
            entry.seen = entry.seen.saturating_add(1);
        } else {
            let effective_priv = priv_size.min(alloc);
            self.direct_reclaimable = self.direct_reclaimable.saturating_add(effective_priv);
            let diverged_shared = alloc.saturating_sub(effective_priv);
            self.direct_shared = self.direct_shared.saturating_add(diverged_shared);
        }
    }

    pub fn record_file(&mut self, path: &Path, meta: &std::fs::Metadata) {
        self.observe_meta_times(meta);
        self.facts.observe_entry(path, false);
        self.file_count = self.file_count.saturating_add(1);
        let alloc = meta.blocks().saturating_mul(512);
        self.apparent_bytes = self.apparent_bytes.saturating_add(alloc);
        if alloc == 0 {
            return;
        }

        let dev = meta.dev();
        let ino = meta.ino();
        let nlink = meta.nlink().min(u32::MAX as u64) as u32;

        let (apfs_known, priv_size, clone_id, clone_refcnt) = match query_apfs_attrs(path) {
            ApfsQueryResult::Supported(attrs) => {
                (true, attrs.private_size, attrs.clone_id, attrs.clone_refcnt)
            }
            ApfsQueryResult::Unsupported => (false, alloc, 0, 1),
            ApfsQueryResult::Error => {
                self.read_errors = self.read_errors.saturating_add(1);
                return;
            }
        };

        if nlink > 1 {
            let entry = self
                .hardlinks
                .entry((dev, ino))
                .or_insert_with(|| HardlinkEntry {
                    alloc,
                    nlink,
                    seen: 0,
                    apfs_known,
                    priv_size,
                    clone_id,
                    clone_refcnt,
                });
            entry.seen = entry.seen.saturating_add(1);
            if nlink > entry.nlink {
                entry.nlink = nlink;
            }
            return;
        }

        self.record_unlinked_inode(dev, alloc, apfs_known, priv_size, clone_id, clone_refcnt);
    }

    pub fn record_error(&mut self) {
        self.read_errors = self.read_errors.saturating_add(1);
    }

    pub fn merge(&mut self, other: &SpaceAccumulator) {
        self.apparent_bytes = self.apparent_bytes.saturating_add(other.apparent_bytes);
        self.file_count = self.file_count.saturating_add(other.file_count);
        self.read_errors = self.read_errors.saturating_add(other.read_errors);
        self.direct_reclaimable = self
            .direct_reclaimable
            .saturating_add(other.direct_reclaimable);
        self.direct_shared = self.direct_shared.saturating_add(other.direct_shared);
        if let Some(t) = other.newest_activity {
            self.observe_time(t);
        }
        self.facts.merge(&other.facts);

        for (&key, &val) in &other.hardlinks {
            self.hardlinks
                .entry(key)
                .and_modify(|e| {
                    e.seen = e.seen.saturating_add(val.seen);
                    if val.nlink > e.nlink {
                        e.nlink = val.nlink;
                    }
                })
                .or_insert(val);
        }

        for (&key, &val) in &other.clones {
            self.clones
                .entry(key)
                .and_modify(|e| {
                    e.seen = e.seen.saturating_add(val.seen);
                    e.priv_sum = e.priv_sum.saturating_add(val.priv_sum);
                    if val.max_shared > e.max_shared {
                        e.max_shared = val.max_shared;
                    }
                    if val.refcnt > e.refcnt {
                        e.refcnt = val.refcnt;
                    }
                })
                .or_insert(val);
        }
    }

    pub fn finalize(&self) -> SpaceStats {
        let mut reclaimable = self.direct_reclaimable;
        let mut shared = self.direct_shared;
        let mut extra_clones: FxHashMap<(u64, u64), CloneEntry> = FxHashMap::default();

        for (&(dev, _ino), entry) in &self.hardlinks {
            if entry.seen < entry.nlink {
                shared = shared.saturating_add(entry.alloc);
                continue;
            }
            if !entry.apfs_known {
                reclaimable = reclaimable.saturating_add(entry.alloc);
            } else if entry.clone_refcnt > 1 && entry.clone_id != 0 {
                let shared_part = entry.alloc.saturating_sub(entry.priv_size);
                let c = extra_clones
                    .entry((dev, entry.clone_id))
                    .or_insert_with(|| CloneEntry {
                        max_shared: shared_part,
                        priv_sum: 0,
                        refcnt: entry.clone_refcnt,
                        seen: 0,
                    });
                if shared_part > c.max_shared {
                    c.max_shared = shared_part;
                }
                if entry.clone_refcnt > c.refcnt {
                    c.refcnt = entry.clone_refcnt;
                }
                c.priv_sum = c.priv_sum.saturating_add(entry.priv_size);
                c.seen = c.seen.saturating_add(1);
            } else {
                let effective_priv = entry.priv_size.min(entry.alloc);
                reclaimable = reclaimable.saturating_add(effective_priv);
                shared = shared.saturating_add(entry.alloc.saturating_sub(effective_priv));
            }
        }

        for (&key, &c) in &self.clones {
            let mut combined = c;
            if let Some(ex) = extra_clones.remove(&key) {
                combined.seen = combined.seen.saturating_add(ex.seen);
                combined.priv_sum = combined.priv_sum.saturating_add(ex.priv_sum);
                if ex.max_shared > combined.max_shared {
                    combined.max_shared = ex.max_shared;
                }
                if ex.refcnt > combined.refcnt {
                    combined.refcnt = ex.refcnt;
                }
            }
            if combined.seen >= combined.refcnt {
                reclaimable = reclaimable
                    .saturating_add(combined.max_shared)
                    .saturating_add(combined.priv_sum);
            } else {
                reclaimable = reclaimable.saturating_add(combined.priv_sum);
                shared = shared.saturating_add(combined.max_shared);
            }
        }

        for (_key, c) in extra_clones {
            if c.seen >= c.refcnt {
                reclaimable = reclaimable
                    .saturating_add(c.max_shared)
                    .saturating_add(c.priv_sum);
            } else {
                reclaimable = reclaimable.saturating_add(c.priv_sum);
                shared = shared.saturating_add(c.max_shared);
            }
        }

        let newest_activity_secs = self
            .newest_activity
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs());

        SpaceStats {
            apparent_bytes: self.apparent_bytes,
            reclaimable_bytes: reclaimable,
            shared_bytes: shared,
            file_count: self.file_count,
            read_errors: self.read_errors,
            newest_activity_secs,
        }
    }
}

pub fn path_identity(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

pub fn deduplicate_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut normalized: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(paths.len());
    for p in paths {
        let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        normalized.push((canon, p.clone()));
    }
    normalized.sort_by_key(|(c, _)| c.components().count());

    let mut kept_canon: Vec<PathBuf> = Vec::new();
    let mut kept_orig: Vec<PathBuf> = Vec::new();
    for (canon, orig) in normalized {
        if kept_canon.iter().any(|parent| canon.starts_with(parent)) {
            continue;
        }
        kept_canon.push(canon);
        kept_orig.push(orig);
    }
    kept_orig
}

/// Walk a directory tree without crossing mountpoints, while explicitly recording
/// `facts.has_mountpoint = true` if any child resides on a different `st_dev`!
fn walk_same_dev_seq(dir: &Path, root_dev: u64, acc: &mut SpaceAccumulator) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        acc.record_error();
        return;
    };
    for entry in rd {
        let Ok(ent) = entry else {
            acc.record_error();
            continue;
        };
        let p = ent.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            acc.record_error();
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if meta.dev() != root_dev {
            acc.facts.has_mountpoint = true;
            continue;
        }
        if ft.is_file() {
            acc.record_file(&p, &meta);
        } else if ft.is_dir() {
            acc.observe_meta_times(&meta);
            acc.facts.observe_entry(&p, true);
            // Don't recurse inside `.git/` object database for secret/artifact scanning,
            // but DO count its bytes!
            if ent.file_name() == ".git" {
                walk_git_bytes_only(&p, root_dev, acc);
            } else {
                walk_same_dev_seq(&p, root_dev, acc);
            }
        }
    }
}

fn walk_git_bytes_only(dir: &Path, root_dev: u64, acc: &mut SpaceAccumulator) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        acc.record_error();
        return;
    };
    for entry in rd {
        let Ok(ent) = entry else {
            acc.record_error();
            continue;
        };
        let p = ent.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            acc.record_error();
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if meta.dev() != root_dev {
            acc.facts.has_mountpoint = true;
            continue;
        }
        if ft.is_file() {
            // Observe times + APFS space without running secret/artifact filename checks on git objects
            acc.observe_meta_times(&meta);
            acc.file_count = acc.file_count.saturating_add(1);
            let alloc = meta.blocks().saturating_mul(512);
            acc.apparent_bytes = acc.apparent_bytes.saturating_add(alloc);
            if alloc > 0 {
                let dev = meta.dev();
                let ino = meta.ino();
                let nlink = meta.nlink().min(u32::MAX as u64) as u32;
                let (apfs_known, priv_size, clone_id, clone_refcnt) = match query_apfs_attrs(&p) {
                    ApfsQueryResult::Supported(attrs) => {
                        (true, attrs.private_size, attrs.clone_id, attrs.clone_refcnt)
                    }
                    ApfsQueryResult::Unsupported => (false, alloc, 0, 1),
                    ApfsQueryResult::Error => {
                        acc.record_error();
                        continue;
                    }
                };
                if nlink > 1 {
                    let e = acc
                        .hardlinks
                        .entry((dev, ino))
                        .or_insert_with(|| HardlinkEntry {
                            alloc,
                            nlink,
                            seen: 0,
                            apfs_known,
                            priv_size,
                            clone_id,
                            clone_refcnt,
                        });
                    e.seen = e.seen.saturating_add(1);
                } else {
                    acc.record_unlinked_inode(
                        dev,
                        alloc,
                        apfs_known,
                        priv_size,
                        clone_id,
                        clone_refcnt,
                    );
                }
            }
        } else if ft.is_dir() {
            acc.observe_meta_times(&meta);
            walk_git_bytes_only(&p, root_dev, acc);
        }
    }
}

/// Fast metadata-only scan of safety facts & newest `max(mtime, ctime)` (skips `getattrlist`).
/// Used right before deleting an item for per-item TOCTOU re-verification!
pub fn scan_tree_facts_fast(path: &Path) -> (TreeFacts, Option<SystemTime>) {
    let mut facts = TreeFacts::default();
    let mut newest: Option<SystemTime> = None;

    let observe_t = |newest: &mut Option<SystemTime>, meta: &std::fs::Metadata| {
        if let Ok(m) = meta.modified()
            && newest.is_none_or(|c| m > c)
        {
            *newest = Some(m);
        }
        let csec = meta.ctime();
        if csec > 0 {
            let cnsec = meta.ctime_nsec().clamp(0, 999_999_999) as u32;
            let ct = UNIX_EPOCH + Duration::new(csec as u64, cnsec);
            if newest.is_none_or(|c| ct > c) {
                *newest = Some(ct);
            }
        }
    };

    let Ok(root_meta) = std::fs::symlink_metadata(path) else {
        return (facts, newest);
    };
    observe_t(&mut newest, &root_meta);
    if root_meta.file_type().is_symlink() || root_meta.file_type().is_file() {
        if root_meta.file_type().is_file() {
            facts.observe_entry(path, false);
        }
        return (facts, newest);
    }

    let root_dev = root_meta.dev();
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let p = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                continue;
            }
            if meta.dev() != root_dev {
                facts.has_mountpoint = true;
                continue;
            }
            observe_t(&mut newest, &meta);
            if ft.is_dir() {
                facts.observe_entry(&p, true);
                if entry.file_name() != ".git" {
                    stack.push(p);
                }
            } else if ft.is_file() {
                facts.observe_entry(&p, false);
            }
        }
    }

    (facts, newest)
}

/// Measure a single file or directory tree sequentially.
pub fn scan_path_seq(path: &Path) -> SpaceAccumulator {
    let mut acc = SpaceAccumulator::new();
    let Ok(root_meta) = std::fs::symlink_metadata(path) else {
        acc.record_error();
        return acc;
    };
    acc.observe_meta_times(&root_meta);
    if root_meta.file_type().is_symlink() {
        return acc;
    }
    if root_meta.file_type().is_file() {
        acc.record_file(path, &root_meta);
        return acc;
    }
    acc.facts.observe_entry(path, true);
    walk_same_dev_seq(path, root_meta.dev(), &mut acc);
    acc
}

/// Measure a path using rayon parallelism across its top-level children.
pub fn scan_path_parallel(path: &Path) -> SpaceAccumulator {
    let Ok(root_meta) = std::fs::symlink_metadata(path) else {
        let mut acc = SpaceAccumulator::new();
        acc.record_error();
        return acc;
    };
    let mut root_acc = SpaceAccumulator::new();
    root_acc.observe_meta_times(&root_meta);
    if root_meta.file_type().is_symlink() {
        return root_acc;
    }
    if root_meta.file_type().is_file() {
        root_acc.record_file(path, &root_meta);
        return root_acc;
    }
    root_acc.facts.observe_entry(path, true);

    let root_dev = root_meta.dev();
    let Ok(rd) = std::fs::read_dir(path) else {
        root_acc.record_error();
        return root_acc;
    };

    let mut subdirs: Vec<(PathBuf, bool)> = Vec::new();

    for entry in rd {
        let Ok(ent) = entry else {
            root_acc.record_error();
            continue;
        };
        let p = ent.path();
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            root_acc.record_error();
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if meta.dev() != root_dev {
            root_acc.facts.has_mountpoint = true;
            continue;
        }
        if ft.is_file() {
            root_acc.record_file(&p, &meta);
        } else if ft.is_dir() {
            root_acc.observe_meta_times(&meta);
            root_acc.facts.observe_entry(&p, true);
            subdirs.push((p, ent.file_name() == ".git"));
        }
    }

    if subdirs.is_empty() {
        return root_acc;
    }

    let sub_acc = subdirs
        .par_iter()
        .map(|(sub, is_git)| {
            let mut acc = SpaceAccumulator::new();
            if *is_git {
                walk_git_bytes_only(sub, root_dev, &mut acc);
            } else {
                walk_same_dev_seq(sub, root_dev, &mut acc);
            }
            acc
        })
        .reduce(SpaceAccumulator::new, |mut a, b| {
            a.merge(&b);
            a
        });

    root_acc.merge(&sub_acc);
    root_acc
}

/// Measure multiple paths in parallel, returning per-path stats and their combined total.
pub fn scan_paths_combined(paths: &[PathBuf]) -> (Vec<(PathBuf, SpaceStats)>, SpaceStats) {
    let unique = deduplicate_paths(paths);
    let per_path: Vec<(PathBuf, SpaceAccumulator)> = unique
        .par_iter()
        .map(|p| (p.clone(), scan_path_parallel(p)))
        .collect();

    let mut combined = SpaceAccumulator::new();
    let mut results = Vec::with_capacity(per_path.len());
    for (p, acc) in &per_path {
        results.push((p.clone(), acc.finalize()));
        combined.merge(acc);
    }
    (results, combined.finalize())
}

pub fn volume_space(path: &Path) -> Option<VolumeSpace> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    let total = (stat.f_blocks as u64).saturating_mul(frsize);
    let avail = (stat.f_bavail as u64).saturating_mul(frsize);
    let used = total.saturating_sub(avail);
    Some(VolumeSpace {
        total_bytes: total,
        available_bytes: avail,
        used_bytes: used,
    })
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
struct ApfsAttrs {
    private_size: u64,
    clone_id: u64,
    clone_refcnt: u32,
}

#[allow(dead_code)]
enum ApfsQueryResult {
    Supported(ApfsAttrs),
    Unsupported,
    Error,
}

#[cfg(target_os = "macos")]
fn query_apfs_attrs(path: &Path) -> ApfsQueryResult {
    const ATTR_BIT_MAP_COUNT: u16 = 5;
    const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
    const ATTR_CMNEXT_CLONEID: u32 = 0x0000_0100;
    const ATTR_CMNEXT_CLONE_REFCNT: u32 = 0x0000_1000;
    const FSOPT_NOFOLLOW: u32 = 0x0000_0001;
    const FSOPT_PACK_INVAL_ATTRS: u32 = 0x0000_0008;
    const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x0000_0020;

    #[repr(C)]
    struct AttrList {
        bitmapcount: u16,
        reserved: u16,
        commonattr: u32,
        volattr: u32,
        dirattr: u32,
        fileattr: u32,
        forkattr: u32,
    }

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return ApfsQueryResult::Error;
    };

    let mut list = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: ATTR_CMN_RETURNED_ATTRS,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: ATTR_CMNEXT_PRIVATESIZE | ATTR_CMNEXT_CLONEID | ATTR_CMNEXT_CLONE_REFCNT,
    };

    let mut buf = [0u8; 64];
    let rc = unsafe {
        libc::getattrlist(
            c_path.as_ptr(),
            (&mut list as *mut AttrList).cast::<libc::c_void>(),
            buf.as_mut_ptr().cast::<libc::c_void>(),
            buf.len(),
            FSOPT_NOFOLLOW | FSOPT_ATTR_CMN_EXTENDED | FSOPT_PACK_INVAL_ATTRS,
        )
    };
    if rc != 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if errno == libc::ENOTSUP || errno == libc::EOPNOTSUPP || errno == libc::EINVAL {
            return ApfsQueryResult::Unsupported;
        }
        return ApfsQueryResult::Error;
    }

    let len = u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as usize;
    if len < 44 {
        return ApfsQueryResult::Unsupported;
    }
    let ret_fork = u32::from_ne_bytes(buf[20..24].try_into().unwrap());
    if (ret_fork & ATTR_CMNEXT_PRIVATESIZE) == 0 {
        return ApfsQueryResult::Unsupported;
    }

    let private_size = u64::from_ne_bytes(buf[24..32].try_into().unwrap());
    let clone_id = if (ret_fork & ATTR_CMNEXT_CLONEID) != 0 {
        u64::from_ne_bytes(buf[32..40].try_into().unwrap())
    } else {
        0
    };
    let clone_refcnt = if (ret_fork & ATTR_CMNEXT_CLONE_REFCNT) != 0 {
        u32::from_ne_bytes(buf[40..44].try_into().unwrap())
    } else {
        1
    };

    ApfsQueryResult::Supported(ApfsAttrs {
        private_size,
        clone_id,
        clone_refcnt,
    })
}

#[cfg(not(target_os = "macos"))]
fn query_apfs_attrs(_path: &Path) -> ApfsQueryResult {
    ApfsQueryResult::Unsupported
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use tempfile::TempDir;

    #[test]
    fn hardlinks_are_only_reclaimable_when_all_links_deleted() {
        let dir = TempDir::new().unwrap();
        let d1 = dir.path().join("d1");
        let d2 = dir.path().join("d2");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();

        let f1 = d1.join("blob.bin");
        let f2 = d2.join("blob.bin");
        let payload = vec![0xABu8; 256 * 1024];
        File::create(&f1).unwrap().write_all(&payload).unwrap();
        fs::hard_link(&f1, &f2).unwrap();

        let a1 = scan_path_seq(&d1);
        let s1 = a1.finalize();
        assert_eq!(s1.file_count, 1);
        assert!(s1.apparent_bytes >= 256 * 1024);
        assert_eq!(s1.reclaimable_bytes, 0);
        assert_eq!(s1.shared_bytes, s1.apparent_bytes);
        assert!(s1.newest_activity_secs.is_some());

        let a2 = scan_path_seq(&d2);
        let mut combined = a1;
        combined.merge(&a2);
        let sc = combined.finalize();
        assert_eq!(sc.file_count, 2);
        assert_eq!(sc.reclaimable_bytes, s1.apparent_bytes);
        assert_eq!(sc.shared_bytes, 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_clones_account_for_single_and_combined_deletion() {
        use std::process::Command;

        let dir = TempDir::new().unwrap();
        let d1 = dir.path().join("clone1");
        let d2 = dir.path().join("clone2");
        fs::create_dir_all(&d1).unwrap();
        fs::create_dir_all(&d2).unwrap();

        let f1 = d1.join("big.bin");
        let f2 = d2.join("big.bin");
        let payload = vec![0x5Au8; 1024 * 1024];
        File::create(&f1).unwrap().write_all(&payload).unwrap();

        let status = Command::new("/bin/cp")
            .args(["-c"])
            .arg(&f1)
            .arg(&f2)
            .status()
            .unwrap();
        if !status.success() {
            return;
        }

        let acc1 = scan_path_seq(&d1);
        let s1 = acc1.finalize();
        assert_eq!(s1.reclaimable_bytes, 0);
        assert!(s1.shared_bytes >= 1024 * 1024);

        let acc2 = scan_path_seq(&d2);
        let mut combined = acc1;
        combined.merge(&acc2);
        let sc = combined.finalize();
        assert!(sc.reclaimable_bytes >= 1024 * 1024);
        assert_eq!(sc.shared_bytes, 0);
        assert!(sc.apparent_bytes >= 2 * 1024 * 1024);
    }

    #[test]
    fn tree_facts_captures_deep_git_secrets_and_release_artifacts() {
        let dir = TempDir::new().unwrap();
        let deep = dir.path().join("1/2/3/4/repo");
        fs::create_dir_all(deep.join(".git")).unwrap();
        fs::write(deep.join("release.jks"), b"secret").unwrap();
        fs::write(deep.join("App_signed.dmg"), b"dmg").unwrap();

        let acc = scan_path_parallel(dir.path());
        assert_eq!(acc.facts().git_repos.len(), 1);
        assert!(acc.facts().secret_files.iter().any(|s| s == "release.jks"));
        assert!(
            acc.facts()
                .release_artifacts
                .iter()
                .any(|s| s == "App_signed.dmg")
        );
    }

    #[test]
    fn deduplicates_nested_paths() {
        let dir = TempDir::new().unwrap();
        let child = dir.path().join("a/b");
        fs::create_dir_all(&child).unwrap();
        let out = deduplicate_paths(&[child.clone(), dir.path().to_path_buf(), child]);
        assert_eq!(out.len(), 1);
    }
}
