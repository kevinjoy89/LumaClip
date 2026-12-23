# 架构决策记录

状态：Accepted
日期：2026-12-22

## 决策范围

本记录只决定桌面 UI shell 的架构，Rust 核心、SQLite、平台剪切板适配、托盘和全局热键的边界保持不变。

## 已接受架构

Rust 核心 + GPUI

## 决策理由

剪切板管理器属于常驻系统级应用，热键首帧、常驻内存、输入法、焦点恢复和单一 Rust 工具链优先级高于前端迭代速度。GPUI 的原生渲染路径更符合当前目标。视觉质量通过 GPUI 的主题、排版、动画和组件层建设保证。

## 对照记录

Tauri 2 + TypeScript 保留在架构对比文档中，当前不进入实现主线。

## 变更规则

架构一旦从 Proposed 变为 Accepted，GUI 开发过程中不切换。任何切换都必须重新记录理由、成本、依赖变化和验收范围。

## 当前实现与证据边界

- GPUI 0.3.0 的 `lumaclip-native` shell、托盘入口、Quick Picker、Library 和 Settings 已实现，业务状态通过 `GpuiResidentShell` 与 `ApplicationService` seam 连接
- Rust 1.100.1 已写入 `rust-toolchain.toml`，macOS workspace 的格式检查、103 个单元测试、clippy 和 release archive smoke test 已通过
- 键盘、鼠标、AccessKit 语义属性、主题令牌、本地化和 reduced-motion 已有状态层测试；这些测试不等同于屏幕阅读器、IME 或真实窗口事件的三平台实机验收
- 尚未记录 Windows、macOS、Linux X11 的首帧、IME、连续焦点恢复、空闲 CPU/内存和真实无障碍操作数据
- 尚未在 GNOME、KDE 或 Hyprland compositor 中验证 Wayland data-control、GlobalShortcuts portal 权限和自动粘贴行为
