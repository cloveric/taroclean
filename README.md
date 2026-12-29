# taroclean

A fast, pure-Rust, **APFS clone-aware** disk cleanup **TUI & CLI** built for [TaroBird](https://github.com/cloveric/tarobird) and multi-toolchain macOS development (Rust, Swift, Android/Gradle, Xcode, Node).

[简体中文说明](./README.zh-CN.md)

## Why `taroclean`?

Developing TaroBird (and Rust/Swift/Android/Node apps on macOS) quickly accumulates hundreds of gigabytes of update sandboxes, release staging trees, `target/` / `.build/` / Gradle caches, custom Xcode `-derivedDataPath` dirs, CoreSimulator artifacts, SQLite auto-backups, and APFS local snapshots.

Standard `du -sh` also **dramatically misleads on APFS**: Copy-on-Write clones (`cp -c`) and hardlinks can make a folder look like 600+ GiB while deleting it alone frees only 25 GiB — yet deleting the clone siblings together frees 170+ GiB.

`taroclean` solves both with an interactive terminal dashboard and strict multi-layer safety guards:

- **Full-Screen Interactive TUI (`ratatui`)** — Run `taroclean` in any terminal:
  - Starts with **0 items pre-selected** so you always have 100% explicit control
  - Live **Disk Usage Gauge** projecting free space before/after cleanup as you toggle items
  - Category tabs (`All`, `Updates`, `Builds`, `Xcode`, `Snapshots`, `Caches`, `Node`, `Scratch`), fuzzy filter (`/`), sorting (`s`), permanent **Pin/Exclude (`x`)** into `config.toml`, soft-guard unlock (`u`), and instant Trash vs Permanent Delete toggle (`t`)
  - Live **Safety & APFS Inspector** showing exact recursive age, clone synergy bonus, and why each item is safe or locked
  - Centered confirmation modal listing exact targets + real-time background progress bar + measured before/after `statvfs` disk delta
- **Native APFS Clone & Hardlink Accounting** — Queries macOS `getattrlist(2)` (`ATTR_CMNEXT_PRIVATESIZE`, `ATTR_CMNEXT_CLONEID`, `ATTR_CMNEXT_CLONE_REFCNT`) plus inode link counts in parallel (`rayon`), reporting **Apparent**, **Reclaimable**, **Shared**, and **Combined Reclaimable + Clone Synergy Bonus**.
- **TaroBird-Aware + Multi-Toolchain Scanners**:
  - `updates` — `~/tarobird-update.noindex/*`, `~/Library/Application Support/TaroBirdRelease.noindex/{distribution-*,preflight-*,scripts-rc*}` (keeps newest releases & config/receipts), `~/Library/Caches/tarobird-mbp-maintenance.noindex/*`
  - `builds` — Verified Rust `target/` / `target.noindex/` / `*-target.noindex`, SwiftPM `.build/`, Android Gradle `.gradle/` & output-verified `build/`, and custom Xcode `-derivedDataPath` directories (across dev roots and TaroBird bot workspaces)
  - `xcode` — Xcode `DerivedData`, `DeviceSupport`, `CoreSimulator/Caches`, and unavailable CoreSimulator devices (`xcrun simctl delete unavailable`)
  - `snapshots` — macOS APFS / Time Machine local snapshots (`tmutil` / `diskutil apfs`) and rotating `auto-*.sqlite` TaroBird host backups (keeps newest N; manually named backups are hard-locked)
  - `caches` — Cargo, Gradle, npm, Bun, pnpm, SwiftPM, Xcode, Playwright, pip/uv, and `~/Library/Caches/com.taro*`
  - `node` *(opt-in)* — `node_modules/` directories
  - `scratch` *(opt-in)* — Stale `*.noindex` scratch sandboxes
- **Big & Obvious Only, Skip Anything Doubtful**:
  - Defaults to **`min_size = 100 MiB`** and **`min_age = 24h`**, surfacing only large, 100% regenerable targets (Rust `target/`, Swift `.build/`, Gradle output `build/`, Xcode DerivedData, update sandboxes, APFS local snapshots, and global package caches)
  - Questionable directories (`scratch` `*.noindex`, `node_modules`, Playwright browsers, unpacked Cargo `src`) are **excluded by default** and only shown when you explicitly pass `--all` or `-c`
  - **Hard Locks (never bypassed even by `--force`)**:
    - Nested Git repo audit (up to depth 3): protects repos with uncommitted changes, **unpushed local commits**, or stashes
    - Active process detection via `/bin/ps` + `lsof -d cwd,txt` (protects open shells, editors, daemons, and running builders)
    - `OWNER-HOLD.json` (ancestors + nested), active `.maintenance.lock` (`flock`), pending TaroBird `activation.json`, manually named backups, and latest retained releases/backups
    - Hard filesystem refusals on `/`, `$HOME`, `/Applications`, `/System`, `~/Desktop`, `~/Documents`, `~/.ssh`, `~/.gnupg`, `~/Library/Keychains`, and symlinks
  - **Exact Recursive Age**: Tracks the newest mtime of *every* file inside each subtree during the APFS walk (default `min_age = 6h`)
  - **TOCTOU Pre-Delete Re-Verification**: Right before removing each item, re-verifies `(st_dev, st_ino)` identity, active processes, and hold receipts

## Installation

```bash
cargo install --git https://github.com/cloveric/taroclean
```

Or build from a local checkout:

```bash
git clone https://github.com/cloveric/taroclean.git
cd taroclean
cargo install --path .
```

## Quick Start

```bash
# 1. Launch full-screen interactive TUI dashboard (default in a terminal)
taroclean
taroclean ui --trash                 # start TUI in macOS Trash mode

# 2. Fast pipeable CLI scan report (read-only)
taroclean scan
taroclean scan --all                 # include opt-in categories (node, scratch)
taroclean scan --min-age 0 --json    # machine-readable JSON report

# 3. Scriptable CLI cleanup (dry-run first, then apply)
taroclean clean --category updates,builds,xcode --dry-run
taroclean clean --category updates,builds,xcode --apply --yes
taroclean clean --trash --apply      # move to macOS Trash instead of permanent delete

# 4. Exact APFS clone + hardlink space estimator
taroclean freed ~/tarobird-update.noindex ~/dev-cache/my-target.noindex --breakdown

# 5. Inspect, delete, or thin macOS APFS local snapshots & TaroBird host backups
taroclean snapshots
taroclean snapshots thin 50G --apply
taroclean snapshots delete --all --apply

# 6. Top clone-aware disk consumers under any directory
taroclean top ~/dev-cache -n 20

# 7. Customize scan roots & retention policies
taroclean config init
taroclean config show
```

## TUI Keyboard Shortcuts

| Key | Action |
|---|---|
| `↑` / `↓` or `j` / `k` | Move selection |
| `Space` | Toggle item for cleanup |
| `Tab` / `←` `→` / `1`–`8` | Switch category tab |
| `a` / `n` | Select all / none in current tab |
| `/` | Live filter by path, label, category, or lock reason |
| `s` | Cycle sort (`Reclaimable` / `Apparent` / `Age` / `Name`) |
| `p` | Show / hide protected items |
| `t` | Switch Permanent Delete ↔ macOS Trash |
| `r` | Rescan disk |
| `Enter` / `d` | Open confirmation modal & clean |
| `q` / `Esc` | Quit |

## Platform Support

- **macOS (Apple Silicon & Intel)**: Full support including native APFS `getattrlist` clone accounting, `lsof` active-CWD protection, `/usr/bin/trash`, `tmutil` / `diskutil apfs` snapshot management, and `xcrun simctl`.
- **Linux / other Unix**: Compiles and runs cleanly with inode hardlink deduplication, full Ratatui TUI, and cross-platform build/cache scanners.

## License

[MIT](./LICENSE)
