//! 生产异步常驻宿主的端到端性能基准
//!
//! 该文件驱动模拟平台观察端口、真实 `ClipboardIoWorker`、`AsyncResidentHost::dispatch_pending`、
//! 真实 `CaptureStorageActor` 与 `CaptureStorageCore`，以及临时 SQLite 上的真实
//! `PersistentHistory`，量化 10,000 条背景记录下 16 MiB 对象提交、历史修订号推进与搜索页刷新的
//! 端到端耗时和宿主线程 tick 停顿
//!
//! @author LumaClip Contributors
//! @since 2026-12-25

use clipboard_domain::fixtures::generate_records;
use clipboard_domain::{ClipKind, ClipRecord, SensitiveState, UiEvent};
use lumaclip_application::capture_actor::{CaptureStorageActor, CaptureStorageCore};
use lumaclip_application::clipboard_worker::{ClipboardIoWorker, ClipboardPauseGate};
use lumaclip_application::fakes::{FakeClipboard, FakeForeground};
use lumaclip_application::history::{HistoryClock, PersistentHistory};
use lumaclip_application::update::UpdateState;
use lumaclip_application::{
    ClipboardObservation, ClipboardObservationPort, PlatformCapabilities, PortError,
    ThumbnailCache, ThumbnailPort, ThumbnailRecoveryCapacity, MAX_CLIPBOARD_OBJECT_BYTES,
};
use lumaclip_gpui_shell::{
    AsyncResidentHost, LibraryState, ShellInput, ShellProjection, ShellView, UiState,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 背景历史记录数量
const BACKGROUND_RECORD_COUNT: usize = 10_000;

/// 捕获对象的目标字节数，正好等于单项大小上限
const OBJECT_BYTES: usize = 16 * 1024 * 1024;

/// 默认样本数
const DEFAULT_SAMPLE_COUNT: usize = 5;

/// 允许的最大样本数
const MAX_SAMPLE_COUNT: usize = 100;

/// 基准使用的固定 Unix 毫秒时间戳
const FIXED_NOW_MS: i64 = 10_000_000;

/// 预览允许保留的最大字符数
const PREVIEW_CHAR_LIMIT: usize = 240;

/// 初始宿主与搜索准备的最长等待时间
const INITIAL_SETUP_TIMEOUT: Duration = Duration::from_secs(60);

/// 等待后台镜像修复完成的最长时间
const MIRROR_REPAIR_TIMEOUT: Duration = Duration::from_secs(60);

/// 单个样本等待端到端提交与搜索刷新的最长时间
const SAMPLE_TIMEOUT: Duration = Duration::from_secs(120);

/// 宿主空轮询后的等待间隔
const HOST_IDLE_WAIT: Duration = Duration::from_millis(1);

/// 单个样本端到端耗时的宽松回归上限
const MAX_E2E_MS: f64 = 60_000.0;

/// 单次宿主 tick 的宽松回归上限
const MAX_UI_TICK_MS: f64 = 10_000.0;

/// 子进程工作模式环境变量名称
const WORKER_MODE_ENV: &str = "LUMACLIP_ASYNC_HOST_WORKER_MODE";

/// 子进程历史基路径环境变量名称
const WORKER_HISTORY_ENV: &str = "LUMACLIP_ASYNC_HOST_WORKER_HISTORY";

/// 子进程样本序号环境变量名称
const WORKER_SAMPLE_ENV: &str = "LUMACLIP_ASYNC_HOST_WORKER_SAMPLE";

/// 子进程 tick 样本输出路径环境变量名称
const WORKER_TICKS_ENV: &str = "LUMACLIP_ASYNC_HOST_WORKER_TICKS";

/// 场景名称
const INSERT_SCENARIO: &str = "async_host_16mib_insert";

/// 同进程内区分基准临时目录的序号
static WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 提供固定时间的历史时钟
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct FixedClock(i64);

impl HistoryClock for FixedClock {
    /// 返回固定的历史时间戳
    ///
    /// @return 固定的 Unix 毫秒时间戳
    fn now_ms(&self) -> i64 {
        self.0
    }
}

/// 在样本开始时交出观察结果的确定性平台观察端口
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct ReleaseObserver {
    /// 尚未交出的平台观察结果
    observation: Option<ClipboardObservation>,
    /// 等待宿主发出样本开始信号的接收端
    release: mpsc::Receiver<()>,
    /// 首次轮询时通知宿主工作线程已经就绪的发送端
    ready: Option<mpsc::Sender<()>>,
    /// 观察结果交给 worker 前记录的单调时间戳
    started_at: Arc<OnceLock<Instant>>,
}

impl ClipboardObservationPort for ReleaseObserver {
    /// 首次调用时等待样本开始，随后交出 16 MiB 观察结果
    ///
    /// @return 样本开始后返回观察结果，通道关闭时返回空
    /// @throws PortError 平台观察失败时返回，本实现不会返回
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(());
        }
        let Some(observation) = self.observation.take() else {
            return Ok(None);
        };
        match self.release.recv() {
            Ok(()) => {
                let _ = self.started_at.set(Instant::now());
                Ok(Some(observation))
            }
            Err(_) => Ok(None),
        }
    }
}

/// 关闭缩略图恢复扫描的基准缩略图端口
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct DisabledThumbnail;

impl ThumbnailPort for DisabledThumbnail {
    /// 拒绝同步生成缩略图
    ///
    /// @param _observation 待生成缩略图的观察结果
    /// @return 不返回成功值
    /// @throws PortError 始终返回缩略图生成不可用
    fn generate(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
        Err(PortError::new(
            "thumbnail_generation_unavailable",
            "异步宿主基准未接入缩略图生成后端",
        ))
    }

    /// 跳过纯文本对象的异步缩略图调度
    ///
    /// @param _observation 待调度缩略图生成的观察结果
    /// @return 始终返回调度成功
    fn schedule(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
        Ok(())
    }

    /// 返回关闭的恢复队列容量，避免启动阶段扫描与基准无关的历史条目
    ///
    /// @return 关闭的恢复队列容量
    fn recovery_capacity(&self) -> ThumbnailRecoveryCapacity {
        ThumbnailRecoveryCapacity::Closed
    }
}

/// 管理基准独占临时目录并在析构时可靠清理
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct BenchmarkWorkspace {
    /// 本次基准独占的临时根目录
    root: PathBuf,
}

impl BenchmarkWorkspace {
    /// 创建本次基准独占的临时根目录
    ///
    /// @return 基准临时工作区
    /// @throws 目录无法创建时 panic
    fn new() -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let sequence = WORKSPACE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "lumaclip-async-host-benchmark-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("创建基准临时目录失败");
        Self { root }
    }

    /// 返回基准临时根目录
    ///
    /// @return 临时根目录路径
    fn root(&self) -> &Path {
        &self.root
    }
}

impl Drop for BenchmarkWorkspace {
    /// 清理基准独占的临时目录
    fn drop(&mut self) {
        let _ = remove_directory_with_retries(&self.root);
    }
}

/// 计算最近秩分位数
///
/// @param sorted_samples 已按升序排列的样本
/// @param percentile 百分位，范围为 0 到 100
/// @return 对应分位数的样本值
/// @throws 样本为空时 panic
fn nearest_rank_ms(sorted_samples: &[f64], percentile: f64) -> f64 {
    assert!(!sorted_samples.is_empty(), "分位数样本不能为空");
    let rank = (percentile / 100.0 * sorted_samples.len() as f64).ceil() as usize;
    let index = rank
        .saturating_sub(1)
        .min(sorted_samples.len().saturating_sub(1));
    sorted_samples[index]
}

/// 解析本次运行的样本数
///
/// @return 合法范围内的样本数
/// @throws 环境变量不是正整数或超出范围时 panic
fn sample_count_from_env() -> usize {
    match std::env::var("LUMACLIP_BENCHMARK_SAMPLES") {
        Ok(value) => {
            let parsed = value
                .parse::<usize>()
                .expect("LUMACLIP_BENCHMARK_SAMPLES 必须是正整数");
            assert!(
                (1..=MAX_SAMPLE_COUNT).contains(&parsed),
                "LUMACLIP_BENCHMARK_SAMPLES 必须在 1 到 {MAX_SAMPLE_COUNT} 之间"
            );
            parsed
        }
        Err(_) => DEFAULT_SAMPLE_COUNT,
    }
}

/// 读取当前基准使用的 Rust 编译器版本
///
/// @return Rust 版本文本，无法获取时为 `unknown`
fn current_rustc_version() -> String {
    if let Ok(version) = std::env::var("LUMACLIP_BENCHMARK_RUSTC") {
        if !version.trim().is_empty() {
            return version;
        }
    }
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    Command::new(rustc)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|version| !version.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// 将字符串编码为不含分隔符的小写十六进制文本
///
/// @param value 待编码文本
/// @return 十六进制编码
fn hex_encode(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(value.len().saturating_mul(2));
    for &byte in value.as_bytes() {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

/// 在文件路径后追加伴随后缀
///
/// @param path 基础路径
/// @param suffix 追加后缀
/// @return 追加后的路径
fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

/// 返回历史基路径对应的 SQLite 权威数据库路径
///
/// @param history_base 历史基路径
/// @return SQLite 数据库路径
fn sqlite_path_for(history_base: &Path) -> PathBuf {
    path_with_suffix(history_base, ".sqlite")
}

/// 返回历史基路径对应的内容表示伴随文件路径
///
/// @param history_base 历史基路径
/// @return 内容表示伴随文件路径
fn representations_path_for(history_base: &Path) -> PathBuf {
    path_with_suffix(history_base, ".representations")
}

/// 返回历史基路径对应的来源忽略规则伴随文件路径
///
/// @param history_base 历史基路径
/// @return 来源忽略规则伴随文件路径
fn ignored_sources_path_for(history_base: &Path) -> PathBuf {
    path_with_suffix(history_base, ".ignored-sources")
}

/// 构造 10,000 条确定性普通纯文本背景历史
///
/// @param count 背景记录数量
/// @return 全部为普通、非固定纯文本的背景记录
fn background_records(count: usize) -> Vec<ClipRecord> {
    generate_records(count)
        .into_iter()
        .enumerate()
        .map(|(index, fixture)| ClipRecord {
            id: index as i64 + 1,
            kind: ClipKind::Text,
            preview: fixture.preview.clone(),
            plain_text: Some(fixture.preview),
            source_app: fixture.source_app,
            created_at_ms: index as i64 * 1_000,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        })
        .collect()
}

/// 将背景记录写成 PersistentHistory 可恢复的行式历史与表示伴随文件
///
/// @param history_base 历史基路径
/// @param records 背景记录
/// @throws 文件写入失败时 panic
fn write_background_template(history_base: &Path, records: &[ClipRecord]) {
    let mut record_lines = String::new();
    let mut representation_lines = String::new();
    for record in records {
        let source_process = record
            .source_app
            .as_ref()
            .map(|source| hex_encode(&source.process_name))
            .unwrap_or_default();
        let source_display = record
            .source_app
            .as_ref()
            .and_then(|source| source.display_name.as_deref())
            .map(hex_encode)
            .unwrap_or_default();
        let plain_text = record
            .plain_text
            .as_deref()
            .map(hex_encode)
            .unwrap_or_default();
        let last_used = record
            .last_used_at_ms
            .map(|value| value.to_string())
            .unwrap_or_default();
        record_lines.push_str(&format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}\n",
            record.id,
            match record.kind {
                ClipKind::Text => "text",
                ClipKind::Html => "html",
                ClipKind::Image => "image",
                ClipKind::FileUri => "file",
            },
            hex_encode(&record.preview),
            plain_text,
            source_process,
            source_display,
            record.created_at_ms,
            last_used,
            if record.pinned { 1 } else { 0 },
            match record.sensitive {
                SensitiveState::Normal => "normal",
                SensitiveState::Excluded => "excluded",
                SensitiveState::PendingReview => "pending",
            },
        ));
        if let Some(text) = &record.plain_text {
            representation_lines.push_str(&format!("{}|p,{}\n", record.id, hex_encode(text)));
        }
    }
    fs::write(history_base, record_lines).expect("写入背景历史模板失败");
    fs::write(representations_path_for(history_base), representation_lines)
        .expect("写入背景表示模板失败");
}

/// 初始化可复制的 10,000 条背景 SQLite 模板
///
/// @param workspace 基准临时工作区
/// @return 已初始化的历史基路径
/// @throws 模板初始化失败时 panic
fn prepare_template_sqlite(workspace: &BenchmarkWorkspace) -> PathBuf {
    let template_base = workspace.root().join("background-template");
    let records = background_records(BACKGROUND_RECORD_COUNT);
    write_background_template(&template_base, &records);
    let history =
        PersistentHistory::open_with_clock(template_base.clone(), FixedClock(FIXED_NOW_MS))
            .expect("初始化背景 SQLite 模板失败");
    assert_eq!(
        history.records().len(),
        BACKGROUND_RECORD_COUNT,
        "背景模板必须保留全部 10,000 条记录"
    );
    assert!(
        sqlite_path_for(&template_base).is_file(),
        "背景 SQLite 模板必须已生成"
    );
    drop(history);
    template_base
}

/// 复制 SQLite 权威数据库及其可能存在的 WAL 伴随文件
///
/// @param source_base 源历史基路径
/// @param target_base 目标历史基路径
/// @throws 目录创建或文件复制失败时 panic
fn copy_sqlite_database(source_base: &Path, target_base: &Path) {
    if let Some(parent) = target_base.parent() {
        fs::create_dir_all(parent).expect("创建样本历史目录失败");
    }
    let source_sqlite = sqlite_path_for(source_base);
    let target_sqlite = sqlite_path_for(target_base);
    fs::copy(&source_sqlite, &target_sqlite).expect("复制 SQLite 数据库失败");
    for suffix in ["-wal", "-shm"] {
        let source_sidecar = path_with_suffix(&source_sqlite, suffix);
        if source_sidecar.exists() {
            fs::copy(&source_sidecar, path_with_suffix(&target_sqlite, suffix))
                .expect("复制 SQLite 伴随文件失败");
        }
    }
}

/// 等待打开历史后启动的后台镜像修复写出全部伴随文件
///
/// @param history_base 历史基路径
/// @throws 等待超时时 panic
fn wait_for_mirror_repair(history_base: &Path) {
    let marker = ignored_sources_path_for(history_base);
    let deadline = Instant::now() + MIRROR_REPAIR_TIMEOUT;
    while !marker.exists() {
        if Instant::now() >= deadline {
            panic!("等待后台镜像修复完成超时：{}", history_base.display());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 构造确定性的纯文本捕获负载
///
/// @param prefix 用于区分样本的 ASCII 前缀
/// @param target_bytes 目标字节长度
/// @return 恰好达到目标字节数的普通文本
/// @throws 前缀超过目标长度时 panic
fn build_payload(prefix: &str, target_bytes: usize) -> String {
    const FILLER: &str =
        "lumaclip deterministic async host benchmark payload 0123456789 abcdefghijklmnopqrstuvwxyz ";
    assert!(prefix.len() <= target_bytes, "负载前缀不能超过目标长度");
    let mut payload = String::with_capacity(target_bytes);
    payload.push_str(prefix);
    while payload.len() < target_bytes {
        let remaining = target_bytes - payload.len();
        if remaining >= FILLER.len() {
            payload.push_str(FILLER);
        } else {
            payload.push_str(&FILLER[..remaining]);
        }
    }
    payload
}

/// 生成当前样本唯一的搜索词
///
/// @param sample 样本序号
/// @return 仅包含小写 ASCII 字母和数字的搜索词
fn sample_query(sample: usize) -> String {
    format!("zqxjasyncinsert{sample:02}marker")
}

/// 删除目录并在短暂文件占用时重试
///
/// @param path 待删除目录
/// @return 目录已不存在时返回 `true`
fn remove_directory_with_retries(path: &Path) -> bool {
    for _ in 0..20 {
        match fs::remove_dir_all(path) {
            Ok(()) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    !path.exists()
}

/// 汇总一组样本的 P50、P95、最大值和最小值
///
/// @param samples 样本，单位为毫秒
/// @return 依次为 P50、P95、最大值和最小值
/// @throws 样本为空时 panic
fn summarize_samples(samples: &mut [f64]) -> (f64, f64, f64, f64) {
    assert!(!samples.is_empty(), "样本不能为空");
    let max = samples.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
    samples.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let p50 = nearest_rank_ms(samples, 50.0);
    let p95 = nearest_rank_ms(samples, 95.0);
    (p50, p95, max, min)
}

/// 截断诊断日志，避免失败输出携带超长内容
///
/// @param value 原始日志文本
/// @return 最多保留 4000 字节的日志文本
fn truncate_log(value: &str) -> String {
    const LIMIT: usize = 4000;
    if value.len() <= LIMIT {
        return value.to_owned();
    }
    let mut end = LIMIT;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

/// 生成不包含大对象正文的事件摘要
///
/// @param events 宿主产生的事件列表
/// @return 只包含事件类型和条目标识的摘要
fn event_summary(events: &[UiEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            UiEvent::ClipboardAdded(record) => format!("ClipboardAdded(id={})", record.id),
            UiEvent::ClipboardUpdated(record) => format!("ClipboardUpdated(id={})", record.id),
            UiEvent::ClipboardDeleted { id } => format!("ClipboardDeleted(id={id})"),
            UiEvent::ClipboardRestored(record) => format!("ClipboardRestored(id={})", record.id),
            UiEvent::SearchPage(page) => {
                format!(
                    "SearchPage(items={}, total={})",
                    page.items.len(),
                    page.total
                )
            }
            UiEvent::Error { code, .. } => format!("Error({code})"),
            UiEvent::DeleteUndoAvailable { count } => format!("DeleteUndoAvailable(count={count})"),
            UiEvent::DeleteUndoUnavailable => "DeleteUndoUnavailable".to_owned(),
            UiEvent::DeleteUndoCompleted { count } => format!("DeleteUndoCompleted(count={count})"),
            UiEvent::ClipboardWriteCompleted { id } => {
                format!("ClipboardWriteCompleted(id={id})")
            }
            UiEvent::ClearAllConfirmationRequired => "ClearAllConfirmationRequired".to_owned(),
            UiEvent::ClearAllConfirmationCancelled => "ClearAllConfirmationCancelled".to_owned(),
            UiEvent::PasteCompleted { id } => format!("PasteCompleted(id={id})"),
            UiEvent::PasteFailed { id, .. } => format!("PasteFailed(id={id})"),
            UiEvent::CaptureStateChanged { paused } => {
                format!("CaptureStateChanged(paused={paused})")
            }
            UiEvent::SourceAppIgnoreChanged { process_name, .. } => {
                format!("SourceAppIgnoreChanged(process={process_name})")
            }
            UiEvent::IgnoredSourceAppsChanged { apps } => {
                format!("IgnoredSourceAppsChanged(count={})", apps.len())
            }
        })
        .collect()
}

/// 断言事件列表中不存在错误事件
///
/// @param events 宿主产生的事件列表
/// @throws 存在错误事件时 panic
fn assert_no_ui_error(events: &[UiEvent]) {
    if let Some(UiEvent::Error { code }) = events
        .iter()
        .find(|event| matches!(event, UiEvent::Error { .. }))
    {
        panic!("异步宿主产生错误 {code}");
    }
}

/// 断言新增场景的宿主事件包含目标条目的新增事件
///
/// @param events 宿主产生的事件列表
/// @param expected_id 预期的新增条目标识
/// @throws 缺少新增事件或条目标识不符时 panic
fn assert_added_event(events: &[UiEvent], expected_id: i64) {
    assert_no_ui_error(events);
    let added = events.iter().any(|event| {
        matches!(
            event,
            UiEvent::ClipboardAdded(record)
                if record.id == expected_id
                    && record.plain_text.as_deref().map(str::len) == Some(OBJECT_BYTES)
        )
    });
    assert!(
        added,
        "预期新增条目 {expected_id}，实际事件为 {:?}",
        event_summary(events)
    );
}

/// 启动真实剪贴板 worker、捕获存储 actor 与异步宿主
///
/// @param history_base 样本历史基路径
/// @param observation 样本开始后交给 worker 的观察结果
/// @return 异步宿主、样本开始信号发送端与观察交出时间戳
/// @throws worker、actor 启动失败或历史打开失败时 panic
fn start_benchmark_host(
    history_base: &Path,
    observation: ClipboardObservation,
) -> (AsyncResidentHost, mpsc::Sender<()>, Arc<OnceLock<Instant>>) {
    let pause_gate = ClipboardPauseGate::new();
    let (ready_sender, ready_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let started_at = Arc::new(OnceLock::new());
    let observer = ReleaseObserver {
        observation: Some(observation),
        release: release_receiver,
        ready: Some(ready_sender),
        started_at: Arc::clone(&started_at),
    };
    let clipboard_worker =
        ClipboardIoWorker::spawn(observer, FakeClipboard::default(), pause_gate.clone())
            .expect("异步宿主基准剪贴板 worker 应可启动");
    ready_receiver
        .recv_timeout(INITIAL_SETUP_TIMEOUT)
        .expect("剪贴板 worker 应在启动后进入首次观察轮询");

    let history_base = history_base.to_path_buf();
    let actor_pause_gate = pause_gate.clone();
    let actor = CaptureStorageActor::spawn_with(move || {
        let history = PersistentHistory::open_with_clock(history_base, FixedClock(FIXED_NOW_MS))?;
        Ok(CaptureStorageCore::new(history)
            .with_pause_gate(actor_pause_gate)
            .with_thumbnail(DisabledThumbnail))
    })
    .expect("异步宿主基准捕获存储 actor 应可启动");

    let view = ShellView {
        running: true,
        quick_picker_visible: false,
        quick_picker_empty: true,
        settings_visible: false,
        library_visible: false,
        capture_paused: false,
        auto_paste_enabled: true,
        auto_check_updates: false,
        current_version: env!("CARGO_PKG_VERSION").to_owned(),
        update_state: UpdateState::Idle,
        update_in_place_supported: false,
        capabilities: PlatformCapabilities::available(),
        ui: UiState::default(),
        library: LibraryState::default(),
    };
    let host = AsyncResidentHost::new(
        actor,
        clipboard_worker,
        None,
        Box::new(FakeForeground::default()),
        ThumbnailCache::new(),
        ShellProjection::new(view),
    );
    (host, release_sender, started_at)
}

/// 持续非阻塞驱动宿主直到条件成立或超时
///
/// @param host 异步常驻宿主
/// @param timeout 最长等待时间
/// @param description 等待目标的中文说明
/// @param condition 宿主状态满足条件时返回 `true`
/// @throws 等待超时时 panic
fn wait_for_host_condition<F>(
    host: &mut AsyncResidentHost,
    timeout: Duration,
    description: &str,
    mut condition: F,
) where
    F: FnMut(&AsyncResidentHost) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        host.dispatch_pending();
        if condition(host) {
            return;
        }
        assert!(Instant::now() < deadline, "等待{description}超时");
        std::thread::sleep(HOST_IDLE_WAIT);
    }
}

/// 在子进程中运行一个 16 MiB 摘要未命中新增样本
///
/// @param history_base 样本历史基路径
/// @param sample 样本序号
/// @param ticks_path 宿主 tick 耗时输出路径
/// @throws 宿主准备、捕获提交、搜索刷新、正确性或宽松性能断言失败时 panic
fn run_insert_worker(history_base: &Path, sample: usize, ticks_path: &Path) {
    assert_eq!(
        OBJECT_BYTES, MAX_CLIPBOARD_OBJECT_BYTES,
        "基准对象必须正好落在单项大小上限内"
    );
    let query = sample_query(sample);
    let payload = build_payload(&format!("{query} "), OBJECT_BYTES);
    let expected_preview = payload.chars().take(PREVIEW_CHAR_LIMIT).collect::<String>();
    let observation = ClipboardObservation::new(payload, None, FIXED_NOW_MS);
    let (mut host, release_sender, started_at) = start_benchmark_host(history_base, observation);

    host.request_open_quick_picker()
        .expect("打开 Quick Picker 应成功");
    assert!(host.view().quick_picker_visible, "Quick Picker 必须可见");
    wait_for_host_condition(
        &mut host,
        INITIAL_SETUP_TIMEOUT,
        "初始搜索与 actor 就绪",
        |host| {
            host.applied_search().is_some_and(|applied| {
                applied.query.text.is_empty()
                    && applied.revision == host.history_revision()
                    && applied.page.total as usize == BACKGROUND_RECORD_COUNT
            }) && !host.has_pending_thumbnail_recovery()
        },
    );

    wait_for_mirror_repair(history_base);
    host.dispatch_input(ShellInput::TextInput(query.clone()))
        .expect("设置样本搜索词应成功");
    wait_for_host_condition(
        &mut host,
        INITIAL_SETUP_TIMEOUT,
        "样本搜索词初始化",
        |host| {
            host.applied_search().is_some_and(|applied| {
                applied.query.text == query
                    && applied.revision == host.history_revision()
                    && applied.page.items.is_empty()
            })
        },
    );
    let setup_events = host.take_ui_events();
    assert_no_ui_error(&setup_events);

    let initial_revision = host.history_revision();
    let initial_projection_revision = host.projection_revision();
    release_sender.send(()).expect("发送样本开始信号失败");
    drop(release_sender);

    let expected_id = BACKGROUND_RECORD_COUNT as i64 + 1;
    let mut ticks_ms = Vec::new();
    let deadline = Instant::now() + SAMPLE_TIMEOUT;
    let mut completed_at = None;
    while Instant::now() < deadline {
        let tick_started = Instant::now();
        let processed = host.dispatch_pending();
        let tick_ms = tick_started.elapsed().as_secs_f64() * 1_000.0;
        ticks_ms.push(tick_ms);
        if host.history_revision() > initial_revision
            && host.projection_revision() > initial_projection_revision
            && host.applied_search().is_some_and(|applied| {
                applied.revision == host.history_revision()
                    && applied.query.text == query
                    && applied.page.items.iter().any(|record| {
                        record.id == expected_id
                            && record.plain_text.as_deref().map(str::len) == Some(OBJECT_BYTES)
                    })
            })
        {
            completed_at = Some(Instant::now());
            break;
        }
        if processed == 0 {
            std::thread::sleep(HOST_IDLE_WAIT);
        }
    }
    let completed_at = completed_at.expect("等待异步宿主端到端提交与搜索刷新超时");
    let observation_started_at = started_at
        .get()
        .copied()
        .expect("观察端口必须在样本开始前记录时间戳");
    let e2e_ms = completed_at
        .saturating_duration_since(observation_started_at)
        .as_secs_f64()
        * 1_000.0;

    let events = host.take_ui_events();
    assert_added_event(&events, expected_id);
    let applied = host.applied_search().expect("提交后必须存在已应用搜索页");
    assert_eq!(
        applied.revision,
        host.history_revision(),
        "已应用搜索页修订号必须与历史修订号一致"
    );
    assert_eq!(
        host.current_query_id(),
        Some(applied.query_id),
        "当前查询标识必须与已应用搜索页一致"
    );
    assert_eq!(applied.query.text, query, "已应用搜索页必须使用样本搜索词");
    let record = applied
        .page
        .items
        .iter()
        .find(|record| record.id == expected_id)
        .unwrap_or_else(|| {
            panic!(
                "已应用搜索页缺少条目 {expected_id}，实际条目为 {:?}",
                applied
                    .page
                    .items
                    .iter()
                    .map(|record| record.id)
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(
        record.preview, expected_preview,
        "新增条目预览必须来自 16 MiB 负载前缀"
    );
    assert_eq!(
        record.plain_text.as_deref().map(str::len),
        Some(OBJECT_BYTES),
        "新增条目正文必须保留完整的 16 MiB 对象"
    );
    let picker_record = host
        .view()
        .ui
        .picker
        .results
        .iter()
        .find(|record| record.id == expected_id)
        .expect("Quick Picker 列表投影必须包含新增条目");
    assert_eq!(
        picker_record.plain_text.as_deref().map(str::len),
        Some(OBJECT_BYTES),
        "Quick Picker 列表投影必须保留完整的 16 MiB 对象"
    );
    assert_eq!(
        host.view().ui.picker.search_text,
        query,
        "Quick Picker 必须保持样本搜索词"
    );

    let (tick_p50, tick_p95, tick_max, _) = summarize_samples(&mut ticks_ms);
    assert!(
        e2e_ms < MAX_E2E_MS,
        "异步宿主 16 MiB 端到端耗时 {e2e_ms:.3} ms 超过宽松上限 {MAX_E2E_MS:.3} ms"
    );
    assert!(
        tick_max < MAX_UI_TICK_MS,
        "异步宿主单次 tick 耗时 {tick_max:.3} ms 超过宽松上限 {MAX_UI_TICK_MS:.3} ms"
    );
    let tick_output = ticks_ms
        .iter()
        .map(|tick| format!("{tick:.6}\n"))
        .collect::<String>();
    fs::write(ticks_path, tick_output).expect("写入宿主 tick 样本失败");
    println!("benchmark.async_host.worker_status=completed");
    println!("benchmark.async_host.worker_ms={e2e_ms:.3}");
    println!(
        "benchmark.async_host.worker_ui_tick_count={}",
        ticks_ms.len()
    );
    println!("benchmark.async_host.worker_ui_tick_p50_ms={tick_p50:.3}");
    println!("benchmark.async_host.worker_ui_tick_p95_ms={tick_p95:.3}");
    println!("benchmark.async_host.worker_ui_tick_max_ms={tick_max:.3}");
    std::io::stdout().flush().expect("刷新子进程输出失败");
    std::process::exit(0);
}

/// 启动独立子进程执行单个异步宿主样本并读取样本耗时与 tick 分布
///
/// @param history_base 样本历史基路径
/// @param sample 样本序号
/// @param ticks_path 宿主 tick 样本文件路径
/// @return 子进程端到端耗时与全部宿主 tick 耗时，单位为毫秒
/// @throws 子进程失败、未输出指标或 tick 样本为空时 panic
fn run_worker_process(history_base: &Path, sample: usize, ticks_path: &Path) -> (f64, Vec<f64>) {
    let executable = std::env::current_exe().expect("读取当前测试可执行文件失败");
    let output = Command::new(executable)
        .args(["--exact", "async_host_benchmark_worker", "--nocapture"])
        .env(WORKER_MODE_ENV, "insert")
        .env(WORKER_HISTORY_ENV, history_base)
        .env(WORKER_SAMPLE_ENV, sample.to_string())
        .env(WORKER_TICKS_ENV, ticks_path)
        .output()
        .expect("启动异步宿主基准子进程失败");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("benchmark.async_host.worker_status=completed")
    {
        panic!(
            "异步宿主基准子进程失败（样本 {sample}）：status={:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            truncate_log(&stdout),
            truncate_log(&stderr)
        );
    }
    let e2e_ms = stdout
        .lines()
        .find_map(|line| line.strip_prefix("benchmark.async_host.worker_ms="))
        .and_then(|value| value.trim().parse::<f64>().ok())
        .unwrap_or_else(|| {
            panic!(
                "子进程未输出端到端耗时（样本 {sample}）\nstdout:\n{}\nstderr:\n{}",
                truncate_log(&stdout),
                truncate_log(&stderr)
            )
        });
    let ticks_text = fs::read_to_string(ticks_path).unwrap_or_else(|error| {
        panic!("读取宿主 tick 样本失败（样本 {sample}）：{error}");
    });
    let ticks = ticks_text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.trim().parse::<f64>().unwrap_or_else(|error| {
                panic!("解析宿主 tick 样本失败（样本 {sample}）：{error}");
            })
        })
        .collect::<Vec<_>>();
    assert!(!ticks.is_empty(), "宿主 tick 样本不能为空");
    (e2e_ms, ticks)
}

/// 运行生产异步常驻宿主端到端基准并输出结构化指标
///
/// debug 构建只输出跳过状态，release 构建执行 10,000 条背景与 16 MiB 文本对象的完整基准
///
/// @throws 基准执行、断言或清理失败时 panic
#[test]
fn async_host_benchmark() {
    let build_profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let rustc_version = current_rustc_version();
    println!("benchmark.async_host.build_profile={build_profile}");
    println!("benchmark.async_host.rustc={rustc_version}");
    println!(
        "benchmark.async_host.platform={}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("benchmark.async_host.background_records={BACKGROUND_RECORD_COUNT}");
    println!("benchmark.async_host.object_bytes={OBJECT_BYTES}");
    if cfg!(debug_assertions) {
        println!("benchmark.async_host.status=skipped");
        println!("benchmark.async_host.skipped_reason=release_build_required");
        return;
    }

    let sample_count = sample_count_from_env();
    assert_eq!(
        OBJECT_BYTES, MAX_CLIPBOARD_OBJECT_BYTES,
        "基准对象必须正好落在单项大小上限内"
    );
    println!("benchmark.async_host.requested_samples={sample_count}");

    let total_started = Instant::now();
    let workspace = BenchmarkWorkspace::new();
    let base_template = prepare_template_sqlite(&workspace);
    let mut e2e_samples = Vec::with_capacity(sample_count);
    let mut all_ticks = Vec::new();
    for sample in 1..=sample_count {
        let sample_dir = workspace.root().join(format!("async-host-sample-{sample}"));
        let sample_base = sample_dir.join("history");
        let ticks_path = sample_dir.join("ticks.txt");
        copy_sqlite_database(&base_template, &sample_base);
        let (e2e_ms, ticks) = run_worker_process(&sample_base, sample, &ticks_path);
        let tick_max = ticks.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        println!("benchmark.async_host.raw_ms.{INSERT_SCENARIO}.{sample}={e2e_ms:.3}");
        println!(
            "benchmark.async_host.raw_ui_tick_max_ms.{INSERT_SCENARIO}.{sample}={tick_max:.3}"
        );
        e2e_samples.push(e2e_ms);
        all_ticks.extend(ticks);
        let _ = remove_directory_with_retries(&sample_dir);
    }
    let (p50, p95, max, min) = summarize_samples(&mut e2e_samples);
    let (tick_p50, tick_p95, tick_max, tick_min) = summarize_samples(&mut all_ticks);
    let total_ms = total_started.elapsed().as_secs_f64() * 1_000.0;
    println!("benchmark.async_host.scenario={INSERT_SCENARIO}");
    println!("benchmark.async_host.samples={sample_count}");
    println!("benchmark.async_host.p50_ms={p50:.3}");
    println!("benchmark.async_host.p95_ms={p95:.3}");
    println!("benchmark.async_host.max_ms={max:.3}");
    println!("benchmark.async_host.min_ms={min:.3}");
    println!("benchmark.async_host.ui_tick_p50_ms={tick_p50:.3}");
    println!("benchmark.async_host.ui_tick_p95_ms={tick_p95:.3}");
    println!("benchmark.async_host.ui_tick_max_ms={tick_max:.3}");
    println!("benchmark.async_host.ui_tick_min_ms={tick_min:.3}");
    println!("benchmark.async_host.ui_tick_samples={}", all_ticks.len());
    println!("benchmark.async_host.total_ms={total_ms:.3}");

    let workspace_root = workspace.root().to_path_buf();
    drop(workspace);
    assert!(!workspace_root.exists(), "基准临时目录必须在结束时清理");
    println!("benchmark.async_host.cleanup=ok");
    println!("benchmark.async_host.status=completed");
}

/// 在独立子进程中执行单个异步宿主样本
///
/// 未设置工作模式环境变量时直接返回，供普通测试运行跳过
///
/// @throws 工作模式未知或样本执行失败时 panic
#[test]
fn async_host_benchmark_worker() {
    let Some(mode) = std::env::var_os(WORKER_MODE_ENV) else {
        return;
    };
    let mode = mode.to_string_lossy().into_owned();
    let history_base =
        PathBuf::from(std::env::var_os(WORKER_HISTORY_ENV).expect("子进程缺少历史基路径环境变量"));
    let sample = std::env::var(WORKER_SAMPLE_ENV)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let ticks_path = PathBuf::from(
        std::env::var_os(WORKER_TICKS_ENV).expect("子进程缺少 tick 输出路径环境变量"),
    );
    match mode.as_str() {
        "insert" => run_insert_worker(&history_base, sample, &ticks_path),
        other => panic!("未知的异步宿主基准子进程模式：{other}"),
    }
}
