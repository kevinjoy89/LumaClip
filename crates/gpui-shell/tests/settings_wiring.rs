//! 应用设置与常驻壳接线回归测试
//!
//! 使用真实设置存储与 fake 平台端口验证启动加载、设置写回、写失败降级提示
//! 以及持久化全局快捷键优先于默认快捷键的启动行为
//!
//! @author LumaClip Contributors
//! @since 2026-12-26

use clipboard_domain::{ErrorCode, UiEvent};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeGlobalHotkey, FakeHistory,
};
use lumaclip_application::settings::{
    AppSettings, Locale as SettingsLocale, SettingsStore, ThemeMode as SettingsThemeMode,
};
use lumaclip_application::ApplicationService;
use lumaclip_gpui_shell::{
    GpuiResidentShell, Locale, ResidentEvent, ResidentRuntime, ShellInput, ThemeMode, TrayCommand,
    VisualTokens,
};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT_TEMP_DIR: AtomicUsize = AtomicUsize::new(0);

/// 默认全局快捷键文本
const DEFAULT_HOTKEY: &str = "CmdOrCtrl+Shift+V";

/// 测试使用的已持久化全局快捷键文本
const PERSISTED_HOTKEY: &str = "Ctrl+Alt+K";

/// 创建本次测试独占的临时数据目录
///
/// @param label 测试场景标签
/// @return 临时数据目录路径
fn temporary_data_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "lumaclip-settings-wiring-{label}-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&directory).expect("创建测试数据目录失败");
    directory
}

/// 使用指定设置存储构造接入 fake 端口的应用服务
///
/// @param store 真实设置存储
/// @param hotkey 可观察注册请求的 fake 快捷键端口
/// @return 已接入设置与快捷键端口的应用服务
fn service_with_store(store: SettingsStore, hotkey: FakeGlobalHotkey) -> ApplicationService {
    ApplicationService::new(
        FakeHistory::default(),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_hotkey(hotkey)
    .with_settings(store)
}

/// 使用临时数据目录构造默认设置的常驻壳
///
/// @param data_dir 临时数据目录
/// @return 接入了真实设置存储的常驻壳
fn shell_with_data_dir(data_dir: &Path) -> GpuiResidentShell {
    GpuiResidentShell::new(service_with_store(
        SettingsStore::open_in_data_dir(data_dir),
        FakeGlobalHotkey::default(),
    ))
}

/// 使用指定历史路径运行 `lumaclip` 二进制并收集输出
///
/// @param history_path 隔离历史文件路径
/// @param stdin_input 写入标准输入的命令文本
/// @return 标准输出与标准错误
fn run_lumaclip(history_path: &Path, stdin_input: &str) -> (String, String) {
    if let Some(parent) = history_path.parent() {
        fs::create_dir_all(parent).expect("创建历史目录失败");
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_lumaclip"))
        .env("LUMACLIP_HISTORY", history_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 lumaclip 二进制失败");
    child
        .stdin
        .take()
        .expect("stdin 管道不可用")
        .write_all(stdin_input.as_bytes())
        .expect("写入 stdin 失败");
    let output = child.wait_with_output().expect("等待 lumaclip 退出失败");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// 常驻壳启动时应从应用服务当前设置初始化自动粘贴、主题、语言与减少动效
#[test]
fn shell_initializes_from_persisted_settings() {
    let data_dir = temporary_data_dir("init");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let persisted = AppSettings {
        auto_paste_enabled: false,
        theme: SettingsThemeMode::Dark,
        locale: SettingsLocale::EnUs,
        reduced_motion: true,
        hotkey: Some(PERSISTED_HOTKEY.into()),
        auto_check_updates: false,
    };
    store.save(&persisted).expect("保存持久化设置失败");

    let shell = GpuiResidentShell::new(service_with_store(store, FakeGlobalHotkey::default()));

    assert!(
        !shell.view().auto_paste_enabled,
        "启动时应恢复关闭的自动粘贴"
    );
    assert_eq!(shell.ui_state().theme_mode, ThemeMode::Dark);
    assert_eq!(shell.ui_state().locale, Locale::EnUs);
    assert!(shell.ui_state().motion.reduced);
    assert_eq!(
        shell.ui_state().tokens,
        VisualTokens::for_theme(ThemeMode::Dark)
    );

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 设置页入口修改的偏好应立即写入真实设置存储并在重启后恢复
#[test]
fn settings_entry_points_persist_across_shell_restart() {
    let data_dir = temporary_data_dir("persist-restart");
    let mut shell = shell_with_data_dir(&data_dir);

    assert!(shell
        .handle_tray(TrayCommand::SetTheme(ThemeMode::Dark))
        .is_empty());
    assert!(shell
        .handle_tray(TrayCommand::SetLocale(Locale::EnUs))
        .is_empty());
    assert!(shell
        .handle_tray(TrayCommand::SetReducedMotion { enabled: true })
        .is_empty());
    assert!(shell
        .handle_tray(TrayCommand::SetAutoPaste { enabled: false })
        .is_empty());

    assert_eq!(shell.ui_state().theme_mode, ThemeMode::Dark);
    assert_eq!(shell.ui_state().locale, Locale::EnUs);
    assert!(shell.ui_state().motion.reduced);
    assert!(!shell.view().auto_paste_enabled);
    drop(shell);

    let reopened = shell_with_data_dir(&data_dir);
    assert_eq!(reopened.ui_state().theme_mode, ThemeMode::Dark);
    assert_eq!(reopened.ui_state().locale, Locale::EnUs);
    assert!(reopened.ui_state().motion.reduced);
    assert!(!reopened.view().auto_paste_enabled);

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 设置写入失败时壳入口应收到脱敏错误事件并保留本次运行的内存设置
#[test]
fn settings_write_failure_surfaces_error_and_keeps_in_memory_state() {
    let data_dir = temporary_data_dir("write-failure");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let mut shell = GpuiResidentShell::new(service_with_store(
        store.clone(),
        FakeGlobalHotkey::default(),
    ));
    fs::create_dir(store.path()).expect("占用设置路径以模拟写入失败");

    let theme_events = shell.handle_tray(TrayCommand::SetTheme(ThemeMode::Dark));
    assert!(
        theme_events.iter().any(|event| matches!(
            event,
            UiEvent::Error { code } if *code == ErrorCode::SettingsWriteFailed
        )),
        "主题写入失败应返回脱敏错误事件：{theme_events:?}"
    );
    assert_eq!(shell.ui_state().theme_mode, ThemeMode::Dark);
    let status = shell.ui_state().status_message.clone().unwrap_or_default();
    assert!(status.contains("settings_write_failed"), "{status}");
    assert!(!status.contains(&data_dir.to_string_lossy()[..]));

    let locale_events = shell.handle_tray(TrayCommand::SetLocale(Locale::EnUs));
    assert!(locale_events.iter().any(|event| matches!(
        event,
        UiEvent::Error { code } if *code == ErrorCode::SettingsWriteFailed
    )));
    assert_eq!(shell.ui_state().locale, Locale::EnUs);

    let motion_events = shell.handle_tray(TrayCommand::SetReducedMotion { enabled: true });
    assert!(motion_events.iter().any(|event| matches!(
        event,
        UiEvent::Error { code } if *code == ErrorCode::SettingsWriteFailed
    )));
    assert!(shell.ui_state().motion.reduced);

    let auto_paste_events = shell.handle_tray(TrayCommand::SetAutoPaste { enabled: false });
    assert!(auto_paste_events.iter().any(|event| matches!(
        event,
        UiEvent::Error { code } if *code == ErrorCode::SettingsWriteFailed
    )));
    assert!(!shell.view().auto_paste_enabled);

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 常驻运行时派发设置命令时应立即持久化并把写失败错误传播到视图
#[test]
fn resident_runtime_propagates_settings_persistence_and_write_errors() {
    let data_dir = temporary_data_dir("runtime-persist");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let (mut runtime, _handle) = ResidentRuntime::channel(GpuiResidentShell::new(
        service_with_store(store.clone(), FakeGlobalHotkey::default()),
    ));

    let events = runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetTheme(ThemeMode::Dark)));
    assert!(events.is_empty());
    assert_eq!(runtime.view().ui.theme_mode, ThemeMode::Dark);
    assert_eq!(store.load().settings.theme, SettingsThemeMode::Dark);

    let failing_dir = temporary_data_dir("runtime-write-failure");
    let failing_store = SettingsStore::open_in_data_dir(&failing_dir);
    let (mut failing_runtime, _handle) = ResidentRuntime::channel(GpuiResidentShell::new(
        service_with_store(failing_store.clone(), FakeGlobalHotkey::default()),
    ));
    fs::create_dir(failing_store.path()).expect("占用设置路径以模拟写入失败");

    let events = failing_runtime.dispatch(ResidentEvent::Tray(TrayCommand::SetAutoPaste {
        enabled: false,
    }));
    assert!(events.iter().any(|event| matches!(
        event,
        UiEvent::Error { code } if *code == ErrorCode::SettingsWriteFailed
    )));
    assert!(!failing_runtime.view().auto_paste_enabled);
    let status = failing_runtime
        .view()
        .ui
        .status_message
        .clone()
        .unwrap_or_default();
    assert!(status.contains("settings_write_failed"), "{status}");
    assert!(!status.contains(&failing_dir.to_string_lossy()[..]));

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
    fs::remove_dir_all(failing_dir).expect("清理测试数据目录失败");
}

/// 启动注册全局快捷键时应优先使用持久化配置且不得被默认快捷键覆盖
#[test]
fn global_hotkey_registration_prefers_persisted_shortcut() {
    let data_dir = temporary_data_dir("hotkey-persisted");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    store
        .save(&AppSettings {
            hotkey: Some(PERSISTED_HOTKEY.into()),
            ..AppSettings::default()
        })
        .expect("保存持久化快捷键失败");
    let hotkey = FakeGlobalHotkey::default();
    let registrations = hotkey.registrations.clone();
    let mut shell = GpuiResidentShell::new(service_with_store(store.clone(), hotkey));

    let events = shell.handle_input(ShellInput::GlobalHotkey);

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, UiEvent::Error { .. })),
        "持久化快捷键注册不应失败：{events:?}"
    );
    assert!(shell.view().quick_picker_visible);
    assert_eq!(shell.ui_state().registered_hotkey, PERSISTED_HOTKEY);
    assert_eq!(
        registrations.lock().expect("注册记录锁不应中毒").as_slice(),
        [PERSISTED_HOTKEY.to_owned()]
    );
    assert_eq!(
        store.load().settings.hotkey.as_deref(),
        Some(PERSISTED_HOTKEY)
    );

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 未配置持久化快捷键时启动注册应使用默认快捷键
#[test]
fn global_hotkey_registration_uses_default_when_unconfigured() {
    let data_dir = temporary_data_dir("hotkey-default");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let hotkey = FakeGlobalHotkey::default();
    let registrations = hotkey.registrations.clone();
    let mut shell = GpuiResidentShell::new(service_with_store(store, hotkey));

    let events = shell.handle_input(ShellInput::GlobalHotkey);

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, UiEvent::Error { .. })),
        "默认快捷键注册不应失败：{events:?}"
    );
    assert_eq!(shell.ui_state().registered_hotkey, DEFAULT_HOTKEY);
    assert_eq!(
        registrations.lock().expect("注册记录锁不应中毒").as_slice(),
        [DEFAULT_HOTKEY.to_owned()]
    );

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 启动加载设置发生降级时应关闭自动粘贴并在视图状态中展示脱敏诊断
#[test]
fn degraded_settings_enter_shell_status_without_leaking_details() {
    let data_dir = temporary_data_dir("degraded-status");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let secret_body = "clipboard-secret-body";
    let secret_path = "/Users/secret/private/clip.txt";
    fs::write(
        store.path(),
        format!(
            "version=1\nauto_paste_enabled=true\ntheme=dark\nlocale=en-US\nreduced_motion=true\nhotkey={secret_path} {secret_body}"
        ),
    )
    .expect("写入损坏设置文件失败");

    let shell = GpuiResidentShell::new(service_with_store(store, FakeGlobalHotkey::default()));

    assert!(!shell.view().auto_paste_enabled, "降级设置必须关闭自动粘贴");
    let status = shell.ui_state().status_message.clone().unwrap_or_default();
    assert!(status.contains("settings_corrupt"), "{status}");
    assert!(!status.contains(secret_path), "{status}");
    assert!(!status.contains(secret_body), "{status}");
    assert!(
        !status.contains(&data_dir.to_string_lossy()[..]),
        "{status}"
    );

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 常驻二进制启动时应展示脱敏的设置降级提示且不泄露路径或设置内容
#[test]
fn lumaclip_binary_reports_corrupt_settings_without_leaking_contents() {
    let data_dir = temporary_data_dir("binary-corrupt");
    let history_path = data_dir.join("history");
    let settings_path = data_dir.join("settings");
    let secret_body = "clipboard-secret-body";
    let secret_path = "/Users/secret/private/clip.txt";
    let partial = format!(
        "version=1\nauto_paste_enabled=false\ntheme=dark\nlocale=en-US\nreduced_motion=true\nhotkey={secret_path} {secret_body}"
    );
    fs::write(&settings_path, partial).expect("写入损坏设置文件失败");

    let (stdout, stderr) = run_lumaclip(&history_path, "quit\n");

    assert!(stdout.is_empty(), "设置降级提示不应写入 stdout：{stdout}");
    assert!(
        stderr.contains("settings_corrupt"),
        "stderr 缺少设置降级错误码：{stderr}"
    );
    assert!(!stderr.contains(secret_path), "stderr 泄露路径：{stderr}");
    assert!(
        !stderr.contains(secret_body),
        "stderr 泄露设置内容：{stderr}"
    );
    assert!(!stderr.contains("hotkey="), "stderr 泄露原始设置：{stderr}");

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 常驻二进制正常启动不应改写已持久化的设置文件
#[test]
fn lumaclip_binary_keeps_valid_persisted_settings_unchanged() {
    let data_dir = temporary_data_dir("binary-valid");
    let history_path = data_dir.join("history");
    let settings_path = data_dir.join("settings");
    let persisted = AppSettings {
        auto_paste_enabled: false,
        theme: SettingsThemeMode::Dark,
        locale: SettingsLocale::EnUs,
        reduced_motion: true,
        hotkey: Some(PERSISTED_HOTKEY.into()),
        auto_check_updates: false,
    };
    SettingsStore::open(&settings_path)
        .save(&persisted)
        .expect("写入有效设置文件失败");
    let before = fs::read_to_string(&settings_path).expect("读取设置文件失败");

    let (stdout, stderr) = run_lumaclip(&history_path, "quit\n");

    assert!(stdout.is_empty(), "正常启动不应写入 stdout：{stdout}");
    assert!(
        !stderr.contains("settings_"),
        "有效设置不应产生降级提示：{stderr}"
    );
    assert_eq!(
        fs::read_to_string(&settings_path).expect("重新读取设置文件失败"),
        before,
        "启动流程不得用默认快捷键覆盖持久化设置"
    );

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}
