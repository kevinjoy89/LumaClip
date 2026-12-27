# 性能基准方法

性能基准使用确定性 fixture，避免网络和真实外部平台影响结果。搜索基准使用真实 `PersistentHistory`、临时 SQLite 权威数据库与 FTS5 索引；壳层状态基准使用内存记录和 fake 历史端口；完整捕获基准使用真实 `PersistentHistory` 与临时 SQLite 权威数据库；生产异步宿主基准与持续背压基准使用真实的 `ClipboardIoWorker`、`CaptureStorageActor`、`PersistentHistory`、`AsyncResidentHost` 与 `ShellProjection`，持续背压基准预置 10,000 条背景历史，并在背景就绪后由 fake 平台观察端口连续交出默认 10 个 16 MiB 文本对象。上述状态层、完整捕获、异步宿主与持续背压基准中的平台剪切板、前台窗口、自动粘贴与能力探测仍使用 fake 端口；真实图片缩略图基准直接驱动生产 `AsyncThumbnailStore` 完成图片解码、缩放与 PNG 编码；原生窗口采样入口 `scripts/benchmark/native-window.sh`（Unix）和 `scripts/benchmark/native-window.ps1`（Windows）通过真实 `lumaclip-native`、真实 GPUI 窗口采集首帧、滚动帧和空闲进程资源。`lumaclip` 常驻入口的资源采样只隔离历史文件，不替换平台剪切板适配器。

当前生产 `lumaclip-native` 已接入 `AsyncResidentHost`。历史、搜索、治理和 SQLite 权威提交由 `CaptureStorageActor` 独占线程处理，剪贴板采集与写回由 `ClipboardIoWorker` 串行处理，自动粘贴由 `PasteEffectWorker` 执行，macOS AppKit 访问由独立 helper 进程隔离。`CaptureStorageActor` 的默认捕获队列按观察载荷计费并限制为 32 MiB，瞬时满额事件由 `AsyncResidentHost` 单槽暂存并在后续 tick 按序重试；生产非空搜索使用 FTS5 `char_signature` 候选过滤后再做原有模糊打分。搜索复用只读 SQLite 会话，以 `PRAGMA data_version` 识别外部提交，并在数据库身份变化时重新打开，同一数据库快照内复用索引一致性校验结果。本文件中的状态层、provider 延迟、完整捕获、异步宿主与持续背压基准分别限定在各自观测边界内，不能替代真实平台端口、完整桌面链路或 150 ms 端到端目标；10,000 条背景叠加持续 10×16 MiB 写入已由 fake 平台端口下的持续背压基准覆盖，原生窗口入口只在真实桌面会话中运行，缺少桌面时显式输出 `skipped`，要求桌面时以非零退出失败，不会把缺失桌面的状态层或 Xvfb 结果写成三平台通过。当前范围豁免：Linux 真机原生窗口未进行实测，按用户确认不纳入本次验收阻塞；Windows/macOS runner 的 native benchmark 证据保留，Linux release 构建、Xvfb 或 KWin 结果不等同于 Linux GPU/原生窗口已通过。每次发布需要记录操作系统、Rust 版本、构建模式、样本数、P50、P95 和最大值。

## 执行入口

```bash
LUMACLIP_BENCHMARK_SAMPLES=5 scripts/benchmark/run.sh
LUMACLIP_BENCHMARK_PROFILE=release LUMACLIP_BENCHMARK_SAMPLES=5 scripts/benchmark/run.sh

# 仅采集真实原生窗口，不运行其余服务层基准
LUMACLIP_NATIVE_BENCHMARK_REQUIRE_DESKTOP=1 \
LUMACLIP_NATIVE_BENCHMARK_SAMPLES=5 \
bash scripts/benchmark/native-window.sh
```

脚本先编译状态层测试、完整捕获基准、生产异步宿主基准、真实图片缩略图基准、持续背压基准、`lumaclip` 常驻入口，并在 macOS 上编译 release `lumaclip-native`，再采样本，构建时间不计入指标。默认采 5 个样本，每个样本等待一秒后采样空闲进程资源，可用 `LUMACLIP_BENCHMARK_SAMPLES` 和 `LUMACLIP_BENCHMARK_IDLE_SECONDS` 调整。`LUMACLIP_BENCHMARK_SAMPLES` 同时控制状态层样本数、缩略图样本数、持续背压测试的重复次数与 macOS 原生窗口采样样本数；原生窗口采样的记录数、滚动步数与空闲等待可用 `LUMACLIP_NATIVE_BENCHMARK_RECORDS`、`LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS` 与 `LUMACLIP_NATIVE_BENCHMARK_IDLE_MS` 调整。`LUMACLIP_BENCHMARK_PROFILE=release` 会把状态层测试和常驻入口切换到 release 构建，完整捕获、生产异步宿主、真实图片缩略图、持续背压基准与 macOS 原生窗口采样固定使用 release 构建。脚本消费并汇总持续背压基准的 `background_records`、`peak_rss_initial_bytes` 与 `peak_rss_at_background_ready_bytes`，并严格校验 `background_records==10000`。脚本严格拒绝持续背压基准的 debug skipped、进程失败、缺失 `benchmark.backpressure.status=completed`、`benchmark.backpressure.cleanup!=ok` 或 `background_records` 不等于 10000，对真实图片缩略图基准拒绝非 release、未完成或 `benchmark.thumbnail.cleanup!=ok`，对 macOS 原生窗口采样拒绝未完成、窗口未激活、空闲前未隐藏或滚动帧数量不符。

Linux 和 macOS 的脚本分别使用 `ps -o nlwp=` 与 `ps -M` 统计线程数，Windows 入口使用真实 `GetProcess().WorkingSet64` 与线程集合；任何平台都不会把不可用资源写成 `0`。macOS 入口要求可交互桌面，会把 release `lumaclip-native` 包装为临时最小 `.app` 并通过 LaunchServices 的 `open -W -n` 启动；Linux 入口要求可连接的真实 X11 `DISPLAY`、窗口管理器和非 Xvfb 会话，并拒绝继承 `WAYLAND_DISPLAY`；Windows 入口要求 `SystemInformation.UserInteractive`。本地脚本在未要求桌面时可输出 `benchmark.native.status=skipped`。手动 runner 工作流 `.github/workflows/native-benchmark.yml` 的 `run_linux` 默认值为 `true`，因此默认仍要求真实 Linux 桌面，缺少桌面、窗口管理器或 X11 证明时直接失败；暂时没有 Linux X11/GPU runner 时可显式设为 `false`，仅刷新当前 HEAD 的 Windows/macOS 原生窗口 artifact，但不产生 Linux 证据，也不构成三平台原生窗口验收或发布完成。该 workflow 固定以 `--release` 构建并上传逐样本 stdout、stderr、关键帧指标、空闲 RSS 与线程数 artifact；Linux runner 可通过输入切换为带 `x11`/`gpu` 标签的 self-hosted 桌面 runner。上述 `on_next_frame` 指标是 GPUI 下一帧回调确认的真实窗口呈现上界，不将回调延迟改称纯 GPU 绘制耗时。所有基准子进程均采用有界等待并在退出时清理。

## 已覆盖指标

| 指标 | 观测边界 |
| --- | --- |
| `cold_start_ms` | 基于 10,000 条确定性 fixture 生成的首屏结果页创建应用服务与 GPUI 壳，直到壳状态可用。fixture 生成不计入计时 |
| `hotkey_to_first_frame_state_ms` | 在内存壳状态上投递全局快捷键事件，直到 Quick Picker 可见并聚焦搜索框，不包含 GPU 绘制 |
| `search_10k_ms` | 将 10,000 条确定性历史写入真实临时 SQLite/FTS 并清空测试会话缓存后执行首次分页搜索，返回前 50 条结果；计时包含只读打开 SQLite、校验 `clips_fts` 条目标识一致性、FTS5 `char_signature` `MATCH` 候选过滤、候选上的原有模糊打分/排序与分页，不包含 fixture 生成、索引重建或真实 GPU |
| `search_10k_warm_ms` | 紧接首次搜索，在同一只读会话和未变化数据库快照上再次执行相同分页搜索；计时复用已通过的一致性校验，但仍执行 FTS5 `MATCH`、候选模糊打分、排序与分页 |
| `scroll_state_updates_ms` | 在 100 条首屏结果上执行 100 次向下导航状态更新，直到最后一条获得焦点 |
| `idle_rss_kib` | 无图形依赖的 `lumaclip` 常驻入口处理打开和关闭后，空闲等待期间的常驻内存 |
| `idle_threads` | 同一空闲采样时点的进程线程数 |
| `macos_slow_provider_write_ms` | 直接驱动 `MacCommandClipboard` AppKit 适配器时 provider 写入阶段的同步耗时，provider 回调包含 150 ms 延迟 |
| `macos_slow_provider_poll_ms` | 同一 AppKit 适配器读取上述慢 provider 的同步耗时 |
| `macos_slow_provider_total_ms` | 上述写入与读取耗时之和，用于覆盖 AppKit 在任一阶段同步 fulfillment 的情况 |
| `macos_50mib_write_ms` | 直接驱动 AppKit 适配器时真实 macOS 50 MiB provider 写入阶段耗时 |
| `macos_50mib_poll_ms` | 同一适配器读取 50 MiB provider 并触发 `clipboard_size_limit_exceeded` 的同步耗时 |
| `macos_50mib_total_ms` | 上述 50 MiB 写入与读取耗时之和 |
| `async_host_16mib_insert` | 10,000 条背景历史下，从 fake 平台观察端口交出 16 MiB 文本对象开始，经 `ClipboardIoWorker`、`CaptureStorageActor`/`PersistentHistory` 提交、`AsyncResidentHost::dispatch_pending` 与 `ShellProjection`，直到历史与投影修订号推进且搜索结果和 Quick Picker 均包含完整对象 |
| `async_host_ui_tick_p50_ms` / `p95_ms` / `max_ms` | 上述样本期间每次 `AsyncResidentHost::dispatch_pending` 的耗时分布，不包含宿主空轮询后的等待间隔 |
| `backpressure.background_records` | 持续背压基准预置的背景历史条数；当前固定为 10000，脚本与基准均严格校验，本轮 5 样本均为 10000 |
| `backpressure.elapsed_ms` | 10,000 条背景历史就绪并启动计时后，覆盖 worker/actor/宿主启动、初始无命中搜索、连续 10 个 16 MiB 文本对象捕获与逐批搜索校验，直到停止监测的耗时；背景模板生成、复制、打开与等待镜像修复、临时目录清理与进程退出不计入 |
| `backpressure.peak_rss_mib` / `peak_rss_bytes` | 背压基准子进程通过 `getrusage` 读取的进程生命周期累计峰值 RSS，不是瞬时 RSS；同时分别记录初始、背景就绪、worker 阻塞、队列饱和与提交完成阶段读取到的累计峰值字节数 |
| `backpressure.peak_rss_initial_bytes` / `peak_rss_at_background_ready_bytes` | 子进程打开历史前与 10,000 条背景历史就绪后读取到的 `getrusage` 累计峰值 RSS 字节数，用于分离进程启动与背景模板打开成本 |
| `backpressure.backpressure_cap` | 宿主暂停 tick 的饱和窗口内观察端口的累计轮询计数，不是实时驻留队列占用；该端到端窗口验证 worker 容量 4 与稳定窗口，`CaptureStorageActor` 的 32 MiB 输入预算与宿主单槽由独立确定性测试覆盖。最终 5 样本均为 8 |
| `backpressure.worker_stall_before_ticks` | 宿主首次恢复 tick 前，容量 4 完成通道让 worker 阻塞时实际读取到的累计轮询计数；脚本记录并汇总该实际值 |
| `backpressure.ui_tick_p50_ms` / `p95_ms` / `max_ms` | 队列饱和窗口结束并恢复宿主 tick 后，每次 `AsyncResidentHost::dispatch_pending` 的耗时分布，不包含故意停顿的饱和等待窗口或空轮询后的等待间隔 |
| `backpressure.heartbeat_p50_ms` / `p95_ms` / `max_ms` | 恢复宿主 tick 后，测试内宿主线程按 16 ms 间隔发送并由宿主 tick 消费的模拟心跳延迟分布；不是真实 GPUI 主线程或 GPU 帧心跳 |
| `backpressure.heartbeat_unaccounted` | 新增统计，记录监测停止时已发送但尚未被宿主 tick 消费的心跳数量，不计入延迟分位数，也不把 join 等待算作宿主延迟 |
| `backpressure.verified_search_queries` | 每个样本成功完成正文校验的搜索查询计数 |
| `backpressure.observer_max_poll_gap_ms` | 平台观察端口相邻轮询时间戳的最大间隔，反映容量 4 完成通道与 actor 背压造成的生产端停顿 |
| `thumbnail.schedule_call_p50_ms` / `max_ms` | 真实 `AsyncThumbnailStore` 调度调用的耗时分布，只包围调度调用本身，不包含后台生成 |
| `thumbnail.generation_p50_ms` / `p95_ms` / `max_ms` / `min_ms` | 4096×4096 PNG 从调度到后台完成解码、缩放与 256×256 PNG 编码并被缓存命中的耗时；通过约 16 ms 调用线程心跳轮询观察，包含最多一个心跳周期的观测粒度 |
| `thumbnail.ui_heartbeat_max_ms` | 同一生成期间调用线程心跳的最大间隔，用于观察生成是否阻塞调用方 |
| `thumbnail.cache_hit_p50_ms` / `max_ms` | 每样本 100 次缩略图缓存命中的耗时分布 |
| `thumbnail.cleanup` / `status` | 临时目录清理结果与完成状态；debug 构建输出 `status=skipped`，统一脚本拒绝跳过、未完成或清理失败 |
| `native.first_frame_render_ms` | 热键输入派发到真实 GPUI `Render::render` 进入的耗时（真实目标桌面会话） |
| `native.first_frame_presented_ms` | 热键输入派发到 `window.on_next_frame` 回调确认上一帧完成绘制与呈现的耗时；回调在下一帧请求开始时执行，包含等待下一帧信号的间隔，是保守上界而非纯 GPU 绘制耗时 |
| `native.window_active` / `window_width_px` / `window_height_px` | 首帧呈现回调时真实窗口的激活状态与像素尺寸 |
| `native.scroll_frames_count` / `p50_ms` / `p95_ms` / `max_ms` / `min_ms` | 每个滚动步从真实 `ArrowDown` 输入派发到下一帧回调确认呈现的耗时分布，同样包含等待下一帧信号的间隔 |
| `native.idle_window_hidden` / `idle_ready` | `Escape` 关闭 Quick Picker 后视图全部隐藏且窗口失活的确认标记；外部脚本在 `idle_ready=1` 出现后、进程等待空闲时长期间采样 RSS 与线程数 |
| `native_idle_rss_kib` / `native_idle_threads` | 真实 `lumaclip-native` 窗口隐藏并空闲后的常驻内存与线程数 |

完整捕获链路的 `capture_16mib_update`、`capture_16mib_insert`、P50/P95、最大值与调用线程心跳等待见下文“完整捕获链路基准”一节。这里的调用线程是同步基准执行 `ApplicationService::capture` 的线程，不代表生产 GPUI 主线程。

脚本逐样本打印原始值，并输出每项指标的 `median`、`p95` 和 `max`。搜索测试和壳层状态测试都设置了宽松的回归上限，超过两秒即失败。

## 指标边界

`cold_start_ms`、`hotkey_to_first_frame_state_ms` 和 `scroll_state_updates_ms` 测的是同步应用服务与 GPUI 壳状态边界，不包括真实窗口创建、GPU 合成、字体加载、平台输入法和无障碍树更新。`search_10k_ms` 覆盖真实临时 SQLite/FTS 的只读连接、FTS 条目标识一致性校验、`char_signature` `MATCH` 候选过滤，以及候选上的原有模糊打分、排序和分页，不包含 fixture 准备与索引重建，也不包含真实 GPU 绘制。`search_10k_warm_ms` 只跳过未变化快照上的一致性校验，每次搜索仍执行 FTS5 查询与候选打分。内部写操作提交前会释放搜索会话，外部连接提交会改变 `PRAGMA data_version`，因此写后首次搜索仍会重新校验。生产 `lumaclip-native` 的搜索和历史提交已移入 `CaptureStorageActor`，因此这些状态层数值不能直接代表当前异步宿主从平台端口到 GPUI 可绘制帧的端到端时延。

`idle_rss_kib` 与 `idle_threads` 来自 `lumaclip` 常驻命令行入口，不是 `lumaclip-native` 的完整 GPUI 进程。该入口仍会初始化平台剪切板监听并轮询系统剪切板，历史输出指向临时文件并在退出时删除，因此资源数值会受宿主平台命令和会话状态影响。

因此 CI 的 Linux 基准负责阻止服务层搜索、状态转换、完整捕获、异步宿主投影、真实图片缩略图生成与持续背压链路回归，并运行这些基准记录 P50、P95 与最大值；CI run `52055450251` 的 Ubuntu、Windows、macOS 与 KWin Wayland job 全部成功，release run `52055487836` 的三平台归档、安装生命周期 smoke 与安装态剪贴板 roundtrip 也全部成功。native benchmark run `52060254097` 已取得 Windows 与 `macos-15` 的真实原生窗口指标；Linux release 构建成功，但真实窗口步骤因没有 `DISPLAY` 输出 `requires-interactive-Linux-desktop` 并失败，不能把该结果写成 Linux native window、GPU、滚动或空闲资源通过。三种目标系统上的真实平台端口到可绘制帧完整链路、真实 GPU 与完整 GUI 桌面链路、10,000 条规模的真实 native 窗口采样以及 150 ms 完整桌面链路仍需按平台边界继续补充；上述自动化 runner 结果也不替代真实 TCC/Accessibility、物理用户操作和跨应用实际插入验收。10,000 条背景叠加持续写入已由 fake 平台端口下的持续背压基准覆盖，但该证据属于无图形异步宿主链路；macOS 原生窗口既有 5 样本仍是每样本 200 条规模，10,000 条规模的真实窗口没有数据，不能写成已通过。

## 修复后 10,000 条背景叠加持续背压 5 样本（当前口径）

本轮在 macOS arm64、Rust `1.100.1`、GPUI `=0.3.0`、release 构建下直接运行 `async_host_sustained_backpressure_benchmark` 连续 5 个样本（日志 `/private/tmp/lumaclip-backpressure-review-fixes.log`）。每个样本预置 `background_records=10000` 条真实 SQLite `PersistentHistory` 背景历史，带真实 `ClipboardIoWorker`、`CaptureStorageActor`、`AsyncResidentHost` 与 `ShellProjection`；平台观察端口为 fake，不包含真实 GUI、GPU 合成或真实平台端口。`scripts/benchmark/run.sh` 已消费并汇总 `background_records`、`peak_rss_initial_bytes` 与 `peak_rss_at_background_ready_bytes`，并严格校验 `background_records==10000`。下列数据来自修复后代码直接运行持续背压基准的 5 个样本，不是完整 `scripts/benchmark/run.sh` 通过结果；后续仍需完整执行统一脚本。

| 指标 | P50 / 中位数 | P95 / 最大值 | 原始样本 |
| --- | ---: | ---: | --- |
| `backpressure.elapsed_ms` | 21952.783 ms | 22528.081 ms | 22528.081、22295.921、21952.783、21685.234、21903.843 ms |
| `backpressure.peak_rss_initial_bytes` | 9273344 bytes（8.844 MiB） | 9273344 bytes（8.844 MiB） | 9273344、9256960、9273344、9273344、9273344 bytes |
| `backpressure.peak_rss_at_background_ready_bytes` | 33046528 bytes（31.516 MiB） | 33112064 bytes（31.578 MiB） | 33046528、33046528、33112064、33112064、32997376 bytes |
| `backpressure.peak_rss_mib` | 519.094 MiB | 519.141 MiB | 519.094、519.094、519.125、519.141、519.094 MiB |
| `backpressure.ui_tick_max_ms` | 3.751 ms | 4.019 ms | 3.535、3.263、3.751、4.019、3.760 ms |
| `backpressure.heartbeat_max_ms` | 3.118 ms | 6.624 ms | 6.492、1.531、6.624、3.118、2.872 ms |

本轮 `backpressure.peak_rss_bytes` median 为 544309248 bytes、P95/最大值为 544358400 bytes；`peak_rss_at_worker_backpressure_bytes` median 为 134414336、P95/最大值为 134414336；`peak_rss_at_queue_saturation_bytes` median 为 291586048、P95/最大值为 291651584。5 个样本的 `ui_tick_p95_ms` 为 0.002、0.001、0.001、0.002、0.002 ms（median 0.002 ms、max 0.002 ms）；`heartbeat_p95_ms` median 为 1.508 ms、P95/最大值为 1.512 ms；`heartbeat_unaccounted` 均为 0。每个样本的 `background_records=10000`、`backpressure_cap=8`、`worker_stall_before_ticks=5`、`batches=10`、`delivered_records=10`、`verified_search_queries=10`、`final_history_revision=10`、`cleanup=ok`、`status=completed`。

`elapsed_ms` 从 10,000 条背景历史就绪后开始计时，覆盖背景就绪后的 worker/actor/宿主启动、初始无命中搜索、连续捕获与逐批搜索校验全过程；背景模板生成、复制、打开与等待镜像修复不计入。`getrusage` 各阶段值是进程生命周期累计峰值 RSS，不是瞬时 RSS，只反映在该阶段时点读取到的累计峰值。`backpressure_cap` 仍是宿主暂停 tick 的饱和窗口内观察端口的累计轮询计数，不是实时队列占用。UI tick 与 heartbeat 仍是测试内模拟，不是真实 GPUI 主线程或 GPU 帧心跳。

本轮数据把此前“当前未覆盖 10,000 条背景叠加持续写入”的陈述更新为：已由 fake 平台端口、真实 SQLite/异步宿主无图形基准覆盖。仍未覆盖真实平台端口、真实 GPU/完整 GUI 桌面链路，以及 10,000 条规模的真实 native 窗口采样；macOS 原生窗口既有 5 样本仍是每样本 200 条确定性历史规模，10,000 条规模的真实窗口没有数据，不能写成通过。native benchmark run `52060254097` 已取得 Windows 与 `macos-15` 原生窗口成功样本；Linux release 构建成功但因没有 `DISPLAY` 没有真实 X11/GPU 窗口指标。CI run `52055450251` 与 release run `52055487836` 已分别完成三平台 CI/Wayland 门禁和三平台归档、安装生命周期 smoke、安装态剪贴板 roundtrip，但这些结果不替代真实桌面权限与物理交互验收，MVP 未整体完成。

## 修复前 10,000 条背景叠加持续背压 5 样本（历史快照）

以下为修复前代码直接运行 `async_host_sustained_backpressure_benchmark` 的 5 个样本，保留为历史快照，不再是当前结果；当前结果见上一节“修复后 10,000 条背景叠加持续背压 5 样本（当前口径）”。

| 指标 | P50 / 中位数 | P95 / 最大值 | 原始样本 |
| --- | ---: | ---: | --- |
| `backpressure.elapsed_ms` | 21957.586 ms | 22148.440 ms | 21957.586、21979.343、21711.530、22148.440、21801.191 ms |
| `backpressure.peak_rss_initial_bytes` | 9224192 bytes（8.797 MiB） | 9240576 bytes（8.812 MiB） | 9207808、9207808、9224192、9224192、9240576 bytes |
| `backpressure.peak_rss_at_background_ready_bytes` | 33079296 bytes（31.547 MiB） | 33095680 bytes（31.562 MiB） | 33095680、33079296、33062912、33079296、33062912 bytes |
| `backpressure.peak_rss_mib` | 518.797 MiB | 518.875 MiB | 518.828、518.750、518.875、518.766、518.797 MiB |
| `backpressure.ui_tick_max_ms` | 4.504 ms | 5.470 ms | 4.504、5.004、5.470、4.016、4.336 ms |
| `backpressure.heartbeat_max_ms` | 3.318 ms | 3.591 ms | 3.591、1.643、2.592、3.318、3.471 ms |

修复前该轮 `backpressure.peak_rss_bytes` median 为 543997952 bytes、P95/最大值为 544079872 bytes；`peak_rss_at_worker_backpressure_bytes` median 为 134397952、P95/最大值为 134414336；`peak_rss_at_queue_saturation_bytes` median 为 291340288、P95/最大值为 291373056；5 个样本的 `ui_tick_p95_ms` 均为 0.002 ms；`heartbeat_p95_ms` median 为 1.262 ms、P95/最大值为 1.272 ms；`heartbeat_unaccounted` 均为 0。

## 上一轮统一脚本 5 样本（历史快照）

以下为新增真实图片缩略图与 macOS 原生窗口采样之前的统一脚本 5 样本，保留为历史快照；持续背压当前状态见“修复后 10,000 条背景叠加持续背压 5 样本（当前口径）”一节。

该轮在 macOS arm64、Rust `1.100.1`、release 构建下通过完整 `scripts/benchmark/run.sh` 采集 5 个样本，包含 `ps` 空闲采样和清理校验，日志为 `/private/tmp/lumaclip-benchmark-final.log`。

状态层、常驻入口与完整捕获结果：

| 指标 | P50 / 中位数 | P95 | 最大值 | 最小值 |
| --- | ---: | ---: | ---: | ---: |
| `search_10k_ms` | 13.050333 ms | 15.333958 ms | — | — |
| `search_10k_warm_ms` | 9.493792 ms | 12.235042 ms | — | — |
| `cold_start_ms` | 0.009792 ms | 0.063625 ms | — | — |
| `hotkey_to_first_frame_state_ms` | 0.033834 ms | 0.037792 ms | — | — |
| `scroll_state_updates_ms` | 0.001167 ms | 0.001333 ms | — | — |
| `idle_rss_kib` | 13296 KiB | 13344 KiB | — | — |
| `idle_threads` | 6 | 6 | — | — |
| `capture_16mib_update` | 1723.463 ms | 2240.211 ms | 2240.211 ms | 1676.911 ms |
| `capture_16mib_insert` | 1482.394 ms | 1572.772 ms | 1572.772 ms | 1424.759 ms |
| `async_host_16mib_insert` | 2684.571 ms | 2930.514 ms | 2930.514 ms | 2587.643 ms |

`async_host_16mib_insert` 同轮共采集 9026 个宿主 tick，`ui_tick` P50 为 0.000 ms、P95 为 0.001 ms、最大值为 4.289 ms。持续 10×16 MiB 背压结果如下：

| 指标 | P50 / 中位数 | P95 / 最大值 | 原始样本 |
| --- | ---: | ---: | --- |
| `backpressure.elapsed_ms` | 22156.530 ms | 23784.222 ms | 23784.222、22156.530、22144.959、21876.032、22223.623 ms |
| `backpressure.peak_rss_mib` | 514.359 MiB | 546.375 MiB | 514.453、546.375、498.297、514.359、498.281 MiB |
| `backpressure.ui_tick_max_ms` | 5.008 ms | 6.072 ms | 6.072、4.131、5.287、5.008、4.064 ms |
| `backpressure.heartbeat_max_ms` | 2.441 ms | 2.848 ms | 2.517、2.441、1.562、2.848、1.542 ms |

背压同轮的 `peak_rss` 中位数为 539344896 bytes、最大值为 572915712 bytes；`ui_tick_p95` 的汇总 median/P95/max 均为 0.001 ms；`heartbeat_p50` 汇总 median/P95/max 为 1.338/1.422/1.422 ms；`heartbeat_p95` 汇总 median/P95/max 为 1.507/1.509/1.509 ms。每个样本的 `batches`、`delivered_records`、`verified_search_queries` 与 `final_history_revision` 均为 10，`backpressure_cap` 均为 8，`cleanup` 均为 `ok`。`scripts/benchmark/run.sh` 已记录并汇总 `worker_stall_before_ticks` 与 `heartbeat_unaccounted`。

## 上一轮最终统一脚本 5 样本（历史快照）

该轮在 macOS 26.6.2 arm64、Rust `1.100.1`、release 构建下通过完整 `scripts/benchmark/run.sh` 采集 5 个样本，日志为 `/private/tmp/lumaclip-benchmark-final-unified.log`。脚本新增真实图片缩略图基准（固定 release）与 macOS 原生窗口采样（release `lumaclip-native --native-benchmark`，每样本 200 条确定性历史、60 步 `ArrowDown`、1500 ms 空闲等待，经 LaunchServices 激活临时应用包），两者均严格校验完成状态与清理结果。本节为 10,000 条背景叠加接入持续背压基准之前的统一脚本快照；其中真实图片缩略图与 macOS 原生窗口采样条款仍是当前最新本机证据，持续背压当前状态见上文。

状态层、常驻入口与完整捕获结果：

| 指标 | P50 / 中位数 | P95 | 最大值 | 最小值 |
| --- | ---: | ---: | ---: | ---: |
| `search_10k_ms` | 13.115541 ms | 13.738625 ms | 13.738625 ms | 12.468459 ms |
| `search_10k_warm_ms` | 9.492041 ms | 9.595041 ms | 9.595041 ms | 9.185542 ms |
| `cold_start_ms` | 0.010375 ms | 0.063625 ms | 0.063625 ms | 0.008708 ms |
| `hotkey_to_first_frame_state_ms` | 0.032916 ms | 0.038125 ms | 0.038125 ms | 0.032084 ms |
| `scroll_state_updates_ms` | 0.001167 ms | 0.001291 ms | 0.001291 ms | 0.000791 ms |
| `idle_rss_kib` | 13216 KiB | 13296 KiB | 13296 KiB | 13200 KiB |
| `idle_threads` | 6 | 6 | 6 | 6 |
| `capture_16mib_update` | 1733.850 ms | 1800.065 ms | 1800.065 ms | 1695.802 ms |
| `capture_16mib_insert` | 1599.436 ms | 1636.612 ms | 1636.612 ms | 1531.723 ms |
| `async_host_16mib_insert` | 2781.919 ms | 2839.084 ms | 2839.084 ms | 2705.055 ms |

`capture_16mib_update` 原始样本为 1800.065、1733.850、1695.802、1706.925、1737.728 ms，调用线程心跳 P50 1733.855 ms、P95/最大值 1800.071 ms；`capture_16mib_insert` 原始样本为 1531.723、1636.612、1612.816、1599.436、1555.458 ms，心跳 P50 1599.441 ms、P95/最大值 1636.625 ms。`async_host_16mib_insert` 原始样本为 2839.084、2788.831、2781.919、2758.152、2705.055 ms，同轮共采集 11094 个宿主 tick，`ui_tick` P50 为 0.000 ms、P95 为 0.001 ms、最大值为 5.003 ms。完整捕获、异步宿主、缩略图与背压的 `cleanup` 均为 `ok`，`status` 均为 `completed`。

持续 10×16 MiB 背压结果如下：

| 指标 | P50 / 中位数 | P95 / 最大值 | 原始样本 |
| --- | ---: | ---: | --- |
| `backpressure.elapsed_ms` | 22686.819 ms | 24366.377 ms | 23853.452、22623.889、24366.377、22686.819、22356.964 ms |
| `backpressure.peak_rss_mib` | 498.391 MiB | 514.297 MiB | 497.453、498.406、497.453、498.391、514.297 MiB |
| `backpressure.ui_tick_max_ms` | 5.624 ms | 6.665 ms | 5.118、5.624、6.665、6.262、4.575 ms |
| `backpressure.heartbeat_max_ms` | 3.694 ms | 91.287 ms | 3.694、1.359、91.287、2.405、4.539 ms |

背压同轮的 `peak_rss` 中位数为 522600448 bytes、最大值为 539279360 bytes；`ui_tick_p50` 汇总 median/P95/max 均为 0.001 ms，`ui_tick_p95` 汇总为 0.002/0.006/0.006 ms；`heartbeat_p50` 汇总 median/P95/max 为 0.723/0.879/0.879 ms，`heartbeat_p95` 汇总为 1.261/1.291/1.291 ms。样本 3 出现一次 `heartbeat_max_ms` 离群值 91.287 ms，样本 1 出现 `heartbeat_unaccounted=1`，其余样本为 3.694、1.359、2.405、4.539 ms 与未计数 0；离群值与未计数心跳保留在记录中，不以单次最优样本替代汇总。每个样本的 `batches`、`delivered_records`、`verified_search_queries` 与 `final_history_revision` 均为 10，`backpressure_cap` 均为 8，`worker_stall_before_ticks` 均为 5，`observer_max_poll_gap_ms` median 为 1670.444 ms、P95/最大值为 1758.297 ms。`backpressure_cap` 仍是宿主暂停 tick 饱和窗口的累计轮询计数，不是实时队列占用。

### 真实图片缩略图基准

`crates/application-service/tests/thumbnail_benchmark.rs` 在 release 构建下生成确定性 4096×4096 RGBA 渐变棋盘 PNG（346017 bytes，夹具生成不计时），每个样本新建真实 `AsyncThumbnailStore::new(1)`，测量调度调用、后台真实解码/缩放/PNG 编码、约 16 ms 调用线程心跳以及每样本 100 次缓存命中，并校验 256×256 PNG 产物可解码且尺寸一致。生成耗时通过调用线程心跳轮询缓存命中观察，包含最多一个心跳周期的观测粒度，不能当作纯解码耗时。debug 构建输出 `status=skipped` 与 `skipped_reason=release_build_required`，统一脚本拒绝跳过、失败或 `cleanup!=ok`。本轮 release 5 样本结果：

| 指标 | 实测值 |
| --- | ---: |
| `thumbnail.schedule_call_p50_ms` / `max_ms` | 0.139208 / 0.146750 ms |
| `thumbnail.generation_p50_ms` / `p95_ms` / `max_ms` / `min_ms` | 77.235250 / 80.217875 / 80.217875 / 60.244166 ms |
| `thumbnail.ui_heartbeat_max_ms` | 20.184583 ms |
| `thumbnail.cache_hit_p50_ms` / `max_ms` | 0.000333 / 0.046167 ms |
| `thumbnail.artifact_width` × `height` / `bytes` | 256 × 256 / 14171 |

调度调用中位数 0.139 ms、最大 0.147 ms，缓存命中中位数 0.000333 ms；后台生成单个 4096×4096 图片到 256×256 PNG 的中位耗时约 77 ms，调用线程心跳最大间隔约 20 ms（约一个 16 ms 心跳周期的观测粒度加调度抖动），说明真实缩略图生成在后台 `AsyncThumbnailStore` 执行，没有同步阻塞调用线程。该基准直接驱动真实 `AsyncThumbnailStore` 与真实图片编解码，但不经过 GPUI 渲染、平台剪切板或完整历史投影链路，仍不替代真实桌面完整对象链路验收。

### 原生窗口采样

`lumaclip-native --native-benchmark` 默认关闭，生产模式不读取采样配置；采样模式不注册真实系统全局快捷键，而是经真实宿主热键路径注入 `ShellInput::GlobalHotkey`，保留真实的 `ClipboardIoWorker`、`CaptureStorageActor`、`PersistentHistory`、`AsyncThumbnailStore`、GPUI 窗口与 macOS helper。配置环境变量为 `LUMACLIP_NATIVE_BENCHMARK_RECORDS`（默认 200，1..=10000）、`LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS`（默认 60，1..=1000）、`LUMACLIP_NATIVE_BENCHMARK_IDLE_MS`（默认 1500，0..=60000）与 `LUMACLIP_NATIVE_BENCHMARK_STARTUP_DELAY_MS`（默认 250，0..=5000），非法值返回非零退出。未设置 `LUMACLIP_HISTORY` 时自动创建并清理隔离临时历史目录。

在自动化终端中裸可执行文件可能被 macOS 拒绝前台激活，窗口保持遮挡时 GPUI 不会触发 `on_next_frame`，采样会在 10 秒后返回稳定错误码 `first_frame_present_timeout`。Unix 入口在 macOS 上把 release 二进制包装为最小 `.app` 应用包并通过 LaunchServices 的 `open -W -n` 启动，使真实窗口由系统激活；Linux 入口要求可连接的 X11 `DISPLAY`，直接启动真实二进制并由进程自身的 `window_active` 回调确认激活；Windows 入口要求 `SystemInformation.UserInteractive`，直接启动真实二进制并从同一进程读取资源。缺少桌面时默认输出 `skipped`，设置 `LUMACLIP_NATIVE_BENCHMARK_REQUIRE_DESKTOP=1` 变为非零退出。`benchmark.native.*` 包含：

- `first_frame_render_ms`：从热键输入派发到真实 `Render::render` 进入的耗时
- `first_frame_presented_ms`：从热键输入派发到 `window.on_next_frame` 回调确认上一帧完成绘制与呈现的耗时；回调在下一帧请求开始时执行，因此包含等待下一帧信号的间隔，是保守上界而不是纯 GPU 绘制耗时
- `window_active`、`window_width_px`、`window_height_px`：首帧呈现回调时真实窗口的激活状态与像素尺寸
- `scroll_frames_count`、`scroll_frames_p50_ms` / `p95_ms` / `max_ms` / `min_ms`：每个滚动步从真实 `ArrowDown` 输入派发到下一帧回调确认呈现的耗时分布，同样包含等待下一帧信号的间隔
- `idle_window_hidden`、`idle_ready`：`Escape` 关闭 Quick Picker 后，宿主通过 `app.hide()` 并在下一轮事件泵确认视图全部隐藏且窗口失活后输出；外部脚本在出现 `idle_ready=1` 后、进程等待 `idle_ms` 期间采样空闲 RSS 与线程数
- `status`、`error_code`：完成时为 `completed`；失败阶段提供 `first_frame_render_timeout`、`first_frame_present_timeout`、`search_ready_timeout`、`scroll_frame_timeout`、`window_hidden_timeout`、`quick_picker_not_visible`、`scroll_metrics_unavailable`、`scroll_focus_not_advanced` 等稳定错误码

`native-window.sh` 与 `native-window.ps1` 严格校验 `completed`、`window_active=true`、`idle_window_hidden=true` 与滚动帧数等于配置步数，任一失败都会使脚本非零退出。本轮 macOS release 5 样本（每样本 60 步滚动）结果：

| 指标 | P50 / 中位数 | P95 | 最大值 | 最小值 | 原始样本 |
| --- | ---: | ---: | ---: | ---: | --- |
| `native_first_frame_render_ms` | 45.507 ms | 53.136 ms | 53.136 ms | 29.194 ms | 45.507、29.194、46.047、53.136、35.432 ms |
| `native_first_frame_presented_ms` | 104.710 ms | 125.616 ms | 125.616 ms | 75.512 ms | 125.616、81.281、104.710、114.062、75.512 ms |
| `native_scroll_frames_p50_ms` | 16.664 ms | 16.666 ms | 16.666 ms | 16.662 ms | 16.663、16.665、16.662、16.664、16.666 ms |
| `native_scroll_frames_p95_ms` | 16.746 ms | 16.921 ms | 16.921 ms | 16.719 ms | 16.719、16.754、16.740、16.921、16.746 ms |
| `native_scroll_frames_max_ms` | 20.376 ms | 22.904 ms | 22.904 ms | 16.935 ms | 16.935、20.376、22.904、17.365、21.821 ms |
| `native_scroll_frames_min_ms` | 12.830 ms | 16.395 ms | 16.395 ms | 10.395 ms | 16.395、12.830、10.395、15.981、11.512 ms |
| `native_idle_rss_kib` | 104752 KiB | 105520 KiB | 105520 KiB | 100528 KiB | 104672、104752、100528、105520、105456 KiB |
| `native_idle_threads` | 12 | 13 | 13 | 12 | 13、12、12、13、12 |

5 个样本的 `window_active` 均为 `true`，窗口尺寸均为 640×512 px，`scroll_frames_count` 均为 60，`idle_window_hidden=true`、`idle_ready=1` 与 `status=completed` 全部满足。首帧 render 进入中位数 45.507 ms、呈现确认上界中位数 104.710 ms；在此之前的单次 20 步手动探针中曾观察到呈现确认上界 176.035 ms，另一次子代理桌面运行记录为 103.355 ms，说明该上界受桌面会话与下一帧调度影响，不能只取单次最优值。滚动帧 P50 稳定在约 16.66 ms，与 60 Hz 下一帧节奏一致；最大值出现 20.376–22.904 ms 的离群帧。窗口隐藏后的 `lumaclip-native` 空闲 RSS 中位数 104752 KiB、线程数中位数 12，明显高于无图形依赖的 `lumaclip` 常驻入口（13216 KiB / 6 线程），两者不可互相替代。原生采样每样本为 200 条确定性历史规模，只覆盖 macOS 本机真实 GPUI 窗口与真实 helper 交互的启动、滚动与空闲读数；10,000 条规模的真实 native 窗口没有数据，仍不代表 TCC、Accessibility/AX、Automation、VoiceOver、IME、跨应用实际插入或 10,000 条背景叠加持续写入的 150 ms 完整桌面链路已经验收。native benchmark run `52060254097` 已补充 Windows 与 `macos-15` 原生窗口成功样本；Windows 首帧 render/present 为 884.293/1260.081 ms、60 步滚动 P50/P95/最大值为 15.827/31.294/32.589 ms、空闲 RSS/线程为 45432 KiB/12，macOS 首帧 render/present 为 10.101/243.870 ms、窗口为 640×509 px、60 步滚动 P50/P95/最大值为 16.664/17.441/133.329 ms、空闲 RSS/线程为 73536 KiB/13，均为 `completed`；Linux release 构建成功但真实窗口步骤因没有 `DISPLAY` 未取得真实 X11/GPU 窗口证据。这些呈现与滚动耗时包含等待下一帧信号的间隔，是保守上界，不是纯 GPU 绘制耗时；自动化结果仍不替代 TCC、Accessibility/AX、Automation、VoiceOver、IME、跨应用实际插入等真实桌面验收。

### macOS 原生 provider 延迟基准

以下命令只在可访问真实 `NSPasteboard` 的交互式 macOS 桌面会话中执行

```bash
cargo test -p lumaclip-application --test macos_clipboard_roundtrip -- --ignored provider_promise_latency_benchmark --nocapture
```

该用例在测试进程内直接驱动 `MacCommandClipboard` AppKit 适配器。生产 helper 内部复用同一 AppKit 后端，因此该基准量化 `stringForType`、`dataForType` 和 `propertyListForType` 在 AppKit 内同步等待 provider promise fulfillment 并物化 Foundation 对象的成本。Rust 的 16 MiB 预算只能拒绝 AppKit 已返回的对象。写入与读取两项分别记录，合计耗时用于覆盖 AppKit 在写入或读取任一阶段同步 fulfillment 的实现差异。50 MiB 用例必须返回 `clipboard_size_limit_exceeded`，同时保留实际同步物化延迟。

该用例不经过 `lumaclip-macos-pasteboard-helper` 的 stdio 协议、监督超时、kill/wait 或重启路径，也没有测量生产 UI 心跳。因此这些数值不能当作当前 helper 生产路径的端到端延迟上限。真实 helper 生产路径的慢 provider 与挂死 provider 已由独立交互式 macOS 用例 `real_helper_slow_and_hung_provider_reads_do_not_block_main_thread` 验证，详见下一节。非交互式沙箱和 CI 会话不得把未执行的 ignored 用例计为通过。

### 真实 helper 慢 provider 与挂死 provider 用例

以下命令只在可访问真实 `NSPasteboard` 的交互式 macOS 桌面会话中执行

```bash
cargo test -p lumaclip-application --test macos_clipboard_roundtrip -- --ignored real_helper_slow_and_hung_provider_reads_do_not_block_main_thread --nocapture
```

该用例通过真实 `MacPasteboardHelperClipboard`、`ClipboardIoWorker`、helper 子进程与监督层验证慢 provider 读取、挂死 provider 触发 `ReadSnapshot` 超时、kill/wait 回收、退避重启、generation 推进与恢复后的写回读取闭环。当前基线允许一次可恢复的初始启动，仍严格断言慢 provider、挂死 provider、`ReadSnapshot` 超时、kill/wait、退避、恢复以及最终 `spawns==reaps`。连续 3 次交互式 macOS 桌面通过：run1 慢 provider 180.038 ms / 最大心跳 1.544 ms、挂死 provider 1019.538 ms / 最大心跳 1.882 ms；run2 为 179.446/1.528 ms 与 1014.821/1.725 ms；run3 为 173.789/1.532 ms 与 1033.635/4.680 ms。三次均从 `gen1/restart1/reaps1` 推进到 `gen2/restart1`，最终 `spawns=2`、`reaps=2`，无残留进程。调整前一次成功日志的慢 provider 195.101 ms 与挂死 provider 1041.629 ms，以及更早的 288.163/1027.722、179.420/1040.982 等记录，均保留为历史快照。该证据覆盖 helper 生产路径的慢 provider、挂死 provider、超时回收与重启恢复，仍不替代 TCC、Accessibility/AX、Automation、VoiceOver、IME、跨应用实际插入、真实 `lumaclip-native` GPU 首帧、原生窗口、真实图片缩略图或 150 ms 完整桌面链路验收。

## macOS release 基线

以下 2026-12-25 历史基线来自 macOS arm64 本机实测，构建模式为 release，样本数 3，Rust 1.100.1。当时搜索仍为纯内存实现，不读取 SQLite/FTS，`search_10k_ms` 为 18.21–18.85 ms；其余状态层指标观测边界与上表一致。原始逐样本值未保留，无法回算 P95，表内保留中位数与最大值；后续发布复测需同时记录 P95。

| 指标 | 中位数 | 最大值 |
| --- | --- | --- |
| `search_10k_ms`（旧纯内存基线） | 18.21 ms | 18.85 ms |
| `cold_start_ms` | 0.0124 ms | 0.0133 ms |
| `hotkey_to_first_frame_state_ms` | 0.0327 ms | 0.0343 ms |
| `scroll_state_updates_ms` | 0.00104 ms | 0.00117 ms |
| `idle_rss_kib` | 本次未采样 | 本次未采样 |
| `idle_threads` | 本次未采样 | 本次未采样 |

该历史基线轮次中，沙箱拒绝执行 `/bin/ps`，因此没有刷新 `lumaclip` 常驻入口的 RSS 与线程数。历史镜像写入器现在常驻一个后台线程，旧的双线程数字不能继续作为当前基线。状态层数值只覆盖同步应用服务与 GPUI 壳状态层。当前 native benchmark run `52060254097` 已补充 Windows 与 `macos-15` 的真实原生窗口资源样本；Linux 因没有 `DISPLAY` 仍缺真实 X11/GPU 窗口证据。真实窗口创建、GPU 合成、平台权限、输入法和完整 `lumaclip-native` 资源仍需按上述边界解读，不能把 runner 成功泛化为 TCC 或物理交互验收。

*此前 2026-12-25 轮次（历史快照）*：在 macOS arm64、Rust 1.100.1 下通过 `scripts/benchmark/run.sh` 的 release 配置采集 5 个样本，另以 debug 配置独立采集 5 个搜索样本。状态层、常驻入口和搜索实测如下。

| 指标 | 构建模式 | 样本数 | P50 | P95 | 最大值 | 最小值 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| `search_10k_ms` | release | 5 | 26.583209 ms | 27.510000 ms | 27.510000 ms | 25.868042 ms |
| `search_10k_warm_ms` | release | 5 | 21.653958 ms | 22.306916 ms | 22.306916 ms | 21.422208 ms |
| `search_10k_ms` | debug | 5 | 286.662000 ms | 295.106375 ms | 295.106375 ms | 285.988000 ms |
| `search_10k_warm_ms` | debug | 5 | 276.700167 ms | 277.943542 ms | 277.943542 ms | 274.332291 ms |
| `cold_start_ms` | release | 5 | 0.010542 ms | 0.203500 ms | 0.203500 ms | 0.007125 ms |
| `hotkey_to_first_frame_state_ms` | release | 5 | 0.033250 ms | 0.039041 ms | 0.039041 ms | 0.031208 ms |
| `scroll_state_updates_ms` | release | 5 | 0.001167 ms | 0.001208 ms | 0.001208 ms | 0.000792 ms |
| `idle_rss_kib` | release | 5 | 13280 KiB | 13344 KiB | 13344 KiB | 13248 KiB |
| `idle_threads` | release | 5 | 6 | 7 | 7 | 6 |

release 搜索原始样本中，冷会话为 25.868042、27.510000、26.583209、26.021292、26.648000 ms，热缓存为 21.567958、21.422208、22.033167、22.306916、21.653958 ms。debug 冷会话为 295.106375、286.662000、285.988000、286.310709、294.177000 ms，热缓存为 276.700167、277.410375、277.943542、274.332291、275.158500 ms。本轮统一脚本完成全部 5 个样本，进程资源采样通过，不再使用先前被沙箱拒绝时的未采样状态。

冷会话搜索在索引列顺序与内容影子表布局正确时，通过 `clips_fts_content` 的 `id` 与 `c0` 做快速条目标识校验，布局不符时回退到虚拟表全量校验。该扫描仍随条数线性增长，10,000 条下 release 冷会话约 26.6 ms，低于 50 ms 目标与 2 s 测试上限，但 100,000 条规模仍存在超过 50 ms 目标的风险。热缓存只省去同一数据库快照上的重复一致性校验，release 仍约 21.7 ms，不能视为零成本。以上数值均不包含真实 GPU、窗口绘制或生产异步宿主端到端时延。

**此前 5 样本（历史快照）**：macOS 26.6.2 arm64、Rust 1.100.1、release、5 样本，当时通过同一 `scripts/benchmark/run.sh` 完整运行，状态层与常驻入口结果如下。

| 指标 | 样本数 | P50 | P95 | 最大值 | 最小值 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `search_10k_ms` | 5 | 12.398916 ms | 12.640917 ms | 12.640917 ms | 12.276917 ms |
| `search_10k_warm_ms` | 5 | 8.942750 ms | 9.486000 ms | 9.486000 ms | 8.907833 ms |
| `cold_start_ms` | 5 | 0.008000 ms | 0.951583 ms | 0.951583 ms | 0.007417 ms |
| `hotkey_to_first_frame_state_ms` | 5 | 0.033458 ms | 0.041291 ms | 0.041291 ms | 0.030542 ms |
| `scroll_state_updates_ms` | 5 | 0.001125 ms | 0.001250 ms | 0.001250 ms | 0.000792 ms |
| `idle_rss_kib` | 5 | 13264 KiB | 13312 KiB | 13312 KiB | 13184 KiB |
| `idle_threads` | 5 | 6 | 6 | 6 | 6 |

搜索冷会话原始值为 12.329250、12.276917、12.423417、12.640917、12.398916 ms，热缓存为 8.907833、8.942750、8.936958、9.486000、9.017667 ms。`cold_start_ms` 首个样本为 0.951583 ms，其余样本为 0.007417–0.008334 ms，因此中位数为 0.008000 ms、P95 与最大值为 0.951583 ms。此前 26.58 ms 搜索、13280 KiB RSS、7 线程等数值保留为历史快照；上述指标仍只覆盖状态层与 `lumaclip` 常驻命令行入口。

2026-12-25 在 macOS 26.6.2 的交互式桌面会话、debug 测试配置、单样本下执行 `provider_promise_latency_benchmark`（历史直接适配器实测），结果如下。该测试不是 release 基准，也没有测量独立 UI 心跳，只量化 AppKit 同步 fulfillment 对调用线程的实际阻塞。

| 指标 | 实测值 |
| --- | ---: |
| `macos_slow_provider_write_ms` | 0.046 ms |
| `macos_slow_provider_poll_ms` | 163.331 ms |
| `macos_slow_provider_total_ms` | 163.376 ms |
| `macos_50mib_write_ms` | 0.104 ms |
| `macos_50mib_poll_ms` | 36.801 ms |
| `macos_50mib_total_ms` | 36.905 ms |

50 MiB 用例按预期返回 `clipboard_size_limit_exceeded`，同时记录 AppKit 在拒绝前同步物化 provider 的耗时。生产路径已经通过 helper 进程隔离 AppKit，由监督层用超时、kill/wait 和退避重启限制父进程等待。上表仍直接测量 AppKit 适配器，不能代表 helper 端到端延迟或生产 UI 心跳。真实 helper 生产路径的慢 provider、挂死 provider、超时回收、退避重启与恢复写回读取已由 `real_helper_slow_and_hung_provider_reads_do_not_block_main_thread` 独立用例验证，结果见上文“真实 helper 慢 provider 与挂死 provider 用例”。该证据仍不替代真实 `lumaclip-native` GPU 首帧、真实图片缩略图、TCC/Accessibility/AX/Automation/VoiceOver/IME、跨应用实际插入或 150 ms 完整桌面链路验收。

## 完整捕获链路基准

`capture_latency_benchmark` 使用真实 `ApplicationService` 与真实 `PersistentHistory` 临时 SQLite 权威数据库，覆盖 10,000 条确定性普通纯文本背景历史与 16 MiB 文本对象的同步捕获链路。背景模板生成、SQLite 模板复制、历史打开、等待启动镜像修复以及子进程启动都属于数据准备，不计入捕获样本。当前生产 `lumaclip-native` 把这部分历史和 SQLite 工作放在 `CaptureStorageActor` 线程，因此基准数值反映生产 actor 侧的工作成本与积压风险，不是 GPUI 主线程阻塞时长。

### 指标定义

| 指标 | 观测边界 |
| --- | --- |
| `capture_16mib_update` | 背景历史中已存在等价 16 MiB 文本对象，`ApplicationService::capture` 命中表示摘要后执行精确等价比较、预览生成、SQLite 权威提交与缩略图调度，返回 `ClipboardUpdated` |
| `capture_16mib_insert` | 背景历史为 10,000 条普通纯文本且不含 16 MiB 对象，`ApplicationService::capture` 摘要未命中后新增条目、生成预览、提交 SQLite 并调度缩略图，返回 `ClipboardAdded` 与内联清理事件 |
| `samples` | 每个场景的捕获样本数，默认 5，可用 `LUMACLIP_BENCHMARK_SAMPLES` 调整，脚本与基准都要求正整数 |
| `p50_ms` / `p95_ms` | 对样本耗时使用最近秩法计算的分位数，P50 取第 `ceil(0.5 × n)` 个升序样本，P95 取第 `ceil(0.95 × n)` 个升序样本，小样本下 P95 通常等于最大值 |
| `max_ms` / `min_ms` | 样本中的最大值与最小值，单位为毫秒 |
| `ui_heartbeat_p50_ms` / `ui_heartbeat_p95_ms` / `ui_heartbeat_max_ms` / `ui_heartbeat_min_ms` | 调用线程心跳等待的分位数与极值。心跳线程每 16 ms 向执行 `service.capture` 的同一线程发送时间戳，记录同步捕获期间无法处理的最大等待。字段名沿用历史脚本，测量对象是同步服务调用线程，不是生产 GPUI 主线程，也不包含真实 GPUI 帧调度 |
| `raw_ms` / `raw_ui_heartbeat_ms` | 每个样本的原始捕获耗时与最大心跳等待，供排查抖动 |
| `heartbeat_interval_ms` | 模拟 UI 心跳的发送间隔，当前固定为 16 ms |
| `build_profile` / `rustc` / `platform` | 构建模式、Rust 编译器版本与宿主平台；脚本通过 `LUMACLIP_BENCHMARK_RUSTC` 传入 `rustc --version` 结果，直接运行测试时回退到调用本机 `rustc --version` |
| `status` / `cleanup` | 基准是否完整执行以及临时目录是否清理成功，debug 构建输出 `status=skipped`，脚本拒绝把跳过状态当作通过 |

每个样本的计时只包围 `service.capture(observation)` 调用，覆盖观察的敏感扫描与表示摘要预计算、摘要命中后的 16 MiB 精确等价比较、240 字符预览生成、SQLite 权威事务提交、缩略图端口调度调用以及返回事件构造。缩略图端口只记录调度次数与纯文本长度，不克隆 16 MiB 正文。心跳最大等待只计算捕获结束前已发送的心跳，不包含事件断言、结果输出或子进程退出耗时。计时不包含 16 MiB 负载构造、背景模板生成、SQLite 模板复制与打开、等待启动镜像修复、子进程启动与退出、后台镜像异步写盘以及临时目录清理。每个样本在独立子进程中执行，进程退出时终止后台镜像线程，避免 16 MiB 镜像编码占用后续样本的 CPU 与磁盘。该计时不包含 `ClipboardIoWorker` 轮询、actor 输入排队、`ShellProjection` 应用、GPUI 重绘或 macOS helper 进程通信。

### 执行命令

单独运行完整捕获基准。

```bash
CARGO_TARGET_DIR=/private/tmp/lumaclip-check-target \
  LUMACLIP_BENCHMARK_SAMPLES=5 \
  cargo test -p lumaclip-application --test capture_latency_benchmark \
  --release --locked -- --nocapture
```

通过统一脚本运行状态层与完整捕获基准。

```bash
CARGO_TARGET_DIR=/private/tmp/lumaclip-check-target \
  LUMACLIP_BENCHMARK_PROFILE=release \
  LUMACLIP_BENCHMARK_SAMPLES=5 \
  scripts/benchmark/run.sh
```

`scripts/benchmark/run.sh` 保留原有搜索、壳层状态和常驻入口资源指标，并固定以 release 构建运行完整捕获基准，输出 `benchmark.capture_profile=release` 与全部 `benchmark.capture.*` 字段。脚本先预编译再运行基准。基准子进程失败、缺少 `benchmark.capture.status=completed` 或任何指标步骤失败时脚本以非零状态退出，不会把跳过或失败记录为通过。

### 此前 macOS release 样本（历史快照）

2026-12-25 在 macOS 26.6.2、arm64、Rust 1.100.1、release 构建下通过完整结束的 `scripts/benchmark/run.sh` 实测，样本数 5。以下数值代表 `ApplicationService::capture` 的同步调用成本，也就是当前生产 `CaptureStorageActor` 需要完成的同类历史与 SQLite 工作。它们不代表生产 `AsyncResidentHost` 的 UI 心跳、真实 `lumaclip-native` 的 GPU 首帧、窗口合成或平台权限路径。

| 指标 | 样本数 | P50 | P95 | 最大值 | 最小值 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `capture_16mib_update` | 5 | 2070.219 ms | 3034.857 ms | 3034.857 ms | 1958.427 ms |
| `capture_16mib_update.ui_heartbeat` | 5 | 2070.223 ms | 3034.867 ms | 3034.867 ms | 1958.435 ms |
| `capture_16mib_insert` | 5 | 1801.378 ms | 1806.772 ms | 1806.772 ms | 1730.275 ms |
| `capture_16mib_insert.ui_heartbeat` | 5 | 1801.383 ms | 1806.783 ms | 1806.783 ms | 1730.283 ms |

原始样本中，`capture_16mib_update` 为 3034.857、2281.269、1958.427、2070.219、1976.605 ms，`capture_16mib_insert` 为 1801.378、1806.678、1730.275、1783.027、1806.772 ms。该轮完整捕获、异步宿主、搜索、壳层状态与进程资源采样全部完成，临时目录清理状态为 `ok`。此前较短轮次中的 1665.717 ms 与 1679.338 ms P50 只保留为历史运行记录，不覆盖本次完整 5 样本结果。

### 此前 macOS arm64 release 5 样本（历史快照）

此前 2026-12-25 轮次在 macOS 26.6.2 arm64、Rust 1.100.1、release 构建下通过完整 `scripts/benchmark/run.sh` 实测，样本数 5。

| 指标 | 样本数 | P50 | P95 | 最大值 | 最小值 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `capture_16mib_update` | 5 | 1599.833 ms | 1724.205 ms | 1724.205 ms | 1523.498 ms |
| `capture_16mib_update.ui_heartbeat` | 5 | 1599.838 ms | 1724.214 ms | 1724.214 ms | 1523.503 ms |
| `capture_16mib_insert` | 5 | 1447.976 ms | 1585.503 ms | 1585.503 ms | 1425.864 ms |
| `capture_16mib_insert.ui_heartbeat` | 5 | 1447.986 ms | 1585.508 ms | 1585.508 ms | 1425.869 ms |

原始样本中，`capture_16mib_update` 为 1724.205、1533.631、1599.833、1523.498、1627.759 ms，`capture_16mib_insert` 为 1425.864、1585.503、1447.976、1427.399、1454.205 ms。临时目录清理状态为 `ok`，完成状态为 `completed`。这里的 `ui_heartbeat` 是测试内同步调用线程按 16 ms 间隔接收的模拟心跳，不是真实 GPUI 主线程或 GPU 帧心跳；此前 2070.219/3034.857 ms 与 1801.378/1806.772 ms 等记录保留为历史快照。

### 如何解读与架构边界

当前实测显示 16 MiB 文本对象在 10,000 条历史下的同步捕获调用约 1.4 至 1.7 秒（此前轮次为 1.7 至 3.0 秒），处于秒级，明显高于选择器首帧 P95 小于 150 ms 的交互门槛。调用线程心跳模拟的 P95 与捕获 P95 基本一致，说明执行该同步调用的线程无法处理心跳；该心跳是测试内模拟心跳，不是真实 GPUI 或 GPU 帧心跳。

生产 `lumaclip-native` 已将精确表示比较、预览生成、完整历史提交和 SQLite 权威写入移入 `CaptureStorageActor`，并把剪贴板轮询与写回移入 `ClipboardIoWorker`，因此上述约 1.4 至 1.7 秒不再表示 GPUI 主线程同步阻塞。它仍说明 actor 侧单次大对象提交处于秒级，持续复制大对象时可能形成 worker/actor 积压。`CaptureStorageActor` 的捕获队列现为默认 32 MiB 有界预算，仅对 `PollCompleted`/`Observed` 的观察载荷按字节计费，队列满返回 `capture_actor_capture_queue_full`，控制命令、效果完成、丢弃轮询与关闭输入不占该预算；actor 接收输入时立即释放预算，`AsyncResidentHost` 用单槽暂存瞬时满额事件并在后续 tick 按序重试，不向界面报告瞬时队列满。该机制约束排队观察载荷，不缩短 actor 侧单次大对象提交时间。生产异步宿主在 fake 平台端口下的单次 16 MiB 插入端到端基准见下一节，10,000 条背景叠加持续 10×16 MiB 背压与峰值内存见上文当前记录与后续“持续背压与历史镜像流式修复”一节。上述基准仍使用 fake 平台端口，真实平台端口、真实 GPU/完整 GUI 桌面链路、10,000 条规模真实 native 窗口采样与真实桌面 UI 心跳仍缺验收。

该基准覆盖真实 `ApplicationService`、真实 `PersistentHistory` 临时 SQLite 权威提交、摘要索引、精确等价比较、预览生成和缩略图调度调用。基准直接调用 `ApplicationService::capture`，因此把 `prepare_capture` 的敏感扫描、来源规范化与表示摘要也计入同步链路。生产异步路径由 `ClipboardIoWorker` 完成采集预检，把事件交给 `CaptureStorageActor` 提交，再由宿主线程应用到 `ShellProjection`，本基准不覆盖这段排队、投影或搜索刷新。缩略图端口使用只记录调度的 fake 端口验证调度边界，16 MiB 纯文本对象没有图片表示，不执行图片解码、缩放或 PNG/TIFF 编码。基准不包含真实 `NSPasteboard` helper、Windows 或 Linux 平台适配器、系统权限弹窗、自动粘贴、GPU 绘制、真实 `lumaclip-native` 进程资源或真实 GPUI 窗口事件循环心跳。

## 生产异步常驻宿主端到端基准

`async_host_benchmark` 使用真实 `ClipboardIoWorker`、`CaptureStorageActor`、`CaptureStorageCore` 驱动的 `PersistentHistory` 临时 SQLite、`AsyncResidentHost::dispatch_pending` 与 `ShellProjection`。平台观察端口由基准控制交出时点，并且只返回一个 16 MiB 纯文本观察；写回、前台窗口与缩略图端口使用 fake 实现，缩略图恢复队列关闭，避免与样本无关的启动扫描。

每个样本在独立子进程中运行，使用复制出的 10,000 条背景 SQLite 模板和唯一样本搜索词。端到端计时从观察端口交出对象开始，到历史修订号与投影修订号均推进、当前搜索页刷新并包含目标 16 MiB 对象为止。宿主 tick 计时只包围 `dispatch_pending` 调用，不包含等待后台结果时的 sleep；全部样本的 tick 汇总记录在 `ui_tick_*` 字段中。基准校验 `ClipboardAdded`、查询标识、历史修订号、预览前缀、完整 16 MiB 正文、搜索页与 Quick Picker 投影，失败、未完成或临时目录清理失败都会使运行失败。

此前 2026-12-25 轮次（历史快照）：在 macOS 26.6.2、arm64、Rust 1.100.1、release 构建下通过 `scripts/benchmark/run.sh` 运行 5 个样本，结果如下。

| 指标 | 样本数 | P50 | P95 | 最大值 | 最小值 |
| --- | ---: | ---: | ---: | ---: | ---: |
| `async_host_16mib_insert` | 5 | 2950.100 ms | 3053.041 ms | 3053.041 ms | 2941.596 ms |
| `async_host_ui_tick` | 9974 | 0.000 ms | 0.000 ms | 3.137 ms | 0.000 ms |

端到端原始样本为 2977.337、3053.041、2950.100、2941.596、2947.660 ms，各样本最大 tick 为 2.859、3.137、2.896、2.834、3.105 ms。临时目录清理和完成状态均通过。该结果显示后台提交仍为秒级，同时宿主线程单次 tick 保持毫秒级，说明大对象提交没有同步阻塞宿主线程；端到端时长仍明显高于 150 ms 首帧门槛，不能据此宣称真实桌面交互已经达标。

`async_host_benchmark` 仍使用 fake 平台观察与写回端口，不包含真实 `NSPasteboard` helper、Windows 或 Linux 平台适配器、真实 GPUI 绘制与合成，也不覆盖持续写入；10,000 条背景叠加持续 10×16 MiB 写入已由 `async_host_backpressure` 补充，见上文当前记录与下一节，但仍只覆盖 fake 平台端口与异步宿主。真实 macOS 图片经 helper、后台采集、SQLite、缩略图队列到宿主投影的端到端验收已由 `macos_image_pipeline` 补充，见文末。CI run `52055450251`、release run `52055487836` 与 native benchmark run `52060254097` 已分别补充三平台 CI/Wayland、三平台归档与安装态剪贴板、Windows/`macos-15` 原生窗口证据；Linux native window 仍因没有 `DISPLAY` 缺少真实 X11/GPU 窗口指标。上述 runner 证据不改变本基准使用 fake 端口的观测边界，也不替代 TCC、Accessibility/AX、物理用户操作、真实 GPUI 完整链路或 150 ms 完整桌面验收。`async_host_benchmark` 与 `async_host_backpressure` 固定以 release 运行，debug 构建直接运行只输出 `status=skipped` 与 `skipped_reason=release_build_required`。

脚本固定以 release 运行完整捕获、异步宿主与持续背压基准，是为了避免 10,000 条背景准备与 16 MiB 对象在 debug 构建下过慢；debug 构建直接运行这些基准只输出跳过状态。

**此前 5 样本（历史快照）**：当时同一 release 5 样本实测 `async_host_16mib_insert` P50 2659.832 ms、P95 与最大值 2785.868 ms、最小值 2561.023 ms；原始样本为 2659.832、2785.868、2616.694、2695.144、2561.023 ms。共采集 8924 个宿主 tick，P50 0.000 ms、P95 0.001 ms、最大值 4.873 ms、最小值 0.000 ms；各样本最大 tick 为 3.990、3.812、4.873、3.621、3.558 ms。清理与完成状态均通过。更早的 2950.100/3053.041 ms 与 9974 tick 记录同样保留为历史快照。

## 持续背压与历史镜像流式修复

`crates/gpui-shell/tests/async_host_backpressure.rs` 的 `async_host_sustained_backpressure_benchmark` 在 release 构建下预置 10,000 条背景历史，待背景就绪并启动计时后使用 fake 平台观察端口连续交出默认 10 个 16 MiB 纯文本对象，覆盖真实的 `ClipboardIoWorker` 容量 4 完成通道、`CaptureStorageActor` 的 32 MiB 捕获队列与容量 64 输出通道、`PersistentHistory` 临时 SQLite、`AsyncResidentHost::dispatch_pending` 与 `ShellProjection`。测试在宿主暂停 tick 时读取并输出 `worker_stall_before_ticks` 实际值，并记录宿主暂停 tick 的饱和窗口内观察端口累计轮询计数 `backpressure_cap`；该端到端窗口验证 worker 容量 4 与稳定窗口，`CaptureStorageActor` 的 32 MiB 输入预算与宿主单槽由独立确定性测试覆盖。`backpressure_cap` 不是实时队列占用。测试还校验 10 次提交按序无丢失、每批 16 MiB 正文完整、搜索结果与 Quick Picker 正确，并记录成功完成校验的 `verified_search_queries`。恢复持续 tick 后，测试内宿主线程按 16 ms 间隔发送模拟心跳并记录被宿主 tick 消费的延迟；`heartbeat_unaccounted` 记录监测停止时已发送但未被消费的心跳数，不计入延迟分位数，也不把 join 等待算作宿主延迟。这里的 UI tick 与 heartbeat 都不是真实 GPUI 主线程或 GPU 帧心跳。测试输出 `background_records`、`peak_rss_initial_bytes`、`peak_rss_at_background_ready_bytes`、`peak_rss_at_worker_backpressure_bytes`、`peak_rss_at_queue_saturation_bytes` 与 `peak_rss_after_commits_bytes`，其中 `getrusage` 值为进程生命周期累计峰值 RSS，不是瞬时 RSS。`scripts/benchmark/run.sh` 先预编译 release 目标，再按 `LUMACLIP_BENCHMARK_SAMPLES` 逐样本执行该测试，输出每个样本的耗时、峰值 RSS、背压窗口、UI tick 与 heartbeat 原始值，消费并汇总 `background_records`、`peak_rss_initial_bytes`、`peak_rss_at_background_ready_bytes`、`worker_stall_before_ticks` 与 `heartbeat_unaccounted`，并汇总其余指标的 median、P95 与 max。脚本与基准均严格校验 `background_records==10000`；任一测试失败、debug skipped、缺失 `benchmark.backpressure.status=completed`、`benchmark.backpressure.cleanup!=ok` 或 `background_records` 不等于 10000 都会使脚本失败。

历史兼容镜像写入已改为 64 KiB 有界缓冲的流式编码与同目录临时文件原子替换，避免在一次提交中构造整份历史或表示字符串后再落盘，流式编码同时增加冻结字面量。`MirrorFileWriter` 成功时显式 `flush`；取消、失败或提前析构通过 `into_parts` 丢弃缓冲，不会由 `BufWriter` 的 `Drop` 自动刷盘。同一路径使用单调递增的发布代次，旧代次在 rename 前跳过并清理临时文件；已有目标在取消、写失败或 rename 失败时保持原字节。小预算确定性测试覆盖空队列单条超预算旁路、不生成 snapshot、后续超预算返回 `Full` 并合并完整快照且不丢更新；正常刷盘析构测试改用 `MirrorTestGate` 确定性门控。三类镜像仍分别原子替换，不保证跨文件崩溃原子性，也未实现 `fsync` 或掉电持久性。上述均为已修实现，不改变 00 工单勾选。相关测试包括 `small_budget_mirror_queue_allows_single_oversized_and_coalesces_follow_up`、`mirror_streaming_cancellation_and_failure_clean_temporary_files`、`mirror_file_writer_drop_discards_buffered_bytes` 与发布代次防覆盖用例。

此前 5 样本（历史快照）通过 `scripts/benchmark/run.sh` 完整运行 release，持续 10×16 MiB 结果如下：

| 指标 | P50 | P95 | 最大值 |
| --- | ---: | ---: | ---: |
| `backpressure.elapsed_ms` | 22054.141 ms | 22390.931 ms | 22390.931 ms |
| `backpressure.peak_rss_mib` | 498.266 MiB | 498.359 MiB | 498.359 MiB |
| `backpressure.peak_rss_at_worker_backpressure_bytes` | 112590848 | 112623616 | 112623616 |
| `backpressure.peak_rss_at_queue_saturation_bytes` | 269549568 | 269615104 | 269615104 |
| `backpressure.peak_rss_after_commits_bytes` | 522469376 | 522567680 | 522567680 |
| `backpressure.observer_max_poll_gap_ms` | 1581.906 ms | 1610.189 ms | 1610.189 ms |
| `backpressure.ui_tick_max_ms` | 4.410 ms | 7.058 ms | 7.058 ms |
| `backpressure.heartbeat_max_ms` | 1.733 ms | 3.442 ms | 3.442 ms |

5 个样本的 `backpressure_cap` 均为 8，`worker_stall_before_ticks` 均为 5，`heartbeat_unaccounted` 均为 0；`ui_tick_p50_ms` 的 P50/P95/max 为 0.001/0.001/0.001 ms，`ui_tick_p95_ms` 为 0.001/0.002/0.002 ms，`heartbeat_p50_ms` 为 1.287/1.463/1.463 ms，`heartbeat_p95_ms` 为 1.508/1.509/1.509 ms。5 样本共采集 48106 个宿主 tick、3510 个已计入心跳。`elapsed_ms` 原始值为 22390.931、22225.744、21900.879、22054.141、21760.249 ms，`peak_rss_mib` 原始值为 498.266、498.250、498.297、498.359、498.266 MiB；状态为 `completed`，清理为 `ok`。

此前独立复跑记录（历史快照）：

- 优化前，完整镜像写入导致峰值 RSS 达到 1487–1612 MiB，单次样本耗时约 26 秒。
- 流式修复后的独立干净复跑，峰值 RSS 为 497.828 MiB，`elapsed_ms` 为 22269.300 ms，`ui_tick_max_ms` 为 4.240 ms，`heartbeat_p95_ms` 为 1.261 ms，`heartbeat_max_ms` 为 3.631 ms。
- 另一次独立样本存在并发噪声，峰值 RSS 为 496.734 MiB，`heartbeat_max_ms` 为 99.134 ms。该离群样本保留在记录中，不作为干净基线删除，也不以单次最优样本替代 `scripts/benchmark/run.sh` 的多样本 median、P95 与 max 汇总。

该基准只覆盖 fake 平台端口和异步宿主，UI tick 与 heartbeat 是测试内模拟心跳，不是真实 GPUI/GPU 帧心跳。它已覆盖 10,000 条背景叠加持续 10×16 MiB 写入，但仍不等于真实平台端口、真实 `lumaclip-native` 的 GPU 首帧、真实 GPU/完整 GUI 桌面链路、10,000 条规模的真实 native 窗口采样或 150 ms 完整桌面链路。真实 helper 慢/挂死 provider、超时回收与退避重启已由交互式 macOS ignored 用例独立验证，真实图片从系统剪切板到宿主投影与缩略图缓存的链路已由 `macos_image_pipeline` 补充，两者仍不等同于 GPUI 实际绘制帧或完整桌面链路。工单 07 的“大对象的读取和缩略图生成不会阻塞 UI”已在本机 macOS 生产路径证据下勾选，其余平台验收继续留给对应 runner。

## 真实 macOS 图片端到端验收

`crates/gpui-shell/tests/macos_image_pipeline.rs` 的 `macos_tests::real_image_clipboard_reaches_host_projection_and_thumbnail_cache` 是交互式 macOS 桌面 ignored 用例，不并入 `scripts/benchmark/run.sh`。测试由独立 Swift 进程向真实 `NSPasteboard` 写入 2048×2048 RGBA PNG，再驱动真实 `lumaclip-macos-pasteboard-helper`、`MacTextCapture`、`ClipboardIoWorker`、`CaptureStorageActor`、临时 SQLite `PersistentHistory`、`AsyncThumbnailStore`、`AsyncResidentHost` 与 `ShellProjection`。计时从 Swift 写入完成开始，到缩略图缓存命中且 Library 详情可读取为止，随后继续校验 Library 原始 PNG 字节、尺寸、抽样像素与缩略图解码结果。宿主 tick 只统计测试线程调用 `dispatch_pending` 的耗时，不包含等待后台结果时的休眠。

在 helper 冷启动完成后连续 6 次通过，结果如下。

| 指标 | 实测范围 |
| --- | ---: |
| 源 PNG 字节数 | 89,316 bytes |
| 源图尺寸 | 2048×2048 RGBA，解码后 16 MiB |
| 缩略图 | 256×256 PNG，5,325 bytes |
| 完整后台流程 | 598.816–639.103 ms |
| 宿主单次 `dispatch_pending` 最大停顿 | 0.022–0.745 ms |
| 成功运行 | 6 / 6 |

前两次冷启动曾在默认 250 ms helper 握手超时后失败，测试随后与既有真实 helper 用例一致，允许一次可恢复的初始启动，基线建立后不允许额外重启。这个口径与生产监督层一致，不把首次进程启动抖动计作图片处理阻塞。该用例证明真实平台端口、helper 帧协议、worker、actor、SQLite、后台缩略图队列与宿主投影之间没有同步占用宿主线程。它不测量 GPUI 实际绘制像素、GPU 合成或 150 ms 完整桌面链路，也不替代 Windows 与 Linux runner 的真实平台验收。
