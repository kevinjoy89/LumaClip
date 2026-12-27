//! 真实 KWin Wayland 集成测试
//!
//! 该测试在 `kwin_wayland --virtual` 与隔离的 KDE portal 会话中验证 data-control 探测、
//! 多 MIME 剪切板往返、敏感提示排除、清空后重新监听，以及 GlobalShortcuts portal 注册、
//! 触发与首次授权超时边界
//! 真实会话用例默认标记为 ignored，需由专用 CI 脚本在真实 KWin Wayland 会话中显式执行
//!
//! @author LumaClip Contributors
//! @since 2026-12-26

use clipboard_domain::{
    ClipKind, ClipRecord, PasteMode, PinnedFilter, SearchQuery, SensitiveState,
};
use lumaclip_application::fakes::{FakeAutoPaste, FakeClipboard, FakeForeground};
use lumaclip_application::history::PersistentHistory;
use lumaclip_application::wayland::native::WaylandCommandClipboard;
use lumaclip_application::wayland::{
    WaylandCapabilities, WaylandCapabilityTier, WaylandCompositor, WaylandEnvironment,
    WaylandTextCapture, WaylandTextClipboardAdapter,
};
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
use lumaclip_application::CapabilityUnavailableReason;
use lumaclip_application::{
    ApplicationService, CapabilityStatus, ClipboardObservation, ClipboardPort,
    ClipboardRepresentation, ClipboardRepresentations, PlatformCapabilities, StaticCapabilities,
};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
use wl_clipboard_rs::copy as wl_copy;
#[cfg(target_os = "linux")]
use wl_clipboard_rs::paste as wl_paste;

#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
use lumaclip_application::wayland::native::{
    drain_portal_event_stream_failure_count, drain_portal_pressed_event_count,
    WaylandPortalGlobalHotkey,
};
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
use lumaclip_application::GlobalHotkeyPort;

/// 真实会话诊断与等待的默认超时时间
const WAIT_TIMEOUT: Duration = Duration::from_secs(15);

/// 生产 Wayland data-control 采集循环类型别名
type ProductionWaylandCapture = WaylandTextCapture<WaylandCommandClipboard>;

/// Wayland 剪贴板当前 MIME 探测结果
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[cfg(target_os = "linux")]
enum ClipboardMimeProbe {
    /// 当前存在可读的 MIME 类型
    MimeTypes(Vec<String>),
    /// 当前剪贴板为空或没有可用 MIME
    Empty,
    /// 探测失败
    Failed(String),
}

/// 测试结束时尽力清空 Wayland 剪贴板的守卫
///
/// @author LumaClip Contributors
/// @since 2026-12-26
struct ClipboardResetGuard;

impl Drop for ClipboardResetGuard {
    /// 测试退出时清空剪贴板，避免测试文本残留到后续用例
    fn drop(&mut self) {
        let _ = try_clear_clipboard();
    }
}

/// 当前测试独占的临时历史目录守卫
///
/// @author LumaClip Contributors
/// @since 2026-12-26
struct TempHistoryDir {
    /// 临时历史目录路径
    path: PathBuf,
}

impl TempHistoryDir {
    /// 创建当前测试独占的临时历史目录
    ///
    /// @param label 测试场景标签
    /// @return 用于保存临时持久历史的目录守卫
    fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("lumaclip-{label}-{}-{unique}", std::process::id()));
        std::fs::create_dir_all(&path).expect("创建临时历史目录失败");
        Self { path }
    }

    /// 返回临时历史目录路径
    ///
    /// @return 临时历史目录路径
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempHistoryDir {
    /// 测试结束时删除临时历史目录及其中全部文件
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 输出当前真实会话的环境、版本、进程与能力快照诊断
///
/// 该函数只记录实际观测值，不对 compositor 或 portal 版本做硬编码断言
///
/// @return 当前进程的 Wayland 能力快照
fn log_session_diagnostics() -> WaylandCapabilities {
    println!("===== KWin Wayland 会话诊断 =====");
    for name in [
        "HOME",
        "XDG_RUNTIME_DIR",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_DESKTOP",
        "DESKTOP_SESSION",
        "KWIN_COMPOSE",
        "QT_QPA_PLATFORM",
        "DBUS_SESSION_BUS_ADDRESS",
    ] {
        let value = std::env::var(name).unwrap_or_else(|_| "<未设置>".into());
        println!("环境变量 {name}={value}");
    }
    let environment = WaylandEnvironment::from_process();
    println!(
        "识别到的 compositor={:?}（is_wayland={}）",
        WaylandCompositor::detect(&environment),
        environment.is_wayland()
    );
    if let Ok(config_home) = std::env::var("XDG_CONFIG_HOME") {
        let shortcut_config = Path::new(&config_home).join("kglobalshortcutsrc");
        println!(
            "kglobalshortcutsrc={}（存在={}）",
            shortcut_config.display(),
            shortcut_config.exists()
        );
    }
    log_compositor_and_package_versions();
    log_related_processes();
    let capabilities = WaylandCapabilities::from_process();
    println!("WaylandCapabilities={capabilities:#?}");
    capabilities
}

/// 输出 KWin 与 portal 相关软件包的实际安装版本
fn log_compositor_and_package_versions() {
    for program in ["kwin_wayland", "xdg-desktop-portal"] {
        if let Ok(output) = Command::new(program).arg("--version").output() {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let version = stdout
                    .lines()
                    .chain(stderr.lines())
                    .find(|line| !line.trim().is_empty())
                    .unwrap_or("<空>");
                println!("{program} --version: {}", version.trim());
            }
        }
    }
    for package in [
        "kwin-wayland",
        "kwin-common",
        "qt6-wayland",
        "xdg-desktop-portal",
        "xdg-desktop-portal-kde",
        "wl-clipboard",
        "dbus",
        "dbus-bin",
        "libglib2.0-bin",
    ] {
        match Command::new("dpkg-query")
            .args(["-W", "-f=${Version}", package])
            .output()
        {
            Ok(output) if output.status.success() => {
                println!(
                    "dpkg-query {package}={}",
                    String::from_utf8_lossy(&output.stdout).trim()
                );
            }
            Ok(output) => {
                println!(
                    "dpkg-query {package} 查询失败：退出码 {}，stderr={}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                );
            }
            Err(error) => println!("dpkg-query {package} 无法执行：{error}"),
        }
    }
}

/// 输出当前运行中的 KWin 与 portal 进程命令行
fn log_related_processes() {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        println!("无法读取 /proc，跳过 compositor 进程诊断");
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(pid) = file_name
            .to_str()
            .and_then(|value| value.parse::<u32>().ok())
        else {
            continue;
        };
        let comm = match std::fs::read_to_string(entry.path().join("comm")) {
            Ok(comm) => comm.trim().to_owned(),
            Err(_) => continue,
        };
        // Linux 进程名在 comm 中最多保留 15 字节，使用前缀匹配覆盖 portal 进程被截断的名称
        if !comm.contains("kwin") && !comm.contains("xdg-desktop") {
            continue;
        }
        let cmdline = std::fs::read(entry.path().join("cmdline"))
            .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', " "))
            .unwrap_or_default();
        println!("进程 {pid} {comm}：{}", cmdline.trim());
    }
}

/// 断言当前进程处于可识别的 KDE Wayland 会话
///
/// @param capabilities 当前进程的能力快照
fn assert_kde_wayland_session(capabilities: &WaylandCapabilities) {
    let environment = WaylandEnvironment::from_process();
    assert!(environment.is_wayland(), "当前进程不在 Wayland 会话中");
    assert_eq!(
        WaylandCompositor::detect(&environment),
        WaylandCompositor::Kde,
        "当前 Wayland 会话未被识别为 KDE"
    );
    assert_eq!(capabilities.compositor, WaylandCompositor::Kde);
    assert_eq!(capabilities.compositor_status(), Ok(WaylandCompositor::Kde));
    assert_eq!(
        capabilities.data_control,
        CapabilityStatus::Available,
        "WaylandCapabilities::from_process 应将 data-control 报告为可用"
    );
}

/// 构造用于生产适配器写回的纯文本历史条目
///
/// @param plain_text 纯文本正文
/// @return 满足写回适配器入参要求的条目
fn clip_record(plain_text: &str) -> ClipRecord {
    ClipRecord {
        id: 1,
        kind: ClipKind::Text,
        preview: plain_text.to_owned(),
        plain_text: Some(plain_text.to_owned()),
        source_app: None,
        created_at_ms: 1,
        last_used_at_ms: None,
        pinned: false,
        sensitive: SensitiveState::Normal,
    }
}

/// 尝试清空当前 Wayland 常规剪贴板
///
/// @return 清空成功时返回 `Ok(())`
/// @throws String 清空失败或当前平台不是 Linux 时返回错误说明
#[cfg(target_os = "linux")]
fn try_clear_clipboard() -> Result<(), String> {
    wl_copy::clear(wl_copy::ClipboardType::Regular, wl_copy::Seat::All)
        .map_err(|error| error.to_string())
}

/// 非 Linux 构建的清空剪贴板占位
///
/// @return 固定返回仅支持 Linux 的错误
#[cfg(not(target_os = "linux"))]
fn try_clear_clipboard() -> Result<(), String> {
    Err("清空 Wayland 剪贴板仅支持 Linux KWin Wayland 会话".into())
}

/// 清空当前 Wayland 常规剪贴板并断言成功
fn clear_clipboard() {
    try_clear_clipboard().expect("清空 Wayland 剪贴板失败");
}

/// 探测当前 Wayland 常规剪贴板的 MIME 状态
///
/// @return 当前 MIME 列表、空状态或探测失败
#[cfg(target_os = "linux")]
fn probe_clipboard_mime_types() -> ClipboardMimeProbe {
    match wl_paste::get_mime_types_ordered(
        wl_paste::ClipboardType::Regular,
        wl_paste::Seat::Unspecified,
    ) {
        Ok(mime_types) => ClipboardMimeProbe::MimeTypes(mime_types),
        Err(
            wl_paste::Error::ClipboardEmpty
            | wl_paste::Error::NoMimeType
            | wl_paste::Error::NoSeats,
        ) => ClipboardMimeProbe::Empty,
        Err(error) => ClipboardMimeProbe::Failed(error.to_string()),
    }
}

/// 等待 Wayland 剪贴板变为空状态
///
/// @param timeout 等待上限
#[cfg(target_os = "linux")]
fn wait_until_clipboard_empty(timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match probe_clipboard_mime_types() {
            ClipboardMimeProbe::Empty => return,
            ClipboardMimeProbe::MimeTypes(mime_types) => {
                assert!(
                    Instant::now() < deadline,
                    "等待 Wayland 剪贴板清空超时，仍提供 MIME：{mime_types:?}"
                );
            }
            ClipboardMimeProbe::Failed(error) => {
                assert!(
                    Instant::now() < deadline,
                    "等待 Wayland 剪贴板清空时探测失败：{error}"
                );
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// 非 Linux 构建的等待空剪贴板占位
///
/// @param _timeout 等待上限
#[cfg(not(target_os = "linux"))]
fn wait_until_clipboard_empty(_timeout: Duration) {
    panic!("等待 Wayland 剪贴板清空仅支持 Linux KWin Wayland 会话");
}

/// 读取当前 Wayland 剪贴板声明的 MIME 类型列表
///
/// @return 当前可读的 MIME 类型列表
#[cfg(target_os = "linux")]
fn read_clipboard_mime_types() -> Vec<String> {
    match probe_clipboard_mime_types() {
        ClipboardMimeProbe::MimeTypes(mime_types) => mime_types,
        ClipboardMimeProbe::Empty => panic!("Wayland 剪贴板当前为空，无法读取 MIME 列表"),
        ClipboardMimeProbe::Failed(error) => {
            panic!("读取 Wayland 剪贴板 MIME 列表失败：{error}")
        }
    }
}

/// 非 Linux 构建的 MIME 列表读取占位
///
/// @return 固定触发不可用错误
#[cfg(not(target_os = "linux"))]
fn read_clipboard_mime_types() -> Vec<String> {
    panic!("读取 Wayland 剪贴板 MIME 列表仅支持 Linux KWin Wayland 会话");
}

/// 通过 wl-clipboard-rs 发布带密码管理器提示的敏感文本
///
/// @param text 要发布的敏感正文
#[cfg(target_os = "linux")]
fn publish_sensitive_text(text: &str) {
    let mut options = wl_copy::Options::new();
    options.sensitive(true);
    options
        .copy(
            wl_copy::Source::Bytes(text.as_bytes().to_vec().into()),
            wl_copy::MimeType::Text,
        )
        .expect("发布带 x-kde-passwordManagerHint 的 Wayland 剪贴板内容失败");
}

/// 非 Linux 构建的敏感文本发布占位
///
/// @param _text 要发布的敏感正文
#[cfg(not(target_os = "linux"))]
fn publish_sensitive_text(_text: &str) {
    panic!("发布敏感 Wayland 剪贴板内容仅支持 Linux KWin Wayland 会话");
}

/// 创建生产 Wayland 采集循环并确认 data-control watcher 已启动
///
/// @param timeout watcher 启动等待上限
/// @return 已连接当前 KWin 会话的生产采集循环
fn start_production_capture(timeout: Duration) -> ProductionWaylandCapture {
    let mut capture = WaylandTextCapture::new(WaylandCommandClipboard::default());
    let deadline = Instant::now() + timeout;
    loop {
        match capture.next_observation() {
            Ok(None) => return capture,
            Ok(Some(observation)) => {
                panic!("清空剪贴板后不应观察到旧内容：{observation:?}");
            }
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "启动生产 Wayland data-control watcher 失败：{error:?}"
                );
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// 轮询生产 Wayland 采集循环直到观察到期望正文
///
/// @param capture 生产 Wayland 采集循环
/// @param expected_text 期望的纯文本正文
/// @param timeout 等待上限
/// @return 与期望正文匹配的剪切板观察结果
fn wait_for_observation(
    capture: &mut ProductionWaylandCapture,
    expected_text: &str,
    timeout: Duration,
) -> ClipboardObservation {
    let deadline = Instant::now() + timeout;
    let mut last_text: Option<String> = None;
    let mut last_error = None;
    loop {
        match capture.next_observation() {
            Ok(Some(observation)) => {
                if observation.plain_text() == expected_text {
                    return observation;
                }
                last_text = Some(observation.plain_text().to_owned());
            }
            Ok(None) => {}
            Err(error) => last_error = Some(error),
        }
        if Instant::now() >= deadline {
            panic!(
                "等待 Wayland 剪切板变化超时：期望 {expected_text:?}，最后正文 {last_text:?}，最后错误 {last_error:?}"
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// 等待生产采集循环消费一次清空事件并推进序号
///
/// @param capture 生产 Wayland 采集循环
/// @param previous_sequence 清空前的最后变化序号
/// @param timeout 等待上限
fn wait_for_cleared_sequence(
    capture: &mut ProductionWaylandCapture,
    previous_sequence: Option<u64>,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    let mut last_error = None;
    loop {
        match capture.next_observation() {
            Ok(None) => {
                if capture.last_sequence() != previous_sequence && capture.last_sequence().is_some()
                {
                    return;
                }
            }
            Ok(Some(_)) => {}
            Err(error) => last_error = Some(error),
        }
        if Instant::now() >= deadline {
            panic!(
                "等待 Wayland 清空事件超时：清空序号 {previous_sequence:?}，当前序号 {:?}，最后错误 {last_error:?}",
                capture.last_sequence()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// 真实 KWin Wayland data-control 多 MIME 往返与敏感提示回归
#[test]
#[ignore = "需要真实 KWin Wayland 会话"]
fn kwin_virtual_data_control_roundtrip() {
    let capabilities = log_session_diagnostics();
    assert_kde_wayland_session(&capabilities);
    assert_eq!(
        capabilities.tier,
        WaylandCapabilityTier::TierC,
        "from_process 不持有 portal 会话，应保持 Tier C"
    );
    assert!(
        matches!(
            capabilities.global_shortcuts_portal,
            CapabilityStatus::Unavailable { .. }
        ),
        "from_process 未持有 GlobalShortcuts 会话，应报告 portal 降级"
    );
    assert!(!capabilities.is_manual_copy_only());

    let _reset_guard = ClipboardResetGuard;
    clear_clipboard();
    wait_until_clipboard_empty(WAIT_TIMEOUT);
    let mut capture = start_production_capture(WAIT_TIMEOUT);
    let mut writer = WaylandTextClipboardAdapter::new(WaylandCommandClipboard::default());

    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let plain_text = format!("lumaclip-kwin-roundtrip-{}-{unique}", std::process::id());
    let html = format!("<p><strong>{plain_text}</strong> HTML</p>");
    let png_bytes = b"\x89PNG\r\n\x1a\nlumaclip-kwin-virtual-png".to_vec();
    let file_uri = "file:///tmp/lumaclip-kwin-virtual.txt";
    let web_uri = "https://example.invalid/lumaclip-kwin-virtual";
    let representations = ClipboardRepresentations::new([
        ClipboardRepresentation::PlainText(plain_text.clone()),
        ClipboardRepresentation::Html(html.clone()),
        ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: png_bytes.clone(),
        },
        ClipboardRepresentation::File {
            name: "lumaclip-kwin-virtual.txt".into(),
            mime_type: Some("text/plain".into()),
            uri: file_uri.into(),
        },
        ClipboardRepresentation::Uri {
            uri: web_uri.into(),
        },
    ]);
    writer
        .write_representations(
            &clip_record(&plain_text),
            &representations,
            PasteMode::Default,
        )
        .expect("生产 Wayland 写回路径发布多 MIME 失败");

    let observation = wait_for_observation(&mut capture, &plain_text, WAIT_TIMEOUT);
    println!("多 MIME 观察结果：{observation:?}");
    assert_eq!(observation.sensitive, SensitiveState::Normal);
    assert!(observation.representations.iter().any(|value| matches!(
        value,
        ClipboardRepresentation::PlainText(text) if text == &plain_text
    )));
    assert!(observation.representations.iter().any(|value| matches!(
        value,
        ClipboardRepresentation::Html(value) if value == &html
    )));
    assert!(observation.representations.iter().any(|value| matches!(
        value,
        ClipboardRepresentation::Image { mime_type, data }
            if mime_type == "image/png" && data == &png_bytes
    )));
    assert!(observation.representations.iter().any(|value| matches!(
        value,
        ClipboardRepresentation::File { name, uri, .. }
            if name == "lumaclip-kwin-virtual.txt" && uri == file_uri
    )));
    assert!(observation.representations.iter().any(|value| matches!(
        value,
        ClipboardRepresentation::Uri { uri } if uri == web_uri
    )));

    let secret_text = format!("lumaclip-kwin-secret-{}-{unique}", std::process::id());
    publish_sensitive_text(&secret_text);
    let sensitive_mime_types = read_clipboard_mime_types();
    assert!(
        sensitive_mime_types
            .iter()
            .any(|mime_type| mime_type.eq_ignore_ascii_case("x-kde-passwordManagerHint")),
        "Options::sensitive(true) 发布后应声明 x-kde-passwordManagerHint：{sensitive_mime_types:?}"
    );
    let sensitive_observation = wait_for_observation(&mut capture, &secret_text, WAIT_TIMEOUT);
    println!(
        "敏感提示观察结果：sensitive={:?}",
        sensitive_observation.sensitive
    );
    assert_eq!(sensitive_observation.plain_text(), secret_text);
    assert_eq!(
        sensitive_observation.sensitive,
        SensitiveState::Excluded,
        "x-kde-passwordManagerHint 应被生产 watcher 判定为排除"
    );

    let temp_history = TempHistoryDir::new("kwin-sensitive-history");
    let history_path = temp_history.path().join("history.db");
    let mut service = ApplicationService::new(
        PersistentHistory::open(&history_path).expect("打开临时持久历史失败"),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        StaticCapabilities::new(PlatformCapabilities::available()),
    );
    let capture_events = service.capture(sensitive_observation.clone());
    assert!(
        capture_events.is_empty(),
        "敏感提示内容不应产生可持久化历史事件：{capture_events:?}"
    );
    let page = service
        .history_service()
        .search(&SearchQuery {
            text: secret_text.clone(),
            offset: 0,
            limit: 10,
            kind: None,
            pinned_filter: PinnedFilter::All,
        })
        .expect("搜索临时持久历史失败");
    assert_eq!(page.total, 0, "敏感提示内容不应进入持久历史");

    let sequence_before_clear = capture.last_sequence();
    clear_clipboard();
    wait_until_clipboard_empty(WAIT_TIMEOUT);
    wait_for_cleared_sequence(&mut capture, sequence_before_clear, WAIT_TIMEOUT);

    let second_text = format!("lumaclip-kwin-after-clear-{}-{unique}", std::process::id());
    let second_representations = ClipboardRepresentations::from_plain_text(second_text.clone());
    writer
        .write_representations(
            &clip_record(&second_text),
            &second_representations,
            PasteMode::Default,
        )
        .expect("清空后再次通过生产 Wayland 写回路径发布失败");
    let second_observation = wait_for_observation(&mut capture, &second_text, WAIT_TIMEOUT);
    assert_eq!(second_observation.plain_text(), second_text);
    assert_eq!(second_observation.sensitive, SensitiveState::Normal);
}

/// 解析 `getComponent` 返回的 KGlobalAccel 组件对象路径
///
/// @param reply `gdbus call` 的标准输出
/// @return 找到的组件对象路径
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
fn parse_kglobalaccel_component_path(reply: &str) -> Option<String> {
    let start = reply.find("/component/")?;
    let tail = &reply[start..];
    let end = tail
        .find(|character: char| {
            !character.is_ascii_alphanumeric() && character != '/' && character != '_'
        })
        .unwrap_or(tail.len());
    Some(tail[..end].to_owned())
}

/// 调用 gdbus 并断言命令执行成功
///
/// @param arguments 传给 gdbus call 的参数
/// @return gdbus 标准输出去除首尾空白后的文本
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
fn gdbus_call(arguments: &[&str]) -> String {
    let output = Command::new("gdbus")
        .args(["call", "--session"])
        .args(arguments.iter().copied())
        .output()
        .expect("执行 gdbus 失败");
    assert!(
        output.status.success(),
        "gdbus 调用失败：参数={arguments:?}，stderr={}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// 解析 KGlobalAccel 中预置的 LumaClip 组件对象路径
///
/// @return 当前会话中的组件对象路径
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
fn resolve_kglobalaccel_component_path() -> String {
    let reply = gdbus_call(&[
        "--dest",
        "org.kde.kglobalaccel",
        "--object-path",
        "/kglobalaccel",
        "--method",
        "org.kde.KGlobalAccel.getComponent",
        "org.lumaclip.LumaClip",
    ]);
    parse_kglobalaccel_component_path(&reply)
        .unwrap_or_else(|| panic!("无法从 getComponent 返回中解析 KGlobalAccel 组件路径：{reply}"))
}

/// 读取指定 KGlobalAccel 组件的快捷键名称列表
///
/// @param component_path KGlobalAccel 组件对象路径
/// @return gdbus 返回的快捷键名称列表文本
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
fn kglobalaccel_shortcut_names(component_path: &str) -> String {
    gdbus_call(&[
        "--dest",
        "org.kde.kglobalaccel",
        "--object-path",
        component_path,
        "--method",
        "org.kde.kglobalaccel.Component.shortcutNames",
    ])
}

/// 通过 KGlobalAccel D-Bus 方法注入一次快捷键触发
///
/// @param component_path KGlobalAccel 组件对象路径
/// @param shortcut_name 要触发的快捷键名称
/// @return gdbus 标准输出
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
fn invoke_kglobalaccel_shortcut(component_path: &str, shortcut_name: &str) -> String {
    gdbus_call(&[
        "--dest",
        "org.kde.kglobalaccel",
        "--object-path",
        component_path,
        "--method",
        "org.kde.kglobalaccel.Component.invokeShortcut",
        shortcut_name,
    ])
}

/// 轮询 portal Activated 事件计数直到收到事件或超时
///
/// @param timeout 等待上限
/// @return 在超时前累计收到的事件数量
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
fn poll_portal_pressed_events(timeout: Duration) -> usize {
    let deadline = Instant::now() + timeout;
    let mut pressed = 0;
    loop {
        pressed += drain_portal_pressed_event_count();
        if pressed > 0 || Instant::now() >= deadline {
            return pressed;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// 真实 KWin Wayland GlobalShortcuts portal 预授权注册与触发回归
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
#[test]
#[ignore = "需要真实 KWin Wayland 会话"]
fn kwin_virtual_global_shortcuts_authorized() {
    let capabilities = log_session_diagnostics();
    assert_kde_wayland_session(&capabilities);

    let component_path = resolve_kglobalaccel_component_path();
    let shortcut_names = kglobalaccel_shortcut_names(&component_path);
    println!("KGlobalAccel 组件 {component_path} shortcutNames={shortcut_names}");
    assert!(
        shortcut_names.contains("open-history"),
        "预置的 kglobalshortcutsrc 未在 KGlobalAccel 中提供 open-history：{shortcut_names}"
    );

    let _ = drain_portal_pressed_event_count();
    let _ = drain_portal_event_stream_failure_count();

    let mut hotkey = WaylandPortalGlobalHotkey::default();
    let register_result = hotkey.register("Ctrl+Alt+V");
    assert!(
        register_result.is_ok(),
        "真实 KDE GlobalShortcuts portal 绑定 open-history 失败：{register_result:?}"
    );
    println!("WaylandPortalGlobalHotkey::register 成功");

    // 等待 portal 后台线程建立 Activated 信号订阅，再注入 KGlobalAccel 触发
    thread::sleep(Duration::from_secs(1));
    let invoke_reply = invoke_kglobalaccel_shortcut(&component_path, "open-history");
    println!("invokeShortcut open-history 返回：{invoke_reply}");
    assert!(
        !invoke_reply.contains("false"),
        "KGlobalAccel 未接受 open-history 触发：{invoke_reply}"
    );

    let pressed = poll_portal_pressed_events(Duration::from_secs(10));
    let stream_failures = drain_portal_event_stream_failure_count();
    println!("portal Activated 事件计数={pressed}，事件流失败计数={stream_failures}");
    assert!(
        pressed >= 1,
        "注入 open-history 后未收到 portal Activated 事件（事件流失败计数={stream_failures}）"
    );

    let combined = WaylandCapabilities::from_current_environment(
        capabilities.data_control.clone(),
        CapabilityStatus::Available,
    );
    assert_eq!(combined.compositor, WaylandCompositor::Kde);
    assert_eq!(combined.data_control, CapabilityStatus::Available);
    assert_eq!(
        combined.global_shortcuts_portal,
        CapabilityStatus::Available
    );
    assert_eq!(combined.tier, WaylandCapabilityTier::TierB);
    assert_eq!(
        combined.platform_capabilities().global_hotkey,
        CapabilityStatus::Available
    );
}

/// 非 Linux 或未启用 portal 特性时的 GlobalShortcuts 占位入口
#[cfg(not(all(target_os = "linux", feature = "wayland-portal")))]
#[test]
#[ignore = "需要真实 KWin Wayland 会话"]
fn kwin_virtual_global_shortcuts_authorized() {
    panic!("该用例需要 Linux 且启用 wayland-portal 特性");
}

/// 真实 KWin Wayland GlobalShortcuts 首次授权超时边界回归
///
/// 该用例必须在未预置 `kglobalshortcutsrc` 的全新隔离会话中执行，且无人确认授权对话框
#[cfg(all(target_os = "linux", feature = "wayland-portal"))]
#[test]
#[ignore = "需要真实 KWin Wayland 会话"]
fn kwin_virtual_global_shortcuts_permission_boundary() {
    let capabilities = log_session_diagnostics();
    assert_kde_wayland_session(&capabilities);
    let _ = drain_portal_pressed_event_count();
    let _ = drain_portal_event_stream_failure_count();

    let mut hotkey = WaylandPortalGlobalHotkey::default();
    let started = Instant::now();
    let error = hotkey
        .register("Ctrl+Alt+V")
        .expect_err("全新配置且无人确认时不应自动完成快捷键绑定");
    let elapsed = started.elapsed();
    println!(
        "首次授权边界结果：elapsed={elapsed:?}，code={}，message={}",
        error.code, error.message
    );
    assert_eq!(
        error.code, "hotkey_unavailable",
        "首次授权超时应映射为稳定的 hotkey_unavailable 错误"
    );
    assert!(
        error.message.contains("超时"),
        "首次授权边界应命中 portal 注册超时分支：{}",
        error.message
    );
    assert!(
        elapsed >= Duration::from_secs(9),
        "首次授权应等待用户确认并在约 10 秒后超时，实际耗时 {elapsed:?}"
    );
    assert_eq!(
        drain_portal_pressed_event_count(),
        0,
        "未授予快捷键权限时不应收到 Activated 事件"
    );

    let unavailable = CapabilityStatus::Unavailable {
        reason: CapabilityUnavailableReason::WaylandGlobalShortcutsUnavailable,
    };
    let combined = WaylandCapabilities::from_current_environment(
        capabilities.data_control.clone(),
        unavailable,
    );
    assert_eq!(combined.compositor, WaylandCompositor::Kde);
    assert_eq!(combined.data_control, CapabilityStatus::Available);
    assert_eq!(
        combined.global_shortcuts_portal,
        CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::WaylandGlobalShortcutsUnavailable,
        }
    );
    assert_eq!(combined.tier, WaylandCapabilityTier::TierC);
    assert!(
        !combined.is_manual_copy_only(),
        "GlobalShortcuts 授权超时不应连带降级 data-control 剪切板能力"
    );
}

/// 非 Linux 或未启用 portal 特性时的首次授权边界占位入口
#[cfg(not(all(target_os = "linux", feature = "wayland-portal")))]
#[test]
#[ignore = "需要真实 KWin Wayland 会话"]
fn kwin_virtual_global_shortcuts_permission_boundary() {
    panic!("该用例需要 Linux 且启用 wayland-portal 特性");
}
