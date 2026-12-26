//! 完整捕获链路的确定性性能基准
//!
//! 该文件驱动真实 ApplicationService 与 PersistentHistory 临时 SQLite 历史，在 10,000 条
//! 确定性背景记录和 16 MiB 文本对象下测量摘要命中更新与摘要未命中新增的捕获耗时，并输出
//! 可供脚本解析的样本数、P50、P95、最大值以及构建与宿主环境字段
//!
//! @author LumaClip Contributors
//! @since 2026-12-25

use clipboard_domain::fixtures::generate_records;
use clipboard_domain::{ClipKind, ClipRecord, SensitiveState, UiEvent};
use lumaclip_application::fakes::{FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground};
use lumaclip_application::history::{HistoryClock, PersistentHistory};
use lumaclip_application::{
    ApplicationService, ClipboardObservation, PortError, ThumbnailPort, MAX_CLIPBOARD_OBJECT_BYTES,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 背景历史记录数量
const BACKGROUND_RECORD_COUNT: usize = 10_000;

/// 捕获对象的目标字节数，正好等于单项大小上限
const CAPTURE_OBJECT_BYTES: usize = 16 * 1024 * 1024;

/// 默认捕获样本数
const DEFAULT_SAMPLE_COUNT: usize = 5;

/// 允许的最大捕获样本数
const MAX_SAMPLE_COUNT: usize = 100;

/// 基准使用的固定 Unix 毫秒时间戳
const FIXED_NOW_MS: i64 = 10_000_000;

/// 预览生成允许保留的最大字符数
const PREVIEW_CHAR_LIMIT: usize = 240;

/// 等待后台镜像修复落盘的最长耗时
const MIRROR_REPAIR_TIMEOUT: Duration = Duration::from_secs(30);

/// 模拟 UI 心跳的发送间隔
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(16);

/// 子进程工作模式环境变量名称
const WORKER_MODE_ENV: &str = "LUMACLIP_CAPTURE_WORKER_MODE";

/// 子进程历史基路径环境变量名称
const WORKER_HISTORY_ENV: &str = "LUMACLIP_CAPTURE_WORKER_HISTORY";

/// 子进程样本序号环境变量名称
const WORKER_SAMPLE_ENV: &str = "LUMACLIP_CAPTURE_WORKER_SAMPLE";

/// 同进程内区分基准临时目录的序号
static WORKSPACE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 提供固定时间的历史时钟
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct FixedClock(i64);

impl HistoryClock for FixedClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

/// 只记录调度观察长度的缩略图 fake 端口
///
/// 通用测试 fake 会克隆整个观察结果，用于断言端口入参；基准中记录长度即可验证调度边界，
/// 避免把 16 MiB 正文克隆计入捕获耗时
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Default)]
struct RecordingThumbnail {
    /// 每次缩略图调度收到的纯文本字节长度
    scheduled_plain_text_bytes: Arc<Mutex<Vec<usize>>>,
}

impl ThumbnailPort for RecordingThumbnail {
    /// 记录一次缩略图生成调用
    ///
    /// @param observation 待生成缩略图的观察结果
    /// @return 记录成功时返回成功
    /// @throws PortError 当前记录端口不会返回错误
    fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        self.scheduled_plain_text_bytes
            .lock()
            .expect("缩略图调度记录锁不应失败")
            .push(observation.plain_text().len());
        Ok(())
    }

    /// 记录一次缩略图调度调用
    ///
    /// @param observation 待调度缩略图生成的观察结果
    /// @return 记录成功时返回成功
    /// @throws PortError 当前记录端口不会返回错误
    fn schedule(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        self.generate(observation)
    }
}

/// 管理基准独占临时目录并在析构时可靠清理
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct BenchmarkWorkspace {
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
            "lumaclip-capture-benchmark-{}-{timestamp}-{sequence}",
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

/// 解析本次运行的捕获样本数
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
/// 优先使用脚本传入的环境变量，直接运行测试时回退到调用 `rustc --version`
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
/// 模板初始化属于基准数据准备，不计入捕获样本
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
/// 镜像修复最后写入来源忽略规则文件，因此该文件出现即表示本轮修复完成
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

/// 打开已复制 SQLite 模板的样本历史并组装真实应用服务
///
/// 打开和等待后台镜像修复都属于样本准备，不计入捕获计时
///
/// @param sample_base 样本历史基路径
/// @return 应用服务与记录缩略图调度的 fake 端口
/// @throws 样本历史初始化失败时 panic
fn open_sample_service(sample_base: &Path) -> (ApplicationService, RecordingThumbnail) {
    let history =
        PersistentHistory::open_with_clock(sample_base.to_path_buf(), FixedClock(FIXED_NOW_MS))
            .expect("打开样本历史失败");
    wait_for_mirror_repair(sample_base);
    let thumbnail = RecordingThumbnail::default();
    let service = ApplicationService::new(
        history,
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_thumbnail(thumbnail.clone());
    (service, thumbnail)
}

/// 构造确定性的纯文本捕获负载
///
/// @param prefix 用于区分样本的 ASCII 前缀
/// @param target_bytes 目标字节长度
/// @return 恰好达到目标字节数的普通文本
/// @throws 前缀超过目标长度时 panic
fn build_payload(prefix: &str, target_bytes: usize) -> String {
    const FILLER: &str =
        "lumaclip deterministic capture benchmark payload 0123456789 abcdefghijklmnopqrstuvwxyz ";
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

/// 断言每次捕获恰好调度一次 16 MiB 对象的缩略图任务并清空观测记录
///
/// @param thumbnail 记录缩略图调度的 fake 端口
/// @throws 调度次数或对象长度不符合预期时 panic
fn assert_single_thumbnail_schedule(thumbnail: &RecordingThumbnail) {
    let mut observations = thumbnail
        .scheduled_plain_text_bytes
        .lock()
        .expect("缩略图调度记录锁不应失败");
    assert_eq!(observations.len(), 1, "每次捕获必须调度一次缩略图任务");
    assert_eq!(
        observations[0], CAPTURE_OBJECT_BYTES,
        "缩略图调度必须收到完整的 16 MiB 观察对象"
    );
    observations.clear();
}

/// 生成不包含大对象正文的事件摘要，便于断言失败时输出
///
/// @param events 捕获返回的事件列表
/// @return 只包含事件类型和条目标识的摘要
fn event_summary(events: &[UiEvent]) -> Vec<String> {
    events
        .iter()
        .map(|event| match event {
            UiEvent::ClipboardAdded(record) => format!("ClipboardAdded(id={})", record.id),
            UiEvent::ClipboardUpdated(record) => format!("ClipboardUpdated(id={})", record.id),
            UiEvent::ClipboardDeleted { id } => format!("ClipboardDeleted(id={id})"),
            UiEvent::Error { code, .. } => format!("Error({code})"),
            other => format!("{other:?}"),
        })
        .collect()
}

/// 断言捕获事件中不存在错误事件
///
/// @param events 捕获返回的事件列表
/// @throws 存在错误事件时 panic
fn assert_no_capture_error(events: &[UiEvent]) {
    if let Some(UiEvent::Error { code, message }) = events
        .iter()
        .find(|event| matches!(event, UiEvent::Error { .. }))
    {
        panic!("捕获返回错误 {code}: {message}");
    }
}

/// 从捕获事件中取出新增条目
///
/// @param events 捕获返回的事件列表
/// @return 新增的历史条目
/// @throws 不存在新增事件时 panic
fn added_record(events: &[UiEvent]) -> &ClipRecord {
    assert_no_capture_error(events);
    events
        .iter()
        .find_map(|event| match event {
            UiEvent::ClipboardAdded(record) => Some(record),
            _ => None,
        })
        .unwrap_or_else(|| panic!("预期 ClipboardAdded，实际为 {:?}", event_summary(events)))
}

/// 断言摘要命中场景只返回对应条目的更新事件
///
/// @param events 捕获返回的事件列表
/// @param expected_id 预期的条目标识
/// @param payload 原始 16 MiB 负载
/// @throws 事件类型、条目标识、预览或正文长度不符合预期时 panic
fn assert_updated_record(events: &[UiEvent], expected_id: i64, payload: &str) {
    assert_no_capture_error(events);
    match events {
        [UiEvent::ClipboardUpdated(record)] => {
            assert_eq!(record.id, expected_id, "摘要命中必须更新同一条目");
            assert_eq!(record.preview.chars().count(), PREVIEW_CHAR_LIMIT);
            assert!(payload.starts_with(&record.preview));
            assert_eq!(
                record.plain_text.as_deref().map(str::len),
                Some(CAPTURE_OBJECT_BYTES)
            );
        }
        _ => panic!(
            "摘要命中场景应只返回 ClipboardUpdated，实际为 {:?}",
            event_summary(events)
        ),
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
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    !path.exists()
}

/// 汇总一组样本的 P50、P95、最大值和最小值
///
/// @param samples 捕获或心跳样本，单位为毫秒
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

/// 输出单个场景的样本数、捕获耗时与调用线程心跳等待
///
/// @param scenario 场景名称
/// @param samples 该场景的捕获耗时样本，单位为毫秒
/// @param heartbeats 该场景在同步捕获期间的最大心跳等待样本，单位为毫秒
/// @throws 样本为空或两组样本数量不一致时 panic
fn report_scenario(scenario: &str, samples: &mut [f64], heartbeats: &mut [f64]) {
    assert_eq!(
        samples.len(),
        heartbeats.len(),
        "捕获样本与心跳样本数量必须一致"
    );
    let (p50, p95, max, min) = summarize_samples(samples);
    let (heartbeat_p50, heartbeat_p95, heartbeat_max, heartbeat_min) =
        summarize_samples(heartbeats);
    println!("benchmark.capture.scenario={scenario}");
    println!("benchmark.capture.samples={}", samples.len());
    println!("benchmark.capture.p50_ms={p50:.3}");
    println!("benchmark.capture.p95_ms={p95:.3}");
    println!("benchmark.capture.max_ms={max:.3}");
    println!("benchmark.capture.min_ms={min:.3}");
    println!("benchmark.capture.ui_heartbeat_p50_ms={heartbeat_p50:.3}");
    println!("benchmark.capture.ui_heartbeat_p95_ms={heartbeat_p95:.3}");
    println!("benchmark.capture.ui_heartbeat_max_ms={heartbeat_max:.3}");
    println!("benchmark.capture.ui_heartbeat_min_ms={heartbeat_min:.3}");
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

/// 在调用线程上模拟 UI 心跳并执行同步捕获
///
/// 心跳线程每 16 ms 发送一次时间戳，调用线程执行同步捕获期间无法处理心跳，
/// 捕获结束后计算最大心跳等待时间，用于量化同步捕获对 UI 心跳的阻塞
///
/// @param operation 需要计时的同步捕获操作
/// @return 操作结果、捕获耗时（毫秒）与最大心跳等待（毫秒）
/// @throws 心跳线程启动、就绪或退出失败时 panic
fn run_with_heartbeat<T>(operation: impl FnOnce() -> T) -> (T, f64, f64) {
    let (heartbeat_tx, heartbeat_rx) = mpsc::channel();
    let (start_tx, start_rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop);
    let heartbeat_thread = std::thread::spawn(move || {
        if start_rx.recv().is_err() {
            return;
        }
        let _ = heartbeat_tx.send(Instant::now());
        let _ = ready_tx.send(());
        loop {
            if stop_for_thread.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(HEARTBEAT_INTERVAL);
            if stop_for_thread.load(Ordering::Acquire) {
                break;
            }
            if heartbeat_tx.send(Instant::now()).is_err() {
                break;
            }
        }
    });
    start_tx.send(()).expect("启动心跳线程失败");
    ready_rx.recv().expect("等待心跳线程就绪失败");
    let started = Instant::now();
    let output = operation();
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let finished = Instant::now();
    stop.store(true, Ordering::Release);
    heartbeat_thread.join().expect("心跳线程不应失败");
    let max_heartbeat_ms = heartbeat_rx
        .try_iter()
        .map(|sent_at| finished.saturating_duration_since(sent_at).as_secs_f64() * 1_000.0)
        .fold(0.0_f64, f64::max);
    (output, elapsed_ms, max_heartbeat_ms)
}

/// 启动独立子进程执行单个捕获样本并读取样本耗时与心跳等待
///
/// 每个样本在独立进程中运行，进程退出时终止后台镜像线程，避免跨样本 CPU 与磁盘竞争
///
/// @param mode 子进程工作模式
/// @param history_base 样本历史基路径
/// @param sample 样本序号
/// @return 子进程内测得的捕获耗时与最大心跳等待，单位为毫秒
/// @throws 子进程失败或未输出耗时字段时 panic
fn run_worker_process(mode: &str, history_base: &Path, sample: usize) -> (f64, f64) {
    let executable = std::env::current_exe().expect("读取当前测试可执行文件失败");
    let output = Command::new(executable)
        .args(["--exact", "capture_benchmark_worker", "--nocapture"])
        .env(WORKER_MODE_ENV, mode)
        .env(WORKER_HISTORY_ENV, history_base)
        .env(WORKER_SAMPLE_ENV, sample.to_string())
        .output()
        .expect("启动捕获基准子进程失败");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        panic!(
            "捕获基准子进程失败（模式 {mode}，样本 {sample}）：status={:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            truncate_log(&stdout),
            truncate_log(&stderr)
        );
    }
    let parse_metric = |prefix: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .and_then(|value| value.trim().parse::<f64>().ok())
            .unwrap_or_else(|| {
                panic!(
                    "子进程未输出指标（模式 {mode}，样本 {sample}，字段 {prefix}）\nstdout:\n{}\nstderr:\n{}",
                    truncate_log(&stdout),
                    truncate_log(&stderr)
                )
            })
    };
    let elapsed_ms = parse_metric("benchmark.capture.worker_ms=");
    let heartbeat_ms = parse_metric("benchmark.capture.worker_heartbeat_ms=");
    (elapsed_ms, heartbeat_ms)
}

/// 在子进程中准备包含 16 MiB 对象的更新模板 SQLite
///
/// @param workspace 基准临时工作区
/// @param base_template 10,000 条背景模板基路径
/// @return 已包含 16 MiB 对象的更新模板基路径
/// @throws 子进程准备失败时 panic
fn prepare_update_template(workspace: &BenchmarkWorkspace, base_template: &Path) -> PathBuf {
    let prepare_dir = workspace.root().join("prepare-update");
    let prepare_base = prepare_dir.join("history");
    copy_sqlite_database(base_template, &prepare_base);
    let output = Command::new(std::env::current_exe().expect("读取当前测试可执行文件失败"))
        .args(["--exact", "capture_benchmark_worker", "--nocapture"])
        .env(WORKER_MODE_ENV, "prepare_update")
        .env(WORKER_HISTORY_ENV, &prepare_base)
        .env(WORKER_SAMPLE_ENV, "0")
        .output()
        .expect("启动更新模板准备子进程失败");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() || !stdout.contains("benchmark.capture.worker.status=prepared") {
        panic!(
            "更新模板准备子进程失败：status={:?}\nstdout:\n{}\nstderr:\n{}",
            output.status.code(),
            truncate_log(&stdout),
            truncate_log(&stderr)
        );
    }
    let update_template = workspace.root().join("update-template");
    copy_sqlite_database(&prepare_base, &update_template);
    let _ = remove_directory_with_retries(&prepare_dir);
    update_template
}

/// 运行摘要命中更新场景
///
/// 每个样本都从包含 16 MiB 等价对象的更新模板复制独立历史，再在独立子进程中捕获相同内容，
/// 覆盖摘要命中、精确比较、预览生成、SQLite 权威提交与缩略图调度
///
/// @param workspace 基准临时工作区
/// @param update_template 更新模板基路径
/// @param sample_count 样本数量
/// @return 按样本顺序排列的捕获耗时与最大心跳等待，单位为毫秒
/// @throws 子进程执行失败时 panic
fn run_update_scenario(
    workspace: &BenchmarkWorkspace,
    update_template: &Path,
    sample_count: usize,
) -> (Vec<f64>, Vec<f64>) {
    let mut samples = Vec::with_capacity(sample_count);
    let mut heartbeats = Vec::with_capacity(sample_count);
    for sample in 1..=sample_count {
        let sample_dir = workspace.root().join(format!("capture-update-{sample}"));
        let sample_base = sample_dir.join("history");
        copy_sqlite_database(update_template, &sample_base);
        let (elapsed_ms, heartbeat_ms) = run_worker_process("update", &sample_base, sample);
        println!("benchmark.capture.raw_ms.capture_16mib_update.{sample}={elapsed_ms:.3}");
        println!(
            "benchmark.capture.raw_ui_heartbeat_ms.capture_16mib_update.{sample}={heartbeat_ms:.3}"
        );
        samples.push(elapsed_ms);
        heartbeats.push(heartbeat_ms);
        let _ = remove_directory_with_retries(&sample_dir);
    }
    (samples, heartbeats)
}

/// 运行摘要未命中新增场景
///
/// 每个样本都从 10,000 条背景模板复制独立历史，再在独立子进程中捕获内容互不相同的 16 MiB
/// 文本对象，覆盖摘要未命中、预览生成、SQLite 权威提交与缩略图调度
///
/// @param workspace 基准临时工作区
/// @param base_template 10,000 条背景模板基路径
/// @param sample_count 样本数量
/// @return 按样本顺序排列的捕获耗时与最大心跳等待，单位为毫秒
/// @throws 子进程执行失败时 panic
fn run_insert_scenario(
    workspace: &BenchmarkWorkspace,
    base_template: &Path,
    sample_count: usize,
) -> (Vec<f64>, Vec<f64>) {
    let mut samples = Vec::with_capacity(sample_count);
    let mut heartbeats = Vec::with_capacity(sample_count);
    for sample in 1..=sample_count {
        let sample_dir = workspace.root().join(format!("capture-insert-{sample}"));
        let sample_base = sample_dir.join("history");
        copy_sqlite_database(base_template, &sample_base);
        let (elapsed_ms, heartbeat_ms) = run_worker_process("insert", &sample_base, sample);
        println!("benchmark.capture.raw_ms.capture_16mib_insert.{sample}={elapsed_ms:.3}");
        println!(
            "benchmark.capture.raw_ui_heartbeat_ms.capture_16mib_insert.{sample}={heartbeat_ms:.3}"
        );
        samples.push(elapsed_ms);
        heartbeats.push(heartbeat_ms);
        let _ = remove_directory_with_retries(&sample_dir);
    }
    (samples, heartbeats)
}

/// 运行完整捕获链路基准并输出结构化指标
///
/// debug 构建只输出跳过状态，release 构建执行 10,000 条背景与 16 MiB 文本对象的完整基准
///
/// @throws 基准执行或清理失败时 panic
#[test]
fn complete_capture_chain_benchmark() {
    let build_profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let rustc_version = current_rustc_version();
    println!("benchmark.capture.build_profile={build_profile}");
    println!("benchmark.capture.rustc={rustc_version}");
    println!(
        "benchmark.capture.platform={}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    println!("benchmark.capture.background_records={BACKGROUND_RECORD_COUNT}");
    println!("benchmark.capture.object_bytes={CAPTURE_OBJECT_BYTES}");
    println!(
        "benchmark.capture.heartbeat_interval_ms={}",
        HEARTBEAT_INTERVAL.as_millis()
    );
    if cfg!(debug_assertions) {
        println!("benchmark.capture.status=skipped");
        println!("benchmark.capture.skipped_reason=release_build_required");
        return;
    }

    let sample_count = sample_count_from_env();
    assert_eq!(
        CAPTURE_OBJECT_BYTES, MAX_CLIPBOARD_OBJECT_BYTES,
        "基准对象必须正好落在单项大小上限内"
    );
    println!("benchmark.capture.requested_samples={sample_count}");

    let total_started = Instant::now();
    let workspace = BenchmarkWorkspace::new();
    let base_template = prepare_template_sqlite(&workspace);
    let update_template = prepare_update_template(&workspace, &base_template);
    let (mut update_samples, mut update_heartbeats) =
        run_update_scenario(&workspace, &update_template, sample_count);
    let (mut insert_samples, mut insert_heartbeats) =
        run_insert_scenario(&workspace, &base_template, sample_count);
    println!(
        "benchmark.capture.total_ms={:.3}",
        total_started.elapsed().as_secs_f64() * 1_000.0
    );

    report_scenario(
        "capture_16mib_update",
        &mut update_samples,
        &mut update_heartbeats,
    );
    report_scenario(
        "capture_16mib_insert",
        &mut insert_samples,
        &mut insert_heartbeats,
    );

    let workspace_root = workspace.root().to_path_buf();
    drop(workspace);
    assert!(!workspace_root.exists(), "基准临时目录必须在结束时清理");
    println!("benchmark.capture.cleanup=ok");
    println!("benchmark.capture.status=completed");
}

/// 在独立子进程中执行单次捕获样本或准备更新模板
///
/// 未设置工作模式环境变量时直接返回，供普通测试运行跳过
///
/// @throws 工作模式未知或捕获事件不符合预期时 panic
#[test]
fn capture_benchmark_worker() {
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
    match mode.as_str() {
        "prepare_update" => {
            let (mut service, thumbnail) = open_sample_service(&history_base);
            let payload = build_payload("lumaclip capture update payload ", CAPTURE_OBJECT_BYTES);
            let observation = ClipboardObservation::new(payload.clone(), None, FIXED_NOW_MS);
            let events = service.capture(observation);
            let record = added_record(&events);
            assert_eq!(
                record.id,
                BACKGROUND_RECORD_COUNT as i64 + 1,
                "预置的 16 MiB 条目应使用下一个单调标识"
            );
            assert_single_thumbnail_schedule(&thumbnail);
            println!("benchmark.capture.worker.status=prepared");
            std::io::stdout().flush().expect("刷新子进程输出失败");
            std::process::exit(0);
        }
        "update" => {
            let (mut service, thumbnail) = open_sample_service(&history_base);
            let payload = build_payload("lumaclip capture update payload ", CAPTURE_OBJECT_BYTES);
            let observation = ClipboardObservation::new(payload.clone(), None, FIXED_NOW_MS);
            let (events, elapsed_ms, heartbeat_ms) =
                run_with_heartbeat(|| service.capture(observation));
            assert_updated_record(&events, BACKGROUND_RECORD_COUNT as i64 + 1, &payload);
            assert_single_thumbnail_schedule(&thumbnail);
            println!("benchmark.capture.worker_ms={elapsed_ms:.3}");
            println!("benchmark.capture.worker_heartbeat_ms={heartbeat_ms:.3}");
            std::io::stdout().flush().expect("刷新子进程输出失败");
            std::process::exit(0);
        }
        "insert" => {
            let (mut service, thumbnail) = open_sample_service(&history_base);
            let payload = build_payload(
                &format!("lumaclip capture insert payload {sample:02} "),
                CAPTURE_OBJECT_BYTES,
            );
            let observation = ClipboardObservation::new(payload.clone(), None, FIXED_NOW_MS);
            let (events, elapsed_ms, heartbeat_ms) =
                run_with_heartbeat(|| service.capture(observation));
            let record = added_record(&events);
            assert_eq!(
                record.id,
                BACKGROUND_RECORD_COUNT as i64 + 1,
                "摘要未命中新增应使用下一个单调标识"
            );
            assert_eq!(record.preview.chars().count(), PREVIEW_CHAR_LIMIT);
            assert!(payload.starts_with(&record.preview));
            assert_eq!(
                record.plain_text.as_deref().map(str::len),
                Some(CAPTURE_OBJECT_BYTES)
            );
            assert_single_thumbnail_schedule(&thumbnail);
            println!("benchmark.capture.worker_ms={elapsed_ms:.3}");
            println!("benchmark.capture.worker_heartbeat_ms={heartbeat_ms:.3}");
            std::io::stdout().flush().expect("刷新子进程输出失败");
            std::process::exit(0);
        }
        other => panic!("未知的捕获基准子进程模式：{other}"),
    }
}
