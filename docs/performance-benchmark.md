# 性能基准方法

性能基准使用确定性 fixture，避免网络、真实剪切板和数据库环境影响结果。应用服务测试可以直接调用相同的 fake ports，重复运行并记录中位数和最大值。

## 数据集

使用 `clipboard_domain::fixtures::generate_records(10_000)` 生成 10,000 条记录。搜索基准分别使用空查询、来源应用查询、URL 查询和模糊文本查询。

## 指标

| 指标 | 观测边界 |
| --- | --- |
| 冷启动 | 创建应用服务到首次能力状态事件 |
| 热键首帧 | 发送全局快捷键命令到 Quick Picker 可见状态 |
| 搜索 | 调用 HistoryPort 搜索到返回分页结果 |
| 滚动 | 更新视口偏移到下一页状态可用 |
| 空闲 | 常驻状态无输入时的资源采样 |

每次发布记录操作系统、Rust toolchain、构建模式、fixture 数量、样本数和中位数。基准失败时先检查平台权限和构建模式，再比较服务层结果。

## 可执行入口

应用服务的 10,000 条搜索门槛由确定性测试覆盖，并通过脚本输出结构化指标：

```bash
LUMACLIP_BENCHMARK_SAMPLES=5 scripts/benchmark/run.sh
```

脚本会打印 `benchmark.system`、`benchmark.rustc`、`benchmark.fixture_count`、`benchmark.samples` 和每次测试的 `benchmark.search_10k_ms`。它只测应用服务 seam，不把编译时间误当作运行时指标。原生发布候选还必须在三种系统上补测 hotkey-to-first-frame、滚动、空闲进程/线程和权限差异，并将结果附在版本说明中。
