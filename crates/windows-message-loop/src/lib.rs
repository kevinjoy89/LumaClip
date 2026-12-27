#![deny(unsafe_code)]

/// 等待并派发当前线程的待处理窗口消息
///
/// 该函数供拥有线程亲和窗口对象的专用工作线程调用，在 Windows 上最多等待指定毫秒后
/// 抽干当前线程消息队列，其他平台为空操作
///
/// @param timeout_ms 等待窗口消息的最长毫秒数
/// @author LumaClip Contributors
/// @since 2026-12-26
pub fn pump_pending_messages(timeout_ms: u32) {
    #[cfg(windows)]
    platform::pump_pending_messages(timeout_ms);
    #[cfg(not(windows))]
    let _ = timeout_ms;
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod platform {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MsgWaitForMultipleObjectsEx, PeekMessageW, TranslateMessage, MSG,
        PM_REMOVE, QS_ALLINPUT,
    };

    /// 在 Windows 消息循环中等待输入并派发当前线程的全部消息
    ///
    /// @param timeout_ms 等待窗口消息的最长毫秒数
    pub(super) fn pump_pending_messages(timeout_ms: u32) {
        // SAFETY: 不传入句柄数组，仅等待当前线程消息队列或超时
        unsafe {
            MsgWaitForMultipleObjectsEx(0, std::ptr::null(), timeout_ms, QS_ALLINPUT, 0);
        }
        // SAFETY: MSG 是普通 C 结构体，零初始化后由 PeekMessageW 填充
        let mut message = unsafe { std::mem::zeroed::<MSG>() };
        // SAFETY: message 位于栈上且只由当前线程访问，空窗口句柄表示抽取线程消息
        unsafe {
            while PeekMessageW(&mut message, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
}
