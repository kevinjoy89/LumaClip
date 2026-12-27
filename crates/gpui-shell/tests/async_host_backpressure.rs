//! 持续大对象背压、峰值 RSS 与宿主心跳基准
//!
//! 该文件覆盖容量 4 的 `ClipboardIoWorker` 完成通道、默认 32 MiB 的
//! `CaptureStorageActor` 输入预算、容量 64 的输出通道、宿主单槽重试，以及真实
//! `AsyncResidentHost::dispatch_pending` 驱动的持续 16 MiB 端到端捕获链路
//!
//! 端到端窗口输出的 `backpressure_cap` 是宿主暂停 tick 的饱和窗口内累计轮询计数，不是实时队列占用；
//! 该窗口主要验证 worker 容量与稳定窗口，actor 输入预算与宿主单槽重试由确定性用例单独覆盖
//!
//! @author LumaClip Contributors
//! @since 2026-12-29

use clipboard_domain::fixtures::generate_records;
use clipboard_domain::{
    ClipKind, ClipRecord, PinnedFilter, SearchPage, SearchQuery, SensitiveState, UiEvent,
};
use lumaclip_application::capture_actor::{
    CaptureStorageActor, CaptureStorageActorSubmitError, CaptureStorageCommand, CaptureStorageCore,
    CaptureStorageInput, CaptureStorageOutput, CAPTURE_STORAGE_ACTOR_CAPTURE_QUEUE_BYTES,
    CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL, CAPTURE_STORAGE_ACTOR_OUTPUT_CAPACITY,
};
use lumaclip_application::clipboard_worker::{
    ClipboardIoWorker, ClipboardPauseGate, ClipboardPollResult, ClipboardWorkerEvent,
    CLIPBOARD_WORKER_EVENT_CAPACITY,
};
use lumaclip_application::fakes::{FakeClipboard, FakeForeground, FakeHistory};
use lumaclip_application::history::{HistoryClock, PersistentHistory};
use lumaclip_application::update::UpdateState;
use lumaclip_application::{
    CaptureOutcome, ClipboardObservation, ClipboardObservationPoll, ClipboardObservationPollError,
    ClipboardObservationPort, DeletedHistorySnapshot, HistoryPort, PlatformCapabilities, PortError,
    ThumbnailCache, ThumbnailPort, ThumbnailRecoveryCapacity, MAX_CLIPBOARD_OBJECT_BYTES,
};
use lumaclip_gpui_shell::{
    AsyncResidentHost, LibraryState, ShellInput, ShellProjection, ShellView, UiState,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 每个大对象的精确字节数
const OBJECT_BYTES: usize = 16 * 1024 * 1024;

/// 确定性通道容量测试使用的小对象字节数
const SMALL_OBJECT_BYTES: usize = 256;

/// 确定性输入预算测试使用的对象字节数
const BUDGET_TEST_OBJECT_BYTES: usize = 32;

/// 确定性输入预算测试使用的队列字节上限
const BUDGET_TEST_LIMIT_BYTES: usize = 2 * BUDGET_TEST_OBJECT_BYTES;

/// 默认持续背压批次数
const DEFAULT_BATCH_COUNT: usize = 10;

/// 持续背压基准的背景历史记录数量
const BACKGROUND_RECORD_COUNT: usize = 10_000;

/// 允许的最大批次数
const MAX_BATCH_COUNT: usize = 32;

/// 基准使用的固定 Unix 毫秒时间戳
const FIXED_NOW_MS: i64 = 20_000_000;

/// 预览允许保留的最大字符数
const PREVIEW_CHAR_LIMIT: usize = 240;

/// 单次同步等待的宽松兜底时间
const TEST_TIMEOUT: Duration = Duration::from_secs(30);

/// 持续捕获端到端等待的宽松上限
const WORKLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// 宿主空轮询后的等待间隔
const HOST_IDLE_WAIT: Duration = Duration::from_millis(1);

/// 宿主心跳发送间隔
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(16);

/// 验证背压停顿时等待生产端稳定的时间
const BACKPRESSURE_SETTLE: Duration = Duration::from_millis(50);

/// 等待后台镜像修复完成的最长时间
const MIRROR_REPAIR_TIMEOUT: Duration = Duration::from_secs(60);

/// 不会命中 ASCII 或希腊字母大对象正文的搜索哨兵
const NO_MATCH_QUERY: &str = "背压哨兵不存在";

/// 子进程工作模式环境变量名称
const WORKER_MODE_ENV: &str = "LUMACLIP_BACKPRESSURE_WORKER_MODE";

/// 子进程历史基路径环境变量名称
const WORKER_HISTORY_ENV: &str = "LUMACLIP_BACKPRESSURE_WORKER_HISTORY";

/// 子进程批次数环境变量名称
const WORKER_BATCHES_ENV: &str = "LUMACLIP_BACKPRESSURE_BATCHES";

/// 同进程内区分临时目录的序号
static WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 平台峰值 RSS 采样结果
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Clone, Copy, Debug)]
struct RssSample {
    /// 系统接口返回的原始数值
    raw: u64,
    /// 原始数值的单位说明
    raw_unit: &'static str,
    /// 统一换算后的字节数
    bytes: u64,
}

/// 读取当前进程生命周期内的峰值 RSS 原始值与字节数
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @return 平台支持时返回采样结果，否则返回 `None`
fn peak_rss_sample() -> Option<RssSample> {
    rss::peak_rss_sample()
}

/// 读取当前进程生命周期内的峰值 RSS 字节数
///
/// @return 平台支持时返回字节数，否则返回 `None`
fn peak_rss_bytes() -> Option<u64> {
    peak_rss_sample().map(|sample| sample.bytes)
}

/// 将可选的峰值 RSS 字节数格式化为稳定指标文本
///
/// @param value 可选的峰值 RSS 字节数
/// @return 可用时返回十进制字节数，不可用时返回 `unavailable`
fn format_optional_rss_bytes(value: Option<u64>) -> String {
    value.map_or_else(|| "unavailable".to_owned(), |bytes| bytes.to_string())
}

#[cfg(target_os = "macos")]
mod rss {
    use super::RssSample;
    use std::os::raw::{c_int, c_long};

    /// `getrusage` 使用的秒与微秒时间值
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[repr(C)]
    struct Timeval {
        _tv_sec: i64,
        _tv_usec: i32,
    }

    /// `getrusage` 返回的资源使用统计
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[repr(C)]
    struct Rusage {
        _ru_utime: Timeval,
        _ru_stime: Timeval,
        ru_maxrss: c_long,
        _rest: [c_long; 13],
    }

    extern "C" {
        fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
    }

    /// 在 macOS 上通过系统 `getrusage` 读取当前进程峰值常驻内存
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 读取成功时返回原始值与字节数，否则返回 `None`
    pub(super) fn peak_rss_sample() -> Option<RssSample> {
        let mut usage = std::mem::MaybeUninit::<Rusage>::zeroed();
        // 由系统调用填充完整 rusage，成功后再按 macOS 的字节单位读取 ru_maxrss
        let result = unsafe { getrusage(0, usage.as_mut_ptr()) };
        if result != 0 {
            return None;
        }
        let usage = unsafe { usage.assume_init() };
        let raw = usage.ru_maxrss;
        if raw <= 0 {
            return None;
        }
        let raw = raw as u64;
        Some(RssSample {
            raw,
            raw_unit: "bytes",
            bytes: raw,
        })
    }
}

#[cfg(not(target_os = "macos"))]
mod rss {
    use super::RssSample;

    /// 在非 macOS 平台上返回不可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 始终返回 `None`
    pub(super) fn peak_rss_sample() -> Option<RssSample> {
        None
    }
}

/// 提供固定时间的历史时钟
///
/// @author LumaClip Contributors
/// @since 2026-12-29
struct FixedClock(i64);

impl HistoryClock for FixedClock {
    /// 返回固定的历史时间戳
    ///
    /// @return 固定的 Unix 毫秒时间戳
    fn now_ms(&self) -> i64 {
        self.0
    }
}

/// 关闭缩略图恢复扫描的基准缩略图端口
///
/// @author LumaClip Contributors
/// @since 2026-12-29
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
            "背压基准未接入缩略图生成后端",
        ))
    }

    /// 跳过纯文本对象的异步缩略图调度
    ///
    /// @param _observation 待调度缩略图生成的观察结果
    /// @return 始终返回调度成功
    fn schedule(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
        Ok(())
    }

    /// 返回关闭的恢复队列容量，避免启动扫描与基准无关的历史条目
    ///
    /// @return 关闭的恢复队列容量
    fn recovery_capacity(&self) -> ThumbnailRecoveryCapacity {
        ThumbnailRecoveryCapacity::Closed
    }
}

/// 返回指定批次的唯一希腊字母标记
///
/// @param batch 从一开始的批次序号
/// @return 仅该批次正文包含的字符
/// @throws 批次超出允许范围时 panic
fn batch_marker(batch: usize) -> char {
    assert!(
        (1..=MAX_BATCH_COUNT).contains(&batch),
        "批次序号 {batch} 超出 1 到 {MAX_BATCH_COUNT} 的范围"
    );
    char::from_u32(0x03B1 + batch as u32 - 1).expect("希腊字母标记必须是合法 Unicode 标量")
}

/// 生成指定批次的唯一搜索词
///
/// @param batch 从一开始的批次序号
/// @return 包含批次专属字符与数字的搜索词
fn batch_token(batch: usize) -> String {
    format!("{}{:04}", batch_marker(batch), batch)
}

/// 生成指定批次负载的 ASCII 与专属字符前缀
///
/// @param batch 从一开始的批次序号
/// @return 以空格结尾的唯一前缀
fn batch_prefix(batch: usize) -> String {
    format!("{}bpzqxj{:04}marker ", batch_marker(batch), batch)
}

/// 构造确定性的纯文本捕获负载
///
/// @param prefix 用于区分批次的 ASCII 前缀
/// @param target_bytes 目标字节长度
/// @return 恰好达到目标字节数的普通文本
/// @throws 前缀超过目标长度时 panic
fn build_payload(prefix: &str, target_bytes: usize) -> String {
    const FILLER: &str =
        "lumaclip deterministic async host backpressure payload 0123456789 abcdefghijklmnopqrstuvwxyz ";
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

/// 计算指定前缀对应的预期预览文本
///
/// @param prefix 批次负载前缀
/// @return 最多包含 240 个字符的预期预览
fn expected_preview(prefix: &str) -> String {
    const FILLER: &str =
        "lumaclip deterministic async host backpressure payload 0123456789 abcdefghijklmnopqrstuvwxyz ";
    let mut source = String::with_capacity(PREVIEW_CHAR_LIMIT + FILLER.len());
    source.push_str(prefix);
    while source.chars().count() < PREVIEW_CHAR_LIMIT {
        source.push_str(FILLER);
    }
    source.chars().take(PREVIEW_CHAR_LIMIT).collect()
}

/// 管理基准独占临时目录并在析构时可靠清理
///
/// @author LumaClip Contributors
/// @since 2026-12-29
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
            "lumaclip-backpressure-benchmark-{}-{timestamp}-{sequence}",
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

/// 删除目录并在短暂文件占用时重试
///
/// @param path 待删除目录
/// @return 目录已不存在时返回 `true`
fn remove_directory_with_retries(path: &Path) -> bool {
    for _ in 0..20 {
        match fs::remove_dir_all(path) {
            Ok(()) => return true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => thread::sleep(Duration::from_millis(10)),
        }
    }
    !path.exists()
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

/// 构造确定性的普通纯文本背景历史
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

/// 将背景记录写成可恢复的行式历史与表示伴随文件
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

/// 初始化 10,000 条背景历史的 SQLite 模板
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
        thread::sleep(Duration::from_millis(5));
    }
}

/// 解析本次运行的持续背压批次数
///
/// @return 合法范围内的批次数
/// @throws 环境变量不是正整数或超出范围时 panic
fn batch_count_from_env() -> usize {
    match std::env::var(WORKER_BATCHES_ENV) {
        Ok(value) => {
            let parsed = value.parse::<usize>().expect("背压批次数必须是正整数");
            assert!(
                (1..=MAX_BATCH_COUNT).contains(&parsed),
                "背压批次数必须在 1 到 {MAX_BATCH_COUNT} 之间"
            );
            parsed
        }
        Err(_) => DEFAULT_BATCH_COUNT,
    }
}

/// 读取当前基准使用的 Rust 编译器版本
///
/// @return Rust 版本文本，无法获取时为 `unknown`
fn current_rustc_version() -> String {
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

/// 按最近秩法计算一组毫秒样本的分位数与极值
///
/// @param samples 待汇总样本，单位毫秒
/// @return 依次为 P50、P95、最大值与最小值
/// @throws 样本为空时 panic
fn summarize_samples(samples: &mut [f64]) -> (f64, f64, f64, f64) {
    assert!(!samples.is_empty(), "分位数样本不能为空");
    let max = samples.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let min = samples.iter().copied().fold(f64::INFINITY, f64::min);
    samples.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let nearest_rank = |percentile: f64| {
        let rank = (percentile / 100.0 * samples.len() as f64).ceil() as usize;
        samples[rank.saturating_sub(1).min(samples.len() - 1)]
    };
    (nearest_rank(50.0), nearest_rank(95.0), max, min)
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

/// 按批次生成观察结果并通知轮询进度的确定性平台端口
///
/// @author LumaClip Contributors
/// @since 2026-12-29
struct BurstObservationPort {
    /// 需要连续交出的观察结果总数
    total: usize,
    /// 每个观察结果的正文目标字节数
    object_bytes: usize,
    /// 累计进入平台轮询的次数
    poll_count: Arc<AtomicUsize>,
    /// 每次进入平台轮询时通知主测试线程的发送端
    progress: mpsc::Sender<usize>,
    /// 每次进入平台轮询时记录的单调时间戳
    timestamps: Arc<Mutex<Vec<Instant>>>,
    /// 可选的首次轮询释放门
    gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    /// 是否仍需等待首次轮询释放门
    waiting_for_gate: bool,
}

/// 创建观察端口时返回的句柄组合
///
/// @author LumaClip Contributors
/// @since 2026-12-29
type BurstObservationParts = (
    BurstObservationPort,
    Arc<AtomicUsize>,
    mpsc::Receiver<usize>,
    Arc<Mutex<Vec<Instant>>>,
);

impl BurstObservationPort {
    /// 创建按批次连续交出大对象的观察端口
    ///
    /// @param total 需要交出的观察结果总数
    /// @param object_bytes 每个观察结果的正文目标字节数
    /// @param gate 可选的首次轮询释放门
    /// @return 观察端口、轮询计数、进度接收端与轮询时间戳
    fn new(
        total: usize,
        object_bytes: usize,
        gate: Option<Arc<(Mutex<bool>, Condvar)>>,
    ) -> BurstObservationParts {
        let poll_count = Arc::new(AtomicUsize::new(0));
        let (progress_sender, progress_receiver) = mpsc::channel();
        let timestamps = Arc::new(Mutex::new(Vec::new()));
        let waiting_for_gate = gate.is_some();
        (
            Self {
                total,
                object_bytes,
                poll_count: Arc::clone(&poll_count),
                progress: progress_sender,
                timestamps: Arc::clone(&timestamps),
                gate,
                waiting_for_gate,
            },
            poll_count,
            progress_receiver,
            timestamps,
        )
    }
}

impl ClipboardObservationPort for BurstObservationPort {
    /// 返回下一条平台观察结果
    ///
    /// @return 有变化时返回观察结果，没有变化时返回 `None`
    /// @throws PortError 本实现不会返回平台错误
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        match self.poll_observation().map_err(|error| error.error)? {
            ClipboardObservationPoll::Observed(observation) => Ok(Some(observation)),
            ClipboardObservationPoll::Idle | ClipboardObservationPoll::Discarded => Ok(None),
        }
    }

    /// 首次按门控等待释放，随后连续交出指定字节数的批次观察结果
    ///
    /// @return 观察结果、空闲或脱敏丢弃结果
    /// @throws ClipboardObservationPollError 本实现不会返回平台错误
    fn poll_observation(
        &mut self,
    ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
        if self.waiting_for_gate {
            if let Some(gate) = &self.gate {
                let (lock, wake) = gate.as_ref();
                let mut released = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                while !*released {
                    released = wake
                        .wait(released)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
            self.waiting_for_gate = false;
        }
        let index = self.poll_count.fetch_add(1, Ordering::SeqCst) + 1;
        self.timestamps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Instant::now());
        let _ = self.progress.send(index);
        if index <= self.total {
            let prefix = batch_prefix(index);
            let payload = build_payload(&prefix, self.object_bytes);
            Ok(ClipboardObservationPoll::Observed(
                ClipboardObservation::new(payload, None, FIXED_NOW_MS + index as i64),
            ))
        } else {
            Ok(ClipboardObservationPoll::Idle)
        }
    }
}

/// 等待观察端口累计轮询次数达到目标值
///
/// @param progress 观察端口进度接收端
/// @param target 目标累计次数
/// @param timeout 最长等待时间
/// @throws 等待超时时 panic
fn wait_for_poll_progress(progress: &mut mpsc::Receiver<usize>, target: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(!remaining.is_zero(), "等待平台轮询达到 {target} 次超时");
        let observed = progress
            .recv_timeout(remaining)
            .expect("等待平台轮询进度超时");
        if observed >= target {
            return;
        }
    }
}

/// 断言一条剪贴板 worker 完成事件携带预期批次且未丢正文
///
/// @param event 剪贴板 worker 完成事件
/// @param expected_batch 预期的从一开始的批次序号
/// @param expected_object_bytes 预期的观察对象字节数
/// @throws 事件类型、大小或前缀不符时 panic
fn assert_observed_event(
    event: &ClipboardWorkerEvent,
    expected_batch: usize,
    expected_object_bytes: usize,
) {
    let ClipboardWorkerEvent::PollCompleted {
        result: Ok(ClipboardPollResult::Observed { observation, .. }),
        ..
    } = event
    else {
        panic!("预期观察到第 {expected_batch} 批对象且关闭序列不得插入 Idle，实际事件为 {event:?}");
    };
    assert_eq!(
        observation.size_bytes(),
        expected_object_bytes,
        "第 {expected_batch} 批观察对象必须保持预期大小"
    );
    let prefix = batch_prefix(expected_batch);
    assert!(
        observation.plain_text().starts_with(&prefix),
        "第 {expected_batch} 批观察对象前缀被破坏"
    );
}

/// 计算相邻轮询时间戳之间的最大间隔
///
/// @param timestamps 按顺序记录的轮询时间戳
/// @return 最大间隔毫秒数，样本不足两个时返回 0
fn max_poll_gap_ms(timestamps: &[Instant]) -> f64 {
    timestamps
        .windows(2)
        .map(|pair| pair[1].duration_since(pair[0]).as_secs_f64() * 1_000.0)
        .fold(0.0, f64::max)
}

/// 验证生产背压相关常量保持预期容量关系
///
/// @throws 常量关系偏离预期时 panic
#[test]
fn production_backpressure_queue_limits_match_expected_capacities() {
    assert_eq!(OBJECT_BYTES, MAX_CLIPBOARD_OBJECT_BYTES);
    assert_eq!(CLIPBOARD_WORKER_EVENT_CAPACITY, 4);
    assert_eq!(CAPTURE_STORAGE_ACTOR_OUTPUT_CAPACITY, 64);
    assert_eq!(CAPTURE_STORAGE_ACTOR_CAPTURE_QUEUE_BYTES, 2 * OBJECT_BYTES);
}

/// 验证容量 4 完成通道在未消费时阻止生产者继续轮询并在消费后恢复
///
/// @throws 通道容量、背压停顿或事件顺序不符时 panic
#[test]
fn clipboard_worker_completion_channel_capacity_four_applies_backpressure() {
    assert_eq!(CLIPBOARD_WORKER_EVENT_CAPACITY, 4, "完成通道容量必须保持 4");
    let (observer, poll_count, mut progress, _) =
        BurstObservationPort::new(6, SMALL_OBJECT_BYTES, None);
    let worker = ClipboardIoWorker::spawn(
        observer,
        FakeClipboard::default(),
        ClipboardPauseGate::new(),
    )
    .expect("背压验证 worker 应可启动");

    wait_for_poll_progress(&mut progress, 5, TEST_TIMEOUT);
    assert_eq!(
        poll_count.load(Ordering::SeqCst),
        5,
        "通道容量为 4 时第五次轮询必须停在发送边界"
    );
    thread::sleep(BACKPRESSURE_SETTLE);
    assert_eq!(
        poll_count.load(Ordering::SeqCst),
        5,
        "未消费完成事件时 worker 不应进入第六次轮询"
    );
    assert!(
        progress.try_recv().is_err(),
        "背压停顿时不应产生新的轮询进度"
    );

    let first = worker
        .recv_event_timeout(TEST_TIMEOUT)
        .expect("接收首个完成事件不应失败")
        .expect("首个完成事件不应超时");
    assert_observed_event(&first, 1, SMALL_OBJECT_BYTES);

    wait_for_poll_progress(&mut progress, 6, TEST_TIMEOUT);
    assert_eq!(
        poll_count.load(Ordering::SeqCst),
        6,
        "消费一个事件后 worker 应继续下一次轮询"
    );
    worker
        .request_shutdown()
        .expect("发送 worker 关闭命令应成功");

    for expected_batch in 2..=6 {
        let event = worker
            .recv_event_timeout(TEST_TIMEOUT)
            .expect("接收后续完成事件不应失败")
            .expect("后续完成事件不应超时");
        assert_observed_event(&event, expected_batch, SMALL_OBJECT_BYTES);
    }
    let shutdown = worker
        .recv_event_timeout(TEST_TIMEOUT)
        .expect("接收关闭事件不应失败")
        .expect("关闭事件不应超时");
    assert_eq!(shutdown, ClipboardWorkerEvent::ShutdownCompleted);
    worker.join().expect("worker 应正常退出");
}

/// 统计搜索调用并转发到真实 fake 历史端口的包装器
///
/// @author LumaClip Contributors
/// @since 2026-12-29
struct CountingHistory {
    /// 实际处理搜索与条目操作的历史端口
    inner: FakeHistory,
    /// 已进入历史端口搜索的次数
    search_count: Arc<AtomicUsize>,
    /// 每次进入搜索时通知测试线程的发送端
    search_progress: mpsc::Sender<usize>,
}

impl HistoryPort for CountingHistory {
    /// 记录搜索调用次数后委托给内部历史端口
    ///
    /// @param query 搜索条件
    /// @return 搜索分页结果
    /// @throws PortError 内部历史端口搜索失败时返回
    fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
        let count = self.search_count.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.search_progress.send(count);
        self.inner.search(query)
    }

    /// 读取指定条目
    ///
    /// @param id 条目标识
    /// @return 条目存在时返回记录
    /// @throws PortError 内部历史端口读取失败时返回
    fn get(&mut self, id: i64) -> Result<Option<ClipRecord>, PortError> {
        self.inner.get(id)
    }

    /// 切换条目的固定状态
    ///
    /// @param id 条目标识
    /// @return 更新后的条目
    /// @throws PortError 条目不存在或内部端口失败时返回
    fn toggle_pinned(&mut self, id: i64) -> Result<ClipRecord, PortError> {
        self.inner.toggle_pinned(id)
    }

    /// 删除单条历史
    ///
    /// @param id 条目标识
    /// @return 被删除条目的临时快照
    /// @throws PortError 内部历史端口删除失败时返回
    fn delete(&mut self, id: i64) -> Result<DeletedHistorySnapshot, PortError> {
        self.inner.delete(id)
    }

    /// 恢复删除快照
    ///
    /// @param snapshot 删除快照
    /// @return 实际恢复的条目标识
    /// @throws PortError 内部历史端口恢复失败时返回
    fn restore_deleted(
        &mut self,
        snapshot: &DeletedHistorySnapshot,
    ) -> Result<Vec<i64>, PortError> {
        self.inner.restore_deleted(snapshot)
    }

    /// 清除普通历史
    ///
    /// @return 被删除的条目标识
    /// @throws PortError 内部历史端口清理失败时返回
    fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
        self.inner.clear_history()
    }
}

/// 断言一条 actor 输出是预期请求的空搜索响应
///
/// @param output actor 输出
/// @param expected_request_id 预期请求标识
/// @throws 输出类型、顺序或搜索内容不符时 panic
fn assert_empty_search_output(output: CaptureStorageOutput, expected_request_id: u64) {
    let CaptureStorageOutput::SearchResult {
        request_id,
        query_id,
        revision,
        result,
    } = output
    else {
        panic!("预期搜索响应，实际输出为 {output:?}");
    };
    assert_eq!(request_id, expected_request_id);
    assert_eq!(query_id, expected_request_id);
    assert_eq!(revision, 0);
    let page = result.expect("空历史搜索应成功");
    assert_eq!(page.total, 0);
    assert!(page.items.is_empty());
}

/// 验证默认容量 64 的 actor 输出队列阻止处理第 65 个搜索并在消费后恢复
///
/// @throws 输出队列容量、顺序或恢复语义不符时 panic
#[test]
fn capture_actor_output_queue_capacity_64_applies_backpressure() {
    assert_eq!(
        CAPTURE_STORAGE_ACTOR_OUTPUT_CAPACITY, 64,
        "actor 输出通道容量必须保持 64"
    );
    let (search_progress_sender, mut search_progress) = mpsc::channel();
    let search_count = Arc::new(AtomicUsize::new(0));
    let history = CountingHistory {
        inner: FakeHistory::default(),
        search_count: Arc::clone(&search_count),
        search_progress: search_progress_sender,
    };
    let actor = CaptureStorageActor::spawn(CaptureStorageCore::new(history))
        .expect("输出队列验证 actor 应可启动");
    let query = SearchQuery {
        text: "noop".to_owned(),
        offset: 0,
        limit: 20,
        kind: None,
        pinned_filter: PinnedFilter::All,
    };
    for request_id in 1..=66 {
        actor
            .submit(CaptureStorageInput::Command {
                request_id,
                command: CaptureStorageCommand::Search {
                    query_id: request_id,
                    query: query.clone(),
                },
            })
            .expect("搜索命令应可入队");
    }

    wait_for_poll_progress(&mut search_progress, 65, TEST_TIMEOUT);
    thread::sleep(BACKPRESSURE_SETTLE);
    assert_eq!(
        search_count.load(Ordering::SeqCst),
        65,
        "输出通道填满 64 条后 actor 必须阻塞在第 65 条发送"
    );
    assert!(
        search_progress.try_recv().is_err(),
        "actor 阻塞时不应继续执行第 66 条搜索"
    );

    let first = actor
        .recv_output_timeout(TEST_TIMEOUT)
        .expect("接收首个 actor 输出不应失败")
        .expect("首个 actor 输出不应超时");
    assert_empty_search_output(first, 1);
    wait_for_poll_progress(&mut search_progress, 66, TEST_TIMEOUT);
    thread::sleep(BACKPRESSURE_SETTLE);
    assert_eq!(
        search_count.load(Ordering::SeqCst),
        66,
        "消费一个输出后 actor 应继续处理第 66 条搜索"
    );

    for expected_request_id in 2..=66 {
        let output = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("接收后续 actor 输出不应失败")
            .expect("后续 actor 输出不应超时");
        assert_empty_search_output(output, expected_request_id);
    }
    actor.request_shutdown().expect("发送 actor 关闭请求应成功");
    actor.join().expect("actor 应正常退出");
}

/// 在采集入口阻塞并通知测试线程的历史端口包装器
///
/// @author LumaClip Contributors
/// @since 2026-12-29
struct GatedCaptureHistory {
    /// 实际提交与搜索的历史端口
    inner: FakeHistory,
    /// 每次进入采集提交时通知测试线程的发送端
    entered: mpsc::Sender<i64>,
    /// 测试线程释放采集提交的接收端
    release: mpsc::Receiver<()>,
}

impl HistoryPort for GatedCaptureHistory {
    /// 转发搜索请求
    ///
    /// @param query 搜索条件
    /// @return 搜索分页结果
    /// @throws PortError 内部历史端口搜索失败时返回
    fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
        self.inner.search(query)
    }

    /// 转发单条读取
    ///
    /// @param id 条目标识
    /// @return 条目存在时返回记录
    /// @throws PortError 内部历史端口读取失败时返回
    fn get(&mut self, id: i64) -> Result<Option<ClipRecord>, PortError> {
        self.inner.get(id)
    }

    /// 转发固定状态切换
    ///
    /// @param id 条目标识
    /// @return 更新后的条目
    /// @throws PortError 条目不存在或内部端口失败时返回
    fn toggle_pinned(&mut self, id: i64) -> Result<ClipRecord, PortError> {
        self.inner.toggle_pinned(id)
    }

    /// 转发单条删除
    ///
    /// @param id 条目标识
    /// @return 被删除条目的临时快照
    /// @throws PortError 内部历史端口删除失败时返回
    fn delete(&mut self, id: i64) -> Result<DeletedHistorySnapshot, PortError> {
        self.inner.delete(id)
    }

    /// 转发删除恢复
    ///
    /// @param snapshot 删除快照
    /// @return 实际恢复的条目标识
    /// @throws PortError 内部历史端口恢复失败时返回
    fn restore_deleted(
        &mut self,
        snapshot: &DeletedHistorySnapshot,
    ) -> Result<Vec<i64>, PortError> {
        self.inner.restore_deleted(snapshot)
    }

    /// 转发普通历史清理
    ///
    /// @return 被删除的条目标识
    /// @throws PortError 内部历史端口清理失败时返回
    fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
        self.inner.clear_history()
    }

    /// 在真实采集提交前通知并等待测试线程释放
    ///
    /// @param observation 已通过预检的观察结果
    /// @param incoming_digest 内容表示摘要
    /// @return 内部历史端口的采集结果
    /// @throws PortError 释放通道关闭或内部历史端口提交失败时返回
    fn capture_with_representations_prevalidated_outcome(
        &mut self,
        observation: &ClipboardObservation,
        incoming_digest: u128,
    ) -> Result<CaptureOutcome, PortError> {
        let _ = self.entered.send(observation.observed_at_ms);
        if self.release.recv().is_err() {
            return Err(PortError::new("gated_capture_closed", "采集门控通道已关闭"));
        }
        self.inner
            .capture_with_representations_prevalidated_outcome(observation, incoming_digest)
    }
}

/// 构造指定批次的可计费观察输入
///
/// @param op_id 平台操作序号
/// @param batch 从一开始的批次序号
/// @param object_bytes 观察对象的正文目标字节数
/// @return actor 输入与观察载荷字节数
fn observed_capture_input(
    op_id: u64,
    batch: usize,
    object_bytes: usize,
) -> (CaptureStorageInput, usize) {
    let prefix = batch_prefix(batch);
    let observation = ClipboardObservation::new(
        build_payload(&prefix, object_bytes),
        None,
        FIXED_NOW_MS + batch as i64,
    );
    let bytes = observation.size_bytes();
    let prepared = observation.prepare_capture();
    (
        CaptureStorageInput::Clipboard(ClipboardWorkerEvent::PollCompleted {
            op_id,
            generation: 0,
            platform_revision: Some(batch as u64),
            result: Ok(ClipboardPollResult::Observed {
                observation,
                prepared,
            }),
        }),
        bytes,
    )
}

/// 断言一条 actor 输出是预期修订号与条目标识的新增提交
///
/// @param output actor 输出
/// @param expected_revision 预期历史修订号
/// @param expected_id 预期条目标识
/// @throws 输出类型、修订号或事件内容不符时 panic
fn assert_committed_added(output: CaptureStorageOutput, expected_revision: u64, expected_id: i64) {
    let CaptureStorageOutput::Committed(batch) = output else {
        panic!("预期提交批次，实际输出为 {output:?}");
    };
    assert_eq!(batch.revision, expected_revision);
    assert!(batch.events.iter().any(|event| matches!(
        event,
        UiEvent::ClipboardAdded(record) if record.id == expected_id
    )));
}

/// 验证 actor 捕获预算拒绝第 3 个排队对象并保留原始输入用于重试
///
/// @throws 预算上限、拒绝错误、顺序或修订号不符时 panic
#[test]
fn capture_actor_input_budget_rejects_third_batch_without_loss() {
    let (entered_sender, entered_receiver) = mpsc::channel();
    let (release_sender, release_receiver) = mpsc::channel();
    let history = GatedCaptureHistory {
        inner: FakeHistory::default(),
        entered: entered_sender,
        release: release_receiver,
    };
    let actor = CaptureStorageActor::spawn_with_capture_queue_budget(
        CaptureStorageCore::new(history),
        BUDGET_TEST_LIMIT_BYTES,
    )
    .expect("输入预算验证 actor 应可启动");
    assert_eq!(actor.capture_queue_budget_bytes(), BUDGET_TEST_LIMIT_BYTES);

    let (first, first_bytes) = observed_capture_input(1, 1, BUDGET_TEST_OBJECT_BYTES);
    assert_eq!(first_bytes, BUDGET_TEST_OBJECT_BYTES);
    actor.submit(first).expect("首个捕获应入队");
    assert_eq!(
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("首个捕获应进入处理"),
        FIXED_NOW_MS + 1
    );
    assert_eq!(actor.queued_capture_bytes(), 0);

    let (second, _) = observed_capture_input(2, 2, BUDGET_TEST_OBJECT_BYTES);
    let (third, _) = observed_capture_input(3, 3, BUDGET_TEST_OBJECT_BYTES);
    actor.submit(second).expect("第二个捕获应占用 32 字节预算");
    actor.submit(third).expect("第三个捕获应占满 64 字节预算");
    assert_eq!(actor.queued_capture_bytes(), BUDGET_TEST_LIMIT_BYTES);
    assert_eq!(actor.peak_capture_queue_bytes(), BUDGET_TEST_LIMIT_BYTES);
    assert_eq!(actor.capture_queue_budget_bytes(), BUDGET_TEST_LIMIT_BYTES);

    let (fourth, fourth_bytes) = observed_capture_input(4, 4, BUDGET_TEST_OBJECT_BYTES);
    let returned = match actor.try_submit(fourth) {
        Err(CaptureStorageActorSubmitError::QueueFull { error, input }) => {
            assert_eq!(error.code, CAPTURE_STORAGE_ACTOR_ERROR_CAPTURE_QUEUE_FULL);
            input
        }
        other => panic!("第四个捕获应触发捕获队列满，实际为 {other:?}"),
    };
    assert_eq!(actor.queued_capture_bytes(), BUDGET_TEST_LIMIT_BYTES);
    assert!(actor.peak_capture_queue_bytes() <= actor.capture_queue_budget_bytes());
    assert_eq!(fourth_bytes, BUDGET_TEST_OBJECT_BYTES);

    release_sender.send(()).expect("释放首个捕获应成功");
    assert_eq!(
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第二个捕获应进入处理"),
        FIXED_NOW_MS + 2
    );
    actor
        .try_submit(*returned)
        .expect("消费释放后重试第四个捕获应成功");
    assert_eq!(actor.queued_capture_bytes(), BUDGET_TEST_LIMIT_BYTES);

    release_sender.send(()).expect("释放第二个捕获应成功");
    assert_eq!(
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第三个捕获应进入处理"),
        FIXED_NOW_MS + 3
    );
    release_sender.send(()).expect("释放第三个捕获应成功");
    assert_eq!(
        entered_receiver
            .recv_timeout(TEST_TIMEOUT)
            .expect("第四个捕获应进入处理"),
        FIXED_NOW_MS + 4
    );
    assert_eq!(actor.queued_capture_bytes(), 0);
    release_sender.send(()).expect("释放第四个捕获应成功");

    for expected_revision in 1..=4 {
        let output = actor
            .recv_output_timeout(TEST_TIMEOUT)
            .expect("接收提交输出不应失败")
            .expect("提交输出不应超时");
        assert_committed_added(output, expected_revision, expected_revision as i64);
    }
    assert_eq!(actor.peak_capture_queue_bytes(), BUDGET_TEST_LIMIT_BYTES);
    actor.request_shutdown().expect("发送 actor 关闭请求应成功");
    actor.join().expect("actor 应正常退出");
}

/// 记录宿主 tick 与心跳延迟的监测器
///
/// @author LumaClip Contributors
/// @since 2026-12-29
struct HostMonitor {
    /// 每次 `dispatch_pending` 的耗时，单位毫秒
    ticks_ms: Vec<f64>,
    /// 每次心跳从发送到被宿主处理的延迟，单位毫秒
    heartbeat_latencies_ms: Vec<f64>,
    /// 心跳发送端与宿主接收端
    heartbeat_receiver: mpsc::Receiver<Instant>,
    /// 通知心跳线程退出的共享标志
    heartbeat_stop: Arc<AtomicBool>,
    /// 心跳线程句柄
    heartbeat_thread: Option<JoinHandle<()>>,
}

/// 汇总后的宿主 tick 与心跳指标
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Clone, Copy, Debug)]
struct HostMonitorSummary {
    /// tick 样本数
    tick_count: usize,
    /// tick P50，单位毫秒
    tick_p50_ms: f64,
    /// tick P95，单位毫秒
    tick_p95_ms: f64,
    /// tick 最大值，单位毫秒
    tick_max_ms: f64,
    /// 宿主 tick 已计入的心跳样本数
    heartbeat_count: usize,
    /// 心跳 P50，单位毫秒
    heartbeat_p50_ms: f64,
    /// 心跳 P95，单位毫秒
    heartbeat_p95_ms: f64,
    /// 心跳最大值，单位毫秒
    heartbeat_max_ms: f64,
    /// 线程停止时已发送但未被宿主 tick 计入的心跳数量
    heartbeat_unaccounted: usize,
}

impl HostMonitor {
    /// 启动固定间隔发送时间戳的心跳线程
    ///
    /// @return 新的宿主监测器
    fn start() -> Self {
        let heartbeat_stop = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let thread_stop = Arc::clone(&heartbeat_stop);
        let heartbeat_thread = thread::Builder::new()
            .name("lumaclip-backpressure-heartbeat".to_owned())
            .spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    if sender.send(Instant::now()).is_err() {
                        break;
                    }
                    thread::sleep(HEARTBEAT_INTERVAL);
                }
            })
            .expect("启动心跳线程失败");
        Self {
            ticks_ms: Vec::new(),
            heartbeat_latencies_ms: Vec::new(),
            heartbeat_receiver: receiver,
            heartbeat_stop,
            heartbeat_thread: Some(heartbeat_thread),
        }
    }

    /// 收集当前已到达的心跳延迟
    fn drain_heartbeats(&mut self) {
        while let Ok(sent_at) = self.heartbeat_receiver.try_recv() {
            self.heartbeat_latencies_ms
                .push(sent_at.elapsed().as_secs_f64() * 1_000.0);
        }
    }

    /// 执行一次宿主 tick 并记录耗时与已到达心跳延迟
    ///
    /// @param host 异步常驻宿主
    /// @return 本次 tick 处理数量与取出的界面事件
    fn tick(&mut self, host: &mut AsyncResidentHost) -> (usize, Vec<UiEvent>) {
        self.drain_heartbeats();
        let started = Instant::now();
        let processed = host.dispatch_pending();
        self.ticks_ms
            .push(started.elapsed().as_secs_f64() * 1_000.0);
        let events = host.take_ui_events();
        if processed == 0 {
            thread::sleep(HOST_IDLE_WAIT);
        }
        (processed, events)
    }

    /// 停止心跳线程并汇总已计入的延迟样本
    ///
    /// 只汇总宿主 tick 实际消费的心跳延迟，线程停止时尚未被消费的已发送心跳单独报告，不把 join 等待误计为宿主延迟
    ///
    /// @return tick 与心跳的分位数和最大值
    fn finish(mut self) -> HostMonitorSummary {
        self.heartbeat_stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.heartbeat_thread.take() {
            let _ = handle.join();
        }
        // 线程停止前已发送但尚未被宿主 tick 消费的心跳单独计数，避免 join 后默默丢弃或把 join 等待算作宿主延迟
        let mut heartbeat_unaccounted = 0usize;
        while self.heartbeat_receiver.try_recv().is_ok() {
            heartbeat_unaccounted = heartbeat_unaccounted.saturating_add(1);
        }

        let mut ticks = self.ticks_ms;
        let (tick_p50_ms, tick_p95_ms, tick_max_ms, _) = summarize_samples(&mut ticks);
        let mut heartbeats = self.heartbeat_latencies_ms;
        let (heartbeat_p50_ms, heartbeat_p95_ms, heartbeat_max_ms, _) =
            summarize_samples(&mut heartbeats);
        HostMonitorSummary {
            tick_count: ticks.len(),
            tick_p50_ms,
            tick_p95_ms,
            tick_max_ms,
            heartbeat_count: heartbeats.len(),
            heartbeat_p50_ms,
            heartbeat_p95_ms,
            heartbeat_max_ms,
            heartbeat_unaccounted,
        }
    }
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
        thread::sleep(HOST_IDLE_WAIT);
    }
}

/// 检查宿主事件顺序、正文完整性、修订号单调性与旧搜索覆盖
///
/// @param events 本次 tick 取出的界面事件
/// @param added_ids 已累计收到的按序新增条目标识
/// @throws 出现错误事件、乱序、更新覆盖或正文损坏时 panic
fn inspect_host_events(events: Vec<UiEvent>, added_ids: &mut Vec<i64>) {
    for event in events {
        match event {
            UiEvent::Error { code } => {
                panic!("持续背压链路产生错误 {code}");
            }
            UiEvent::ClipboardAdded(record) => {
                let expected_batch = added_ids.len() + 1;
                let prefix = batch_prefix(expected_batch);
                assert_eq!(
                    record.id,
                    BACKGROUND_RECORD_COUNT as i64 + expected_batch as i64,
                    "新增条目标识必须在 10,000 条背景历史之后严格按生产顺序递增"
                );
                assert_eq!(
                    record.plain_text.as_deref().map(str::len),
                    Some(OBJECT_BYTES),
                    "第 {expected_batch} 批正文必须保持完整 16 MiB"
                );
                assert!(
                    record
                        .plain_text
                        .as_deref()
                        .is_some_and(|text| text.starts_with(&prefix)),
                    "第 {expected_batch} 批正文前缀与生产顺序不符"
                );
                assert_eq!(
                    record.preview,
                    expected_preview(&prefix),
                    "第 {expected_batch} 批预览必须来自对应正文前缀"
                );
                assert_eq!(
                    record.created_at_ms,
                    FIXED_NOW_MS + expected_batch as i64,
                    "第 {expected_batch} 批时间戳必须保持确定性"
                );
                added_ids.push(record.id);
            }
            UiEvent::ClipboardUpdated(record) => {
                panic!(
                    "持续背压中的唯一对象不应退化为更新事件，条目标识为 {}",
                    record.id
                );
            }
            _ => {}
        }
    }
}

/// 检查宿主历史与搜索修订号单调推进且不出现旧版本回退
///
/// @param host 异步常驻宿主
/// @param last_history_revision 上次观测到的历史修订号
/// @param last_projection_revision 上次观测到的投影修订号
/// @param last_applied_search_revision 上次观测到的已应用搜索修订号
/// @param applied_search_advances 已应用搜索修订号前进次数
/// @throws 任一修订号回退或搜索超前时 panic
fn assert_revision_monotonicity(
    host: &AsyncResidentHost,
    last_history_revision: &mut u64,
    last_projection_revision: &mut u64,
    last_applied_search_revision: &mut u64,
    applied_search_advances: &mut u64,
) {
    let history_revision = host.history_revision();
    assert!(
        history_revision >= *last_history_revision,
        "历史修订号不得回退"
    );
    *last_history_revision = history_revision;
    let projection_revision = host.projection_revision();
    assert!(
        projection_revision >= *last_projection_revision,
        "投影修订号不得回退"
    );
    *last_projection_revision = projection_revision;
    if let Some(applied) = host.applied_search() {
        assert!(
            applied.revision <= history_revision,
            "已应用搜索修订号不得领先历史修订号"
        );
        assert!(
            applied.revision >= *last_applied_search_revision,
            "旧搜索修订号不得覆盖较新的已应用搜索"
        );
        if applied.revision > *last_applied_search_revision {
            *last_applied_search_revision = applied.revision;
            *applied_search_advances += 1;
        }
    }
}

/// 在子进程中运行持续 16 MiB 背压与 RSS 基准
///
/// @param history_base 子进程独占的历史基路径
/// @param batch_count 连续交出的 16 MiB 批次数
/// @throws 背压、完整性、修订号或指标断言失败时 panic
fn run_sustained_backpressure_worker(history_base: &Path, batch_count: usize) {
    assert_eq!(
        OBJECT_BYTES, MAX_CLIPBOARD_OBJECT_BYTES,
        "基准对象必须正好落在单项大小上限内"
    );
    let initial_rss = peak_rss_sample();
    #[cfg(target_os = "macos")]
    assert!(
        initial_rss.is_some(),
        "macOS 应能通过 getrusage 读取峰值 RSS"
    );

    let history =
        PersistentHistory::open_with_clock(history_base.to_path_buf(), FixedClock(FIXED_NOW_MS))
            .expect("打开持续背压历史失败");
    let background_record_count = history.records().len();
    assert_eq!(
        background_record_count, BACKGROUND_RECORD_COUNT,
        "持续背压基准必须预置 10,000 条背景历史"
    );
    assert_eq!(
        history.records().iter().map(|record| record.id).max(),
        Some(BACKGROUND_RECORD_COUNT as i64),
        "背景历史条目标识必须保持确定性"
    );
    assert!(
        history
            .records()
            .iter()
            .all(|record| record.kind == ClipKind::Text),
        "持续背压基准的背景历史必须全部为纯文本"
    );
    wait_for_mirror_repair(history_base);
    let peak_rss_at_background_ready = peak_rss_bytes();
    let started = Instant::now();

    let pause_gate = ClipboardPauseGate::new();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let (observer, poll_count, mut progress, poll_timestamps) =
        BurstObservationPort::new(batch_count, OBJECT_BYTES, Some(Arc::clone(&gate)));
    let clipboard_worker =
        ClipboardIoWorker::spawn(observer, FakeClipboard::default(), pause_gate.clone())
            .expect("持续背压剪贴板 worker 应可启动");
    let actor_pause_gate = pause_gate.clone();
    let actor = CaptureStorageActor::spawn(
        CaptureStorageCore::new(history)
            .with_pause_gate(actor_pause_gate)
            .with_thumbnail(DisabledThumbnail),
    )
    .expect("持续背压捕获存储 actor 应可启动");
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
    let mut host = AsyncResidentHost::new(
        actor,
        clipboard_worker,
        None,
        Box::new(FakeForeground::default()),
        ThumbnailCache::new(),
        ShellProjection::new(view),
    );

    host.request_open_quick_picker()
        .expect("打开 Quick Picker 应成功");
    host.dispatch_input(ShellInput::TextInput(NO_MATCH_QUERY.to_owned()))
        .expect("设置无命中搜索哨兵应成功");
    wait_for_host_condition(
        &mut host,
        TEST_TIMEOUT,
        "初始无命中搜索完成",
        |host| {
            host.applied_search().is_some_and(|applied| {
                applied.query.text == NO_MATCH_QUERY
                    && applied.revision == host.history_revision()
                    && applied.page.total == 0
            })
        },
    );
    assert_eq!(
        poll_count.load(Ordering::SeqCst),
        0,
        "初始搜索完成前平台观察端口应保持门控"
    );

    {
        let (lock, wake) = gate.as_ref();
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        wake.notify_all();
    }
    wait_for_poll_progress(&mut progress, 5, TEST_TIMEOUT);
    assert_eq!(poll_count.load(Ordering::SeqCst), 5);
    thread::sleep(BACKPRESSURE_SETTLE);
    let worker_stall_before_ticks = poll_count.load(Ordering::SeqCst);
    assert_eq!(
        worker_stall_before_ticks, 5,
        "宿主未 tick 时容量 4 的完成通道必须让生产端停在第五次轮询"
    );
    let peak_rss_at_worker_backpressure = peak_rss_bytes();

    let processed = host.dispatch_pending();
    let first_events = host.take_ui_events();
    if processed == 0 {
        thread::sleep(HOST_IDLE_WAIT);
    }
    let mut added_ids = Vec::with_capacity(batch_count);
    inspect_host_events(first_events, &mut added_ids);

    let saturation_deadline = Instant::now() + TEST_TIMEOUT;
    while poll_count.load(Ordering::SeqCst) < 8 {
        assert!(
            Instant::now() < saturation_deadline,
            "等待队列饱和背压窗口超时"
        );
        thread::sleep(Duration::from_millis(5));
    }
    // backpressure_cap 记录饱和窗口内观察端口的累计轮询计数，不是实时队列占用；
    // 该端到端窗口主要验证 worker 容量与稳定窗口，actor 输入预算与宿主单槽重试由确定性用例单独覆盖
    let mut backpressure_cap = poll_count.load(Ordering::SeqCst);
    let mut stable_since = Instant::now();
    while stable_since.elapsed() < BACKPRESSURE_SETTLE {
        thread::sleep(Duration::from_millis(5));
        let current = poll_count.load(Ordering::SeqCst);
        if current != backpressure_cap {
            backpressure_cap = current;
            stable_since = Instant::now();
        }
        assert!(
            current <= 9,
            "在途与排队观察对象超过 worker 4、宿主 1、actor 2、处理中 1 与阻塞发送 1 的上界，实际为 {current}"
        );
    }
    assert!(
        (8..=9).contains(&backpressure_cap),
        "持续背压饱和窗口的累计轮询计数应落在 8 到 9 之间，实际为 {backpressure_cap}；该计数是宿主暂停 tick 期间的累计轮询次数，不是实时队列占用"
    );
    assert_eq!(
        host.history_revision(),
        0,
        "等待队列饱和期间宿主尚未 tick，不应应用提交"
    );
    let peak_rss_at_queue_saturation = peak_rss_bytes();

    // 饱和等待窗口故意不调用宿主 tick，心跳监测只覆盖恢复持续 tick 后的宿主响应
    let mut monitor = HostMonitor::start();
    let mut last_history_revision = host.history_revision();
    let mut last_projection_revision = host.projection_revision();
    let mut last_applied_search_revision =
        host.applied_search().map_or(0, |applied| applied.revision);
    let mut applied_search_advances = 0;
    let capture_deadline = Instant::now() + WORKLOAD_TIMEOUT;
    loop {
        let (_, events) = monitor.tick(&mut host);
        inspect_host_events(events, &mut added_ids);
        assert_revision_monotonicity(
            &host,
            &mut last_history_revision,
            &mut last_projection_revision,
            &mut last_applied_search_revision,
            &mut applied_search_advances,
        );
        let caught_up = host.history_revision() == batch_count as u64
            && added_ids.len() == batch_count
            && host.applied_search().is_some_and(|applied| {
                applied.revision == host.history_revision() && applied.query.text == NO_MATCH_QUERY
            });
        if caught_up {
            break;
        }
        assert!(
            Instant::now() < capture_deadline,
            "等待持续 16 MiB 捕获完成超时，当前历史修订号 {}，已收到 {} 条",
            host.history_revision(),
            added_ids.len()
        );
    }
    let peak_rss_after_commits = peak_rss_bytes();
    assert_eq!(host.history_revision(), batch_count as u64);
    assert_eq!(
        added_ids,
        ((BACKGROUND_RECORD_COUNT as i64 + 1)
            ..=(BACKGROUND_RECORD_COUNT as i64 + batch_count as i64))
            .collect::<Vec<_>>(),
        "全部批次必须按序无丢失提交"
    );
    assert_eq!(
        host.applied_search()
            .expect("最终无命中搜索必须已应用")
            .revision,
        batch_count as u64
    );
    let final_search = host.applied_search().expect("最终搜索必须存在");
    assert_eq!(
        host.current_query_id(),
        Some(final_search.query_id),
        "最终收敛搜索的查询标识必须与当前查询一致"
    );

    let mut verified_search_queries = 0u64;
    for batch in 1..=batch_count {
        let token = batch_token(batch);
        host.dispatch_input(ShellInput::TextInput(token.clone()))
            .expect("设置逐批验证搜索词应成功");
        let search_deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            let (_, events) = monitor.tick(&mut host);
            inspect_host_events(events, &mut added_ids);
            assert_revision_monotonicity(
                &host,
                &mut last_history_revision,
                &mut last_projection_revision,
                &mut last_applied_search_revision,
                &mut applied_search_advances,
            );
            if host.applied_search().is_some_and(|applied| {
                applied.query.text == token
                    && applied.revision == host.history_revision()
                    && applied.page.total == 1
            }) {
                break;
            }
            assert!(
                Instant::now() < search_deadline,
                "等待第 {batch} 批唯一搜索完成超时"
            );
        }
        let applied = host.applied_search().expect("唯一搜索结果必须存在");
        assert_eq!(applied.revision, host.history_revision());
        assert_eq!(host.current_query_id(), Some(applied.query_id));
        assert_eq!(applied.page.items.len(), 1);
        let record = &applied.page.items[0];
        let prefix = batch_prefix(batch);
        assert_eq!(
            record.id,
            BACKGROUND_RECORD_COUNT as i64 + batch as i64,
            "第 {batch} 批搜索结果必须位于 10,000 条背景之后"
        );
        assert_eq!(
            record.plain_text.as_deref().map(str::len),
            Some(OBJECT_BYTES),
            "第 {batch} 批搜索结果必须保留完整 16 MiB 正文"
        );
        assert!(
            record
                .plain_text
                .as_deref()
                .is_some_and(|text| text.starts_with(&prefix)),
            "第 {batch} 批搜索结果前缀必须与生产批次一致"
        );
        assert_eq!(record.preview, expected_preview(&prefix));
        verified_search_queries = verified_search_queries.saturating_add(1);
    }
    assert_eq!(added_ids.len(), batch_count, "搜索验证不得重复新增条目");
    assert_eq!(
        verified_search_queries, batch_count as u64,
        "每个搜索验证成功后独立计数必须递增到批次数"
    );

    let summary = monitor.finish();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let final_rss = peak_rss_sample();
    let final_rss_bytes = final_rss.map(|sample| sample.bytes);
    let timestamps = poll_timestamps
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let max_gap_ms = max_poll_gap_ms(&timestamps);
    let final_history_revision = host.history_revision();
    let final_applied_search_revision = host.applied_search().map_or(0, |applied| applied.revision);
    host.request_shutdown();
    drop(host);

    println!("benchmark.backpressure.worker.status=completed");
    println!("benchmark.backpressure.worker.batches={batch_count}");
    println!("benchmark.backpressure.worker.object_bytes={OBJECT_BYTES}");
    println!("benchmark.backpressure.worker.background_records={background_record_count}");
    println!(
        "benchmark.backpressure.worker.worker_event_capacity={CLIPBOARD_WORKER_EVENT_CAPACITY}"
    );
    println!(
        "benchmark.backpressure.worker.actor_capture_queue_budget_bytes={CAPTURE_STORAGE_ACTOR_CAPTURE_QUEUE_BYTES}"
    );
    println!(
        "benchmark.backpressure.worker.actor_output_capacity={CAPTURE_STORAGE_ACTOR_OUTPUT_CAPACITY}"
    );
    println!("benchmark.backpressure.worker.backpressure_cap={backpressure_cap}");
    println!(
        "benchmark.backpressure.worker.backpressure_cap_note=saturation_window_cumulative_poll_count_not_live_queue_occupancy"
    );
    println!("benchmark.backpressure.worker.worker_stall_before_ticks={worker_stall_before_ticks}");
    println!("benchmark.backpressure.worker.observer_max_poll_gap_ms={max_gap_ms:.3}");
    println!("benchmark.backpressure.worker.elapsed_ms={elapsed_ms:.3}");
    if let Some(sample) = final_rss {
        println!("benchmark.backpressure.worker.peak_rss_raw={}", sample.raw);
        println!(
            "benchmark.backpressure.worker.peak_rss_raw_unit={}",
            sample.raw_unit
        );
        println!(
            "benchmark.backpressure.worker.peak_rss_bytes={}",
            sample.bytes
        );
        println!(
            "benchmark.backpressure.worker.peak_rss_mib={:.3}",
            sample.bytes as f64 / (1024.0 * 1024.0)
        );
    } else {
        println!("benchmark.backpressure.worker.peak_rss_raw=unavailable");
        println!("benchmark.backpressure.worker.peak_rss_raw_unit=unavailable");
        println!("benchmark.backpressure.worker.peak_rss_bytes=unavailable");
        println!("benchmark.backpressure.worker.peak_rss_mib=unavailable");
    }
    println!(
        "benchmark.backpressure.worker.peak_rss_initial_bytes={}",
        format_optional_rss_bytes(initial_rss.map(|sample| sample.bytes))
    );
    println!(
        "benchmark.backpressure.worker.peak_rss_at_background_ready_bytes={}",
        format_optional_rss_bytes(peak_rss_at_background_ready)
    );
    println!(
        "benchmark.backpressure.worker.peak_rss_at_worker_backpressure_bytes={}",
        format_optional_rss_bytes(peak_rss_at_worker_backpressure)
    );
    println!(
        "benchmark.backpressure.worker.peak_rss_at_queue_saturation_bytes={}",
        format_optional_rss_bytes(peak_rss_at_queue_saturation)
    );
    println!(
        "benchmark.backpressure.worker.peak_rss_after_commits_bytes={}",
        format_optional_rss_bytes(peak_rss_after_commits)
    );
    println!(
        "benchmark.backpressure.worker.peak_rss_final_bytes={}",
        format_optional_rss_bytes(final_rss_bytes)
    );
    println!(
        "benchmark.backpressure.worker.ui_tick_count={}",
        summary.tick_count
    );
    println!(
        "benchmark.backpressure.worker.ui_tick_p50_ms={:.3}",
        summary.tick_p50_ms
    );
    println!(
        "benchmark.backpressure.worker.ui_tick_p95_ms={:.3}",
        summary.tick_p95_ms
    );
    println!(
        "benchmark.backpressure.worker.ui_tick_max_ms={:.3}",
        summary.tick_max_ms
    );
    println!(
        "benchmark.backpressure.worker.heartbeat_count={}",
        summary.heartbeat_count
    );
    println!(
        "benchmark.backpressure.worker.heartbeat_p50_ms={:.3}",
        summary.heartbeat_p50_ms
    );
    println!(
        "benchmark.backpressure.worker.heartbeat_p95_ms={:.3}",
        summary.heartbeat_p95_ms
    );
    println!(
        "benchmark.backpressure.worker.heartbeat_max_ms={:.3}",
        summary.heartbeat_max_ms
    );
    println!(
        "benchmark.backpressure.worker.heartbeat_unaccounted={}",
        summary.heartbeat_unaccounted
    );
    println!("benchmark.backpressure.worker.final_history_revision={final_history_revision}");
    println!(
        "benchmark.backpressure.worker.applied_search_revision={final_applied_search_revision}"
    );
    println!("benchmark.backpressure.worker.applied_search_advances={applied_search_advances}");
    println!(
        "benchmark.backpressure.worker.delivered_records={}",
        added_ids.len()
    );
    println!("benchmark.backpressure.worker.verified_search_queries={verified_search_queries}");
}

/// 从子进程输出中读取必需的文本字段
///
/// @param stdout 子进程标准输出
/// @param name 指标字段名
/// @return 字段文本
/// @throws 字段缺失或为空时 panic
fn required_metric<'a>(stdout: &'a str, name: &str) -> &'a str {
    let prefix = format!("benchmark.backpressure.worker.{name}=");
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| panic!("子进程缺少指标 {name}\nstdout:\n{}", truncate_log(stdout)))
}

/// 从子进程输出中读取必需的浮点字段
///
/// @param stdout 子进程标准输出
/// @param name 指标字段名
/// @return 解析后的浮点数
/// @throws 字段缺失或不是合法浮点数时 panic
fn required_f64(stdout: &str, name: &str) -> f64 {
    required_metric(stdout, name)
        .parse::<f64>()
        .unwrap_or_else(|error| panic!("解析指标 {name} 失败：{error}"))
}

/// 从子进程输出中读取必需的无符号整数字段
///
/// @param stdout 子进程标准输出
/// @param name 指标字段名
/// @return 解析后的无符号整数
/// @throws 字段缺失或不是合法整数时 panic
fn required_u64(stdout: &str, name: &str) -> u64 {
    required_metric(stdout, name)
        .parse::<u64>()
        .unwrap_or_else(|error| panic!("解析指标 {name} 失败：{error}"))
}

/// 从子进程输出中读取可选的无符号整数字段
///
/// @param stdout 子进程标准输出
/// @param name 指标字段名
/// @return 字段为 `unavailable` 时返回 `None`，否则返回解析后的无符号整数
/// @throws 字段缺失或不是合法整数时 panic
fn optional_u64(stdout: &str, name: &str) -> Option<u64> {
    let value = required_metric(stdout, name);
    if value == "unavailable" {
        return None;
    }
    Some(
        value
            .parse::<u64>()
            .unwrap_or_else(|error| panic!("解析指标 {name} 失败：{error}")),
    )
}

/// 从子进程输出中读取可选的浮点字段
///
/// @param stdout 子进程标准输出
/// @param name 指标字段名
/// @return 字段为 `unavailable` 时返回 `None`，否则返回解析后的浮点数
/// @throws 字段缺失或不是合法浮点数时 panic
fn optional_f64(stdout: &str, name: &str) -> Option<f64> {
    let value = required_metric(stdout, name);
    if value == "unavailable" {
        return None;
    }
    Some(
        value
            .parse::<f64>()
            .unwrap_or_else(|error| panic!("解析指标 {name} 失败：{error}")),
    )
}

/// 启动子进程并在有界时间内回收其输出
///
/// 超时后终止子进程并回收已产生的脱敏日志，避免父测试永久挂起
///
/// @param command 已配置好参数与环境变量的子进程命令
/// @param timeout 允许子进程运行的最长耗时
/// @return 子进程退出状态与标准输出、标准错误
/// @throws 子进程无法启动、等待失败或超时回收失败时 panic
fn run_command_with_timeout(mut command: Command, timeout: Duration) -> std::process::Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().expect("启动持续背压基准子进程失败");
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let output = child
                        .wait_with_output()
                        .expect("回收超时持续背压基准子进程输出失败");
                    panic!(
                        "持续背压基准子进程超时（超过 {} 秒）\nstdout:\n{}\nstderr:\n{}",
                        timeout.as_secs(),
                        truncate_log(&String::from_utf8_lossy(&output.stdout)),
                        truncate_log(&String::from_utf8_lossy(&output.stderr))
                    );
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                let _ = child.kill();
                panic!("等待持续背压基准子进程失败：{error}");
            }
        }
    }
    child
        .wait_with_output()
        .expect("回收持续背压基准子进程输出失败")
}

/// 在独立子进程中运行持续 16 MiB 背压与 RSS 基准
///
/// @throws 子进程失败、指标缺失或完整性断言失败时 panic
#[test]
fn async_host_sustained_backpressure_benchmark() {
    let build_profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let rustc_version = current_rustc_version();
    let batch_count = batch_count_from_env();
    println!("benchmark.backpressure.build_profile={build_profile}");
    println!("benchmark.backpressure.rustc={rustc_version}");
    println!(
        "benchmark.backpressure.platform={}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("benchmark.backpressure.batches={batch_count}");
    println!("benchmark.backpressure.object_bytes={OBJECT_BYTES}");
    println!("benchmark.backpressure.background_records={BACKGROUND_RECORD_COUNT}");
    if cfg!(debug_assertions) {
        println!("benchmark.backpressure.status=skipped");
        println!("benchmark.backpressure.skipped_reason=release_build_required");
        return;
    }

    let workspace = BenchmarkWorkspace::new();
    let template_base = prepare_template_sqlite(&workspace);
    let history_base = workspace.root().join("history");
    copy_sqlite_database(&template_base, &history_base);
    let executable = std::env::current_exe().expect("读取当前测试可执行文件失败");
    let mut command = Command::new(executable);
    command
        .args(["--exact", "async_host_backpressure_worker", "--nocapture"])
        .env(WORKER_MODE_ENV, "run")
        .env(WORKER_HISTORY_ENV, &history_base)
        .env(WORKER_BATCHES_ENV, batch_count.to_string());
    let output = run_command_with_timeout(command, WORKLOAD_TIMEOUT + TEST_TIMEOUT);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success()
        || !stdout.contains("benchmark.backpressure.worker.status=completed")
    {
        panic!(
            "持续背压基准子进程失败：status={:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            truncate_log(&stdout),
            truncate_log(&stderr)
        );
    }

    let backpressure_cap = required_u64(&stdout, "backpressure_cap");
    let worker_stall_before_ticks = required_u64(&stdout, "worker_stall_before_ticks");
    let elapsed_ms = required_f64(&stdout, "elapsed_ms");
    let observer_max_poll_gap_ms = required_f64(&stdout, "observer_max_poll_gap_ms");
    let peak_rss_bytes = optional_u64(&stdout, "peak_rss_bytes");
    let peak_rss_mib = optional_f64(&stdout, "peak_rss_mib");
    let peak_rss_raw = required_metric(&stdout, "peak_rss_raw");
    let peak_rss_raw_unit = required_metric(&stdout, "peak_rss_raw_unit");
    let peak_rss_at_worker_backpressure_bytes =
        optional_u64(&stdout, "peak_rss_at_worker_backpressure_bytes");
    let peak_rss_initial_bytes = optional_u64(&stdout, "peak_rss_initial_bytes");
    let peak_rss_at_background_ready_bytes =
        optional_u64(&stdout, "peak_rss_at_background_ready_bytes");
    let peak_rss_at_queue_saturation_bytes =
        optional_u64(&stdout, "peak_rss_at_queue_saturation_bytes");
    let peak_rss_after_commits_bytes = optional_u64(&stdout, "peak_rss_after_commits_bytes");
    let ui_tick_count = required_u64(&stdout, "ui_tick_count");
    let ui_tick_p50_ms = required_f64(&stdout, "ui_tick_p50_ms");
    let ui_tick_p95_ms = required_f64(&stdout, "ui_tick_p95_ms");
    let ui_tick_max_ms = required_f64(&stdout, "ui_tick_max_ms");
    let heartbeat_count = required_u64(&stdout, "heartbeat_count");
    let heartbeat_p50_ms = required_f64(&stdout, "heartbeat_p50_ms");
    let heartbeat_p95_ms = required_f64(&stdout, "heartbeat_p95_ms");
    let heartbeat_max_ms = required_f64(&stdout, "heartbeat_max_ms");
    let heartbeat_unaccounted = required_u64(&stdout, "heartbeat_unaccounted");
    let final_history_revision = required_u64(&stdout, "final_history_revision");
    let applied_search_revision = required_u64(&stdout, "applied_search_revision");
    let delivered_records = required_u64(&stdout, "delivered_records");
    let verified_search_queries = required_u64(&stdout, "verified_search_queries");
    let background_records = required_u64(&stdout, "background_records");

    assert!((8..=9).contains(&backpressure_cap));
    assert_eq!(worker_stall_before_ticks, 5);
    assert_eq!(background_records, BACKGROUND_RECORD_COUNT as u64);
    assert_eq!(final_history_revision, batch_count as u64);
    assert_eq!(applied_search_revision, batch_count as u64);
    assert_eq!(delivered_records, batch_count as u64);
    assert_eq!(verified_search_queries, batch_count as u64);
    assert!(ui_tick_count > 0);
    assert!(heartbeat_count > 0);
    #[cfg(target_os = "macos")]
    {
        assert!(
            peak_rss_bytes.is_some_and(|bytes| bytes > 0),
            "getrusage 峰值 RSS 必须可读"
        );
        assert!(
            peak_rss_mib.is_some_and(|mib| mib > 0.0),
            "getrusage 峰值 RSS MiB 必须可读"
        );
        assert!(
            peak_rss_initial_bytes.is_some_and(|bytes| bytes > 0),
            "初始峰值 RSS 必须可读"
        );
        assert!(
            peak_rss_at_worker_backpressure_bytes.is_some_and(|bytes| bytes > 0),
            "worker 背压阶段峰值 RSS 必须可读"
        );
        assert!(
            peak_rss_at_background_ready_bytes.is_some_and(|bytes| bytes > 0),
            "10,000 条背景就绪阶段峰值 RSS 必须可读"
        );
        assert!(
            peak_rss_at_queue_saturation_bytes.is_some_and(|bytes| bytes > 0),
            "队列饱和阶段峰值 RSS 必须可读"
        );
        assert!(
            peak_rss_after_commits_bytes.is_some_and(|bytes| bytes > 0),
            "提交完成阶段峰值 RSS 必须可读"
        );
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert_eq!(peak_rss_bytes, None);
        assert_eq!(peak_rss_mib, None);
        assert_eq!(peak_rss_initial_bytes, None);
        assert_eq!(peak_rss_at_worker_backpressure_bytes, None);
        assert_eq!(peak_rss_at_background_ready_bytes, None);
        assert_eq!(peak_rss_at_queue_saturation_bytes, None);
        assert_eq!(peak_rss_after_commits_bytes, None);
    }

    println!("benchmark.backpressure.status=completed");
    println!("benchmark.backpressure.worker_status=completed");
    println!("benchmark.backpressure.samples=1");
    println!("benchmark.backpressure.background_records={background_records}");
    println!("benchmark.backpressure.backpressure_cap={backpressure_cap}");
    println!(
        "benchmark.backpressure.backpressure_cap_note=saturation_window_cumulative_poll_count_not_live_queue_occupancy"
    );
    println!("benchmark.backpressure.worker_stall_before_ticks={worker_stall_before_ticks}");
    println!("benchmark.backpressure.observer_max_poll_gap_ms={observer_max_poll_gap_ms:.3}");
    println!("benchmark.backpressure.elapsed_ms={elapsed_ms:.3}");
    println!("benchmark.backpressure.peak_rss_raw={peak_rss_raw}");
    println!("benchmark.backpressure.peak_rss_raw_unit={peak_rss_raw_unit}");
    println!(
        "benchmark.backpressure.peak_rss_bytes={}",
        format_optional_rss_bytes(peak_rss_bytes)
    );
    println!(
        "benchmark.backpressure.peak_rss_mib={}",
        peak_rss_mib.map_or_else(|| "unavailable".to_owned(), |mib| format!("{mib:.3}"))
    );
    println!(
        "benchmark.backpressure.peak_rss_initial_bytes={}",
        format_optional_rss_bytes(peak_rss_initial_bytes)
    );
    println!(
        "benchmark.backpressure.peak_rss_at_background_ready_bytes={}",
        format_optional_rss_bytes(peak_rss_at_background_ready_bytes)
    );
    println!(
        "benchmark.backpressure.peak_rss_at_worker_backpressure_bytes={}",
        format_optional_rss_bytes(peak_rss_at_worker_backpressure_bytes)
    );
    println!(
        "benchmark.backpressure.peak_rss_at_queue_saturation_bytes={}",
        format_optional_rss_bytes(peak_rss_at_queue_saturation_bytes)
    );
    println!(
        "benchmark.backpressure.peak_rss_after_commits_bytes={}",
        format_optional_rss_bytes(peak_rss_after_commits_bytes)
    );
    println!("benchmark.backpressure.ui_tick_count={ui_tick_count}");
    println!("benchmark.backpressure.ui_tick_p50_ms={ui_tick_p50_ms:.3}");
    println!("benchmark.backpressure.ui_tick_p95_ms={ui_tick_p95_ms:.3}");
    println!("benchmark.backpressure.ui_tick_max_ms={ui_tick_max_ms:.3}");
    println!("benchmark.backpressure.heartbeat_count={heartbeat_count}");
    println!("benchmark.backpressure.heartbeat_p50_ms={heartbeat_p50_ms:.3}");
    println!("benchmark.backpressure.heartbeat_p95_ms={heartbeat_p95_ms:.3}");
    println!("benchmark.backpressure.heartbeat_max_ms={heartbeat_max_ms:.3}");
    println!("benchmark.backpressure.heartbeat_unaccounted={heartbeat_unaccounted}");
    println!("benchmark.backpressure.final_history_revision={final_history_revision}");
    println!("benchmark.backpressure.applied_search_revision={applied_search_revision}");
    println!("benchmark.backpressure.delivered_records={delivered_records}");
    println!("benchmark.backpressure.verified_search_queries={verified_search_queries}");

    let workspace_root = workspace.root().to_path_buf();
    drop(workspace);
    assert!(!workspace_root.exists(), "基准临时目录必须在结束时清理");
    println!("benchmark.backpressure.cleanup=ok");
}

/// 在独立子进程中执行持续背压与 RSS 基准
///
/// 未设置工作模式环境变量时直接返回，供普通测试运行跳过
///
/// @throws 工作模式未知、历史路径缺失或基准执行失败时 panic
#[test]
fn async_host_backpressure_worker() {
    let Some(mode) = std::env::var_os(WORKER_MODE_ENV) else {
        return;
    };
    assert_eq!(
        mode.to_string_lossy(),
        "run",
        "未知的持续背压基准子进程模式"
    );
    let history_base =
        PathBuf::from(std::env::var_os(WORKER_HISTORY_ENV).expect("子进程缺少历史基路径环境变量"));
    let batch_count = batch_count_from_env();
    run_sustained_backpressure_worker(&history_base, batch_count);
}
