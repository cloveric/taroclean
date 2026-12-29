use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_taroclean")
}

fn write_blob(path: &Path, size: usize) {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(path, vec![0x42u8; size]).unwrap();
}

fn run_with_home(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .args(args)
        .output()
        .unwrap()
}

fn git_cmd(home: &Path, dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .status()
        .unwrap();
    assert!(
        status.success(),
        "git {:?} failed in {}",
        args,
        dir.display()
    );
}

fn make_pushed_repo(home: &Path, rel: &str) -> PathBuf {
    let bare = home.join(format!("bare-{}.git", rel.replace('/', "_")));
    git_cmd(
        home,
        home,
        &["init", "-q", "--bare", bare.to_str().unwrap()],
    );
    let repo = home.join("dev-cache").join(rel);
    fs::create_dir_all(repo.parent().unwrap()).unwrap();
    git_cmd(
        home,
        home,
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
    );
    write_blob(&repo.join("a.txt"), 4096);
    git_cmd(home, &repo, &["add", "."]);
    git_cmd(home, &repo, &["commit", "-qm", "initial"]);
    git_cmd(home, &repo, &["push", "-q", "origin", "HEAD"]);
    repo
}

fn make_cargo_target(dir: &Path) {
    write_blob(&dir.join(".rustc_info.json"), 128);
    write_blob(&dir.join("CACHEDIR.TAG"), 64);
    write_blob(&dir.join("debug/bin"), 16 * 1024);
}

fn scan_json(home: &Path, cat: &str, extra: &[&str]) -> Vec<Value> {
    let mut args = vec!["scan", "-c", cat, "--min-size", "0", "--json"];
    args.extend_from_slice(extra);
    let out = run_with_home(home, &args);
    assert!(
        out.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    val["candidates"].as_array().unwrap().clone()
}

/// Regression A: Excluding `box.noindex/keep` must ALSO block deleting its parent `box.noindex`!
#[test]
fn regression_a_exclude_nested_blocks_parent_candidate() {
    let dir = TempDir::new().unwrap();
    let h = dir.path();
    let keep = h.join("dev-cache/box.noindex/keep");
    write_blob(&keep.join("important.txt"), 8192);
    write_blob(&h.join(".config/taroclean/config.toml"), 0);
    fs::write(
        h.join(".config/taroclean/config.toml"),
        format!("exclude_paths = [\"{}\"]\n", keep.display()),
    )
    .unwrap();

    // Parent must NOT be cleanable (either omitted by bidirectional exclude or hard-locked)
    let cands = scan_json(h, "scratch", &["--min-age", "0"]);
    assert!(
        cands.iter().all(|c| c["protected_reason"].is_string()),
        "parent of excluded dir must never be cleanable: {cands:?}"
    );
}

/// Regression B1: Detached HEAD unpushed commit must be hard-locked!
#[test]
fn regression_b1_detached_head_unpushed_commit_locked() {
    let dir = TempDir::new().unwrap();
    let h = dir.path();
    let repo = make_pushed_repo(h, "box.noindex/r");
    git_cmd(h, &repo, &["checkout", "-q", "--detach"]);
    write_blob(&repo.join("local_only.txt"), 4096);
    git_cmd(h, &repo, &["add", "."]);
    git_cmd(h, &repo, &["commit", "-qm", "detached commit"]);

    let cands = scan_json(h, "scratch", &["--min-age", "0", "--force"]);
    let item = cands
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("box.noindex"))
        .expect("box.noindex should appear");
    assert_eq!(item["hard_protected"].as_bool(), Some(true));
    assert!(
        item["protected_reason"]
            .as_str()
            .unwrap_or("")
            .contains("unpushed")
    );
}

/// Regression B2: Deep Git repo at depth 5+ must be caught by single-pass TreeFacts!
#[test]
fn regression_b2_deep_depth5_dirty_git_repo_locked() {
    let dir = TempDir::new().unwrap();
    let h = dir.path();
    let deep = h.join("dev-cache/box.noindex/1/2/3/4/r");
    fs::create_dir_all(&deep).unwrap();
    git_cmd(h, &deep, &["init", "-q"]);
    write_blob(&deep.join("work.txt"), 4096);

    let cands = scan_json(h, "scratch", &["--min-age", "0", "--force"]);
    let item = cands
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("box.noindex"))
        .expect("box.noindex should appear");
    assert_eq!(item["hard_protected"].as_bool(), Some(true));
}

/// Regression B3: Gitignored secret files (`.env`, `release.jks`) must hard-lock the sandbox!
#[test]
fn regression_b3_gitignored_secrets_locked() {
    let dir = TempDir::new().unwrap();
    let h = dir.path();
    let repo = make_pushed_repo(h, "box.noindex/r");
    fs::write(repo.join(".gitignore"), "*.jks\n.env\n").unwrap();
    git_cmd(h, &repo, &["add", "."]);
    git_cmd(h, &repo, &["commit", "-qm", "ignore secrets"]);
    git_cmd(h, &repo, &["push", "-q"]);
    write_blob(&repo.join("release.jks"), 1024);
    write_blob(&repo.join(".env"), 512);

    let cands = scan_json(h, "scratch", &["--min-age", "0", "--force"]);
    let item = cands
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("box.noindex"))
        .expect("box.noindex should appear");
    assert_eq!(item["hard_protected"].as_bool(), Some(true));
    assert!(
        item["protected_reason"]
            .as_str()
            .unwrap_or("")
            .contains("sensitive")
    );
}

/// Regression B4: Main repo depended on by an external linked worktree must be hard-locked!
#[test]
fn regression_b4_main_repo_with_external_worktree_locked() {
    let dir = TempDir::new().unwrap();
    let h = dir.path();
    let repo = make_pushed_repo(h, "box.noindex/r");
    let ext = h.join("elsewhere-wt");
    git_cmd(
        h,
        &repo,
        &["worktree", "add", "-q", "--detach", ext.to_str().unwrap()],
    );

    let cands = scan_json(h, "scratch", &["--min-age", "0", "--force"]);
    let item = cands
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("box.noindex"))
        .expect("box.noindex should appear");
    assert_eq!(item["hard_protected"].as_bool(), Some(true));
    assert!(
        item["protected_reason"]
            .as_str()
            .unwrap_or("")
            .contains("external linked worktree")
    );
}

/// Regression C: Freshly copied dir with preserved old mtime (e.g. `cp -p` / `rsync -a`)
/// must STILL be protected by `max(mtime, ctime)` under default 24h `min_age`!
#[test]
fn regression_c_preserved_old_mtime_still_protected_by_ctime() {
    let dir = TempDir::new().unwrap();
    let h = dir.path();
    let t = h.join("dev-cache/p/target");
    make_cargo_target(&t);

    // Backdate mtime to 40 days ago (ctime remains NOW)
    let _ = Command::new("/usr/bin/touch")
        .args(["-mt", "202001010000"])
        .arg(&t)
        .arg(t.join(".rustc_info.json"))
        .arg(t.join("CACHEDIR.TAG"))
        .arg(t.join("debug"))
        .arg(t.join("debug/bin"))
        .status();

    let cands = scan_json(h, "builds", &[]);
    let item = cands
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("p/target"))
        .expect("target should appear");
    assert!(
        item["protected_reason"].is_string(),
        "freshly created dir with backdated mtime must still be guarded via ctime: {item}"
    );
}

/// Regression D1/D2/D3:
/// - D1: Signed/release artifact (`.dmg` / `.aab`) inside `target/` or `build/` -> HARD LOCKED!
/// - D2: Update sandbox with dirty/unpushed git repo -> HARD LOCKED! Also `keep_updates=1` retains newest!
/// - D3: Gradle `build/` containing git-tracked files -> HARD LOCKED!
#[test]
fn regression_d1_d2_d3_artifacts_updates_git_and_tracked_build_files_locked() {
    let dir = TempDir::new().unwrap();
    let h = dir.path();

    // D1: signed DMG inside Cargo target + non-standard Cargo dir name `win-224`
    let t_signed = h.join("dev-cache/p/target");
    make_cargo_target(&t_signed);
    write_blob(
        &t_signed.join("release/bundle/dmg/App_1.0_signed.dmg"),
        8192,
    );

    let t_custom_name = h.join("dev-cache/win-224");
    make_cargo_target(&t_custom_name);

    // D2: dirty repo inside ~/tarobird-update.noindex/r1
    let u1 = h.join("tarobird-update.noindex/r1");
    fs::create_dir_all(&u1).unwrap();
    git_cmd(h, &u1, &["init", "-q"]);
    write_blob(&u1.join("fix.txt"), 4096);

    // D3: git-tracked file inside Gradle `build/libs/vendor.jar`
    let proj = make_pushed_repo(h, "proj");
    fs::write(proj.join("build.gradle"), "").unwrap();
    write_blob(&proj.join("build/libs/vendor.jar"), 8192);
    git_cmd(h, &proj, &["add", "-f", "."]);
    git_cmd(h, &proj, &["commit", "-qm", "track vendor jar"]);
    git_cmd(h, &proj, &["push", "-q"]);

    let build_cands = scan_json(h, "builds", &["--min-age", "0", "--force"]);

    let d1 = build_cands
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("p/target"))
        .expect("p/target should appear");
    assert_eq!(d1["hard_protected"].as_bool(), Some(true));
    assert!(
        d1["protected_reason"]
            .as_str()
            .unwrap_or("")
            .contains("artifact")
    );

    // Non-standard Cargo dir `win-224` MUST be discovered and cleanable!
    let custom = build_cands
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("win-224"))
        .expect("win-224 cargo dir should be discovered by .rustc_info.json");
    assert!(custom["protected_reason"].is_null());

    let d3 = build_cands
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("proj/build"))
        .expect("proj/build should appear");
    assert_eq!(d3["hard_protected"].as_bool(), Some(true));
    assert!(
        d3["protected_reason"]
            .as_str()
            .unwrap_or("")
            .contains("git-tracked")
    );

    let upd_cands = scan_json(h, "updates", &["--min-age", "0", "--force"]);
    let d2 = upd_cands
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("r1"))
        .expect("update r1 should appear");
    assert_eq!(d2["hard_protected"].as_bool(), Some(true));
}

/// Regression: Remotion / Webpack `node_modules/.cache/webpack` discovered under `builds`
/// without deleting `node_modules` itself!
#[test]
fn discovers_webpack_cache_without_touching_node_modules() {
    let dir = TempDir::new().unwrap();
    let h = dir.path();
    let proj = h.join("work/video-proj");
    fs::create_dir_all(proj.join("node_modules/.cache/webpack")).unwrap();
    fs::write(proj.join("package.json"), "{}").unwrap();
    write_blob(&proj.join("node_modules/react/index.js"), 4096);
    write_blob(
        &proj.join("node_modules/.cache/webpack/pack.bin"),
        64 * 1024,
    );

    let clean = run_with_home(
        h,
        &[
            "clean",
            "-c",
            "builds",
            "--min-age",
            "0",
            "--min-size",
            "0",
            "--apply",
            "--yes",
            "--json",
        ],
    );
    assert!(clean.status.success());
    assert!(!proj.join("node_modules/.cache/webpack").exists());
    assert!(
        proj.join("node_modules/react/index.js").exists(),
        "node_modules itself must remain intact"
    );
}

/// Regression: CLI `clean --all --apply --yes` must NOT delete opt-in scratch/snapshots
/// unless `--include-opt-in` is explicitly passed!
#[test]
fn cli_all_apply_respects_default_selected_for_opt_in_items() {
    let dir = TempDir::new().unwrap();
    let h = dir.path();
    let scratch = h.join("dev-cache/maybe-keep.noindex");
    write_blob(&scratch.join("notes.bin"), 32 * 1024);

    let clean = run_with_home(
        h,
        &[
            "clean",
            "--all",
            "--min-age",
            "0",
            "--min-size",
            "0",
            "--apply",
            "--yes",
            "--json",
        ],
    );
    assert!(clean.status.success());
    assert!(
        scratch.exists(),
        "`clean --all --apply --yes` must NOT delete opt-in scratch dirs without `--include-opt-in`"
    );
}

/// Regression: `freed` CLI exact hardlink synergy JSON output.
#[test]
fn freed_cli_reports_json_and_hardlink_synergy() {
    let dir = TempDir::new().unwrap();
    let d1 = dir.path().join("a");
    let d2 = dir.path().join("b");
    write_blob(&d1.join("file.bin"), 256 * 1024);
    fs::create_dir_all(&d2).unwrap();
    fs::hard_link(d1.join("file.bin"), d2.join("file.bin")).unwrap();

    let out = Command::new(bin())
        .args(["freed", "--json"])
        .arg(&d1)
        .arg(&d2)
        .output()
        .unwrap();
    assert!(out.status.success());

    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["sum_individual_reclaimable"].as_u64(), Some(0));
    assert!(v["combined"]["reclaimable_bytes"].as_u64().unwrap() >= 256 * 1024);
    assert!(v["clone_synergy_bytes"].as_u64().unwrap() >= 256 * 1024);
}

/// Regression E (TOCTOU): A sandbox that was clean during `run_scan` receives a new
/// unpushed commit BEFORE `execute_clean_batch` / `stage_clean_batch` runs.
/// Per-item fresh verification MUST abort deletion of that item and keep the repo intact!
#[test]
fn regression_e_toctou_commit_after_scan_blocks_delete_and_stage() {
    use std::time::Duration;
    use taroclean_core::cleaner::{execute_clean_batch, stage_clean_batch};
    use taroclean_core::config::Config;
    use taroclean_core::scanner::{Category, ScanOptions, run_scan};

    let dir = TempDir::new().unwrap();
    let h = dir.path();
    let repo = make_pushed_repo(h, "box.noindex/r");

    let cfg = Config {
        scratch_roots: vec![h.join("dev-cache")],
        dev_roots: Vec::new(),
        tarobird_update_root: None,
        tarobird_release_root: None,
        tarobird_maintenance_root: None,
        tarobird_host_root: None,
        ..Default::default()
    };

    let opts = ScanOptions {
        categories: vec![Category::Scratch],
        min_size_bytes: 0,
        min_age: Duration::ZERO,
        include_heavy_caches: false,
        ignore_age: true,
        extra_roots: Vec::new(),
        show_progress: false,
        include_insights: false,
    };

    // 1. Scan while repo is clean & pushed -> candidate is cleanable!
    let report = run_scan(&cfg, &opts);
    let cand = report
        .candidates
        .iter()
        .find(|c| c.label.contains("box.noindex"))
        .expect("box.noindex should be scanned");
    assert!(
        cand.protected_reason.is_none(),
        "initially clean pushed repo should be cleanable: {:?}",
        cand.protected_reason
    );

    // 2. User commits new unpushed work while confirmation dialog is open!
    write_blob(&repo.join("after_scan.txt"), 4096);
    git_cmd(h, &repo, &["add", "."]);
    git_cmd(h, &repo, &["commit", "-qm", "new work during confirm"]);

    // 3. Both `execute_clean_batch` AND `stage_clean_batch` MUST refuse to delete it!
    let exec_res = execute_clean_batch(
        std::slice::from_ref(cand),
        &cfg,
        false,
        true,
        Duration::ZERO,
        None,
    )
    .expect("batch execution should return summary");
    assert_eq!(exec_res.succeeded, 0);
    assert_eq!(exec_res.skipped, 1);
    assert!(
        repo.join("after_scan.txt").exists(),
        "TOCTOU commit must survive execute_clean_batch!"
    );

    let stage_res = stage_clean_batch(std::slice::from_ref(cand), &cfg, true, Duration::ZERO)
        .expect("staging batch should return summary");
    assert!(stage_res.staged_paths.is_empty());
    assert_eq!(stage_res.skipped.len(), 1);
    assert!(
        repo.join("after_scan.txt").exists(),
        "TOCTOU commit must survive stage_clean_batch!"
    );
}
