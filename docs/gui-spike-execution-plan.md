# GUI Spike 执行计划

## 目标

先冻结架构，再实现代码。当前只比较两条架构。

1. Tauri 2 + Vite + Svelte + TypeScript 混合路线
2. GPUI 原生路线

当前已经选择第二名 GPUI。Tauri 2 + TypeScript/Svelte 只保留为对照记录。Slint、egui/eframe、Makepad 和 Rune 不参与当前架构冻结。

## 阶段 0：冻结 Rust 核心契约

UI 不得直接访问 SQLite、平台剪切板或操作系统窗口 API。所有架构共用 [核心接口契约](core-contract.md)。

交付物包括以下内容。

- `ClipRecord`、`ClipKind`、`SensitiveState` 和 `SourceApp`
- `SearchQuery`、`SearchPage`、`UiCommand`、`UiEvent` 和错误模型
- 10000 条固定假数据生成器
- Rust 核心层的搜索、排序、分页和敏感内容过滤单测

## 阶段 1：记录架构决策

在 GUI 代码开始前创建 `docs/evidence/gui-spike/decision.md`，记录以下内容。

- 选定的架构和放弃其他两项的原因
- Rust 核心与 UI shell 的边界
- Windows、macOS、Linux X11 的支持等级
- 依赖版本策略和升级策略
- 启动、内存、IME、焦点、无障碍和视觉验收指标

决策完成后，开发过程中不切换架构。切换需要重新记录原因、成本和验收范围。

## 阶段 2：实现选定的 UI shell

### 已选架构：GPUI

- Rust 负责窗口、托盘、全局热键、剪切板服务和 UI
- 直接使用同一 Rust service，不增加 WebView IPC
- 记录 GPUI 精确版本和锁文件
- 验证 AccessKit 语义树、IME、焦点恢复、Wayland 探测和空闲内存
- Quick Picker、Library 和 Settings 都使用 GPUI 实现

### 真实 GPUI 宿主启动

`native-gpui` feature 会启用本地缓存的 `gpui` 与 `gpui_platform` 0.3.0，并提供独立的 `lumaclip-native` 二进制。该入口创建 `Application::run` 和 Quick Picker 根窗口，默认 CLI 事件循环不受影响

```sh
cargo run -p lumaclip-gpui-shell --features native-gpui --bin lumaclip-native
```

CI 继续通过 `cargo clippy --workspace --all-targets --all-features --locked`、`cargo test --workspace --all-features --locked` 和 `cargo build --workspace --all-features --locked` 编译该 feature。交互式 `cargo run` 仅在有桌面会话的本地环境执行

### 对照记录：Tauri 2 + TypeScript/Svelte

只保留架构对比资料，不创建实现 shell。

## 阶段 3：统一验收

选定 shell 使用固定测试样本和验收指标。

| 指标 | P0 目标 |
| --- | --- |
| 冷启动到托盘可用 | P95 小于 500 ms |
| 热键到选择器首帧 | P95 小于 150 ms |
| 10000 条数据过滤 | P95 小于 50 ms |
| 中文 IME | Windows、macOS、Linux X11 各完成组合、候选确认和删除 |
| 焦点恢复 | 连续 20 次回到原前台窗口 |
| 空闲资源 | CPU 小于 1%，内存目标小于 60 MB |
| 键盘流程 | 搜索、选择、粘贴、关闭全程无需鼠标 |
| 无障碍 | 主要控件有可读名称，焦点可见，列表项目能读出类型和摘要 |
| 视觉质量 | Light、Dark、高 DPI 和 reduced motion 通过统一评分表 |

Tauri 额外记录 WebView 版本、IPC 延迟、前端静态资源体积和隐藏窗口预热时间。GPUI 额外记录 AccessKit 语义树和 headless 测试结果。

## 阶段 4：固化决策

最终记录写入 `docs/evidence/gui-spike/decision.md`，包含以下内容。

- 平台、硬件、操作系统和 WebView 版本
- 依赖锁定信息和构建命令
- 原始性能 CSV
- Light、Dark、高 DPI、reduced motion 截图
- IME、焦点、键盘和无障碍操作日志
- 已知缺陷、升级策略和回滚方案

## 现在的实际顺序

1. Rust 核心契约、应用服务、SQLite 历史和平台适配边界已经建立，workspace 测试已通过
2. 记录架构决策，当前锁定 GPUI 0.3.0 与 Rust 1.100.1
3. 已实现选定架构的窗口、热键、托盘、Quick Picker、Library 和 Settings；Linux Wayland 额外接入 GlobalShortcuts portal 的可用路径与降级路径
4. 仍需在 Windows、macOS、Linux X11 及至少一个真实 Wayland compositor 跑统一验收表并记录首帧、IME、焦点、资源和无障碍数据
5. 只有发生明确架构变更时，才重新执行另一条路线
