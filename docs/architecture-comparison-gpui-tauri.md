# Rust + GPUI 与 Rust + Tauri + TypeScript 架构对比

## 结论先行

这两个方案都可以落地。它们的差异集中在 UI 运行时和开发边界，剪切板核心能力可以完全共用。

- **Rust + GPUI** 更适合低延迟、低常驻资源、单 Rust 工具链和原生渲染路径
- **Rust + Tauri + TypeScript** 更适合高完成度视觉、快速设计迭代和前端组件生态
- 当前产品同时要求“小而快”和“跨平台漂亮”，两条路线都不能靠宣传值定案
- Athas 的公开迁移数据表明，复杂桌面应用从 Tauri + React + TypeScript 迁移到 GPUI 后，启动、内存和 CPU 指标明显改善。该数据来自 Athas 自己的同机测试，不能直接当作剪切板管理器的实测结果

## 共同的核心架构

```text
clipboard-domain
clipboard-storage
clipboard-platform
clipboard-service
        │
        └── UI shell
            ├── GPUI shell
            └── Tauri Rust shell + TypeScript frontend
```

Rust 核心统一负责：

- 监听 Windows、macOS、Linux X11 和 Wayland 剪切板
- 敏感内容识别和默认不落盘
- 去重、固定、容量清理和 SQLite FTS5 搜索
- 活动窗口、全局热键、托盘和粘贴动作
- 统一的 `ClipRecord`、`SearchPage`、`UiCommand` 和 `UiEvent`

## 方案 A：Rust + GPUI

### 结构

```text
clipboard-core
      │
      └── GPUI shell
          ├── window
          ├── tray / hotkey
          ├── Quick Picker
          └── Library / Settings
```

### 优点

- 没有 WebView 和 JavaScript runtime
- UI、剪切板服务和状态模型都在 Rust 中，类型边界简单
- GPU 渲染、虚拟列表和窗口生命周期更容易统一优化
- 适合全局唤起、键盘优先和高频搜索
- GPUI 官方已经提供 AccessKit、文本输入、菜单、快捷键和跨平台窗口能力
- GPUI Kit 补充了组件、主题、虚拟列表和 headless UI 测试

### 缺点

- 设计迭代依赖 Rust 编译，UI 设计师和前端开发者的协作门槛更高
- GPUI 与 GPUI Kit 仍在快速演进，版本必须锁定
- Windows IME、Wayland、托盘和焦点恢复需要本项目实测
- 可复用的设计资源和第三方组件生态小于 TypeScript
- 文本排版、动画、阴影和复杂预览需要更多产品层代码

### 适合借鉴的项目

- [Zed](https://github.com/zed-industries/zed)，大型 Rust 原生桌面应用
- [Athas](https://github.com/athasdev/athas)，从 Tauri + React + TypeScript 迁移到 GPUI
- [OpenLogi](https://github.com/AprilNEA/OpenLogi)，GPUI Kit、后台 agent、托盘和系统权限
- [DBFlux](https://github.com/0xErwin1/dbflux)，键盘优先的数据密集型桌面工具

## 方案 B：Rust + Tauri + TypeScript

### 结构

```text
clipboard-core
      │
      └── Tauri Rust shell
          ├── window / tray / global shortcut
          ├── command / event bridge
          └── static frontend assets
                  │
                  └── Vite + Svelte + TypeScript
                      ├── Quick Picker
                      ├── Library
                      └── Settings / theme / animation
```

### 优点

- CSS、字体、动画、主题和组件生态最丰富
- 视觉迭代速度快，适合做高完成度的 Quick Picker
- React、Svelte、Vue、Solid 都可以接入 Tauri
- 前端开发工具和调试体验成熟
- Tauri 已有窗口、托盘、安装包、权限和系统 API 桥接
- Rust 核心仍然可以保持与 UI 解耦

### 缺点

- 依赖系统 WebView，Windows、macOS 和 Linux 的渲染器版本不同
- WebView 预热、页面加载和前端 hydration 会影响热键到首帧
- Rust 与 TypeScript 之间存在 IPC、序列化和版本同步成本
- 图片预览和大批量历史记录需要严格控制跨 IPC 数据量
- 同时维护 Cargo、Node、包管理器和前端依赖安全更新
- WebView 版本会影响字体、IME、无障碍和 CSS 细节

### 适合借鉴的项目

- [Athas 的旧版与新版对比](https://athas.dev/blog/athas-on-gpui)，直接观察 Tauri 与 GPUI 的取舍
- [Cap](https://github.com/CapSoftware/Cap)，GPUI 桌面端与 React UI 共存
- [Tauri 官方架构](https://v2.tauri.app/concept/architecture/)，Rust 与 WebView 命令和事件边界
- [Tauri 前端配置](https://tauri.app/start/frontend/)，Vite、Svelte、React、Vue 和 Solid 的集成方式

## 关键指标对比

| 维度 | Rust + GPUI | Rust + Tauri + TypeScript |
| --- | --- | --- |
| 首帧潜力 | 高，直接绘制 | 中高，需要窗口预热和静态资源加载 |
| 常驻内存 | 更容易控制 | 受 WebView 进程影响 |
| UI 视觉完成度 | 高，但依赖 Rust UI 投入 | 高，CSS 和组件生态更成熟 |
| 中文 IME | 需要实测 GPUI 平台实现 | 依赖系统 WebView 与浏览器输入法路径 |
| 无障碍 | AccessKit 路径明确，仍需实测 | 浏览器语义树成熟，三端 WebView 差异需要实测 |
| IPC 成本 | 无跨运行时 IPC | Rust 与 TypeScript 需要命令、事件和序列化 |
| 开发工具链 | Rust 单工具链 | Cargo + Node + 前端包管理器 |
| 设计迭代 | 中等 | 快 |
| 离线分发 | 直接打包原生程序 | 前端资源打包进 Tauri，运行时仍依赖系统 WebView |
| 迁移成本 | UI 逻辑需要 Rust 重写 | 业务核心和 Web UI 分离，前端复用性更好 |
| 最适合的优势 | 小、快、键盘优先、低资源 | 漂亮、复杂视觉、快速迭代 |

## Athas 数据的启示

Athas 使用同一台 Apple M4、同一项目和同一文件，对 Tauri 版本与 GPUI 版本做了测试。公开数据如下。

| 指标 | Tauri 版本 | GPUI 版本 |
| --- | ---: | ---: |
| 打开项目 | 2.61 s | 1.07 s |
| 空闲内存 | 243 MB | 88 MB |
| 空闲 CPU | 3.4% | 0.5% |
| UI 进程数量 | 4 | 1 |

这组数据支持 GPUI 的低资源优势，但测试对象是编辑器级应用。剪切板管理器的列表规模、图片预览和窗口策略不同，必须重新测量。Athas 自己也说明这些是 beta 版本的同机对比。[Athas 测试说明](https://athas.dev/blog/athas-on-gpui)

## 剪切板管理器的专项风险

### GPUI 必须优先验证

- 热键唤起时窗口能否在正确的屏幕和坐标出现
- 中文 IME 的组合、候选确认、删除和焦点恢复
- Windows 自动粘贴后的原前台窗口恢复
- Linux X11 与 Wayland 的托盘、热键和窗口激活
- AccessKit 是否能正确读出搜索框和列表项目
- 10000 条记录虚拟列表和图片缩略图的内存增长

### Tauri 必须优先验证

- 隐藏窗口预热后，热键到可输入首帧是否小于 150 ms
- WebView 页面加载时，搜索框是否立即获得 IME 焦点
- Rust 搜索结果分页是否避免大量 JSON 序列化
- WebView 版本差异下的字体、圆角、阴影和深色模式
- Windows、macOS、Linux X11 的屏幕阅读器语义
- WebView 进程空闲内存和关闭选择器后的资源回收

## 当前建议

如果最重要的是 Paste 级别的视觉完成度和前端迭代效率，优先选择 **Rust + Tauri + TypeScript/Svelte**。

当前已经选择 **Rust + GPUI**，因为剪切板管理器是常驻的系统级应用，热键首帧、常驻内存、单一 Rust 工具链和原生渲染路径优先级更高。

无论选择哪一条，Rust 核心接口和数据模型保持不变。架构选定后不在开发中途切换，切换需要重新记录迁移成本和验收范围。
