use crate::{
    FocusTarget, GpuiResidentShell, Locale, ResidentEvent, ResidentRuntime, ResidentRuntimeReport,
    ShellInput, ShellView, StringKey, ThemeMode, TrayCommand,
};
use clipboard_domain::ClipRecord;
use gpui::{
    div, prelude::*, px, rgb, size, AnyElement, App, Context, FocusHandle, KeyDownEvent,
    MouseButton, Render, Role, Window,
};
use gpui_platform::application;
use std::sync::mpsc::{sync_channel, SyncSender};
use std::time::Duration;

#[cfg(feature = "native-tray")]
use crate::NativeTray;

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
            FocusTarget::Search => "搜索框已聚焦",
            FocusTarget::Result(_) => "结果列表已聚焦",
            FocusTarget::Preview => "预览已聚焦",
        };
        div()
            .size_full()
            .when(self.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(0xF4F5F7))
                    .text_color(rgb(0x1D2025))
                    .child(localizer.text(StringKey::QuickPicker))
                    .child(div().p_2().bg(rgb(0xFFFFFF)).child(search_value))
                    .child(count_label)
                    .child(focus_label)
                    .child(localizer.text(StringKey::HistoryList))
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
    clear_all_confirmation_pending: bool,
    locale: Locale,
    theme: ThemeMode,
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
            clear_all_confirmation_pending: view.library.clear_all_confirmation_pending,
            locale: view.ui.locale,
            theme: view.ui.theme_mode,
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
        div()
            .size_full()
            .when(self.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(0xF4F5F7))
                    .text_color(rgb(0x1D2025))
                    .child(localizer.text(StringKey::HistoryList))
                    .child(div().p_2().bg(rgb(0xFFFFFF)).child(search_value))
                    .child(count_label)
                    .child(if self.clear_all_confirmation_pending {
                        "确认清空全部历史"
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
        }
    }

    /// 返回设置页面是否可见。
    pub fn is_visible(&self) -> bool {
        self.visible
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
            Locale::ZhCn => "简体中文",
            Locale::EnUs => "English",
        };
        let theme = match self.theme {
            ThemeMode::System => "System",
            ThemeMode::Light => "Light",
            ThemeMode::Dark => "Dark",
        };
        let status = format!(
            "auto-paste={} paused={} reduced-motion={} locale={} theme={}",
            self.auto_paste_enabled, self.capture_paused, self.reduced_motion, language, theme
        );
        div()
            .size_full()
            .when(self.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(0xF4F5F7))
                    .text_color(rgb(0x1D2025))
                    .child(localizer.text(StringKey::Preview))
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
            },
            library: LibraryRoot {
                visible: view.library_visible,
                search_text: view.library.search_text.clone(),
                results: view.library.results.clone(),
                result_count: view.library.results.len(),
                clear_all_confirmation_pending: view.library.clear_all_confirmation_pending,
                locale: view.ui.locale,
                theme: view.ui.theme_mode,
            },
            settings: SettingsRoot {
                visible: view.settings_visible,
                auto_paste_enabled: view.auto_paste_enabled,
                capture_paused: view.capture_paused,
                locale: view.ui.locale,
                theme: view.ui.theme_mode,
                reduced_motion: view.ui.motion.reduced,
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
    /// @param cx 当前视图上下文
    /// @return 绑定了点击行为的设置按钮
    fn settings_button(
        &self,
        id: &'static str,
        label: String,
        command: TrayCommand,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut button = div()
            .id(id)
            .role(Role::Button)
            .aria_label(label.clone())
            .p_2()
            .cursor_pointer()
            .bg(rgb(0xFFFFFF))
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
        div()
            .size_full()
            .when(settings.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(0xF4F5F7))
                    .text_color(rgb(0x1D2025))
                    .child(localizer.text(StringKey::Settings))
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
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-pause-capture",
                        pause_label.into(),
                        TrayCommand::PauseCapture,
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-motion",
                        motion_label.into(),
                        TrayCommand::SetReducedMotion {
                            enabled: !settings.reduced_motion,
                        },
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-theme-system",
                        localizer.text(StringKey::SystemTheme).into(),
                        TrayCommand::SetTheme(ThemeMode::System),
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-theme-light",
                        localizer.text(StringKey::LightTheme).into(),
                        TrayCommand::SetTheme(ThemeMode::Light),
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-theme-dark",
                        localizer.text(StringKey::DarkTheme).into(),
                        TrayCommand::SetTheme(ThemeMode::Dark),
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-locale-zh",
                        localizer.text(StringKey::SimplifiedChinese).into(),
                        TrayCommand::SetLocale(Locale::ZhCn),
                        cx,
                    ))
                    .child(self.settings_button(
                        "settings-locale-en",
                        localizer.text(StringKey::English).into(),
                        TrayCommand::SetLocale(Locale::EnUs),
                        cx,
                    ))
            })
            .into_any_element()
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
        let rows = picker.results.iter().enumerate().map(|(index, item)| {
            let mut row = div()
                .id(format!("quick-picker-result-{index}"))
                .role(Role::ListItem)
                .aria_label(item.preview.clone())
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
                    |row| row.border_1().border_color(rgb(0x315FE5)),
                )
                .child(item.preview.clone());
            row = row.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.select_result(index, cx)),
            );
            row
        });
        let mut close = div()
            .id("quick-picker-close")
            .role(Role::Button)
            .aria_label("关闭快速选择器")
            .p_2()
            .cursor_pointer()
            .child("关闭");
        close = close.on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| this.close_picker(cx)),
        );
        div()
            .size_full()
            .when(picker.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(0xF4F5F7))
                    .text_color(rgb(0x1D2025))
                    .child(localizer.text(StringKey::QuickPicker))
                    .child(
                        div()
                            .id("quick-picker-search")
                            .role(Role::TextInput)
                            .aria_label(localizer.text(StringKey::SearchPlaceholder))
                            .aria_value(search_value.clone())
                            .p_2()
                            .bg(rgb(0xFFFFFF))
                            .child(search_value),
                    )
                    .child(count_label)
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
        let rows = library.results.iter().enumerate().map(|(index, item)| {
            let mut row = div()
                .id(format!("library-result-{index}"))
                .role(Role::ListItem)
                .aria_label(item.preview.clone())
                .aria_position_in_set(index + 1)
                .aria_size_of_set(library.results.len())
                .w_full()
                .p_2()
                .cursor_pointer()
                .child(item.preview.clone());
            row = row.on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, cx| this.select_result(index, cx)),
            );
            row
        });
        div()
            .size_full()
            .when(library.visible, |root| {
                root.flex()
                    .flex_col()
                    .gap_3()
                    .p_4()
                    .bg(rgb(0xF4F5F7))
                    .text_color(rgb(0x1D2025))
                    .child(localizer.text(StringKey::HistoryList))
                    .child(
                        div()
                            .id("library-search")
                            .role(Role::TextInput)
                            .aria_label(localizer.text(StringKey::SearchPlaceholder))
                            .aria_value(search_value.clone())
                            .p_2()
                            .bg(rgb(0xFFFFFF))
                            .child(search_value),
                    )
                    .child(count_label)
                    .child(
                        div()
                            .id("library-history-list")
                            .role(Role::List)
                            .aria_label(localizer.text(StringKey::HistoryList))
                            .flex_1()
                            .overflow_y_scroll()
                            .children(rows),
                    )
                    .child(if library.clear_all_confirmation_pending {
                        "确认清空全部历史"
                    } else {
                        ""
                    })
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
        for _ in lumaclip_application::wayland::native::drain_portal_pressed_event_count() {
            self.runtime
                .dispatch(ResidentEvent::Input(ShellInput::GlobalHotkey));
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
}
