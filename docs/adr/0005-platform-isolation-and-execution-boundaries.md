# ADR-0005：平台隔离与执行边界

- 状态：已接受
- 日期：2026-12-27
- 范围：跨平台进程边界与平台适配器执行模型

## 背景

LumaClip 原计划默认以单进程多线程运行。但在 macOS 上，AppKit `NSPasteboard` promised provider 的同步等待无法中断，一旦来源应用响应缓慢或挂起，将无限阻塞 GPUI 主线程。在 Windows 上，当前已通过 CI 的适配器通过反复拉起 `powershell.exe`（含 `Add-Type` 动态编译 C#）实现剪贴板读写、前台窗口捕获/恢复与自动粘贴。

## 决策

- 维持单进程多线程为默认形态，但允许为隔离不可中断的平台阻塞 API 引入受监管、可超时重启的辅助子进程。macOS 使用同目录的 `lumaclip-macos-pasteboard-helper` 与 `LPH1` 帧协议承载 `NSPasteboard` 访问。
- Windows 当前基于 PowerShell 的适配器作为已知权衡在本轮保留，将迁移至进程内 Win32 API（`windows-sys` / `windows`）登记为后续专项性能迭代。

## 备选方案与取舍

- **macOS 退回主进程同步访问 `NSPasteboard`**：否决。慢或挂起的 provider 会直接卡死主线程 UI，且无法在进程内安全中断。
- **本轮直接重写 Windows 为进程内 Win32 API**：延后。当前缺乏本地 Windows 真机交互验证环境，避免与本轮纠偏收口混做引入回归。

## 后果

- macOS 分发包须将 `lumaclip-macos-pasteboard-helper` 与 `lumaclip-native` 同目录打包于 `LumaClip.app/Contents/MacOS/`。
- `lumaclip-macos-pasteboard-helper` 初始化失败时，仅降级受其影响的剪贴板与来源应用能力，不连带将进程内探测的 `accessibility`、`auto_paste`、`global_hotkey` 标为不可用。
- Windows 单次剪贴板与前台窗口操作开销仍高于进程内 API，留待后续 Win32 专项优化。
