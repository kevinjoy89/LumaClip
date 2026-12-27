//! 运行真实 GPUI 宿主的最小常驻入口

use clipboard_domain::{ClipKind, ClipRecord, PasteMode, SensitiveState, SourceApp, UiEvent};
use lumaclip_application::capture_actor::{CaptureStorageActor, CaptureStorageCore};
use lumaclip_application::clipboard_worker::{
    ClipboardIoWorker, ClipboardPauseGate, ClipboardPollResult, ClipboardWorkerEvent,
};
use lumaclip_application::effect_worker::PasteEffectWorker;
use lumaclip_application::history::PersistentHistory;
#[cfg(target_os = "macos")]
use lumaclip_application::macos::{MacClipboardApi, MacTextCapture, MacTextClipboardAdapter};
#[cfg(target_os = "macos")]
use lumaclip_application::macos_helper::StdioMacPasteboardHelperClipboard;
use lumaclip_application::settings::SettingsStore;
use lumaclip_application::update_platform::GitHubReleasesUpdatePort;
#[cfg(not(target_os = "macos"))]
use lumaclip_application::PlatformCapabilities;
use lumaclip_application::{
    AsyncThumbnailStore, AutoPastePort, CapabilitiesPort, CapabilityStatus,
    CapabilityUnavailableReason, ClipboardObservation, ClipboardObservationPort, ClipboardPort,
    ClipboardRepresentations, ForegroundWindowPort, GlobalHotkeyPort, HistoryPort, PortError,
};
#[cfg(target_os = "macos")]
use lumaclip_gpui_shell::resident_support::macos_listener_unavailable_log;
use lumaclip_gpui_shell::resident_support::{
    default_history_path, history_recovery_notice, history_unavailable_notice, hotkey_conflict_log,
    hotkey_conflict_notice, hotkey_unavailable_log, preferred_startup_hotkey,
};
#[cfg(not(target_os = "macos"))]
use lumaclip_gpui_shell::HotkeyCapabilitiesPort;
#[cfg(target_os = "macos")]
use lumaclip_gpui_shell::MacCapabilitiesPort;
use lumaclip_gpui_shell::{
    run_native_runtime, run_native_runtime_with_benchmark, AsyncResidentHost,
    HotkeyCapabilityHandle, NativeBenchmarkConfig, ResidentRuntime, ShellProjection,
    DEFAULT_GLOBAL_HOTKEY,
};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 原生宿主进程支持的命令行模式
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeMode {
    /// 启动常驻 GPUI 宿主
    Resident,
    /// 启动原生性能采样宿主
    NativeBenchmark,
    /// 对已安装产物执行真实剪贴板读写闭环
    InstalledClipboardSmoke,
    /// 输出版本号
    Version,
    /// 输出帮助文本
    Help,
}

impl NativeMode {
    /// 解析原生宿主命令行参数并拒绝未消费的额外参数
    ///
    /// @param first 第一个命令行参数
    /// @param args 其余命令行参数迭代器
    /// @return 解析后的原生宿主模式
    /// @throws io::Error 参数未知或存在额外参数时返回
    fn parse(
        first: Option<&str>,
        args: &mut impl Iterator<Item = String>,
    ) -> Result<Self, io::Error> {
        let mode = match first {
            None => Self::Resident,
            Some("--version") | Some("-V") => Self::Version,
            Some("--help") | Some("-h") => Self::Help,
            Some("--native-benchmark") => Self::NativeBenchmark,
            Some("--installed-clipboard-smoke") => Self::InstalledClipboardSmoke,
            Some(other) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("未知参数：{other}"),
                ));
            }
        };
        if let Some(extra) = args.next() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("参数不接受额外参数：{extra}"),
            ));
        }
        Ok(mode)
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let first_arg = args.next();
    let mode = NativeMode::parse(first_arg.as_deref(), &mut args)?;
    match mode {
        NativeMode::Version => {
            println!("lumaclip-native {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        NativeMode::Help => {
            print_native_help();
            return Ok(());
        }
        NativeMode::Resident
        | NativeMode::NativeBenchmark
        | NativeMode::InstalledClipboardSmoke => {}
    }
    let benchmark = match mode {
        NativeMode::Resident => None,
        NativeMode::NativeBenchmark => Some(NativeBenchmarkConfig::from_env()?),
        NativeMode::InstalledClipboardSmoke => {
            let timeout = installed_clipboard_smoke_timeout()?;
            let (observer, clipboard, _helper) = native_clipboard_ports();
            let result = run_installed_clipboard_smoke_with_ports(observer, clipboard, timeout);
            #[cfg(target_os = "macos")]
            shutdown_native_helper(_helper);
            return finish_installed_clipboard_smoke(result);
        }
        NativeMode::Version | NativeMode::Help => unreachable!(),
    };
    let history_path_from_env = std::env::var_os("LUMACLIP_HISTORY").map(PathBuf::from);
    let (history_path, cleanup_directory) = match history_path_from_env {
        Some(path) => (path, None),
        None if benchmark.is_some() => {
            let directory = create_benchmark_history_directory()?;
            (directory.join("history"), Some(directory))
        }
        None => (default_history_path(), None),
    };
    let _benchmark_history_cleanup = BenchmarkHistoryCleanup::new(cleanup_directory);
    if let Some(config) = benchmark {
        seed_native_benchmark_history(&history_path, config.records).map_err(|error| {
            io::Error::other(format!(
                "写入原生采样历史失败（{}）：{}",
                error.code, error.message
            ))
        })?;
    }
    let settings_store = SettingsStore::alongside_history(&history_path);
    let loaded_settings = settings_store.load();
    let mut startup_events = Vec::new();
    if let Some(degradation) = loaded_settings.degradation.as_ref() {
        startup_events.push(UiEvent::Error {
            code: clipboard_domain::ErrorCode::from_code(&degradation.code),
        });
    }
    let startup_hotkey = {
        preferred_startup_hotkey(
            loaded_settings.settings.hotkey.as_deref(),
            DEFAULT_GLOBAL_HOTKEY,
        )
    };
    let hotkey_capabilities = HotkeyCapabilityHandle::new(CapabilityStatus::Unavailable {
        reason: CapabilityUnavailableReason::HotkeyNotRegistered,
    });
    let mut hotkey = if benchmark.is_some() {
        NativeHotkeyPort::new(BenchmarkGlobalHotkey::new(), hotkey_capabilities.clone())
    } else {
        native_hotkey(hotkey_capabilities.clone(), loaded_settings.settings.locale)
    };
    let (hotkey_active, hotkey_notice) = match hotkey.register(&startup_hotkey) {
        Ok(()) => (true, None),
        Err(error) => {
            eprintln!("{}", hotkey_failure_log(&error));
            let (_, notice) = hotkey_failure_state(&error);
            (false, notice)
        }
    };
    if let Some((code, _message)) = hotkey_notice {
        startup_events.push(UiEvent::Error {
            code: clipboard_domain::ErrorCode::from_code(&code),
        });
    }
    let (observer, clipboard, clipboard_capability) = native_clipboard_ports();
    let capabilities = native_capabilities_port(&hotkey_capabilities, &clipboard_capability);
    let initial_capabilities = capabilities.snapshot();
    let pause_gate = ClipboardPauseGate::new();
    let clipboard_worker = ClipboardIoWorker::spawn(observer, clipboard, pause_gate.clone())?;
    let effect_worker = PasteEffectWorker::spawn(native_auto_paste())?;
    let thumbnail_store = AsyncThumbnailStore::new(32);
    let thumbnail_cache = thumbnail_store.cache();
    let shared_startup_events = Arc::new(Mutex::new(Vec::new()));
    let actor_startup_events = Arc::clone(&shared_startup_events);
    let auto_paste_enabled = loaded_settings.settings.auto_paste_enabled;
    let history_path_for_actor = history_path.clone();
    let actor = CaptureStorageActor::spawn_with(move || {
        let history = match PersistentHistory::open(&history_path_for_actor) {
            Ok(history) => history,
            Err(error) => {
                let recovery_code = error.code.clone();
                let notice = history_recovery_notice(&recovery_code);
                eprintln!("{notice}");
                if let Ok(mut events) = actor_startup_events.lock() {
                    events.push(UiEvent::Error {
                        code: clipboard_domain::ErrorCode::from_code(&recovery_code),
                    });
                }
                let recovery_path = history_path_for_actor.with_extension("recovery");
                PersistentHistory::open(recovery_path).map_err(|recovery_error| {
                    PortError::new(
                        recovery_error.code.clone(),
                        history_unavailable_notice(&recovery_error.code),
                    )
                })?
            }
        };
        if let Some(code) = history.startup_degradation().map(str::to_owned) {
            if let Ok(mut events) = actor_startup_events.lock() {
                events.push(UiEvent::Error {
                    code: clipboard_domain::ErrorCode::from_code(&code),
                });
            }
        }
        Ok(CaptureStorageCore::new(history)
            .with_pause_gate(pause_gate)
            .with_auto_paste_enabled(auto_paste_enabled)
            .with_thumbnail(thumbnail_store))
    });
    let actor = actor?;
    let registered_hotkey = hotkey_active.then(|| startup_hotkey.clone());
    let mut host = AsyncResidentHost::new(
        actor,
        clipboard_worker,
        Some(effect_worker),
        native_foreground(),
        thumbnail_cache,
        ShellProjection::from_settings(
            &loaded_settings.settings,
            initial_capabilities,
            registered_hotkey.as_deref(),
        ),
    )
    .with_settings_store(settings_store, loaded_settings.settings)
    .with_hotkey(hotkey, registered_hotkey)
    .with_capabilities(capabilities)
    .with_shared_events(shared_startup_events)
    .with_update_port(GitHubReleasesUpdatePort::for_current_exe(env!(
        "CARGO_PKG_VERSION"
    )));
    #[cfg(target_os = "macos")]
    if let Some(helper) = clipboard_capability.clone() {
        host = host.with_shutdown_hook(move || helper.request_shutdown());
    }
    for event in startup_events {
        host.apply_service_event(event);
    }
    if benchmark.is_none() {
        host.maybe_check_updates_on_startup();
    }
    let runtime = ResidentRuntime::from_async_host(host);
    let host_result = match benchmark {
        Some(config) => run_native_runtime_with_benchmark(runtime, Some(config)),
        None => run_native_runtime(runtime),
    };
    #[cfg(target_os = "macos")]
    shutdown_native_helper(clipboard_capability);
    finish_native_host(host_result)
}

/// 输出原生入口的命令行帮助
///
/// @author LumaClip Contributors
/// @since 2026-12-29
fn print_native_help() {
    println!(
        "用法：lumaclip-native [--version|--help|--native-benchmark|--installed-clipboard-smoke]

选项：
  --version, -V       输出版本号
  --help, -h          输出本帮助
  --native-benchmark  启用默认关闭的原生性能采样模式
  --installed-clipboard-smoke
                      使用当前平台生产剪切板端口执行一次真实读写闭环

环境变量（仅指定模式生效）：
  LUMACLIP_NATIVE_BENCHMARK_RECORDS             默认 200，范围 1..=10000
  LUMACLIP_NATIVE_BENCHMARK_SCROLL_STEPS        默认 60，范围 1..=1000
  LUMACLIP_NATIVE_BENCHMARK_IDLE_MS             默认 1500，范围 0..=60000
  LUMACLIP_NATIVE_BENCHMARK_STARTUP_DELAY_MS    默认 250，范围 0..=5000
  LUMACLIP_INSTALLED_CLIPBOARD_SMOKE_TIMEOUT_MS 默认 30000，范围 1000..=300000"
    );
}

/// 在系统临时目录创建隔离的原生采样历史目录
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @return 新建的隔离目录
/// @throws io::Error 目录创建失败时返回
fn create_benchmark_history_directory() -> Result<PathBuf, io::Error> {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let directory = std::env::temp_dir().join(format!(
        "lumaclip-native-benchmark-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&directory)?;
    Ok(directory)
}

/// 在启动 actor 前向指定历史写入确定性普通文本记录
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param history_path 历史文件路径
/// @param records 写入记录数量
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError 历史打开或持久化写入失败时返回
fn seed_native_benchmark_history(history_path: &Path, records: usize) -> Result<(), PortError> {
    let mut history = PersistentHistory::open(history_path)?;
    let now_ms = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX);
    let record_count = i64::try_from(records).unwrap_or(i64::MAX);
    let first_created_at_ms = now_ms.saturating_sub(record_count.saturating_sub(1));
    for index in 0..records {
        let app_index = index % 8;
        let source_app = SourceApp {
            process_name: format!("LumaClipBenchmark{app_index}"),
            display_name: Some(format!("LumaClip Benchmark App {app_index}")),
        };
        let observed_at_ms =
            first_created_at_ms.saturating_add(i64::try_from(index).unwrap_or(i64::MAX));
        let observation = ClipboardObservation::new(
            format!("LumaClip native benchmark record {index:04}"),
            Some(source_app),
            observed_at_ms,
        );
        let _ = history.capture(&observation)?;
    }
    Ok(())
}

/// 原生采样自动创建临时历史目录的退出清理守卫
///
/// 用户显式设置 `LUMACLIP_HISTORY` 时不会持有目录，退出时仅清理本次自动创建的临时目录
///
/// @author LumaClip Contributors
/// @since 2026-12-29
struct BenchmarkHistoryCleanup {
    /// 需要尽力删除的临时目录
    directory: Option<PathBuf>,
}

impl BenchmarkHistoryCleanup {
    /// 创建临时历史目录清理守卫
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param directory 本次自动创建的临时目录
    /// @return 清理守卫
    fn new(directory: Option<PathBuf>) -> Self {
        Self { directory }
    }
}

impl Drop for BenchmarkHistoryCleanup {
    /// 进程退出时尽力删除本次自动创建的临时历史目录
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    fn drop(&mut self) {
        if let Some(directory) = self.directory.take() {
            let _ = fs::remove_dir_all(directory);
        }
    }
}

/// 仅记录注册状态的采样模式全局快捷键端口
///
/// 采样模式直接通过宿主事件路径注入热键输入，不向操作系统注册真实全局快捷键
///
/// @author LumaClip Contributors
/// @since 2026-12-29
struct BenchmarkGlobalHotkey {
    /// 当前端口记录的注册状态
    registered: bool,
}

impl BenchmarkGlobalHotkey {
    /// 创建未注册状态的采样快捷键端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 采样快捷键端口
    fn new() -> Self {
        Self { registered: false }
    }
}

impl GlobalHotkeyPort for BenchmarkGlobalHotkey {
    /// 记录快捷键注册成功而不访问操作系统
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @param _shortcut 快捷键描述
    /// @return 始终返回注册成功
    /// @throws PortError 当前实现不会返回错误
    fn register(&mut self, _shortcut: &str) -> Result<(), PortError> {
        if !self.registered {
            self.registered = true;
        }
        Ok(())
    }

    /// 记录快捷键注销成功而不访问操作系统
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    /// @return 始终返回注销成功
    /// @throws PortError 当前实现不会返回错误
    fn unregister(&mut self) -> Result<(), PortError> {
        if self.registered {
            self.registered = false;
        }
        Ok(())
    }
}

/// 在有限时间内请求 macOS pasteboard helper 关闭并回收子进程
///
/// 主线程只做无等待的关闭尝试，监督锁被占用时交由后台回收线程完成协议关闭与
/// kill/wait 回收；若进程先退出，父管道关闭也会促使 helper 在 EOF 宽限期后退出
///
/// @author LumaClip Contributors
/// @since 2026-12-29
/// @param helper 可选的 macOS pasteboard helper 适配器
#[cfg(target_os = "macos")]
fn shutdown_native_helper(helper: Option<StdioMacPasteboardHelperClipboard>) {
    let Some(helper) = helper else {
        return;
    };
    helper.request_shutdown();
    // 宿主已消耗退出等待预算，此处不再等待可能被请求或退避占用的监督锁
    if helper.shutdown_bounded(std::time::Duration::ZERO).is_ok() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("lumaclip-helper-shutdown".into())
        .spawn(move || {
            if let Err(error) = helper.shutdown() {
                eprintln!(
                    "macOS pasteboard helper shutdown failed ({})",
                    error.code().as_str()
                );
            }
        });
    if spawned.is_err() {
        eprintln!("macOS pasteboard helper shutdown worker unavailable");
    }
}

/// 向进程入口传播原生宿主结果
///
/// 异步宿主在退出时已向其后台 actor、剪贴板 worker 与自动粘贴线程发送关闭请求
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param host_result 原生宿主返回的报告或启动错误
/// @return 宿主正常退出时返回 `Ok(())`，失败时返回脱敏错误
/// @throws Box<dyn std::error::Error> 宿主返回启动错误时返回
fn finish_native_host<T, E>(host_result: Result<T, E>) -> Result<(), Box<dyn std::error::Error>>
where
    E: std::error::Error + 'static,
{
    host_result
        .map(|_| ())
        .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
}

/// 返回全局快捷键注册失败时的脱敏日志
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param error 全局快捷键注册端口错误
/// @return 仅含稳定错误码的固定脱敏文案
fn hotkey_failure_log(error: &PortError) -> String {
    match hotkey_failure_code(error) {
        "hotkey_conflict" => hotkey_conflict_log(error),
        "hotkey_unavailable" => hotkey_unavailable_log(error),
        code => format!("global hotkey configuration failed ({code})"),
    }
}

/// 将快捷键端口错误码收敛为固定的热键诊断标识
///
/// @param error 全局快捷键注册端口错误
/// @return 已知稳定错误码，未知错误统一返回 `unknown_error`
fn hotkey_failure_code(error: &PortError) -> &'static str {
    match error.code.as_str() {
        "hotkey_conflict" => "hotkey_conflict",
        "hotkey_invalid" => "hotkey_invalid",
        "hotkey_registration_failed" => "hotkey_registration_failed",
        "hotkey_unavailable" => "hotkey_unavailable",
        _ => "unknown_error",
    }
}

/// 返回全局快捷键注册失败时的能力状态与界面提示
///
/// 输入、冲突和可重试失败不改变能力可用状态，只有真实后端不可用才降级
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param error 全局快捷键注册端口错误
/// @return 能力状态与可选的界面错误事件
fn hotkey_failure_state(error: &PortError) -> (CapabilityStatus, Option<(String, String)>) {
    match hotkey_failure_code(error) {
        "hotkey_conflict" => (
            CapabilityStatus::Available,
            Some(("hotkey_conflict".into(), hotkey_conflict_notice(error))),
        ),
        "hotkey_unavailable" => (
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyUnavailable,
            },
            None,
        ),
        code => {
            let message = if code == "hotkey_invalid" {
                format!("全局快捷键格式无效（{code}），请在设置中重新配置")
            } else {
                format!("全局快捷键配置失败（{code}），请在设置中重新配置")
            };
            (CapabilityStatus::Available, Some((code.into(), message)))
        }
    }
}

/// 创建当前平台的剪切板观察与写回端口
///
/// macOS 上两个端口共享同一个 helper 适配器，确保变化计数与写回版本来自同一进程；
/// 其它平台继续使用各自的原生边界
///
/// @return 观察端口、写回端口与可选的 macOS 能力探测适配器
#[cfg(target_os = "macos")]
fn native_clipboard_ports() -> (
    Box<dyn ClipboardObservationPort>,
    Box<dyn ClipboardPort>,
    Option<StdioMacPasteboardHelperClipboard>,
) {
    match StdioMacPasteboardHelperClipboard::from_current_executable() {
        Ok(helper) => {
            let observer = Box::new(MacTextCapture::new(helper.clone()));
            let clipboard = Box::new(MacTextClipboardAdapter::new(helper.clone()));
            (observer, clipboard, Some(helper))
        }
        Err(error) => {
            eprintln!("{}", macos_listener_unavailable_log(&error));
            (
                Box::new(IdleObservationSource),
                Box::new(IdleClipboard),
                None,
            )
        }
    }
}

/// 创建非 macOS 平台的剪切板观察与写回端口
///
/// @return 观察端口、写回端口与占位的空能力句柄
#[cfg(not(target_os = "macos"))]
fn native_clipboard_ports() -> (
    Box<dyn ClipboardObservationPort>,
    Box<dyn ClipboardPort>,
    (),
) {
    #[cfg(windows)]
    {
        return (
            Box::new(lumaclip_application::windows::WindowsTextCapture::new(
                lumaclip_application::windows::native::WindowsNativeBoundary::default(),
            )),
            Box::new(
                lumaclip_application::windows::WindowsTextClipboardAdapter::new(
                    lumaclip_application::windows::native::WindowsNativeBoundary::default(),
                ),
            ),
            (),
        );
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return (
                Box::new(lumaclip_application::wayland::WaylandTextCapture::new(
                    lumaclip_application::wayland::native::WaylandNativeBoundary::default(),
                )),
                Box::new(
                    lumaclip_application::wayland::WaylandTextClipboardAdapter::new(
                        lumaclip_application::wayland::native::WaylandNativeBoundary::default(),
                    ),
                ),
                (),
            );
        }
        return (
            Box::new(lumaclip_application::x11::X11TextCapture::new(
                lumaclip_application::x11::native::X11NativeBoundary::default(),
            )),
            Box::new(lumaclip_application::x11::X11TextClipboardAdapter::new(
                lumaclip_application::x11::native::X11NativeBoundary::default(),
            )),
            (),
        );
    }
    #[allow(unreachable_code)]
    (Box::new(IdleObservationSource), Box::new(IdleClipboard), ())
}

/// 创建当前平台的前台窗口端口
///
/// @return 平台前台窗口端口
fn native_foreground() -> Box<dyn ForegroundWindowPort> {
    #[cfg(windows)]
    {
        return Box::new(
            lumaclip_application::windows::native::WindowsCommandForeground::default(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        return Box::new(lumaclip_application::macos::native::MacCommandForeground::default());
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Box::new(UnavailableForeground);
        }
        return Box::new(lumaclip_application::x11::native::X11CommandForeground::default());
    }
    #[allow(unreachable_code)]
    Box::new(IdleForeground)
}

/// 创建当前平台的自动粘贴端口
///
/// @return 平台自动粘贴端口
fn native_auto_paste() -> Box<dyn AutoPastePort> {
    #[cfg(windows)]
    {
        return Box::new(lumaclip_application::windows::native::WindowsCommandAutoPaste);
    }
    #[cfg(target_os = "macos")]
    {
        return Box::new(lumaclip_application::macos::native::MacCommandAutoPaste);
    }
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Box::new(UnavailableAutoPaste);
        }
        return Box::new(lumaclip_application::x11::native::X11CommandAutoPaste);
    }
    #[allow(unreachable_code)]
    Box::new(IdleAutoPaste)
}

/// 创建当前平台的全局快捷键端口
///
/// 纯 Wayland 会话优先使用 XDG GlobalShortcuts portal，其他平台继续使用系统快捷键库
///
/// @param capabilities 全局快捷键能力状态的共享句柄
/// @return 全局快捷键端口
fn native_hotkey(
    capabilities: HotkeyCapabilityHandle,
    locale: lumaclip_application::settings::Locale,
) -> NativeHotkeyPort {
    #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let ui_locale = match locale {
            lumaclip_application::settings::Locale::ZhCn => lumaclip_gpui_shell::Locale::ZhCn,
            lumaclip_application::settings::Locale::EnUs => lumaclip_gpui_shell::Locale::EnUs,
        };
        let description = lumaclip_gpui_shell::Localizer::new(ui_locale)
            .text(lumaclip_gpui_shell::StringKey::OpenHistoryShortcutDescription);
        return NativeHotkeyPort::new(
            lumaclip_application::wayland::native::WaylandPortalGlobalHotkey::with_description(
                description,
            ),
            capabilities,
        );
    }
    let _ = locale;
    NativeHotkeyPort::new(
        lumaclip_application::native_hotkey::NativeGlobalHotkey::new(),
        capabilities,
    )
}

/// 统一包装不同平台的全局快捷键实现
///
/// @author LumaClip Contributors
/// @since 2026-12-23
struct NativeHotkeyPort {
    inner: Box<dyn GlobalHotkeyPort>,
    capabilities: HotkeyCapabilityHandle,
}

impl NativeHotkeyPort {
    /// 包装一个平台全局快捷键端口并共享能力状态
    ///
    /// @param inner 平台全局快捷键端口
    /// @param capabilities 全局快捷键能力状态的共享句柄
    /// @return 可交给应用服务的快捷键端口
    fn new(inner: impl GlobalHotkeyPort + 'static, capabilities: HotkeyCapabilityHandle) -> Self {
        Self {
            inner: Box::new(inner),
            capabilities,
        }
    }
}

impl GlobalHotkeyPort for NativeHotkeyPort {
    /// 转发注册请求并把结果同步到共享能力状态
    ///
    /// @param shortcut 快捷键描述
    /// @return 内部端口注册结果
    /// @throws PortError 快捷键冲突或平台能力不可用时返回
    fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
        let result = self.inner.register(shortcut);
        let status = match &result {
            Ok(()) => CapabilityStatus::Available,
            Err(error) => hotkey_failure_state(error).0,
        };
        self.capabilities.set(status);
        result
    }

    /// 转发注销请求到实际平台端口
    ///
    /// 设置页更换快捷键时会先注销旧组合，包装层必须把请求传给内部实现
    ///
    /// @return 内部端口注销结果
    /// @throws PortError 平台注销失败或在线更换不受支持时返回
    fn unregister(&mut self) -> Result<(), PortError> {
        self.inner.unregister()
    }
}

#[derive(Default)]
struct IdleObservationSource;

impl ClipboardObservationPort for IdleObservationSource {
    fn next_observation(
        &mut self,
    ) -> Result<Option<lumaclip_application::ClipboardObservation>, PortError> {
        Ok(None)
    }
}

/// 探测 native GPUI 宿主启动时的非 macOS 平台基础能力
///
/// 全局快捷键状态由动态能力端口在每次读取时覆盖，其他能力沿用各平台边界的探测结果
///
/// @param hotkey 全局快捷键注册结果
/// @return 当前平台能力快照
#[cfg(not(target_os = "macos"))]
fn native_capabilities(hotkey: CapabilityStatus) -> PlatformCapabilities {
    #[cfg(windows)]
    {
        let mut capabilities =
            lumaclip_application::windows::native::WindowsCapabilities::from_environment()
                .platform_capabilities();
        capabilities.global_hotkey = hotkey;
        return capabilities;
    }
    #[cfg(target_os = "linux")]
    {
        let mut capabilities = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let detected = lumaclip_application::wayland::WaylandCapabilities::from_process();
            lumaclip_application::wayland::WaylandCapabilities::from_current_environment(
                detected.data_control.clone(),
                hotkey.clone(),
            )
            .platform_capabilities()
        } else {
            lumaclip_application::x11::X11Capabilities::from_environment().platform_capabilities()
        };
        capabilities.global_hotkey = hotkey;
        return capabilities;
    }
    #[allow(unreachable_code)]
    PlatformCapabilities {
        clipboard: CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::ClipboardBoundaryNotConnected,
        },
        global_hotkey: hotkey,
        auto_paste: CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::AutoPasteBoundaryNotConnected,
        },
        foreground_window: CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::ForegroundWindowBoundaryNotConnected,
        },
    }
}

/// 创建当前平台的平台能力端口
///
/// macOS 通过共享的 helper 适配器读取剪切板与来源应用能力，并与宿主权限做纯组合，
/// 不再调用会访问 AppKit 的宿主探测；helper 初始化失败时返回保守不可用快照
///
/// @author LumaClip Contributors
/// @since 2026-12-24
/// @param hotkey 全局快捷键能力状态的共享句柄
/// @param clipboard_capability macOS helper 适配器或非 macOS 占位值
/// @return 可交给应用服务的平台能力端口
#[cfg(target_os = "macos")]
fn native_capabilities_port(
    hotkey: &HotkeyCapabilityHandle,
    clipboard_capability: &Option<StdioMacPasteboardHelperClipboard>,
) -> Box<dyn CapabilitiesPort> {
    match clipboard_capability {
        Some(helper) => {
            let helper = helper.clone();
            Box::new(MacCapabilitiesPort::with_probe(hotkey.clone(), move || {
                let helper_capabilities = helper.capabilities();
                lumaclip_application::macos::native::mac_host_capabilities_with_clipboard(
                    helper_capabilities.clipboard,
                    helper_capabilities.source_app,
                )
            }))
        }
        None => Box::new(MacCapabilitiesPort::with_probe(hotkey.clone(), || {
            let (clipboard, source_app) = helper_unavailable_clipboard_and_source_app();
            lumaclip_application::macos::native::mac_host_capabilities_with_clipboard(
                clipboard, source_app,
            )
        })),
    }
}

/// 构造 helper 初始化失败时受影响的剪切板与来源应用能力状态
///
/// 进程内的辅助功能、自动粘贴与全局快捷键探测仍交给宿主组合器独立完成
///
/// @author LumaClip Contributors
/// @since 2026-12-27
/// @return `(clipboard, source_app)` 不可用状态元组
#[cfg(target_os = "macos")]
fn helper_unavailable_clipboard_and_source_app() -> (CapabilityStatus, CapabilityStatus) {
    (
        CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::MacosClipboardHelperUnavailable,
        },
        CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::MacosSourceAppUnavailable,
        },
    )
}

/// 创建非 macOS 平台的平台能力端口
///
/// @param hotkey 全局快捷键能力状态的共享句柄
/// @param clipboard_capability 占位值
/// @return 动态合并最新快捷键状态的平台能力端口
#[cfg(not(target_os = "macos"))]
fn native_capabilities_port(
    hotkey: &HotkeyCapabilityHandle,
    clipboard_capability: &(),
) -> Box<dyn CapabilitiesPort> {
    let _ = clipboard_capability;
    Box::new(HotkeyCapabilitiesPort::new(
        native_capabilities(hotkey.current()),
        hotkey.clone(),
    ))
}

#[derive(Default)]
struct IdleClipboard;

impl ClipboardPort for IdleClipboard {
    fn write(&mut self, _record: &ClipRecord, _mode: PasteMode) -> Result<(), PortError> {
        Err(PortError::new(
            "clipboard_unavailable",
            "当前平台未接入剪切板后端",
        ))
    }
}

#[derive(Default)]
struct IdleForeground;

impl ForegroundWindowPort for IdleForeground {
    fn remember_current(&mut self) -> Result<(), PortError> {
        Ok(())
    }

    fn restore_previous(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "foreground_unavailable",
            "当前平台未接入前台窗口后端",
        ))
    }
}

#[derive(Default)]
struct IdleAutoPaste;

impl AutoPastePort for IdleAutoPaste {
    fn paste(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "auto_paste_unavailable",
            "当前平台未接入自动粘贴后端",
        ))
    }
}

/// 已安装产物剪切板闭环失败时携带稳定错误码的错误
///
/// @author LumaClip Contributors
/// @since 2026-12-29
#[derive(Debug)]
struct InstalledClipboardSmokeError {
    /// 稳定错误码
    code: String,
    /// 不包含剪切板正文或本机路径的诊断说明
    message: String,
}

impl InstalledClipboardSmokeError {
    /// 创建已安装产物剪切板闭环错误
    ///
    /// @param code 稳定错误码
    /// @param message 脱敏诊断说明
    /// @return 剪切板闭环错误
    fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for InstalledClipboardSmokeError {
    /// 格式化剪切板闭环错误
    ///
    /// @param formatter 格式化写入目标
    /// @return 格式化结果
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for InstalledClipboardSmokeError {}

/// 读取已安装产物剪切板闭环的超时配置
///
/// @return 剪切板闭环等待时长
/// @throws io::Error 环境变量格式无效或超出允许范围时返回
fn installed_clipboard_smoke_timeout() -> Result<Duration, io::Error> {
    const DEFAULT_TIMEOUT_MS: u64 = 30_000;
    const MIN_TIMEOUT_MS: u64 = 1_000;
    const MAX_TIMEOUT_MS: u64 = 300_000;
    let timeout_ms = match std::env::var("LUMACLIP_INSTALLED_CLIPBOARD_SMOKE_TIMEOUT_MS") {
        Ok(value) => value.parse::<u64>().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "LUMACLIP_INSTALLED_CLIPBOARD_SMOKE_TIMEOUT_MS 必须是整数",
            )
        })?,
        Err(std::env::VarError::NotPresent) => DEFAULT_TIMEOUT_MS,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "LUMACLIP_INSTALLED_CLIPBOARD_SMOKE_TIMEOUT_MS 必须是有效文本",
            ));
        }
    };
    if !(MIN_TIMEOUT_MS..=MAX_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "LUMACLIP_INSTALLED_CLIPBOARD_SMOKE_TIMEOUT_MS 必须在 {MIN_TIMEOUT_MS}..={MAX_TIMEOUT_MS} 范围内"
            ),
        ));
    }
    Ok(Duration::from_millis(timeout_ms))
}

/// 通过真实生产剪切板端口完成一次写入、观察和读回闭环
///
/// 该入口不启动 GPUI 窗口，适用于已安装发布产物的桌面环境冒烟；输出只包含固定状态标记，
/// 不泄露测试令牌、剪切板正文或平台错误详情
///
/// @param observer 真实平台剪切板观察端口
/// @param clipboard 真实平台剪切板写回端口
/// @param timeout 写入与读回闭环的最长等待时间
/// @return 闭环成功时返回 `Ok(())`
/// @throws InstalledClipboardSmokeError 平台访问、worker 协议或超时失败时返回
fn run_installed_clipboard_smoke_with_ports(
    observer: Box<dyn ClipboardObservationPort>,
    clipboard: Box<dyn ClipboardPort>,
    timeout: Duration,
) -> Result<(), InstalledClipboardSmokeError> {
    let token = format!(
        "lumaclip-installed-clipboard-smoke-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let worker = ClipboardIoWorker::spawn(observer, clipboard, ClipboardPauseGate::new())
        .map_err(|error| InstalledClipboardSmokeError::new(error.code, "无法启动剪切板 worker"))?;
    let deadline = Instant::now() + timeout;
    let request_id = 1u64;
    let mut write_completed = false;
    let mut read_completed = false;
    let mut write_requested = false;
    let mut read_error_seen_after_write = false;
    let mut operation_result = (|| {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(InstalledClipboardSmokeError::new(
                    "clipboard_smoke_timeout",
                    "等待真实剪切板初始轮询超时",
                ));
            }
            let event = worker
                .recv_event_timeout(remaining)
                .map_err(|error| {
                    InstalledClipboardSmokeError::new(error.code, "剪切板 worker 事件通道不可用")
                })?
                .ok_or_else(|| {
                    InstalledClipboardSmokeError::new(
                        "clipboard_smoke_timeout",
                        "等待真实剪切板初始轮询超时",
                    )
                })?;
            if let ClipboardWorkerEvent::PollCompleted { .. } = event {
                break;
            }
        }
        worker.begin_write_fence(request_id).map_err(|error| {
            InstalledClipboardSmokeError::new(error.code, "无法建立剪切板写回栅栏")
        })?;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(InstalledClipboardSmokeError::new(
                    "clipboard_smoke_timeout",
                    "等待真实剪切板读写闭环超时",
                ));
            }
            let event = worker
                .recv_event_timeout(remaining)
                .map_err(|error| {
                    InstalledClipboardSmokeError::new(error.code, "剪切板 worker 事件通道不可用")
                })?
                .ok_or_else(|| {
                    InstalledClipboardSmokeError::new(
                        "clipboard_smoke_timeout",
                        "等待真实剪切板读写闭环超时",
                    )
                })?;
            match event {
                ClipboardWorkerEvent::WriteFenceReady {
                    request_id: ready_id,
                } if ready_id == request_id && !write_requested => {
                    let now_ms = i64::try_from(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis(),
                    )
                    .unwrap_or(i64::MAX);
                    let record = ClipRecord {
                        id: -1,
                        kind: ClipKind::Text,
                        preview: token.clone(),
                        plain_text: Some(token.clone()),
                        source_app: None,
                        created_at_ms: now_ms,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    };
                    worker
                        .write_within_fence(
                            request_id,
                            record,
                            ClipboardRepresentations::from_plain_text(token.clone()),
                            PasteMode::Default,
                        )
                        .map_err(|error| {
                            InstalledClipboardSmokeError::new(
                                error.code,
                                "无法提交真实剪切板写回请求",
                            )
                        })?;
                    write_requested = true;
                }
                ClipboardWorkerEvent::WriteCompleted {
                    request_id: completed_id,
                    ..
                } if completed_id == request_id => {
                    write_completed = true;
                }
                ClipboardWorkerEvent::WriteFailed {
                    request_id: failed_id,
                    error,
                    ..
                } if failed_id == request_id => {
                    return Err(InstalledClipboardSmokeError::new(
                        error.code,
                        "真实剪切板写回失败",
                    ));
                }
                ClipboardWorkerEvent::PollCompleted {
                    result: Ok(ClipboardPollResult::Observed { observation, .. }),
                    ..
                } if observation.plain_text() == token => {
                    read_completed = true;
                }
                ClipboardWorkerEvent::PollCompleted {
                    result: Err(error), ..
                } if write_completed => {
                    if read_error_seen_after_write {
                        return Err(InstalledClipboardSmokeError::new(
                            error.error.code,
                            "真实剪切板读取失败",
                        ));
                    }
                    read_error_seen_after_write = true;
                }
                _ => {}
            }
            if write_completed && read_completed {
                return Ok(());
            }
        }
    })();
    let shutdown_result = worker.request_shutdown().map_err(|error| {
        InstalledClipboardSmokeError::new(error.code, "无法请求剪切板 worker 关闭")
    });
    let join_result = worker
        .join()
        .map_err(|error| InstalledClipboardSmokeError::new(error.code, "剪切板 worker 关闭失败"));
    if operation_result.is_ok() {
        operation_result = shutdown_result.and(join_result);
    }
    operation_result
}

/// 输出已安装产物剪切板闭环的固定机器可读结果
///
/// @param result 剪切板闭环执行结果
/// @return 成功时返回 `Ok(())`，失败时返回脱敏错误
/// @throws InstalledClipboardSmokeError 闭环失败时返回
fn finish_installed_clipboard_smoke(
    result: Result<(), InstalledClipboardSmokeError>,
) -> Result<(), Box<dyn std::error::Error>> {
    match result {
        Ok(()) => {
            println!("installed_clipboard_smoke=write_ok");
            println!("installed_clipboard_smoke=read_ok");
            println!("installed_clipboard_smoke=completed");
            Ok(())
        }
        Err(error) => {
            eprintln!("installed_clipboard_smoke=failed code={}", error.code);
            Err(Box::new(error))
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct UnavailableForeground;

#[cfg(target_os = "linux")]
impl ForegroundWindowPort for UnavailableForeground {
    fn restore_previous(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "foreground_restore_failed",
            "当前 Wayland 会话未提供可靠的前台窗口恢复能力",
        ))
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct UnavailableAutoPaste;

#[cfg(target_os = "linux")]
impl AutoPastePort for UnavailableAutoPaste {
    fn paste(&mut self) -> Result<(), PortError> {
        Err(PortError::new(
            "auto_paste_failed",
            "当前 Wayland 会话未提供可靠的自动粘贴能力",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lumaclip_application::fakes::{
        FakeAutoPaste, FakeClipboard, FakeForeground, FakeGlobalHotkey, FakeHistory,
    };
    use lumaclip_application::settings::AppSettings;
    use lumaclip_application::{ApplicationService, PlatformCapabilities};
    use lumaclip_gpui_shell::HotkeyCapabilitiesPort;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// 已安装剪切板 smoke 测试共享的最小平台状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[derive(Default)]
    struct InstalledSmokeFakeState {
        /// 最近一次成功写回的正文
        written_text: Option<String>,
        /// 观察端口已经执行的轮询次数
        poll_count: usize,
        /// 写回发生在首次轮询之前
        write_before_first_poll: bool,
        /// 是否在首次读取时注入一次读取错误
        fail_first_read: bool,
        /// 是否让写回直接失败
        fail_write: bool,
        /// 是否返回与写回令牌不同的观察正文
        return_mismatch: bool,
    }

    /// 读取安装态 smoke 测试共享状态的观察端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct InstalledSmokeFakeObserver {
        /// 共享的平台状态
        state: Arc<Mutex<InstalledSmokeFakeState>>,
    }

    impl ClipboardObservationPort for InstalledSmokeFakeObserver {
        /// 返回共享状态中的最近写回正文
        ///
        /// @return 尚未写回时返回空闲，写回后返回观察结果
        /// @throws PortError 首次读取注入错误时返回
        fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            state.poll_count = state.poll_count.saturating_add(1);
            if state.fail_first_read {
                state.fail_first_read = false;
                return Err(PortError::new("clipboard_read_failed", "fake read failure"));
            }
            let Some(text) = state.written_text.clone() else {
                return Ok(None);
            };
            let text = if state.return_mismatch {
                "different clipboard text".to_owned()
            } else {
                text
            };
            Ok(Some(ClipboardObservation::new(text, None, 0)))
        }
    }

    /// 写入安装态 smoke 测试共享状态的剪切板端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    struct InstalledSmokeFakeClipboard {
        /// 共享的平台状态
        state: Arc<Mutex<InstalledSmokeFakeState>>,
    }

    impl ClipboardPort for InstalledSmokeFakeClipboard {
        /// 记录写回正文或返回注入的写回错误
        ///
        /// @param record 待写回的条目
        /// @param _mode 写回模式
        /// @return 写回成功时返回 `Ok(())`
        /// @throws PortError 测试注入写回失败时返回
        fn write(&mut self, record: &ClipRecord, _mode: PasteMode) -> Result<(), PortError> {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            if state.poll_count == 0 {
                state.write_before_first_poll = true;
            }
            if state.fail_write {
                return Err(PortError::new(
                    "clipboard_write_failed",
                    "fake write failure",
                ));
            }
            state.written_text = record.plain_text.clone();
            Ok(())
        }
    }

    /// 命令行解析应识别已安装产物剪切板闭环模式并拒绝额外参数
    #[test]
    fn native_mode_parses_installed_clipboard_smoke_strictly() {
        let mut no_extra = std::iter::empty::<String>();
        assert!(matches!(
            NativeMode::parse(Some("--installed-clipboard-smoke"), &mut no_extra),
            Ok(NativeMode::InstalledClipboardSmoke)
        ));

        let mut extra = std::iter::once("unexpected".to_owned());
        let error = NativeMode::parse(Some("--installed-clipboard-smoke"), &mut extra)
            .expect_err("剪切板 smoke 不应接受额外参数");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// 已安装剪切板 smoke 应忽略一次瞬时读取错误并完成真实闭环
    #[test]
    fn installed_clipboard_smoke_completes_after_prewrite_read_error() {
        let state = Arc::new(Mutex::new(InstalledSmokeFakeState {
            fail_first_read: true,
            ..InstalledSmokeFakeState::default()
        }));
        let clipboard_state = Arc::clone(&state);
        let result = run_installed_clipboard_smoke_with_ports(
            Box::new(InstalledSmokeFakeObserver {
                state: Arc::clone(&state),
            }),
            Box::new(InstalledSmokeFakeClipboard {
                state: clipboard_state,
            }),
            Duration::from_secs(2),
        );
        assert!(result.is_ok(), "瞬时读取错误不应阻断 smoke：{result:?}");
        let state = state.lock().expect("测试状态锁不应失败");
        assert!(state.poll_count >= 1, "写回前应等待至少一次初始轮询尝试");
        assert!(
            !state.write_before_first_poll,
            "写回不应发生在首次剪切板轮询之前"
        );
    }

    /// 已安装剪切板 smoke 应在写回前建立一次稳定观察基线
    #[test]
    fn installed_clipboard_smoke_establishes_baseline_before_write() {
        let state = Arc::new(Mutex::new(InstalledSmokeFakeState::default()));
        let clipboard_state = Arc::clone(&state);
        let result = run_installed_clipboard_smoke_with_ports(
            Box::new(InstalledSmokeFakeObserver {
                state: Arc::clone(&state),
            }),
            Box::new(InstalledSmokeFakeClipboard {
                state: clipboard_state,
            }),
            Duration::from_secs(2),
        );
        assert!(
            result.is_ok(),
            "建立初始观察基线后 smoke 应成功：{result:?}"
        );
        let state = state.lock().expect("测试状态锁不应失败");
        assert!(
            state.poll_count >= 2,
            "写回前应完成初始轮询，写回后还应观察一次"
        );
        assert!(
            !state.write_before_first_poll,
            "写回不应发生在首次剪切板轮询之前"
        );
    }

    /// 已安装剪切板 smoke 应把写回端口错误转换为稳定失败
    #[test]
    fn installed_clipboard_smoke_reports_write_error() {
        let state = Arc::new(Mutex::new(InstalledSmokeFakeState {
            fail_write: true,
            ..InstalledSmokeFakeState::default()
        }));
        let result = run_installed_clipboard_smoke_with_ports(
            Box::new(InstalledSmokeFakeObserver {
                state: Arc::clone(&state),
            }),
            Box::new(InstalledSmokeFakeClipboard { state }),
            Duration::from_secs(2),
        );
        let error = result.expect_err("写回失败时 smoke 必须失败");
        assert_eq!(error.code, "clipboard_write_failed");
    }

    /// 已安装剪切板 smoke 在正文始终不匹配时应按超时失败
    #[test]
    fn installed_clipboard_smoke_times_out_on_mismatched_observation() {
        let state = Arc::new(Mutex::new(InstalledSmokeFakeState {
            return_mismatch: true,
            ..InstalledSmokeFakeState::default()
        }));
        let result = run_installed_clipboard_smoke_with_ports(
            Box::new(InstalledSmokeFakeObserver {
                state: Arc::clone(&state),
            }),
            Box::new(InstalledSmokeFakeClipboard { state }),
            Duration::from_millis(50),
        );
        let error = result.expect_err("正文不匹配时 smoke 必须超时");
        assert_eq!(error.code, "clipboard_smoke_timeout");
    }

    /// 快捷键注册失败的日志、界面提示与能力说明不得透传原始依赖错误
    #[test]
    fn hotkey_failure_logs_and_notices_are_redacted() {
        let raw_message =
            "register hotkey from /Users/secret/private/hotkey.conf: clipboard-secret-body";
        for code in ["hotkey_conflict", "hotkey_unavailable"] {
            let error = PortError::new(code, raw_message);
            let log = hotkey_failure_log(&error);
            let (status, notice) = hotkey_failure_state(&error);

            assert!(log.contains(code));
            assert!(!log.contains("/Users/secret"));
            assert!(!log.contains("clipboard-secret-body"));

            if code == "hotkey_conflict" {
                assert_eq!(status, CapabilityStatus::Available);
                let (notice_code, message) = notice.expect("快捷键冲突应产生界面提示");
                assert_eq!(notice_code, code);
                assert!(message.contains(code));
                assert!(!message.contains("/Users/secret"));
                assert!(!message.contains("clipboard-secret-body"));
            } else {
                match status {
                    CapabilityStatus::Unavailable { reason } => {
                        assert_eq!(reason, CapabilityUnavailableReason::HotkeyUnavailable);
                    }
                    CapabilityStatus::Available => panic!("快捷键不可用时能力状态应为不可用"),
                }
                assert!(notice.is_none());
            }
        }
    }

    /// 输入或可重试的注册失败不得把整个快捷键能力永久标为不可用
    #[test]
    fn retryable_hotkey_failures_keep_capability_available() {
        let raw_message =
            "register hotkey from /Users/secret/private/hotkey.conf: clipboard-secret-body clipboard-secret-body";
        for code in ["hotkey_invalid", "hotkey_registration_failed"] {
            let error = PortError::new(code, raw_message);
            let (status, notice) = hotkey_failure_state(&error);

            assert_eq!(status, CapabilityStatus::Available);
            let (notice_code, message) = notice.expect("可重试失败应产生界面提示");
            assert_eq!(notice_code, code);
            assert!(message.contains(code));
            assert!(!message.contains("/Users/secret"));
            assert!(!message.contains("clipboard-secret-body"));

            let log = hotkey_failure_log(&error);
            assert!(log.contains(code));
            assert!(!log.contains("unavailable"));
            assert!(!log.contains("/Users/secret"));
            assert!(!log.contains("clipboard-secret-body"));
        }
    }

    /// 监听器与采集错误日志只保留稳定错误码，不输出路径或正文
    #[test]
    fn listener_and_observer_logs_are_redacted() {
        let raw_message = "observe /Users/secret/private/clipboard: clipboard-secret-body";
        let observer_error = PortError::new("clipboard_read_failed", raw_message);
        let listener_error = PortError::new("native_clipboard_unavailable", raw_message);

        let observer_log =
            lumaclip_gpui_shell::resident_support::clipboard_observer_log(&observer_error);
        let listener_log =
            lumaclip_gpui_shell::resident_support::macos_listener_unavailable_log(&listener_error);

        for (log, code) in [
            (observer_log, "clipboard_read_failed"),
            (listener_log, "native_clipboard_unavailable"),
        ] {
            assert!(log.contains(code));
            assert!(!log.contains("/Users/secret"));
            assert!(!log.contains("clipboard-secret-body"));
        }
    }

    /// 原生宿主失败时必须把脱敏错误返回给进程入口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[test]
    fn native_host_failure_returns_error() {
        let host_error = std::io::Error::other("native window open failed (window_open_failed)");
        let result = finish_native_host(Err::<(), _>(host_error));

        let error = result.expect_err("原生宿主失败时入口必须返回错误");
        assert!(error.to_string().contains("window_open_failed"));
    }

    /// 快捷键注册结果应同步到共享能力句柄，在线更换成功后能力状态保持可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn native_hotkey_port_updates_shared_capability_state() {
        let hotkey = lumaclip_application::fakes::FakeGlobalHotkey::default()
            .queue_registration_results([
                Ok(()),
                Err(PortError::new("hotkey_conflict", "快捷键已被占用")),
                Err(PortError::new("hotkey_invalid", "快捷键格式无效")),
                Err(PortError::new(
                    "hotkey_unavailable",
                    "当前平台缺少快捷键后端",
                )),
            ]);
        let capabilities = HotkeyCapabilityHandle::new(CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::HotkeyNotRegistered,
        });
        let mut port = NativeHotkeyPort::new(hotkey, capabilities.clone());

        assert!(port.register("Ctrl+Shift+V").is_ok());
        assert_eq!(capabilities.current(), CapabilityStatus::Available);

        let conflict = port
            .register("Ctrl+Alt+L")
            .expect_err("快捷键冲突应返回错误");
        assert_eq!(conflict.code, "hotkey_conflict");
        assert_eq!(capabilities.current(), CapabilityStatus::Available);

        let invalid = port
            .register("not-a-shortcut")
            .expect_err("无效快捷键应返回错误");
        assert_eq!(invalid.code, "hotkey_invalid");
        assert_eq!(capabilities.current(), CapabilityStatus::Available);

        let unavailable = port.register("Ctrl+Alt+L").expect_err("缺少后端应返回错误");
        assert_eq!(unavailable.code, "hotkey_unavailable");
        assert_eq!(
            capabilities.current(),
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyUnavailable,
            }
        );
    }

    /// 持久化的无效快捷键启动失败后，仍可经真实包装端口替换并持久化有效组合
    #[test]
    fn persisted_invalid_hotkey_can_be_reconfigured_after_startup_failure() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let data_dir = std::env::temp_dir().join(format!(
            "lumaclip-native-invalid-hotkey-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&data_dir).expect("创建测试数据目录失败");
        let store = SettingsStore::open_in_data_dir(&data_dir);
        let settings = AppSettings {
            hotkey: Some("not-a-shortcut".into()),
            ..AppSettings::default()
        };
        store.save(&settings).expect("写入无效快捷键设置失败");

        let startup_hotkey = preferred_startup_hotkey(
            store.load().settings.hotkey.as_deref(),
            DEFAULT_GLOBAL_HOTKEY,
        );
        assert_eq!(startup_hotkey, "not-a-shortcut");
        let capabilities = HotkeyCapabilityHandle::new(CapabilityStatus::Unavailable {
            reason: CapabilityUnavailableReason::HotkeyNotRegistered,
        });
        let hotkey = FakeGlobalHotkey::default().queue_registration_results([
            Err(PortError::new(
                "hotkey_invalid",
                "raw /Users/secret/private/hotkey.conf: clipboard-secret-body clipboard-secret-body",
            )),
            Ok(()),
        ]);
        let mut port = NativeHotkeyPort::new(hotkey, capabilities.clone());
        let error = port
            .register(&startup_hotkey)
            .expect_err("启动加载的无效快捷键应注册失败");
        assert_eq!(error.code, "hotkey_invalid");
        assert_eq!(capabilities.current(), CapabilityStatus::Available);
        let (_, notice) = hotkey_failure_state(&error);
        let (notice_code, message) = notice.expect("无效快捷键应产生启动提示");
        assert_eq!(notice_code, "hotkey_invalid");
        assert!(message.contains("hotkey_invalid"));
        assert!(!message.contains("/Users/secret"));
        assert!(!message.contains("clipboard-secret-body"));

        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            HotkeyCapabilitiesPort::new(PlatformCapabilities::available(), capabilities.clone()),
        )
        .with_settings(store.clone())
        .with_hotkey(port);
        assert_eq!(service.startup_hotkey(), Some("not-a-shortcut"));
        assert!(service.replace_global_hotkey("Ctrl+Alt+L").is_empty());
        assert_eq!(service.registered_hotkey(), Some("Ctrl+Alt+L"));
        assert_eq!(store.load().settings.hotkey.as_deref(), Some("Ctrl+Alt+L"));
        assert_eq!(capabilities.current(), CapabilityStatus::Available);

        std::fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
    }

    /// 瞬时后端失败更新能力句柄后，下一次显式替换仍应直接调用端口并恢复可用
    #[test]
    fn transient_unavailable_hotkey_can_be_retried() {
        let capabilities = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let hotkey = FakeGlobalHotkey::default().queue_registration_results([
            Err(PortError::new(
                "hotkey_unavailable",
                "当前平台暂时缺少快捷键后端",
            )),
            Ok(()),
        ]);
        let port = NativeHotkeyPort::new(hotkey, capabilities.clone());
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            HotkeyCapabilitiesPort::new(PlatformCapabilities::available(), capabilities.clone()),
        )
        .with_hotkey(port);

        assert_eq!(
            service.replace_global_hotkey("Ctrl+Alt+L"),
            vec![UiEvent::Error {
                code: clipboard_domain::ErrorCode::HotkeyUnavailable,
            }]
        );
        assert!(matches!(
            service.capabilities().global_hotkey,
            CapabilityStatus::Unavailable { .. }
        ));
        assert!(service.replace_global_hotkey("Ctrl+Alt+L").is_empty());
        assert_eq!(service.registered_hotkey(), Some("Ctrl+Alt+L"));
        assert_eq!(
            service.capabilities().global_hotkey,
            CapabilityStatus::Available
        );
    }

    /// helper 初始化失败时仅降级剪切板、来源应用及依赖来源应用的前台恢复能力，
    /// 辅助功能、自动粘贴与全局快捷键仍反映真实进程内探测结果
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[cfg(target_os = "macos")]
    #[test]
    fn missing_helper_scopes_degradation_to_helper_dependent_capabilities() {
        let (helper_clipboard, helper_source_app) = helper_unavailable_clipboard_and_source_app();
        let combined_authorized =
            lumaclip_application::macos::native::mac_host_capabilities_from_parts(
                helper_clipboard,
                helper_source_app,
                Some(true),
                true,
                true,
            );
        assert_eq!(
            combined_authorized.clipboard,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosClipboardHelperUnavailable,
            }
        );
        assert_eq!(
            combined_authorized.source_app,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosSourceAppUnavailable,
            }
        );
        assert_eq!(
            combined_authorized.foreground_window,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosSourceAppUnavailable,
            }
        );
        assert_eq!(
            combined_authorized.accessibility,
            CapabilityStatus::Available
        );
        assert_eq!(combined_authorized.auto_paste, CapabilityStatus::Available);

        let combined_denied = lumaclip_application::macos::native::mac_host_capabilities_from_parts(
            helper_clipboard,
            helper_source_app,
            Some(false),
            true,
            false,
        );
        assert_eq!(
            combined_denied.accessibility,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
            }
        );
        assert_eq!(
            combined_denied.auto_paste,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility,
            }
        );

        let hotkey = HotkeyCapabilityHandle::new(CapabilityStatus::Available);
        let port = native_capabilities_port(&hotkey, &None);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let snapshot = loop {
            let snapshot = port.snapshot();
            if snapshot.clipboard == helper_clipboard {
                break snapshot;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "等待 macOS helper 缺失后的精准能力快照发布超时"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        };

        let expected_host =
            lumaclip_application::macos::native::mac_host_capabilities_with_clipboard(
                helper_clipboard,
                helper_source_app,
            );
        assert_eq!(snapshot.clipboard, helper_clipboard);
        assert_eq!(snapshot.foreground_window, helper_source_app);
        assert_eq!(snapshot.auto_paste, expected_host.auto_paste);
        assert_eq!(snapshot.global_hotkey, CapabilityStatus::Available);
    }
}
