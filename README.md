# taroclean

A fast, pure-Rust, **APFS clone-aware** disk cleanup CLI built for [TaroBird](https://github.com/cloveric/tarobird) and multi-toolchain macOS development (Rust, Swift, Android/Gradle, Xcode, Node).

[简体中文说明](./README.zh-CN.md)

## Why `taroclean`?

Developing TaroBird (and Rust/Swift/Android/Node apps on macOS) quickly accumulates hundreds of gigabytes of update sandboxes, release staging trees, `target/` / `.build/` / Gradle caches, Xcode DerivedData, CoreSimulator artifacts, SQLite backups, and APFS local snapshots.

Standard `du -sh` also **dramatically misleads on APFS**: Copy-on-Write clones (`cp -c`) and hardlinks can make a folder look like 600+ GiB while deleting it alone frees only 25 GiB — yet deleting the clone siblings together frees 170+ GiB.

`taroclean` solves both:

- **Native APFS Clone & Hardlink Accounting** — Queries macOS `getattrlist(2)` (`ATTR_CMNEXT_PRIVATESIZE`, `ATTR_CMNEXT_CLONEID`, `ATTR_CMNEXT_CLONE_REFCNT`) plus inode link counts in parallel (`rayon`), reporting:
  - **Apparent** size (like `du`)
  - **Reclaimable** bytes actually freed if deleted alone
  - **Shared** bytes held by clones/hardlinks elsewhere
  - **Combined Reclaimable + Clone Synergy Bonus** when deleting multiple targets together
- **TaroBird-Aware + Multi-Toolchain Scanners**:
  - `updates` — `~/tarobird-update.noindex/*`, `~/Library/Application Support/TaroBirdRelease.noindex/{distribution-*,preflight-*,scripts-rc*}` (keeps newest releases & config/receipts), `~/Library/Caches/tarobird-mbp-maintenance.noindex/*`
  - `builds` — Verified Rust `target/` / `target.noindex/` / `*-target.noindex`, SwiftPM `.build/`, Android Gradle `.gradle/` & `build/`, and custom Xcode `-derivedDataPath` directories (across dev roots and TaroBird bot workspaces)
  - `xcode` — Xcode `DerivedData`, `DeviceSupport`, `CoreSimulator/Caches`, and unavailable CoreSimulator devices (`xcrun simctl delete unavailable`)
  - `snapshots` — macOS APFS / Time Machine local snapshots (`tmutil` / `diskutil apfs`) and TaroBird host SQLite auto-backups (keeps newest N)
  - `caches` — Cargo, Gradle, npm, Bun, pnpm, SwiftPM, Xcode, Playwright, pip/uv, and `~/Library/Caches/com.taro*`
  - `node` *(opt-in)* — `node_modules/` directories
  - `scratch` *(opt-in)* — Stale `*.noindex` scratch sandboxes (automatically protects dirty Git repos)
- **Safety First**:
  - Read-only `scan` by default; `clean` previews or launches an interactive picker unless `--apply --yes` is explicitly given
  - Respects `min_age` (default `6h`), `OWNER-HOLD.json`, active `.maintenance.lock` (`flock`), running build tools (`cargo`, `rustc`, `swiftc`, `xcodebuild`, `gradle`, `tauri`), and dirty Git working trees
  - Optional `--trash` mode using macOS `/usr/bin/trash` (with `.noindex` envelope wrapping for `.app` bundles so Spotlight doesn't re-index them)
  - Hard refusals on `/`, `$HOME`, `/Applications`, `/System`, and symlinks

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
# 1. Read-only scan of all default safe categories
taroclean
taroclean scan --all                 # also include opt-in categories (node, scratch)
taroclean scan --min-age 0 --json    # machine-readable JSON report

# 2. Interactive cleanup (multi-select + live combined APFS reclaimable estimate)
taroclean clean

# 3. Non-interactive cleanup (dry-run first, then apply)
taroclean clean --category updates,builds,xcode --dry-run
taroclean clean --category updates,builds,xcode --apply --yes
taroclean clean --trash --apply      # move to macOS Trash instead of permanent delete

# 4. Exact APFS clone + hardlink space estimator (replaces ad-hoc `du` / scripts)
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

## Configuration

Run `taroclean config init` to generate `~/.config/taroclean/config.toml`:

```toml
dev_roots = ["~/work", "~/projects", "~/dev-cache"]
scratch_roots = ["~/dev-cache"]
tarobird_update_root = "~/tarobird-update.noindex"
tarobird_release_root = "~/Library/Application Support/TaroBirdRelease.noindex"
tarobird_maintenance_root = "~/Library/Caches/tarobird-mbp-maintenance.noindex"
tarobird_host_root = "~/Library/Application Support/com.tarocub.client/host"
exclude_paths = []
min_age = "6h"
keep_backups = 2
keep_releases = 1
max_depth = 5
```

## Platform Support

- **macOS (Apple Silicon & Intel)**: Full support including native APFS `getattrlist` clone accounting, `/usr/bin/trash`, `tmutil` / `diskutil apfs` snapshot management, and `xcrun simctl`.
- **Linux / other Unix**: Compiles and runs cleanly with inode hardlink deduplication and cross-platform build/cache scanners.

## License

[MIT](./LICENSE)
