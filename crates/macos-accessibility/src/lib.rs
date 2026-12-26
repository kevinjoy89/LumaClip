#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

use std::fmt;
use std::time::Duration;

/// 查询当前进程是否拥有 macOS Accessibility 辅助功能授权
///
/// 该函数是 ApplicationServices 框架中 `Boolean AXIsProcessTrusted(void)` 的安全封装
/// 系统函数没有参数，返回 Apple `Boolean`（`unsigned char`），本 crate 按 C ABI 将
/// `extern "C"` 声明为 `fn AXIsProcessTrusted() -> u8`，再以 `!= 0` 显式转换为 Rust `bool`，
/// 避免把 C 布尔返回值直接映射为 Rust `bool`，授权结果只针对当前进程身份，不能用其它进程或
/// System Events 查询结果替代
///
/// 线程安全：`AXIsProcessTrusted` 只读取当前进程的 TCC 授权状态，不依赖 AppKit 主线程
/// 对象，也没有调用方可见的可变全局状态，因此可从任意线程调用，系统查询可能需要访问
/// 权限服务，调用方应避免在紧密循环中高频探测
///
/// 非 macOS 构建不提供该平台授权概念，返回 `None` 表示能力不可用
///
/// @return macOS 上返回 `Some(是否已授权)`，非 macOS 返回 `None`
/// @author LumaClip Contributors
/// @since 2026-12-24
#[must_use]
pub fn is_process_trusted() -> Option<bool> {
    platform::is_process_trusted()
}

/// 判断当前线程是否处于进程主线程
///
/// 前台窗口捕获、校验、动作与释放都必须在主线程执行；应用层可在进入 AppKit 调用前使用
/// 该查询保持与 Accessibility 包装层一致的主线程模型
///
/// @return 当前线程是进程主线程时返回 `true`，非 macOS 返回 `false`
/// @author LumaClip Contributors
/// @since 2026-12-25
#[must_use]
pub fn is_process_main_thread() -> bool {
    platform::is_process_main_thread()
}

/// Accessibility 窗口操作稳定错误分类
///
/// 分类只包含稳定语义或 Apple AX 错误码整数，不携带窗口标题、路径、正文等敏感内容
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AxError {
    /// 当前进程未获得 Accessibility 授权
    PermissionDenied,
    /// 系统明确禁用 Accessibility API（`kAXErrorAPIDisabled`）
    ApiDisabled,
    /// 目标进程标识无效
    InvalidPid,
    /// 目标应用没有可用的 focused/main 窗口
    WindowUnavailable,
    /// 捕获后目标窗口已关闭或 AX 引用失效
    WindowClosed,
    /// 捕获对象不是 `AXWindow` 角色
    InvalidWindowRole,
    /// 动作后读回确认窗口未成为主窗口
    WindowNotMain,
    /// 动作后读回确认窗口未获得焦点
    WindowNotFocused,
    /// `AXRaise` 动作失败，附带稳定 AX 错误码
    RaiseFailed(i32),
    /// 设置 `AXMain` 或 `AXFocused` 属性失败，附带稳定 AX 错误码
    SetAttributeFailed(i32),
    /// 动作后状态读回失败，附带稳定 AX 错误码
    VerificationFailed(i32),
    /// AX 调用没有发生在进程主线程
    WrongThread,
    /// 当前平台不提供 Accessibility 窗口能力
    PlatformUnsupported,
    /// 其他运行时 Accessibility 错误，附带稳定 AX 错误码
    Runtime(i32),
}

impl AxError {
    /// 返回供诊断使用的稳定错误代码
    ///
    /// @return 不含敏感信息的固定错误代码
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::PermissionDenied => "ax_permission_denied",
            Self::ApiDisabled => "ax_api_disabled",
            Self::InvalidPid => "ax_invalid_pid",
            Self::WindowUnavailable => "ax_window_unavailable",
            Self::WindowClosed => "ax_window_closed",
            Self::InvalidWindowRole => "ax_invalid_window_role",
            Self::WindowNotMain => "ax_window_not_main",
            Self::WindowNotFocused => "ax_window_not_focused",
            Self::RaiseFailed(_) => "ax_raise_failed",
            Self::SetAttributeFailed(_) => "ax_set_attribute_failed",
            Self::VerificationFailed(_) => "ax_verification_failed",
            Self::WrongThread => "ax_wrong_thread",
            Self::PlatformUnsupported => "ax_platform_unsupported",
            Self::Runtime(_) => "ax_runtime_error",
        }
    }
}

/// Accessibility 在捕获阶段明确不可用的原因
///
/// 只有这些情况允许应用层降级为应用实例级恢复，其余错误都必须失败关闭
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AxUnavailableReason {
    /// 当前进程未获得 Accessibility 授权
    PermissionDenied,
    /// 系统明确禁用 Accessibility API
    ApiDisabled,
    /// 目标应用没有可捕获窗口
    NoWindow,
    /// 当前平台不提供 Accessibility 窗口能力
    PlatformUnsupported,
}

/// 精确窗口令牌
///
/// 令牌只持有主线程注册表中的整数标识和目标进程标识，不含任何原始 AXUIElement 指针或
/// Core Foundation 引用，因此可自然地跨线程传递，不依赖 `unsafe impl Send`，原始 AX 元素
/// 只保存在主线程拥有的注册表中，所有捕获、校验、动作和释放都会在主线程校验后执行
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct AxWindowToken {
    id: u64,
    pid: i32,
}

impl AxWindowToken {
    /// 返回捕获窗口所属的应用进程标识
    ///
    /// @return 捕获时的应用进程标识
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[must_use]
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// 在主线程校验窗口仍有效后抬升窗口并恢复主窗口与焦点状态
    ///
    /// 操作按校验、AXRaise、AXMain、AXFocused、动作后读回顺序执行，任一步失败都会返回错误，
    /// 不会退回应用级恢复
    ///
    /// @return 所有窗口恢复操作与读回验证均成功时返回 `Ok(())`
    /// @throws AxError 非主线程调用、窗口关闭、角色不符或动作/读回失败时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    pub fn raise_and_focus(&self) -> Result<(), AxError> {
        platform::raise_and_focus_window(*self)
    }

    /// 在主线程释放令牌对应的 AX 元素引用
    ///
    /// 释放动作只从主线程注册表移除并触发 Core Foundation 释放，非主线程调用会被拒绝
    ///
    /// @return 成功移除并释放时返回 `Ok(())`
    /// @throws AxError 非主线程调用或令牌已失效时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    pub fn release(&self) -> Result<(), AxError> {
        platform::release_window_token(*self)
    }

    /// 构造仅用于确定性测试的整数令牌
    ///
    /// 不访问任何原生 Accessibility API，也不会在注册表中创建条目
    ///
    /// @param pid 模拟的目标进程标识
    /// @param id 模拟的注册表整数标识
    /// @return 仅携带整数的测试令牌
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[doc(hidden)]
    #[must_use]
    pub fn simulated_for_tests(pid: i32, id: u64) -> Self {
        Self { id, pid }
    }
}

impl fmt::Debug for AxWindowToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AxWindowToken")
            .field("pid", &self.pid())
            .finish_non_exhaustive()
    }
}

/// 捕获指定应用当前聚焦或主窗口的结果
///
/// 明确区分成功捕获、Accessibility 明确不可用和运行时失败，应用层据此决定是否允许降级
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AxCaptureOutcome {
    /// 已捕获精确窗口令牌
    Captured(AxWindowToken),
    /// Accessibility 明确不可用，可降级为应用级恢复
    Unavailable(AxUnavailableReason),
    /// 无效 PID、非主线程或运行时 AX 错误，必须失败关闭
    Failed(AxError),
}

/// 捕获指定应用当前聚焦的 key window
///
/// 仅在进程主线程且已获得 Accessibility 授权时调用 AXUIElement API，先读取 `AXFocusedWindow`，
/// 缺失时再尝试 `AXMainWindow`，原始 AX 元素保存在主线程拥有的注册表中，返回值只携带整数令牌
///
/// @param pid 目标应用的进程标识
/// @return 捕获结果，明确区分可降级不可用与必须失败关闭的错误
/// @author LumaClip Contributors
/// @since 2026-12-25
#[must_use]
pub fn capture_focused_window(pid: i32) -> AxCaptureOutcome {
    #[cfg(target_os = "macos")]
    {
        if pid <= 0 {
            return AxCaptureOutcome::Failed(AxError::InvalidPid);
        }
        if !platform::is_process_main_thread() {
            return AxCaptureOutcome::Failed(AxError::WrongThread);
        }
        capture_focused_window_guarded(pid, is_process_trusted(), true, |target_pid| {
            platform::capture_focused_window(target_pid)
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        capture_focused_window_guarded(pid, None, true, |_| {
            AxCaptureOutcome::Failed(AxError::PlatformUnsupported)
        })
    }
}

/// 在校验 PID、主线程与授权状态后执行原生捕获
///
/// @param pid 目标应用的进程标识
/// @param trusted 当前进程的 Accessibility 授权探测结果
/// @param on_main_thread 当前是否处于进程主线程
/// @param capture 校验通过后执行的原生捕获操作
/// @return 分类后的捕获结果
/// @author LumaClip Contributors
/// @since 2026-12-25
fn capture_focused_window_guarded<F>(
    pid: i32,
    trusted: Option<bool>,
    on_main_thread: bool,
    capture: F,
) -> AxCaptureOutcome
where
    F: FnOnce(i32) -> AxCaptureOutcome,
{
    if pid <= 0 {
        return AxCaptureOutcome::Failed(AxError::InvalidPid);
    }
    if !on_main_thread {
        return AxCaptureOutcome::Failed(AxError::WrongThread);
    }
    match trusted {
        Some(true) => capture(pid),
        Some(false) => AxCaptureOutcome::Unavailable(AxUnavailableReason::PermissionDenied),
        None => AxCaptureOutcome::Unavailable(AxUnavailableReason::PlatformUnsupported),
    }
}

/// 在主线程抬升并聚焦指定窗口令牌
///
/// @param token 先前由 `capture_focused_window` 返回的整数令牌
/// @return 校验、抬升、设置主窗口与焦点以及动作后读回全部成功时返回 `Ok(())`
/// @throws AxError 非主线程调用、窗口关闭、角色不符或动作/读回失败时返回
/// @author LumaClip Contributors
/// @since 2026-12-25
pub fn raise_and_focus_window(token: &AxWindowToken) -> Result<(), AxError> {
    platform::raise_and_focus_window(*token)
}

/// 在主线程释放指定窗口令牌引用的 AX 元素
///
/// @param token 先前由 `capture_focused_window` 返回的整数令牌
/// @return 成功移除并释放时返回 `Ok(())`
/// @throws AxError 非主线程调用或令牌已失效时返回
/// @author LumaClip Contributors
/// @since 2026-12-25
pub fn release_window_token(token: &AxWindowToken) -> Result<(), AxError> {
    platform::release_window_token(*token)
}

/// 在主线程有限驱动一次 Core Foundation 主 RunLoop
///
/// @param interval 本次驱动最多等待的时间
/// @return 成功在进程主线程驱动时返回 `Ok(())`
/// @throws AxError 非主线程调用或平台不支持时返回
/// @author LumaClip Contributors
/// @since 2026-12-25
pub fn drive_main_run_loop_once(interval: Duration) -> Result<(), AxError> {
    platform::drive_main_run_loop_once(interval)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// 验证令牌仅由整数组成并自然满足端口 Send/Sync 边界
    #[test]
    fn window_token_is_send_sync_and_debug_without_sensitive_metadata() {
        /// 在编译期确认类型同时满足 `Send` 与 `Sync`
        fn assert_send_sync<T: Send + Sync>() {}
        /// 在编译期确认类型实现 `Debug`
        fn assert_debug<T: fmt::Debug>() {}

        assert_send_sync::<AxWindowToken>();
        assert_debug::<AxWindowToken>();

        let token = AxWindowToken::simulated_for_tests(4321, 9);
        assert_eq!(token.pid(), 4321);
        let debug = format!("{token:?}");
        assert_eq!(debug, "AxWindowToken { pid: 4321, .. }");
        for forbidden in ["AXWindow", "Title", "path", "/Users/", "secret"] {
            assert!(!debug.contains(forbidden));
        }
    }

    /// 验证无效 PID、非主线程、权限拒绝和平台不可用不会压平为同一个结果
    #[test]
    fn capture_guard_preserves_pid_thread_permission_and_platform_classification() {
        let calls = Cell::new(0);
        let capture = |pid: i32| {
            calls.set(calls.get() + 1);
            AxCaptureOutcome::Captured(AxWindowToken::simulated_for_tests(pid, 11))
        };

        assert_eq!(
            capture_focused_window_guarded(0, Some(true), true, capture),
            AxCaptureOutcome::Failed(AxError::InvalidPid)
        );
        assert_eq!(
            capture_focused_window_guarded(-1, Some(true), true, capture),
            AxCaptureOutcome::Failed(AxError::InvalidPid)
        );
        assert_eq!(
            capture_focused_window_guarded(42, Some(false), true, capture),
            AxCaptureOutcome::Unavailable(AxUnavailableReason::PermissionDenied)
        );
        assert_eq!(
            capture_focused_window_guarded(42, None, true, capture),
            AxCaptureOutcome::Unavailable(AxUnavailableReason::PlatformUnsupported)
        );
        assert_eq!(
            capture_focused_window_guarded(42, Some(true), false, capture),
            AxCaptureOutcome::Failed(AxError::WrongThread)
        );
        assert_eq!(calls.get(), 0);

        let captured = capture_focused_window_guarded(42, Some(true), true, capture);
        assert_eq!(
            captured,
            AxCaptureOutcome::Captured(AxWindowToken::simulated_for_tests(42, 11))
        );
        assert_eq!(calls.get(), 1);
    }

    /// 验证从真实非主线程调用公共捕获和 RunLoop 驱动会在进入原生 AX 前被拒绝
    #[cfg(target_os = "macos")]
    #[test]
    fn public_ax_entry_points_reject_non_main_thread() {
        let pid = std::process::id() as i32;
        let token = AxWindowToken::simulated_for_tests(pid, 1);
        let (capture, raise, release, drive) = std::thread::spawn(move || {
            (
                capture_focused_window(pid),
                raise_and_focus_window(&token),
                release_window_token(&token),
                drive_main_run_loop_once(Duration::from_millis(1)),
            )
        })
        .join()
        .expect("工作线程不应 panic");

        assert_eq!(capture, AxCaptureOutcome::Failed(AxError::WrongThread));
        assert_eq!(raise, Err(AxError::WrongThread));
        assert_eq!(release, Err(AxError::WrongThread));
        assert_eq!(drive, Err(AxError::WrongThread));
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod platform {
    use super::{AxCaptureOutcome, AxError, AxUnavailableReason, AxWindowToken};
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::os::raw::{c_char, c_int, c_void};
    use std::ptr;
    use std::thread::{self, ThreadId};
    use std::time::Duration;

    /// Apple Accessibility 返回的错误码
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    type AxErrorCode = i32;
    /// 原始 AXUIElement 引用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    type AxUIElementRef = *const c_void;
    /// Core Foundation 字符串编码标识
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    type CfStringEncoding = u32;
    /// 原始 CFString 引用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    type CfStringRef = *const c_void;
    /// Core Foundation 类型标识
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    type CfTypeId = usize;
    /// 原始 Core Foundation 对象引用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    type CfTypeRef = *const c_void;
    /// 进程标识类型
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    type PidT = i32;

    const AX_ERROR_SUCCESS: AxErrorCode = 0;
    const AX_ERROR_FAILURE: AxErrorCode = -25200;
    const AX_ERROR_ILLEGAL_ARGUMENT: AxErrorCode = -25201;
    const AX_ERROR_INVALID_UI_ELEMENT: AxErrorCode = -25202;
    const AX_ERROR_CANNOT_COMPLETE: AxErrorCode = -25204;
    const AX_ERROR_ATTRIBUTE_UNSUPPORTED: AxErrorCode = -25205;
    const AX_ERROR_NOT_IMPLEMENTED: AxErrorCode = -25208;
    const AX_ERROR_API_DISABLED: AxErrorCode = -25211;
    const AX_ERROR_NO_VALUE: AxErrorCode = -25212;

    const CF_STRING_ENCODING_UTF8: CfStringEncoding = 0x0800_0100;
    const AX_FOCUSED_WINDOW_ATTRIBUTE: &str = "AXFocusedWindow";
    const AX_MAIN_WINDOW_ATTRIBUTE: &str = "AXMainWindow";
    const AX_RAISE_ACTION: &str = "AXRaise";
    const AX_MAIN_ATTRIBUTE: &str = "AXMain";
    const AX_FOCUSED_ATTRIBUTE: &str = "AXFocused";
    const AX_ROLE_ATTRIBUTE: &str = "AXRole";
    const AX_WINDOW_ROLE: &str = "AXWindow";

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateApplication(pid: PidT) -> AxUIElementRef;
        fn AXUIElementCopyAttributeValue(
            element: AxUIElementRef,
            attribute: CfStringRef,
            value: *mut CfTypeRef,
        ) -> AxErrorCode;
        fn AXUIElementSetAttributeValue(
            element: AxUIElementRef,
            attribute: CfStringRef,
            value: CfTypeRef,
        ) -> AxErrorCode;
        fn AXUIElementPerformAction(element: AxUIElementRef, action: CfStringRef) -> AxErrorCode;
        fn AXUIElementGetPid(element: AxUIElementRef, pid: *mut PidT) -> AxErrorCode;
        fn AXUIElementGetTypeID() -> CfTypeId;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(value: CfTypeRef);
        fn CFGetTypeID(value: CfTypeRef) -> CfTypeId;
        fn CFStringGetTypeID() -> CfTypeId;
        fn CFStringCreateWithCString(
            allocator: CfTypeRef,
            string: *const c_char,
            encoding: CfStringEncoding,
        ) -> CfStringRef;
        fn CFBooleanGetTypeID() -> CfTypeId;
        fn CFEqual(value1: CfTypeRef, value2: CfTypeRef) -> u8;
        fn CFRunLoopRunInMode(
            mode: CfStringRef,
            seconds_to_run: f64,
            return_after_source_handled: u8,
        ) -> i32;
        static kCFBooleanTrue: CfTypeRef;
        static kCFRunLoopDefaultMode: CfStringRef;
    }

    extern "C" {
        fn pthread_main_np() -> c_int;
    }

    /// 当前线程是否是进程主线程
    ///
    /// @return 处于进程主线程时返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    pub(super) fn is_process_main_thread() -> bool {
        // SAFETY: pthread_main_np 无参数且只查询当前线程身份，不涉及调用方内存
        unsafe { pthread_main_np() != 0 }
    }

    /// 把原始 AX 错误码映射为稳定分类
    ///
    /// @param error Apple Accessibility 返回的原始错误码
    /// @return 不含窗口标题、路径或正文的稳定错误分类
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    fn classify_ax_error(error: AxErrorCode) -> AxError {
        match error {
            AX_ERROR_API_DISABLED => AxError::ApiDisabled,
            AX_ERROR_NO_VALUE | AX_ERROR_ATTRIBUTE_UNSUPPORTED | AX_ERROR_NOT_IMPLEMENTED => {
                AxError::WindowUnavailable
            }
            AX_ERROR_CANNOT_COMPLETE => AxError::Runtime(AX_ERROR_CANNOT_COMPLETE),
            _ => AxError::Runtime(error),
        }
    }

    /// 以 Core Foundation 所有权规则持有的系统对象
    ///
    /// 该包装不实现 `Send`/`Sync`，原始引用只允许驻留在主线程注册表中
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct RetainedCf(CfTypeRef);

    impl RetainedCf {
        /// 接管一个已经持有加一引用的 Core Foundation 对象
        ///
        /// # Safety
        ///
        /// 调用方必须保证 `value` 非空且当前恰好拥有它的一次 Core Foundation 所有权引用
        ///
        /// @param value 由 Create 或 Copy 规则返回的非空所有权引用
        /// @return 非空时返回由 Drop 负责释放的包装对象
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        unsafe fn from_owned(value: CfTypeRef) -> Option<Self> {
            (!value.is_null()).then_some(Self(value))
        }

        /// 创建仅用于本次调用的 Core Foundation 字符串
        ///
        /// @param value 需要转换为 CFString 的文本
        /// @return 创建成功时返回由 Drop 负责释放的字符串对象
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        fn from_utf8(value: &str) -> Option<Self> {
            let value = CString::new(value).ok()?;
            // SAFETY: UTF-8 字符串以 NUL 结尾且仅在调用期间借用，分配器为空表示使用默认分配器，
            // 返回引用遵循 Create 规则由 RetainedCf 接管并在 Drop 中释放
            let raw = unsafe {
                CFStringCreateWithCString(ptr::null(), value.as_ptr(), CF_STRING_ENCODING_UTF8)
            };
            // SAFETY: CFStringCreateWithCString 成功时返回由调用方拥有的非空新引用
            unsafe { Self::from_owned(raw) }
        }

        /// 返回底层 Core Foundation 指针供只读调用使用
        ///
        /// @return 由当前包装对象持有的非空系统指针
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        fn as_ptr(&self) -> CfTypeRef {
            self.0
        }
    }

    impl Drop for RetainedCf {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: self.0 来自 Create、Copy 或 CFRetain，且当前包装对象恰好持有加一引用，
                // Drop 时调用一次 CFRelease 正好平衡该所有权
                unsafe { CFRelease(self.0) };
            }
        }
    }

    /// 主线程注册表中持有的应用与窗口 AX 元素
    ///
    /// 该值不实现 `Send`，只能在主线程创建、校验、操作并释放
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct RetainedAxWindow {
        application: RetainedCf,
        window: RetainedCf,
    }

    impl Drop for RetainedAxWindow {
        fn drop(&mut self) {
            debug_assert!(
                is_process_main_thread(),
                "AXUIElement 引用必须在进程主线程释放"
            );
        }
    }

    /// 可注入的原生 Accessibility 窗口后端
    ///
    /// 真实后端封装 FFI，测试后端用于确定性证明所有步骤只由主线程注册表调度
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    trait AxWindowBackend {
        /// 后端持有的原始窗口对象
        type Window;

        /// 捕获指定进程的 focused/main 窗口
        ///
        /// @param pid 目标进程标识
        /// @return 捕获到窗口时返回 `Ok(Some(window))`，明确无窗口时返回 `Ok(None)`
        /// @throws AxError API disabled、无效 PID 或运行时错误时返回
        fn capture_window(&mut self, pid: PidT) -> Result<Option<Self::Window>, AxError>;

        /// 在主线程校验窗口、抬升并设置主窗口/焦点，最后读回验证
        ///
        /// @param window 注册表中保存的原始窗口对象
        /// @param pid 目标进程标识
        /// @return 所有动作与读回验证成功时返回 `Ok(())`
        /// @throws AxError 窗口关闭、角色不符或动作/读回失败时返回
        fn raise_and_focus_and_verify(
            &mut self,
            window: &mut Self::Window,
            pid: PidT,
        ) -> Result<(), AxError>;

        /// 在主线程释放原始窗口对象
        ///
        /// @param window 要释放的原始窗口对象
        fn release_window(&mut self, window: Self::Window);
    }

    /// 主线程拥有的原始 AX 窗口注册表
    ///
    /// 该结构只能在其绑定的主线程上执行捕获、校验、动作和释放；跨线程令牌只保存整数 ID
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct AxWindowRegistry<B: AxWindowBackend> {
        main_thread_id: ThreadId,
        next_id: u64,
        windows: HashMap<u64, (PidT, B::Window)>,
        backend: B,
    }

    impl<B: AxWindowBackend> AxWindowRegistry<B> {
        /// 在主线程创建窗口注册表
        ///
        /// @param main_thread_id 允许访问注册表的主线程标识
        /// @param backend 原生或测试 AX 后端
        /// @return 空的主线程窗口注册表
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        fn new(main_thread_id: ThreadId, backend: B) -> Self {
            Self {
                main_thread_id,
                next_id: 1,
                windows: HashMap::new(),
                backend,
            }
        }

        /// 判断当前线程是否拥有此注册表
        ///
        /// @return 当前线程等于注册表绑定的主线程时返回 `true`
        fn is_main_thread(&self) -> bool {
            thread::current().id() == self.main_thread_id
        }

        /// 捕获窗口并生成跨线程整数令牌
        ///
        /// @param pid 目标进程标识
        /// @return 分类后的捕获结果
        fn capture(&mut self, pid: PidT) -> AxCaptureOutcome {
            if !self.is_main_thread() {
                return AxCaptureOutcome::Failed(AxError::WrongThread);
            }
            if pid <= 0 {
                return AxCaptureOutcome::Failed(AxError::InvalidPid);
            }
            match self.backend.capture_window(pid) {
                Ok(Some(window)) => {
                    let id = self.next_id;
                    self.next_id = self.next_id.wrapping_add(1).max(1);
                    self.windows.insert(id, (pid, window));
                    AxCaptureOutcome::Captured(AxWindowToken { id, pid })
                }
                Ok(None) => AxCaptureOutcome::Unavailable(AxUnavailableReason::NoWindow),
                Err(AxError::ApiDisabled) => {
                    AxCaptureOutcome::Unavailable(AxUnavailableReason::ApiDisabled)
                }
                Err(AxError::PermissionDenied) => {
                    AxCaptureOutcome::Unavailable(AxUnavailableReason::PermissionDenied)
                }
                Err(error) => AxCaptureOutcome::Failed(error),
            }
        }

        /// 在主线程校验并执行窗口恢复动作
        ///
        /// @param token 之前捕获的整数窗口令牌
        /// @return 校验、动作与读回验证成功时返回 `Ok(())`
        /// @throws AxError 非主线程、令牌失效或后端步骤失败时返回
        fn raise_and_focus_and_verify(&mut self, token: &AxWindowToken) -> Result<(), AxError> {
            if !self.is_main_thread() {
                return Err(AxError::WrongThread);
            }
            let Some((pid, window)) = self.windows.get_mut(&token.id) else {
                return Err(AxError::WindowClosed);
            };
            if *pid != token.pid {
                return Err(AxError::WindowClosed);
            }
            self.backend.raise_and_focus_and_verify(window, *pid)
        }

        /// 在主线程移除并释放窗口令牌对应的原生对象
        ///
        /// @param token 要释放的整数窗口令牌
        /// @return 成功移除并释放时返回 `Ok(())`
        /// @throws AxError 非主线程或令牌已失效时返回
        fn release(&mut self, token: &AxWindowToken) -> Result<(), AxError> {
            if !self.is_main_thread() {
                return Err(AxError::WrongThread);
            }
            let Some((pid, window)) = self.windows.remove(&token.id) else {
                return Err(AxError::WindowClosed);
            };
            if pid != token.pid {
                self.windows.insert(token.id, (pid, window));
                return Err(AxError::WindowClosed);
            }
            self.backend.release_window(window);
            Ok(())
        }
    }

    impl<B: AxWindowBackend> Drop for AxWindowRegistry<B> {
        fn drop(&mut self) {
            debug_assert!(
                self.is_main_thread(),
                "AX 窗口注册表必须在拥有它的主线程释放"
            );
            if !self.is_main_thread() {
                return;
            }
            for (_, (_, window)) in self.windows.drain() {
                self.backend.release_window(window);
            }
        }
    }

    /// 真实 macOS Accessibility FFI 后端
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    struct RealAxBackend;

    impl AxWindowBackend for RealAxBackend {
        type Window = RetainedAxWindow;

        fn capture_window(&mut self, pid: PidT) -> Result<Option<Self::Window>, AxError> {
            // SAFETY: pid 由主线程注册表校验为正数，AXUIElementCreateApplication 返回 Create 规则引用
            let application_raw = unsafe { AXUIElementCreateApplication(pid) };
            // SAFETY: Create 规则成功时返回调用方拥有的非空引用，由 RetainedCf 接管
            let application =
                unsafe { RetainedCf::from_owned(application_raw) }.ok_or(AxError::InvalidPid)?;
            if !is_ax_element(&application) {
                return Err(AxError::Runtime(AX_ERROR_INVALID_UI_ELEMENT));
            }
            if element_pid(&application) != Some(pid) {
                return Err(AxError::InvalidPid);
            }

            for attribute_name in [AX_FOCUSED_WINDOW_ATTRIBUTE, AX_MAIN_WINDOW_ATTRIBUTE] {
                let attribute = RetainedCf::from_utf8(attribute_name)
                    .ok_or(AxError::Runtime(AX_ERROR_FAILURE))?;
                match copy_attribute_result(&application, &attribute) {
                    Ok(window) => {
                        if !is_ax_element(&window) {
                            return Err(AxError::Runtime(AX_ERROR_ILLEGAL_ARGUMENT));
                        }
                        if element_pid(&window) != Some(pid) {
                            return Err(AxError::InvalidPid);
                        }
                        return Ok(Some(RetainedAxWindow {
                            application,
                            window,
                        }));
                    }
                    Err(AxError::WindowUnavailable) => continue,
                    Err(error) => return Err(error),
                }
            }
            Ok(None)
        }

        fn raise_and_focus_and_verify(
            &mut self,
            window: &mut Self::Window,
            pid: PidT,
        ) -> Result<(), AxError> {
            verify_ax_window(&window.application, &window.window, pid)?;

            let raise_action =
                RetainedCf::from_utf8(AX_RAISE_ACTION).ok_or(AxError::Runtime(AX_ERROR_FAILURE))?;
            // SAFETY: 窗口引用有效且由主线程注册表持有，raise_action 是本次调用期间有效的 CFString，
            // AXUIElementPerformAction 不接管参数所有权
            let raise_error =
                unsafe { AXUIElementPerformAction(window.window.as_ptr(), raise_action.as_ptr()) };
            if raise_error != AX_ERROR_SUCCESS {
                return Err(AxError::RaiseFailed(raise_error));
            }

            // SAFETY: kCFBooleanTrue 是 Core Foundation 进程生命周期内的全局布尔常量，
            // 仅作为 AXUIElementSetAttributeValue 的只读输入传递，不需要也不得由调用方释放
            let true_value = unsafe { kCFBooleanTrue };
            if true_value.is_null() {
                return Err(AxError::Runtime(AX_ERROR_FAILURE));
            }
            set_boolean_attribute(&window.window, AX_MAIN_ATTRIBUTE, true_value)?;
            set_boolean_attribute(&window.window, AX_FOCUSED_ATTRIBUTE, true_value)?;

            // 动作完成后按目标状态重新读回，避免把成功提交动作误当作最终状态已经生效
            verify_ax_window(&window.application, &window.window, pid)?;
            verify_boolean_attribute(&window.window, AX_MAIN_ATTRIBUTE, AxError::WindowNotMain)?;
            verify_boolean_attribute(
                &window.window,
                AX_FOCUSED_ATTRIBUTE,
                AxError::WindowNotFocused,
            )?;
            Ok(())
        }

        fn release_window(&mut self, _window: Self::Window) {
            // RetainedAxWindow 的字段在函数返回时析构，CFRelease 只会发生在主线程
        }
    }

    thread_local! {
        static MAIN_THREAD_REGISTRY: RefCell<Option<AxWindowRegistry<RealAxBackend>>> =
            const { RefCell::new(None) };
    }

    /// 在进程主线程访问唯一的主线程窗口注册表
    ///
    /// @param operation 访问注册表的闭包
    /// @return 闭包返回值；非主线程调用返回 `AxError::WrongThread`
    /// @throws AxError 当前线程不是进程主线程时返回
    fn with_main_thread_registry<R>(
        operation: impl FnOnce(&mut AxWindowRegistry<RealAxBackend>) -> R,
    ) -> Result<R, AxError> {
        if !is_process_main_thread() {
            return Err(AxError::WrongThread);
        }
        MAIN_THREAD_REGISTRY.with(|slot| {
            let mut slot = slot.borrow_mut();
            let registry = slot.get_or_insert_with(|| {
                AxWindowRegistry::new(thread::current().id(), RealAxBackend)
            });
            Ok(operation(registry))
        })
    }

    /// 通过主线程注册表捕获窗口
    ///
    /// @param pid 目标进程标识
    /// @return 分类后的捕获结果
    pub(super) fn capture_focused_window(pid: PidT) -> AxCaptureOutcome {
        match with_main_thread_registry(|registry| registry.capture(pid)) {
            Ok(outcome) => outcome,
            Err(error) => AxCaptureOutcome::Failed(error),
        }
    }

    /// 通过主线程注册表抬升并聚焦窗口
    ///
    /// @param token 整数窗口令牌
    /// @return 校验、动作与读回验证成功时返回 `Ok(())`
    /// @throws AxError 非主线程、窗口失效或后端步骤失败时返回
    pub(super) fn raise_and_focus_window(token: AxWindowToken) -> Result<(), AxError> {
        with_main_thread_registry(|registry| registry.raise_and_focus_and_verify(&token))?
    }

    /// 通过主线程注册表释放窗口
    ///
    /// @param token 整数窗口令牌
    /// @return 成功释放时返回 `Ok(())`
    /// @throws AxError 非主线程或窗口已失效时返回
    pub(super) fn release_window_token(token: AxWindowToken) -> Result<(), AxError> {
        with_main_thread_registry(|registry| registry.release(&token))?
    }

    /// 在主线程驱动一次 Core Foundation 主 RunLoop
    ///
    /// @param interval 本次驱动的最长等待时间
    /// @return 成功在进程主线程驱动时返回 `Ok(())`
    /// @throws AxError 非主线程调用或 RunLoop 常量不可用时返回
    pub(super) fn drive_main_run_loop_once(interval: Duration) -> Result<(), AxError> {
        if !is_process_main_thread() {
            return Err(AxError::WrongThread);
        }
        // SAFETY: kCFRunLoopDefaultMode 是 Core Foundation 导出的进程生命周期常量
        let mode = unsafe { kCFRunLoopDefaultMode };
        if mode.is_null() {
            return Err(AxError::Runtime(AX_ERROR_FAILURE));
        }
        const CF_RUN_LOOP_RUN_FINISHED: i32 = 1;
        // SAFETY: mode 是有效的默认模式 CFStringRef，函数只读取该常量并在限定时间内返回
        let result = unsafe { CFRunLoopRunInMode(mode, interval.as_secs_f64(), 0) };
        if result == CF_RUN_LOOP_RUN_FINISHED {
            // 无待处理 source 时 RunLoop 会立即返回，显式休眠避免有限等待循环忙等
            std::thread::sleep(interval);
        }
        Ok(())
    }

    /// 读取 AXUIElement 的一个属性并接管返回的 Core Foundation 引用
    ///
    /// @param element 目标 AXUIElement
    /// @param attribute 属性名 CFString
    /// @return 读取成功时返回所有权包装对象
    /// @throws AxError 非成功 AX 错误码按稳定分类返回
    fn copy_attribute_result(
        element: &RetainedCf,
        attribute: &RetainedCf,
    ) -> Result<RetainedCf, AxError> {
        let mut raw: CfTypeRef = ptr::null();
        // SAFETY: 两个输入引用在调用期间均有效且非空，输出指针指向本次栈上的可写槽位，
        // AXUIElementCopyAttributeValue 按 Copy 规则返回引用
        let error = unsafe {
            AXUIElementCopyAttributeValue(element.as_ptr(), attribute.as_ptr(), &mut raw)
        };
        if error != AX_ERROR_SUCCESS {
            if !raw.is_null() {
                // SAFETY: 非成功路径若仍返回引用，同样遵循 Copy 所有权规则，需要在这里释放
                unsafe { CFRelease(raw) };
            }
            return Err(classify_ax_error(error));
        }
        // SAFETY: 成功返回的非空引用遵循 Copy 规则由调用方拥有，交给 RetainedCf 后在 Drop 中释放
        unsafe { RetainedCf::from_owned(raw) }.ok_or(AxError::Runtime(AX_ERROR_FAILURE))
    }

    /// 校验应用与窗口的 AXUIElement 类型、进程归属以及窗口角色为 AXWindow
    ///
    /// @param application 应用顶层 AXUIElement
    /// @param window 要校验的窗口 AXUIElement
    /// @param pid 目标进程标识
    /// @return 窗口仍有效且角色为 AXWindow 时返回 `Ok(())`
    /// @throws AxError 元素失效、PID 不符、角色不符或读取失败时返回
    fn verify_ax_window(
        application: &RetainedCf,
        window: &RetainedCf,
        pid: PidT,
    ) -> Result<(), AxError> {
        if !is_ax_element(application) || !is_ax_element(window) {
            return Err(AxError::WindowClosed);
        }
        if element_pid(application) != Some(pid) || element_pid(window) != Some(pid) {
            return Err(AxError::WindowClosed);
        }
        let role_attribute =
            RetainedCf::from_utf8(AX_ROLE_ATTRIBUTE).ok_or(AxError::Runtime(AX_ERROR_FAILURE))?;
        let role_value = match copy_attribute_result(window, &role_attribute) {
            Ok(value) => value,
            Err(AxError::WindowUnavailable) => return Err(AxError::WindowClosed),
            Err(error) => return Err(error),
        };
        if !is_cf_string(&role_value) {
            return Err(AxError::InvalidWindowRole);
        }
        let expected_role =
            RetainedCf::from_utf8(AX_WINDOW_ROLE).ok_or(AxError::Runtime(AX_ERROR_FAILURE))?;
        // SAFETY: role_value 与 expected_role 都是有效 CFString，CFEqual 只比较内容不转移所有权
        if unsafe { CFEqual(role_value.as_ptr(), expected_role.as_ptr()) } == 0 {
            return Err(AxError::InvalidWindowRole);
        }
        Ok(())
    }

    /// 设置窗口布尔属性
    ///
    /// @param element 目标 AXUIElement
    /// @param attribute_name 属性名
    /// @param value 只读布尔值引用
    /// @return 属性设置成功时返回 `Ok(())`
    /// @throws AxError 属性名不可用或系统返回非成功错误码时返回
    fn set_boolean_attribute(
        element: &RetainedCf,
        attribute_name: &str,
        value: CfTypeRef,
    ) -> Result<(), AxError> {
        let attribute =
            RetainedCf::from_utf8(attribute_name).ok_or(AxError::Runtime(AX_ERROR_FAILURE))?;
        // SAFETY: element 引用有效且由主线程注册表持有，属性名由 RetainedCf 持有至调用结束，
        // value 为全局布尔常量
        let error =
            unsafe { AXUIElementSetAttributeValue(element.as_ptr(), attribute.as_ptr(), value) };
        (error == AX_ERROR_SUCCESS)
            .then_some(())
            .ok_or(AxError::SetAttributeFailed(error))
    }

    /// 动作后读回窗口布尔属性并确认其为 true
    ///
    /// @param element 目标 AXUIElement
    /// @param attribute_name 要读回的属性名
    /// @param missing_error 属性不是布尔 true 时返回的稳定错误
    /// @return 读回为 true 时返回 `Ok(())`
    /// @throws AxError 读取失败或值不为 true 时返回
    fn verify_boolean_attribute(
        element: &RetainedCf,
        attribute_name: &str,
        missing_error: AxError,
    ) -> Result<(), AxError> {
        let attribute =
            RetainedCf::from_utf8(attribute_name).ok_or(AxError::Runtime(AX_ERROR_FAILURE))?;
        let value = match copy_attribute_result(element, &attribute) {
            Ok(value) => value,
            Err(AxError::WindowUnavailable) => return Err(missing_error),
            Err(error) => return Err(error),
        };
        // SAFETY: kCFBooleanTrue 是进程生命周期内的全局布尔常量，CFGetTypeID/CFEqual 只读检查
        let expected_true = unsafe { kCFBooleanTrue };
        if expected_true.is_null()
            || !is_cf_boolean(&value)
            // SAFETY: value 与 expected_true 都是有效的 CFBoolean，CFEqual 只比较内容
            || unsafe { CFEqual(value.as_ptr(), expected_true) } == 0
        {
            return Err(missing_error);
        }
        Ok(())
    }

    /// 判断 Core Foundation 对象是否为 AXUIElement
    ///
    /// @param value 待校验的 Core Foundation 对象
    /// @return 类型标识匹配 AXUIElement 时返回 `true`
    fn is_ax_element(value: &RetainedCf) -> bool {
        // SAFETY: GetTypeID 系列函数只读取非空 Core Foundation 对象或注册类型标识，不转移所有权
        unsafe { CFGetTypeID(value.as_ptr()) == AXUIElementGetTypeID() }
    }

    /// 判断 Core Foundation 对象是否为 CFString
    ///
    /// @param value 待校验的 Core Foundation 对象
    /// @return 类型标识匹配 CFString 时返回 `true`
    fn is_cf_string(value: &RetainedCf) -> bool {
        // SAFETY: GetTypeID 系列函数只读取非空 Core Foundation 对象或注册类型标识，不转移所有权
        unsafe { CFGetTypeID(value.as_ptr()) == CFStringGetTypeID() }
    }

    /// 判断 Core Foundation 对象是否为 CFBoolean
    ///
    /// @param value 待校验的 Core Foundation 对象
    /// @return 类型标识匹配 CFBoolean 时返回 `true`
    fn is_cf_boolean(value: &RetainedCf) -> bool {
        // SAFETY: GetTypeID 系列函数只读取非空 Core Foundation 对象或注册类型标识，不转移所有权
        unsafe { CFGetTypeID(value.as_ptr()) == CFBooleanGetTypeID() }
    }

    /// 读取 AXUIElement 所属进程标识
    ///
    /// @param element 目标 AXUIElement
    /// @return 读取成功时返回正整数进程标识
    fn element_pid(element: &RetainedCf) -> Option<PidT> {
        let mut pid = 0;
        // SAFETY: element 引用有效，pid 指向本次栈上的可写槽位，函数不转移元素所有权
        let error = unsafe { AXUIElementGetPid(element.as_ptr(), &mut pid) };
        (error == AX_ERROR_SUCCESS && pid > 0).then_some(pid)
    }

    /// 探测当前进程的 Accessibility 授权状态
    ///
    /// @return 始终返回 `Some(授权状态)`，兼容 macOS 平台的外层返回类型
    pub(super) fn is_process_trusted() -> Option<bool> {
        // SAFETY: `AXIsProcessTrusted` 无参数、无调用方内存、不存在指针所有权或生命周期约束，
        // 且只读取当前进程的授权位；返回类型按 Apple `Boolean` 对应的 C ABI 声明为 `u8`
        let trusted = unsafe { AXIsProcessTrusted() };
        Some(is_process_trusted_value(trusted))
    }

    /// 把 Apple Boolean 字节转换为 Rust 布尔值
    ///
    /// @param value Apple Boolean ABI 返回的原始字节
    /// @return 非零时为 `true`
    fn is_process_trusted_value(value: u8) -> bool {
        value != 0
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        /// 测试步骤名称与执行线程标识的共享日志
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        type Log = Arc<Mutex<Vec<(&'static str, ThreadId)>>>;

        /// 记录捕获窗口所属进程与局部标识的测试窗口
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        struct FakeWindow {
            pid: PidT,
            id: u64,
        }

        /// 测试后端下一次捕获操作的计划结果
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        enum FakeCapturePlan {
            /// 创建并返回一个测试窗口
            Window,
            /// 返回没有可捕获窗口
            NoWindow,
            /// 返回指定的稳定错误
            Error(AxError),
        }

        /// 按预设计划记录所有步骤及其执行线程的测试后端
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-25
        struct FakeBackend {
            log: Log,
            plan: VecDeque<FakeCapturePlan>,
            raise_result: Result<(), AxError>,
            next_id: u64,
        }

        impl FakeBackend {
            /// 创建空捕获计划的测试后端
            ///
            /// @param log 各步骤与线程标识的共享日志
            /// @return 可按需预置计划的测试后端
            fn new(log: Log) -> Self {
                Self {
                    log,
                    plan: VecDeque::new(),
                    raise_result: Ok(()),
                    next_id: 1,
                }
            }

            /// 记录一个操作步骤与当前线程标识
            ///
            /// @param step 操作步骤名称
            fn record(&self, step: &'static str) {
                self.log
                    .lock()
                    .expect("测试线程日志锁不应失败")
                    .push((step, thread::current().id()));
            }
        }

        impl AxWindowBackend for FakeBackend {
            type Window = FakeWindow;

            fn capture_window(&mut self, pid: PidT) -> Result<Option<Self::Window>, AxError> {
                self.record("capture");
                let plan = self.plan.pop_front().unwrap_or(FakeCapturePlan::NoWindow);
                match plan {
                    FakeCapturePlan::Window => {
                        let id = self.next_id;
                        self.next_id += 1;
                        Ok(Some(FakeWindow { pid, id }))
                    }
                    FakeCapturePlan::NoWindow => Ok(None),
                    FakeCapturePlan::Error(error) => Err(error),
                }
            }

            fn raise_and_focus_and_verify(
                &mut self,
                window: &mut Self::Window,
                pid: PidT,
            ) -> Result<(), AxError> {
                debug_assert_eq!(window.pid, pid);
                debug_assert!(window.id > 0);
                for step in ["validate", "raise", "set_main", "set_focused", "readback"] {
                    self.record(step);
                }
                self.raise_result
            }

            fn release_window(&mut self, _window: Self::Window) {
                self.record("release");
            }
        }

        /// 验证原始 AX 错误码被稳定分类，API disabled、无值与运行时错误不会压平
        #[test]
        fn classify_ax_error_preserves_stable_classification() {
            assert_eq!(
                classify_ax_error(AX_ERROR_API_DISABLED),
                AxError::ApiDisabled
            );
            assert_eq!(
                classify_ax_error(AX_ERROR_NO_VALUE),
                AxError::WindowUnavailable
            );
            assert_eq!(
                classify_ax_error(AX_ERROR_ATTRIBUTE_UNSUPPORTED),
                AxError::WindowUnavailable
            );
            assert_eq!(
                classify_ax_error(AX_ERROR_NOT_IMPLEMENTED),
                AxError::WindowUnavailable
            );
            assert_eq!(
                classify_ax_error(AX_ERROR_CANNOT_COMPLETE),
                AxError::Runtime(AX_ERROR_CANNOT_COMPLETE)
            );
            assert_eq!(
                classify_ax_error(AX_ERROR_INVALID_UI_ELEMENT),
                AxError::Runtime(AX_ERROR_INVALID_UI_ELEMENT)
            );
            assert_eq!(
                classify_ax_error(AX_ERROR_FAILURE),
                AxError::Runtime(AX_ERROR_FAILURE)
            );
        }

        /// 验证注册表捕获结果保持无窗口、API disabled、权限拒绝与运行时错误的区别
        #[test]
        fn registry_capture_preserves_unavailable_and_failure_outcomes() {
            let log: Log = Arc::new(Mutex::new(Vec::new()));
            let mut backend = FakeBackend::new(Arc::clone(&log));
            backend.plan.extend([
                FakeCapturePlan::NoWindow,
                FakeCapturePlan::Error(AxError::ApiDisabled),
                FakeCapturePlan::Error(AxError::PermissionDenied),
                FakeCapturePlan::Error(AxError::Runtime(AX_ERROR_CANNOT_COMPLETE)),
                FakeCapturePlan::Error(AxError::InvalidPid),
            ]);
            let mut registry = AxWindowRegistry::new(thread::current().id(), backend);

            assert_eq!(
                registry.capture(42),
                AxCaptureOutcome::Unavailable(AxUnavailableReason::NoWindow)
            );
            assert_eq!(
                registry.capture(42),
                AxCaptureOutcome::Unavailable(AxUnavailableReason::ApiDisabled)
            );
            assert_eq!(
                registry.capture(42),
                AxCaptureOutcome::Unavailable(AxUnavailableReason::PermissionDenied)
            );
            assert_eq!(
                registry.capture(42),
                AxCaptureOutcome::Failed(AxError::Runtime(AX_ERROR_CANNOT_COMPLETE))
            );
            assert_eq!(
                registry.capture(42),
                AxCaptureOutcome::Failed(AxError::InvalidPid)
            );
            assert_eq!(
                registry.capture(0),
                AxCaptureOutcome::Failed(AxError::InvalidPid)
            );
        }

        /// 验证捕获、校验、raise、main、focused、读回与释放全部只在主线程执行
        #[test]
        fn registry_executes_all_ax_steps_only_on_main_thread() {
            let log: Log = Arc::new(Mutex::new(Vec::new()));
            let main_thread = thread::current().id();
            let mut backend = FakeBackend::new(Arc::clone(&log));
            backend.plan.extend([
                FakeCapturePlan::Window,
                FakeCapturePlan::Window,
                FakeCapturePlan::Window,
            ]);
            let mut registry = AxWindowRegistry::new(main_thread, backend);

            let captured = registry.capture(42);
            let AxCaptureOutcome::Captured(token) = captured else {
                panic!("预期捕获窗口令牌，实际为 {captured:?}");
            };
            assert_eq!(registry.raise_and_focus_and_verify(&token), Ok(()));

            let shared = Arc::new(Mutex::new(registry));
            let child_shared = Arc::clone(&shared);
            let (child_capture, child_raise, child_release) = thread::spawn(move || {
                let mut registry = child_shared.lock().expect("测试注册表锁不应失败");
                (
                    registry.capture(42),
                    registry.raise_and_focus_and_verify(&token),
                    registry.release(&token),
                )
            })
            .join()
            .expect("子线程不应 panic");

            assert_eq!(
                child_capture,
                AxCaptureOutcome::Failed(AxError::WrongThread)
            );
            assert_eq!(child_raise, Err(AxError::WrongThread));
            assert_eq!(child_release, Err(AxError::WrongThread));

            {
                let log = log.lock().expect("测试线程日志锁不应失败");
                assert!(log.iter().all(|(_, thread_id)| *thread_id == main_thread));
                let steps: Vec<_> = log.iter().map(|(step, _)| *step).collect();
                assert_eq!(
                    steps,
                    vec![
                        "capture",
                        "validate",
                        "raise",
                        "set_main",
                        "set_focused",
                        "readback"
                    ]
                );
            }

            let mut registry = Arc::try_unwrap(shared)
                .ok()
                .expect("子线程已结束，注册表应唯一")
                .into_inner()
                .expect("测试注册表锁不应污染");
            assert_eq!(registry.release(&token), Ok(()));
            assert_eq!(registry.release(&token), Err(AxError::WindowClosed));

            let AxCaptureOutcome::Captured(second) = registry.capture(43) else {
                panic!("预期再次捕获窗口令牌");
            };
            drop(registry);
            let _ = second;

            let log = log.lock().expect("测试线程日志锁不应失败");
            assert!(log.iter().all(|(_, thread_id)| *thread_id == main_thread));
            let releases = log.iter().filter(|(step, _)| *step == "release").count();
            assert_eq!(releases, 2);
        }

        /// 验证注册表析构时释放剩余窗口且发生在主线程
        #[test]
        fn registry_drop_releases_remaining_window_on_main_thread() {
            let log: Log = Arc::new(Mutex::new(Vec::new()));
            let main_thread = thread::current().id();
            let mut backend = FakeBackend::new(Arc::clone(&log));
            backend.plan.push_back(FakeCapturePlan::Window);
            let mut registry = AxWindowRegistry::new(main_thread, backend);
            let AxCaptureOutcome::Captured(_token) = registry.capture(77) else {
                panic!("预期捕获窗口令牌");
            };
            drop(registry);

            let log = log.lock().expect("测试线程日志锁不应失败");
            assert_eq!(
                log.iter().map(|(step, _)| *step).collect::<Vec<_>>(),
                vec!["capture", "release"]
            );
            assert!(log.iter().all(|(_, thread_id)| *thread_id == main_thread));
        }

        /// 验证 Core Foundation 字符串与布尔常量比较在非授权测试环境下也能链接运行
        #[test]
        fn core_foundation_constants_and_comparison_link_without_tcc() {
            let role = RetainedCf::from_utf8(AX_WINDOW_ROLE).expect("AXWindow 角色字符串创建失败");
            let same_role =
                RetainedCf::from_utf8(AX_WINDOW_ROLE).expect("AXWindow 角色字符串创建失败");
            let other_role =
                RetainedCf::from_utf8("AXButton").expect("AXButton 角色字符串创建失败");
            assert!(is_cf_string(&role));
            assert_ne!(
                // SAFETY: role 与 same_role 都是有效的 CFString，CFEqual 只比较内容
                unsafe { CFEqual(role.as_ptr(), same_role.as_ptr()) },
                0
            );
            assert_eq!(
                // SAFETY: role 与 other_role 都是有效的 CFString，CFEqual 只比较内容
                unsafe { CFEqual(role.as_ptr(), other_role.as_ptr()) },
                0
            );
            // SAFETY: kCFBooleanTrue 是 Core Foundation 导出的进程生命周期全局常量
            let true_value = unsafe { kCFBooleanTrue };
            assert!(!true_value.is_null());
            // SAFETY: CFGetTypeID/CFBooleanGetTypeID 只读取类型标识
            assert!(unsafe { CFGetTypeID(true_value) == CFBooleanGetTypeID() });
            drop(role);
            drop(same_role);
            drop(other_role);
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use super::{AxCaptureOutcome, AxError, AxUnavailableReason, AxWindowToken};
    use std::time::Duration;

    /// 非 macOS 平台不提供 Accessibility 授权探测
    ///
    /// @return 固定返回 `None`
    pub(super) fn is_process_trusted() -> Option<bool> {
        None
    }

    /// 非 macOS 平台不存在 macOS 主线程对象模型
    ///
    /// @return 固定返回 `false`
    pub(super) fn is_process_main_thread() -> bool {
        false
    }

    /// 非 macOS 平台不提供 Accessibility 窗口捕获
    ///
    /// @param _pid 目标应用进程标识
    /// @return 固定返回平台不支持
    pub(super) fn capture_focused_window(_pid: i32) -> AxCaptureOutcome {
        AxCaptureOutcome::Unavailable(AxUnavailableReason::PlatformUnsupported)
    }

    /// 非 macOS 平台不提供 Accessibility 窗口恢复
    ///
    /// @param _token 窗口令牌
    /// @return 固定返回平台不支持
    /// @throws AxError 始终返回平台不支持
    pub(super) fn raise_and_focus_window(_token: AxWindowToken) -> Result<(), AxError> {
        Err(AxError::PlatformUnsupported)
    }

    /// 非 macOS 平台不提供 Accessibility 窗口释放
    ///
    /// @param _token 窗口令牌
    /// @return 固定返回平台不支持
    /// @throws AxError 始终返回平台不支持
    pub(super) fn release_window_token(_token: AxWindowToken) -> Result<(), AxError> {
        Err(AxError::PlatformUnsupported)
    }

    /// 非 macOS 平台不提供 macOS 主 RunLoop 驱动
    ///
    /// @param _interval 驱动等待时间
    /// @return 固定返回平台不支持
    /// @throws AxError 始终返回平台不支持
    pub(super) fn drive_main_run_loop_once(_interval: Duration) -> Result<(), AxError> {
        Err(AxError::PlatformUnsupported)
    }
}
