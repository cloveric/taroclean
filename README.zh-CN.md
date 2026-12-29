# taroclean

纯 Rust 编写、支持 **macOS APFS 克隆（Copy-on-Write）精确核算** 的磁盘清理 **原生桌面 GUI、终端 TUI 与 CLI 工具**，专为 [TaroBird](https://github.com/cloveric/tarobird) 日常开发与多工具链（Rust / Swift / Android Gradle / Xcode / Node）磁盘瘦身设计。

[English README](./README.md)

## 为什么做 `taroclean`？

开发 TaroBird 及配套生态项目时，磁盘很容易被各种大块缓存和临时产物吃满：更新沙盒、发版暂存目录、Rust `target/`（以及自定义命名的 Cargo target 目录）、Swift `.build/`、Android Gradle 缓存、自定义 Xcode `-derivedDataPath`、iOS CoreSimulator 模拟器、Webpack `.cache`、SQLite 自动备份以及 macOS APFS 本地快照。

而且在 macOS APFS 上，传统的 `du -sh` 往往会严重误导：由于 CoW 克隆（`cp -c`）和硬链接共用数据块，一个目录表面看有 600+ GiB，单独删掉可能只腾出 25 GiB；但如果把共用克隆的几个目录**一起删掉**，则能一次性腾出 170+ GiB。

`taroclean` 提供原生桌面客户端、全屏终端 TUI、脚本化 CLI 以及纵深零误删引擎：

### 1. 纯 Rust 原生 macOS 桌面应用（`TaroClean.app`，基于 GPUI）
- **浅色 / 深色毛玻璃原生外观**：透明融合 macOS 标题栏、三栏主从布局、顶部实时磁盘容量预演条
- **默认 0 勾选 + 点行与勾选严格分离**：打开时绝不替你默认选中任何条目；点击整行只在右侧检查详情，只有点击复选框才会勾选
- **APFS 克隆家族一键联动**：自动识别共享克隆块的目录家族，支持一键勾选整组以释放额外克隆协同空间
- **两步安全删除（10 秒一键撤销）**：默认先原子重命名暂存至同卷隐藏区，底部弹出 **10 秒倒计时撤销条**，随时可无损瞬间恢复（若中途意外关闭窗口也会自动全部恢复）；也可随时切换为移入 macOS 废纸篓
- **右侧安全检查器 & 永久排除**：支持一键「在访达中打开」、复制路径、查看安全审计清单、以及一键「永久加入排除清单」（直接持久化至 `~/.config/taroclean/config.toml`）
- **磁盘大户（只读）视角**：集中定位聊天附件、AI 会话记录、HuggingFace 模型等大体积非缓存目录，仅提供「访达打开」，绝无删除按钮

### 2. 多层零误删安全护栏
默认只聚焦 **明显且可 100% 重建的大块空间**（`min_size = 100 MiB`、`min_age = 24h`），任何有疑虑的目录直接跳过或硬锁定：

- **任意深度单遍 Git 与 Worktree 审计**：扫描子树任意层级的 `.git`，自动硬锁定未提交改动、stash、**未推送本地提交（含游离 `HEAD`）** 以及**被外部进行中 Git Worktree 依赖的主仓库**
- **密钥与已签名发布产物硬锁**：自动识别 `.env`、`*.jks`、`*.keystore`、`*.p12`、`*.pem`、`id_rsa` 等敏感文件，以及 `.dmg`、`.pkg`、`.ipa`、`.aab`、`.apk`、`.app` 等签名/安装包——即使被 `.gitignore` 忽略或位于 `target/`、`build/` 内也会硬锁定
- **Gradle `build/` 跟踪文件保护**：通过 `git ls-files` 核实目录内不含 Git 跟踪的源码或依赖文件
- **双向 `exclude_paths` 保护**：把 `foo/keep` 加入排除清单后，不仅 `foo/keep` 内部受保护，其父目录 `foo` 也会同步被拦截
- **防伪造活跃时间（`max(mtime, ctime)`）**：即使用 `cp -p` / `rsync -a` 拷贝进来并保留了旧 `mtime`，依然会被 24 小时保护窗口拦下
- **实时进程、挂载卷与文件锁检查**：完整 `lsof` 扫描打开文件与工作目录，检测运行中的编译/模拟器进程（`cargo`/`rustc`/`swift`/`GradleDaemon`/`Xcode`/`qemu-system`/`emulator`），识别 `.hold` / `OWNER-HOLD.json` / `activation.json`，并严格禁止跨设备挂载点删除
- **逐项删除前 TOCTOU 实时复检**：即使你在二次确认弹窗打开期间刚刚做了一次新 commit，执行删除前对每一项的实时二次核验依然会精准拦截并跳过该目录
- **APFS 本地快照分批隔离**：禁止在同一批次中混合删除普通文件与本地快照，确保快照始终可作为最后一道回滚兜底

### 3. 原生 APFS 核算与多工具链扫描器
调用 macOS `getattrlist(2)` 并行核算逻辑大小、单独可腾、共享块与克隆协同收益：

- `builds` — 经指纹校验的 Rust Cargo target 目录（支持非标准命名，按 `.rustc_info.json` 识别）、SwiftPM `.build/`、产物校验过的 Gradle `build/` 与 `.gradle/`、自定义 Xcode `-derivedDataPath`，以及 Remotion/Webpack `node_modules/.cache/webpack`（不动 `node_modules` 本体）
- `simulators` — 按单个 UDID 列出的 iOS CoreSimulator 模拟器（运行中硬锁）与 Android AVD 启动快照（模拟器运行时硬锁）
- `updates` — TaroBird 更新沙盒（自动保留最新 `keep_updates = 1` 份 + 完整 Git/密钥审计）、历史发布目录（`keep_releases = 1`）与维护缓存
- `xcode` — Xcode `DerivedData`、`DeviceSupport` 与 `CoreSimulator/Caches`
- `caches` — Cargo、Gradle、npm、Bun、pnpm、SwiftPM、macOS `~/Library/Caches/pip`、Darwin `clang` 缓存、`$TMPDIR/*-ipa-*`，以及可选的离线重缓存（`cargo-xwin`、Playwright、Cargo 解压源码）
- `snapshots` — macOS APFS 本地快照（默认不自动勾选）与轮转 `auto-*.sqlite` 自动备份（保留最新 `keep_backups = 2` 份，手动备份永久硬锁）
- `node` / `scratch` *（可选）* — 陈旧 `node_modules/` 与 `*.noindex` 临时沙盒

## 安装

### 安装原生桌面应用（`~/Applications/TaroClean.app`）与命令行工具

```bash
git clone https://github.com/cloveric/taroclean.git
cd taroclean

# 安装 CLI 与终端 TUI（taroclean）
cargo install --path crates/taroclean-cli

# 编译并打包安装 macOS 原生桌面客户端（~/Applications/TaroClean.app）
./scripts/bundle-macos-app.sh
```

或仅安装命令行与 TUI：

```bash
cargo install --git https://github.com/cloveric/taroclean taroclean
```

## 常用方式

```bash
# 1. 打开纯 Rust 原生 macOS 桌面应用（也可直接在聚焦搜索 / 访达应用程序中打开 TaroClean）
open ~/Applications/TaroClean.app
taroclean gui

# 2. 启动终端全屏交互式 TUI 面板
taroclean
taroclean ui --trash                 # 默认以废纸篓模式打开 TUI

# 3. 快速只读扫描（适合命令行查看与管道脚本）
taroclean scan
taroclean scan --insights            # 同时展示只读磁盘大户
taroclean scan --all --json          # 包含可选项并输出 JSON

# 4. 命令行预览与清理
taroclean clean -c updates,builds,xcode --dry-run
taroclean clean -c updates,builds,xcode --apply --yes
taroclean clean --trash --apply      # 移入 macOS 废纸篓而非直接删除

# 5. 精确测算多个目录联合删除能腾出多少空间（APFS 克隆感知）
taroclean freed ~/tarobird-update.noindex ~/dev-cache/my-target.noindex --breakdown

# 6. 查看 / 清理 / 瘦身 macOS APFS 本地快照与自动备份
taroclean snapshots
taroclean snapshots thin 50G --apply
taroclean snapshots delete --all --apply

# 7. 查看空间大户 / 管理配置
taroclean top ~/dev-cache -n 20
taroclean config init
```

## 许可证

[MIT](./LICENSE)
