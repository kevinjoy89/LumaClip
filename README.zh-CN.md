<div align="center">

# LumaClip（流光剪）

**一款用 Rust 与 GPUI 构建的快速、本地优先剪切板管理器。**

[![CI](https://github.com/kevinjoy89/LumaClip/actions/workflows/ci.yml/badge.svg)](https://github.com/kevinjoy89/LumaClip/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-MIT-blue.svg)](#许可证)
[![Rust](https://img.shields.io/badge/rust-1.100.1-orange.svg)](rust-toolchain.toml)
[![GPUI](https://img.shields.io/badge/GPUI-0.3.0-5B6CFF.svg)](crates/gpui-shell/Cargo.toml)

[English](README.md) | **简体中文**

</div>

LumaClip 是一款面向 Windows、macOS 和 Linux 的开源桌面剪切板管理器。它会把复制过的内容保存在本机，形成可搜索的历史记录，并尽可能恢复同一内容的多种剪切板格式。平时它常驻后台，需要时再通过快捷键唤起。

## 核心特性

- **快速选择器**：通过全局快捷键唤起，支持键盘和鼠标搜索、预览并恢复最近的剪切板条目。
- **多格式内容**：保存并写回同一条目的多种内容表示，包括纯文本、HTML、RTF、图片、文件和 URI。
- **本地搜索**：使用 SQLite FTS5 候选过滤与模糊评分，覆盖正文、来源应用、URL、文件名和 CJK 文本。
- **历史库管理**：支持浏览、预览、固定、删除和批量清理，并可在当前运行会话内撤销最近的删除操作。
- **自动粘贴**：在权限允许时恢复原前台窗口并尝试粘贴。如果自动粘贴失败，写回剪切板的内容仍会保留，方便手动粘贴。
- **隐私保护**：内容在持久化前经过敏感内容检查，被判定为敏感的信息不会进入历史文件、SQLite、内容表示文件、缩略图、通知或诊断日志。
- **后台任务隔离**：剪切板读写、SQLite 持久化与搜索、缩略图生成和粘贴效果由后台任务处理，避免阻塞界面线程。
- **能力自适应**：当权限或桌面功能不可用时，应用会说明原因并关闭受影响的能力，其余功能继续可用。

## 项目状态

LumaClip 目前处于早期 MVP 阶段，仍在积极开发。应用服务、SQLite 历史与搜索、快速选择器、历史库、平台适配器和打包流程已经实现。macOS arm64 是本机主要验证目标。仓库已配置 Windows、macOS 和 Linux 的 CI 工作流，完整交互式桌面验收、发布加固和稳定性打磨仍在进行中。

在 1.0 之前，API、存储格式、界面行为和平台支持都可能发生变化。

## 平台支持

| 平台 | 实现 | 验证状态 |
| --- | --- | --- |
| Windows | 通过 PowerShell 桥接剪切板，并借助 Windows 消息循环支持全局快捷键。自动粘贴取决于输入权限。 | 适配器和 CI 工作流已接入，真实交互式剪切板与粘贴验收仍待完成。 |
| macOS | 生产入口通过受监督的 `lumaclip-macos-pasteboard-helper` 子进程访问 AppKit 和 `NSPasteboard`。自动粘贴需要辅助功能权限，并通过 System Events 发送粘贴操作。 | 本机主要验证平台，当前覆盖 arm64。分发形态为原生 `.dmg`（内含 ad-hoc 签名的 `LumaClip.app`，不含 Apple Developer ID 公证）与配对的 `-app.tar.gz` 在线更新归档。TCC、辅助功能、自动化、VoiceOver、输入法和跨应用插入仍需人工验收。 |
| Linux X11 | 使用 `x11rb` 实现原生 selection owner，通过 XFixes 监听变化，使用 `xclip` 完成完整读取，以 `xsel` 作为纯文本读取回退，并使用 `xdotool` 支持前台窗口恢复和自动粘贴。 | CI 已配置 Xvfb 集成测试，完整 X11 桌面会话验收仍待完成。 |
| Linux Wayland | 通过 `wl-clipboard-rs` 的 `data-control` 采集并写回剪切板，支持 `wl-paste` 和 `wl-copy` 命令回退。全局快捷键依赖 GlobalShortcuts portal。 | Tier B，不同 compositor 的能力存在差异。自动粘贴和前台窗口恢复当前会降级为不可用，GNOME、KDE 和 Hyprland 的实机验证仍待完成。 |

## 从源码构建

### 前置条件

- Rust `1.100.1`，版本由 `rust-toolchain.toml` 固定，`rustup` 会自动安装
- Git
- macOS 需要安装 Xcode Command Line Tools
- Windows 使用 PowerShell 作为剪切板桥接
- Linux 需要安装下面的原生构建依赖和桌面辅助工具

在 Debian 或 Ubuntu 上安装原生构建依赖。

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  pkg-config libfontconfig1-dev libfreetype-dev \
  libwayland-dev libxkbcommon-dev libxkbcommon-x11-dev \
  libx11-dev libxcb1-dev libxfixes-dev libxrandr-dev \
  libxi-dev libxcursor-dev
```

运行时，X11 使用 `xclip` 或 `xsel` 读取剪切板，并使用 `xdotool` 恢复前台窗口和执行自动粘贴。Wayland 的命令回退路径依赖 `wl-clipboard`。

### 克隆与编译

克隆仓库并构建整个工作区。

```bash
git clone https://github.com/kevinjoy89/LumaClip.git
cd LumaClip
cargo build --release --workspace --all-features --locked
```

启动原生应用。

```bash
cargo run --release -p lumaclip-gpui-shell --features native-gpui --bin lumaclip-native --locked
```

### 打包发布物

在当前平台执行对应脚本，归档和同名 `.sha256` 文件会输出到 `dist/`。

在 macOS 和 Linux 上执行。

```bash
LUMACLIP_VERSION=0.1.0 bash scripts/release/package.sh
```

在 Windows 上执行。

```powershell
$env:LUMACLIP_VERSION = "0.1.0"
pwsh ./scripts/release/package.ps1
```

macOS 打包流程会构建 ad-hoc 签名的原生 `LumaClip.app`（`Contents/MacOS/` 同目录包含 `lumaclip-native` 与 `lumaclip-macos-pasteboard-helper`），生成内含 `Applications` 快捷方式的压缩 `.dmg` 安装包，并产出配对的 `-app.tar.gz` 在线更新归档。因未进行 Apple Developer ID 签名与公证，首次打开可能需要在 **系统设置 → 隐私与安全性** 点击“仍要打开”，或执行 `xattr -dr com.apple.quarantine /Applications/LumaClip.app`。校验、安装、卸载、恢复和真实桌面测试命令见 [docs/release.md](docs/release.md)。

## 使用方法

1. 启动 `lumaclip-native`。应用会常驻后台并采集剪切板变化，暂停采集期间除外。
2. 按配置的全局快捷键打开快速选择器，使用键盘或鼠标搜索并选择条目。
3. 将条目写回剪切板。开启自动粘贴且平台支持时，LumaClip 会恢复原前台窗口并尝试粘贴。如果粘贴失败，写回的剪切板内容仍会保留，可以手动粘贴。
4. 打开历史库浏览、预览、固定、删除和清理记录。当前运行会话内可以撤销最近的删除。
5. 在设置中调整暂停采集、来源应用忽略规则、主题、语言和快捷键。

## 隐私

LumaClip 坚持本地优先，不提供账号、云同步、远程中继或遥测。

被判定为敏感的内容会在持久化前排除，不会进入历史文件、SQLite、内容表示文件、缩略图、通知正文或诊断日志。恢复采集后不会补录暂停期间的内容，来源应用忽略规则在重启后继续生效。

与任何剪切板管理器一样，处理高度敏感内容时建议先暂停采集。

| 平台 | 默认数据目录 |
| --- | --- |
| Windows | `%LOCALAPPDATA%\LumaClip` |
| macOS | `~/Library/Application Support/LumaClip` |
| Linux | `${XDG_DATA_HOME:-$HOME/.local/share}/LumaClip` |

卸载器默认保留历史与设置，显式清理数据的选项记录在 [docs/release.md](docs/release.md)。

## 架构

LumaClip 以 Rust workspace 组织，核心应用服务通过平台适配器接入系统能力。GPUI 线程负责维护界面投影并执行必须留在主线程的平台动作，后台任务负责剪切板读写、SQLite 持久化与搜索、缩略图生成和粘贴效果。SQLite 是已提交历史的权威存储。

| Crate | 职责 |
| --- | --- |
| `clipboard-domain` | 共享的剪切板与历史领域类型 |
| `lumaclip-application` | 应用服务、SQLite 与 FTS5 历史、平台适配器和后台任务 |
| `lumaclip-gpui-shell` | GPUI 常驻壳层、快速选择器、历史库和 `lumaclip-native` |
| `lumaclip-macos-accessibility` | macOS 辅助功能进程信任与焦点窗口令牌的安全边界 |
| `lumaclip-windows-message-loop` | 为全局快捷键工作线程提供 Windows 消息循环 |

Rust + GPUI 的选择理由见 [ADR-0001](docs/adr/0001-rust-gpui-local-first.md)。

## 开发

提交改动前执行以下检查。

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
```

运行确定性的性能基准。

```bash
bash scripts/benchmark/run.sh
```

真实操作系统剪切板、全局快捷键和桌面集成测试在默认测试中标记为 ignored。请在可交互的桌面会话中按照 [docs/release.md](docs/release.md) 显式执行。

## 文档

| 文档 | 内容 |
| --- | --- |
| [平台能力与降级说明](docs/platform-capabilities.md) | 平台能力矩阵、权限要求和降级行为 |
| [发布与恢复说明](docs/release.md) | 构建、打包、安装、卸载、恢复和真实桌面测试 |
| [性能基准方法](docs/performance-benchmark.md) | 基准范围、指标定义和测量结果 |
| [跨平台 UI/UX 规范](docs/ui-ux-spec.md) | 交互流程、视觉规范和无障碍要求 |
| [Rust + GPUI 架构决策](docs/adr/0001-rust-gpui-local-first.md) | 技术路线、本地优先边界和取舍 |
| [GPUI 与 Tauri 架构对比](docs/architecture-comparison-gpui-tauri.md) | 架构方案对比与评估依据 |
| [领域术语表](GLOSSARY.md) | 产品领域术语及统一定义 |

## 参与贡献

欢迎提交 Issue 和 Pull Request。对于较大的改动，请先通过 Issue 讨论设计方案和平台影响。行为变更需要补充对应测试，并遵循文档中的平台能力与隐私边界。

提交 Pull Request 前，请运行“开发”一节中的检查。

## 许可证

本项目采用 [MIT License](LICENSE) 许可。
