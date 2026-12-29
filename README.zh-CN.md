# taroclean

纯 Rust 编写、支持 **macOS APFS 克隆（Copy-on-Write）精确核算** 的磁盘清理 **TUI 交互面板 & CLI 工具**，专为 [TaroBird](https://github.com/cloveric/tarobird) 日常开发与多工具链（Rust / Swift / Android Gradle / Xcode / Node）磁盘瘦身设计。

[English README](./README.md)

## 为什么做 `taroclean`？

开发 TaroBird 及配套生态项目时，磁盘很容易被各种临时产物吃满：更新沙盒、发版暂存目录、Rust `target/`、Swift `.build/`、Android Gradle 缓存、自定义 Xcode `-derivedDataPath`、CoreSimulator 模拟器、SQLite 自动备份以及 macOS APFS 本地快照。

而且在 macOS APFS 上，传统的 `du -sh` 往往会严重误导：由于 CoW 克隆（`cp -c`）和硬链接共用数据块，一个目录表面看有 600+ GiB，单独删掉可能只腾出 25 GiB；但如果把共用克隆的几个目录**一起删掉**，则能一次性腾出 170+ GiB。

`taroclean` 提供专业交互界面与纵深防误删机制：

- **全屏交互式 TUI 面板（`ratatui`）** —— 终端直接输入 `taroclean` 启动：
  - **默认 0 勾选启动**，绝不替你默认选中任何目录，每一项都由你自主勾选
  - 顶部实时**磁盘占用进度条**，勾选条目时动态预演清理后的可用空间
  - 分类标签页（`All / Updates / Builds / Xcode / Snapshots / Caches / Node / Scratch`）、实时搜索过滤（`/`）、多维排序（`s`）、一键永久**锁定排除（`x` 写入 `config.toml`）**、单项解锁软保护（`u`）、一键切换永久删除 / 废纸篓模式（`t`）
  - 右侧**安全与 APFS 详情检查器**：展示最深层文件递归修改时间、克隆联合释放收益，以及每一条保护锁的具体原因
  - 居中二次确认弹窗（预览具体待删条目清单）+ 后台实时清理进度条 + 清理前后 `statvfs` 实测释放增量
- **原生 APFS 克隆 + 硬链接精确核算**：调用 macOS `getattrlist(2)` 并行核算表面大小、单独可腾、外部共用与联合删除额外释放（**Clone Synergy Bonus**）。
- **只清“大坨且 100% 确定安全”的产物，疑似的一律跳过**：
  - 默认 **`min_size = 100 MiB`**、**`min_age = 24h`**，直接忽略零碎小缓存，只聚焦几百 MB～几十 GB 的明显构建产物、更新沙盒、快照与全局包缓存
  - 可能有疑虑的目录（`*.noindex` 临时目录、`node_modules`、Playwright 浏览器、Cargo 解压源码、正在运行的 App 运行缓存）**默认完全不纳入**，仅在显式传入 `--all` 或 `-c` 时显示
  - **硬安全锁（即使 `--force` 也不可绕过）**：
    - 递归 Git 仓库审计（深度 3 层）：自动锁定含未提交改动、**未推送本地提交（unpushed commits）** 或 stash 的仓库
    - 活动进程保护（`/bin/ps` + `lsof -d cwd,txt`）：自动锁定任何终端/编辑器/服务当前工作目录或正在运行的构建工具相关缓存
    - 自动识别 `OWNER-HOLD.json`（上级与内部）、活动中的 `.maintenance.lock`（`flock`）、未完成的 `activation.json`、手动命名备份及最新保留的发版/自动备份
    - 硬拦截 `/`、`$HOME`、`/Applications`、`/System`、`~/Desktop`、`~/Documents`、`~/.ssh`、`~/.gnupg`、`~/Library/Keychains` 与符号链接
  - **全子树精确递归时间检查**：在 APFS 遍历时直接记录最深层文件的最新 `mtime`（默认保护近 6 小时内变动目录）
  - **删除前 TOCTOU 二次校验**：执行删除每个条目前重新核验 `(st_dev, st_ino)`、活动进程与锁文件，杜绝竞态误删

## 安装

```bash
cargo install --git https://github.com/cloveric/taroclean
```

或本地克隆安装：

```bash
git clone https://github.com/cloveric/taroclean.git
cd taroclean
cargo install --path .
```

## 常用命令

```bash
# 1. 启动全屏交互式 TUI 面板（终端下默认进入）
taroclean
taroclean ui --trash                 # 默认以废纸篓模式打开 TUI

# 2. 快速只读扫描表格（适合管道与脚本）
taroclean scan
taroclean scan --all                 # 同时扫描 node 与 scratch
taroclean scan --min-age 0 --json    # 忽略时间阈值并输出 JSON

# 3. 命令行预览与直接清理
taroclean clean -c updates,builds,xcode --dry-run
taroclean clean -c updates,builds,xcode --apply --yes
taroclean clean --trash --apply      # 移入 macOS 废纸篓而非直接删除

# 4. 测算多个目录联合删除真正能腾出多少空间（APFS 克隆感知）
taroclean freed ~/tarobird-update.noindex ~/dev-cache/my-target.noindex --breakdown

# 5. 查看 / 清理 / 瘦身 macOS APFS 本地快照与 TaroBird 历史备份
taroclean snapshots
taroclean snapshots thin 50G --apply
taroclean snapshots delete --all --apply

# 6. 查看某目录下按“删后可腾”排序的空间大户 / 自定义配置
taroclean top ~/dev-cache -n 20
taroclean config init
```

## TUI 快捷键

| 按键 | 功能 |
|---|---|
| `↑` / `↓` 或 `j` / `k` | 上下移动光标 |
| `Space` | 勾选 / 取消勾选当前条目 |
| `Tab` / `←` `→` / `1`–`8` | 切换分类标签页 |
| `a` / `n` | 全选 / 全不选当前标签页内可清理项 |
| `/` | 实时按路径 / 名称 / 锁定原因过滤 |
| `s` | 切换排序（可释放 / 表面大小 / 时间 / 名称） |
| `p` | 显示 / 隐藏已保护条目 |
| `t` | 切换永久删除 ↔ 移入 macOS 废纸篓 |
| `r` | 重新扫描磁盘 |
| `Enter` / `d` | 打开确认弹窗执行清理 |
| `q` / `Esc` | 退出 |

## 许可证

[MIT](./LICENSE)
