# 常驻运行时适配器

`lumaclip-gpui-shell` 暴露 `ResidentRuntime` 和 `ResidentRuntimeHandle` 作为单一事件边界：GPUI 窗口、系统托盘、全局快捷键和剪切板监听线程都向 `ResidentRuntimeHandle` 投递 `ResidentEvent`，由一个事件循环顺序驱动 `GpuiResidentShell` 和 `ApplicationService`。

仓库同时提供 `lumaclip` 可执行程序。它用 stdin 模拟平台事件源，便于在没有桌面会话或 GPUI 依赖的 CI 环境中验证常驻生命周期：

```text
printf 'library\nsearch hello\nquit\n' | cargo run -p lumaclip-gpui-shell --bin lumaclip
```

可用命令包括 `open`、`library`、`search <text>`、`pause`、`settings`、`clear`、`confirm`、`cancel`、`hotkey`、`escape` 和 `quit`。历史文件路径可通过 `LUMACLIP_HISTORY` 指定。

该适配器是可执行的事件循环和测试 seam，不伪装成操作系统原生 GPUI 集成。接入真实桌面版本时，平台代码替换 stdin 事件源，并保留相同的 `ResidentEvent` 合约；当前二进制会在后台线程通过 `ClipboardObservationPort` 轮询本机纯文本剪切板，并把变化投递为 `ResidentEvent::Capture`，同时选择前台窗口和自动粘贴命令适配器（Wayland 对后两者明确降级），但未注册系统全局快捷键。

真实 GPUI 入口是 `lumaclip-native`（需要 `native-gpui` feature）。它在 GPUI 主线程创建托盘，非阻塞消费原生全局快捷键和托盘菜单事件，并由后台监听线程把剪切板变化投递到同一个 `ResidentRuntime`。`lumaclip` 仍保留为无桌面会话的 stdin/CI seam；两者共享 `GpuiResidentShell` 和 `ResidentEvent` 合约。
