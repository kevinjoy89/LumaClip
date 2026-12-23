use super::{
    ApplicationService, ClipboardObservation, ClipboardObservationPort, ClipboardPort,
    ClipboardRepresentations, PortError,
};
use clipboard_domain::{ClipRecord, PasteMode, SensitiveState, SourceApp, UiEvent};

/// Windows 剪切板观察到的一次文本快照
///
/// `sequence` 对应 Windows 剪切板变化序号，平台适配层负责提供单调递增值
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsClipboardSnapshot {
    /// Windows 剪切板变化序号
    pub sequence: u64,
    /// 当前剪切板中的纯文本，没有文本表示时为 `None`
    pub plain_text: Option<String>,
    /// 产生此次变化的来源应用
    pub source_app: Option<SourceApp>,
    /// 同次观察中可用的全部内容表示
    pub representations: ClipboardRepresentations,
    /// 平台识别出的敏感状态
    pub sensitive: SensitiveState,
    /// 观察到变化时的时间戳
    pub observed_at_ms: i64,
}

impl WindowsClipboardSnapshot {
    /// 创建一次 Windows 纯文本快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给 Windows 采集循环的快照
    pub fn text(
        sequence: u64,
        plain_text: impl Into<String>,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        let plain_text = plain_text.into();
        Self {
            sequence,
            plain_text: Some(plain_text.clone()),
            source_app,
            representations: ClipboardRepresentations::from_plain_text(plain_text),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建没有纯文本表示的剪切板快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 不会进入文本历史的快照
    pub fn without_text(sequence: u64, source_app: Option<SourceApp>, observed_at_ms: i64) -> Self {
        Self {
            sequence,
            plain_text: None,
            source_app,
            representations: ClipboardRepresentations::default(),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建包含多表示和敏感状态的 Windows 快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param representations 可用内容表示
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @param sensitive 平台识别出的敏感状态
    /// @return 可交给 Windows 采集循环的快照
    pub fn with_representations(
        sequence: u64,
        representations: ClipboardRepresentations,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
        sensitive: SensitiveState,
    ) -> Self {
        Self {
            sequence,
            plain_text: representations.plain_text().map(str::to_owned),
            source_app,
            representations,
            sensitive,
            observed_at_ms,
        }
    }
}

/// Windows 平台 API 的最小抽象
///
/// 真实 Windows 实现可以在 `cfg(windows)` 模块中接入原生 API，应用服务和测试只依赖此端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait WindowsClipboardApi: Send {
    /// 等待并读取下一次剪切板变化
    ///
    /// @return 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    fn next_change(&mut self) -> Result<WindowsClipboardSnapshot, PortError>;

    /// 写入纯文本到系统剪切板
    ///
    /// @param text 要写入的纯文本
    /// @throws PortError 平台 API 写入失败时返回
    fn write_text(&mut self, text: &str) -> Result<(), PortError>;

    /// 写入剪切板中的全部可用表示
    ///
    /// 默认实现回退到纯文本，原生集成可覆盖以保留 HTML、图片和文件表示
    ///
    /// @param representations 要写回的表示集合
    /// @param _mode 写回模式
    /// @throws PortError 平台 API 写入失败时返回
    fn write_representations(
        &mut self,
        representations: &ClipboardRepresentations,
        _mode: PasteMode,
    ) -> Result<(), PortError> {
        let text = representations
            .plain_text()
            .map(str::to_owned)
            .or_else(|| representations.preview_source())
            .ok_or_else(|| {
                PortError::new("plain_text_unavailable", "剪切板表示中没有可写回的纯文本")
            })?;
        self.write_text(&text)
    }
}

/// Windows 文本剪切板端口适配器
///
/// 该适配器只处理纯文本表示，原生平台句柄由 `WindowsClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct WindowsTextClipboardAdapter<A> {
    api: A,
}

impl<A> WindowsTextClipboardAdapter<A> {
    /// 使用平台 API 创建文本剪切板适配器
    ///
    /// @param api Windows 平台 API 抽象
    /// @return 文本剪切板适配器
    pub fn new(api: A) -> Self {
        Self { api }
    }

    /// 返回底层平台 API 的可变引用
    ///
    /// @return 平台 API 可变引用
    pub fn api_mut(&mut self) -> &mut A {
        &mut self.api
    }

    /// 读取下一次平台剪切板变化
    ///
    /// @return 平台剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    pub fn next_change(&mut self) -> Result<WindowsClipboardSnapshot, PortError>
    where
        A: WindowsClipboardApi,
    {
        self.api.next_change()
    }
}

impl<A> ClipboardPort for WindowsTextClipboardAdapter<A>
where
    A: WindowsClipboardApi,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        let text = record.plain_text.as_deref().ok_or_else(|| {
            PortError::new(
                "plain_text_unavailable",
                "当前 Windows 文本端口无法写回该条目的纯文本表示",
            )
        })?;
        match mode {
            PasteMode::Default | PasteMode::PlainText => self.api.write_text(text),
        }
    }

    fn write_representations(
        &mut self,
        record: &ClipRecord,
        representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<(), PortError> {
        if representations.is_empty() {
            return self.write(record, mode);
        }
        self.api.write_representations(representations, mode)
    }
}

/// Windows 文本采集循环
///
/// 每个变化序号最多交给应用服务一次，暂停期间的变化会被消费且不会恢复后补录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct WindowsTextCapture<A> {
    adapter: WindowsTextClipboardAdapter<A>,
    last_sequence: Option<u64>,
}

impl<A> WindowsTextCapture<A>
where
    A: WindowsClipboardApi,
{
    /// 创建 Windows 文本采集循环
    ///
    /// @param api Windows 平台 API 抽象
    /// @return 尚未消费任何变化的采集循环
    pub fn new(api: A) -> Self {
        Self {
            adapter: WindowsTextClipboardAdapter::new(api),
            last_sequence: None,
        }
    }

    /// 读取一次尚未消费的剪切板变化
    ///
    /// @return 尚未消费的剪切板观察结果
    /// @throws PortError 平台观察 API 失败时返回
    pub fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        let snapshot = self.adapter.next_change()?;
        if self.last_sequence == Some(snapshot.sequence) {
            return Ok(None);
        }
        self.last_sequence = Some(snapshot.sequence);
        let representations = if snapshot.representations.is_empty() {
            match snapshot.plain_text {
                Some(plain_text) => ClipboardRepresentations::from_plain_text(plain_text),
                None => return Ok(None),
            }
        } else {
            snapshot.representations
        };
        Ok(Some(
            ClipboardObservation::with_representations_and_sensitive_state(
                representations,
                snapshot.source_app,
                snapshot.observed_at_ms,
                snapshot.sensitive,
            ),
        ))
    }

    /// 轮询一次剪切板变化并交给应用服务
    ///
    /// @param service 应用服务
    /// @return 应用服务产生的 UI 事件
    /// @throws PortError 平台观察 API 失败时返回
    pub fn poll(&mut self, service: &mut ApplicationService) -> Result<Vec<UiEvent>, PortError> {
        Ok(self
            .next_observation()?
            .map(|observation| service.capture(observation))
            .unwrap_or_default())
    }

    /// 返回已消费的最后变化序号
    ///
    /// @return 最后变化序号，没有消费时为 `None`
    pub fn last_sequence(&self) -> Option<u64> {
        self.last_sequence
    }

    /// 返回文本剪切板写回端口
    ///
    /// @return 可用于应用服务构造函数的剪切板端口
    pub fn into_clipboard_port(self) -> WindowsTextClipboardAdapter<A> {
        self.adapter
    }
}

impl<A> ClipboardObservationPort for WindowsTextCapture<A>
where
    A: WindowsClipboardApi,
{
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        self.next_observation()
    }
}

/// Windows 平台真实适配器的编译边界
///
/// Windows 原生实现由上层产品集成注入，非 Windows 构建不会引用平台句柄或平台依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(windows)]
pub mod native {
    use super::{WindowsClipboardApi, WindowsClipboardSnapshot};
    use crate::native_command::{capture, command_available, now_ms, run, sequence, write};
    use crate::{
        AutoPastePort, CapabilityStatus, ForegroundWindowPort, GlobalHotkeyPort,
        PlatformCapabilities, PortError,
    };

    /// 通过 PowerShell 系统命令接入 Windows 剪切板
    ///
    /// 该实现使用系统自带的 PowerShell，不需要额外的 Rust 平台依赖；来源应用和丰富表示由上层原生集成继续扩展
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct WindowsCommandClipboard;

    impl WindowsClipboardApi for WindowsCommandClipboard {
        fn next_change(&mut self) -> Result<WindowsClipboardSnapshot, crate::PortError> {
            let text = capture(
                "powershell.exe",
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "[Console]::Write((Get-Clipboard -Raw))",
                ],
            )?;
            Ok(WindowsClipboardSnapshot::text(
                sequence(&text),
                text,
                None,
                now_ms(),
            ))
        }

        fn write_text(&mut self, text: &str) -> Result<(), crate::PortError> {
            write(
                "powershell.exe",
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "$value = [Console]::In.ReadToEnd(); Set-Clipboard -Value $value",
                ],
                text,
            )
        }
    }

    /// 通过 PowerShell 调用 Win32 API 保存并恢复 Windows 前台窗口
    #[derive(Debug, Default)]
    pub struct WindowsCommandForeground {
        window_handle: Option<String>,
    }

    impl ForegroundWindowPort for WindowsCommandForeground {
        fn remember_current(&mut self) -> Result<(), PortError> {
            let script = r#"
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class LumaClipWindow {
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
}
'@
[LumaClipWindow]::GetForegroundWindow().ToInt64()
"#;
            let window = capture(
                "powershell.exe",
                &["-NoProfile", "-NonInteractive", "-Command", script],
            )?;
            let window = window.trim().to_owned();
            if window.is_empty()
                || window == "0"
                || !window.chars().all(|value| value.is_ascii_digit())
            {
                return Err(PortError::new(
                    "foreground_capture_failed",
                    "PowerShell 未返回当前 Windows 前台窗口",
                ));
            }
            self.window_handle = Some(window);
            Ok(())
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            let window = self.window_handle.as_deref().ok_or_else(|| {
                PortError::new("foreground_restore_failed", "没有可恢复的 Windows 前台窗口")
            })?;
            let script = format!(
                r#"
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class LumaClipWindow {{
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr handle);
}}
'@
[LumaClipWindow]::SetForegroundWindow([IntPtr]::new({window}))
"#
            );
            run(
                "powershell.exe",
                &["-NoProfile", "-NonInteractive", "-Command", &script],
            )
            .map_err(|error| PortError::new("foreground_restore_failed", error.message))
        }
    }

    /// 通过 PowerShell SendKeys 向恢复的 Windows 窗口发送 Ctrl+V
    #[derive(Clone, Copy, Debug, Default)]
    pub struct WindowsCommandAutoPaste;

    impl AutoPastePort for WindowsCommandAutoPaste {
        fn paste(&mut self) -> Result<(), PortError> {
            run(
                "powershell.exe",
                &[
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait('^v')",
                ],
            )
            .map_err(|error| PortError::new("auto_paste_failed", error.message))
        }
    }

    /// Windows 平台能力快照
    ///
    /// 快照根据 PowerShell 系统边界是否可启动生成，权限错误只影响对应能力
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct WindowsCapabilities {
        /// 系统剪切板状态
        pub clipboard: CapabilityStatus,
        /// 全局快捷键状态
        pub global_hotkey: CapabilityStatus,
        /// 自动粘贴状态
        pub auto_paste: CapabilityStatus,
        /// 原前台窗口恢复状态
        pub foreground_window: CapabilityStatus,
    }

    impl WindowsCapabilities {
        /// 探测当前 Windows 命令边界
        ///
        /// @return Windows 平台能力快照
        pub fn from_environment() -> Self {
            let powershell_available = command_available("powershell.exe");
            let command_status = if powershell_available {
                CapabilityStatus::Available
            } else {
                CapabilityStatus::Unavailable {
                    reason: "未找到 powershell.exe 系统边界".into(),
                }
            };
            Self {
                clipboard: command_status.clone(),
                global_hotkey: CapabilityStatus::Unavailable {
                    reason: "Windows 原生热键端口等待宿主消息循环接入".into(),
                },
                auto_paste: command_status.clone(),
                foreground_window: command_status,
            }
        }

        /// 将 Windows 能力转换为应用服务通用快照
        ///
        /// @return 应用服务平台能力快照
        pub fn platform_capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                clipboard: self.clipboard.clone(),
                global_hotkey: self.global_hotkey.clone(),
                auto_paste: self.auto_paste.clone(),
                foreground_window: self.foreground_window.clone(),
            }
        }
    }

    /// Windows 原生全局快捷键边界
    ///
    /// 当前宿主没有系统消息循环时明确报告不可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct WindowsCommandGlobalHotkey;

    impl GlobalHotkeyPort for WindowsCommandGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            if shortcut.trim().is_empty() {
                return Err(PortError::new("hotkey_invalid", "全局快捷键不能为空"));
            }
            let _ = command_available("powershell.exe");
            let _ = shortcut;
            Err(PortError::new(
                "hotkey_unavailable",
                "Windows 原生热键端口等待宿主消息循环接入",
            ))
        }
    }

    /// Windows 原生剪切板边界的兼容别名
    pub type WindowsNativeBoundary = WindowsCommandClipboard;
}

/// 非 Windows 构建的适配器边界
///
/// 本机测试使用 fake API，不链接任何 Windows 平台库
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(not(windows))]
pub mod native {
    /// 非 Windows 平台边界标记
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct WindowsNativeBoundary;
}
