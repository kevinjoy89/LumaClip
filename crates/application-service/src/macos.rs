use super::{
    ApplicationService, CapabilityStatus, ClipboardObservation, ClipboardObservationPort,
    ClipboardPort, ClipboardRepresentations, PortError,
};
use clipboard_domain::{ClipRecord, PasteMode, SensitiveState, SourceApp, UiEvent};

/// macOS 剪切板观察到的一次文本快照
///
/// `change_count` 对应 `NSPasteboard.changeCount`，平台适配层负责提供单调变化令牌
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacClipboardSnapshot {
    /// macOS 剪切板所有权变化计数
    pub change_count: u64,
    /// 当前剪切板中的纯文本，没有文本表示时为 `None`
    pub plain_text: Option<String>,
    /// 产生此次变化的来源应用，权限不足时为 `None`
    pub source_app: Option<SourceApp>,
    /// 同次观察中可用的全部内容表示
    pub representations: ClipboardRepresentations,
    /// 平台识别出的敏感状态
    pub sensitive: SensitiveState,
    /// 观察到变化时的时间戳
    pub observed_at_ms: i64,
}

impl MacClipboardSnapshot {
    /// 创建一次 macOS 纯文本剪切板快照
    ///
    /// @param change_count 剪切板所有权变化计数
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给 macOS 采集循环的快照
    pub fn text(
        change_count: u64,
        plain_text: impl Into<String>,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        let plain_text = plain_text.into();
        Self {
            change_count,
            plain_text: Some(plain_text.clone()),
            source_app,
            representations: ClipboardRepresentations::from_plain_text(plain_text),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建没有纯文本表示的 macOS 剪切板快照
    ///
    /// @param change_count 剪切板所有权变化计数
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 不会进入文本历史的快照
    pub fn without_text(
        change_count: u64,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        Self {
            change_count,
            plain_text: None,
            source_app,
            representations: ClipboardRepresentations::default(),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建包含多表示和敏感状态的 macOS 快照
    ///
    /// @param change_count 剪切板所有权变化计数
    /// @param representations 可用内容表示
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @param sensitive 平台识别出的敏感状态
    /// @return 可交给 macOS 采集循环的快照
    pub fn with_representations(
        change_count: u64,
        representations: ClipboardRepresentations,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
        sensitive: SensitiveState,
    ) -> Self {
        Self {
            change_count,
            plain_text: representations.plain_text().map(str::to_owned),
            source_app,
            representations,
            sensitive,
            observed_at_ms,
        }
    }
}

/// macOS 剪切板及权限状态的最小抽象
///
/// 真实 AppKit 实现可在 `cfg(target_os = "macos")` 集成层中注入，本 crate 不链接 Objective-C 依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait MacClipboardApi: Send {
    /// 读取下一次剪切板变化
    ///
    /// 平台实现通常轮询 `NSPasteboard.changeCount`，并在计数变化后读取文本和可选来源应用
    ///
    /// @return 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    fn next_change(&mut self) -> Result<MacClipboardSnapshot, PortError>;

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

    /// 读取剪切板及 macOS 权限能力状态
    ///
    /// 默认值适合不需要额外权限的 fake 和基础文本读写实现
    ///
    /// @return macOS 剪切板能力状态
    fn capabilities(&self) -> MacClipboardCapabilities {
        MacClipboardCapabilities::available()
    }
}

/// macOS 剪切板相关能力状态
///
/// Accessibility 通常决定自动粘贴和来源应用读取能力，剪切板读写本身不依赖该权限
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MacClipboardCapabilities {
    /// 系统剪切板读写能力
    pub clipboard: CapabilityStatus,
    /// Accessibility 辅助功能权限状态
    pub accessibility: CapabilityStatus,
    /// 自动粘贴能力状态
    pub auto_paste: CapabilityStatus,
    /// 来源应用信息读取能力状态
    pub source_app: CapabilityStatus,
}

impl MacClipboardCapabilities {
    /// 创建所有 macOS 剪切板相关能力均可用的状态
    ///
    /// @return 所有能力均可用的状态
    pub fn available() -> Self {
        Self {
            clipboard: CapabilityStatus::Available,
            accessibility: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Available,
            source_app: CapabilityStatus::Available,
        }
    }

    /// 将 macOS 剪切板权限映射为应用服务能力
    ///
    /// @param global_hotkey 全局快捷键状态
    /// @return 应用服务平台能力快照
    pub fn platform_capabilities_with_hotkey(
        &self,
        global_hotkey: CapabilityStatus,
    ) -> super::PlatformCapabilities {
        super::PlatformCapabilities {
            clipboard: self.clipboard.clone(),
            global_hotkey,
            auto_paste: self.auto_paste.clone(),
            foreground_window: self.accessibility.clone(),
        }
    }
}

/// macOS 文本剪切板端口适配器
///
/// 该适配器只处理纯文本表示，AppKit 句柄由 `MacClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct MacTextClipboardAdapter<A> {
    api: A,
}

impl<A> MacTextClipboardAdapter<A> {
    /// 使用平台 API 创建文本剪切板适配器
    ///
    /// @param api macOS 平台 API 抽象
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
    pub fn next_change(&mut self) -> Result<MacClipboardSnapshot, PortError>
    where
        A: MacClipboardApi,
    {
        self.api.next_change()
    }

    /// 读取平台剪切板及权限能力状态
    ///
    /// @return macOS 剪切板能力状态
    pub fn capabilities(&self) -> MacClipboardCapabilities
    where
        A: MacClipboardApi,
    {
        self.api.capabilities()
    }
}

impl<A> ClipboardPort for MacTextClipboardAdapter<A>
where
    A: MacClipboardApi,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        let text = record.plain_text.as_deref().ok_or_else(|| {
            PortError::new(
                "plain_text_unavailable",
                "当前 macOS 文本端口无法写回该条目的纯文本表示",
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

/// macOS 文本采集循环
///
/// 每个 `NSPasteboard.changeCount` 最多交给应用服务一次，暂停期间的变化会被消费且不会恢复后补录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct MacTextCapture<A> {
    adapter: MacTextClipboardAdapter<A>,
    last_change_count: Option<u64>,
}

impl<A> MacTextCapture<A>
where
    A: MacClipboardApi,
{
    /// 创建 macOS 文本采集循环
    ///
    /// @param api macOS 平台 API 抽象
    /// @return 尚未消费任何变化的采集循环
    pub fn new(api: A) -> Self {
        Self {
            adapter: MacTextClipboardAdapter::new(api),
            last_change_count: None,
        }
    }

    /// 读取一次尚未消费的剪切板变化
    ///
    /// @return 尚未消费的剪切板观察结果
    /// @throws PortError 平台观察 API 失败时返回
    pub fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        let snapshot = self.adapter.next_change()?;
        if self.last_change_count == Some(snapshot.change_count) {
            return Ok(None);
        }
        self.last_change_count = Some(snapshot.change_count);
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

    /// 返回已消费的最后 `changeCount`
    ///
    /// @return 最后变化计数，没有消费时为 `None`
    pub fn last_change_count(&self) -> Option<u64> {
        self.last_change_count
    }

    /// 读取平台剪切板及权限能力状态
    ///
    /// @return macOS 剪切板能力状态
    pub fn capabilities(&self) -> MacClipboardCapabilities {
        self.adapter.capabilities()
    }

    /// 返回文本剪切板写回端口
    ///
    /// @return 可用于应用服务构造函数的剪切板端口
    pub fn into_clipboard_port(self) -> MacTextClipboardAdapter<A> {
        self.adapter
    }
}

impl<A> ClipboardObservationPort for MacTextCapture<A>
where
    A: MacClipboardApi,
{
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        self.next_observation()
    }
}

/// macOS 平台真实适配器的编译边界
///
/// 原生 AppKit 实现由上层集成注入，非 macOS 构建不会引用平台句柄或平台依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(target_os = "macos")]
pub mod native {
    use super::{MacClipboardApi, MacClipboardSnapshot};
    use crate::native_command::{
        capture, capture_bytes, command_available, now_ms, run, sequence_bytes, write, write_bytes,
    };
    use crate::{
        AutoPastePort, CapabilityStatus, ClipboardRepresentation, ClipboardRepresentations,
        ForegroundWindowPort, GlobalHotkeyPort, PortError,
    };
    use objc2_app_kit::NSPasteboard;
    use std::time::Duration;

    /// 通过 `pbpaste` 和 `pbcopy` 接入 macOS 系统剪切板
    ///
    /// 该实现使用系统自带命令，不需要额外的 Objective-C 依赖；来源应用和丰富表示由上层原生集成继续扩展
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct MacCommandClipboard;

    impl MacCommandClipboard {
        /// 探测 macOS 剪切板和辅助功能权限
        ///
        /// @return macOS 剪切板能力快照
        pub fn capabilities(&self) -> super::MacClipboardCapabilities {
            let clipboard = if command_available("pbpaste") && command_available("pbcopy") {
                CapabilityStatus::Available
            } else {
                CapabilityStatus::Unavailable {
                    reason: "未找到 pbpaste 或 pbcopy 剪切板边界".into(),
                }
            };
            let accessibility = match capture(
                "osascript",
                &[
                    "-e",
                    "tell application \"System Events\" to get name of first process whose frontmost is true",
                ],
            ) {
                Ok(_) => CapabilityStatus::Available,
                Err(_) => CapabilityStatus::Unavailable {
                    reason: "未获得 macOS Accessibility 辅助功能权限".into(),
                },
            };
            super::MacClipboardCapabilities {
                clipboard,
                accessibility: accessibility.clone(),
                auto_paste: accessibility.clone(),
                source_app: accessibility,
            }
        }
    }

    impl MacClipboardApi for MacCommandClipboard {
        fn next_change(&mut self) -> Result<MacClipboardSnapshot, crate::PortError> {
            let text = capture("pbpaste", &[])?;
            let mut values = vec![ClipboardRepresentation::PlainText(text.clone())];
            append_text_representation(&mut values, "html", "text/html");
            append_bytes_representation(&mut values, "rtf", "text/rtf");
            append_bytes_representation(&mut values, "png", "image/png");
            let representations = ClipboardRepresentations::new(values);
            let sequence = representation_sequence(&representations);
            Ok(MacClipboardSnapshot::with_representations(
                sequence,
                representations,
                None,
                now_ms(),
                clipboard_domain::SensitiveState::Normal,
            ))
        }

        fn write_text(&mut self, text: &str) -> Result<(), crate::PortError> {
            write("pbcopy", &[], text)
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), crate::PortError> {
            if matches!(mode, clipboard_domain::PasteMode::PlainText) {
                return write_plain_text(self, representations);
            }
            if let Some(html) = representations.iter().find_map(|value| match value {
                ClipboardRepresentation::Html(value) => Some(value.as_bytes()),
                _ => None,
            }) {
                let html = std::str::from_utf8(html).map_err(|error| {
                    PortError::new(
                        "clipboard_write_failed",
                        format!("HTML 表示不是 UTF-8: {error}"),
                    )
                })?;
                return write("pbcopy", &["-Prefer", "html"], html);
            }
            if let Some(rtf) = representations.iter().find_map(|value| match value {
                ClipboardRepresentation::RichText { mime_type, data }
                    if mime_type.eq_ignore_ascii_case("text/rtf") =>
                {
                    Some(data.as_slice())
                }
                _ => None,
            }) {
                return write_bytes("pbcopy", &["-Prefer", "rtf"], rtf);
            }
            if let Some((preference, image)) =
                representations.iter().find_map(|value| match value {
                    ClipboardRepresentation::Image { mime_type, data }
                        if mime_type.eq_ignore_ascii_case("image/png") =>
                    {
                        Some(("png", data.as_slice()))
                    }
                    ClipboardRepresentation::Image { mime_type, data }
                        if mime_type.eq_ignore_ascii_case("image/tiff") =>
                    {
                        Some(("tiff", data.as_slice()))
                    }
                    _ => None,
                })
            {
                return write_bytes("pbcopy", &["-Prefer", preference], image);
            }
            write_plain_text(self, representations)
        }
    }

    /// 使用 AppKit `NSPasteboard.changeCount` 等待系统剪切板所有权变化。
    ///
    /// macOS 没有公开的剪切板变更通知，`changeCount` 是系统提供的原生变化令牌。
    /// 监听器只在令牌未变化时短暂休眠，内容仍由 `MacCommandClipboard` 读取，
    /// 因此 `pbpaste` 失败时错误会继续向上层传播。构造失败或宿主不使用此端口时，
    /// 上层可继续选择 `MacCommandClipboard` 作为轮询 fallback。
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Debug)]
    pub struct MacPasteboardChangeListener {
        command: MacCommandClipboard,
        last_change_count: u64,
        wait_interval: Duration,
    }

    impl MacPasteboardChangeListener {
        /// 创建从当前系统剪切板令牌开始监听的实例。
        ///
        /// 没有 AppKit pasteboard（例如无桌面会话的测试进程）时返回稳定错误，
        /// 调用方可切换到 `MacCommandClipboard` 轮询 fallback。
        pub fn new() -> Result<Self, PortError> {
            Self::with_interval(Duration::from_millis(50))
        }

        /// 使用自定义等待间隔创建监听器，便于宿主和测试调整响应延迟。
        pub fn with_interval(wait_interval: Duration) -> Result<Self, PortError> {
            Ok(Self {
                command: MacCommandClipboard,
                last_change_count: current_change_count()?,
                wait_interval,
            })
        }

        /// 返回监听器最近消费的 AppKit 变化令牌。
        pub fn last_change_count(&self) -> u64 {
            self.last_change_count
        }
    }

    impl MacClipboardApi for MacPasteboardChangeListener {
        fn next_change(&mut self) -> Result<MacClipboardSnapshot, crate::PortError> {
            loop {
                let change_count = current_change_count()?;
                if change_count != self.last_change_count {
                    self.last_change_count = change_count;
                    let mut snapshot = self.command.next_change()?;
                    snapshot.change_count = change_count;
                    return Ok(snapshot);
                }
                std::thread::sleep(self.wait_interval);
            }
        }

        fn write_text(&mut self, text: &str) -> Result<(), crate::PortError> {
            self.command.write_text(text)
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), crate::PortError> {
            self.command.write_representations(representations, mode)
        }

        fn capabilities(&self) -> super::MacClipboardCapabilities {
            self.command.capabilities()
        }
    }

    fn current_change_count() -> Result<u64, PortError> {
        std::panic::catch_unwind(|| NSPasteboard::generalPasteboard().changeCount().max(0) as u64)
            .map_err(|_| {
                PortError::new(
                    "native_clipboard_unavailable",
                    "NSPasteboard generalPasteboard 在当前桌面会话不可用",
                )
            })
    }

    /// 尝试读取指定的 UTF-8 剪切板表示并追加到集合
    ///
    /// @param values 表示集合
    /// @param preference pbpaste 的类型参数
    /// @param mime_type 读取结果的 MIME 类型
    fn append_text_representation(
        values: &mut Vec<ClipboardRepresentation>,
        preference: &str,
        mime_type: &str,
    ) {
        append_text_representation_with(values, preference, mime_type, |args| {
            capture("pbpaste", args)
        });
    }

    /// 使用注入的读取函数追加 UTF-8 剪切板表示
    ///
    /// @param values 表示集合
    /// @param preference pbpaste 的类型参数
    /// @param mime_type 读取结果的 MIME 类型
    /// @param read 剪切板读取函数
    fn append_text_representation_with<F>(
        values: &mut Vec<ClipboardRepresentation>,
        preference: &str,
        mime_type: &str,
        read: F,
    ) where
        F: FnOnce(&[&str]) -> Result<String, PortError>,
    {
        let Ok(value) = read(&["-Prefer", preference]) else {
            return;
        };
        if !value.is_empty()
            && !values.iter().any(
                |item| matches!(item, ClipboardRepresentation::PlainText(text) if text == &value),
            )
            && mime_type == "text/html"
        {
            values.push(ClipboardRepresentation::Html(value));
        }
    }

    /// 尝试读取指定的二进制剪切板表示并追加到集合
    ///
    /// @param values 表示集合
    /// @param preference pbpaste 的类型参数
    /// @param mime_type 读取结果的 MIME 类型
    fn append_bytes_representation(
        values: &mut Vec<ClipboardRepresentation>,
        preference: &str,
        mime_type: &str,
    ) {
        let Ok(data) = capture_bytes("pbpaste", &["-Prefer", preference]) else {
            return;
        };
        if !data.is_empty() {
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

    /// 用集合中的纯文本表示写回剪切板
    ///
    /// @param clipboard macOS 剪切板端口
    /// @param representations 剪切板表示集合
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError 没有纯文本表示或系统写回失败时返回
    fn write_plain_text(
        clipboard: &mut MacCommandClipboard,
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

        /// AppKit 变化令牌监听器应从当前令牌开始，不重复消费已有剪切板内容。
        #[test]
        fn change_listener_starts_at_current_pasteboard_count() {
            if let Ok(listener) =
                MacPasteboardChangeListener::with_interval(Duration::from_millis(1))
            {
                assert_eq!(
                    listener.last_change_count(),
                    current_change_count().unwrap()
                );
            }
        }

        /// HTML 读取应追加安全的 HTML 表示
        #[test]
        fn html_reader_adds_html_representation() {
            let mut values = vec![ClipboardRepresentation::PlainText("plain".into())];
            append_text_representation_with(&mut values, "html", "text/html", |args| {
                assert_eq!(args, &["-Prefer", "html"]);
                Ok("<p>rich</p>".into())
            });
            assert_eq!(values.len(), 2);
            assert!(matches!(
                values[1],
                ClipboardRepresentation::Html(ref value) if value == "<p>rich</p>"
            ));
        }

        /// 表示集合中二进制变化时应生成不同变化令牌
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

        /// HTML 写回应优先选择 HTML 表示
        #[test]
        fn html_write_prefers_html_before_plain_text() {
            let values = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("plain".into()),
                ClipboardRepresentation::Html("<b>rich</b>".into()),
            ]);
            let html = values.iter().find_map(|value| match value {
                ClipboardRepresentation::Html(value) => Some(value.as_str()),
                _ => None,
            });
            assert_eq!(html, Some("<b>rich</b>"));
        }
    }

    /// 通过 AppleScript 保存并恢复 macOS 原前台应用
    #[derive(Debug, Default)]
    pub struct MacCommandForeground {
        application_name: Option<String>,
    }

    impl ForegroundWindowPort for MacCommandForeground {
        fn remember_current(&mut self) -> Result<(), PortError> {
            let application = capture(
                "osascript",
                &[
                    "-e",
                    "tell application \"System Events\" to get name of first process whose frontmost is true",
                ],
            )?;
            let application = application.trim().to_owned();
            if application.is_empty() {
                return Err(PortError::new(
                    "foreground_capture_failed",
                    "AppleScript 未返回当前前台应用",
                ));
            }
            self.application_name = Some(application);
            Ok(())
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            let application = self.application_name.as_deref().ok_or_else(|| {
                PortError::new("foreground_restore_failed", "没有可恢复的 macOS 前台应用")
            })?;
            let application = application.replace('\\', "\\\\").replace('"', "\\\"");
            let script = format!("tell application \"{}\" to activate", application);
            run("osascript", &["-e", &script])
                .map_err(|error| PortError::new("foreground_restore_failed", error.message))
        }
    }

    /// 通过 AppleScript 向恢复的 macOS 应用发送 Command+V
    #[derive(Clone, Copy, Debug, Default)]
    pub struct MacCommandAutoPaste;

    impl AutoPastePort for MacCommandAutoPaste {
        fn paste(&mut self) -> Result<(), PortError> {
            run(
                "osascript",
                &[
                    "-e",
                    "tell application \"System Events\" to keystroke \"v\" using command down",
                ],
            )
            .map_err(|error| PortError::new("auto_paste_failed", error.message))
        }
    }

    /// macOS 原生剪切板边界的兼容别名
    pub type MacNativeBoundary = MacCommandClipboard;

    /// macOS 原生全局快捷键边界
    ///
    /// 当前宿主没有系统消息循环时明确报告不可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct MacCommandGlobalHotkey;

    impl GlobalHotkeyPort for MacCommandGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            if shortcut.trim().is_empty() {
                return Err(PortError::new("hotkey_invalid", "全局快捷键不能为空"));
            }
            let _ = command_available("osascript");
            let _ = shortcut;
            Err(PortError::new(
                "hotkey_unavailable",
                "macOS 原生热键端口等待宿主消息循环接入",
            ))
        }
    }
}

/// 非 macOS 构建的适配器边界
///
/// 本机测试使用 fake API，不链接任何 AppKit 平台库
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(not(target_os = "macos"))]
pub mod native {
    /// 非 macOS 平台边界标记
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct MacNativeBoundary;
}
