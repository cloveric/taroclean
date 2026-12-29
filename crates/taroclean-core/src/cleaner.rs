use crate::config::Config;
use crate::safety::{
    StagedItem, commit_staged_item, remove_path, restore_staged_item, stage_path_for_delete,
    verify_before_delete_full,
};
use crate::scanner::snapshots::delete_local_snapshot;
use crate::scanner::{ActionKind, Candidate, Category};
use anyhow::{Context, Result, bail};
use std::process::Command;
use std::sync::mpsc::Sender;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum CleanProgressEvent {
    Starting {
        label: String,
    },
    ItemDone {
        succeeded: bool,
        skipped: bool,
    },
    Finished {
        succeeded: usize,
        skipped: usize,
        failed_list: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone)]
pub struct CleanBatchSummary {
    pub succeeded: usize,
    pub skipped: usize,
    pub failed: Vec<(String, String)>,
}

/// Staging result for GUI two-step deletion (atomic rename -> 10s Undo window -> background delete).
#[derive(Debug)]
pub struct StagedBatch {
    pub staged_paths: Vec<StagedItem>,
    pub non_path_actions: Vec<(String, ActionKind)>,
    pub skipped: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
}

/// Refuse mixing local APFS snapshot removal with filesystem deletions in the same batch:
/// snapshots may be the user's only rollback safety net if a file deletion goes wrong.
pub fn validate_batch_isolation(items: &[Candidate]) -> Result<()> {
    let has_snap = items
        .iter()
        .any(|c| matches!(c.action, ActionKind::RemoveLocalSnapshot { .. }));
    let has_files = items
        .iter()
        .any(|c| !matches!(c.action, ActionKind::RemoveLocalSnapshot { .. }));
    if has_snap && has_files {
        bail!(
            "refusing to delete APFS local snapshots in the same batch as files; clean files first, then prune snapshots separately"
        );
    }
    Ok(())
}

fn verification_flags(cat: Category) -> (bool, bool, bool, bool) {
    // (check_release_artifacts, check_secrets, check_git_repos, check_git_tracked)
    match cat {
        Category::Builds => (true, true, true, true),
        Category::Updates => (false, true, true, false),
        Category::Scratch => (true, true, true, false),
        Category::Node => (false, true, false, true),
        Category::Caches | Category::Xcode | Category::Simulators | Category::Snapshots => {
            (false, false, false, false)
        }
    }
}

/// Execute deletion for a batch of verified candidates with FULL per-item fresh TOCTOU
/// re-verification right before removing each path.
pub fn execute_clean_batch(
    items: &[Candidate],
    cfg: &Config,
    use_trash: bool,
    ignore_age: bool,
    min_age: Duration,
    tx: Option<&Sender<CleanProgressEvent>>,
) -> Result<CleanBatchSummary> {
    validate_batch_isolation(items)?;

    let mut succeeded = 0usize;
    let mut skipped = 0usize;
    let mut failed: Vec<(String, String)> = Vec::new();

    for item in items {
        if let Some(ch) = tx {
            let _ = ch.send(CleanProgressEvent::Starting {
                label: item.label.clone(),
            });
        }

        let res = execute_single_candidate(item, cfg, use_trash, ignore_age, min_age);
        match res {
            Ok(()) => {
                succeeded += 1;
                if let Some(ch) = tx {
                    let _ = ch.send(CleanProgressEvent::ItemDone {
                        succeeded: true,
                        skipped: false,
                    });
                }
            }
            Err(err) => {
                let msg = err.to_string();
                let is_skip = msg.starts_with("skipped:");
                if is_skip {
                    skipped += 1;
                }
                failed.push((item.label.clone(), msg));
                if let Some(ch) = tx {
                    let _ = ch.send(CleanProgressEvent::ItemDone {
                        succeeded: false,
                        skipped: is_skip,
                    });
                }
            }
        }
    }

    if let Some(ch) = tx {
        let _ = ch.send(CleanProgressEvent::Finished {
            succeeded,
            skipped,
            failed_list: failed.clone(),
        });
    }

    Ok(CleanBatchSummary {
        succeeded,
        skipped,
        failed,
    })
}

/// Phase 1 of two-step GUI deletion: run fresh per-item TOCTOU verification and atomically
/// rename each filesystem target into a same-volume `.noindex` staging envelope so the user
/// gets an instant 10-second Undo window.
pub fn stage_clean_batch(
    items: &[Candidate],
    cfg: &Config,
    ignore_age: bool,
    min_age: Duration,
) -> Result<StagedBatch> {
    validate_batch_isolation(items)?;

    let mut staged_paths = Vec::new();
    let mut non_path_actions = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();

    for item in items {
        if item.hard_protected {
            skipped.push((
                item.label.clone(),
                format!(
                    "hard-protected ({})",
                    item.protected_reason.as_deref().unwrap_or("locked")
                ),
            ));
            continue;
        }
        match &item.action {
            ActionKind::RemovePath { path } => {
                let (chk_art, chk_sec, chk_git, chk_tracked) = verification_flags(item.category);
                let age_guard = if ignore_age || item.skip_min_age {
                    None
                } else {
                    Some(min_age)
                };
                if let Err(err) = verify_before_delete_full(
                    path,
                    item.identity,
                    cfg,
                    chk_art,
                    chk_sec,
                    chk_git,
                    chk_tracked,
                    age_guard,
                ) {
                    skipped.push((item.label.clone(), err.to_string()));
                    continue;
                }
                match stage_path_for_delete(item.label.clone(), path) {
                    Ok(st) => staged_paths.push(st),
                    Err(err) => failed.push((item.label.clone(), err.to_string())),
                }
            }
            other => {
                non_path_actions.push((item.label.clone(), other.clone()));
            }
        }
    }

    Ok(StagedBatch {
        staged_paths,
        non_path_actions,
        skipped,
        failed,
    })
}

/// Undo a staged batch by atomically renaming every staged path back to its original location.
pub fn undo_staged_batch(batch: StagedBatch) -> (usize, Vec<(String, String)>) {
    let mut restored = 0usize;
    let mut errors = Vec::new();
    for st in batch.staged_paths {
        match restore_staged_item(&st) {
            Ok(()) => restored += 1,
            Err(err) => errors.push((st.label, err.to_string())),
        }
    }
    (restored, errors)
}

/// Phase 2 of two-step GUI deletion: permanently erase staged envelopes and run non-path actions.
pub fn commit_staged_batch(
    batch: StagedBatch,
    tx: Option<&Sender<CleanProgressEvent>>,
) -> CleanBatchSummary {
    let mut succeeded = 0usize;
    let skipped = batch.skipped.len();
    let mut failed = batch.skipped;
    failed.extend(batch.failed);

    for st in batch.staged_paths {
        if let Some(ch) = tx {
            let _ = ch.send(CleanProgressEvent::Starting {
                label: st.label.clone(),
            });
        }
        match commit_staged_item(&st) {
            Ok(()) => {
                succeeded += 1;
                if let Some(ch) = tx {
                    let _ = ch.send(CleanProgressEvent::ItemDone {
                        succeeded: true,
                        skipped: false,
                    });
                }
            }
            Err(err) => {
                failed.push((st.label, err.to_string()));
                if let Some(ch) = tx {
                    let _ = ch.send(CleanProgressEvent::ItemDone {
                        succeeded: false,
                        skipped: false,
                    });
                }
            }
        }
    }

    for (label, action) in batch.non_path_actions {
        if let Some(ch) = tx {
            let _ = ch.send(CleanProgressEvent::Starting {
                label: label.clone(),
            });
        }
        match execute_non_path_action(&action) {
            Ok(()) => {
                succeeded += 1;
                if let Some(ch) = tx {
                    let _ = ch.send(CleanProgressEvent::ItemDone {
                        succeeded: true,
                        skipped: false,
                    });
                }
            }
            Err(err) => {
                failed.push((label, err.to_string()));
                if let Some(ch) = tx {
                    let _ = ch.send(CleanProgressEvent::ItemDone {
                        succeeded: false,
                        skipped: false,
                    });
                }
            }
        }
    }

    if let Some(ch) = tx {
        let _ = ch.send(CleanProgressEvent::Finished {
            succeeded,
            skipped,
            failed_list: failed.clone(),
        });
    }

    CleanBatchSummary {
        succeeded,
        skipped,
        failed,
    }
}

fn execute_single_candidate(
    item: &Candidate,
    cfg: &Config,
    use_trash: bool,
    ignore_age: bool,
    min_age: Duration,
) -> Result<()> {
    if item.hard_protected {
        bail!(
            "skipped: hard-protected ({})",
            item.protected_reason.as_deref().unwrap_or("protected")
        );
    }
    match &item.action {
        ActionKind::RemovePath { path } => {
            let (chk_art, chk_sec, chk_git, chk_tracked) = verification_flags(item.category);
            let age_guard = if ignore_age || item.skip_min_age {
                None
            } else {
                Some(min_age)
            };
            verify_before_delete_full(
                path,
                item.identity,
                cfg,
                chk_art,
                chk_sec,
                chk_git,
                chk_tracked,
                age_guard,
            )?;
            remove_path(path, use_trash)
        }
        other => execute_non_path_action(other),
    }
}

fn execute_non_path_action(action: &ActionKind) -> Result<()> {
    match action {
        ActionKind::RemovePath { .. } => unreachable!(),
        ActionKind::RemoveLocalSnapshot { timestamp, .. } => delete_local_snapshot(timestamp),
        ActionKind::RemoveSimulatorDevice { udid, .. } => {
            let out = Command::new("/usr/bin/xcrun")
                .args(["simctl", "delete", udid])
                .output()
                .with_context(|| format!("failed to run `xcrun simctl delete {udid}`"))?;
            if !out.status.success() {
                bail!(
                    "xcrun simctl delete {} failed: {}",
                    udid,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            Ok(())
        }
    }
}
