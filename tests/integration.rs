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
fn scan_and_clean_tarobird_and_build_artifacts_safely() {
    let fake_home = TempDir::new().unwrap();
    let h = fake_home.path();

    // 1. TaroBird update sandbox + .maintenance.lock (unlocked)
    let upd_root = h.join("tarobird-update.noindex");
    fs::create_dir_all(&upd_root).unwrap();
    fs::write(upd_root.join(".maintenance.lock"), b"").unwrap();
    write_blob(&upd_root.join("old-sandbox-1/payload.bin"), 200 * 1024);

    // Held sandbox with OWNER-HOLD.json must stay protected!
    write_blob(&upd_root.join("held-sandbox/payload.bin"), 200 * 1024);
    fs::write(upd_root.join("held-sandbox/OWNER-HOLD.json"), b"{}").unwrap();

    // 2. Rust Cargo target + Swift .build + Android Gradle build under ~/work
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

    let android_proj = h.join("work/sample-android/android");
    fs::create_dir_all(android_proj.join("app/build")).unwrap();
    fs::write(android_proj.join("settings.gradle.kts"), "").unwrap();
    fs::write(android_proj.join("app/build.gradle.kts"), "").unwrap();
    write_blob(&android_proj.join("app/build/out.apk"), 250 * 1024);

    // Custom Xcode -derivedDataPath directory
    let custom_dd = h.join("dev-cache/dd-ios");
    fs::create_dir_all(custom_dd.join("Build/Intermediates.noindex")).unwrap();
    fs::create_dir_all(custom_dd.join("ModuleCache.noindex")).unwrap();
    write_blob(
        &custom_dd.join("Build/Intermediates.noindex/obj.o"),
        180 * 1024,
    );

    // 3. TaroBird host SQLite backups (keep_backups defaults to 2 -> oldest 1 of 3 should be cleanable)
    let backups = h.join("Library/Application Support/com.tarocub.client/host/backups");
    write_blob(&backups.join("auto-2026-12-01.sqlite"), 100 * 1024);
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_blob(&backups.join("auto-2026-12-02.sqlite"), 100 * 1024);
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_blob(&backups.join("auto-2026-12-03.sqlite"), 100 * 1024);

    // Scan with --min-age 0 and --json
    let out = run_with_fake_home(h, &["scan", "--min-age", "0", "--json"]);
    assert!(
        out.status.success(),
        "scan failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    let candidates = report["candidates"].as_array().unwrap();
    assert!(
        candidates.len() >= 7,
        "expected >=7 candidates, got {}",
        candidates.len()
    );

    // Verify OWNER-HOLD.json item is protected
    let held = candidates
        .iter()
        .find(|c| c["label"].as_str().unwrap_or("").contains("held-sandbox"))
        .expect("held-sandbox should be listed");
    assert_eq!(held["protected_reason"].as_str(), Some("OWNER-HOLD.json"));

    // Dry-run clean should delete nothing
    let dry = run_with_fake_home(h, &["clean", "--min-age", "0", "--dry-run", "--json"]);
    assert!(dry.status.success());
    assert!(upd_root.join("old-sandbox-1").exists());
    assert!(rust_proj.join("target").exists());

    // Actual clean with --apply --yes
    let clean = run_with_fake_home(
        h,
        &[
            "clean",
            "--category",
            "updates,builds,snapshots",
            "--min-age",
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

    // Cleanable artifacts removed
    assert!(!upd_root.join("old-sandbox-1").exists());
    assert!(!rust_proj.join("target").exists());
    assert!(!swift_proj.join(".build").exists());
    assert!(!android_proj.join("app/build").exists());
    assert!(!custom_dd.exists());
    assert!(!backups.join("auto-2026-12-01.sqlite").exists());

    // Protected artifacts preserved!
    assert!(upd_root.join(".maintenance.lock").exists());
    assert!(upd_root.join("held-sandbox").exists());
    assert!(rust_proj.join("Cargo.toml").exists());
    assert!(backups.join("auto-2026-12-02.sqlite").exists());
    assert!(backups.join("auto-2026-12-03.sqlite").exists());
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
