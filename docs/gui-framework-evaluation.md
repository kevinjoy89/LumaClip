# GUI 框架选型评估

> 调研快照为 2026-12-22。候选来自近两年 Rust 跨平台项目的公开仓库、发布记录、组件库和实际应用证据。Star 用于发现趋势，最终决策依赖同一原型的三端实机验收。

## 1. 结论

架构先固定为 Rust 核心 + 一个桌面 UI shell。当前主决策只比较两条架构：

1. `Tauri 2 + Vite + Svelte + TypeScript`
2. `GPUI`

详细的优劣、边界和冻结规则见 [两条主架构](architecture-shortlist.md) 与 [专项架构对比](architecture-comparison-gpui-tauri.md)。当前已经选择第二条 GPUI。第一条只保留为对照架构。

后续开发不在两个架构之间中途切换。先记录架构决策，再实现选定的 UI shell。Slint、egui/eframe、Makepad、iced 和 Rune 只保留为背景资料或后续专项路线。

## 2. 为什么一些广泛使用的框架没有进入首轮

“使用广泛”在这里被拆成三个问题来判断。社区规模代表学习资料和招聘池，产品底座还需要满足原生窗口、输入法、焦点、无障碍、常驻资源和分发约束。下面的框架并非被否定，而是放在更适合它们的决策位置。

| 框架 | 社区价值 | 本项目的主要阻力 | 当前决策位置 |
| --- | --- | --- | --- |
| `Tauri + TypeScript` | 系统集成、托盘、安装包和前端生态成熟，CSS 与组件生态有利于做高完成度界面 | 依赖系统 WebView，渲染、资源加载和 WebView 版本会进入首帧、内存和跨系统一致性路径 | **对照架构**。保留 Athas 和 Tauri 官方数据，不进入当前实现主线 |
| `Dioxus` | Rust 全栈社区大，组件和开发体验接近 React | 官方桌面 renderer 是 WebView。Freya/Blitz 等原生路线需要单独验证，不能把 WebView 证据直接迁移 | 保留为后续 Web 与桌面共用 UI 的候选 |
| `iced` | 纯 Rust、Elm 风格状态模型、跨平台 API 清晰 | 官方仍标注 experimental。托盘、全局热键、弹出窗口和平台焦点需要外围实现 | 已列为备选实验项，首轮先控制矩阵规模 |
| `GTK4/libadwaita` 与 `Relm4` | Linux/GNOME 控件、无障碍和平台规范成熟 | Windows/macOS 打包、运行时依赖和跨平台视觉一致性增加成本 | 保留为 Linux-first 路线 |
| `Qt/QML` 与 Rust 绑定 | Qt 的桌面控件和视觉能力成熟，资料与工具充足 | GUI 核心依赖 C++/Qt 运行时，Rust 绑定、打包、许可证和体积边界需要额外管理 | 不作为 Rust-first 首轮候选，若接受 Qt 运行时再单独做评估 |
| `winit + wgpu` | Rust 桌面和 GPU 生态的基础组成 | 它们提供窗口和渲染基础，需要自行补齐文本输入、IME、控件、无障碍、布局、焦点和测试 | 作为底层逃生路线，不作为现成 GUI 框架 |

因此，当前主决策只比较 Tauri 2 + TypeScript 和 GPUI。其他框架不参与本项目当前架构冻结。

### 2.1 Rust + TypeScript 混合路线

这条路线由 Rust 负责剪切板采集、策略、SQLite、平台适配、全局热键、托盘和粘贴动作，由 Tauri 负责窗口与 Rust 命令桥接，由 TypeScript 前端负责 Quick Picker、Library、主题、动画和交互状态。Tauri 官方架构就是 Rust 后端与 HTML/CSS/JavaScript WebView 之间通过命令和事件通信，并支持 Vite、Svelte、React、Vue、Solid 等前端组合。[Tauri 架构](https://v2.tauri.app/concept/architecture/)、[Tauri 前端配置](https://tauri.app/start/frontend/)

这条路线的价值在于 CSS、字体、动画和组件生态能更快做出高完成度界面。它的主要风险也需要单独测量。Tauri 不捆绑浏览器内核，最终 WebView 取决于系统提供者，Windows、macOS 和 Linux 的版本与渲染行为会有差异。[Tauri WebView 版本](https://v2.tauri.app/reference/webview-versions/)

首轮暂用 `Tauri 2 + Vite + Svelte + TypeScript` 作为代表实现。Svelte 只是实验实现，最终可以替换为 Solid 或 React。选择代表实现是为了控制 Spike 数量，不把前端框架选择和桌面架构选择混成两个变量。

混合路线的 P0 约束如下。

- Release 包不依赖 Node.js 开发服务器，前端静态资源随应用构建
- Rust 侧完成搜索、排序和敏感内容策略，前端只接收可见窗口需要的结果，避免每次输入都跨 IPC 传输完整历史
- Tauri capabilities 只开放必要命令，不启用任意文件系统、任意 URL 或任意脚本执行
- 重点测量隐藏窗口预热、热键到首帧、内存、IME、焦点恢复、屏幕阅读器和高 DPI
- 同时记录 WebView 版本，不能只记录操作系统版本

## 3. 评价标准

| 标准 | 权重 | 需要回答的问题 |
| --- | ---: | --- |
| 弹出窗口与焦点 | 20% | 能否在当前鼠标屏幕显示，保存原前台窗口，选择后可靠恢复焦点 |
| 输入法与键盘 | 15% | 中文 IME、组合键、方向键、快捷键冲突、纯键盘流程是否稳定 |
| 资源和启动 | 15% | 是否满足冷启动小于 500 ms、空闲内存目标小于 60 MB、无 WebView 运行时 |
| 跨平台覆盖 | 15% | Windows、macOS、X11 和 Wayland 的窗口、输入、缩放和深色模式是否可控 |
| 视觉质量与动效 | 20% | 字体、排版、层次、主题令牌、卡片密度、动效、深色模式和 reduced-motion 是否能在三端保持一致 |
| 许可和分发 | 5% | 是否能与项目开源许可兼容，是否带来商业许可、运行时和系统依赖约束 |
| 维护成本 | 10% | 文档、测试、生态、升级频率和平台问题的可追踪性 |

## 4. 候选比较

| 框架 | 社区与产品证据 | 主要风险 | 适配判断 |
| --- | --- | --- | --- |
| `GPUI` | Zed 的 GPU 加速 Rust UI 框架，已有 Zed、Athas、DBFlux、OpenLogi 等真实应用。GPUI 及其组件生态提供 AccessKit、虚拟列表和 headless UI 测试 | GPUI 与 GPUI Kit 仍处于快速演进阶段。Windows IME、Wayland、托盘、常驻内存和依赖版本锁定需要本项目实测 | **原生路线候选**。适合低延迟、低资源和单 Rust 工具链 |
| `Slint` | 声明式 `.slint` UI，支持 Windows、macOS、Linux，文档和发布路径较完整 | 许可选择会影响项目。需要核对 GPLv3、商业许可或社区许可的分发条件。系统级桌面集成仍要验证 | **稳定的第二路线**。适合追求统一视觉和响应式布局 |
| `Makepad` | GPU-first、Live Design、自有 DSL 和平台层。Robrix 官方明确使用 Makepad，覆盖 macOS、iOS、Android、Linux、Windows | 无障碍、小字号字体和字体 hinting 仍需重点核验。平台能力与生态 API 的升级成本较高 | **视觉实验候选**。适合验证漂亮界面、动效和跨端一致性 |
| `egui/eframe` | 纯 Rust、MIT OR Apache-2.0、跨 Linux/macOS/Windows，控件和示例多。Ferrite、RustCord 等新项目仍在采用 | 即时模式需要自己管理状态和刷新。弹出窗口、IME、屏幕阅读器、焦点恢复、高 DPI 与 GPU 生命周期需要实机验证 | **成熟基线**。功能交付风险低，视觉细节需要产品层投入 |
| `Rune` | 2026 年出现的原生 GPU UI 路线，覆盖桌面、移动和 Web。OpenCode 2.6 的桌面端已使用它 | pre-release，官方建议固定 `dev` revision，仓库不接受 pull request。API、构建和平台集成仍在演进 | **高热度观察项**。只有在固定 revision、构建可复现且三端通过后才追加 |
| `Xilem/Masonry` | Linebender 体系提供 retained widget tree、AccessKit、Vello/wgpu、Parley 和测试 harness | 官方仍标注 experimental 或 alpha。生态和系统集成需要继续建设 | **长期观察项**。架构方向优秀，首发风险偏高 |
| `Floem` | Lapce 的真实 GUI 底座，细粒度响应和虚拟列表路线清晰 | 需要跟随 git revision，当前无 AccessKit，发布节奏和桌面无障碍能力要单独核验 | **定向实验项**。可研究响应模型，不作为首发默认 |
| `iced` | Elm 风格消息模型，纯 Rust，支持 Windows、macOS、Linux 和 Web，libcosmic 有实际使用 | 官方仍标注 experimental。托盘、全局热键、弹出窗口和平台焦点需要外围代码 | **备选实验项**。适合状态模型比较，不进入当前两条架构矩阵 |
| `Tauri + TypeScript` | 窗口、托盘、安装包和系统集成成熟，前端迭代快，CSS 与动画生态有利于视觉打磨 | 依赖系统 WebView。前端运行时、资源加载和不同系统 WebView 行为会影响启动与内存路径 | **对照架构**。用于记录 Athas 和 Tauri 官方数据，不进入当前实现主线 |
| `Dioxus/Freya` | Dioxus 社区规模大，Freya 提供 Skia 原生路径 | Dioxus 桌面默认 WebView。Freya 的 IME、无障碍和生态成熟度需要独立实测 | **不进入首轮**。若后续需要 Web 与桌面共用 UI，再单独评估 |
| `GTK4/libadwaita` | Rust 绑定成熟，控件、无障碍和 GNOME HIG 完整 | Windows/macOS 打包、运行时依赖、体积和主题一致性增加成本 | **Linux-first 选项**。产品方向收缩到 GNOME 时重新评估 |
| `winit + wgpu` 自绘 | 对窗口、渲染、动画和资源拥有最大控制 | 需要自己实现文本输入、IME、控件、无障碍、布局、焦点、主题、滚动和测试 | **不进入首轮**。只有现有框架无法满足性能时才考虑 |

主要来源包括 [GPUI Kit 官方仓库](https://github.com/longbridge/gpui-kit)、[GPUI Kit v1.1.0](https://github.com/longbridge/gpui-kit/releases/tag/v1.1.0)、[Makepad Book](https://makepad.rs/)、[Robrix README](https://github.com/project-robius/robrix)、[Slint](https://slint.dev/)、[egui 官方仓库](https://github.com/emilk/egui)、[Rune 官方仓库](https://github.com/anomalyco/rune)、[Xilem 官方仓库](https://github.com/linebender/xilem)、[Floem 官方仓库](https://github.com/lapce/floem) 和 [Rust GUI 生态审计](https://github.com/GoldStrikeArch/rust-gui-desktop-ecosystem-state/blob/main/report/00-ecosystem-map.md)。

## 5. 技术 Spike 方案

### 5.1 原型范围

只做一个 300 至 500 行左右的选择器原型，不接真实剪切板数据库。使用 10000 条内存中的假数据，包含文本、图片占位、文件名和来源应用。选定架构实现同一组页面。另一个架构只在架构决策阶段做最小对照，不在开发中途并行维护。

- 全局快捷键唤起无边框选择器
- 选择器出现在鼠标所在屏幕或保存的上次位置
- 搜索框自动聚焦，中文输入法可输入、组合、确认和删除
- 上下键选择，回车执行假粘贴，Escape 关闭
- 选择器关闭后原前台窗口恢复激活
- 列表只渲染可见行，图片占位异步加载
- 深色模式、高 DPI 缩放和窗口失焦行为可检查
- 主题令牌、字体层级、卡片密度、出现/关闭动效和 reduced-motion 行为可检查
- GPUI 额外验证 AccessKit 语义树、headless window 和焦点断言
- Tauri 额外验证隐藏窗口预热、IPC 延迟、WebView 版本、静态资源体积和前端无障碍语义

### 5.2 测试环境

- Windows 11 x64
- macOS 14+，至少一台 Apple Silicon
- Ubuntu 或其他发行版的 X11 会话
- Wayland 只做能力探测，不把支持结果混入 Tier A 结论

### 5.3 通过标准

详细样本、交互用例、视觉评分和交付物见 [GUI 技术 Spike 评分表](gui-spike-scorecard.md)。

| 指标 | 目标 | 失败处理 |
| --- | --- | --- |
| 冷启动到托盘可用 | P95 小于 500 ms | 检查渲染后端、动态库和依赖加载 |
| 热键到选择器首帧 | P95 小于 150 ms | 检查窗口创建是否每次重新初始化 |
| 搜索首个结果 | 10000 条数据 P95 小于 50 ms | 检查列表过滤是否阻塞 UI |
| 中文 IME | 微软拼音、macOS 拼音、至少一种 Linux IME 可完成输入 | 切换候选框架，不能绕过输入法交付 |
| 焦点恢复 | 20 次连续选择全部回到原窗口 | 失败则先关闭自动粘贴，保留复制回剪切板 |
| 键盘流程 | 全流程无需鼠标 | 修正事件路由和焦点策略 |
| 空闲资源 | CPU 小于 1%，内存目标小于 60 MB | 限制刷新频率、图片缓存和字体资源 |
| 可访问性 | 主要控件有可读名称，键盘焦点可见 | 评估框架的语义树和平台桥接能力 |
| 视觉质量 | 主题令牌、字体层级、卡片密度、动效和浅色/深色一致 | 保留视觉质量与行为都达标的实现 |

## 6. 选型决策规则

- 当前采用 `GPUI`，不在开发中途切换到 WebView 架构
- `Tauri 2 + TypeScript/Svelte` 只保留为对照记录，不进入当前实现主线
- Slint、egui/eframe、Makepad、iced 和 Rune 只有在记录架构变更后才追加
- 不因为“纯 Rust”或 Star 数直接选择框架。最终依据是选定架构的实机指标

## 7. 对现有方案的修改

- 架构从“多个 GUI 框架并行 Spike”调整为“Rust 核心 + 一个 UI shell”
- 当前主决策只比较 Tauri 2 + TypeScript/Svelte 和 GPUI
- Slint、egui/eframe、Makepad 和 Rune 保留为背景或后续路线
- `clipboard-ui` 只依赖内部 UI trait，不让 `clipboard-domain`、`clipboard-storage` 和平台适配 crate 依赖具体 GUI
- Backlog 先记录架构决策，再实现选定 UI shell。其他框架只在架构变更时追加
- 性能、无障碍和视觉质量指标都保留为产品目标，不把框架宣传值当成验收结论
