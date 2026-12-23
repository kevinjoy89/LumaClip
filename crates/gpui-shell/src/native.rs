use crate::{
    ColorScheme, FocusTarget, GpuiResidentShell, Locale, ResidentEvent, ResidentRuntime,
    ResidentRuntimeReport, ShellInput, ShellView, StringKey, ThemeMode, TrayCommand, VisualTokens,
};
use clipboard_domain::{ClipKind, ClipRecord};
use gpui::{
    div, prelude::*, px, rgb, size, AnyElement, App, Context, FocusHandle, KeyDownEvent,
    MouseButton, Render, Role, Window, WindowAppearance,
};
use gpui_platform::application;
use lumaclip_application::{CapabilityStatus, PlatformCapabilities};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::time::Duration;

#[cfg(feature = "native-tray")]
use crate::NativeTray;

/// 将视觉令牌中的十六进制颜色转换为 GPUI 颜色值
///
/// @param value 形如 `#RRGGBB` 的颜色文本
/// @return GPUI 使用的 24 位 RGB 数值
fn color_value(value: &str) -> u32 {
    value
        .strip_prefix('#')
        .and_then(|value| u32::from_str_radix(value, 16).ok())
        .unwrap_or(0)
}

/// 为历史条目生成包含类型、摘要和来源的屏幕阅读器名称
///
/// @param item 历史条目
/// @param locale 当前界面语言
/// @return 可供屏幕阅读器读取的条目名称
fn record_accessibility_label(item: &ClipRecord, locale: Locale) -> String {
    let localizer = crate::Localizer::new(locale);
    let kind = match item.kind {
        ClipKind::Text => StringKey::TextItem,
        ClipKind::Html => StringKey::HtmlItem,
        ClipKind::Image => StringKey::ImageItem,
        ClipKind::FileUri => StringKey::FileItem,
    };
    let source = item
        .source_app
        .as_ref()
        .and_then(|value| value.display_name.as_deref())
        .or_else(|| {
            item.source_app
                .as_ref()
                .map(|value| value.process_name.as_str())
        })
        .unwrap_or_else(|| localizer.text(StringKey::UnknownSource));
    let mut preview = item.preview.chars();
    let summary: String = preview.by_ref().take(120).collect();
    let summary = if preview.next().is_some() {
        format!("{summary}…")
    } else {
        summary
    };
    format!(
        "{}: {}; {}: {}",
        localizer.text(kind),
        summary,
        localizer.text(StringKey::Source),
        source
    )
}

/// 将平台能力快照转换为本地化的可见状态摘要
///
/// @param capabilities 平台能力快照
/// @param locale 当前界面语言
/// @return 面向用户的能力状态摘要
fn capability_summary(capabilities: &PlatformCapabilities, locale: Locale) -> String {
    let enabled = match locale {
        Locale::ZhCn => "可用",
        Locale::EnUs => "available",
    };
    let labels = match locale {
        Locale::ZhCn => ["剪切板", "全局快捷键", "自动粘贴", "前台窗口恢复"],
        Locale::EnUs => [
            "Clipboard",
            "Global hotkey",
            "Automatic paste",
            "Foreground restore",
        ],
    };
    let statuses = [
        &capabilities.clipboard,
        &capabilities.global_hotkey,
        &capabilities.auto_paste,
        &capabilities.foreground_window,
    ];
    labels
        .into_iter()
        .zip(statuses)
        .map(|(label, status)| match status {
            CapabilityStatus::Available => format!("{label}: {enabled}"),
            CapabilityStatus::Unavailable { reason } => format!("{label}: {reason}"),
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// 当前原生窗口呈现的页面。
///
/// 页面路由只依赖常驻壳的状态快照，避免 GPUI 视图直接访问应用服务端口。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiSurface {
    /// 快速选择器
    QuickPicker,
    /// 完整历史库
    Library,
    /// 设置页面
    Settings,
}

impl UiSurface {
    /// 根据常驻壳状态选择当前页面。
    ///
    /// @param shell 常驻壳状态
    /// @return 应显示的页面
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        let view = shell.view();
        if view.library_visible {
            Self::Library
        } else if view.settings_visible {
            Self::Settings
        } else {
            Self::QuickPicker
        }
    }
}

/// GPUI 快速选择器窗口的根视图
///
/// 该根视图只保存窗口绘制所需的稳定状态，显示和隐藏通过公开方法形成宿主 seam
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickPickerRoot {
    visible: bool,
    empty: bool,
    search_text: String,
    results: Vec<ClipRecord>,
    result_count: usize,
    focused: FocusTarget,
    locale: Locale,
    theme: ThemeMode,
    tokens: VisualTokens,
    capabilities: PlatformCapabilities,
    status_message: Option<String>,
}

impl QuickPickerRoot {
    /// 根据常驻壳状态创建快速选择器根视图
    ///
    /// @param shell 常驻壳状态
    /// @return 可交给 GPUI 窗口的根视图
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        Self {
            visible: shell.view().quick_picker_visible,
            empty: shell.view().quick_picker_empty,
            search_text: shell.view().ui.picker.search_text.clone(),
            results: shell.view().ui.picker.results.clone(),
            result_count: shell.view().ui.picker.results.len(),
            focused: shell.view().ui.focus(),
            locale: shell.view().ui.locale,
            theme: shell.view().ui.theme_mode,
            tokens: shell.view().ui.tokens,
            capabilities: shell.view().capabilities.clone(),
            status_message: shell.view().ui.status_message.clone(),
        }
    }

    /// 创建指定初始状态的快速选择器根视图
    ///
    /// @param visible 是否显示快速选择器内容
    /// @param empty 是否显示空状态
    /// @return 快速选择器根视图
    pub fn new(visible: bool, empty: bool) -> Self {
        Self {
            visible,
            empty,
            search_text: String::new(),
            results: Vec::new(),
            result_count: 0,
            focused: FocusTarget::Search,
            locale: Locale::ZhCn,
            theme: ThemeMode::System,
            tokens: VisualTokens::for_theme(ThemeMode::System),
            capabilities: PlatformCapabilities::available(),
            status_message: None,
        }
    }

    /// 返回快速选择器是否显示
    ///
    /// @return 显示时返回 `true`
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// 设置快速选择器显示状态
    ///
    /// @param visible 是否显示快速选择器内容
    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    /// 显示快速选择器内容
    pub fn show(&mut self) {
        self.set_visible(true);
    }

    /// 隐藏快速选择器内容
    pub fn hide(&mut self) {
        self.set_visible(false);
    }

    /// 返回当前是否为空状态
    ///
    /// @return 没有历史条目时返回 `true`
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// 更新空状态
    ///
    /// @param empty 没有历史条目时传入 `true`
    pub fn set_empty(&mut self, empty: bool) {
        self.empty = empty;
    }

    /// 返回搜索框文本。
    pub fn search_text(&self) -> &str {
        &self.search_text
    }

    /// 返回当前结果数量。
    pub fn result_count(&self) -> usize {
        self.result_count
    }

    /// 返回当前焦点目标。
    pub fn focused(&self) -> FocusTarget {
        self.focused
    }

    /// 返回当前快速选择器使用的视觉令牌
    ///
    /// @return 快速选择器的主题、颜色和圆角令牌
    pub fn visual_tokens(&self) -> VisualTokens {
        self.tokens
    }
}

impl Render for QuickPickerRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.element()
    }
}

impl QuickPickerRoot {
    fn element(&self) -> AnyElement {
        let localizer = crate::Localizer::new(self.locale);
        let search_value = if self.search_text.is_empty() {
            localizer.text(StringKey::SearchPlaceholder).to_owned()
        } else {
            self.search_text.clone()
        };
        let count_label = match self.locale {
            Locale::ZhCn => format!("{} 条结果", self.result_count),
            Locale::EnUs => format!("{} results", self.result_count),
        };
        let focus_label = match self.focused {
            FocusTarget::Search => localizer.text(StringKey::SearchFocused),
            FocusTarget::Result(_) => localizer.text(StringKey::ResultListFocused),
            FocusTarget::Preview => localizer.text(StringKey::PreviewFocused),
        };
        let tokens = self.tokens;
        let mut search = div()
            .id("quick-picker-search-seam")
            .role(Role::TextInput)
            .tab_index(0)
            .aria_label(localizer.text(StringKey::SearchPlaceholder))
            .aria_value(search_value.clone())
            .p_2()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(search_value);
        if matches!(self.focused, FocusTarget::Search) {
            search = search
                .border_1()
                .border_color(rgb(color_value(tokens.focus_ring)));
        }
        div()
            .size_full()
            .when(self.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::QuickPicker))
                    .child(search)
                    .child(count_label)
                    .child(focus_label)
                    .child(
                        div()
                            .id("quick-picker-history-list-seam")
                            .role(Role::List)
                            .aria_label(localizer.text(StringKey::HistoryList))
                            .child(localizer.text(StringKey::HistoryList)),
                    )
            })
            .into_any_element()
    }
}

/// Library 页面根视图状态。
///
/// 该类型只承载可渲染状态，列表数据由 `GpuiResidentShell::view` 快照注入。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryRoot {
    visible: bool,
    search_text: String,
    results: Vec<ClipRecord>,
    result_count: usize,
    selected_ids: Vec<i64>,
    clear_all_confirmation_pending: bool,
    focused: FocusTarget,
    locale: Locale,
    theme: ThemeMode,
    tokens: VisualTokens,
    capabilities: PlatformCapabilities,
    status_message: Option<String>,
}

impl LibraryRoot {
    /// 从常驻壳状态创建 Library 根视图。
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        let view = shell.view();
        Self {
            visible: view.library_visible,
            search_text: view.library.search_text.clone(),
            results: view.library.results.clone(),
            result_count: view.library.results.len(),
            selected_ids: view.library.selected_ids.clone(),
            clear_all_confirmation_pending: view.library.clear_all_confirmation_pending,
            focused: view.ui.focus(),
            locale: view.ui.locale,
            theme: view.ui.theme_mode,
            tokens: view.ui.tokens,
            capabilities: view.capabilities.clone(),
            status_message: view.ui.status_message.clone(),
        }
    }

    /// 返回 Library 是否可见。
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// 返回 Library 的结果数。
    pub fn result_count(&self) -> usize {
        self.result_count
    }

    /// 返回当前 Library 使用的视觉令牌
    ///
    /// @return Library 的主题、颜色和圆角令牌
    pub fn visual_tokens(&self) -> VisualTokens {
        self.tokens
    }
}

impl Render for LibraryRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.element()
    }
}

impl LibraryRoot {
    fn element(&self) -> AnyElement {
        let localizer = crate::Localizer::new(self.locale);
        let search_value = if self.search_text.is_empty() {
            localizer.text(StringKey::SearchPlaceholder).to_owned()
        } else {
            self.search_text.clone()
        };
        let count_label = match self.locale {
            Locale::ZhCn => format!("{} 条历史", self.result_count),
            Locale::EnUs => format!("{} history items", self.result_count),
        };
        let tokens = self.tokens;
        let search = div()
            .id("library-search-seam")
            .role(Role::TextInput)
            .tab_index(0)
            .aria_label(localizer.text(StringKey::SearchPlaceholder))
            .aria_value(search_value.clone())
            .p_2()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(search_value);
        div()
            .size_full()
            .when(self.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::HistoryList))
                    .child(search)
                    .child(count_label)
                    .child(if self.clear_all_confirmation_pending {
                        localizer.text(StringKey::ClearAllConfirmation)
                    } else {
                        ""
                    })
            })
            .into_any_element()
    }
}

/// Settings 页面根视图状态。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsRoot {
    visible: bool,
    auto_paste_enabled: bool,
    capture_paused: bool,
    locale: Locale,
    theme: ThemeMode,
    reduced_motion: bool,
    tokens: VisualTokens,
    capabilities: PlatformCapabilities,
    status_message: Option<String>,
}

impl SettingsRoot {
    /// 从常驻壳状态创建设置根视图。
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        let view = shell.view();
        Self {
            visible: view.settings_visible,
            auto_paste_enabled: view.auto_paste_enabled,
            capture_paused: view.capture_paused,
            locale: view.ui.locale,
            theme: view.ui.theme_mode,
            reduced_motion: view.ui.motion.reduced,
            tokens: view.ui.tokens,
            capabilities: view.capabilities.clone(),
            status_message: view.ui.status_message.clone(),
        }
    }

    /// 返回设置页面是否可见。
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// 返回当前设置页面使用的视觉令牌
    ///
    /// @return 设置页面的主题、颜色和圆角令牌
    pub fn visual_tokens(&self) -> VisualTokens {
        self.tokens
    }
}

impl Render for SettingsRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.element()
    }
}

impl SettingsRoot {
    fn element(&self) -> AnyElement {
        let localizer = crate::Localizer::new(self.locale);
        let language = match self.locale {
            Locale::ZhCn => localizer.text(StringKey::SimplifiedChinese),
            Locale::EnUs => localizer.text(StringKey::English),
        };
        let theme = match self.theme {
            ThemeMode::System => localizer.text(StringKey::SystemTheme),
            ThemeMode::Light => localizer.text(StringKey::LightTheme),
            ThemeMode::Dark => localizer.text(StringKey::DarkTheme),
        };
        let auto_paste = if self.auto_paste_enabled {
            localizer.text(StringKey::Enabled)
        } else {
            localizer.text(StringKey::Disabled)
        };
        let capture = if self.capture_paused {
            localizer.text(StringKey::Paused)
        } else {
            localizer.text(StringKey::Running)
        };
        let reduced_motion = if self.reduced_motion {
            localizer.text(StringKey::Enabled)
        } else {
            localizer.text(StringKey::Disabled)
        };
        let status = format!(
            "{}: {}; {}: {}; {}: {}; {}: {}; {}: {}",
            localizer.text(StringKey::AutoPaste),
            auto_paste,
            localizer.text(StringKey::Capture),
            capture,
            localizer.text(StringKey::ReducedMotion),
            reduced_motion,
            localizer.text(StringKey::Language),
            language,
            localizer.text(StringKey::Theme),
            theme,
        );
        let tokens = self.tokens;
        div()
            .size_full()
            .when(self.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::Settings))
                    .child(status)
            })
            .into_any_element()
    }
}

/// 三个页面共用的 GPUI 根视图。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResidentRoot {
    /// 当前路由页面
    pub surface: UiSurface,
    /// 快速选择器页面
    pub quick_picker: QuickPickerRoot,
    /// Library 页面
    pub library: LibraryRoot,
    /// Settings 页面
    pub settings: SettingsRoot,
}

impl ResidentRoot {
    /// 从常驻壳状态创建页面根视图。
    pub fn from_shell(shell: &GpuiResidentShell) -> Self {
        Self::from_view(shell.view())
    }

    /// 从常驻壳的只读快照创建页面根视图。
    pub fn from_view(view: &ShellView) -> Self {
        Self {
            surface: if view.library_visible {
                UiSurface::Library
            } else if view.settings_visible {
                UiSurface::Settings
            } else {
                UiSurface::QuickPicker
            },
            quick_picker: QuickPickerRoot {
                visible: view.quick_picker_visible,
                empty: view.quick_picker_empty,
                search_text: view.ui.picker.search_text.clone(),
                results: view.ui.picker.results.clone(),
                result_count: view.ui.picker.results.len(),
                focused: view.ui.focus(),
                locale: view.ui.locale,
                theme: view.ui.theme_mode,
                tokens: view.ui.tokens,
                capabilities: view.capabilities.clone(),
                status_message: view.ui.status_message.clone(),
            },
            library: LibraryRoot {
                visible: view.library_visible,
                search_text: view.library.search_text.clone(),
                results: view.library.results.clone(),
                result_count: view.library.results.len(),
                selected_ids: view.library.selected_ids.clone(),
                clear_all_confirmation_pending: view.library.clear_all_confirmation_pending,
                focused: view.ui.focus(),
                locale: view.ui.locale,
                theme: view.ui.theme_mode,
                tokens: view.ui.tokens,
                capabilities: view.capabilities.clone(),
                status_message: view.ui.status_message.clone(),
            },
            settings: SettingsRoot {
                visible: view.settings_visible,
                auto_paste_enabled: view.auto_paste_enabled,
                capture_paused: view.capture_paused,
                locale: view.ui.locale,
                theme: view.ui.theme_mode,
                reduced_motion: view.ui.motion.reduced,
                tokens: view.ui.tokens,
                capabilities: view.capabilities.clone(),
                status_message: view.ui.status_message.clone(),
            },
        }
    }
}

impl Render for ResidentRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        match self.surface {
            UiSurface::QuickPicker => self.quick_picker.element(),
            UiSurface::Library => self.library.element(),
            UiSurface::Settings => self.settings.element(),
        }
    }
}

/// 负责把业务事件循环接到真实 GPUI 应用线程的根实体。
struct NativeResidentView {
    runtime: ResidentRuntime,
    root: ResidentRoot,
    focus_handle: FocusHandle,
    processed_events: usize,
    report_sender: Option<SyncSender<ResidentRuntimeReport>>,
    #[cfg(feature = "native-tray")]
    _tray: Option<NativeTray>,
}

impl NativeResidentView {
    fn new(
        runtime: ResidentRuntime,
        report_sender: SyncSender<ResidentRuntimeReport>,
        cx: &mut Context<Self>,
    ) -> Self {
        let root = ResidentRoot::from_view(runtime.view());
        #[cfg(feature = "native-tray")]
        let tray = match NativeTray::new() {
            Ok(tray) => Some(tray),
            Err(error) => {
                eprintln!("system tray unavailable: {}", error);
                None
            }
        };
        let mut view = Self {
            runtime,
            root,
            focus_handle: cx.focus_handle(),
            processed_events: 0,
            report_sender: Some(report_sender),
            #[cfg(feature = "native-tray")]
            _tray: tray,
        };
        view.start_event_pump(cx);
        view
    }

    /// 将 GPUI 键盘事件映射到常驻壳输入，并刷新窗口快照
    ///
    /// @param event GPUI 产生的键盘按下事件
    /// @param _window 当前 GPUI 窗口
    /// @param cx 当前视图上下文
    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.shell_input_for_key(event) else {
            return;
        };
        self.dispatch_input(input);
        cx.notify();
    }

    /// 将 GPUI 按键转换为应用层输入
    ///
    /// @param event GPUI 产生的键盘按下事件
    /// @return 可由常驻壳处理的输入，没有匹配时返回 `None`
    fn shell_input_for_key(&self, event: &KeyDownEvent) -> Option<ShellInput> {
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        let focused = self.runtime.view().ui.focus();
        let input = match key {
            "escape" => ShellInput::Escape,
            "arrowup" | "up" => ShellInput::Key(crate::KeyInput::ArrowUp),
            "arrowdown" | "down" => ShellInput::Key(crate::KeyInput::ArrowDown),
            "arrowleft" | "left" => ShellInput::Key(crate::KeyInput::ArrowLeft),
            "arrowright" | "right" => ShellInput::Key(crate::KeyInput::ArrowRight),
            "enter" | "return" => ShellInput::Key(if modifiers.shift {
                crate::KeyInput::ShiftEnter
            } else {
                crate::KeyInput::Enter
            }),
            "tab" => ShellInput::Key(if modifiers.shift {
                crate::KeyInput::ShiftTab
            } else {
                crate::KeyInput::Tab
            }),
            "delete" | "del" => ShellInput::Key(crate::KeyInput::Delete),
            "backspace" => {
                let mut text = self.current_search_text().to_owned();
                text.pop();
                ShellInput::TextInput(text)
            }
            "space" if !matches!(focused, FocusTarget::Search) => {
                ShellInput::Key(if modifiers.shift {
                    crate::KeyInput::ShiftSpace
                } else {
                    crate::KeyInput::Space
                })
            }
            "space" => ShellInput::TextInput(format!("{} ", self.current_search_text())),
            _ if !modifiers.control && !modifiers.alt && !modifiers.platform => {
                let character = event.keystroke.key_char.as_deref()?;
                ShellInput::TextInput(format!("{}{}", self.current_search_text(), character))
            }
            _ => return None,
        };
        Some(input)
    }

    /// 读取当前页面共用的搜索文本
    ///
    /// @return 快速选择器或 Library 当前搜索文本
    fn current_search_text(&self) -> &str {
        if self.runtime.view().library_visible {
            &self.runtime.view().library.search_text
        } else {
            &self.runtime.view().ui.picker.search_text
        }
    }

    /// 将输入事件投递到常驻事件循环并重建渲染快照
    ///
    /// @param input 待处理的壳输入
    fn dispatch_input(&mut self, input: ShellInput) {
        self.runtime.dispatch(ResidentEvent::Input(input));
        self.root = ResidentRoot::from_view(self.runtime.view());
        self.processed_events += 1;
    }

    /// 将点击结果投递到应用层
    ///
    /// @param index 被点击的历史条目索引
    /// @param cx 当前视图上下文
    fn select_result(&mut self, index: usize, cx: &mut Context<Self>) {
        self.dispatch_input(ShellInput::Pointer(crate::PointerInput::SelectResult {
            index,
        }));
        cx.notify();
    }

    /// 处理关闭按钮的点击
    ///
    /// @param cx 当前视图上下文
    fn close_picker(&mut self, cx: &mut Context<Self>) {
        self.dispatch_input(ShellInput::Pointer(crate::PointerInput::CloseClicked));
        cx.notify();
    }

    /// 将设置页的操作投递到常驻壳并刷新渲染快照
    ///
    /// @param command 设置页产生的托盘命令
    /// @param cx 当前视图上下文
    fn dispatch_tray(&mut self, command: TrayCommand, cx: &mut Context<Self>) {
        self.runtime.dispatch(ResidentEvent::Tray(command));
        self.root = ResidentRoot::from_view(self.runtime.view());
        self.processed_events += 1;
        cx.notify();
    }

    /// 构造设置页中的可访问按钮
    ///
    /// @param id GPUI 元素标识
    /// @param label 按钮可见文本
    /// @param command 点击后投递的托盘命令
    /// @param tokens 当前主题的视觉令牌
    /// @param cx 当前视图上下文
    /// @return 绑定了点击行为的设置按钮
    fn settings_button(
        &self,
        id: &'static str,
        label: String,
        command: TrayCommand,
        tokens: VisualTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut button = div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .aria_label(label.clone())
            .p_2()
            .cursor_pointer()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(label);
        button = button.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| this.dispatch_tray(command.clone(), cx)),
        );
        button
    }

    /// 构造设置页并绑定自动粘贴、暂停、主题、语言和动效控制
    ///
    /// @param cx 当前视图上下文
    /// @return 可呈现的设置页元素
    fn settings_element(&self, cx: &mut Context<Self>) -> AnyElement {
        let settings = &self.root.settings;
        let localizer = crate::Localizer::new(settings.locale);
        let language = match settings.locale {
            Locale::ZhCn => localizer.text(StringKey::SimplifiedChinese),
            Locale::EnUs => localizer.text(StringKey::English),
        };
        let theme = match settings.theme {
            ThemeMode::System => localizer.text(StringKey::SystemTheme),
            ThemeMode::Light => localizer.text(StringKey::LightTheme),
            ThemeMode::Dark => localizer.text(StringKey::DarkTheme),
        };
        let auto_paste_label = if settings.auto_paste_enabled {
            localizer.text(StringKey::DisableAutoPaste)
        } else {
            localizer.text(StringKey::EnableAutoPaste)
        };
        let pause_label = if settings.capture_paused {
            localizer.text(StringKey::ResumeCapture)
        } else {
            localizer.text(StringKey::PauseCapture)
        };
        let motion_label = if settings.reduced_motion {
            localizer.text(StringKey::DisableReducedMotion)
        } else {
            localizer.text(StringKey::EnableReducedMotion)
        };
        let tokens = settings.tokens;
        let capability_label = capability_summary(&settings.capabilities, settings.locale);
        let status_label = settings.status_message.clone().unwrap_or_default();
        div()
            .size_full()
            .when(settings.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::Settings))
                    .child(capability_label)
                    .child(status_label)
                    .child(format!(
                        "{}: {}; {}: {}",
                        localizer.text(StringKey::Language),
                        language,
                        localizer.text(StringKey::Theme),
                        theme
                    ))
                    .child(self.settings_button(
                        "settings-auto-paste",
                        auto_paste_label.into(),
                        TrayCommand::SetAutoPaste {
                            enabled: !settings.auto_paste_enabled,
                        },
                        tokens,
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-pause-capture",
                        pause_label.into(),
                        TrayCommand::PauseCapture,
                        tokens,
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-motion",
                        motion_label.into(),
                        TrayCommand::SetReducedMotion {
                            enabled: !settings.reduced_motion,
                        },
                        tokens,
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-theme-system",
                        localizer.text(StringKey::SystemTheme).into(),
                        TrayCommand::SetTheme(ThemeMode::System),
                        tokens,
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-theme-light",
                        localizer.text(StringKey::LightTheme).into(),
                        TrayCommand::SetTheme(ThemeMode::Light),
                        tokens,
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-theme-dark",
                        localizer.text(StringKey::DarkTheme).into(),
                        TrayCommand::SetTheme(ThemeMode::Dark),
                        tokens,
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-locale-zh",
                        localizer.text(StringKey::SimplifiedChinese).into(),
                        TrayCommand::SetLocale(Locale::ZhCn),
                        tokens,
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-locale-en",
                        localizer.text(StringKey::English).into(),
                        TrayCommand::SetLocale(Locale::EnUs),
                        tokens,
                        cx,
                    ))
            })
            .into_any_element()
    }

    /// 构造 Library 条目维护按钮
    ///
    /// @param id GPUI 元素标识
    /// @param label 按钮可见文本
    /// @param pointer 点击后投递的 Library 指针操作
    /// @param tokens 当前主题的视觉令牌
    /// @param cx 当前视图上下文
    /// @return 绑定了指针操作的维护按钮
    fn library_pointer_button(
        &self,
        id: String,
        label: String,
        pointer: crate::PointerInput,
        tokens: VisualTokens,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut button = div()
            .id(id)
            .role(Role::Button)
            .tab_index(0)
            .aria_label(label.clone())
            .p_1()
            .cursor_pointer()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(label);
        button = button.on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                this.dispatch_input(ShellInput::Pointer(pointer));
                cx.notify();
            }),
        );
        button
    }

    /// 构造快速选择器的 GPUI 元素，并为列表条目绑定点击行为
    ///
    /// @param cx 当前视图上下文
    /// @return 可呈现的快速选择器元素
    fn quick_picker_element(&self, cx: &mut Context<Self>) -> AnyElement {
        let picker = &self.root.quick_picker;
        let localizer = crate::Localizer::new(picker.locale);
        let search_value = if picker.search_text.is_empty() {
            localizer.text(StringKey::SearchPlaceholder).to_owned()
        } else {
            picker.search_text.clone()
        };
        let count_label = match picker.locale {
            Locale::ZhCn => format!("{} 条结果", picker.result_count),
            Locale::EnUs => format!("{} results", picker.result_count),
        };
        let capability_label = capability_summary(&picker.capabilities, picker.locale);
        let status_label = picker.status_message.clone().unwrap_or_default();
        let tokens = picker.tokens;
        let rows = picker
            .results
            .iter()
            .enumerate()
            .map(|(index, item)| {
                let mut row = div()
                    .id(format!("quick-picker-result-{index}"))
                    .role(Role::ListItem)
                    .tab_index(0)
                    .aria_label(record_accessibility_label(item, picker.locale))
                    .aria_position_in_set(index + 1)
                    .aria_size_of_set(picker.results.len())
                    .aria_selected(matches!(
                        picker.focused,
                        FocusTarget::Result(focused) if focused == index
                    ))
                    .w_full()
                    .p_2()
                    .cursor_pointer()
                    .when(
                        matches!(picker.focused, FocusTarget::Result(focused) if focused == index),
                        |row| {
                            row.border_1()
                                .border_color(rgb(color_value(tokens.focus_ring)))
                        },
                    )
                    .child(item.preview.clone());
                row = row.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, _, cx| this.select_result(index, cx)),
                );
                row
            })
            .collect::<Vec<_>>();
        let mut close = div()
            .id("quick-picker-close")
            .role(Role::Button)
            .tab_index(0)
            .aria_label(localizer.text(StringKey::ClosePicker))
            .p_2()
            .cursor_pointer()
            .child(localizer.text(StringKey::ClosePicker));
        close = close.on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_picker(cx)),
        );
        let mut search = div()
            .id("quick-picker-search")
            .role(Role::TextInput)
            .tab_index(0)
            .aria_label(localizer.text(StringKey::SearchPlaceholder))
            .aria_value(search_value.clone())
            .p_2()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(search_value);
        search = search.on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dispatch_input(ShellInput::Pointer(crate::PointerInput::SearchClicked));
                cx.notify();
            }),
        );
        if matches!(picker.focused, FocusTarget::Search) {
            search = search
                .border_1()
                .border_color(rgb(color_value(tokens.focus_ring)));
        }
        div()
            .size_full()
            .when(picker.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::QuickPicker))
                    .child(search)
                    .child(count_label)
                    .child(capability_label)
                    .child(status_label)
                    .child(if picker.empty {
                        localizer.text(StringKey::HistoryList)
                    } else {
                        ""
                    })
                    .child(
                        div()
                            .id("quick-picker-history-list")
                            .role(Role::List)
                            .aria_label(localizer.text(StringKey::HistoryList))
                            .flex_1()
                            .overflow_y_scroll()
                            .children(rows),
                    )
                    .child(close)
            })
            .into_any_element()
    }

    /// 构造 Library 的 GPUI 元素，并为列表条目绑定点击行为
    ///
    /// @param cx 当前视图上下文
    /// @return 可呈现的 Library 元素
    fn library_element(&self, cx: &mut Context<Self>) -> AnyElement {
        let library = &self.root.library;
        let localizer = crate::Localizer::new(library.locale);
        let search_value = if library.search_text.is_empty() {
            localizer.text(StringKey::SearchPlaceholder).to_owned()
        } else {
            library.search_text.clone()
        };
        let count_label = match library.locale {
            Locale::ZhCn => format!("{} 条历史", library.result_count),
            Locale::EnUs => format!("{} history items", library.result_count),
        };
        let tokens = library.tokens;
        let rows;
        let mut search = div()
            .id("library-search")
            .role(Role::TextInput)
            .tab_index(0)
            .aria_label(localizer.text(StringKey::SearchPlaceholder))
            .aria_value(search_value.clone())
            .p_2()
            .bg(rgb(color_value(tokens.panel_background)))
            .child(search_value);
        search = search.on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.dispatch_input(ShellInput::Pointer(crate::PointerInput::SearchClicked));
                cx.notify();
            }),
        );
        if matches!(library.focused, FocusTarget::Search) {
            search = search
                .border_1()
                .border_color(rgb(color_value(tokens.focus_ring)));
        }
        let selected_count = format!(
            "{}: {}",
            localizer.text(StringKey::SelectedCount),
            library.selected_ids.len()
        );
        let delete_selected = self.library_pointer_button(
            "library-delete-selected".into(),
            localizer.text(StringKey::DeleteSelected).into(),
            crate::PointerInput::DeleteSelected,
            tokens,
            cx,
        );
        let clear_history = self.settings_button(
            "library-clear-history",
            localizer.text(StringKey::ClearHistory).into(),
            TrayCommand::ClearHistory,
            tokens,
            cx,
        );
        let clear_all = self.settings_button(
            "library-clear-all",
            localizer.text(StringKey::ClearAll).into(),
            TrayCommand::RequestClearAll,
            tokens,
            cx,
        );
        let close = self.library_pointer_button(
            "library-close".into(),
            localizer.text(StringKey::ClosePicker).into(),
            crate::PointerInput::CloseClicked,
            tokens,
            cx,
        );
        let confirmation = if library.clear_all_confirmation_pending {
            div()
                .child(localizer.text(StringKey::ClearAllConfirmation))
                .child(self.settings_button(
                    "library-confirm-clear-all",
                    localizer.text(StringKey::Confirm).into(),
                    TrayCommand::ConfirmClearAll,
                    tokens,
                    cx,
                ))
                .child(self.settings_button(
                    "library-cancel-clear-all",
                    localizer.text(StringKey::Cancel).into(),
                    TrayCommand::CancelClearAll,
                    tokens,
                    cx,
                ))
        } else {
            div()
        };
        rows =
            library
                .results
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let selected = library.selected_ids.contains(&item.id);
                    let item_label = record_accessibility_label(item, library.locale);
                    let selection_label = if selected {
                        format!("{} ✓", localizer.text(StringKey::SelectItem))
                    } else {
                        localizer.text(StringKey::SelectItem).to_owned()
                    };
                    let pin_label = localizer
                        .text(if item.pinned {
                            StringKey::Unpin
                        } else {
                            StringKey::Pin
                        })
                        .to_owned();
                    let delete_label = localizer.text(StringKey::Delete).to_owned();
                    let selection_button = self.library_pointer_button(
                        format!("library-select-{index}"),
                        selection_label,
                        crate::PointerInput::ToggleSelection { index },
                        tokens,
                        cx,
                    );
                    let pin_button = self.library_pointer_button(
                        format!("library-pin-{index}"),
                        pin_label,
                        crate::PointerInput::TogglePinned { index },
                        tokens,
                        cx,
                    );
                    let delete_button = self.library_pointer_button(
                        format!("library-delete-{index}"),
                        delete_label,
                        crate::PointerInput::DeleteResult { index },
                        tokens,
                        cx,
                    );
                    let ignore_button = self.library_pointer_button(
                        format!("library-ignore-source-{index}"),
                        localizer.text(StringKey::IgnoreSource).into(),
                        crate::PointerInput::IgnoreSource { index },
                        tokens,
                        cx,
                    );
                    let mut select_body = div()
                        .id(format!("library-open-{index}"))
                        .role(Role::Button)
                        .tab_index(0)
                        .aria_label(item_label.clone())
                        .flex_1()
                        .cursor_pointer()
                        .child(item_label.clone());
                    select_body = select_body.on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.select_result(index, cx)),
                    );
                    let row = div()
                    .id(format!("library-result-{index}"))
                    .role(Role::ListItem)
                    .tab_index(0)
                    .aria_label(item_label.clone())
                    .aria_position_in_set(index + 1)
                    .aria_size_of_set(library.results.len())
                    .w_full()
                    .p_2()
                    .cursor_pointer()
                    .when(selected, |row| {
                        row.bg(rgb(color_value(tokens.secondary_background)))
                    })
                    .when(
                        matches!(library.focused, FocusTarget::Result(focused) if focused == index),
                        |row| row.border_1().border_color(rgb(color_value(tokens.focus_ring))),
                    )
                .child(select_body)
                    .child(selection_button)
                    .child(pin_button)
                    .child(delete_button)
                    .child(ignore_button);
                    row
                })
                .collect::<Vec<_>>();
        div()
            .size_full()
            .when(library.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(color_value(tokens.page_background)))
                    .text_color(rgb(color_value(tokens.text_primary)))
                    .child(localizer.text(StringKey::HistoryList))
                    .child(search)
                    .child(count_label)
                    .child(selected_count)
                    .child(delete_selected)
                    .child(clear_history)
                    .child(clear_all)
                    .child(close)
                    .child(
                        div()
                            .id("library-history-list")
                            .role(Role::List)
                            .aria_label(localizer.text(StringKey::HistoryList))
                            .flex_1()
                            .overflow_y_scroll()
                            .children(rows),
                    )
                    .child(confirmation)
            })
            .into_any_element()
    }

    fn start_event_pump(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(20))
                .await;
            let Some((running, visible)) = this
                .update(cx, |view, cx| {
                    let result = view.poll_events();
                    cx.notify();
                    result
                })
                .ok()
            else {
                break;
            };

            cx.update(|app| {
                if !running {
                    app.quit();
                } else if visible {
                    app.activate(true);
                } else {
                    app.hide();
                }
            });
            if !running {
                break;
            }
        })
        .detach();
    }

    fn poll_events(&mut self) -> (bool, bool) {
        let hotkey_count = lumaclip_application::native_hotkey::drain_pressed_event_count();
        for _ in 0..hotkey_count {
            self.runtime
                .dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey));
            self.processed_events += 1;
        }

        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        for _ in 0..lumaclip_application::wayland::native::drain_portal_pressed_event_count() {
            self.runtime
                .dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey));
            self.processed_events += 1;
        }

        #[cfg(all(target_os = "linux", feature = "wayland-portal"))]
        for _ in 0..lumaclip_application::wayland::native::drain_portal_event_stream_failure_count()
        {
            self.runtime
                .dispatch(ResidentEvent::Service(clipboard_domain::UiEvent::Error {
                    code: "wayland_portal_event_stream".into(),
                    message: "Wayland 全局快捷键事件流暂时不可用，正在重试；可从托盘手动打开历史"
                        .into(),
                }));
            self.processed_events += 1;
        }

        #[cfg(feature = "native-tray")]
        for command in NativeTray::poll_commands() {
            self.runtime.dispatch(ResidentEvent::Tray(command));
            self.processed_events += 1;
        }

        self.processed_events += self.runtime.dispatch_pending();
        self.root = ResidentRoot::from_view(self.runtime.view());
        let running = self.runtime.view().running;
        if !running {
            if let Some(sender) = self.report_sender.take() {
                let _ = sender.send(ResidentRuntimeReport {
                    processed_events: self.processed_events,
                    view: self.runtime.view().clone(),
                });
            }
        }
        let view = self.runtime.view();
        (
            running,
            view.quick_picker_visible || view.library_visible || view.settings_visible,
        )
    }
}

impl Render for NativeResidentView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let system_scheme = match window.appearance() {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => ColorScheme::Dark,
            WindowAppearance::Light | WindowAppearance::VibrantLight => ColorScheme::Light,
        };
        if self.runtime.view().ui.system_scheme != system_scheme {
            self.runtime.set_system_scheme(system_scheme);
            self.root = ResidentRoot::from_view(self.runtime.view());
        }
        let visible = self.root.quick_picker.visible
            || self.root.library.visible
            || self.root.settings.visible;
        if visible && !self.focus_handle.is_focused(window) {
            self.focus_handle.focus(window, cx);
        }
        let content = match self.root.surface {
            UiSurface::QuickPicker => self.quick_picker_element(cx),
            UiSurface::Library => self.library_element(cx),
            UiSurface::Settings => self.settings_element(cx),
        };
        div()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(content)
    }
}

/// 启动真实 GPUI 常驻窗口宿主，并接入统一的 `ResidentRuntime` 事件循环。
///
/// 外部平台线程通过 `ResidentRuntimeHandle` 投递事件；GPUI 主线程负责轮询
/// 全局快捷键、托盘菜单并驱动窗口显示状态。窗口初始隐藏，Quick Picker、Library
/// 或 Settings 打开时由应用线程激活。
///
/// @param runtime 已组装的常驻事件循环
/// @return 托盘退出后常驻循环的处理报告
pub fn run_native_runtime(runtime: ResidentRuntime) -> ResidentRuntimeReport {
    let (report_sender, report_receiver) = sync_channel(1);
    application().run(move |cx: &mut App| {
        let view = cx.new(|cx| NativeResidentView::new(runtime, report_sender, cx));
        cx.open_window(
            gpui::WindowOptions {
                show: false,
                window_bounds: Some(gpui::WindowBounds::centered(
                    None,
                    size(px(640.0), px(480.0)),
                    cx,
                )),
                ..Default::default()
            },
            move |_, _| view.clone(),
        )
        .detach_and_log_err(cx);
    });
    report_receiver
        .recv()
        .expect("GPUI 宿主退出时必须返回常驻运行报告")
}

/// 启动一个没有外部平台生产者的 GPUI 常驻壳。
///
/// 该兼容入口保留给最小集成测试；实际桌面二进制应创建 `ResidentRuntime` 并持有
/// `ResidentRuntimeHandle`，以便接入剪切板监听线程。
pub fn run_native(shell: GpuiResidentShell) -> ResidentRuntimeReport {
    let (runtime, _handle) = ResidentRuntime::channel(shell);
    run_native_runtime(runtime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Localizer;
    use lumaclip_application::{
        fakes::{FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeForeground, FakeHistory},
        ApplicationService,
    };

    #[test]
    fn quick_picker_starts_with_search_focus_and_empty_state() {
        let picker = QuickPickerRoot::new(true, true);

        assert!(picker.is_visible());
        assert!(picker.is_empty());
        assert_eq!(picker.search_text(), "");
        assert_eq!(picker.result_count(), 0);
        assert_eq!(picker.focused(), FocusTarget::Search);
    }

    #[test]
    fn surface_routes_are_explicit() {
        assert_ne!(UiSurface::QuickPicker, UiSurface::Library);
        assert_ne!(UiSurface::Library, UiSurface::Settings);
        assert_ne!(UiSurface::Settings, UiSurface::QuickPicker);
    }

    /// 验证公共 GPUI 根节点跟随主题令牌和本地化状态
    #[test]
    fn public_roots_follow_theme_tokens_and_locale_state() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let mut shell = GpuiResidentShell::new(service);
        shell.set_theme_mode(ThemeMode::Dark);
        shell.set_locale(Locale::EnUs);
        shell.handle_tray(TrayCommand::OpenSettings);

        let root = ResidentRoot::from_shell(&shell);

        assert_eq!(root.quick_picker.visual_tokens().page_background, "#17181B");
        assert_eq!(root.library.visual_tokens().text_primary, "#F4F5F7");
        assert_eq!(root.settings.visual_tokens().panel_background, "#222428");
        assert_eq!(
            Localizer::new(Locale::EnUs).text(StringKey::Settings),
            "Settings"
        );
    }
}
