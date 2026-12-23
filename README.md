# LumaClip 流光剪

当前目录保存 LumaClip 的开源社区调研、落地方案和 Spike 基础代码。产品定位为开源、免费、离线优先、跨平台的轻量剪切板管理器。

- [落地方案](docs/clipboard-manager-plan.md)
- [领域术语表](GLOSSARY.md)
- [架构决策记录](docs/adr/0001-rust-gpui-local-first.md)
- [社区调研原始笔记](research/community-clipboard-managers.md)
- [MVP 开发 Backlog](docs/mvp-backlog.md)
- [GUI 框架选型评估](docs/gui-framework-evaluation.md)
- [GUI 技术 Spike 评分表](docs/gui-spike-scorecard.md)
- [跨平台 UI/UX 规范](docs/ui-ux-spec.md)
- [近两年 Rust 跨平台 GUI 社区调查](research/rust-gui-community-2024-2026.md)
- [GUI Spike 执行计划](docs/gui-spike-execution-plan.md)
- [Rust 核心接口契约](docs/core-contract.md)
- [两条主架构与冻结规则](docs/architecture-shortlist.md)
- [GPUI 与 Slint 开源项目案例](research/gui-framework-case-studies.md)
- [平台能力与降级说明](docs/platform-capabilities.md)
- [发布与恢复说明](docs/release.md)
- [性能基准方法](docs/performance-benchmark.md)
- [三平台发布 workflow](.github/workflows/release.yml)
- [性能基准脚本](scripts/benchmark/run.sh)
- [发布打包脚本](scripts/release/package.sh)
- [GPUI 与 Tauri + TypeScript 架构对比](docs/architecture-comparison-gpui-tauri.md)

LumaClip 采用 Rust + SQLite，架构确定为 Rust 核心 + GPUI。Tauri + TypeScript 仅保留为对照研究，不进入当前实现主线。Slint、Makepad、egui/eframe、Rune、Xilem/Masonry、Floem 和 Jian 保留为背景资料或后续路线。许可证建议使用 MIT OR Apache-2.0 双许可证。目标是开源、免费、离线优先、跨 Windows/macOS/Linux 的小型剪切板管理器。
