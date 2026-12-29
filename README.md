# taroclean

A fast, pure-Rust, **APFS clone-aware** macOS disk cleanup **Native Desktop GUI, TUI & CLI** built for [TaroBird](https://github.com/cloveric/tarobird) and multi-toolchain development (Rust, Swift, Android/Gradle, Xcode, Node).

[简体中文说明](./README.zh-CN.md)

## Why `taroclean`?

Developing macOS, mobile, and multi-toolchain projects quickly accumulates hundreds of gigabytes of update sandboxes, release staging trees, Cargo `target/` / custom target dirs, Swift `.build/`, Gradle output caches, Xcode DerivedData, iOS CoreSimulator devices, Webpack `.cache`, SQLite auto-backups, and APFS local snapshots.

Standard `du -sh` also **dramatically misleads on APFS**: Copy-on-Write clones (`cp -c`) and hardlinks can make a folder look like 600+ GiB while deleting it alone frees only 25 GiB — yet deleting the clone siblings together frees 170+ GiB.

`taroclean` solves both with an Apple-native pure-Rust desktop interface, a terminal TUI, a scriptable CLI, and a multi-layer zero-accidental-deletion engine:

### 1. Native Pure-Rust macOS Desktop GUI (`TaroClean.app`, powered by GPUI)
- **Light & Dark Vibrancy** with unified transparent macOS titlebar, 3-column master-detail layout, and live disk capacity projection bar
- **Zero Pre-Selection & Strict Click Separation**: starts with **0 items checked**; clicking a row inspects APFS & safety details, only clicking the checkbox selects it
- **APFS Clone Family Cards**: highlights groups of clone-sharing directories and lets you toggle the whole family in one click to unlock full clone synergy
- **Two-Step Safe Deletion with 10-Second Undo**: atomically stages directories into a same-volume `.noindex` envelope first, giving you a live 10-second **Restore** countdown (and auto-restoring on unexpected window close) before permanently freeing space — or switch to macOS Trash anytime
- **Safety Inspector & Permanent Exclude**: inspect full paths, open in Finder, review the safety audit checklist, or permanently pin any path into `~/.config/taroclean/config.toml`
- **Read-Only Disk Insights**: locate huge non-cache consumers (chat attachments, AI session histories, HuggingFace models) with **Open in Finder** only — zero delete controls

### 2. Multi-Layer Zero-Accidental-Deletion Engine
Focused on **big, obvious, 100% regenerable chunks** by default (`min_size = 100 MiB`, `min_age = 24h`) — anything questionable is skipped automatically:

- **Full-Depth Single-Pass Tree Audit**: discovers nested Git repositories at *any* depth, checks dirty working trees, stashes, **unpushed commits (including detached `HEAD`)**, and **external linked Git worktrees** (`git worktree list --porcelain`)
- **Secret & Release Artifact Hard Locks**: automatically hard-locks trees containing sensitive files (`.env`, `*.jks`, `*.keystore`, `*.p12`, `*.pem`, `id_rsa`, etc.) or signed/release artifacts (`.dmg`, `.pkg`, `.ipa`, `.aab`, `.apk`, `.app`) — even when gitignored inside `target/` or `build/`
- **Git-Tracked Build Output Protection**: verifies via `git ls-files` that Gradle `build/` directories contain zero Git-tracked source or vendor files
- **Bidirectional `exclude_paths`**: excluding `foo/keep` protects both descendants of `foo/keep` *and* ancestor `foo` itself
- **Tamper-Resistant Activity Age (`max(mtime, ctime)`)**: prevents recently copied trees with preserved old `mtime` (`cp -p` / `rsync -a`) from bypassing the 24h activity guard
- **Live Process, Mount Boundary & Lock Protection**: full `lsof` open-file/CWD inspection, running builder detection (`cargo`, `rustc`, `swift`, `gradle`/`GradleDaemon`, `xcodebuild`, `Xcode`, `qemu-system`/`emulator`), `.hold` / `OWNER-HOLD.json` / `activation.json`, and cross-device mountpoint refusal (`remove_tree_same_dev` never crosses `st_dev`)
- **Per-Item TOCTOU Pre-Delete Re-Verification**: re-runs fresh identity `(st_dev, st_ino)`, Git, process, exclude, and age checks immediately before deleting each item — even if you commit new work while the confirmation dialog is open
- **APFS Local Snapshot Batch Isolation**: refuses deleting local snapshots in the same batch as filesystem removals so snapshots stay intact as a rollback net

### 3. Native APFS Accounting & Multi-Toolchain Scanners
Queries macOS `getattrlist(2)` (`ATTR_CMNEXT_PRIVATESIZE`, `ATTR_CMNEXT_CLONEID`, `ATTR_CMNEXT_CLONE_REFCNT`) + inode hardlink counts in parallel (`rayon`):

- `builds` — Verified Rust Cargo target dirs (standard `target/` and custom names via `.rustc_info.json`), SwiftPM `.build/`, output-verified Gradle `build/` & `.gradle/`, custom Xcode `-derivedDataPath`, and Remotion/Webpack `node_modules/.cache/webpack` (without touching `node_modules`)
- `simulators` — Per-UDID iOS CoreSimulator devices (`xcrun simctl delete <UDID>`, booted devices hard-locked) & Android AVD boot snapshots (locked while emulator is running)
- `updates` — TaroBird update sandboxes (retaining newest `keep_updates = 1` + full Git/secret audit), release staging distributions (`keep_releases = 1`), and maintenance caches
- `xcode` — Xcode `DerivedData`, `DeviceSupport`, and `CoreSimulator/Caches`
- `caches` — Cargo registry cache/git, Gradle, npm, Bun, pnpm, SwiftPM, macOS `~/Library/Caches/pip`, Darwin user `clang` cache, `$TMPDIR/*-ipa-*`, plus opt-in heavier caches (`cargo-xwin`, Playwright, unpacked Cargo `src`)
- `snapshots` — macOS APFS local snapshots (`tmutil` / `diskutil apfs`, opt-in selection) & rotating `auto-*.sqlite` backups (`keep_backups = 2`; manual backups hard-locked)
- `node` & `scratch` *(opt-in)* — Stale `node_modules/` and `*.noindex` scratch sandboxes

## Installation

### Desktop App (`~/Applications/TaroClean.app`) + CLI

```bash
git clone https://github.com/cloveric/taroclean.git
cd taroclean

# Install the CLI + TUI (`taroclean`)
cargo install --path crates/taroclean-cli

# Build & install the native macOS desktop app (`~/Applications/TaroClean.app`)
./scripts/bundle-macos-app.sh
```

Or install the CLI directly from GitHub:

```bash
cargo install --git https://github.com/cloveric/taroclean taroclean
```

## Quick Start

```bash
# 1. Launch the native pure-Rust desktop GUI
open ~/Applications/TaroClean.app
taroclean gui

# 2. Launch the full-screen interactive terminal TUI
taroclean
taroclean ui --trash                 # start TUI in macOS Trash mode

# 3. Fast pipeable CLI scan report (read-only)
taroclean scan
taroclean scan --insights            # include read-only large storage consumers
taroclean scan --all --json          # machine-readable JSON including opt-in categories

# 4. Scriptable CLI cleanup (dry-run first, then apply)
taroclean clean --category updates,builds,xcode --dry-run
taroclean clean --category updates,builds,xcode --apply --yes
taroclean clean --trash --apply      # move to macOS Trash instead of permanent delete

# 5. Exact APFS clone + hardlink space estimator
taroclean freed ~/tarobird-update.noindex ~/dev-cache/my-target.noindex --breakdown

# 6. Inspect, delete, or thin macOS APFS local snapshots & rotating backups
taroclean snapshots
taroclean snapshots thin 50G --apply
taroclean snapshots delete --all --apply

# 7. Top clone-aware disk consumers & config management
taroclean top ~/dev-cache -n 20
taroclean config init
taroclean config show
```

## Platform Support

- **macOS (Apple Silicon & Intel)**: Full support including the native GPUI desktop app (`TaroClean.app`), APFS `getattrlist` clone accounting, `lsof` open-file protection, `/usr/bin/trash`, `tmutil` / `diskutil apfs` snapshot management, and `xcrun simctl`.
- **Linux / other Unix**: `taroclean-core` and `taroclean` (CLI + Ratatui TUI) compile and run cleanly with inode hardlink deduplication and cross-platform build/cache scanners.

## License

[MIT](./LICENSE)
