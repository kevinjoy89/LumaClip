# 剪切板管理器两条主架构

## 结论

当前主决策只保留两条架构，其他 GUI 框架不进入当前实现路径。

1. **Rust 核心 + Tauri 2 + TypeScript/Svelte**
2. **Rust 核心 + GPUI**

两条架构共用同一套 Rust 核心。核心负责剪切板采集、敏感内容策略、去重、搜索、SQLite、平台适配、全局热键、托盘和粘贴动作。UI shell 负责选择器、历史库、设置、主题、动画和交互状态。

详细对比见 [GPUI 与 Tauri + TypeScript 架构对比](architecture-comparison-gpui-tauri.md)。

## 方案一：Rust + Tauri 2 + TypeScript/Svelte

### 优势

- CSS、字体、动画和组件生态最适合做高完成度桌面界面
- 快速实现 Quick Picker、Library、预览和响应式布局
- Tauri 已有窗口、托盘、安装包和系统 API 桥接能力
- Rust 核心可以保持与前端解耦
- 前端设计迭代速度高

### 劣势

- 依赖系统 WebView，三端渲染器版本和行为存在差异
- WebView 预热和页面加载会影响热键到首帧
- Rust 与 TypeScript 之间需要维护 IPC 契约
- 需要维护 Cargo、Node 和前端依赖更新
- IME、无障碍、字体和 CSS 细节需要按平台验收

### 当前判断

默认推荐此架构，因为产品把跨平台视觉完成度放在高优先级。必须把 WebView 版本、热键首帧、IME、焦点、无障碍和内存设为 P0 门槛。

## 方案二：Rust + GPUI

### 优势

- 没有 WebView 和 JavaScript runtime
- 单一 Rust 工具链，核心和 UI 的类型边界直接
- GPU 渲染、虚拟列表和窗口生命周期更容易统一优化
- 适合全局唤起、键盘优先和高频搜索
- GPUI 与 GPUI Kit 已有 AccessKit、文本输入、菜单、快捷键和组件实践

### 劣势

- 设计迭代依赖 Rust 编译，前端设计生态较小
- GPUI 版本和依赖仍在快速演进
- Windows IME、Wayland、托盘和焦点恢复需要实机验证
- 动画、阴影、排版和复杂预览需要更多产品层代码

### 当前判断

产品已经选择此架构。它满足低延迟、低内存、单 Rust 工具链和系统级应用的目标。

## 架构冻结规则

1. 先在这两条架构中确定一条，再开始 GUI shell 实现
2. 架构确定后不在开发中途切换
3. 切换架构必须记录原因、迁移成本、依赖变化和重新验收范围
4. Rust 核心接口保持不变，允许替换 UI shell
5. 具体前端库的选择不能改变 Rust 核心、数据模型和平台适配边界

## 推荐阅读

- GPUI 参考项目见 [GPUI 与 Slint 开源项目案例](../research/gui-framework-case-studies.md)
- 两条架构的指标、风险和 Athas 对比数据见 [专项架构对比](architecture-comparison-gpui-tauri.md)
- 当前已接受 GPUI
- Tauri 2 + TypeScript/Svelte 保留为对照架构，不进入实现主线
