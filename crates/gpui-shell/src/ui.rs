use clipboard_domain::{ClipKind, ClipRecord, PasteMode, SearchPage, UiEvent};

/// Library 页面共享的搜索、列表和清空确认状态
///
/// 该状态不依赖 GUI 框架，可由完整 Library 页面或快速选择器共同消费
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LibraryState {
    /// 当前搜索文本
    pub search_text: String,
    /// 当前搜索结果
    pub results: Vec<clipboard_domain::ClipRecord>,
    /// 当前批量维护选中的条目标识
    pub selected_ids: Vec<i64>,
    /// 是否显示清空全部历史确认层
    pub clear_all_confirmation_pending: bool,
}

impl LibraryState {
    /// 设置搜索文本并返回当前文本
    ///
    /// @param text 新的搜索文本
    /// @return 搜索文本的不可变引用
    pub fn set_search_text(&mut self, text: impl Into<String>) -> &str {
        self.search_text = text.into();
        &self.search_text
    }

    /// 切换一个历史条目的批量选中状态
    ///
    /// @param id 历史条目标识
    /// @return 更新后是否处于选中状态
    pub fn toggle_selected(&mut self, id: i64) -> bool {
        if let Some(index) = self.selected_ids.iter().position(|value| *value == id) {
            self.selected_ids.remove(index);
            false
        } else {
            self.selected_ids.push(id);
            true
        }
    }

    /// 判断历史条目是否处于批量选中状态
    ///
    /// @param id 历史条目标识
    /// @return 已选中时返回 `true`
    pub fn is_selected(&self, id: i64) -> bool {
        self.selected_ids.contains(&id)
    }

    /// 清除当前批量选中状态
    pub fn clear_selection(&mut self) {
        self.selected_ids.clear();
    }

    /// 应用服务搜索结果或清空确认事件
    ///
    /// @param event 应用服务事件
    pub fn apply_event(&mut self, event: &UiEvent) {
        match event {
            UiEvent::SearchPage(page) => {
                self.results = page.items.clone();
                self.selected_ids
                    .retain(|id| self.results.iter().any(|record| record.id == *id));
            }
            UiEvent::ClearAllConfirmationRequired => self.clear_all_confirmation_pending = true,
            UiEvent::ClearAllConfirmationCancelled => self.clear_all_confirmation_pending = false,
            UiEvent::ClipboardAdded(record) => {
                if self.search_text.is_empty() {
                    upsert_recent_record(&mut self.results, record);
                }
            }
            UiEvent::ClipboardDeleted { id } => {
                self.results.retain(|record| record.id != *id);
                self.selected_ids.retain(|value| value != id);
            }
            UiEvent::ClipboardUpdated(record) => {
                if self.search_text.is_empty() {
                    upsert_recent_record(&mut self.results, record);
                } else if let Some(existing) =
                    self.results.iter_mut().find(|item| item.id == record.id)
                {
                    *existing = record.clone();
                }
            }
            _ => {}
        }
    }
}

/// 系统当前采用的明暗配色方案
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorScheme {
    /// 浅色配色
    Light,
    /// 深色配色
    Dark,
}

/// 用户选择的主题模式
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    /// 跟随系统配色
    System,
    /// 固定使用浅色配色
    Light,
    /// 固定使用深色配色
    Dark,
}

impl ThemeMode {
    /// 根据系统配色解析最终配色方案
    ///
    /// @param system 系统当前配色
    /// @return 应用于界面的配色方案
    pub fn resolve(self, system: ColorScheme) -> ColorScheme {
        match self {
            Self::System => system,
            Self::Light => ColorScheme::Light,
            Self::Dark => ColorScheme::Dark,
        }
    }
}

/// LumaClip 统一视觉令牌
///
/// 令牌只保存界面层可消费的稳定值，不引入具体 GUI 框架类型
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VisualTokens {
    /// 页面外层背景颜色
    pub page_background: &'static str,
    /// 卡片和浮层背景颜色
    pub panel_background: &'static str,
    /// 搜索框和次级区域背景颜色
    pub secondary_background: &'static str,
    /// 主要正文颜色
    pub text_primary: &'static str,
    /// 来源、时间和帮助文字颜色
    pub text_secondary: &'static str,
    /// 低对比度边框颜色
    pub border: &'static str,
    /// 选中和焦点强调颜色
    pub accent: &'static str,
    /// 焦点环颜色
    pub focus_ring: &'static str,
    /// 面板圆角像素值
    pub panel_radius_px: u8,
    /// 卡片圆角像素值
    pub card_radius_px: u8,
}

impl VisualTokens {
    /// 根据主题模式获取统一视觉令牌
    ///
    /// 系统模式在没有系统快照的纯状态层中使用浅色默认值，调用方可以使用
    /// [`Self::for_scheme`] 在读取系统配色后得到确定值
    ///
    /// @param mode 用户选择的主题模式
    /// @return 主题令牌
    pub fn for_theme(mode: ThemeMode) -> Self {
        Self::for_scheme(mode.resolve(ColorScheme::Light))
    }

    /// 根据最终配色方案获取统一视觉令牌
    ///
    /// @param scheme 解析后的配色方案
    /// @return 主题令牌
    pub fn for_scheme(scheme: ColorScheme) -> Self {
        match scheme {
            ColorScheme::Light => Self {
                page_background: "#F4F5F7",
                panel_background: "#FFFFFF",
                secondary_background: "#EEF0F3",
                text_primary: "#1D2025",
                text_secondary: "#6F7782",
                border: "#E1E4E8",
                accent: "#4D7CFE",
                focus_ring: "#315FE5",
                panel_radius_px: 18,
                card_radius_px: 12,
            },
            ColorScheme::Dark => Self {
                page_background: "#17181B",
                panel_background: "#222428",
                secondary_background: "#2A2D32",
                text_primary: "#F4F5F7",
                text_secondary: "#A5ACB8",
                border: "#353941",
                accent: "#7C9BFF",
                focus_ring: "#A9BCFF",
                panel_radius_px: 18,
                card_radius_px: 12,
            },
        }
    }
}

/// 动效策略
///
/// 减少动效只关闭非必要过渡，不会隐藏焦点或选择反馈
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MotionPolicy {
    /// 是否启用减少动效模式
    pub reduced: bool,
}

impl MotionPolicy {
    /// 创建动效策略
    ///
    /// @param reduced 是否减少动效
    /// @return 动效策略
    pub fn new(reduced: bool) -> Self {
        Self { reduced }
    }

    /// 返回非必要过渡持续时间
    ///
    /// @return 标准模式为 160 毫秒，减少动效模式为 0
    pub fn transition_ms(self) -> u16 {
        if self.reduced {
            0
        } else {
            160
        }
    }

    /// 判断焦点反馈是否应该显示
    ///
    /// @return 始终返回 `true`，确保减少动效不影响焦点可见性
    pub fn focus_feedback_visible(self) -> bool {
        let _ = self;
        true
    }
}

/// 首发界面支持的语言
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locale {
    /// 简体中文
    ZhCn,
    /// 英语
    EnUs,
}

/// 本地化字符串键
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringKey {
    /// 搜索框占位符
    SearchPlaceholder,
    /// 快速选择器名称
    QuickPicker,
    /// 历史列表名称
    HistoryList,
    /// 文本条目类型
    TextItem,
    /// HTML 条目类型
    HtmlItem,
    /// 图片条目类型
    ImageItem,
    /// 文件或 URI 条目类型
    FileItem,
    /// 无来源应用
    UnknownSource,
    /// 预览区域
    Preview,
    /// 固定操作
    Pin,
    /// 删除操作
    Delete,
    /// 固定状态已启用时的取消固定操作
    Unpin,
    /// 选择条目进行批量维护
    SelectItem,
    /// 删除当前已选条目
    DeleteSelected,
    /// 清理普通历史
    ClearHistory,
    /// 请求清空全部历史
    ClearAll,
    /// 确认操作
    Confirm,
    /// 取消操作
    Cancel,
    /// 已选条目数量
    SelectedCount,
    /// 设置页面名称
    Settings,
    /// 语言字段
    Language,
    /// 主题字段
    Theme,
    /// 来源应用字段
    Source,
    /// 忽略来源应用操作
    IgnoreSource,
    /// 关闭自动粘贴
    DisableAutoPaste,
    /// 开启自动粘贴
    EnableAutoPaste,
    /// 恢复采集
    ResumeCapture,
    /// 暂停采集
    PauseCapture,
    /// 关闭减少动效
    DisableReducedMotion,
    /// 开启减少动效
    EnableReducedMotion,
    /// 跟随系统主题
    SystemTheme,
    /// 浅色主题
    LightTheme,
    /// 深色主题
    DarkTheme,
    /// 简体中文语言
    SimplifiedChinese,
    /// 英语语言
    English,
    /// 关闭快速选择器
    ClosePicker,
    /// 搜索框焦点状态
    SearchFocused,
    /// 结果列表焦点状态
    ResultListFocused,
    /// 预览区域焦点状态
    PreviewFocused,
    /// 清空历史确认提示
    ClearAllConfirmation,
    /// 自动粘贴状态字段
    AutoPaste,
    /// 采集状态字段
    Capture,
    /// 减少动效状态字段
    ReducedMotion,
    /// 已启用状态
    Enabled,
    /// 已关闭状态
    Disabled,
    /// 已暂停状态
    Paused,
    /// 正在运行状态
    Running,
}

/// 本地化文本访问器
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Localizer {
    /// 当前语言
    pub locale: Locale,
}

impl Localizer {
    /// 创建本地化文本访问器
    ///
    /// @param locale 当前语言
    /// @return 本地化文本访问器
    pub fn new(locale: Locale) -> Self {
        Self { locale }
    }

    /// 获取指定键的本地化文本
    ///
    /// @param key 文本键
    /// @return 静态本地化文本
    pub fn text(self, key: StringKey) -> &'static str {
        match (self.locale, key) {
            (Locale::ZhCn, StringKey::SearchPlaceholder) => "搜索剪切板历史",
            (Locale::EnUs, StringKey::SearchPlaceholder) => "Search clipboard history",
            (Locale::ZhCn, StringKey::QuickPicker) => "快速选择器",
            (Locale::EnUs, StringKey::QuickPicker) => "Quick Picker",
            (Locale::ZhCn, StringKey::HistoryList) => "剪切板历史",
            (Locale::EnUs, StringKey::HistoryList) => "Clipboard history",
            (Locale::ZhCn, StringKey::TextItem) => "文本",
            (Locale::EnUs, StringKey::TextItem) => "Text",
            (Locale::ZhCn, StringKey::HtmlItem) => "富文本",
            (Locale::EnUs, StringKey::HtmlItem) => "Rich text",
            (Locale::ZhCn, StringKey::ImageItem) => "图片",
            (Locale::EnUs, StringKey::ImageItem) => "Image",
            (Locale::ZhCn, StringKey::FileItem) => "文件或链接",
            (Locale::EnUs, StringKey::FileItem) => "File or link",
            (Locale::ZhCn, StringKey::UnknownSource) => "未知应用",
            (Locale::EnUs, StringKey::UnknownSource) => "Unknown app",
            (Locale::ZhCn, StringKey::Preview) => "剪切板预览",
            (Locale::EnUs, StringKey::Preview) => "Clipboard preview",
            (Locale::ZhCn, StringKey::Pin) => "固定条目",
            (Locale::EnUs, StringKey::Pin) => "Pin item",
            (Locale::ZhCn, StringKey::Delete) => "删除条目",
            (Locale::EnUs, StringKey::Delete) => "Delete item",
            (Locale::ZhCn, StringKey::Unpin) => "取消固定条目",
            (Locale::EnUs, StringKey::Unpin) => "Unpin item",
            (Locale::ZhCn, StringKey::SelectItem) => "选择条目",
            (Locale::EnUs, StringKey::SelectItem) => "Select item",
            (Locale::ZhCn, StringKey::DeleteSelected) => "删除已选条目",
            (Locale::EnUs, StringKey::DeleteSelected) => "Delete selected items",
            (Locale::ZhCn, StringKey::ClearHistory) => "清理普通历史",
            (Locale::EnUs, StringKey::ClearHistory) => "Clear history",
            (Locale::ZhCn, StringKey::ClearAll) => "清空全部历史",
            (Locale::EnUs, StringKey::ClearAll) => "Clear all history",
            (Locale::ZhCn, StringKey::Confirm) => "确认",
            (Locale::EnUs, StringKey::Confirm) => "Confirm",
            (Locale::ZhCn, StringKey::Cancel) => "取消",
            (Locale::EnUs, StringKey::Cancel) => "Cancel",
            (Locale::ZhCn, StringKey::SelectedCount) => "已选",
            (Locale::EnUs, StringKey::SelectedCount) => "selected",
            (Locale::ZhCn, StringKey::Settings) => "设置",
            (Locale::EnUs, StringKey::Settings) => "Settings",
            (Locale::ZhCn, StringKey::Language) => "语言",
            (Locale::EnUs, StringKey::Language) => "Language",
            (Locale::ZhCn, StringKey::Theme) => "主题",
            (Locale::EnUs, StringKey::Theme) => "Theme",
            (Locale::ZhCn, StringKey::Source) => "来源",
            (Locale::EnUs, StringKey::Source) => "Source",
            (Locale::ZhCn, StringKey::IgnoreSource) => "忽略来源应用",
            (Locale::EnUs, StringKey::IgnoreSource) => "Ignore source app",
            (Locale::ZhCn, StringKey::DisableAutoPaste) => "关闭自动粘贴",
            (Locale::EnUs, StringKey::DisableAutoPaste) => "Disable automatic paste",
            (Locale::ZhCn, StringKey::EnableAutoPaste) => "开启自动粘贴",
            (Locale::EnUs, StringKey::EnableAutoPaste) => "Enable automatic paste",
            (Locale::ZhCn, StringKey::ResumeCapture) => "恢复采集",
            (Locale::EnUs, StringKey::ResumeCapture) => "Resume capture",
            (Locale::ZhCn, StringKey::PauseCapture) => "暂停采集",
            (Locale::EnUs, StringKey::PauseCapture) => "Pause capture",
            (Locale::ZhCn, StringKey::DisableReducedMotion) => "关闭减少动效",
            (Locale::EnUs, StringKey::DisableReducedMotion) => "Disable reduced motion",
            (Locale::ZhCn, StringKey::EnableReducedMotion) => "开启减少动效",
            (Locale::EnUs, StringKey::EnableReducedMotion) => "Enable reduced motion",
            (Locale::ZhCn, StringKey::SystemTheme) => "跟随系统主题",
            (Locale::EnUs, StringKey::SystemTheme) => "Use system theme",
            (Locale::ZhCn, StringKey::LightTheme) => "浅色主题",
            (Locale::EnUs, StringKey::LightTheme) => "Light theme",
            (Locale::ZhCn, StringKey::DarkTheme) => "深色主题",
            (Locale::EnUs, StringKey::DarkTheme) => "Dark theme",
            (Locale::ZhCn, StringKey::SimplifiedChinese) => "简体中文",
            (Locale::EnUs, StringKey::SimplifiedChinese) => "Simplified Chinese",
            (Locale::ZhCn, StringKey::English) => "英语",
            (Locale::EnUs, StringKey::English) => "English",
            (Locale::ZhCn, StringKey::ClosePicker) => "关闭快速选择器",
            (Locale::EnUs, StringKey::ClosePicker) => "Close Quick Picker",
            (Locale::ZhCn, StringKey::SearchFocused) => "搜索框已聚焦",
            (Locale::EnUs, StringKey::SearchFocused) => "Search field focused",
            (Locale::ZhCn, StringKey::ResultListFocused) => "结果列表已聚焦",
            (Locale::EnUs, StringKey::ResultListFocused) => "Result list focused",
            (Locale::ZhCn, StringKey::PreviewFocused) => "预览已聚焦",
            (Locale::EnUs, StringKey::PreviewFocused) => "Preview focused",
            (Locale::ZhCn, StringKey::ClearAllConfirmation) => "确认清空全部历史",
            (Locale::EnUs, StringKey::ClearAllConfirmation) => "Confirm clear all history",
            (Locale::ZhCn, StringKey::AutoPaste) => "自动粘贴",
            (Locale::EnUs, StringKey::AutoPaste) => "Automatic paste",
            (Locale::ZhCn, StringKey::Capture) => "采集",
            (Locale::EnUs, StringKey::Capture) => "Capture",
            (Locale::ZhCn, StringKey::ReducedMotion) => "减少动效",
            (Locale::EnUs, StringKey::ReducedMotion) => "Reduced motion",
            (Locale::ZhCn, StringKey::Enabled) => "已启用",
            (Locale::EnUs, StringKey::Enabled) => "Enabled",
            (Locale::ZhCn, StringKey::Disabled) => "已关闭",
            (Locale::EnUs, StringKey::Disabled) => "Disabled",
            (Locale::ZhCn, StringKey::Paused) => "已暂停",
            (Locale::EnUs, StringKey::Paused) => "Paused",
            (Locale::ZhCn, StringKey::Running) => "运行中",
            (Locale::EnUs, StringKey::Running) => "Running",
        }
    }
}

/// 快速选择器中的焦点目标
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusTarget {
    /// 搜索输入框
    Search,
    /// 历史结果条目及其索引
    Result(usize),
    /// 预览区域
    Preview,
}

/// 快速选择器接受的键盘输入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyInput {
    /// 向上移动
    ArrowUp,
    /// 向下移动
    ArrowDown,
    /// 向左移动
    ArrowLeft,
    /// 向右移动
    ArrowRight,
    /// 默认格式选择
    Enter,
    /// 纯文本选择
    ShiftEnter,
    /// 打开预览
    Space,
    /// 打开纯文本预览
    ShiftSpace,
    /// 关闭选择器
    Escape,
    /// 切换固定状态
    TogglePinned,
    /// 删除当前条目
    Delete,
    /// 在焦点目标间向前移动
    Tab,
    /// 在焦点目标间向后移动
    ShiftTab,
}

/// 快速选择器键鼠输入产生的状态动作
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickerAction {
    /// 没有需要提交给服务的动作
    Noop,
    /// 焦点发生变化
    FocusChanged(FocusTarget),
    /// 关闭选择器
    Close,
    /// 选择条目
    Select { id: i64, mode: PasteMode },
    /// 切换条目固定状态
    TogglePinned { id: i64 },
    /// 删除条目
    Delete { id: i64 },
}

/// 快速选择器接受的鼠标输入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerInput {
    /// 点击搜索框
    SearchClicked,
    /// 点击历史条目
    SelectResult { index: usize },
    /// 点击条目固定按钮
    TogglePinned { index: usize },
    /// 点击条目删除按钮
    DeleteResult { index: usize },
    /// 点击条目批量选择按钮
    ToggleSelection { index: usize },
    /// 删除当前已批量选中的条目
    DeleteSelected,
    /// 忽略条目的来源应用
    IgnoreSource { index: usize },
    /// 点击关闭按钮
    CloseClicked,
}

/// 屏幕阅读器可读取的语义节点
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticNode {
    /// 控件或条目的可读名称
    pub name: String,
    /// 控件或条目的补充描述
    pub description: String,
}

/// 快速选择器列表与焦点状态
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickPickerState {
    /// 当前搜索框文本
    pub search_text: String,
    /// 当前搜索结果
    pub results: Vec<clipboard_domain::ClipRecord>,
    /// 当前焦点目标
    pub focused: FocusTarget,
    /// 焦点是否可见
    pub focus_visible: bool,
    /// 是否正在展示预览
    pub preview_visible: bool,
    /// 是否只显示纯文本预览
    pub plain_text_preview: bool,
}

impl Default for QuickPickerState {
    fn default() -> Self {
        Self {
            search_text: String::new(),
            results: Vec::new(),
            focused: FocusTarget::Search,
            focus_visible: true,
            preview_visible: false,
            plain_text_preview: false,
        }
    }
}

impl QuickPickerState {
    /// 设置搜索框文本
    ///
    /// @param text 新的搜索文本
    pub fn set_search_text(&mut self, text: impl Into<String>) {
        self.search_text = text.into();
    }

    /// 打开快速选择器并将焦点交给搜索框
    ///
    /// @return 无服务动作
    pub fn open(&mut self) -> PickerAction {
        self.search_text.clear();
        self.focused = FocusTarget::Search;
        self.focus_visible = true;
        self.preview_visible = false;
        self.plain_text_preview = false;
        PickerAction::FocusChanged(self.focused)
    }

    /// 关闭快速选择器并清除预览状态
    ///
    /// @return 关闭动作
    pub fn close(&mut self) -> PickerAction {
        self.preview_visible = false;
        PickerAction::Close
    }

    /// 应用一页搜索结果
    ///
    /// @param page 应用服务返回的搜索页
    pub fn apply_search_page(&mut self, page: &SearchPage) {
        self.results = page.items.clone();
        if self.results.is_empty() {
            self.focused = FocusTarget::Search;
        } else if let FocusTarget::Result(index) = self.focused {
            self.focused = FocusTarget::Result(index.min(self.results.len() - 1));
        }
        self.focus_visible = true;
    }

    /// 读取当前焦点
    ///
    /// @return 当前焦点目标
    pub fn focus(&self) -> FocusTarget {
        self.focused
    }

    /// 判断焦点是否可见
    ///
    /// @return `true` 表示焦点环应被绘制
    pub fn focus_is_visible(&self) -> bool {
        self.focus_visible
    }

    /// 处理键盘输入
    ///
    /// @param key 键盘输入
    /// @return 需要更新界面或提交服务的动作
    pub fn handle_key(&mut self, key: KeyInput) -> PickerAction {
        match key {
            KeyInput::ArrowDown => self.move_selection(1),
            KeyInput::ArrowUp => self.move_selection(-1),
            KeyInput::ArrowLeft | KeyInput::ArrowRight => PickerAction::Noop,
            KeyInput::Enter => self.select(PasteMode::Default),
            KeyInput::ShiftEnter => self.select(PasteMode::PlainText),
            KeyInput::Space => {
                if matches!(self.focused, FocusTarget::Result(_)) {
                    self.preview_visible = true;
                    self.plain_text_preview = false;
                    self.focused = FocusTarget::Preview;
                }
                PickerAction::Noop
            }
            KeyInput::ShiftSpace => {
                if matches!(self.focused, FocusTarget::Result(_)) {
                    self.preview_visible = true;
                    self.plain_text_preview = true;
                    self.focused = FocusTarget::Preview;
                }
                PickerAction::Noop
            }
            KeyInput::Escape => self.close(),
            KeyInput::TogglePinned => self.toggle_pinned(),
            KeyInput::Delete => self.delete(),
            KeyInput::Tab => self.cycle_focus(1),
            KeyInput::ShiftTab => self.cycle_focus(-1),
        }
    }

    /// 处理鼠标输入
    ///
    /// @param pointer 鼠标输入
    /// @return 需要更新界面或提交服务的动作
    pub fn handle_pointer(&mut self, pointer: PointerInput) -> PickerAction {
        match pointer {
            PointerInput::SearchClicked => {
                self.focused = FocusTarget::Search;
                self.focus_visible = true;
                PickerAction::FocusChanged(self.focused)
            }
            PointerInput::SelectResult { index } => {
                self.focus_result(index);
                self.select(PasteMode::Default)
            }
            PointerInput::TogglePinned { index } => {
                self.focus_result(index);
                self.toggle_pinned()
            }
            PointerInput::DeleteResult { index } => {
                self.focus_result(index);
                self.delete()
            }
            PointerInput::ToggleSelection { .. }
            | PointerInput::DeleteSelected
            | PointerInput::IgnoreSource { .. } => PickerAction::Noop,
            PointerInput::CloseClicked => self.close(),
        }
    }

    /// 为历史条目生成屏幕阅读器语义名称
    ///
    /// @param index 结果索引
    /// @param localizer 本地化文本访问器
    /// @return 语义节点，不存在该索引时返回 `None`
    pub fn semantic_name_for_result_with(
        &self,
        index: usize,
        localizer: Localizer,
    ) -> Option<SemanticNode> {
        let record = self.results.get(index)?;
        let kind = match record.kind {
            ClipKind::Text => StringKey::TextItem,
            ClipKind::Html => StringKey::HtmlItem,
            ClipKind::Image => StringKey::ImageItem,
            ClipKind::FileUri => StringKey::FileItem,
        };
        let source = record
            .source_app
            .as_ref()
            .and_then(|value| value.display_name.as_deref())
            .or_else(|| {
                record
                    .source_app
                    .as_ref()
                    .map(|value| value.process_name.as_str())
            })
            .unwrap_or_else(|| localizer.text(StringKey::UnknownSource));
        let preview = truncate_summary(&record.preview, 120);
        Some(SemanticNode {
            name: format!("{}: {}", localizer.text(kind), preview),
            description: format!(
                "{}；{}：{}",
                localizer.text(kind),
                localizer.text(StringKey::Source),
                source
            ),
        })
    }

    /// 使用默认语言为历史条目生成屏幕阅读器语义名称
    ///
    /// @param index 结果索引
    /// @return 语义节点，不存在该索引时返回 `None`
    pub fn semantic_name_for_result(&self, index: usize) -> Option<SemanticNode> {
        self.semantic_name_for_result_with(index, Localizer::new(Locale::ZhCn))
    }

    /// 为焦点目标生成屏幕阅读器语义名称
    ///
    /// @param target 焦点目标
    /// @param localizer 本地化文本访问器
    /// @return 语义节点
    pub fn semantic_name_for_target(
        &self,
        target: FocusTarget,
        localizer: Localizer,
    ) -> SemanticNode {
        match target {
            FocusTarget::Search => SemanticNode {
                name: localizer.text(StringKey::SearchPlaceholder).into(),
                description: localizer.text(StringKey::HistoryList).into(),
            },
            FocusTarget::Preview => SemanticNode {
                name: localizer.text(StringKey::Preview).into(),
                description: localizer.text(StringKey::HistoryList).into(),
            },
            FocusTarget::Result(index) => self
                .semantic_name_for_result_with(index, localizer)
                .unwrap_or_else(|| SemanticNode {
                    name: localizer.text(StringKey::HistoryList).into(),
                    description: String::new(),
                }),
        }
    }

    /// 移动结果焦点
    ///
    /// @param delta 移动步数
    /// @return 焦点变化动作
    fn move_selection(&mut self, delta: isize) -> PickerAction {
        if self.results.is_empty() {
            self.focused = FocusTarget::Search;
            return PickerAction::FocusChanged(self.focused);
        }
        let current = match self.focused {
            FocusTarget::Result(index) => index as isize,
            _ => -1,
        };
        let next = (current + delta).clamp(0, self.results.len() as isize - 1) as usize;
        self.focus_result(next);
        PickerAction::FocusChanged(self.focused)
    }

    /// 在搜索框、结果和预览之间循环焦点
    ///
    /// @param delta 循环方向
    /// @return 焦点变化动作
    fn cycle_focus(&mut self, delta: isize) -> PickerAction {
        let count = self.results.len() + 1;
        let current = match self.focused {
            FocusTarget::Search => 0,
            FocusTarget::Result(index) => index + 1,
            FocusTarget::Preview => count,
        } as isize;
        let next = (current + delta).rem_euclid(count as isize) as usize;
        self.focused = if next == 0 {
            FocusTarget::Search
        } else {
            FocusTarget::Result(next - 1)
        };
        self.focus_visible = true;
        PickerAction::FocusChanged(self.focused)
    }

    /// 将焦点设置到指定结果
    ///
    /// @param index 结果索引
    fn focus_result(&mut self, index: usize) {
        if let Some(last) = self.results.len().checked_sub(1) {
            self.focused = FocusTarget::Result(index.min(last));
            self.focus_visible = true;
        }
    }

    /// 为当前结果生成选择动作
    ///
    /// @param mode 剪切板写回模式
    /// @return 选择动作或空动作
    fn select(&self, mode: PasteMode) -> PickerAction {
        match self.focused {
            FocusTarget::Result(index) => self
                .results
                .get(index)
                .map(|record| PickerAction::Select {
                    id: record.id,
                    mode,
                })
                .unwrap_or(PickerAction::Noop),
            _ => PickerAction::Noop,
        }
    }

    /// 为当前结果生成固定动作
    ///
    /// @return 固定动作或空动作
    fn toggle_pinned(&self) -> PickerAction {
        match self.focused {
            FocusTarget::Result(index) => self
                .results
                .get(index)
                .map(|record| PickerAction::TogglePinned { id: record.id })
                .unwrap_or(PickerAction::Noop),
            _ => PickerAction::Noop,
        }
    }

    /// 为当前结果生成删除动作
    ///
    /// @return 删除动作或空动作
    fn delete(&self) -> PickerAction {
        match self.focused {
            FocusTarget::Result(index) => self
                .results
                .get(index)
                .map(|record| PickerAction::Delete { id: record.id })
                .unwrap_or(PickerAction::Noop),
            _ => PickerAction::Noop,
        }
    }
}

/// GPUI 壳所需的无平台 UI 状态
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiState {
    /// 用户选择的主题模式
    pub theme_mode: ThemeMode,
    /// 当前系统配色快照
    pub system_scheme: ColorScheme,
    /// 已解析的视觉令牌
    pub tokens: VisualTokens,
    /// 动效策略
    pub motion: MotionPolicy,
    /// 当前界面语言
    pub locale: Locale,
    /// 快速选择器状态
    pub picker: QuickPickerState,
    /// 最近一次需要用户注意的操作状态
    pub status_message: Option<String>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::System,
            system_scheme: ColorScheme::Light,
            tokens: VisualTokens::for_scheme(ColorScheme::Light),
            motion: MotionPolicy::new(false),
            locale: Locale::ZhCn,
            picker: QuickPickerState::default(),
            status_message: None,
        }
    }
}

impl UiState {
    /// 更新快速选择器搜索框文本
    ///
    /// @param text 新的搜索文本
    pub fn set_search_text(&mut self, text: impl Into<String>) {
        self.picker.set_search_text(text);
    }

    /// 设置主题模式
    ///
    /// @param mode 用户选择的主题模式
    pub fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.theme_mode = mode;
        self.tokens = VisualTokens::for_scheme(mode.resolve(self.system_scheme));
    }

    /// 更新系统配色快照
    ///
    /// @param scheme 系统配色
    pub fn set_system_scheme(&mut self, scheme: ColorScheme) {
        self.system_scheme = scheme;
        self.tokens = VisualTokens::for_scheme(self.theme_mode.resolve(scheme));
    }

    /// 设置减少动效模式
    ///
    /// @param enabled 是否减少动效
    pub fn set_reduced_motion(&mut self, enabled: bool) {
        self.motion = MotionPolicy::new(enabled);
    }

    /// 设置界面语言
    ///
    /// @param locale 用户选择的语言
    pub fn set_locale(&mut self, locale: Locale) {
        self.locale = locale;
    }

    /// 获取当前本地化文本访问器
    ///
    /// @return 本地化文本访问器
    pub fn localizer(&self) -> Localizer {
        Localizer::new(self.locale)
    }

    /// 打开快速选择器
    ///
    /// @return 焦点变化动作
    pub fn open_picker(&mut self) -> PickerAction {
        self.picker.open()
    }

    /// 关闭快速选择器
    ///
    /// @return 关闭动作
    pub fn close_picker(&mut self) -> PickerAction {
        self.picker.close()
    }

    /// 处理键盘输入
    ///
    /// @param key 键盘输入
    /// @return 交互动作
    pub fn handle_key(&mut self, key: KeyInput) -> PickerAction {
        self.picker.handle_key(key)
    }

    /// 处理鼠标输入
    ///
    /// @param pointer 鼠标输入
    /// @return 交互动作
    pub fn handle_pointer(&mut self, pointer: PointerInput) -> PickerAction {
        self.picker.handle_pointer(pointer)
    }

    /// 读取焦点目标
    ///
    /// @return 当前焦点目标
    pub fn focus(&self) -> FocusTarget {
        self.picker.focus()
    }

    /// 判断焦点是否可见
    ///
    /// @return `true` 表示焦点环可见
    pub fn focus_is_visible(&self) -> bool {
        self.picker.focus_is_visible()
    }

    /// 为结果生成屏幕阅读器语义名称
    ///
    /// @param index 结果索引
    /// @return 语义节点，不存在该索引时返回 `None`
    pub fn semantic_name_for_result(&self, index: usize) -> Option<SemanticNode> {
        self.picker
            .semantic_name_for_result_with(index, self.localizer())
    }

    /// 返回搜索框、历史列表和当前结果的屏幕阅读器语义节点
    ///
    /// @return 按界面阅读顺序排列的语义节点
    pub fn semantic_nodes(&self) -> Vec<SemanticNode> {
        let localizer = self.localizer();
        let mut nodes = vec![SemanticNode {
            name: localizer.text(StringKey::SearchPlaceholder).into(),
            description: localizer.text(StringKey::HistoryList).into(),
        }];
        nodes.extend(
            (0..self.picker.results.len()).filter_map(|index| self.semantic_name_for_result(index)),
        );
        nodes
    }

    /// 应用服务事件同步到 UI 状态
    ///
    /// @param event 应用服务事件
    pub fn apply_event(&mut self, event: &UiEvent) {
        match event {
            UiEvent::SearchPage(page) => self.picker.apply_search_page(page),
            UiEvent::ClipboardAdded(record) => {
                if self.picker.search_text.is_empty() {
                    upsert_recent_record(&mut self.picker.results, record);
                }
            }
            UiEvent::ClipboardDeleted { id } => {
                self.picker.results.retain(|record| record.id != *id);
                if self.picker.results.is_empty() {
                    self.picker.focused = FocusTarget::Search;
                }
            }
            UiEvent::ClipboardUpdated(record) => {
                if self.picker.search_text.is_empty() {
                    upsert_recent_record(&mut self.picker.results, record);
                } else if let Some(existing) = self
                    .picker
                    .results
                    .iter_mut()
                    .find(|item| item.id == record.id)
                {
                    *existing = record.clone();
                }
            }
            UiEvent::ClipboardWriteCompleted { .. } => {
                self.status_message = Some(match self.locale {
                    Locale::ZhCn => "剪切板已写回".into(),
                    Locale::EnUs => "Clipboard updated".into(),
                });
            }
            UiEvent::PasteCompleted { .. } => {
                self.status_message = Some(match self.locale {
                    Locale::ZhCn => "已自动粘贴".into(),
                    Locale::EnUs => "Pasted automatically".into(),
                });
            }
            UiEvent::PasteFailed { reason, .. } => {
                self.status_message = Some(match self.locale {
                    Locale::ZhCn => format!("剪切板已写回，自动粘贴失败：{reason}"),
                    Locale::EnUs => format!("Clipboard updated; automatic paste failed: {reason}"),
                });
            }
            UiEvent::Error { message, .. } => self.status_message = Some(message.clone()),
            _ => {}
        }
    }
}

/// 将最新历史条目插入列表首位并移除旧副本
///
/// @param records 待更新的历史条目列表
/// @param record 最新历史条目
fn upsert_recent_record(records: &mut Vec<ClipRecord>, record: &ClipRecord) {
    records.retain(|item| item.id != record.id);
    records.insert(0, record.clone());
}

/// 截断屏幕阅读器摘要，避免超长正文阻塞导航
///
/// @param value 原始摘要
/// @param limit 最大字符数
/// @return 截断后的摘要
fn truncate_summary(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let summary: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{summary}…")
    } else {
        summary
    }
}
