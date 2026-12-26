//! macOS 全局快捷键注册与注销的真实平台回归
//!
//! 该测试验证 `NativeGlobalHotkey` 能在真实系统后端完成注册和注销，而不只是解析快捷键文本
//! 真实平台用例默认标记为 ignored；使用 `--ignored` 显式运行时，后端不可用或所有候选
//! 组合均冲突都会直接失败
//!
//! @author LumaClip Contributors
//! @since 2026-12-24

#![cfg(all(target_os = "macos", feature = "native-hotkey"))]

use lumaclip_application::native_hotkey::NativeGlobalHotkey;
use lumaclip_application::{GlobalHotkeyPort, PortError};

/// 真实 macOS 全局快捷键测试使用的候选组合
const REAL_HOTKEY_CANDIDATES: &[&str] = &[
    "ctrl+alt+shift+F19",
    "ctrl+alt+shift+F18",
    "ctrl+alt+shift+F17",
    "ctrl+alt+shift+F16",
    "ctrl+alt+shift+F15",
    "ctrl+alt+shift+F14",
    "ctrl+alt+shift+F13",
    "ctrl+alt+shift+F12",
];

/// 真实快捷键候选必须全部可以解析，避免显式运行只因测试夹具写错而失败
#[test]
fn real_hotkey_candidates_are_parseable() {
    for candidate in REAL_HOTKEY_CANDIDATES {
        candidate
            .parse::<global_hotkey::hotkey::HotKey>()
            .expect("真实快捷键候选无法解析");
    }
}

/// 依次尝试候选快捷键组合，只对冲突换下一个组合
///
/// @param hotkey 全局快捷键端口
/// @param candidates 按优先级排列的候选组合
/// @return 首个成功注册的组合，遇到不可用或非法错误时立即返回，全部冲突时返回汇总错误
/// @throws PortError 非冲突错误或全部候选冲突时返回
fn register_available_hotkey<'a>(
    hotkey: &mut impl GlobalHotkeyPort,
    candidates: &[&'a str],
) -> Result<&'a str, PortError> {
    let mut conflicts = Vec::new();
    for &candidate in candidates {
        match hotkey.register(candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.code == "hotkey_conflict" => {
                conflicts.push(format!("{candidate}: {}", error.message));
            }
            Err(error) => return Err(error),
        }
    }

    Err(PortError::new(
        "hotkey_conflict",
        format!("没有可用的测试快捷键：{}", conflicts.join("；")),
    ))
}

/// 可注入注册结果的测试快捷键端口
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct FakeHotkeyPort {
    /// 按调用顺序返回的注册结果
    register_results: Vec<Result<(), PortError>>,
    /// 记录实际尝试过的快捷键
    attempted: Vec<String>,
}

impl FakeHotkeyPort {
    /// 创建带预设注册结果的测试端口
    ///
    /// @param register_results 每次注册依次返回的结果
    /// @return 可直接注入 helper 的测试端口
    fn new(register_results: Vec<Result<(), PortError>>) -> Self {
        Self {
            register_results,
            attempted: Vec::new(),
        }
    }
}

impl GlobalHotkeyPort for FakeHotkeyPort {
    fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
        self.attempted.push(shortcut.to_owned());
        if self.register_results.is_empty() {
            Ok(())
        } else {
            self.register_results.remove(0)
        }
    }

    fn unregister(&mut self) -> Result<(), PortError> {
        Ok(())
    }
}

/// 候选组合冲突时应尝试下一个候选并返回成功结果
#[test]
fn real_hotkey_selection_retries_conflicting_candidate() {
    let mut port = FakeHotkeyPort::new(vec![
        Err(PortError::new("hotkey_conflict", "组合已被占用")),
        Ok(()),
    ]);

    let selected = register_available_hotkey(&mut port, &["candidate-a", "candidate-b"])
        .expect("第二个候选应注册成功");

    assert_eq!(selected, "candidate-b");
    assert_eq!(port.attempted, ["candidate-a", "candidate-b"]);
}

/// 全局快捷键后端不可用时必须返回底层原因，不能静默当作通过
#[test]
fn real_hotkey_selection_fails_when_backend_is_unavailable() {
    let mut port = FakeHotkeyPort::new(vec![Err(PortError::new(
        "hotkey_unavailable",
        "当前会话没有可用的全局快捷键后端",
    ))]);

    let error = register_available_hotkey(&mut port, &["candidate-a", "candidate-b"])
        .expect_err("后端不可用时不得返回成功");

    assert_eq!(error.code, "hotkey_unavailable");
    assert_eq!(error.message, "当前会话没有可用的全局快捷键后端");
    assert_eq!(
        port.attempted,
        ["candidate-a"],
        "不可用错误不应被当成冲突继续重试"
    );
}

/// 所有候选组合均冲突时必须失败并保留每个组合的原因
#[test]
fn real_hotkey_selection_fails_after_all_candidates_conflict() {
    let mut port = FakeHotkeyPort::new(vec![
        Err(PortError::new("hotkey_conflict", "占用一")),
        Err(PortError::new("hotkey_conflict", "占用二")),
    ]);

    let error = register_available_hotkey(&mut port, &["candidate-a", "candidate-b"])
        .expect_err("所有候选冲突时不得返回成功");

    assert_eq!(error.code, "hotkey_conflict");
    assert!(error.message.contains("candidate-a: 占用一"));
    assert!(error.message.contains("candidate-b: 占用二"));
    assert_eq!(port.attempted, ["candidate-a", "candidate-b"]);
}

/// 显式执行时，真实 macOS 全局快捷键应可注册并在注销后清空状态
#[test]
#[ignore = "需要可用全局快捷键后端的交互式 macOS 桌面会话"]
fn native_global_hotkey_registers_and_unregisters() {
    let mut hotkey = NativeGlobalHotkey::new();
    let shortcut =
        register_available_hotkey(&mut hotkey, REAL_HOTKEY_CANDIDATES).unwrap_or_else(|error| {
            panic!(
                "真实 macOS 全局快捷键注册失败（后端可用={}，错误码={}）：{}",
                hotkey.is_available(),
                error.code,
                error.message
            )
        });

    assert!(
        hotkey.registered_hotkey().is_some(),
        "注册真实快捷键 {shortcut} 后应记录当前快捷键"
    );
    hotkey
        .unregister()
        .unwrap_or_else(|error| panic!("注销真实快捷键 {shortcut} 失败：{error:?}"));
    assert!(
        hotkey.registered_hotkey().is_none(),
        "注销真实快捷键 {shortcut} 后不应保留快捷键状态"
    );
}
