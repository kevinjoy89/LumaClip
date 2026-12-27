#![cfg_attr(
    not(any(target_os = "windows", target_os = "macos", target_os = "linux")),
    allow(dead_code)
)]

use crate::{GlobalHotkeyPort, PortError};
use global_hotkey::{
    hotkey::HotKey, GlobalHotKeyEvent, GlobalHotKeyEventReceiver, GlobalHotKeyManager, HotKeyState,
};

/// Windows 平台使用的线程亲和快捷键管理器
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[cfg(target_os = "windows")]
type HotkeyManager = windows_hotkey::WindowsHotkeyManager;

/// 其他平台直接使用依赖库提供的线程安全快捷键管理器
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[cfg(not(target_os = "windows"))]
type HotkeyManager = GlobalHotKeyManager;

/// Windows 全局快捷键管理器的工作线程封装
///
/// 依赖库的管理器持有线程亲和的窗口句柄且未实现 `Send`，这里把创建、消息泵、注册、
/// 注销与销毁全部限制在同一工作线程，使端口本身可以安全跨线程传递
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[cfg(target_os = "windows")]
mod windows_hotkey {
    use super::*;
    use lumaclip_windows_message_loop::pump_pending_messages;
    use std::sync::mpsc::{self, Sender, SyncSender, TryRecvError};
    use std::thread::{self, JoinHandle};

    /// Windows 全局快捷键工作线程命令
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    enum HotkeyCommand {
        /// 注册快捷键并等待结果
        Register(HotKey, SyncSender<Result<(), global_hotkey::Error>>),
        /// 注销快捷键并等待结果
        Unregister(HotKey, SyncSender<Result<(), global_hotkey::Error>>),
    }

    /// 在独占线程中持有并驱动 Windows 全局快捷键管理器
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub(super) struct WindowsHotkeyManager {
        /// 发送到工作线程的命令通道
        commands: Option<Sender<HotkeyCommand>>,
        /// 独占窗口消息泵的工作线程
        worker: Option<JoinHandle<()>>,
    }

    impl WindowsHotkeyManager {
        /// 启动工作线程并创建线程亲和的全局快捷键管理器
        ///
        /// @return 管理器创建成功时返回可跨线程传递的端口
        /// @throws global_hotkey::Error 创建窗口、启动线程或等待初始化失败时返回
        pub(super) fn new() -> Result<Self, global_hotkey::Error> {
            let (command_tx, command_rx) = mpsc::channel();
            let (ready_tx, ready_rx) = mpsc::sync_channel(1);
            let worker = thread::Builder::new()
                .name("lumaclip-windows-hotkey".into())
                .spawn(move || {
                    let manager = match GlobalHotKeyManager::new() {
                        Ok(manager) => {
                            let _ = ready_tx.send(Ok(()));
                            manager
                        }
                        Err(error) => {
                            let _ = ready_tx.send(Err(error));
                            return;
                        }
                    };
                    loop {
                        // 等待窗口消息或短暂超时后统一抽干队列，保证工作线程能及时处理命令
                        pump_pending_messages(10);
                        match command_rx.try_recv() {
                            Ok(HotkeyCommand::Register(hotkey, reply)) => {
                                let _ = reply.send(manager.register(hotkey));
                            }
                            Ok(HotkeyCommand::Unregister(hotkey, reply)) => {
                                let _ = reply.send(manager.unregister(hotkey));
                            }
                            Err(TryRecvError::Empty) => {}
                            Err(TryRecvError::Disconnected) => break,
                        }
                    }
                })
                .map_err(global_hotkey::Error::OsError)?;
            match ready_rx.recv() {
                Ok(Ok(())) => Ok(Self {
                    commands: Some(command_tx),
                    worker: Some(worker),
                }),
                Ok(Err(error)) => {
                    let _ = worker.join();
                    Err(error)
                }
                Err(_) => {
                    let _ = worker.join();
                    Err(unavailable_error())
                }
            }
        }

        /// 在工作线程注册全局快捷键并同步等待结果
        ///
        /// @param hotkey 待注册的快捷键
        /// @return 注册成功时返回 `Ok(())`
        /// @throws global_hotkey::Error 快捷键冲突、平台失败或工作线程不可用时返回
        pub(super) fn register(&self, hotkey: HotKey) -> Result<(), global_hotkey::Error> {
            self.send(|reply| HotkeyCommand::Register(hotkey, reply))
        }

        /// 在工作线程注销全局快捷键并同步等待结果
        ///
        /// @param hotkey 待注销的快捷键
        /// @return 注销成功时返回 `Ok(())`
        /// @throws global_hotkey::Error 平台取消失败或工作线程不可用时返回
        pub(super) fn unregister(&self, hotkey: HotKey) -> Result<(), global_hotkey::Error> {
            self.send(|reply| HotkeyCommand::Unregister(hotkey, reply))
        }

        /// 向工作线程发送命令并等待同步回复
        ///
        /// @param build 根据回复通道构造命令的闭包
        /// @return 工作线程返回的操作结果
        /// @throws global_hotkey::Error 命令通道断开或回复失败时返回
        fn send<F>(&self, build: F) -> Result<(), global_hotkey::Error>
        where
            F: FnOnce(SyncSender<Result<(), global_hotkey::Error>>) -> HotkeyCommand,
        {
            let Some(commands) = self.commands.as_ref() else {
                return Err(unavailable_error());
            };
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            commands
                .send(build(reply_tx))
                .map_err(|_| unavailable_error())?;
            reply_rx.recv().map_err(|_| unavailable_error())?
        }
    }

    impl Drop for WindowsHotkeyManager {
        /// 断开命令通道并等待工作线程销毁窗口句柄
        fn drop(&mut self) {
            self.commands.take();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    /// 构造工作线程不可用的平台错误
    ///
    /// @return 映射为快捷键后端不可用的底层系统错误
    fn unavailable_error() -> global_hotkey::Error {
        global_hotkey::Error::OsError(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "全局快捷键工作线程不可用",
        ))
    }
}

/// 基于 `global-hotkey` 的系统全局快捷键端口
///
/// 该适配器持有注册管理器和当前快捷键，确保管理器在桌面消息循环存活期间不被释放
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct NativeGlobalHotkey {
    manager: Option<HotkeyManager>,
    registered: Option<HotKey>,
    unavailable_reason: Option<String>,
}

/// 读取原生全局快捷键事件队列
///
/// 宿主事件循环应在自己的 UI 线程上调用此函数，并将 `Pressed` 事件转换为业务输入。
/// 注册端口不会启动额外线程，也不会替宿主决定窗口行为
///
/// @return 当前队列中已到达的快捷键事件
pub fn drain_events() -> Vec<GlobalHotKeyEvent> {
    event_receiver().try_iter().collect()
}

/// 读取当前队列中已按下的快捷键事件数量。
///
/// 释放事件不会触发业务命令，宿主可以据此把系统事件转换为一次
/// `ShellInput::GlobalHotkey`，避免一次按键开关两次选择器。
pub fn drain_pressed_event_count() -> usize {
    drain_events()
        .into_iter()
        .filter(|event| event.state() == HotKeyState::Pressed)
        .count()
}

/// 返回 global-hotkey 的共享事件接收端
///
/// 该函数用于需要自定义轮询策略的宿主，接收端由依赖库全局持有
///
/// @return 全局快捷键事件接收端
pub fn event_receiver() -> &'static GlobalHotKeyEventReceiver {
    GlobalHotKeyEvent::receiver()
}

impl NativeGlobalHotkey {
    /// 创建当前平台的全局快捷键端口
    ///
    /// Wayland 会话只有在同时暴露 X11 `DISPLAY` 时才尝试 X11 后端，否则明确报告能力不可用
    ///
    /// @return 原生快捷键端口
    pub fn new() -> Self {
        if !Self::platform_supported() {
            return Self::unavailable("当前平台未提供 global-hotkey 后端");
        }

        #[cfg(target_os = "linux")]
        if std::env::var_os("WAYLAND_DISPLAY").is_some() && std::env::var_os("DISPLAY").is_none() {
            return Self::unavailable("当前 Wayland 会话未提供 X11 全局快捷键后端");
        }

        match HotkeyManager::new() {
            Ok(manager) => Self {
                manager: Some(manager),
                registered: None,
                unavailable_reason: None,
            },
            Err(error) => Self::unavailable(error.to_string()),
        }
    }

    /// 返回当前平台是否由依赖库实现了全局快捷键后端
    ///
    /// @return Windows、macOS 和 X11 Linux 返回 `true`
    fn platform_supported() -> bool {
        cfg!(any(
            target_os = "windows",
            target_os = "macos",
            target_os = "linux"
        ))
    }

    /// 创建一个记录不可用原因的端口
    ///
    /// @param reason 用户可见的能力降级原因
    /// @return 不可用的快捷键端口
    fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            manager: None,
            registered: None,
            unavailable_reason: Some(reason.into()),
        }
    }

    /// 返回当前端口是否已经完成平台初始化
    ///
    /// @return 初始化成功时返回 `true`
    pub fn is_available(&self) -> bool {
        self.manager.is_some()
    }

    /// 返回当前已注册快捷键
    ///
    /// @return 已注册时返回快捷键，否则返回 `None`
    pub fn registered_hotkey(&self) -> Option<HotKey> {
        self.registered
    }

    /// 将 global-hotkey 错误映射到应用服务稳定错误码
    ///
    /// @param error 平台库错误
    /// @return 应用服务端口错误
    fn map_error(error: global_hotkey::Error) -> PortError {
        use global_hotkey::Error;

        let (code, message) = match error {
            Error::HotKeyParseError(message)
            | Error::UnrecognizedHotKeyCode(message)
            | Error::EmptyHotKeyToken(message)
            | Error::UnexpectedHotKeyFormat(message) => ("hotkey_invalid", message),
            Error::AlreadyRegistered(hotkey) => {
                ("hotkey_conflict", format!("快捷键已被占用: {hotkey}"))
            }
            Error::FailedToRegister(message) => ("hotkey_conflict", message),
            Error::FailedToWatchMediaKeyEvent => {
                ("hotkey_unavailable", "平台无法监听全局快捷键事件".into())
            }
            other => ("hotkey_unavailable", other.to_string()),
        };
        PortError::new(code, message)
    }
}

impl Default for NativeGlobalHotkey {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalHotkeyPort for NativeGlobalHotkey {
    fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
        let hotkey: HotKey = shortcut.parse().map_err(|error| {
            PortError::new("hotkey_invalid", format!("无法解析全局快捷键: {error}"))
        })?;

        if let Some(current) = self.registered {
            if current == hotkey {
                return Ok(());
            }
            return Err(PortError::new(
                "hotkey_conflict",
                "已有快捷键注册，拒绝静默替换",
            ));
        }

        let Some(manager) = self.manager.as_ref() else {
            return Err(PortError::new(
                "hotkey_unavailable",
                self.unavailable_reason
                    .clone()
                    .unwrap_or_else(|| "当前平台未提供全局快捷键后端".into()),
            ));
        };

        manager.register(hotkey).map_err(Self::map_error)?;
        self.registered = Some(hotkey);
        Ok(())
    }

    /// 注销当前已注册的全局快捷键
    ///
    /// 只有用户明确要求更换快捷键时才会调用，注册路径自身仍拒绝静默替换
    ///
    /// @return 注销成功或没有已注册快捷键时返回 `Ok(())`
    /// @throws PortError 平台注销失败时返回
    fn unregister(&mut self) -> Result<(), PortError> {
        let Some(current) = self.registered else {
            return Ok(());
        };
        let Some(manager) = self.manager.as_ref() else {
            self.registered = None;
            return Ok(());
        };
        manager.unregister(current).map_err(Self::map_error)?;
        self.registered = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_command_or_control_shortcut() {
        let hotkey: HotKey = "CmdOrCtrl+Shift+V".parse().expect("快捷键应可解析");
        assert_eq!(hotkey.key, global_hotkey::hotkey::Code::KeyV);
        assert!(hotkey
            .mods
            .contains(global_hotkey::hotkey::Modifiers::SHIFT));
    }

    #[test]
    fn rejects_replacement_after_registration() {
        let first: HotKey = "CmdOrCtrl+Shift+V".parse().unwrap();
        let mut port = NativeGlobalHotkey {
            manager: None,
            registered: Some(first),
            unavailable_reason: Some("测试端口".into()),
        };
        let error = port.register("CmdOrCtrl+Shift+L").unwrap_err();
        assert_eq!(error.code, "hotkey_conflict");
    }

    #[test]
    fn unsupported_error_has_stable_code() {
        let error = NativeGlobalHotkey::map_error(global_hotkey::Error::FailedToRegister(
            "occupied".into(),
        ));
        assert_eq!(error.code, "hotkey_conflict");
    }

    /// 验证注销快捷键会清空已注册状态
    #[test]
    fn unregister_clears_registered_shortcut() {
        let first: HotKey = "CmdOrCtrl+Shift+V".parse().unwrap();
        let mut port = NativeGlobalHotkey {
            manager: None,
            registered: Some(first),
            unavailable_reason: Some("测试端口".into()),
        };

        port.unregister().expect("未接入管理器时应安全清空状态");

        assert!(port.registered_hotkey().is_none());
    }
}
