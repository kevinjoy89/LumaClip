# 平台能力与降级说明

LumaClip 的核心历史和搜索逻辑在 Rust 服务层运行，平台适配器通过端口接入。能力缺失时只关闭受影响的功能，并在设置和能力状态中说明原因。

## 基线平台

| 平台 | 剪切板监听与写回 | 全局快捷键 | 自动粘贴 | 来源应用 | 状态 |
| --- | --- | --- | --- | --- | --- |
| Windows | Tier A 文本闭环 | 由平台权限和注册结果决定 | 由输入权限决定 | 可用时显示进程标识 | 完整基线 |
| macOS | Tier A 文本闭环 | 由注册结果决定 | 需要 Accessibility 权限 | 可用时显示进程标识 | 完整基线 |
| Linux X11 | Tier A 文本闭环 | 由 X11 环境决定 | 由窗口能力决定 | 可用时显示，缺失时为空 | 完整基线 |

核心 crate 同时提供不依赖额外 Rust 平台库的命令行适配器：Windows 使用系统 `powershell.exe`，macOS 使用 `pbpaste`/`pbcopy`，X11 优先使用 `xclip` 并回退到 `xsel`，Wayland 使用 `wl-paste`/`wl-copy`。命令不可用时返回稳定的剪切板能力错误，应用服务仍可保留手动复制和历史浏览能力。

这些轻量适配器提供纯文本监听与写回；HTML、图片、文件和来源应用元数据仍由平台原生集成通过对应 trait 注入，以便在目标系统上使用完整格式协议而不把系统 SDK 引入核心 crate。

桌面命令适配器同时提供 Windows/macOS/X11 的前台窗口捕获、恢复和自动粘贴路径：Windows 使用 PowerShell/Win32，macOS 使用 AppleScript，X11 使用 `xdotool`。Wayland 对这两项能力保持明确不可用状态。全局快捷键仍要求 GPUI/托盘宿主注入 `GlobalHotkeyPort`；未注入时服务返回 `hotkey_unavailable`，不会假装注册成功。

## Wayland

Wayland 使用能力探测，不承诺所有 compositor 行为一致。

- Tier B 需要 compositor 提供 data-control，并且 GlobalShortcuts portal 可用
- `lumaclip-native` 在纯 Wayland 会话中通过 `ashpd 0.14.3` 注册 `GlobalShortcuts`；portal 返回空绑定、权限拒绝或 D-Bus 不可用时降级
- 缺少 data-control 时保留手动复制路径，并显示剪切板后台能力不可用
- 缺少 GlobalShortcuts portal 时保留手动打开路径，并显示快捷键不可用
- 自动粘贴和前台窗口恢复按 compositor 与权限单独报告
- 当前测试覆盖 GNOME、KDE 和 Hyprland 风格的探针结果

## 权限和数据

- 默认数据目录：Windows 为 `%LOCALAPPDATA%\\LumaClip`，macOS 为 `~/Library/Application Support/LumaClip`，Linux 为 `$XDG_DATA_HOME/LumaClip`，未设置 `XDG_DATA_HOME` 时为 `~/.local/share/LumaClip`
- 数据目录只保存本地历史及表示伴随文件
- 退出应用或删除历史时，普通历史、表示文件和来源应用忽略规则可以一起删除
- 敏感内容在持久化前被拒绝，不进入历史、表示、缩略图、通知或诊断信息
- 日志只记录错误代码、耗时和能力状态，不记录剪切板正文、图片字节或文件路径
- 卸载后如需删除全部本地数据，先退出常驻进程，再删除上述数据目录；这一步不会影响系统剪切板
