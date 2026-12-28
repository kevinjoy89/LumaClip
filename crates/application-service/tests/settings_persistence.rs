//! 应用设置持久化与安全降级的集成测试
//!
//! 该文件通过应用服务公共接口验证设置在重启、损坏文件和不可写目录下的行为
//!
//! @author LumaClip Contributors
//! @since 2026-12-24

use clipboard_domain::{
    ClipKind, ClipRecord, ErrorCode, PasteMode, SensitiveState, UiCommand, UiEvent,
};
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeDiagnostics, FakeForeground,
    FakeGlobalHotkey, FakeHistory,
};
use lumaclip_application::settings::{AppSettings, Locale, SettingsStore, ThemeMode};
use lumaclip_application::{
    ApplicationService, CapabilityUnavailableReason, ClipboardObservation, PortError,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 创建本次测试独占的临时数据目录
///
/// @param label 测试场景标签
/// @return 临时数据目录路径
fn temporary_data_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
    let directory = std::env::temp_dir().join(format!(
        "lumaclip-settings-{label}-{}-{nonce}-{sequence}",
        std::process::id()
    ));
    fs::create_dir_all(&directory).expect("创建测试数据目录失败");
    directory
}

/// 创建测试用的普通文本历史条目
///
/// @param id 条目标识
/// @return 普通文本条目
fn test_record(id: i64) -> ClipRecord {
    ClipRecord {
        id,
        kind: ClipKind::Text,
        preview: format!("item-{id}"),
        plain_text: Some(format!("item-{id}")),
        source_app: None,
        created_at_ms: 0,
        last_used_at_ms: None,
        pinned: false,
        sensitive: SensitiveState::Normal,
    }
}

/// 使用显式数据目录构造应用服务
///
/// @param data_dir 测试数据目录
/// @param record 历史端口预置条目
/// @return 已接入设置存储的应用服务
fn service_with_settings(data_dir: &PathBuf, record: ClipRecord) -> ApplicationService {
    ApplicationService::new(
        FakeHistory::with_record(record),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_settings(SettingsStore::open_in_data_dir(data_dir))
}

/// 关闭自动粘贴后重启仍保持关闭，并跳过自动粘贴模拟
#[test]
fn disabled_auto_paste_survives_restart_without_reenabling() {
    let data_dir = temporary_data_dir("auto-paste-restart");
    let record = test_record(1);

    let mut first_run = service_with_settings(&data_dir, record.clone());
    assert!(first_run.auto_paste_enabled());
    assert!(first_run.set_auto_paste_enabled(false).is_empty());
    assert!(!first_run.auto_paste_enabled());
    drop(first_run);

    let mut second_run = service_with_settings(&data_dir, record.clone());
    assert!(
        !second_run.auto_paste_enabled(),
        "重启后自动粘贴不应恢复为默认启用"
    );
    let events = second_run.handle(UiCommand::Select {
        id: record.id,
        mode: PasteMode::Default,
    });
    assert_eq!(
        events,
        vec![UiEvent::ClipboardWriteCompleted { id: record.id }]
    );

    assert!(second_run.set_auto_paste_enabled(true).is_empty());
    drop(second_run);
    let third_run = service_with_settings(&data_dir, record);
    assert!(third_run.auto_paste_enabled());

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 主题、语言与减少动效设置跨重启恢复
#[test]
fn appearance_and_motion_preferences_survive_restart() {
    let data_dir = temporary_data_dir("appearance-restart");
    let record = test_record(2);

    let mut first_run = service_with_settings(&data_dir, record.clone());
    assert_eq!(first_run.settings().theme, ThemeMode::System);
    assert_eq!(first_run.settings().locale, Locale::ZhCn);
    assert!(!first_run.settings().reduced_motion);
    assert!(first_run.set_theme_mode(ThemeMode::Dark).is_empty());
    assert!(first_run.set_locale(Locale::EnUs).is_empty());
    assert!(first_run.set_reduced_motion(true).is_empty());
    drop(first_run);

    let second_run = service_with_settings(&data_dir, record);
    assert_eq!(second_run.settings().theme, ThemeMode::Dark);
    assert_eq!(second_run.settings().locale, Locale::EnUs);
    assert!(second_run.settings().reduced_motion);
    assert!(second_run.auto_paste_enabled());

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 用户配置的全局快捷键跨重启作为启动首选值恢复，而不是回到默认快捷键
#[test]
fn startup_uses_persisted_hotkey_instead_of_default() {
    let data_dir = temporary_data_dir("hotkey-restart");
    let record = test_record(3);

    let mut first_run = ApplicationService::new(
        FakeHistory::with_record(record.clone()),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_settings(SettingsStore::open_in_data_dir(&data_dir))
    .with_hotkey(FakeGlobalHotkey::default());
    assert!(first_run.startup_hotkey().is_none());
    assert!(first_run.replace_global_hotkey("Ctrl+Shift+V").is_empty());
    assert_eq!(first_run.startup_hotkey(), Some("Ctrl+Shift+V"));
    drop(first_run);

    let mut second_run = ApplicationService::new(
        FakeHistory::with_record(record),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_settings(SettingsStore::open_in_data_dir(&data_dir))
    .with_hotkey(FakeGlobalHotkey::default());
    assert_eq!(
        second_run.startup_hotkey(),
        Some("Ctrl+Shift+V"),
        "启动加载应优先使用持久化快捷键而非默认快捷键"
    );
    assert!(second_run.registered_hotkey().is_none());
    let persisted_hotkey = second_run
        .startup_hotkey()
        .expect("持久化快捷键应存在")
        .to_owned();
    assert!(second_run
        .register_global_hotkey(persisted_hotkey)
        .is_empty());
    assert_eq!(second_run.registered_hotkey(), Some("Ctrl+Shift+V"));

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 持久化的无效快捷键导致启动失败后，用户仍可在应用内替换为有效组合
#[test]
fn persisted_invalid_hotkey_can_be_replaced_after_startup_failure() {
    let data_dir = temporary_data_dir("hotkey-invalid-restart");
    let record = test_record(4);
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let settings = AppSettings {
        hotkey: Some("not-a-shortcut".into()),
        ..AppSettings::default()
    };
    store.save(&settings).expect("写入无效快捷键设置失败");
    let hotkey = FakeGlobalHotkey::default();
    let registrations = hotkey.registrations.clone();
    let mut service = ApplicationService::new(
        FakeHistory::with_record(record),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::degraded(
            "global_hotkey",
            CapabilityUnavailableReason::HotkeyUnavailable,
        ),
    )
    .with_settings(store.clone())
    .with_hotkey(hotkey);

    assert_eq!(service.startup_hotkey(), Some("not-a-shortcut"));
    assert!(service.replace_global_hotkey("Ctrl+Alt+L").is_empty());
    assert_eq!(service.registered_hotkey(), Some("Ctrl+Alt+L"));
    assert_eq!(store.load().settings.hotkey.as_deref(), Some("Ctrl+Alt+L"));
    assert_eq!(
        registrations.lock().expect("测试锁不应失败").as_slice(),
        &["Ctrl+Alt+L"]
    );

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 缺失设置文件时使用规格默认值且不产生降级诊断
#[test]
fn missing_settings_file_uses_defaults_without_degradation() {
    let data_dir = temporary_data_dir("missing");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let loaded = store.load();
    assert!(!loaded.is_degraded());
    assert_eq!(loaded.settings, AppSettings::default());
    assert!(loaded.settings.auto_paste_enabled);
    assert_eq!(loaded.settings.theme, ThemeMode::System);
    assert_eq!(loaded.settings.locale, Locale::ZhCn);
    assert!(!loaded.settings.reduced_motion);
    assert!(loaded.settings.hotkey.is_none());

    let diagnostics = FakeDiagnostics::default();
    let diagnostic_events = diagnostics.events.clone();
    let mut service =
        service_with_settings(&data_dir, test_record(4)).with_diagnostics(diagnostics);
    assert!(service.auto_paste_enabled());
    assert!(service.settings_degradation().is_none());
    assert!(diagnostic_events.lock().unwrap().is_empty());
    assert!(service.set_auto_paste_enabled(false).is_empty());

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 损坏与部分写入的设置安全降级且诊断不泄露路径或原始内容
#[test]
fn corrupt_and_partial_settings_degrade_safely_with_redacted_diagnostics() {
    let data_dir = temporary_data_dir("corrupt");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let partial = "version=1\nauto_paste_enabled=false\ntheme=dark\nlocale=en-US\nreduced_motion=true\nhotkey=Ctrl+Sh";
    fs::write(store.path(), partial).unwrap();

    let loaded = store.load();
    assert_eq!(loaded.settings, AppSettings::degraded_fallback());
    assert!(!loaded.settings.auto_paste_enabled);
    assert_eq!(loaded.settings.theme, ThemeMode::System);
    assert_eq!(
        loaded.degradation.as_ref().map(|value| value.code.as_str()),
        Some("settings_corrupt")
    );

    let diagnostics = FakeDiagnostics::default();
    let diagnostic_events = diagnostics.events.clone();
    let record = test_record(5);
    let mut service = ApplicationService::new(
        FakeHistory::with_record(record.clone()),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_diagnostics(diagnostics)
    .with_settings(SettingsStore::open_in_data_dir(&data_dir));
    assert!(!service.auto_paste_enabled());
    assert_eq!(
        service
            .settings_degradation()
            .map(|item| item.code.as_str()),
        Some("settings_corrupt")
    );
    let events = service.handle(UiCommand::Select {
        id: record.id,
        mode: PasteMode::Default,
    });
    assert_eq!(
        events,
        vec![UiEvent::ClipboardWriteCompleted { id: record.id }]
    );

    {
        let recorded = diagnostic_events.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].code, "settings_corrupt");
        let path_marker = data_dir.to_string_lossy();
        assert!(!recorded[0].message.contains(path_marker.as_ref()));
        assert!(!recorded[0].message.contains("hotkey=Ctrl+Sh"));
        assert!(!recorded[0].message.contains(partial));
    }
    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 未知版本设置文件保持原样并在重启时使用安全降级
#[test]
fn unsupported_settings_version_degrades_without_overwriting_file() {
    let data_dir = temporary_data_dir("unknown-version");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let future_contents = "version=99\nauto_paste_enabled=true\ntheme=light\n";
    fs::write(store.path(), future_contents).unwrap();

    let loaded = store.load();
    assert_eq!(loaded.settings, AppSettings::degraded_fallback());
    assert_eq!(
        loaded.degradation.as_ref().map(|value| value.code.as_str()),
        Some("settings_version_unsupported")
    );
    assert_eq!(fs::read_to_string(store.path()).unwrap(), future_contents);

    let diagnostics = FakeDiagnostics::default();
    let diagnostic_events = diagnostics.events.clone();
    let service = service_with_settings(&data_dir, test_record(6)).with_diagnostics(diagnostics);
    assert!(!service.auto_paste_enabled());
    assert_eq!(
        service
            .settings_degradation()
            .map(|value| value.code.as_str()),
        Some("settings_version_unsupported")
    );
    assert_eq!(
        diagnostic_events.lock().unwrap().as_slice(),
        &[lumaclip_application::DiagnosticEvent {
            code: "settings_version_unsupported".into(),
            message: "设置文件版本不受支持，自动粘贴已关闭并采用安全默认值".into(),
        }]
    );

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 设置路径无法读取为文件时降级为关闭自动粘贴并返回脱敏读取诊断
#[test]
fn unreadable_settings_file_degrades_with_redacted_diagnostics() {
    let data_dir = temporary_data_dir("unreadable");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    fs::create_dir(store.path()).unwrap();

    let loaded = store.load();
    assert_eq!(loaded.settings, AppSettings::degraded_fallback());
    assert_eq!(
        loaded.degradation.as_ref().map(|value| value.code.as_str()),
        Some("settings_read_failed")
    );

    let diagnostics = FakeDiagnostics::default();
    let diagnostic_events = diagnostics.events.clone();
    let service = service_with_settings(&data_dir, test_record(7)).with_diagnostics(diagnostics);
    assert!(!service.auto_paste_enabled());
    let path_marker = data_dir.to_string_lossy();
    let recorded = diagnostic_events.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].code, "settings_read_failed");
    assert!(!recorded[0].message.contains(path_marker.as_ref()));

    drop(recorded);
    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 判断字节序列中是否包含指定文本
///
/// @param haystack 待搜索字节
/// @param needle 需要排除的文本
/// @return 包含时返回 `true`
fn contains_bytes(haystack: &[u8], needle: &str) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
}

/// 设置在显式目录中以版本化格式原子写入并限制文件权限
#[test]
fn settings_file_is_versioned_atomic_and_private() {
    let data_dir = temporary_data_dir("atomic");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let settings = AppSettings {
        auto_paste_enabled: false,
        theme: ThemeMode::Dark,
        locale: Locale::EnUs,
        reduced_motion: true,
        hotkey: Some("Ctrl+Shift+V".into()),
        auto_check_updates: false,
    };
    store.save(&settings).unwrap();

    let contents = fs::read_to_string(store.path()).unwrap();
    assert_eq!(
        contents,
        "version=1\nauto_paste_enabled=false\ntheme=dark\nlocale=en-US\nreduced_motion=true\nhotkey=Ctrl+Shift+V\nauto_check_updates=false\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "设置文件应仅允许当前用户读写");
    }
    let mut names = fs::read_dir(&data_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, vec!["settings"]);

    let updated = AppSettings {
        auto_paste_enabled: true,
        theme: ThemeMode::Light,
        ..settings
    };
    store.save(&updated).unwrap();
    assert_eq!(
        fs::read_to_string(store.path()).unwrap(),
        "version=1\nauto_paste_enabled=true\ntheme=light\nlocale=en-US\nreduced_motion=true\nhotkey=Ctrl+Shift+V\nauto_check_updates=false\n"
    );
    let mut names = fs::read_dir(&data_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, vec!["settings"]);

    fs::write(data_dir.join("settings.tmp.stale"), "version=1\ntruncated").unwrap();
    let loaded = store.load();
    assert!(!loaded.is_degraded());
    assert_eq!(loaded.settings, updated);

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 设置写入失败时返回脱敏错误事件与诊断，同时保留本次运行的内存设置
#[cfg(unix)]
#[test]
fn unwritable_settings_directory_reports_error_and_keeps_in_memory_change() {
    use std::os::unix::fs::PermissionsExt;

    let data_dir = temporary_data_dir("unwritable");
    let diagnostics = FakeDiagnostics::default();
    let diagnostic_events = diagnostics.events.clone();
    let record = test_record(8);
    let mut service = ApplicationService::new(
        FakeHistory::with_record(record.clone()),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_settings(SettingsStore::open_in_data_dir(&data_dir))
    .with_diagnostics(diagnostics);
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o500)).unwrap();

    let events = service.set_auto_paste_enabled(false);
    assert_eq!(
        events,
        vec![UiEvent::Error {
            code: ErrorCode::SettingsWriteFailed,
        }]
    );
    assert!(!service.auto_paste_enabled());
    let selection = service.handle(UiCommand::Select {
        id: record.id,
        mode: PasteMode::Default,
    });
    assert_eq!(
        selection,
        vec![UiEvent::ClipboardWriteCompleted { id: record.id }]
    );

    let dir_marker = data_dir.to_string_lossy();
    let recorded = diagnostic_events.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].code, "settings_write_failed");
    assert!(!recorded[0].message.contains(dir_marker.as_ref()));
    assert!(!recorded[0].message.contains("item-8"));
    drop(recorded);
    assert!(!SettingsStore::open_in_data_dir(&data_dir).path().exists());

    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 父路径是普通文件时保存失败也必须返回脱敏写入错误
#[test]
fn settings_save_failure_under_file_parent_is_redacted() {
    let data_dir = temporary_data_dir("blocked-parent");
    let blocker = data_dir.join("not-a-directory");
    fs::write(&blocker, "blocking file").unwrap();
    let store = SettingsStore::open_in_data_dir(&blocker);
    let error = store
        .save(&AppSettings::default())
        .expect_err("父路径不是目录时保存应失败");
    assert_eq!(error.code, "settings_write_failed");
    assert_eq!(
        error.message,
        "设置文件无法保存，本次运行继续使用内存中的设置"
    );
    assert!(!error.message.contains(data_dir.to_string_lossy().as_ref()));

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 快捷键冲突不会静默改写已持久化的快捷键
#[test]
fn hotkey_conflict_does_not_replace_persisted_shortcut() {
    let data_dir = temporary_data_dir("hotkey-conflict");
    let record = test_record(9);
    let hotkey = FakeGlobalHotkey::default().queue_registration_results([
        Ok(()),
        Err(PortError::new("hotkey_conflict", "快捷键已被占用")),
        Ok(()),
    ]);
    let mut service = ApplicationService::new(
        FakeHistory::with_record(record.clone()),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_settings(SettingsStore::open_in_data_dir(&data_dir))
    .with_hotkey(hotkey);

    assert!(service.replace_global_hotkey("Ctrl+Shift+V").is_empty());
    assert_eq!(
        service.replace_global_hotkey("Ctrl+Alt+L"),
        vec![UiEvent::Error {
            code: ErrorCode::HotkeyConflict,
        }]
    );
    assert_eq!(service.registered_hotkey(), Some("Ctrl+Shift+V"));
    assert_eq!(service.settings().hotkey.as_deref(), Some("Ctrl+Shift+V"));

    let reopened =
        service_with_settings(&data_dir, record).with_hotkey(FakeGlobalHotkey::default());
    assert_eq!(reopened.startup_hotkey(), Some("Ctrl+Shift+V"));
    drop(service);
    drop(reopened);
    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 设置持久化内容与诊断不包含剪贴板正文或敏感路径
#[test]
fn settings_persistence_and_diagnostics_do_not_contain_clipboard_content_or_paths() {
    let data_dir = temporary_data_dir("privacy");
    let clipboard_body = "clipboard-body-must-not-enter-settings";
    let path_marker = data_dir.to_string_lossy().into_owned();
    let diagnostics = FakeDiagnostics::default();
    let diagnostic_events = diagnostics.events.clone();
    let mut service = ApplicationService::new(
        FakeHistory::default(),
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    )
    .with_settings(SettingsStore::open_in_data_dir(&data_dir))
    .with_diagnostics(diagnostics);

    let _ = service.capture(ClipboardObservation::new(clipboard_body, None, 1));
    assert!(service.set_auto_paste_enabled(false).is_empty());
    assert!(service.set_theme_mode(ThemeMode::Dark).is_empty());
    assert!(service.set_locale(Locale::EnUs).is_empty());
    assert!(service.set_reduced_motion(true).is_empty());

    let settings_path = SettingsStore::open_in_data_dir(&data_dir).path().to_owned();
    let settings_bytes = fs::read(&settings_path).unwrap();
    assert!(!contains_bytes(&settings_bytes, clipboard_body));
    assert!(!contains_bytes(&settings_bytes, &path_marker));
    assert_eq!(
        String::from_utf8(settings_bytes).unwrap(),
        "version=1\nauto_paste_enabled=false\ntheme=dark\nlocale=en-US\nreduced_motion=true\nhotkey=\nauto_check_updates=false\n"
    );
    let recorded = diagnostic_events.lock().unwrap();
    for event in recorded.iter() {
        assert!(!event.message.contains(clipboard_body));
        assert!(!event.message.contains(&path_marker));
    }
    drop(recorded);
    drop(service);

    let corrupt_dir = temporary_data_dir("privacy-corrupt");
    let corrupt_store = SettingsStore::open_in_data_dir(&corrupt_dir);
    fs::write(
        corrupt_store.path(),
        format!("version=1\nauto_paste_enabled={clipboard_body}\nsecret={path_marker}\n"),
    )
    .unwrap();
    let loaded = corrupt_store.load();
    let degradation = loaded.degradation.expect("损坏设置应返回降级诊断");
    assert_eq!(degradation.code, "settings_corrupt");
    assert!(!degradation.message.contains(clipboard_body));
    assert!(!degradation.message.contains(&path_marker));

    fs::remove_dir_all(corrupt_dir).expect("清理测试数据目录失败");
    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 多种畸形设置文件都安全降级为损坏诊断，且不回显原始内容
#[test]
fn malformed_settings_variants_degrade_as_corrupt() {
    let data_dir = temporary_data_dir("malformed");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let valid_body =
        "auto_paste_enabled=false\ntheme=dark\nlocale=en-US\nreduced_motion=true\nhotkey=\n";
    let oversized = format!("version=1\n{}", "x".repeat(70_000));
    let variants: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"version=bad\nauto_paste_enabled=false\n".to_vec(),
        format!("version=1\nunknown_key={valid_body}").into_bytes(),
        format!("version=1\n{valid_body}theme=dark\n").into_bytes(),
        "version=1\nauto_paste_enabled=false\ntheme=dark\nlocale=en-US\nreduced_motion=true\n"
            .as_bytes()
            .to_vec(),
        format!("version=1\n{}", valid_body.replace("false", "maybe")).into_bytes(),
        format!("version=1\n{}", valid_body.replace("en-US", "fr-FR")).into_bytes(),
        oversized.into_bytes(),
        vec![0xff, 0xfe, 0xfd],
    ];
    for (index, contents) in variants.iter().enumerate() {
        fs::write(store.path(), contents).unwrap();
        let loaded = store.load();
        assert_eq!(
            loaded.settings,
            AppSettings::degraded_fallback(),
            "第 {index} 个畸形设置未降级为安全默认值"
        );
        let degradation = loaded.degradation.expect("畸形设置应返回降级诊断");
        assert_eq!(
            degradation.code, "settings_corrupt",
            "第 {index} 个畸形设置"
        );
        let text = String::from_utf8_lossy(contents);
        if !text.is_empty() {
            assert!(!degradation.message.contains(text.as_ref()));
        }
        assert!(!degradation
            .message
            .contains(data_dir.to_string_lossy().as_ref()));
    }

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 不可写导致保存失败时既有设置文件保持完整，不会被部分覆盖
#[cfg(unix)]
#[test]
fn failed_save_preserves_existing_settings_file() {
    use std::os::unix::fs::PermissionsExt;

    let data_dir = temporary_data_dir("failed-save-preserve");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let original = AppSettings {
        auto_paste_enabled: false,
        theme: ThemeMode::Dark,
        ..AppSettings::default()
    };
    store.save(&original).unwrap();
    let before = fs::read(store.path()).unwrap();
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o500)).unwrap();

    let mut replacement = original.clone();
    replacement.auto_paste_enabled = true;
    let error = store
        .save(&replacement)
        .expect_err("只读目录中的保存必须返回错误");
    assert_eq!(error.code, "settings_write_failed");
    assert_eq!(fs::read(store.path()).unwrap(), before);
    let loaded = store.load();
    assert!(!loaded.is_degraded());
    assert!(!loaded.settings.auto_paste_enabled);

    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let mut names = fs::read_dir(&data_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, vec!["settings"]);
    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}

/// 缺少 `auto_check_updates` 字段的旧版 v1 设置文件应向后兼容并默认关闭自动检查
#[test]
fn legacy_settings_without_auto_check_updates_defaults_to_false() {
    let data_dir = temporary_data_dir("legacy-auto-check");
    let store = SettingsStore::open_in_data_dir(&data_dir);
    let legacy = "version=1\nauto_paste_enabled=false\ntheme=dark\nlocale=en-US\nreduced_motion=true\nhotkey=Ctrl+Shift+V\n";
    fs::write(store.path(), legacy).unwrap();

    let loaded = store.load();
    assert!(!loaded.is_degraded());
    assert!(!loaded.settings.auto_check_updates);
    assert!(!loaded.settings.auto_paste_enabled);
    assert_eq!(loaded.settings.theme, ThemeMode::Dark);
    assert_eq!(loaded.settings.locale, Locale::EnUs);
    assert!(loaded.settings.reduced_motion);
    assert_eq!(loaded.settings.hotkey.as_deref(), Some("Ctrl+Shift+V"));

    let mut service = service_with_settings(&data_dir, test_record(99));
    assert!(!service.settings().auto_check_updates);
    assert!(service.set_auto_check_updates(true).is_empty());
    drop(service);

    let reloaded = store.load();
    assert!(!reloaded.is_degraded());
    assert!(reloaded.settings.auto_check_updates);

    fs::remove_dir_all(data_dir).expect("清理测试数据目录失败");
}
