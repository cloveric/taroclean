# taroclean

纯 Rust 编写、支持 **macOS APFS 克隆（Copy-on-Write）精确核算** 的磁盘清理工具，专为 [TaroBird](https://github.com/cloveric/tarobird) 日常开发与多工具链（Rust / Swift / Android Gradle / Xcode / Node）磁盘瘦身设计。

[English README](./README.md)

## 为什么做 `taroclean`？

开发 TaroBird 及配套生态项目时，磁盘很容易被各种临时产物吃满：更新沙盒、发版暂存目录、Rust `target/`、Swift `.build/`、Android Gradle 缓存、Xcode DerivedData、CoreSimulator 模拟器、SQLite 自动备份以及 macOS APFS 本地快照。

而且在 macOS APFS 上，传统的 `du -sh` 往往会严重误导：由于 CoW 克隆（`cp -c`）和硬链接共用数据块，一个目录表面看有 600+ GiB，单独删掉可能只腾出 25 GiB；但如果把共用克隆的几个目录**一起删掉**，则能一次性腾出 170+ GiB。

`taroclean` 解决这两个核心痛点：

- **原生 APFS 克隆 + 硬链接精确核算**：直接调用 macOS `getattrlist(2)`（`ATTR_CMNEXT_PRIVATESIZE`、`ATTR_CMNEXT_CLONEID`、`ATTR_CMNEXT_CLONE_REFCNT`）并结合 `rayon` 多线程并行扫描，精确区分：
  - **表面大小（Apparent）**：类似 `du` 的分配块总和
  - **删后可腾（Reclaimable）**：单独删除后真正能释放的字节数
  - **与外部共用（Shared）**：仍被外部克隆或硬链接引用的空间
  - **联合删除额外释放（Clone Synergy Bonus）**：多个候选目录合并删除时因释放整个克隆组而多腾出的空间
- **覆盖 TaroBird 与多语言开发全链路清理分类**：
  - `updates` — `~/tarobird-update.noindex/*`、`~/Library/Application Support/TaroBirdRelease.noindex/{distribution-*,preflight-*,scripts-rc*}`（自动保留最新发版及 `bin/config/profiles/receipts`）、`~/Library/Caches/tarobird-mbp-maintenance.noindex/*`
  - `builds` — 经标记校验的 Rust `target/` / `target.noindex/` / `*-target.noindex`、SwiftPM `.build/`、Android Gradle `.gradle/` 与 `build/`、自定义 Xcode `-derivedDataPath` 目录（同时覆盖开发目录与 TaroBird Bot 工作区）
  - `xcode` — Xcode `DerivedData`、`DeviceSupport`、`CoreSimulator/Caches` 及不可用模拟器清理（`xcrun simctl delete unavailable`）
  - `snapshots` — macOS APFS / Time Machine 本地快照（`tmutil` / `diskutil apfs`）与 TaroBird Host SQLite 历史自动备份（默认保留最新 2 份）
  - `caches` — Cargo、Gradle、npm、Bun、pnpm、SwiftPM、Xcode、Playwright、pip/uv 及 `~/Library/Caches/com.taro*`
  - `node` *（按需开启）* — `node_modules/`
  - `scratch` *（按需开启）* — 过期的 `*.noindex` 临时沙盒目录（自动保护含未提交改动的 Git 仓库）
- **多层安全护栏**：
  - 默认只读扫描；执行清理前必须交互确认或显式传入 `--apply --yes`
  - 默认跳过近 6 小时内修改过的目录（`--min-age 6h`），自动识别 `OWNER-HOLD.json`、活动中的 `.maintenance.lock`（`flock` 检测）、运行中的构建进程及脏 Git 仓库
  - 支持 `--trash` 移入 macOS 废纸篓（对 `.app` 自动包一层 `.noindex` 目录防止 Spotlight 重新索引）
  - 硬拦截 `/`、`$HOME`、`/Applications`、`/System` 与符号链接

## 安装

```bash
cargo install --git https://github.com/cloveric/taroclean
```

或本地克隆编译安装：

```bash
git clone https://github.com/cloveric/taroclean.git
cd taroclean
cargo install --path .
```

## 常用命令

```bash
# 1. 只读扫描默认安全分类
taroclean
taroclean scan --all                 # 同时包含 node 与 scratch 分类
taroclean scan --min-age 0 --json    # 忽略时间阈值并输出 JSON

# 2. 交互式勾选清理（实时计算联合删除可释放空间）
taroclean clean

# 3. 命令行预览与直接清理
taroclean clean --category updates,builds,xcode --dry-run
taroclean clean --category updates,builds,xcode --apply --yes
taroclean clean --trash --apply      # 移入废纸篓而非直接删除

# 4. 单独测算多个目录联合删除真正能腾出多少空间（APFS 克隆感知）
taroclean freed ~/tarobird-update.noindex ~/dev-cache/my-target.noindex --breakdown

# 5. 查看 / 清理 / 瘦身 macOS APFS 本地快照与 TaroBird 历史备份
taroclean snapshots
taroclean snapshots thin 50G --apply
taroclean snapshots delete --all --apply

# 6. 查看某目录下按“删后可腾”排序的空间大户
taroclean top ~/dev-cache -n 20

# 7. 初始化并自定义 ~/.config/taroclean/config.toml
taroclean config init
taroclean config show
```

## 许可证

[MIT](./LICENSE)
