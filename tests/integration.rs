use serde_json::Value;
use std::fs;
use std::path::Path;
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

fn run_with_fake_home(home: &Path, args: &[&str]) -> std::process::Output {
    Command::new(bin())
        .env("HOME", home)
        .env_remove("XDG_CONFIG_HOME")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn scan_and_clean_respects_all_hard_safety_guards() {
    let fake_home = TempDir::new().unwrap();
    let h = fake_home.path();

    // 1. TaroBird update sandbox + .maintenance.lock (unlocked)
    let upd_root = h.join("tarobird-update.noindex");
    fs::create_dir_all(&upd_root).unwrap();
    fs::write(upd_root.join(".maintenance.lock"), b"").unwrap();
    write_blob(&upd_root.join("old-sandbox-1/payload.bin"), 200 * 1024);

    // Held sandbox with OWNER-HOLD.json must stay hard-protected even with --force!
    write_blob(&upd_root.join("held-sandbox/payload.bin"), 200 * 1024);
    fs::write(upd_root.join("held-sandbox/OWNER-HOLD.json"), b"{}").unwrap();

    // Pending activation sandbox must stay hard-protected even with --force!
    write_blob(&upd_root.join("pending-act/payload.bin"), 200 * 1024);
    fs::write(
        upd_root.join("pending-act/activation.json"),
        br#"{"status":"installing"}"#,
    )
    .unwrap();

    // 2. Rust Cargo target + Swift .build + Android Gradle build + custom Xcode DerivedData
    let rust_proj = h.join("work/sample-rust");
    fs::create_dir_all(rust_proj.join("target/debug")).unwrap();
    fs::write(rust_proj.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    write_blob(&rust_proj.join("target/debug/app"), 300 * 1024);

    let swift_proj = h.join("work/sample-swift");
    fs::create_dir_all(swift_proj.join(".build/arm64")).unwrap();
    fs::write(
        swift_proj.join("Package.swift"),
        "// swift-tools-version: 5.9\n",
    )
    .unwrap();
    write_blob(&swift_proj.join(".build/arm64/bin"), 150 * 1024);

    // Real Gradle build output (has `outputs/` marker) -> cleanable
    let android_proj = h.join("work/sample-android/android");
    fs::create_dir_all(android_proj.join("app/build/outputs")).unwrap();
    fs::write(android_proj.join("settings.gradle.kts"), "").unwrap();
    fs::write(android_proj.join("app/build.gradle.kts"), "").unwrap();
    write_blob(&android_proj.join("app/build/outputs/out.apk"), 250 * 1024);

    // Non-Gradle `build/` directory next to gradle file (NO Gradle output markers) -> must NOT be deleted!
    let custom_scripts_build = android_proj.join("build");
    write_blob(&custom_scripts_build.join("my_custom_script.sh"), 4096);

    // Custom Xcode -derivedDataPath directory -> cleanable
    let custom_dd = h.join("dev-cache/dd-ios");
    fs::create_dir_all(custom_dd.join("Build/Intermediates.noindex")).unwrap();
    fs::create_dir_all(custom_dd.join("ModuleCache.noindex")).unwrap();
    write_blob(
        &custom_dd.join("Build/Intermediates.noindex/obj.o"),
        180 * 1024,
    );

    // 3. TaroBird host SQLite backups:
    //    - 3 auto-*.sqlite (keep newest 2 -> oldest 1 cleanable)
    //    - 1 manual named backup folder -> NEVER auto-deleted even with --force!
    let backups = h.join("Library/Application Support/com.tarocub.client/host/backups");
    write_blob(
        &backups.join("before-host-restart-20261020/data.bin"),
        100 * 1024,
    );
    write_blob(&backups.join("auto-2026-12-01.sqlite"), 100 * 1024);
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_blob(&backups.join("auto-2026-12-02.sqlite"), 100 * 1024);
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_blob(&backups.join("auto-2026-12-03.sqlite"), 100 * 1024);

    // 4. Scratch .noindex containing a nested Git repo with unpushed local commit -> HARD-LOCKED!
    let scratch_git = h.join("dev-cache/my-work.noindex");
    let nested_repo = scratch_git.join("repo");
    fs::create_dir_all(&nested_repo).unwrap();
    let git_ok = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&nested_repo)
        .status()
        .is_ok_and(|s| s.success());
    if git_ok {
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&nested_repo)
            .status()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&nested_repo)
            .status()
            .unwrap();
        write_blob(&nested_repo.join("work.rs"), 16 * 1024);
        Command::new("git")
            .args(["add", "."])
            .current_dir(&nested_repo)
            .status()
            .unwrap();
        Command::new("git")
            .args(["commit", "-q", "-m", "unpushed local commit"])
            .current_dir(&nested_repo)
            .status()
            .unwrap();
    }

    // Default scan (min_size = 100M) should skip all these tiny (<1 MiB) test blobs!
    let default_out = run_with_fake_home(h, &["scan", "--all", "--force", "--json"]);
    assert!(default_out.status.success());
    let default_rep: Value = serde_json::from_slice(&default_out.stdout).unwrap();
    assert_eq!(default_rep["candidates"].as_array().unwrap().len(), 0);
    assert!(default_rep["skipped_small_count"].as_u64().unwrap() >= 6);

    // Scan with --all --force --min-size 0 --json (even --force MUST keep hard locks intact!)
    let out = run_with_fake_home(
        h,
        &["scan", "--all", "--force", "--min-size", "0", "--json"],
    );
    assert!(
        out.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let candidates = report["candidates"].as_array().unwrap();

    // OWNER-HOLD.json must be hard-protected even under --force
    let held = candidates
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("held-sandbox"))
        .expect("held-sandbox should be listed");
    assert_eq!(held["hard_protected"].as_bool(), Some(true));
    assert_eq!(held["protected_reason"].as_str(), Some("OWNER-HOLD.json"));

    // Pending activation must be hard-protected even under --force
    let pending = candidates
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("pending-act"))
        .expect("pending-act should be listed");
    assert_eq!(pending["hard_protected"].as_bool(), Some(true));

    // Manual backup must be hard-protected even under --force
    let manual = candidates
        .iter()
        .find(|c| {
            c["label"]
                .as_str()
                .unwrap_or("")
                .contains("before-host-restart")
        })
        .expect("manual backup should be listed");
    assert_eq!(manual["hard_protected"].as_bool(), Some(true));

    // Nested git repo with unpushed commit must be hard-protected even under --force
    if git_ok {
        let sg = candidates
            .iter()
            .find(|c| {
                c["label"]
                    .as_str()
                    .unwrap_or("")
                    .contains("my-work.noindex")
            })
            .expect("my-work.noindex should be listed");
        assert_eq!(sg["hard_protected"].as_bool(), Some(true));
        assert!(
            sg["protected_reason"]
                .as_str()
                .unwrap_or("")
                .contains("unpushed")
        );
    }

    // Dry-run clean deletes nothing
    let dry = run_with_fake_home(
        h,
        &[
            "clean",
            "--all",
            "--force",
            "--min-size",
            "0",
            "--dry-run",
            "--json",
        ],
    );
    assert!(dry.status.success());
    assert!(upd_root.join("old-sandbox-1").exists());
    assert!(rust_proj.join("target").exists());

    // Execute clean with --all --force --min-size 0 --apply --yes
    let clean = run_with_fake_home(
        h,
        &[
            "clean",
            "--category",
            "updates,builds,snapshots,scratch",
            "--force",
            "--min-size",
            "0",
            "--apply",
            "--yes",
            "--json",
        ],
    );
    assert!(
        clean.status.success(),
        "clean failed: {}",
        String::from_utf8_lossy(&clean.stderr)
    );

    // Bare `clean --apply` without explicit --category or --all must be refused!
    let bare = run_with_fake_home(h, &["clean", "--apply", "--yes"]);
    assert!(!bare.status.success());

    // Cleanable artifacts removed
    assert!(!upd_root.join("old-sandbox-1").exists());
    assert!(!rust_proj.join("target").exists());
    assert!(!swift_proj.join(".build").exists());
    assert!(!android_proj.join("app/build").exists());
    assert!(!custom_dd.exists());
    assert!(!backups.join("auto-2026-12-01.sqlite").exists());

    // ALL hard-protected & non-build artifacts preserved!
    assert!(upd_root.join(".maintenance.lock").exists());
    assert!(upd_root.join("held-sandbox").exists());
    assert!(upd_root.join("pending-act").exists());
    assert!(rust_proj.join("Cargo.toml").exists());
    assert!(custom_scripts_build.join("my_custom_script.sh").exists());
    assert!(
        backups
            .join("before-host-restart-20261020/data.bin")
            .exists()
    );
    assert!(backups.join("auto-2026-12-02.sqlite").exists());
    assert!(backups.join("auto-2026-12-03.sqlite").exists());
    if git_ok {
        assert!(nested_repo.join("work.rs").exists());
    }
}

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
