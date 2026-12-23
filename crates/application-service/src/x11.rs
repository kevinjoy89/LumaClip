use super::{
    ApplicationService, CapabilityStatus, ClipboardObservation, ClipboardObservationPort,
    ClipboardPort, ClipboardRepresentations, PlatformCapabilities, PortError,
};
use clipboard_domain::{ClipRecord, PasteMode, SensitiveState, SourceApp, UiEvent};

/// Linux X11 剪切板来源应用的可用状态
///
/// X11 选择所有权事件可以稳定地报告剪切板变化，但来源窗口属性可能被窗口管理器隐藏
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum X11SourceAppStatus {
    /// 已读取到来源应用信息
    Available(SourceApp),
    /// 当前会话无法读取来源应用信息
    Unavailable { reason: String },
}

impl X11SourceAppStatus {
    /// 创建可用的来源应用状态
    ///
    /// @param source_app 来源应用信息
    /// @return 可用的来源应用状态
    pub fn available(source_app: SourceApp) -> Self {
        Self::Available(source_app)
    }

    /// 创建不可用的来源应用状态
    ///
    /// @param reason 来源应用不可用的原因
    /// @return 不可用的来源应用状态
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::Unavailable {
            reason: reason.into(),
        }
    }

    /// 将来源应用状态转换为应用服务使用的可选元数据
    ///
    /// @return 可用时返回来源应用，不可用时返回 `None`
    pub fn into_option(self) -> Option<SourceApp> {
        match self {
            Self::Available(source_app) => Some(source_app),
            Self::Unavailable { .. } => None,
        }
    }
}

/// Linux X11 剪切板支持等级
///
/// Tier A 表示监听、文本读写和应用服务闭环均可提供
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum X11CapabilityTier {
    /// X11 首版完整能力等级
    TierA,
}

/// Linux X11 平台能力快照
///
/// 来源应用信息属于可降级元数据，缺失时不影响文本历史和写回能力
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X11Capabilities {
    /// 当前 X11 支持等级
    pub tier: X11CapabilityTier,
    /// X11 剪切板监听和文本读写状态
    pub clipboard: CapabilityStatus,
    /// 来源应用属性读取状态
    pub source_app: CapabilityStatus,
    /// X11 全局快捷键状态
    pub global_hotkey: CapabilityStatus,
    /// X11 自动粘贴状态
    pub auto_paste: CapabilityStatus,
    /// X11 原前台窗口恢复状态
    pub foreground_window: CapabilityStatus,
}

impl X11Capabilities {
    /// 创建全部 X11 文本能力可用的 Tier A 快照
    ///
    /// @return X11 Tier A 能力快照
    pub fn tier_a() -> Self {
        Self {
            tier: X11CapabilityTier::TierA,
            clipboard: CapabilityStatus::Available,
            source_app: CapabilityStatus::Available,
            global_hotkey: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Available,
            foreground_window: CapabilityStatus::Available,
        }
    }

    /// 创建来源应用不可用但剪切板闭环仍可用的 Tier A 快照
    ///
    /// @param reason 来源应用属性不可用的原因
    /// @return 带降级来源应用状态的 X11 Tier A 能力快照
    pub fn tier_a_without_source_app(reason: impl Into<String>) -> Self {
        Self {
            tier: X11CapabilityTier::TierA,
            clipboard: CapabilityStatus::Available,
            source_app: CapabilityStatus::Unavailable {
                reason: reason.into(),
            },
            global_hotkey: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Available,
            foreground_window: CapabilityStatus::Available,
        }
    }

    /// 根据当前 X11 会话和命令边界探测能力
    ///
    /// @return 带有命令缺失和会话缺失原因的 X11 能力快照
    pub fn from_environment() -> Self {
        let has_display = std::env::var_os("DISPLAY").is_some();
        let clipboard_available = has_display
            && (crate::native_command::command_available("xclip")
                || crate::native_command::command_available("xsel"));
        let clipboard = if clipboard_available {
            CapabilityStatus::Available
        } else if !has_display {
            CapabilityStatus::Unavailable {
                reason: "当前进程没有可用的 X11 DISPLAY".into(),
            }
        } else {
            CapabilityStatus::Unavailable {
                reason: "未找到 xclip 或 xsel 剪切板命令".into(),
            }
        };
        let xdotool_available = has_display && crate::native_command::command_available("xdotool");
        let xdotool_status = if xdotool_available {
            CapabilityStatus::Available
        } else {
            CapabilityStatus::Unavailable {
                reason: "未找到 xdotool，窗口恢复和自动粘贴不可用".into(),
            }
        };
        Self {
            tier: X11CapabilityTier::TierA,
            clipboard,
            source_app: CapabilityStatus::Unavailable {
                reason: "命令行 X11 边界无法读取来源窗口属性".into(),
            },
            global_hotkey: CapabilityStatus::Unavailable {
                reason: "X11 原生热键端口等待宿主消息循环接入".into(),
            },
            auto_paste: xdotool_status.clone(),
            foreground_window: xdotool_status,
        }
    }

    /// 将 X11 能力映射到应用服务的通用能力快照
    ///
    /// @return 应用服务可直接消费的平台能力快照
    pub fn platform_capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            clipboard: self.clipboard.clone(),
            global_hotkey: self.global_hotkey.clone(),
            auto_paste: self.auto_paste.clone(),
            foreground_window: self.foreground_window.clone(),
        }
    }
}

/// Linux X11 剪切板观察到的一次文本快照
///
/// `sequence` 由 XFixes selection-owner 变化或平台适配层提供的单调标识填充
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct X11ClipboardSnapshot {
    /// X11 剪切板变化序号
    pub sequence: u64,
    /// 当前剪切板中的纯文本，没有文本表示时为 `None`
    pub plain_text: Option<String>,
    /// 产生此次变化的来源应用，无法读取时为 `None`
    pub source_app: Option<SourceApp>,
    /// 同次观察中可用的全部内容表示
    pub representations: ClipboardRepresentations,
    /// 平台识别出的敏感状态
    pub sensitive: SensitiveState,
    /// 观察到变化时的时间戳
    pub observed_at_ms: i64,
}

impl X11ClipboardSnapshot {
    /// 创建一次 X11 纯文本快照
    ///
    /// @param sequence X11 剪切板变化序号
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给 X11 采集循环的快照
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

    /// 创建没有纯文本表示的 X11 剪切板快照
    ///
    /// @param sequence X11 剪切板变化序号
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

    /// 创建包含多表示和敏感状态的 X11 快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param representations 可用内容表示
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @param sensitive 平台识别出的敏感状态
    /// @return 可交给 X11 采集循环的快照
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

    /// 返回此快照中来源应用的可用状态
    ///
    /// X11 未提供窗口属性时使用稳定的降级原因，不影响文本采集
    ///
    /// @return 来源应用可用或不可用状态
    pub fn source_app_status(&self) -> X11SourceAppStatus {
        self.source_app.clone().map_or_else(
            || X11SourceAppStatus::unavailable("X11 窗口属性不可用"),
            X11SourceAppStatus::available,
        )
    }
}

/// Linux X11 剪切板 API 的最小抽象
///
/// 真实 X11 适配器可以在上层注入 XFixes/X11 句柄，应用服务和测试只依赖此端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait X11ClipboardApi: Send {
    /// 等待并读取下一次 X11 剪切板变化
    ///
    /// @return X11 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    fn next_change(&mut self) -> Result<X11ClipboardSnapshot, PortError>;

    /// 写入纯文本到 X11 系统剪切板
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

/// Linux X11 文本剪切板端口适配器
///
/// 该适配器只处理纯文本表示，原生 X11 句柄由 `X11ClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct X11TextClipboardAdapter<A> {
    api: A,
}

impl<A> X11TextClipboardAdapter<A> {
    /// 使用 X11 平台 API 创建文本剪切板适配器
    ///
    /// @param api X11 剪切板 API 抽象
    /// @return 文本剪切板适配器
    pub fn new(api: A) -> Self {
        Self { api }
    }

    /// 返回底层 X11 平台 API 的可变引用
    ///
    /// @return X11 平台 API 可变引用
    pub fn api_mut(&mut self) -> &mut A {
        &mut self.api
    }

    /// 读取下一次 X11 剪切板变化
    ///
    /// @return X11 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    pub fn next_change(&mut self) -> Result<X11ClipboardSnapshot, PortError>
    where
        A: X11ClipboardApi,
    {
        self.api.next_change()
    }
}

impl<A> ClipboardPort for X11TextClipboardAdapter<A>
where
    A: X11ClipboardApi,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        let text = record.plain_text.as_deref().ok_or_else(|| {
            PortError::new(
                "plain_text_unavailable",
                "当前 Linux X11 文本端口无法写回该条目的纯文本表示",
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

/// Linux X11 文本剪切板采集循环
///
/// 每个变化序号最多交给应用服务一次，暂停期间的变化会被消费且不会恢复后补录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct X11TextCapture<A> {
    adapter: X11TextClipboardAdapter<A>,
    last_sequence: Option<u64>,
}

impl<A> X11TextCapture<A>
where
    A: X11ClipboardApi,
{
    /// 创建 Linux X11 文本采集循环
    ///
    /// @param api X11 剪切板 API 抽象
    /// @return 尚未消费任何变化的采集循环
    pub fn new(api: A) -> Self {
        Self {
            adapter: X11TextClipboardAdapter::new(api),
            last_sequence: None,
        }
    }

    /// 读取一次尚未消费的 X11 剪切板变化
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

    /// 执行一次 X11 文本采集 runner
    ///
    /// 该方法与 `poll` 等价，便于桌面集成层按 runner 语义接入事件循环
    ///
    /// @param service 应用服务
    /// @return 应用服务产生的 UI 事件
    /// @throws PortError 平台观察 API 失败时返回
    pub fn run_once(
        &mut self,
        service: &mut ApplicationService,
    ) -> Result<Vec<UiEvent>, PortError> {
        self.poll(service)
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
    pub fn into_clipboard_port(self) -> X11TextClipboardAdapter<A> {
        self.adapter
    }
}

impl<A> ClipboardObservationPort for X11TextCapture<A>
where
    A: X11ClipboardApi,
{
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        self.next_observation()
    }
}

/// Linux X11 文本采集 runner 的语义别名
///
/// 该别名保留采集循环与应用服务之间的测试 seam
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub type X11TextCaptureRunner<A> = X11TextCapture<A>;

/// Linux 平台真实 X11 适配器的编译边界
///
/// 原生 API 由上层桌面集成层实现并通过 `X11ClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(target_os = "linux")]
pub mod native {
    use super::{X11ClipboardApi, X11ClipboardSnapshot};
    use crate::native_command::{
        capture, capture_bytes, now_ms, run, sequence_bytes, write, write_bytes,
    };
    use crate::{
        AutoPastePort, ClipboardRepresentation, ClipboardRepresentations, ForegroundWindowPort,
        GlobalHotkeyPort, PortError,
    };

    /// 通过 `xclip` 接入 Linux X11 剪切板
    ///
    /// 该实现使用桌面常见的 `xclip` 命令，不链接 X11 开发库；来源应用和丰富表示由上层 X11 集成继续扩展
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct X11CommandClipboard;

    impl X11ClipboardApi for X11CommandClipboard {
        fn next_change(&mut self) -> Result<X11ClipboardSnapshot, crate::PortError> {
            let text =
                capture("xclip", &["-selection", "clipboard", "-o"]).or_else(|xclip_error| {
                    capture("xsel", &["--clipboard", "--output"]).map_err(|_| xclip_error)
                })?;
            let mut values = vec![ClipboardRepresentation::PlainText(text)];
            append_text_representation(&mut values, "text/html", |args| capture("xclip", args));
            append_bytes_representation(&mut values, "text/rtf");
            append_bytes_representation(&mut values, "image/png");
            let representations = ClipboardRepresentations::new(values);
            Ok(X11ClipboardSnapshot::with_representations(
                representation_sequence(&representations),
                representations,
                None,
                now_ms(),
                clipboard_domain::SensitiveState::Normal,
            ))
        }

        fn write_text(&mut self, text: &str) -> Result<(), crate::PortError> {
            write("xclip", &["-selection", "clipboard", "-in"], text).or_else(|xclip_error| {
                write("xsel", &["--clipboard", "--input"], text).map_err(|_| xclip_error)
            })
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), crate::PortError> {
            if matches!(mode, clipboard_domain::PasteMode::PlainText) {
                return write_plain_text(self, representations);
            }
            for value in representations.iter() {
                let (ClipboardRepresentation::Image { mime_type, data }
                | ClipboardRepresentation::RichText { mime_type, data }) = value
                else {
                    continue;
                };
                if mime_type.eq_ignore_ascii_case("text/html")
                    || mime_type.eq_ignore_ascii_case("text/rtf")
                    || mime_type.eq_ignore_ascii_case("image/png")
                {
                    let args = ["-selection", "clipboard", "-t", mime_type.as_str(), "-in"];
                    return write_bytes("xclip", &args, data);
                }
            }
            if let Some(html) = representations.iter().find_map(|value| match value {
                ClipboardRepresentation::Html(value) => Some(value.as_bytes()),
                _ => None,
            }) {
                let args = ["-selection", "clipboard", "-t", "text/html", "-in"];
                return write_bytes("xclip", &args, html);
            }
            write_plain_text(self, representations)
        }
    }

    /// 尝试读取指定 MIME 类型的 UTF-8 表示并追加到集合
    ///
    /// @param values 表示集合
    /// @param mime_type 要读取的 MIME 类型
    /// @param read 读取命令回调
    fn append_text_representation<F>(
        values: &mut Vec<ClipboardRepresentation>,
        mime_type: &str,
        read: F,
    ) where
        F: FnOnce(&[&str]) -> Result<String, PortError>,
    {
        let args = ["-selection", "clipboard", "-t", mime_type, "-o"];
        let Ok(value) = read(&args) else {
            return;
        };
        if value.is_empty() {
            return;
        }
        if mime_type.eq_ignore_ascii_case("text/html") {
            values.push(ClipboardRepresentation::Html(value));
        }
    }

    /// 尝试读取指定 MIME 类型的二进制表示并追加到集合
    ///
    /// @param values 表示集合
    /// @param mime_type 要读取的 MIME 类型
    fn append_bytes_representation(values: &mut Vec<ClipboardRepresentation>, mime_type: &str) {
        let args = ["-selection", "clipboard", "-t", mime_type, "-o"];
        let Ok(data) = capture_bytes("xclip", &args) else {
            return;
        };
        if data.is_empty() {
            return;
        }
        if mime_type.starts_with("image/") {
            values.push(ClipboardRepresentation::Image {
                mime_type: mime_type.into(),
                data,
            });
        } else {
            values.push(ClipboardRepresentation::RichText {
                mime_type: mime_type.into(),
                data,
            });
        }
    }

    /// 计算所有表示的变化令牌
    ///
    /// @param representations 剪切板表示集合
    /// @return 稳定的非零变化令牌
    fn representation_sequence(representations: &ClipboardRepresentations) -> u64 {
        let mut bytes = Vec::new();
        for value in representations.iter() {
            match value {
                ClipboardRepresentation::PlainText(text) | ClipboardRepresentation::Html(text) => {
                    bytes.extend_from_slice(text.as_bytes());
                }
                ClipboardRepresentation::RichText { mime_type, data }
                | ClipboardRepresentation::Image { mime_type, data } => {
                    bytes.extend_from_slice(mime_type.as_bytes());
                    bytes.extend_from_slice(data);
                }
                ClipboardRepresentation::File { uri, .. }
                | ClipboardRepresentation::Uri { uri } => bytes.extend_from_slice(uri.as_bytes()),
            }
        }
        sequence_bytes(&bytes)
    }

    /// 用集合中的纯文本表示写回 X11 剪切板
    ///
    /// @param clipboard X11 剪切板端口
    /// @param representations 剪切板表示集合
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError 没有纯文本表示或系统写回失败时返回
    fn write_plain_text(
        clipboard: &mut X11CommandClipboard,
        representations: &ClipboardRepresentations,
    ) -> Result<(), PortError> {
        let text = representations
            .plain_text()
            .map(str::to_owned)
            .or_else(|| representations.preview_source())
            .ok_or_else(|| {
                PortError::new("plain_text_unavailable", "剪切板表示中没有可写回的纯文本")
            })?;
        clipboard.write_text(&text)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// HTML 读取应固定使用 xclip 的 MIME 参数
        #[test]
        fn html_reader_uses_stable_mime_arguments() {
            let mut values = Vec::new();
            append_text_representation(&mut values, "text/html", |args| {
                assert_eq!(args, &["-selection", "clipboard", "-t", "text/html", "-o"]);
                Ok("<p>LumaClip</p>".into())
            });
            assert_eq!(
                values,
                vec![ClipboardRepresentation::Html("<p>LumaClip</p>".into())]
            );
        }

        /// 表示集合中图片字节变化时应生成不同变化令牌
        #[test]
        fn representation_sequence_includes_binary_data() {
            let first = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("same".into()),
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![1, 2, 3],
                },
            ]);
            let second = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("same".into()),
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![1, 2, 4],
                },
            ]);
            assert_ne!(
                representation_sequence(&first),
                representation_sequence(&second)
            );
        }
    }

    /// 通过 `xdotool` 保存并恢复 X11 原前台窗口
    #[derive(Debug, Default)]
    pub struct X11CommandForeground {
        active_window: Option<String>,
    }

    impl ForegroundWindowPort for X11CommandForeground {
        fn remember_current(&mut self) -> Result<(), PortError> {
            let window = capture("xdotool", &["getactivewindow"])?;
            let window = window.trim().to_owned();
            if window.is_empty() {
                return Err(PortError::new(
                    "foreground_capture_failed",
                    "xdotool 未返回当前前台窗口",
                ));
            }
            self.active_window = Some(window);
            Ok(())
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            let window = self.active_window.as_deref().ok_or_else(|| {
                PortError::new("foreground_restore_failed", "没有可恢复的 X11 前台窗口")
            })?;
            run("xdotool", &["windowactivate", window])
                .map_err(|error| PortError::new("foreground_restore_failed", error.message))
        }
    }

    /// 通过 `xdotool` 向恢复的 X11 窗口发送 Ctrl+V
    #[derive(Clone, Copy, Debug, Default)]
    pub struct X11CommandAutoPaste;

    impl AutoPastePort for X11CommandAutoPaste {
        fn paste(&mut self) -> Result<(), PortError> {
            run("xdotool", &["key", "--clearmodifiers", "ctrl+v"])
                .map_err(|error| PortError::new("auto_paste_failed", error.message))
        }
    }

    /// 通过 X11 会话边界注册全局快捷键
    ///
    /// 当前宿主没有 X11 按键消息循环时明确报告不可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct X11CommandGlobalHotkey;

    impl GlobalHotkeyPort for X11CommandGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            if shortcut.trim().is_empty() {
                return Err(PortError::new("hotkey_invalid", "全局快捷键不能为空"));
            }
            let _ = shortcut;
            Err(PortError::new(
                "hotkey_unavailable",
                "X11 原生热键端口等待宿主消息循环接入",
            ))
        }
    }

    /// Linux X11 原生剪切板边界的兼容别名
    pub type X11NativeBoundary = X11CommandClipboard;
}

/// 非 Linux 构建的 X11 适配器边界
///
/// 本机测试使用 fake API，不链接任何 X11 平台库
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(not(target_os = "linux"))]
pub mod native {
    /// 非 Linux 平台 X11 边界标记
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct X11NativeBoundary;
}
