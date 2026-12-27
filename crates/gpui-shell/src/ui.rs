use clipboard_domain::{
    ClipKind, ClipRecord, ErrorCode, PasteFailureReason, PasteMode, PinnedFilter, SearchPage,
    SensitiveState, UiEvent,
};
use lumaclip_application::update::{UpdateErrorCode, UpdateState};
use lumaclip_application::{
    CapabilityUnavailableReason, ClipboardRepresentation, ClipboardRepresentations,
};
use std::cmp::Ordering;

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
    /// 当前内容类型筛选（`None` 表示全部）
    pub kind_filter: Option<ClipKind>,
    /// 当前固定状态筛选
    pub pinned_filter: PinnedFilter,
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

    /// 设置内容类型筛选条件
    ///
    /// @param kind 目标内容类型，`None` 表示全部类型
    /// @return 更新后的内容类型筛选
    pub fn set_kind_filter(&mut self, kind: Option<ClipKind>) -> Option<ClipKind> {
        self.kind_filter = kind;
        self.kind_filter
    }

    /// 设置固定状态筛选条件
    ///
    /// @param filter 目标固定状态筛选
    /// @return 更新后的固定状态筛选
    pub fn set_pinned_filter(&mut self, filter: PinnedFilter) -> PinnedFilter {
        self.pinned_filter = filter;
        self.pinned_filter
    }

    /// 重置搜索文本与全部筛选条件为默认状态
    pub fn reset_filters(&mut self) {
        self.search_text.clear();
        self.kind_filter = None;
        self.pinned_filter = PinnedFilter::All;
    }

    /// 判断当前是否启用了内容类型或固定状态筛选
    ///
    /// @return 任一筛选非默认值时返回 `true`
    pub fn has_active_filters(&self) -> bool {
        self.kind_filter.is_some() || self.pinned_filter != PinnedFilter::All
    }

    /// 判断记录是否满足当前内容类型与固定状态筛选条件
    ///
    /// @param record 待检查的历史记录
    /// @return 满足全部已启用筛选条件时返回 `true`
    pub fn matches_filters(&self, record: &ClipRecord) -> bool {
        self.kind_filter.is_none_or(|kind| record.kind == kind)
            && self.pinned_filter.matches(record.pinned)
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
                if self.search_text.is_empty() && self.matches_filters(record) {
                    upsert_recent_record(&mut self.results, record);
                }
            }
            UiEvent::ClipboardRestored(record) | UiEvent::ClipboardUpdated(record) => {
                if self.search_text.is_empty() {
                    if self.matches_filters(record) {
                        upsert_recent_record(&mut self.results, record);
                    } else {
                        self.results.retain(|item| item.id != record.id);
                        self.selected_ids.retain(|value| *value != record.id);
                    }
                } else if let Some(index) =
                    self.results.iter().position(|item| item.id == record.id)
                {
                    if self.matches_filters(record) {
                        self.results[index] = record.clone();
                    } else {
                        self.results.remove(index);
                        self.selected_ids.retain(|value| *value != record.id);
                    }
                }
            }
            UiEvent::ClipboardDeleted { id } => {
                self.results.retain(|record| record.id != *id);
                self.selected_ids.retain(|value| value != id);
            }
            _ => {}
        }
    }
}

/// 搜索输入框的平台无关编辑状态
///
/// 该状态使用字节偏移保存内容，并在与 GPUI 交互时转换为 UTF-16 范围，
/// 以统一处理光标、选区、IME 组合文本与 Unicode 边界
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[cfg(any(feature = "native-gpui", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SearchInputState {
    /// 当前搜索文本
    content: String,
    /// 当前选区，保存为字符边界的 UTF-8 字节范围
    selection: std::ops::Range<usize>,
    /// 选区方向是否反向
    selection_reversed: bool,
    /// 当前 IME 组合文本范围，保存为 UTF-8 字节范围
    marked: Option<std::ops::Range<usize>>,
}

/// 将 UTF-16 偏移安全转换为 UTF-8 字节偏移
///
/// 偏移越界时夹紧到文本末尾，落在代理项中间时回退到所属字符起始位置
///
/// @param text 要转换的文本
/// @param offset_utf16 UTF-16 偏移
/// @return 位于 UTF-8 字符边界上的字节偏移
#[cfg(any(feature = "native-gpui", test))]
fn utf16_to_byte_offset(text: &str, offset_utf16: usize) -> usize {
    let mut utf16_offset = 0;
    for (byte_offset, character) in text.char_indices() {
        if utf16_offset >= offset_utf16 {
            return byte_offset;
        }
        let next_utf16_offset = utf16_offset + character.len_utf16();
        if offset_utf16 < next_utf16_offset {
            return byte_offset;
        }
        utf16_offset = next_utf16_offset;
    }
    text.len()
}

/// 将 UTF-8 字节偏移安全转换为 UTF-16 偏移
///
/// 非字符边界或越界偏移会先夹紧到合法字符边界
///
/// @param text 要转换的文本
/// @param offset_byte UTF-8 字节偏移
/// @return 对应的 UTF-16 偏移
#[cfg(any(feature = "native-gpui", test))]
fn byte_to_utf16_offset(text: &str, offset_byte: usize) -> usize {
    let mut offset_byte = offset_byte.min(text.len());
    while !text.is_char_boundary(offset_byte) {
        offset_byte -= 1;
    }
    text[..offset_byte].encode_utf16().count()
}

/// 将 UTF-16 范围规范化为有效的字节范围和 UTF-16 范围
///
/// @param text 范围所属文本
/// @param range_utf16 原始 UTF-16 范围
/// @return 不跨越字符边界的字节范围与对应的 UTF-16 范围
#[cfg(any(feature = "native-gpui", test))]
fn normalize_utf16_range(
    text: &str,
    range_utf16: &std::ops::Range<usize>,
) -> (std::ops::Range<usize>, std::ops::Range<usize>) {
    let (start, end) = if range_utf16.start <= range_utf16.end {
        (range_utf16.start, range_utf16.end)
    } else {
        (range_utf16.end, range_utf16.start)
    };
    let start_byte = utf16_to_byte_offset(text, start);
    let end_byte = utf16_to_byte_offset(text, end);
    (
        start_byte..end_byte,
        byte_to_utf16_offset(text, start_byte)..byte_to_utf16_offset(text, end_byte),
    )
}

#[cfg(any(feature = "native-gpui", test))]
impl SearchInputState {
    /// 创建以文本末尾为初始光标的搜索输入状态
    ///
    /// @param content 初始搜索文本
    /// @return 搜索输入状态
    pub(crate) fn new(content: impl Into<String>) -> Self {
        let content = content.into();
        let cursor = content.len();
        Self {
            content,
            selection: cursor..cursor,
            selection_reversed: false,
            marked: None,
        }
    }

    /// 返回当前搜索文本
    ///
    /// @return 当前搜索文本
    pub(crate) fn content(&self) -> &str {
        &self.content
    }

    /// 返回当前选区对应的 UTF-16 范围
    ///
    /// @return 选区范围
    pub(crate) fn selected_range_utf16(&self) -> std::ops::Range<usize> {
        byte_to_utf16_offset(&self.content, self.selection.start)
            ..byte_to_utf16_offset(&self.content, self.selection.end)
    }

    /// 返回当前选区方向是否反向
    ///
    /// @return 光标位于选区起点时返回 `true`
    #[cfg(feature = "native-gpui")]
    pub(crate) fn selection_reversed(&self) -> bool {
        self.selection_reversed
    }

    /// 返回当前组合文本对应的 UTF-16 范围
    ///
    /// @return 存在 IME 组合文本时返回组合范围
    pub(crate) fn marked_range_utf16(&self) -> Option<std::ops::Range<usize>> {
        self.marked.as_ref().map(|range| {
            byte_to_utf16_offset(&self.content, range.start)
                ..byte_to_utf16_offset(&self.content, range.end)
        })
    }

    /// 返回搜索文本按 UTF-16 编码计算的长度
    ///
    /// @return UTF-16 码元数量
    pub(crate) fn text_length_utf16(&self) -> usize {
        self.content.encode_utf16().count()
    }

    /// 读取 UTF-16 范围对应的文本及规范化后的实际范围
    ///
    /// @param range_utf16 请求读取的 UTF-16 范围
    /// @return 范围内的文本与避免拆分代理对的规范化 UTF-16 范围
    pub(crate) fn text_for_range_utf16(
        &self,
        range_utf16: std::ops::Range<usize>,
    ) -> (String, std::ops::Range<usize>) {
        let (byte_range, normalized_utf16) = normalize_utf16_range(&self.content, &range_utf16);
        (self.content[byte_range].to_owned(), normalized_utf16)
    }

    /// 设置 UTF-16 选区
    ///
    /// @param range_utf16 新的 UTF-16 选区范围
    pub(crate) fn set_selected_range_utf16(&mut self, range_utf16: std::ops::Range<usize>) {
        self.selection = normalize_utf16_range(&self.content, &range_utf16).0;
        self.selection_reversed = false;
    }

    /// 解析协议传入的替换范围
    ///
    /// 优先使用显式范围，其次使用当前组合范围，最后使用选区
    ///
    /// @param range_utf16 协议提供的 UTF-16 范围
    /// @return 当前文本中应替换的字节范围
    fn replacement_range(
        &self,
        range_utf16: Option<std::ops::Range<usize>>,
    ) -> std::ops::Range<usize> {
        match range_utf16 {
            Some(range) => normalize_utf16_range(&self.content, &range).0,
            None => self
                .marked
                .clone()
                .unwrap_or_else(|| self.selection.clone()),
        }
    }

    /// 替换选区或指定范围的文本并结束组合状态
    ///
    /// @param range_utf16 显式 UTF-16 替换范围，传入 `None` 时替换组合范围或选区
    /// @param new_text 替换后的文本
    pub(crate) fn replace_text_in_range(
        &mut self,
        range_utf16: Option<std::ops::Range<usize>>,
        new_text: &str,
    ) {
        let range = self.replacement_range(range_utf16);
        let mut next = String::with_capacity(self.content.len() - range.len() + new_text.len());
        next.push_str(&self.content[..range.start]);
        next.push_str(new_text);
        next.push_str(&self.content[range.end..]);
        self.content = next;
        let cursor = range.start + new_text.len();
        self.selection = cursor..cursor;
        self.selection_reversed = false;
        self.marked = None;
    }

    /// 替换文本并标记新的 IME 组合范围
    ///
    /// @param range_utf16 显式 UTF-16 替换范围，传入 `None` 时替换组合范围或选区
    /// @param new_text 新的组合文本
    /// @param new_selected_range_utf16 相对于新组合文本的 UTF-16 选区
    pub(crate) fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<std::ops::Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<std::ops::Range<usize>>,
    ) {
        let range = self.replacement_range(range_utf16);
        let mut next = String::with_capacity(self.content.len() - range.len() + new_text.len());
        next.push_str(&self.content[..range.start]);
        next.push_str(new_text);
        next.push_str(&self.content[range.end..]);
        self.content = next;
        let inserted = range.start..range.start + new_text.len();
        self.marked = (!new_text.is_empty()).then_some(inserted.clone());
        let inserted_len_utf16 = new_text.encode_utf16().count();
        self.selection = new_selected_range_utf16
            .map(|selected| {
                let start_utf16 = selected.start.min(inserted_len_utf16);
                let end_utf16 = selected.end.min(inserted_len_utf16).max(start_utf16);
                range.start + utf16_to_byte_offset(new_text, start_utf16)
                    ..range.start + utf16_to_byte_offset(new_text, end_utf16)
            })
            .unwrap_or_else(|| inserted.end..inserted.end);
        self.selection_reversed = false;
    }

    /// 清除 IME 组合标记但保留当前组合文本
    ///
    /// 该行为对应平台原生的 `unmarkText` 协议
    ///
    /// @return 存在组合文本并已清除标记时返回 `true`
    pub(crate) fn unmark_text(&mut self) -> bool {
        self.marked.take().is_some()
    }

    /// 取消 IME 组合并移除尚未提交的组合文本
    ///
    /// @return 移除组合文本时返回 `true`
    pub(crate) fn cancel_composition(&mut self) -> bool {
        let Some(range) = self.marked.take() else {
            return false;
        };
        self.content.replace_range(range.clone(), "");
        self.selection = range.start..range.start;
        self.selection_reversed = false;
        true
    }

    /// 结束键盘编辑并清除尚未提交的 IME 组合标记
    ///
    /// 已出现的组合文本保留在搜索内容中，焦点离开搜索框后不会继续被平台视为组合状态
    ///
    /// @return 清除组合标记时返回 `true`
    pub(crate) fn finish_keyboard_editing(&mut self) -> bool {
        self.selection_reversed = false;
        self.unmark_text()
    }

    /// 向左移动光标或把选区折叠到起点
    pub(crate) fn move_cursor_left(&mut self) {
        self.finish_keyboard_editing();
        let target = if self.selection.is_empty() {
            self.previous_char_boundary(self.selection.start)
        } else {
            self.selection.start
        };
        self.selection = target..target;
    }

    /// 向右移动光标或把选区折叠到终点
    pub(crate) fn move_cursor_right(&mut self) {
        self.finish_keyboard_editing();
        let target = if self.selection.is_empty() {
            self.next_char_boundary(self.selection.end)
        } else {
            self.selection.end
        };
        self.selection = target..target;
    }

    /// 删除当前选区或光标前一个 Unicode 标量
    ///
    /// @return 发生删除时返回 `true`
    pub(crate) fn delete_backward(&mut self) -> bool {
        if self.cancel_composition() {
            return true;
        }
        let range = if self.selection.is_empty() {
            let start = self.previous_char_boundary(self.selection.start);
            start..self.selection.start
        } else {
            self.selection.clone()
        };
        self.remove_range(range)
    }

    /// 删除当前选区或光标后一个 Unicode 标量
    ///
    /// @return 发生删除时返回 `true`
    pub(crate) fn delete_forward(&mut self) -> bool {
        if self.cancel_composition() {
            return true;
        }
        let range = if self.selection.is_empty() {
            self.selection.start..self.next_char_boundary(self.selection.end)
        } else {
            self.selection.clone()
        };
        self.remove_range(range)
    }

    /// 返回指定字节位置前一个字符边界的字节偏移
    ///
    /// @param byte_offset 当前字符边界上的字节偏移
    /// @return 前一个字符边界的字节偏移
    fn previous_char_boundary(&self, byte_offset: usize) -> usize {
        let byte_offset = byte_offset.min(self.content.len());
        self.content[..byte_offset]
            .chars()
            .next_back()
            .map(|character| byte_offset - character.len_utf8())
            .unwrap_or(0)
    }

    /// 返回指定字节位置后一个字符边界的字节偏移
    ///
    /// @param byte_offset 当前字符边界上的字节偏移
    /// @return 后一个字符边界的字节偏移
    fn next_char_boundary(&self, byte_offset: usize) -> usize {
        let byte_offset = byte_offset.min(self.content.len());
        self.content[byte_offset..]
            .chars()
            .next()
            .map(|character| byte_offset + character.len_utf8())
            .unwrap_or(self.content.len())
    }

    /// 删除指定字节范围并把光标放到删除起点
    ///
    /// @param range 待删除的字节范围
    /// @return 范围非空且发生删除时返回 `true`
    fn remove_range(&mut self, range: std::ops::Range<usize>) -> bool {
        if range.is_empty() {
            return false;
        }
        self.content.replace_range(range.clone(), "");
        self.selection = range.start..range.start;
        self.selection_reversed = false;
        self.marked = None;
        true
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
    /// 产品名称，中文界面呈现为“流光剪”，英文界面呈现为“Luma Clip”
    AppName,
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
    /// 撤销最近一次删除
    UndoDelete,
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
    /// 从托盘打开历史
    OpenHistory,
    /// 从托盘打开 Library
    OpenLibrary,
    /// 从托盘退出应用
    Quit,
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
    /// 锁定快速选择器
    LockPicker,
    /// 解锁快速选择器
    UnlockPicker,
    /// 快速选择器已锁定
    PickerLocked,
    /// 快速选择器未锁定
    PickerUnlocked,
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
    /// 设置页的全局快捷键字段
    Hotkey,
    /// 配置全局快捷键操作
    ConfigureHotkey,
    /// 录入全局快捷键提示
    HotkeyPrompt,
    /// 全局快捷键更新成功提示
    HotkeyUpdated,
    /// 历史条目类型字段
    TypeField,
    /// 历史条目安全摘要字段
    SummaryField,
    /// 复制时间字段
    CopiedAt,
    /// 未知复制时间
    UnknownTime,
    /// 历史条目格式数量模板
    RepresentationCount,
    /// 历史条目大小字段
    SizeField,
    /// 隐私状态字段
    PrivacyStatus,
    /// 普通内容隐私状态
    PrivacyNormal,
    /// 敏感内容未保存状态
    PrivacyExcluded,
    /// 待复核隐私状态
    PrivacyPendingReview,
    /// 敏感内容隐藏摘要
    SensitiveSummaryHidden,
    /// 快速选择器结果数量模板
    ResultCount,
    /// Library 历史数量模板
    HistoryCount,
    /// 能力可用状态
    CapabilityAvailable,
    /// 剪切板能力名称
    CapabilityClipboard,
    /// 全局快捷键能力名称
    CapabilityGlobalHotkey,
    /// 自动粘贴能力名称
    CapabilityAutoPaste,
    /// 前台窗口恢复能力名称
    CapabilityForegroundWindow,
    /// 历史恢复提示模板
    HistoryRecoveryNotice,
    /// 历史不可用提示模板
    HistoryUnavailableNotice,
    /// 历史保留清理失败提示模板
    RetentionCleanupNotice,
    /// 启动期主存储损坏恢复提示模板
    StartupHistoryRecoveredNotice,
    /// 启动期主存储读取失败提示模板
    StartupHistoryReadFailedNotice,
    /// 全局快捷键冲突提示模板
    HotkeyConflictNotice,
    /// 全局快捷键不可用提示模板
    HotkeyUnavailableNotice,
    /// 未知命令提示
    UnknownCommandNotice,
    /// 剪切板写回完成状态
    ClipboardUpdatedStatus,
    /// 自动粘贴命令发送状态
    PasteCompletedStatus,
    /// 自动粘贴失败状态模板
    PasteFailedStatus,
    /// 删除后可撤销状态模板
    DeleteUndoAvailableStatus,
    /// 已恢复删除条目状态模板
    DeleteUndoCompletedStatus,
    /// 没有可撤销删除状态
    DeleteUndoUnavailableStatus,
    /// 设置降级默认提示
    SettingsDegradationFallback,
    /// 缩略图降级提示
    ThumbnailDegradedNotice,
    /// 错误提示：自动粘贴失败
    ErrorAutoPasteFailed,
    /// 错误提示：自动粘贴后端不可用
    ErrorAutoPasteUnavailable,
    /// 错误提示：禁止阻塞平台调用
    ErrorBlockingPathForbidden,
    /// 错误提示：采集存储队列已满
    ErrorCaptureActorCaptureQueueFull,
    /// 错误提示：采集存储输入通道已关闭
    ErrorCaptureActorInputChannelClosed,
    /// 错误提示：不支持剪切板采集
    ErrorCaptureUnsupported,
    /// 错误提示：清空全部历史需要确认
    ErrorClearAllConfirmationRequired,
    /// 错误提示：未找到剪切板条目
    ErrorClipNotFound,
    /// 错误提示：剪切板监听不可用
    ErrorClipboardChangeMonitorUnavailable,
    /// 错误提示：读取期间剪切板变化
    ErrorClipboardChangedDuringRead,
    /// 错误提示：剪切板无可读内容
    ErrorClipboardIdle,
    /// 错误提示：读取剪切板失败
    ErrorClipboardReadFailed,
    /// 错误提示：剪切板对象超过大小限制
    ErrorClipboardSizeLimitExceeded,
    /// 错误提示：剪切板能力不可用
    ErrorClipboardUnavailable,
    /// 错误提示：剪切板写入失败
    ErrorClipboardWriteFailed,
    /// 错误提示：剪切板写入协议违例
    ErrorClipboardWriteProtocolViolation,
    /// 错误提示：无法写入剪切板
    ErrorClipboardWriteUnavailable,
    /// 错误提示：无法记录原前台窗口
    ErrorForegroundCaptureFailed,
    /// 错误提示：无法恢复原前台窗口
    ErrorForegroundRestoreFailed,
    /// 错误提示：前台窗口后端不可用
    ErrorForegroundUnavailable,
    /// 错误提示：历史无法解析
    ErrorHistoryDecodeFailed,
    /// 错误提示：删除历史失败
    ErrorHistoryDeleteFailed,
    /// 错误提示：历史镜像写入取消
    ErrorHistoryMirrorAborted,
    /// 错误提示：打开历史失败
    ErrorHistoryOpenFailed,
    /// 错误提示：读取历史失败
    ErrorHistoryReadFailed,
    /// 错误提示：历史已从恢复副本加载
    ErrorHistoryRecovered,
    /// 错误提示：搜索历史失败
    ErrorHistorySearchFailed,
    /// 错误提示：历史不可用
    ErrorHistoryUnavailable,
    /// 错误提示：保存历史失败
    ErrorHistoryWriteFailed,
    /// 错误提示：全局快捷键冲突
    ErrorHotkeyConflict,
    /// 错误提示：全局快捷键无效
    ErrorHotkeyInvalid,
    /// 错误提示：全局快捷键注册失败
    ErrorHotkeyRegistrationFailed,
    /// 错误提示：全局快捷键不可用
    ErrorHotkeyUnavailable,
    /// 错误提示：无法读取 macOS 剪切板
    ErrorMacosClipboardReadFailed,
    /// 错误提示：更新最近使用时间失败
    ErrorMarkUsedFailed,
    /// 错误提示：原生剪切板不可用
    ErrorNativeClipboardUnavailable,
    /// 错误提示：原生粘贴板不可用
    ErrorNativePasteboardUnavailable,
    /// 错误提示：平台命令失败
    ErrorPlatformCommandFailed,
    /// 错误提示：平台命令超时
    ErrorPlatformCommandTimeout,
    /// 错误提示：无纯文本回退
    ErrorPlainTextUnavailable,
    /// 错误提示：富文本被拒绝
    ErrorRichRejected,
    /// 错误提示：设置文件损坏
    ErrorSettingsCorrupt,
    /// 错误提示：设置文件读取失败
    ErrorSettingsReadFailed,
    /// 错误提示：设置文件版本不受支持
    ErrorSettingsVersionUnsupported,
    /// 错误提示：设置文件保存失败
    ErrorSettingsWriteFailed,
    /// 错误提示：来源应用标识无效
    ErrorSourceAppInvalid,
    /// 错误提示：不支持忽略来源应用
    ErrorSourceIgnoreUnsupported,
    /// 错误提示：启动期降级
    ErrorStartupDegraded,
    /// 错误提示：缩略图降级
    ErrorThumbnailDegraded,
    /// 错误提示：缩略图生成不可用
    ErrorThumbnailGenerationUnavailable,
    /// 错误提示：缩略图队列已满
    ErrorThumbnailQueueFull,
    /// 错误提示：无法调度缩略图
    ErrorThumbnailScheduleFailed,
    /// 错误提示：平台不支持操作
    ErrorUnsupported,
    /// 错误提示：Wayland 快捷键事件流不可用
    ErrorWaylandPortalEventStream,
    /// 错误提示：原前台窗口已不存在
    ErrorWindowGone,
    /// 错误提示：未知操作失败
    ErrorUnknown,
    /// 自动粘贴失败原因：需要辅助功能权限
    PasteFailureAccessibilityRequired,
    /// 自动粘贴失败原因：权限不足
    PasteFailurePermissionDenied,
    /// 自动粘贴失败原因：自动化能力不可用
    PasteFailureAutomationUnavailable,
    /// 自动粘贴失败原因：无原前台目标
    PasteFailureForegroundTargetMissing,
    /// 自动粘贴失败原因：原前台窗口已关闭
    PasteFailureForegroundWindowGone,
    /// 自动粘贴失败原因：无法恢复原前台窗口
    PasteFailureForegroundRestoreFailed,
    /// 自动粘贴失败原因：前台窗口恢复不可用
    PasteFailureForegroundUnavailable,
    /// 自动粘贴失败原因：Wayland 不保证自动粘贴
    PasteFailureWaylandUnsupported,
    /// 自动粘贴失败原因：自动粘贴后端不可用
    PasteFailureAutoPasteUnavailable,
    /// 自动粘贴失败原因：自动粘贴命令失败
    PasteFailureAutoPasteFailed,
    /// 自动粘贴失败原因：未知原因
    PasteFailureUnknown,
    /// 筛选器“全部”选项
    FilterAll,
    /// 内容类型筛选标签
    FilterKindLabel,
    /// 固定状态筛选标签
    FilterPinnedLabel,
    /// 仅固定条目筛选选项
    FilterPinnedOnly,
    /// 仅非固定条目筛选选项
    FilterUnpinnedOnly,
    /// 一键重置搜索与筛选按钮
    ResetFilters,
    /// 设置页标题：已忽略来源应用
    IgnoredSourceApps,
    /// 设置页空状态：暂无已忽略的来源应用
    IgnoredSourceAppsEmpty,
    /// 设置页输入框提示：输入来源应用名称或路径
    IgnoredSourceAppPlaceholder,
    /// 设置页操作：添加已忽略来源应用
    AddIgnoredSourceApp,
    /// 设置页操作：取消忽略来源应用
    UnignoreSourceApp,
    /// 设置页提示：开始输入要忽略的来源应用
    IgnoredSourceAppInputPrompt,
    /// 在线更新分组标题
    Updates,
    /// 当前版本模板
    CurrentVersion,
    /// 检查更新按钮与托盘项
    CheckForUpdates,
    /// 下载并更新按钮
    DownloadAndUpdate,
    /// 启动时自动检查更新字段
    AutoCheckUpdates,
    /// 开启启动时自动检查更新
    EnableAutoCheckUpdates,
    /// 关闭启动时自动检查更新
    DisableAutoCheckUpdates,
    /// 更新状态：尚未检查
    UpdateIdle,
    /// 更新状态：正在检查
    UpdateChecking,
    /// 更新状态：已是最新
    UpdateUpToDate,
    /// 更新状态：发现新版本模板
    UpdateAvailable,
    /// 更新状态：带总字节数的下载进度模板
    UpdateDownloadingProgress,
    /// 更新状态：未知总字节数的下载进度模板
    UpdateDownloadingBytes,
    /// 更新状态：正在校验
    UpdateVerifying,
    /// 更新状态：正在应用并重启
    UpdateApplying,
    /// 更新状态：失败模板
    UpdateFailedStatus,
    /// 更新提示：发布页面链接模板
    UpdateReleaseLinkHint,
    /// 更新提示：当前运行方式不支持原地替换
    UpdateUnsupportedInPlaceHint,
    /// 打开 GitHub Release 下载页面按钮
    OpenReleasePage,
    /// 复制 GitHub Release 链接按钮
    CopyReleaseLink,
    /// 已复制 Release 链接反馈提示
    ReleaseLinkCopied,
    /// 打开 Release 链接失败反馈提示
    ReleaseLinkOpenFailed,
    /// 更新错误：更新器未启用
    UpdateErrorDisabled,
    /// 更新错误：网络失败
    UpdateErrorNetworkFailed,
    /// 更新错误：响应格式无效
    UpdateErrorInvalidResponse,
    /// 更新错误：未使用 HTTPS
    UpdateErrorInsecureUrl,
    /// 更新错误：域名不在白名单
    UpdateErrorHostDisallowed,
    /// 更新错误：版本号无效
    UpdateErrorInvalidVersion,
    /// 更新错误：版本未严格递增
    UpdateErrorVersionNotNewer,
    /// 更新错误：缺少平台归档
    UpdateErrorAssetMissing,
    /// 更新错误：缺少校验文件
    UpdateErrorChecksumMissing,
    /// 更新错误：校验和不匹配
    UpdateErrorChecksumMismatch,
    /// 更新错误：下载失败
    UpdateErrorDownloadFailed,
    /// 更新错误：不支持原地替换
    UpdateErrorUnsupportedInstall,
    /// 更新错误：权限不足
    UpdateErrorPermissionDenied,
    /// 更新错误：解压或替换失败
    UpdateErrorApplyFailed,
    /// 更新错误：正忙
    UpdateErrorBusy,
    /// 更新错误：未知错误
    UpdateErrorUnknown,
    /// Wayland GlobalShortcuts 历史打开快捷键描述
    OpenHistoryShortcutDescription,
    /// 能力不可用原因：全局快捷键尚未注册
    CapabilityHotkeyNotRegistered,
    /// 能力不可用原因：全局快捷键冲突
    CapabilityHotkeyConflict,
    /// 能力不可用原因：全局快捷键不可用
    CapabilityHotkeyUnavailable,
    /// 能力不可用原因：平台未接入剪切板边界
    CapabilityClipboardBoundaryNotConnected,
    /// 能力不可用原因：平台未接入全局快捷键边界
    CapabilityGlobalHotkeyBoundaryNotConnected,
    /// 能力不可用原因：平台未接入自动粘贴边界
    CapabilityAutoPasteBoundaryNotConnected,
    /// 能力不可用原因：平台未接入前台窗口边界
    CapabilityForegroundWindowBoundaryNotConnected,
    /// 能力不可用原因：由宿主单独探测
    CapabilityHostProbedSeparately,
    /// 能力不可用原因：macOS 剪切板后台探测中
    CapabilityMacosClipboardProbing,
    /// 能力不可用原因：macOS 辅助功能后台探测中
    CapabilityMacosAccessibilityProbing,
    /// 能力不可用原因：macOS 自动粘贴后台探测中
    CapabilityMacosAutoPasteProbing,
    /// 能力不可用原因：macOS 来源应用后台探测中
    CapabilityMacosSourceAppProbing,
    /// 能力不可用原因：macOS 前台窗口后台探测中
    CapabilityMacosForegroundWindowProbing,
    /// 能力不可用原因：缺少 macOS Accessibility 权限
    CapabilityMacosAccessibilityRequired,
    /// 能力不可用原因：无法确认 macOS Accessibility 权限
    CapabilityMacosAccessibilityUnverifiable,
    /// 能力不可用原因：macOS Accessibility 状态不可用
    CapabilityMacosAccessibilityUnavailable,
    /// 能力不可用原因：NSPasteboard 不可用
    CapabilityMacosPasteboardUnavailable,
    /// 能力不可用原因：NSPasteboard 不可用仅保留纯文本写回
    CapabilityMacosPasteboardFallbackPlainTextOnly,
    /// 能力不可用原因：NSPasteboard 不可用且外部命令待探测
    CapabilityMacosPasteboardProbingInBackground,
    /// 能力不可用原因：缺少 macOS 剪切板边界
    CapabilityMacosNoClipboardBoundary,
    /// 能力不可用原因：自动粘贴需要 Accessibility 授权
    CapabilityMacosAutoPasteRequiresAccessibility,
    /// 能力不可用原因：缺少 osascript
    CapabilityMacosAutoPasteOsascriptUnavailable,
    /// 能力不可用原因：System Events 自动化不可用
    CapabilityMacosAutoPasteSystemEventsUnavailable,
    /// 能力不可用原因：macOS 自动化能力待后台探测
    CapabilityMacosAutoPasteProbingInBackground,
    /// 能力不可用原因：macOS 自动粘贴能力不可用
    CapabilityMacosAutoPasteUnavailable,
    /// 能力不可用原因：macOS 来源应用信息不可用
    CapabilityMacosSourceAppUnavailable,
    /// 能力不可用原因：NSWorkspace 未返回前台应用
    CapabilityMacosForegroundAppUnavailable,
    /// 能力不可用原因：macOS 剪切板 helper 不可用
    CapabilityMacosClipboardHelperUnavailable,
    /// 能力不可用原因：macOS 剪切板 helper 超时
    CapabilityMacosClipboardHelperTimedOut,
    /// 能力不可用原因：macOS 剪切板 helper 协议错误
    CapabilityMacosClipboardHelperProtocolError,
    /// 能力不可用原因：macOS 剪切板 helper 进程失败
    CapabilityMacosClipboardHelperProcessFailed,
    /// 能力不可用原因：macOS 剪切板 helper 隔离当前版本
    CapabilityMacosClipboardHelperQuarantined,
    /// 能力不可用原因：macOS 剪切板不可用
    CapabilityMacosClipboardUnavailable,
    /// 能力不可用原因：macOS 剪切板读取失败
    CapabilityMacosClipboardReadFailed,
    /// 能力不可用原因：macOS 剪切板写入失败
    CapabilityMacosClipboardWriteFailed,
    /// 能力不可用原因：macOS 剪切板写回结果未知
    CapabilityMacosClipboardWriteOutcomeUnknown,
    /// 能力不可用原因：macOS 剪切板对象超限
    CapabilityMacosClipboardSizeLimitExceeded,
    /// 能力不可用原因：macOS 剪切板元数据超限
    CapabilityMacosClipboardMetadataLimitExceeded,
    /// 能力不可用原因：macOS 剪切板条目数超限
    CapabilityMacosClipboardItemLimitExceeded,
    /// 能力不可用原因：macOS 剪切板类型数超限
    CapabilityMacosClipboardTypeLimitExceeded,
    /// 能力不可用原因：macOS 热键端口未接入消息循环
    CapabilityMacosHotkeyLoopNotConnected,
    /// 能力不可用原因：缺少 powershell.exe
    CapabilityWindowsPowerShellUnavailable,
    /// 能力不可用原因：Windows 热键端口未接入消息循环
    CapabilityWindowsHotkeyLoopNotConnected,
    /// 能力不可用原因：缺少 X11 DISPLAY
    CapabilityX11DisplayUnavailable,
    /// 能力不可用原因：仅找到 xsel 缺少 xclip
    CapabilityX11XselOnlyMissingXclip,
    /// 能力不可用原因：缺少 xclip 或 xsel
    CapabilityX11ClipboardCommandUnavailable,
    /// 能力不可用原因：缺少 xdotool
    CapabilityX11XdotoolUnavailable,
    /// 能力不可用原因：X11 热键端口未接入消息循环
    CapabilityX11HotkeyLoopNotConnected,
    /// 能力不可用原因：不是 Wayland 会话
    CapabilityWaylandNotWaylandSession,
    /// 能力不可用原因：尚未探测 data-control
    CapabilityWaylandDataControlNotProbed,
    /// 能力不可用原因：compositor 未发布 data-control
    CapabilityWaylandDataControlProtocolUnavailable,
    /// 能力不可用原因：缺少 wl-paste/wl-copy
    CapabilityWaylandWlClipboardUnavailable,
    /// 能力不可用原因：尚未探测 GlobalShortcuts portal
    CapabilityWaylandGlobalShortcutsNotProbed,
    /// 能力不可用原因：GlobalShortcuts portal 尚未接入
    CapabilityWaylandGlobalShortcutsNotIntegrated,
    /// 能力不可用原因：GlobalShortcuts portal 不可用
    CapabilityWaylandGlobalShortcutsUnavailable,
    /// 能力不可用原因：Wayland 不保证自动粘贴
    CapabilityWaylandAutoPasteUnsupported,
    /// 能力不可用原因：Wayland 不提供可靠前台窗口恢复
    CapabilityWaylandForegroundRestoreUnsupported,
    /// 能力不可用原因：剪切板权限不可用
    CapabilityClipboardPermissionUnavailable,
    /// 能力不可用原因：自动粘贴权限不可用
    CapabilityAutoPastePermissionUnavailable,
    /// 能力不可用原因：前台恢复不可用
    CapabilityForegroundRestoreUnavailable,
    /// 能力不可用原因：来源应用信息不可用
    CapabilitySourceAppUnavailable,
    /// 能力不可用原因：窗口属性不可见
    CapabilityWindowPropertiesUnavailable,
    /// 能力不可用原因：未知原因
    CapabilityUnknown,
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
            (Locale::ZhCn, StringKey::AppName) => "流光剪",
            (Locale::EnUs, StringKey::AppName) => "Luma Clip",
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
            (Locale::ZhCn, StringKey::UndoDelete) => "撤销删除",
            (Locale::EnUs, StringKey::UndoDelete) => "Undo delete",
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
            (Locale::ZhCn, StringKey::OpenHistory) => "打开历史",
            (Locale::EnUs, StringKey::OpenHistory) => "Open history",
            (Locale::ZhCn, StringKey::OpenLibrary) => "打开 Library",
            (Locale::EnUs, StringKey::OpenLibrary) => "Open Library",
            (Locale::ZhCn, StringKey::Quit) => "退出",
            (Locale::EnUs, StringKey::Quit) => "Quit",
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
            (Locale::ZhCn, StringKey::LockPicker) => "锁定快速选择器",
            (Locale::EnUs, StringKey::LockPicker) => "Lock Quick Picker",
            (Locale::ZhCn, StringKey::UnlockPicker) => "解锁快速选择器",
            (Locale::EnUs, StringKey::UnlockPicker) => "Unlock Quick Picker",
            (Locale::ZhCn, StringKey::PickerLocked) => "快速选择器已锁定",
            (Locale::EnUs, StringKey::PickerLocked) => "Quick Picker locked",
            (Locale::ZhCn, StringKey::PickerUnlocked) => "快速选择器未锁定",
            (Locale::EnUs, StringKey::PickerUnlocked) => "Quick Picker unlocked",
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
            (Locale::ZhCn, StringKey::Hotkey) => "全局快捷键",
            (Locale::EnUs, StringKey::Hotkey) => "Global shortcut",
            (Locale::ZhCn, StringKey::ConfigureHotkey) => "配置全局快捷键",
            (Locale::EnUs, StringKey::ConfigureHotkey) => "Configure global shortcut",
            (Locale::ZhCn, StringKey::HotkeyPrompt) => {
                "请输入新的全局快捷键后按回车确认，按 Esc 取消"
            }
            (Locale::EnUs, StringKey::HotkeyPrompt) => {
                "Type a new global shortcut and press Enter, or press Esc to cancel"
            }
            (Locale::ZhCn, StringKey::HotkeyUpdated) => "全局快捷键已更新",
            (Locale::EnUs, StringKey::HotkeyUpdated) => "Global shortcut updated",
            (Locale::ZhCn, StringKey::TypeField) => "类型",
            (Locale::EnUs, StringKey::TypeField) => "Type",
            (Locale::ZhCn, StringKey::SummaryField) => "安全摘要",
            (Locale::EnUs, StringKey::SummaryField) => "Safe summary",
            (Locale::ZhCn, StringKey::CopiedAt) => "复制时间",
            (Locale::EnUs, StringKey::CopiedAt) => "Copied at",
            (Locale::ZhCn, StringKey::UnknownTime) => "时间未知",
            (Locale::EnUs, StringKey::UnknownTime) => "Unknown time",
            (Locale::ZhCn, StringKey::RepresentationCount) => "{count} 种格式",
            (Locale::EnUs, StringKey::RepresentationCount) => "{count} formats",
            (Locale::ZhCn, StringKey::SizeField) => "大小",
            (Locale::EnUs, StringKey::SizeField) => "Size",
            (Locale::ZhCn, StringKey::PrivacyStatus) => "隐私状态",
            (Locale::EnUs, StringKey::PrivacyStatus) => "Privacy status",
            (Locale::ZhCn, StringKey::PrivacyNormal) => "普通内容",
            (Locale::EnUs, StringKey::PrivacyNormal) => "Normal content",
            (Locale::ZhCn, StringKey::PrivacyExcluded) => "敏感内容，不保存",
            (Locale::EnUs, StringKey::PrivacyExcluded) => "Sensitive content, not saved",
            (Locale::ZhCn, StringKey::PrivacyPendingReview) => "待复核",
            (Locale::EnUs, StringKey::PrivacyPendingReview) => "Pending review",
            (Locale::ZhCn, StringKey::SensitiveSummaryHidden) => "敏感内容已隐藏",
            (Locale::EnUs, StringKey::SensitiveSummaryHidden) => "Sensitive content hidden",
            (Locale::ZhCn, StringKey::ResultCount) => "{count} 条结果",
            (Locale::EnUs, StringKey::ResultCount) => "{count} results",
            (Locale::ZhCn, StringKey::HistoryCount) => "{count} 条历史",
            (Locale::EnUs, StringKey::HistoryCount) => "{count} history items",
            (Locale::ZhCn, StringKey::CapabilityAvailable) => "可用",
            (Locale::EnUs, StringKey::CapabilityAvailable) => "available",
            (Locale::ZhCn, StringKey::CapabilityClipboard) => "剪切板",
            (Locale::EnUs, StringKey::CapabilityClipboard) => "Clipboard",
            (Locale::ZhCn, StringKey::CapabilityGlobalHotkey) => "全局快捷键",
            (Locale::EnUs, StringKey::CapabilityGlobalHotkey) => "Global hotkey",
            (Locale::ZhCn, StringKey::CapabilityAutoPaste) => "自动粘贴",
            (Locale::EnUs, StringKey::CapabilityAutoPaste) => "Automatic paste",
            (Locale::ZhCn, StringKey::CapabilityForegroundWindow) => "前台窗口恢复",
            (Locale::EnUs, StringKey::CapabilityForegroundWindow) => "Foreground restore",
            (Locale::ZhCn, StringKey::HistoryRecoveryNotice) => {
                "历史数据暂时无法读取（{code}），已切换到恢复历史；原数据保持不变，请先备份后再排查"
            }
            (Locale::EnUs, StringKey::HistoryRecoveryNotice) => {
                "Clipboard history is temporarily unavailable ({code}). Switched to recovery history. Original data remains unchanged. Back it up before troubleshooting"
            }
            (Locale::ZhCn, StringKey::HistoryUnavailableNotice) => {
                "历史数据无法读取（{code}），恢复历史也无法创建；请先备份并清理损坏的数据目录后重试"
            }
            (Locale::EnUs, StringKey::HistoryUnavailableNotice) => {
                "Clipboard history is unavailable ({code}) and recovery history could not be created. Back up and clean the corrupted data directory before retrying"
            }
            (Locale::ZhCn, StringKey::RetentionCleanupNotice) => {
                "历史保留清理未能写入（{code}），本次历史仍可正常读取；请检查数据目录的写权限或可用空间"
            }
            (Locale::EnUs, StringKey::RetentionCleanupNotice) => {
                "History retention cleanup could not be written ({code}). History remains readable. Check write permissions or free space in the data directory"
            }
            (Locale::ZhCn, StringKey::StartupHistoryRecoveredNotice) => {
                "历史主存储已损坏（{code}），已切换到恢复历史；损坏的原数据保持不变，请先备份后再排查"
            }
            (Locale::EnUs, StringKey::StartupHistoryRecoveredNotice) => {
                "Primary clipboard history is corrupted ({code}). Switched to recovery history. The original data remains unchanged. Back it up before troubleshooting"
            }
            (Locale::ZhCn, StringKey::StartupHistoryReadFailedNotice) => {
                "历史主存储暂时无法读取（{code}），已从本地备份历史读取；主存储原数据保持不变，请先备份后再排查"
            }
            (Locale::EnUs, StringKey::StartupHistoryReadFailedNotice) => {
                "Primary clipboard history is temporarily unreadable ({code}). Loaded from the local backup history. Original primary data remains unchanged. Back it up before troubleshooting"
            }
            (Locale::ZhCn, StringKey::HotkeyConflictNotice) => {
                "全局快捷键已被占用（{code}），请在设置中重新配置"
            }
            (Locale::EnUs, StringKey::HotkeyConflictNotice) => {
                "The global shortcut is already in use ({code}). Choose another shortcut in Settings"
            }
            (Locale::ZhCn, StringKey::HotkeyUnavailableNotice) => {
                "全局快捷键暂时不可用（{code}），其他功能仍可使用"
            }
            (Locale::EnUs, StringKey::HotkeyUnavailableNotice) => {
                "Global shortcuts are temporarily unavailable ({code}). Other features remain available"
            }
            (Locale::ZhCn, StringKey::UnknownCommandNotice) => {
                "无法识别的命令（unknown_command）；已忽略输入，可用命令：open、library、search <text>、pause、settings、clear、confirm、cancel、hotkey、escape、quit"
            }
            (Locale::EnUs, StringKey::UnknownCommandNotice) => {
                "Unrecognized command (unknown_command); input ignored. Available commands: open, library, search <text>, pause, settings, clear, confirm, cancel, hotkey, escape, quit"
            }
            (Locale::ZhCn, StringKey::ClipboardUpdatedStatus) => "剪切板已写回",
            (Locale::EnUs, StringKey::ClipboardUpdatedStatus) => "Clipboard updated",
            (Locale::ZhCn, StringKey::PasteCompletedStatus) => "自动粘贴命令已发送",
            (Locale::EnUs, StringKey::PasteCompletedStatus) => "Automatic paste command sent",
            (Locale::ZhCn, StringKey::PasteFailedStatus) => {
                "剪切板已写回，自动粘贴失败：{reason}"
            }
            (Locale::EnUs, StringKey::PasteFailedStatus) => {
                "Clipboard updated; automatic paste failed: {reason}"
            }
            (Locale::ZhCn, StringKey::DeleteUndoAvailableStatus) => {
                "{count} 项已删除，可撤销"
            }
            (Locale::EnUs, StringKey::DeleteUndoAvailableStatus) => {
                "{count} deleted, undo available"
            }
            (Locale::ZhCn, StringKey::DeleteUndoCompletedStatus) => "已恢复 {count} 项",
            (Locale::EnUs, StringKey::DeleteUndoCompletedStatus) => {
                "Restored {count} items"
            }
            (Locale::ZhCn, StringKey::DeleteUndoUnavailableStatus) => "没有可撤销的删除",
            (Locale::EnUs, StringKey::DeleteUndoUnavailableStatus) => {
                "No deletion to undo"
            }
            (Locale::ZhCn, StringKey::SettingsDegradationFallback) => {
                "设置加载发生降级，自动粘贴已关闭并采用安全默认值"
            }
            (Locale::EnUs, StringKey::SettingsDegradationFallback) => {
                "Settings loading degraded; automatic paste is disabled and safe defaults are in use"
            }
            (Locale::ZhCn, StringKey::ThumbnailDegradedNotice) => {
                "图片缩略图暂时不可用，剪切板历史仍已保存"
            }
            (Locale::EnUs, StringKey::ThumbnailDegradedNotice) => {
                "Image thumbnails are temporarily unavailable; clipboard history was still saved"
            }
            (Locale::ZhCn, StringKey::ErrorAutoPasteFailed) => "自动粘贴失败",
            (Locale::EnUs, StringKey::ErrorAutoPasteFailed) => "Automatic paste failed",
            (Locale::ZhCn, StringKey::ErrorAutoPasteUnavailable) => {
                "当前平台未接入自动粘贴后端"
            }
            (Locale::EnUs, StringKey::ErrorAutoPasteUnavailable) => {
                "The automatic paste backend is not connected on this platform"
            }
            (Locale::ZhCn, StringKey::ErrorBlockingPathForbidden) => {
                "当前路径不允许阻塞平台调用"
            }
            (Locale::EnUs, StringKey::ErrorBlockingPathForbidden) => {
                "A blocking platform call is not allowed on this path"
            }
            (Locale::ZhCn, StringKey::ErrorCaptureActorCaptureQueueFull) => {
                "历史写入队列已满，请稍后重试"
            }
            (Locale::EnUs, StringKey::ErrorCaptureActorCaptureQueueFull) => {
                "The history write queue is full. Try again shortly"
            }
            (Locale::ZhCn, StringKey::ErrorCaptureActorInputChannelClosed) => {
                "历史服务通道已关闭"
            }
            (Locale::EnUs, StringKey::ErrorCaptureActorInputChannelClosed) => {
                "The history service channel is closed"
            }
            (Locale::ZhCn, StringKey::ErrorCaptureUnsupported) => {
                "当前平台不支持剪切板采集"
            }
            (Locale::EnUs, StringKey::ErrorCaptureUnsupported) => {
                "Clipboard capture is not supported on this platform"
            }
            (Locale::ZhCn, StringKey::ErrorClearAllConfirmationRequired) => {
                "清空全部历史前需要二次确认"
            }
            (Locale::EnUs, StringKey::ErrorClearAllConfirmationRequired) => {
                "Clearing all history requires confirmation"
            }
            (Locale::ZhCn, StringKey::ErrorClipNotFound) => "未找到剪切板条目",
            (Locale::EnUs, StringKey::ErrorClipNotFound) => "Clipboard item not found",
            (Locale::ZhCn, StringKey::ErrorClipboardChangeMonitorUnavailable) => {
                "剪切板变化监听不可用"
            }
            (Locale::EnUs, StringKey::ErrorClipboardChangeMonitorUnavailable) => {
                "Clipboard change monitoring is unavailable"
            }
            (Locale::ZhCn, StringKey::ErrorClipboardChangedDuringRead) => {
                "剪切板在读取期间持续变化"
            }
            (Locale::EnUs, StringKey::ErrorClipboardChangedDuringRead) => {
                "The clipboard kept changing during the read"
            }
            (Locale::ZhCn, StringKey::ErrorClipboardIdle) => "剪切板当前没有可读取内容",
            (Locale::EnUs, StringKey::ErrorClipboardIdle) => {
                "The clipboard has no readable content"
            }
            (Locale::ZhCn, StringKey::ErrorClipboardReadFailed) => "无法读取剪切板",
            (Locale::EnUs, StringKey::ErrorClipboardReadFailed) => {
                "Unable to read the clipboard"
            }
            (Locale::ZhCn, StringKey::ErrorClipboardSizeLimitExceeded) => {
                "剪切板对象超过单项大小限制"
            }
            (Locale::EnUs, StringKey::ErrorClipboardSizeLimitExceeded) => {
                "The clipboard item exceeds the size limit"
            }
            (Locale::ZhCn, StringKey::ErrorClipboardUnavailable) => "剪切板能力不可用",
            (Locale::EnUs, StringKey::ErrorClipboardUnavailable) => {
                "Clipboard access is unavailable"
            }
            (Locale::ZhCn, StringKey::ErrorClipboardWriteFailed) => "剪切板写入失败",
            (Locale::EnUs, StringKey::ErrorClipboardWriteFailed) => {
                "Failed to write to the clipboard"
            }
            (Locale::ZhCn, StringKey::ErrorClipboardWriteProtocolViolation) => {
                "剪切板写入协议状态异常"
            }
            (Locale::EnUs, StringKey::ErrorClipboardWriteProtocolViolation) => {
                "Clipboard write protocol violation"
            }
            (Locale::ZhCn, StringKey::ErrorClipboardWriteUnavailable) => "无法写入剪切板",
            (Locale::EnUs, StringKey::ErrorClipboardWriteUnavailable) => {
                "Unable to write to the clipboard"
            }
            (Locale::ZhCn, StringKey::ErrorForegroundCaptureFailed) => "无法记录原前台窗口",
            (Locale::EnUs, StringKey::ErrorForegroundCaptureFailed) => {
                "Unable to record the previous foreground window"
            }
            (Locale::ZhCn, StringKey::ErrorForegroundRestoreFailed) => "无法恢复原前台窗口",
            (Locale::EnUs, StringKey::ErrorForegroundRestoreFailed) => {
                "Unable to restore the previous foreground window"
            }
            (Locale::ZhCn, StringKey::ErrorForegroundUnavailable) => {
                "当前平台未接入前台窗口后端"
            }
            (Locale::EnUs, StringKey::ErrorForegroundUnavailable) => {
                "The foreground window backend is not connected on this platform"
            }
            (Locale::ZhCn, StringKey::ErrorHistoryDecodeFailed) => "剪切板历史无法解析",
            (Locale::EnUs, StringKey::ErrorHistoryDecodeFailed) => {
                "Clipboard history could not be decoded"
            }
            (Locale::ZhCn, StringKey::ErrorHistoryDeleteFailed) => "无法删除剪切板历史",
            (Locale::EnUs, StringKey::ErrorHistoryDeleteFailed) => {
                "Unable to delete clipboard history"
            }
            (Locale::ZhCn, StringKey::ErrorHistoryMirrorAborted) => "历史镜像写入已取消",
            (Locale::EnUs, StringKey::ErrorHistoryMirrorAborted) => {
                "History mirror write was cancelled"
            }
            (Locale::ZhCn, StringKey::ErrorHistoryOpenFailed) => "无法打开剪切板历史",
            (Locale::EnUs, StringKey::ErrorHistoryOpenFailed) => {
                "Unable to open clipboard history"
            }
            (Locale::ZhCn, StringKey::ErrorHistoryReadFailed) => "无法读取剪切板历史",
            (Locale::EnUs, StringKey::ErrorHistoryReadFailed) => {
                "Unable to read clipboard history"
            }
            (Locale::ZhCn, StringKey::ErrorHistoryRecovered) => {
                "剪切板历史已从恢复副本加载"
            }
            (Locale::EnUs, StringKey::ErrorHistoryRecovered) => {
                "Clipboard history was loaded from a recovery copy"
            }
            (Locale::ZhCn, StringKey::ErrorHistorySearchFailed) => "无法搜索剪切板历史",
            (Locale::EnUs, StringKey::ErrorHistorySearchFailed) => {
                "Unable to search clipboard history"
            }
            (Locale::ZhCn, StringKey::ErrorHistoryUnavailable) => "剪切板历史不可用",
            (Locale::EnUs, StringKey::ErrorHistoryUnavailable) => {
                "Clipboard history is unavailable"
            }
            (Locale::ZhCn, StringKey::ErrorHistoryWriteFailed) => "无法保存剪切板历史",
            (Locale::EnUs, StringKey::ErrorHistoryWriteFailed) => {
                "Unable to save clipboard history"
            }
            (Locale::ZhCn, StringKey::ErrorHotkeyConflict) => {
                "全局快捷键已被占用，请在设置中重新配置"
            }
            (Locale::EnUs, StringKey::ErrorHotkeyConflict) => {
                "The global shortcut is already in use. Choose another shortcut in Settings"
            }
            (Locale::ZhCn, StringKey::ErrorHotkeyInvalid) => "全局快捷键格式无效",
            (Locale::EnUs, StringKey::ErrorHotkeyInvalid) => {
                "The global shortcut is not valid"
            }
            (Locale::ZhCn, StringKey::ErrorHotkeyRegistrationFailed) => {
                "全局快捷键注册失败，请在设置中重试"
            }
            (Locale::EnUs, StringKey::ErrorHotkeyRegistrationFailed) => {
                "Global shortcut registration failed. Try again in Settings"
            }
            (Locale::ZhCn, StringKey::ErrorHotkeyUnavailable) => "全局快捷键不可用",
            (Locale::EnUs, StringKey::ErrorHotkeyUnavailable) => {
                "Global shortcuts are unavailable"
            }
            (Locale::ZhCn, StringKey::ErrorMacosClipboardReadFailed) => {
                "无法读取 macOS 剪切板"
            }
            (Locale::EnUs, StringKey::ErrorMacosClipboardReadFailed) => {
                "Unable to read the macOS clipboard"
            }
            (Locale::ZhCn, StringKey::ErrorMarkUsedFailed) => "无法更新最近使用时间",
            (Locale::EnUs, StringKey::ErrorMarkUsedFailed) => {
                "Unable to update the recent use time"
            }
            (Locale::ZhCn, StringKey::ErrorNativeClipboardUnavailable) => {
                "原生剪切板在当前桌面会话不可用"
            }
            (Locale::EnUs, StringKey::ErrorNativeClipboardUnavailable) => {
                "The native clipboard is unavailable in the current desktop session"
            }
            (Locale::ZhCn, StringKey::ErrorNativePasteboardUnavailable) => {
                "原生粘贴板不可用"
            }
            (Locale::EnUs, StringKey::ErrorNativePasteboardUnavailable) => {
                "The native pasteboard is unavailable"
            }
            (Locale::ZhCn, StringKey::ErrorPlatformCommandFailed) => "平台命令执行失败",
            (Locale::EnUs, StringKey::ErrorPlatformCommandFailed) => {
                "A platform command failed"
            }
            (Locale::ZhCn, StringKey::ErrorPlatformCommandTimeout) => "平台命令执行超时",
            (Locale::EnUs, StringKey::ErrorPlatformCommandTimeout) => {
                "A platform command timed out"
            }
            (Locale::ZhCn, StringKey::ErrorPlainTextUnavailable) => {
                "该条目没有可用的纯文本回退"
            }
            (Locale::EnUs, StringKey::ErrorPlainTextUnavailable) => {
                "This item has no plain text fallback"
            }
            (Locale::ZhCn, StringKey::ErrorRichRejected) => "目标应用拒绝了富文本内容",
            (Locale::EnUs, StringKey::ErrorRichRejected) => {
                "The target application rejected rich content"
            }
            (Locale::ZhCn, StringKey::ErrorSettingsCorrupt) => {
                "设置文件损坏或不完整，自动粘贴已关闭并采用安全默认值（settings_corrupt）"
            }
            (Locale::EnUs, StringKey::ErrorSettingsCorrupt) => {
                "The settings file is corrupted or incomplete; automatic paste is disabled and safe defaults are in use (settings_corrupt)"
            }
            (Locale::ZhCn, StringKey::ErrorSettingsReadFailed) => {
                "设置文件无法读取，自动粘贴已关闭并采用安全默认值（settings_read_failed）"
            }
            (Locale::EnUs, StringKey::ErrorSettingsReadFailed) => {
                "Unable to read the settings file; automatic paste is disabled and safe defaults are in use (settings_read_failed)"
            }
            (Locale::ZhCn, StringKey::ErrorSettingsVersionUnsupported) => {
                "设置文件版本不受支持，自动粘贴已关闭并采用安全默认值（settings_version_unsupported）"
            }
            (Locale::EnUs, StringKey::ErrorSettingsVersionUnsupported) => {
                "The settings version is not supported; automatic paste is disabled and safe defaults are in use (settings_version_unsupported)"
            }
            (Locale::ZhCn, StringKey::ErrorSettingsWriteFailed) => {
                "设置文件无法保存，本次运行继续使用内存中的设置（settings_write_failed）"
            }
            (Locale::EnUs, StringKey::ErrorSettingsWriteFailed) => {
                "Unable to save settings; current in-memory settings will continue (settings_write_failed)"
            }
            (Locale::ZhCn, StringKey::ErrorSourceAppInvalid) => "来源应用标识无效",
            (Locale::EnUs, StringKey::ErrorSourceAppInvalid) => {
                "The source application identifier is invalid"
            }
            (Locale::ZhCn, StringKey::ErrorSourceIgnoreUnsupported) => {
                "当前平台不支持忽略来源应用"
            }
            (Locale::EnUs, StringKey::ErrorSourceIgnoreUnsupported) => {
                "Ignoring source applications is not supported on this platform"
            }
            (Locale::ZhCn, StringKey::ErrorStartupDegraded) => {
                "启动期服务发生降级，部分能力暂时受限"
            }
            (Locale::EnUs, StringKey::ErrorStartupDegraded) => {
                "Startup degraded; some capabilities are temporarily limited"
            }
            (Locale::ZhCn, StringKey::ErrorThumbnailDegraded) => {
                "图片缩略图暂时不可用，剪切板历史仍已保存"
            }
            (Locale::EnUs, StringKey::ErrorThumbnailDegraded) => {
                "Image thumbnails are temporarily unavailable; clipboard history was still saved"
            }
            (Locale::ZhCn, StringKey::ErrorThumbnailGenerationUnavailable) => {
                "缩略图生成能力不可用"
            }
            (Locale::EnUs, StringKey::ErrorThumbnailGenerationUnavailable) => {
                "Thumbnail generation is unavailable"
            }
            (Locale::ZhCn, StringKey::ErrorThumbnailQueueFull) => "缩略图队列已满",
            (Locale::EnUs, StringKey::ErrorThumbnailQueueFull) => {
                "The thumbnail queue is full"
            }
            (Locale::ZhCn, StringKey::ErrorThumbnailScheduleFailed) => "无法调度缩略图生成",
            (Locale::EnUs, StringKey::ErrorThumbnailScheduleFailed) => {
                "Unable to schedule thumbnail generation"
            }
            (Locale::ZhCn, StringKey::ErrorUnsupported) => "当前平台不支持该操作",
            (Locale::EnUs, StringKey::ErrorUnsupported) => {
                "This operation is not supported on the current platform"
            }
            (Locale::ZhCn, StringKey::ErrorWaylandPortalEventStream) => {
                "Wayland 快捷键事件流暂时不可用，请从托盘手动打开历史"
            }
            (Locale::EnUs, StringKey::ErrorWaylandPortalEventStream) => {
                "Wayland shortcut events are temporarily unavailable. Open history from the tray instead"
            }
            (Locale::ZhCn, StringKey::ErrorWindowGone) => "原前台窗口已不存在",
            (Locale::EnUs, StringKey::ErrorWindowGone) => {
                "The previous foreground window no longer exists"
            }
            (Locale::ZhCn, StringKey::ErrorUnknown) => "操作失败",
            (Locale::EnUs, StringKey::ErrorUnknown) => "Operation failed",
            (Locale::ZhCn, StringKey::PasteFailureAccessibilityRequired) => {
                "未获得 macOS Accessibility 辅助功能权限"
            }
            (Locale::EnUs, StringKey::PasteFailureAccessibilityRequired) => {
                "Accessibility permission is required"
            }
            (Locale::ZhCn, StringKey::PasteFailurePermissionDenied) => "权限不足",
            (Locale::EnUs, StringKey::PasteFailurePermissionDenied) => {
                "Permission is insufficient"
            }
            (Locale::ZhCn, StringKey::PasteFailureAutomationUnavailable) => {
                "自动化粘贴辅助能力不可用"
            }
            (Locale::EnUs, StringKey::PasteFailureAutomationUnavailable) => {
                "Automation paste helper is unavailable"
            }
            (Locale::ZhCn, StringKey::PasteFailureForegroundTargetMissing) => {
                "没有可恢复的原前台目标"
            }
            (Locale::EnUs, StringKey::PasteFailureForegroundTargetMissing) => {
                "There is no previous foreground target to restore"
            }
            (Locale::ZhCn, StringKey::PasteFailureForegroundWindowGone) => {
                "原前台窗口或应用已关闭"
            }
            (Locale::EnUs, StringKey::PasteFailureForegroundWindowGone) => {
                "The previous foreground window or app has closed"
            }
            (Locale::ZhCn, StringKey::PasteFailureForegroundRestoreFailed) => {
                "无法恢复原前台窗口"
            }
            (Locale::EnUs, StringKey::PasteFailureForegroundRestoreFailed) => {
                "Unable to restore the previous foreground window"
            }
            (Locale::ZhCn, StringKey::PasteFailureForegroundUnavailable) => {
                "当前平台不提供可靠的前台窗口恢复"
            }
            (Locale::EnUs, StringKey::PasteFailureForegroundUnavailable) => {
                "Reliable foreground window restoration is unavailable on this platform"
            }
            (Locale::ZhCn, StringKey::PasteFailureWaylandUnsupported) => {
                "Wayland 安全策略不保证自动粘贴，请手动粘贴"
            }
            (Locale::EnUs, StringKey::PasteFailureWaylandUnsupported) => {
                "The Wayland compositor does not guarantee automatic paste. Paste manually"
            }
            (Locale::ZhCn, StringKey::PasteFailureAutoPasteUnavailable) => {
                "当前平台未接入自动粘贴后端"
            }
            (Locale::EnUs, StringKey::PasteFailureAutoPasteUnavailable) => {
                "The automatic paste backend is unavailable on this platform"
            }
            (Locale::ZhCn, StringKey::PasteFailureAutoPasteFailed) => {
                "自动粘贴失败，请手动粘贴"
            }
            (Locale::EnUs, StringKey::PasteFailureAutoPasteFailed) => {
                "Automatic paste failed. Paste manually"
            }
            (Locale::ZhCn, StringKey::PasteFailureUnknown) => "原因不可用",
            (Locale::EnUs, StringKey::PasteFailureUnknown) => "reason unavailable",
            (Locale::ZhCn, StringKey::FilterAll) => "全部",
            (Locale::EnUs, StringKey::FilterAll) => "All",
            (Locale::ZhCn, StringKey::FilterKindLabel) => "类型筛选",
            (Locale::EnUs, StringKey::FilterKindLabel) => "Content type",
            (Locale::ZhCn, StringKey::FilterPinnedLabel) => "固定筛选",
            (Locale::EnUs, StringKey::FilterPinnedLabel) => "Pinned filter",
            (Locale::ZhCn, StringKey::FilterPinnedOnly) => "仅固定",
            (Locale::EnUs, StringKey::FilterPinnedOnly) => "Pinned only",
            (Locale::ZhCn, StringKey::FilterUnpinnedOnly) => "仅非固定",
            (Locale::EnUs, StringKey::FilterUnpinnedOnly) => "Unpinned only",
            (Locale::ZhCn, StringKey::ResetFilters) => "重置筛选",
            (Locale::EnUs, StringKey::ResetFilters) => "Reset filters",
            (Locale::ZhCn, StringKey::IgnoredSourceApps) => "已忽略来源应用",
            (Locale::EnUs, StringKey::IgnoredSourceApps) => "Ignored Source Apps",
            (Locale::ZhCn, StringKey::IgnoredSourceAppsEmpty) => "暂无已忽略的来源应用",
            (Locale::EnUs, StringKey::IgnoredSourceAppsEmpty) => "No ignored source apps",
            (Locale::ZhCn, StringKey::IgnoredSourceAppPlaceholder) => {
                "输入应用名称或路径，如 1Password"
            }
            (Locale::EnUs, StringKey::IgnoredSourceAppPlaceholder) => {
                "Enter an app name or path, e.g. 1Password"
            }
            (Locale::ZhCn, StringKey::AddIgnoredSourceApp) => "添加",
            (Locale::EnUs, StringKey::AddIgnoredSourceApp) => "Add",
            (Locale::ZhCn, StringKey::UnignoreSourceApp) => "取消忽略",
            (Locale::EnUs, StringKey::UnignoreSourceApp) => "Unignore",
            (Locale::ZhCn, StringKey::IgnoredSourceAppInputPrompt) => {
                "请输入要忽略的来源应用名称或路径，按 Enter 添加"
            }
            (Locale::EnUs, StringKey::IgnoredSourceAppInputPrompt) => {
                "Enter a source app name or path and press Enter to add"
            }
            (Locale::ZhCn, StringKey::Updates) => "在线更新",
            (Locale::EnUs, StringKey::Updates) => "Updates",
            (Locale::ZhCn, StringKey::CurrentVersion) => "当前版本：{version}",
            (Locale::EnUs, StringKey::CurrentVersion) => "Current version: {version}",
            (Locale::ZhCn, StringKey::CheckForUpdates) => "检查更新",
            (Locale::EnUs, StringKey::CheckForUpdates) => "Check for updates",
            (Locale::ZhCn, StringKey::DownloadAndUpdate) => "下载并更新",
            (Locale::EnUs, StringKey::DownloadAndUpdate) => "Download and update",
            (Locale::ZhCn, StringKey::AutoCheckUpdates) => "启动时自动检查更新",
            (Locale::EnUs, StringKey::AutoCheckUpdates) => "Check for updates on startup",
            (Locale::ZhCn, StringKey::EnableAutoCheckUpdates) => "开启启动时自动检查更新",
            (Locale::EnUs, StringKey::EnableAutoCheckUpdates) => {
                "Enable check for updates on startup"
            }
            (Locale::ZhCn, StringKey::DisableAutoCheckUpdates) => "关闭启动时自动检查更新",
            (Locale::EnUs, StringKey::DisableAutoCheckUpdates) => {
                "Disable check for updates on startup"
            }
            (Locale::ZhCn, StringKey::UpdateIdle) => "尚未检查更新",
            (Locale::EnUs, StringKey::UpdateIdle) => "Updates not checked yet",
            (Locale::ZhCn, StringKey::UpdateChecking) => "正在检查更新...",
            (Locale::EnUs, StringKey::UpdateChecking) => "Checking for updates...",
            (Locale::ZhCn, StringKey::UpdateUpToDate) => "已是最新版本",
            (Locale::EnUs, StringKey::UpdateUpToDate) => "You are up to date",
            (Locale::ZhCn, StringKey::UpdateAvailable) => "发现新版本：{version}",
            (Locale::EnUs, StringKey::UpdateAvailable) => "Update available: {version}",
            (Locale::ZhCn, StringKey::UpdateDownloadingProgress) => {
                "正在下载 {version}（{downloaded} / {total}）"
            }
            (Locale::EnUs, StringKey::UpdateDownloadingProgress) => {
                "Downloading {version} ({downloaded} / {total})"
            }
            (Locale::ZhCn, StringKey::UpdateDownloadingBytes) => "正在下载 {version}（{downloaded}）",
            (Locale::EnUs, StringKey::UpdateDownloadingBytes) => {
                "Downloading {version} ({downloaded})"
            }
            (Locale::ZhCn, StringKey::UpdateVerifying) => "正在校验 {version}...",
            (Locale::EnUs, StringKey::UpdateVerifying) => "Verifying {version}...",
            (Locale::ZhCn, StringKey::UpdateApplying) => "正在应用更新 {version} 并准备重启...",
            (Locale::EnUs, StringKey::UpdateApplying) => {
                "Applying update {version} and preparing to restart..."
            }
            (Locale::ZhCn, StringKey::UpdateFailedStatus) => "更新失败：{reason}",
            (Locale::EnUs, StringKey::UpdateFailedStatus) => "Update failed: {reason}",
            (Locale::ZhCn, StringKey::UpdateReleaseLinkHint) => "发布页面：{url}",
            (Locale::EnUs, StringKey::UpdateReleaseLinkHint) => "Release page: {url}",
            (Locale::ZhCn, StringKey::UpdateUnsupportedInPlaceHint) => {
                "当前运行方式不支持原地替换，请前往发布页面下载：{url}"
            }
            (Locale::EnUs, StringKey::UpdateUnsupportedInPlaceHint) => {
                "In-place update is unsupported in this run mode. Download from the release page: {url}"
            }
            (Locale::ZhCn, StringKey::OpenReleasePage) => "打开下载页面",
            (Locale::EnUs, StringKey::OpenReleasePage) => "Open release page",
            (Locale::ZhCn, StringKey::CopyReleaseLink) => "复制下载链接",
            (Locale::EnUs, StringKey::CopyReleaseLink) => "Copy release link",
            (Locale::ZhCn, StringKey::ReleaseLinkCopied) => "已复制 Release 链接",
            (Locale::EnUs, StringKey::ReleaseLinkCopied) => "Release link copied",
            (Locale::ZhCn, StringKey::ReleaseLinkOpenFailed) => "无法打开 Release 链接",
            (Locale::EnUs, StringKey::ReleaseLinkOpenFailed) => "Failed to open release link",
            (Locale::ZhCn, StringKey::UpdateErrorDisabled) => "当前构建未启用在线更新",
            (Locale::EnUs, StringKey::UpdateErrorDisabled) => {
                "Online updates are disabled in this build"
            }
            (Locale::ZhCn, StringKey::UpdateErrorNetworkFailed) => "无法连接更新服务，请稍后重试",
            (Locale::EnUs, StringKey::UpdateErrorNetworkFailed) => {
                "Could not reach the update service. Try again later"
            }
            (Locale::ZhCn, StringKey::UpdateErrorInvalidResponse) => "更新响应格式无效",
            (Locale::EnUs, StringKey::UpdateErrorInvalidResponse) => {
                "The update response format is invalid"
            }
            (Locale::ZhCn, StringKey::UpdateErrorInsecureUrl) => "已拒绝非 HTTPS 的更新地址",
            (Locale::EnUs, StringKey::UpdateErrorInsecureUrl) => {
                "Rejected a non-HTTPS update URL"
            }
            (Locale::ZhCn, StringKey::UpdateErrorHostDisallowed) => {
                "已拒绝非 GitHub 官方域名的更新地址"
            }
            (Locale::EnUs, StringKey::UpdateErrorHostDisallowed) => {
                "Rejected an update URL outside the official GitHub host allowlist"
            }
            (Locale::ZhCn, StringKey::UpdateErrorInvalidVersion) => "发布版本号格式无效",
            (Locale::EnUs, StringKey::UpdateErrorInvalidVersion) => {
                "The release version number is invalid"
            }
            (Locale::ZhCn, StringKey::UpdateErrorVersionNotNewer) => {
                "已拒绝非递增或降级版本"
            }
            (Locale::EnUs, StringKey::UpdateErrorVersionNotNewer) => {
                "Rejected a non-increasing or downgrade version"
            }
            (Locale::ZhCn, StringKey::UpdateErrorAssetMissing) => {
                "未找到适用于当前平台的更新包"
            }
            (Locale::EnUs, StringKey::UpdateErrorAssetMissing) => {
                "No update archive was found for this platform"
            }
            (Locale::ZhCn, StringKey::UpdateErrorChecksumMissing) => {
                "未找到匹配的 SHA-256 校验文件"
            }
            (Locale::EnUs, StringKey::UpdateErrorChecksumMissing) => {
                "No matching SHA-256 checksum file was found"
            }
            (Locale::ZhCn, StringKey::UpdateErrorChecksumMismatch) => {
                "SHA-256 校验失败，已清理临时文件并保留当前版本"
            }
            (Locale::EnUs, StringKey::UpdateErrorChecksumMismatch) => {
                "SHA-256 verification failed. Temporary files were cleaned up and the current version was kept"
            }
            (Locale::ZhCn, StringKey::UpdateErrorDownloadFailed) => {
                "更新包下载失败或内容不完整"
            }
            (Locale::EnUs, StringKey::UpdateErrorDownloadFailed) => {
                "The update download failed or was incomplete"
            }
            (Locale::ZhCn, StringKey::UpdateErrorUnsupportedInstall) => {
                "当前运行方式不支持原地替换更新"
            }
            (Locale::EnUs, StringKey::UpdateErrorUnsupportedInstall) => {
                "In-place update is not supported in this run mode"
            }
            (Locale::ZhCn, StringKey::UpdateErrorPermissionDenied) => {
                "安装目录无写入权限，已保留当前版本"
            }
            (Locale::EnUs, StringKey::UpdateErrorPermissionDenied) => {
                "Permission denied writing to the install directory. The current version was kept"
            }
            (Locale::ZhCn, StringKey::UpdateErrorApplyFailed) => {
                "解压或替换失败，已回滚并保留当前版本"
            }
            (Locale::EnUs, StringKey::UpdateErrorApplyFailed) => {
                "Extracting or applying the update failed. Rolled back and kept the current version"
            }
            (Locale::ZhCn, StringKey::UpdateErrorBusy) => "更新操作正在进行中",
            (Locale::EnUs, StringKey::UpdateErrorBusy) => "An update operation is already running",
            (Locale::ZhCn, StringKey::UpdateErrorUnknown) => "未知更新错误",
            (Locale::EnUs, StringKey::UpdateErrorUnknown) => "Unknown update error",
            (Locale::ZhCn, StringKey::OpenHistoryShortcutDescription) => "打开流光剪历史",
            (Locale::EnUs, StringKey::OpenHistoryShortcutDescription) => "Open Luma Clip history",
            (Locale::ZhCn, StringKey::CapabilityHotkeyNotRegistered) => "全局快捷键尚未注册",
            (Locale::EnUs, StringKey::CapabilityHotkeyNotRegistered) => {
                "The global shortcut is not registered yet"
            }
            (Locale::ZhCn, StringKey::CapabilityHotkeyConflict) => "快捷键已被其他应用占用",
            (Locale::EnUs, StringKey::CapabilityHotkeyConflict) => {
                "The global shortcut is already in use"
            }
            (Locale::ZhCn, StringKey::CapabilityHotkeyUnavailable) => "全局快捷键暂时不可用",
            (Locale::EnUs, StringKey::CapabilityHotkeyUnavailable) => {
                "Global shortcuts are temporarily unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityClipboardBoundaryNotConnected) => {
                "当前平台未接入剪切板边界"
            }
            (Locale::EnUs, StringKey::CapabilityClipboardBoundaryNotConnected) => {
                "The clipboard interface is not connected on this platform"
            }
            (Locale::ZhCn, StringKey::CapabilityGlobalHotkeyBoundaryNotConnected) => {
                "当前平台未接入全局快捷键边界"
            }
            (Locale::EnUs, StringKey::CapabilityGlobalHotkeyBoundaryNotConnected) => {
                "The global shortcut interface is not connected on this platform"
            }
            (Locale::ZhCn, StringKey::CapabilityAutoPasteBoundaryNotConnected) => {
                "当前平台未接入自动粘贴边界"
            }
            (Locale::EnUs, StringKey::CapabilityAutoPasteBoundaryNotConnected) => {
                "The automatic paste interface is not connected on this platform"
            }
            (Locale::ZhCn, StringKey::CapabilityForegroundWindowBoundaryNotConnected) => {
                "当前平台未接入前台窗口边界"
            }
            (Locale::EnUs, StringKey::CapabilityForegroundWindowBoundaryNotConnected) => {
                "The foreground window interface is not connected on this platform"
            }
            (Locale::ZhCn, StringKey::CapabilityHostProbedSeparately) => "该能力由宿主应用单独探测",
            (Locale::EnUs, StringKey::CapabilityHostProbedSeparately) => {
                "This capability is probed separately by the host app"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardProbing) => {
                "macOS 剪切板能力正在后台探测"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardProbing) => {
                "macOS clipboard capability is being probed in the background"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAccessibilityProbing) => {
                "macOS Accessibility 授权状态正在后台探测"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAccessibilityProbing) => {
                "macOS Accessibility permission is being probed in the background"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAutoPasteProbing) => {
                "macOS 自动粘贴能力正在后台探测"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAutoPasteProbing) => {
                "macOS automatic paste capability is being probed in the background"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosSourceAppProbing) => {
                "macOS 来源应用能力正在后台探测"
            }
            (Locale::EnUs, StringKey::CapabilityMacosSourceAppProbing) => {
                "macOS source app capability is being probed in the background"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosForegroundWindowProbing) => {
                "macOS 原前台窗口能力正在后台探测"
            }
            (Locale::EnUs, StringKey::CapabilityMacosForegroundWindowProbing) => {
                "macOS foreground window capability is being probed in the background"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAccessibilityRequired) => {
                "未获得 macOS Accessibility 辅助功能权限"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAccessibilityRequired) => {
                "Accessibility permission is required"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAccessibilityUnverifiable) => {
                "当前构建无法独立确认 macOS Accessibility 授权"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAccessibilityUnverifiable) => {
                "This build cannot verify Accessibility permission"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAccessibilityUnavailable) => {
                "macOS Accessibility 授权状态当前不可用"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAccessibilityUnavailable) => {
                "macOS Accessibility permission status is currently unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosPasteboardUnavailable) => {
                "当前会话无法访问 NSPasteboard"
            }
            (Locale::EnUs, StringKey::CapabilityMacosPasteboardUnavailable) => {
                "NSPasteboard is unavailable in the current session"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosPasteboardFallbackPlainTextOnly) => {
                "AppKit NSPasteboard 不可用，无法安全读取剪切板敏感声明；pbpaste/pbcopy 仅保留纯文本写回"
            }
            (Locale::EnUs, StringKey::CapabilityMacosPasteboardFallbackPlainTextOnly) => {
                "AppKit NSPasteboard is unavailable; clipboard sensitivity markers cannot be read safely and pbpaste/pbcopy only support plain-text writeback"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosPasteboardProbingInBackground) => {
                "AppKit NSPasteboard 不可用；外部命令能力由后台能力探测线程确认"
            }
            (Locale::EnUs, StringKey::CapabilityMacosPasteboardProbingInBackground) => {
                "AppKit NSPasteboard is unavailable; command fallback capabilities are being probed in the background"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosNoClipboardBoundary) => {
                "未找到可用的 NSPasteboard、pbpaste 或 pbcopy 剪切板边界"
            }
            (Locale::EnUs, StringKey::CapabilityMacosNoClipboardBoundary) => {
                "No usable macOS clipboard interface is available"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAutoPasteRequiresAccessibility) => {
                "自动粘贴需要可独立确认的 macOS Accessibility 授权"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAutoPasteRequiresAccessibility) => {
                "Automatic paste requires Accessibility permission"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAutoPasteOsascriptUnavailable) => {
                "未找到 osascript 自动粘贴边界"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAutoPasteOsascriptUnavailable) => {
                "The osascript automatic paste helper is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAutoPasteSystemEventsUnavailable) => {
                "System Events 自动化查询不可用"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAutoPasteSystemEventsUnavailable) => {
                "System Events automation is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAutoPasteProbingInBackground) => {
                "macOS 自动化能力由后台能力探测线程确认"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAutoPasteProbingInBackground) => {
                "macOS automation capability is being probed in the background"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosAutoPasteUnavailable) => {
                "macOS 自动粘贴能力当前不可用"
            }
            (Locale::EnUs, StringKey::CapabilityMacosAutoPasteUnavailable) => {
                "macOS automatic paste capability is currently unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosSourceAppUnavailable) => {
                "macOS 来源应用信息当前不可用"
            }
            (Locale::EnUs, StringKey::CapabilityMacosSourceAppUnavailable) => {
                "macOS source app information is currently unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosForegroundAppUnavailable) => {
                "NSWorkspace 未返回当前前台应用"
            }
            (Locale::EnUs, StringKey::CapabilityMacosForegroundAppUnavailable) => {
                "macOS did not return the current foreground application"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardHelperUnavailable) => {
                "macOS 剪切板 helper 不可用"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardHelperUnavailable) => {
                "The macOS clipboard helper is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardHelperTimedOut) => {
                "macOS 剪切板 helper 请求超时"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardHelperTimedOut) => {
                "The macOS clipboard helper request timed out"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardHelperProtocolError) => {
                "macOS 剪切板 helper 响应无效"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardHelperProtocolError) => {
                "The macOS clipboard helper returned an invalid response"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardHelperProcessFailed) => {
                "macOS 剪切板 helper 进程不可用"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardHelperProcessFailed) => {
                "The macOS clipboard helper process is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardHelperQuarantined) => {
                "当前变化版本读取失败，等待下一次剪切板变化"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardHelperQuarantined) => {
                "Reading the current clipboard revision failed; waiting for the next change"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardUnavailable) => {
                "macOS 剪切板当前不可用"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardUnavailable) => {
                "The macOS clipboard is currently unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardReadFailed) => {
                "无法读取 macOS 剪切板"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardReadFailed) => {
                "Unable to read the macOS clipboard"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardWriteFailed) => {
                "无法写入 macOS 剪切板"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardWriteFailed) => {
                "Unable to write to the macOS clipboard"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardWriteOutcomeUnknown) => {
                "无法确认 macOS 剪切板写回结果"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardWriteOutcomeUnknown) => {
                "Unable to confirm the macOS clipboard writeback result"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardSizeLimitExceeded) => {
                "剪切板对象超过单项大小限制"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardSizeLimitExceeded) => {
                "The clipboard item exceeds the per-item size limit"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardMetadataLimitExceeded) => {
                "剪切板元数据超过大小限制"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardMetadataLimitExceeded) => {
                "Clipboard metadata exceeds the size limit"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardItemLimitExceeded) => {
                "剪切板条目数量超过限制"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardItemLimitExceeded) => {
                "The clipboard item count exceeds the limit"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosClipboardTypeLimitExceeded) => {
                "剪切板类型数量超过限制"
            }
            (Locale::EnUs, StringKey::CapabilityMacosClipboardTypeLimitExceeded) => {
                "The clipboard type count exceeds the limit"
            }
            (Locale::ZhCn, StringKey::CapabilityMacosHotkeyLoopNotConnected) => {
                "macOS 原生热键端口等待宿主消息循环接入"
            }
            (Locale::EnUs, StringKey::CapabilityMacosHotkeyLoopNotConnected) => {
                "The macOS global shortcut service is not connected"
            }
            (Locale::ZhCn, StringKey::CapabilityWindowsPowerShellUnavailable) => {
                "未找到 powershell.exe 系统边界"
            }
            (Locale::EnUs, StringKey::CapabilityWindowsPowerShellUnavailable) => {
                "PowerShell is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityWindowsHotkeyLoopNotConnected) => {
                "Windows 原生热键端口等待宿主消息循环接入"
            }
            (Locale::EnUs, StringKey::CapabilityWindowsHotkeyLoopNotConnected) => {
                "The Windows global shortcut service is not connected"
            }
            (Locale::ZhCn, StringKey::CapabilityX11DisplayUnavailable) => {
                "当前进程没有可用的 X11 DISPLAY"
            }
            (Locale::EnUs, StringKey::CapabilityX11DisplayUnavailable) => {
                "X11 DISPLAY is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityX11XselOnlyMissingXclip) => {
                "仅找到 xsel，无法可靠查询 X11 敏感声明，需要 xclip"
            }
            (Locale::EnUs, StringKey::CapabilityX11XselOnlyMissingXclip) => {
                "Only xsel is available; xclip is required to check X11 sensitivity markers"
            }
            (Locale::ZhCn, StringKey::CapabilityX11ClipboardCommandUnavailable) => {
                "未找到 xclip 或 xsel 剪切板命令"
            }
            (Locale::EnUs, StringKey::CapabilityX11ClipboardCommandUnavailable) => {
                "xclip or xsel is required for clipboard access"
            }
            (Locale::ZhCn, StringKey::CapabilityX11XdotoolUnavailable) => {
                "未找到 xdotool，窗口恢复和自动粘贴不可用"
            }
            (Locale::EnUs, StringKey::CapabilityX11XdotoolUnavailable) => {
                "xdotool is required for window restore and automatic paste"
            }
            (Locale::ZhCn, StringKey::CapabilityX11HotkeyLoopNotConnected) => {
                "X11 原生热键端口等待宿主消息循环接入"
            }
            (Locale::EnUs, StringKey::CapabilityX11HotkeyLoopNotConnected) => {
                "The X11 global shortcut service is not connected"
            }
            (Locale::ZhCn, StringKey::CapabilityWaylandNotWaylandSession) => {
                "当前进程不是 Wayland 会话"
            }
            (Locale::EnUs, StringKey::CapabilityWaylandNotWaylandSession) => {
                "This process is not running in a Wayland session"
            }
            (Locale::ZhCn, StringKey::CapabilityWaylandDataControlNotProbed) => {
                "尚未探测 data-control 协议"
            }
            (Locale::EnUs, StringKey::CapabilityWaylandDataControlNotProbed) => {
                "The Wayland data-control protocol has not been probed yet"
            }
            (Locale::ZhCn, StringKey::CapabilityWaylandDataControlProtocolUnavailable) => {
                "compositor 未发布 data-control 协议"
            }
            (Locale::EnUs, StringKey::CapabilityWaylandDataControlProtocolUnavailable) => {
                "The Wayland data-control protocol is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityWaylandWlClipboardUnavailable) => {
                "未找到可用的 wl-paste/wl-copy data-control 边界，保留手动复制路径"
            }
            (Locale::EnUs, StringKey::CapabilityWaylandWlClipboardUnavailable) => {
                "The wl-paste/wl-copy clipboard interface is unavailable. Copy manually"
            }
            (Locale::ZhCn, StringKey::CapabilityWaylandGlobalShortcutsNotProbed) => {
                "尚未探测 GlobalShortcuts portal"
            }
            (Locale::EnUs, StringKey::CapabilityWaylandGlobalShortcutsNotProbed) => {
                "The Wayland GlobalShortcuts portal has not been probed yet"
            }
            (Locale::ZhCn, StringKey::CapabilityWaylandGlobalShortcutsNotIntegrated) => {
                "Wayland GlobalShortcuts portal 尚未接入，保留手动打开路径"
            }
            (Locale::EnUs, StringKey::CapabilityWaylandGlobalShortcutsNotIntegrated) => {
                "The Wayland GlobalShortcuts portal is not connected yet. Open history manually"
            }
            (Locale::ZhCn, StringKey::CapabilityWaylandGlobalShortcutsUnavailable) => {
                "GlobalShortcuts portal 不可用"
            }
            (Locale::EnUs, StringKey::CapabilityWaylandGlobalShortcutsUnavailable) => {
                "The Wayland GlobalShortcuts portal is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityWaylandAutoPasteUnsupported) => {
                "Wayland compositor 安全策略不保证自动粘贴，请手动粘贴"
            }
            (Locale::EnUs, StringKey::CapabilityWaylandAutoPasteUnsupported) => {
                "The Wayland compositor does not guarantee automatic paste. Paste manually"
            }
            (Locale::ZhCn, StringKey::CapabilityWaylandForegroundRestoreUnsupported) => {
                "Wayland 不提供可靠的原前台窗口恢复接口"
            }
            (Locale::EnUs, StringKey::CapabilityWaylandForegroundRestoreUnsupported) => {
                "Wayland does not provide reliable foreground window restoration"
            }
            (Locale::ZhCn, StringKey::CapabilityClipboardPermissionUnavailable) => {
                "剪切板权限不可用"
            }
            (Locale::EnUs, StringKey::CapabilityClipboardPermissionUnavailable) => {
                "Clipboard permission is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityAutoPastePermissionUnavailable) => {
                "自动粘贴权限不可用"
            }
            (Locale::EnUs, StringKey::CapabilityAutoPastePermissionUnavailable) => {
                "Automatic paste permission is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityForegroundRestoreUnavailable) => {
                "前台窗口恢复不可用"
            }
            (Locale::EnUs, StringKey::CapabilityForegroundRestoreUnavailable) => {
                "Foreground window restoration is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilitySourceAppUnavailable) => "来源应用信息不可用",
            (Locale::EnUs, StringKey::CapabilitySourceAppUnavailable) => {
                "Source application information is unavailable"
            }
            (Locale::ZhCn, StringKey::CapabilityWindowPropertiesUnavailable) => "窗口属性不可见",
            (Locale::EnUs, StringKey::CapabilityWindowPropertiesUnavailable) => {
                "The window properties are not visible"
            }
            (Locale::ZhCn, StringKey::CapabilityUnknown) => "原因不可用",
            (Locale::EnUs, StringKey::CapabilityUnknown) => "reason unavailable",
        }
    }

    /// 使用占位符值填充本地化模板
    ///
    /// @param key 文本模板键
    /// @param values 占位符名称与替换值列表
    /// @return 替换后的本地化文本
    pub fn template(self, key: StringKey, values: &[(&str, &str)]) -> String {
        let mut text = self.text(key).to_owned();
        for (name, value) in values {
            let placeholder = format!("{{{name}}}");
            text = text.replace(&placeholder, value);
        }
        text
    }

    /// 使用稳定错误码填充本地化模板
    ///
    /// @param key 文本模板键
    /// @param code 稳定错误码
    /// @return 替换错误码后的本地化文本
    pub fn format_code(self, key: StringKey, code: &str) -> String {
        self.template(key, &[("code", code)])
    }

    /// 返回指定领域错误码的本地化消息
    pub fn error_message(self, code: ErrorCode) -> &'static str {
        self.text(error_code_key(code))
    }

    /// 返回指定自动粘贴失败原因的本地化文案
    pub fn paste_failure_message(self, reason: PasteFailureReason) -> &'static str {
        self.text(paste_failure_reason_key(reason))
    }

    /// 返回指定更新错误码的本地化文案
    pub fn update_error_message(self, code: UpdateErrorCode) -> &'static str {
        self.text(update_error_code_key(code))
    }

    /// 格式化当前在线更新状态为完整的本地化用户文案
    pub fn update_status_text(self, state: &UpdateState, in_place_supported: bool) -> String {
        match state {
            UpdateState::Idle => self.text(StringKey::UpdateIdle).to_owned(),
            UpdateState::Checking => self.text(StringKey::UpdateChecking).to_owned(),
            UpdateState::UpToDate => self.text(StringKey::UpdateUpToDate).to_owned(),
            UpdateState::Available(release) => {
                let headline =
                    self.template(StringKey::UpdateAvailable, &[("version", &release.version)]);
                if in_place_supported {
                    headline
                } else {
                    let hint = self.template(
                        StringKey::UpdateUnsupportedInPlaceHint,
                        &[("url", &release.release_url)],
                    );
                    format!("{headline}; {hint}")
                }
            }
            UpdateState::Downloading {
                version,
                downloaded_bytes,
                total_bytes,
            } => {
                let downloaded = format_byte_size(*downloaded_bytes);
                match total_bytes {
                    Some(total) => {
                        let total_text = format_byte_size(*total);
                        self.template(
                            StringKey::UpdateDownloadingProgress,
                            &[
                                ("version", version),
                                ("downloaded", &downloaded),
                                ("total", &total_text),
                            ],
                        )
                    }
                    None => self.template(
                        StringKey::UpdateDownloadingBytes,
                        &[("version", version), ("downloaded", &downloaded)],
                    ),
                }
            }
            UpdateState::Verifying { version } => {
                self.template(StringKey::UpdateVerifying, &[("version", version)])
            }
            UpdateState::Applying { version } => {
                self.template(StringKey::UpdateApplying, &[("version", version)])
            }
            UpdateState::Failed { code, release_url } => {
                let reason = self.update_error_message(*code);
                let message = self.template(StringKey::UpdateFailedStatus, &[("reason", reason)]);
                match release_url {
                    Some(url) => {
                        let hint = self.template(StringKey::UpdateReleaseLinkHint, &[("url", url)]);
                        format!("{message}; {hint}")
                    }
                    None => message,
                }
            }
        }
    }

    /// 返回指定能力不可用原因的本地化文案
    pub fn capability_unavailable_message(
        self,
        reason: CapabilityUnavailableReason,
    ) -> &'static str {
        self.text(capability_unavailable_reason_key(reason))
    }

    /// 使用数量填充本地化模板
    ///
    /// @param key 文本模板键
    /// @param count 条目数量
    /// @return 替换数量后的本地化文本
    pub fn format_count(self, key: StringKey, count: usize) -> String {
        let value = count.to_string();
        self.template(key, &[("count", value.as_str())])
    }
}

/// Library 页面维护动作的焦点目标
///
/// 行级维护动作保留结果索引，全局维护动作对应页面工具栏和确认层中的按钮
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryActionTarget {
    /// 切换指定结果行的批量选择状态
    ToggleSelection {
        /// 结果在 Library 列表中的索引
        index: usize,
    },
    /// 固定或取消固定指定结果
    TogglePinned {
        /// 结果在 Library 列表中的索引
        index: usize,
    },
    /// 删除指定结果
    DeleteResult {
        /// 结果在 Library 列表中的索引
        index: usize,
    },
    /// 忽略指定结果的来源应用
    IgnoreSource {
        /// 结果在 Library 列表中的索引
        index: usize,
    },
    /// 删除当前已批量选中的结果
    DeleteSelected,
    /// 撤销最近一次删除
    UndoDelete,
    /// 清空未固定历史
    ClearHistory,
    /// 请求清空全部历史并进入确认层
    ClearAll,
    /// 确认清空全部历史
    ConfirmClearAll,
    /// 取消清空全部历史
    CancelClearAll,
    /// 关闭 Library 页面
    Close,
}

impl LibraryActionTarget {
    /// 返回行级维护动作对应的 Library 结果索引
    ///
    /// @return 行级动作返回结果索引，全局动作返回 `None`
    pub(crate) fn row_index(self) -> Option<usize> {
        match self {
            Self::ToggleSelection { index }
            | Self::TogglePinned { index }
            | Self::DeleteResult { index }
            | Self::IgnoreSource { index } => Some(index),
            _ => None,
        }
    }

    /// 将行级维护动作移动到指定结果行
    ///
    /// @param index 新的结果索引
    /// @return 行级动作返回迁移后的目标，全局动作返回 `None`
    pub(crate) fn at_row(self, index: usize) -> Option<Self> {
        match self {
            Self::ToggleSelection { .. } => Some(Self::ToggleSelection { index }),
            Self::TogglePinned { .. } => Some(Self::TogglePinned { index }),
            Self::DeleteResult { .. } => Some(Self::DeleteResult { index }),
            Self::IgnoreSource { .. } => Some(Self::IgnoreSource { index }),
            _ => None,
        }
    }
}

/// 快速选择器与 Library 页面使用的焦点目标
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusTarget {
    /// 搜索输入框
    Search,
    /// 锁定按钮
    Lock,
    /// 历史结果条目及其索引
    Result(usize),
    /// 预览区域
    Preview,
    /// Library 页面的维护动作
    LibraryAction(LibraryActionTarget),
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
    /// 锁定或解锁快速选择器
    ToggleLock,
    /// 删除当前条目
    Delete,
    /// 撤销最近一次删除
    UndoDelete,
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
    /// 已加载结果不足以继续向下移动，需要从服务层给出的下一页偏移继续取结果
    LoadMore { offset: u32 },
    /// 关闭选择器
    Close,
    /// 选择条目
    Select { id: i64, mode: PasteMode },
    /// 切换条目固定状态
    TogglePinned { id: i64 },
    /// 快速选择器锁定状态变化
    ToggleLock { locked: bool },
    /// 删除条目
    Delete { id: i64 },
    /// 撤销最近一次删除
    UndoDelete,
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
    /// 点击快速选择器锁定按钮
    ToggleLock,
    /// 点击条目删除按钮
    DeleteResult { index: usize },
    /// 点击条目批量选择按钮
    ToggleSelection { index: usize },
    /// 删除当前已批量选中的条目
    DeleteSelected,
    /// 点击删除撤销按钮
    UndoDelete,
    /// 忽略条目的来源应用
    IgnoreSource { index: usize },
    /// 设置 Library 内容类型筛选
    SetLibraryKindFilter(Option<ClipKind>),
    /// 设置 Library 固定状态筛选
    SetLibraryPinnedFilter(PinnedFilter),
    /// 重置 Library 搜索与全部筛选条件
    ResetLibraryFilters,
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
    /// 快速选择器是否被用户锁定以在失焦后保持打开
    picker_locked: bool,
    /// 服务层返回的下一页偏移，`None` 表示已加载全部结果
    next_offset: Option<u32>,
    /// 当前预览条目标识，避免焦点移到预览区后丢失来源条目
    preview_record_id: Option<i64>,
    /// 最近一次删除是否可撤销
    pub delete_undo_available: bool,
    /// 最近一次删除可撤销的条目数量
    pub delete_undo_count: usize,
    /// Library 页面最近聚焦的结果行索引，用于返回行级维护动作时恢复位置
    library_focus_row: usize,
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
            picker_locked: false,
            next_offset: None,
            preview_record_id: None,
            delete_undo_available: false,
            delete_undo_count: 0,
            library_focus_row: 0,
        }
    }
}

impl QuickPickerState {
    /// 设置搜索框文本
    ///
    /// @param text 新的搜索文本
    pub fn set_search_text(&mut self, text: impl Into<String>) {
        self.search_text = text.into();
        self.preview_visible = false;
        self.preview_record_id = None;
        self.focused = FocusTarget::Search;
        self.next_offset = None;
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
        self.picker_locked = false;
        self.next_offset = None;
        self.preview_record_id = None;
        PickerAction::FocusChanged(self.focused)
    }

    /// 判断快速选择器是否处于锁定状态
    ///
    /// @return 锁定后失焦保持打开时返回 `true`
    pub fn is_locked(&self) -> bool {
        self.picker_locked
    }

    /// 设置快速选择器锁定状态
    ///
    /// @param locked 是否锁定
    pub fn set_locked(&mut self, locked: bool) {
        self.picker_locked = locked;
    }

    /// 切换快速选择器锁定状态
    ///
    /// @return 更新后的锁定状态变化动作
    pub fn toggle_lock(&mut self) -> PickerAction {
        self.picker_locked = !self.picker_locked;
        PickerAction::ToggleLock {
            locked: self.picker_locked,
        }
    }

    /// 关闭快速选择器并清除预览状态
    ///
    /// @return 关闭动作
    pub fn close(&mut self) -> PickerAction {
        self.preview_visible = false;
        self.plain_text_preview = false;
        self.preview_record_id = None;
        self.picker_locked = false;
        PickerAction::Close
    }

    /// 应用一页搜索结果
    ///
    /// @param page 应用服务返回的搜索页
    pub fn apply_search_page(&mut self, page: &SearchPage) {
        self.results = page.items.clone();
        self.next_offset = page.next_offset;
        if self
            .preview_record_id
            .is_some_and(|id| !self.results.iter().any(|record| record.id == id))
        {
            self.preview_visible = false;
            self.plain_text_preview = false;
            self.preview_record_id = None;
        }
        if self.results.is_empty() {
            self.focused = FocusTarget::Search;
        } else if let FocusTarget::Result(index) = self.focused {
            self.focused = FocusTarget::Result(index.min(self.results.len() - 1));
        } else if matches!(self.focused, FocusTarget::Preview) && !self.preview_visible {
            self.focused = FocusTarget::Result(0);
        }
        self.focus_visible = true;
    }

    /// 把下一页结果追加到已加载列表
    ///
    /// 只更新选择器自身，避免分页片段覆盖 Library 持有的完整结果集
    ///
    /// @param page 应用服务返回的下一页结果
    pub fn append_search_page(&mut self, page: &SearchPage) {
        for record in page.items.iter() {
            // 两次检索之间排序可能变化，同一标识的结果只保留首次出现的一份
            if !self.results.iter().any(|item| item.id == record.id) {
                self.results.push(record.clone());
            }
        }
        self.next_offset = page.next_offset;
        self.focus_visible = true;
    }

    /// 读取当前焦点
    ///
    /// @return 当前焦点目标
    pub fn focus(&self) -> FocusTarget {
        self.focused
    }

    /// 读取服务层返回的下一页偏移
    ///
    /// @return 还有更多结果时返回下一页偏移，已加载全部结果时返回 `None`
    pub fn next_offset(&self) -> Option<u32> {
        self.next_offset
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
            KeyInput::Enter if matches!(self.focused, FocusTarget::Lock) => self.toggle_lock(),
            KeyInput::Enter | KeyInput::ShiftEnter
                if matches!(
                    self.focused,
                    FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
                ) =>
            {
                self.undo_delete()
            }
            KeyInput::Enter => self.select(PasteMode::Default),
            KeyInput::ShiftEnter => self.select(PasteMode::PlainText),
            KeyInput::ToggleLock => self.toggle_lock(),
            KeyInput::Space => {
                if matches!(self.focused, FocusTarget::Lock) {
                    return self.toggle_lock();
                }
                if matches!(
                    self.focused,
                    FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
                ) {
                    return self.undo_delete();
                }
                if matches!(self.focused, FocusTarget::Result(_)) {
                    self.preview_record_id = self.focused_record().map(|record| record.id);
                    self.preview_visible = true;
                    self.plain_text_preview = false;
                    self.focused = FocusTarget::Preview;
                }
                PickerAction::Noop
            }
            KeyInput::ShiftSpace => {
                if matches!(self.focused, FocusTarget::Result(_)) {
                    self.preview_record_id = self.focused_record().map(|record| record.id);
                    self.preview_visible = true;
                    self.plain_text_preview = true;
                    self.focused = FocusTarget::Preview;
                }
                PickerAction::Noop
            }
            KeyInput::Escape => self.close(),
            KeyInput::TogglePinned => self.toggle_pinned(),
            KeyInput::Delete => self.delete(),
            KeyInput::UndoDelete => self.undo_delete(),
            KeyInput::Tab => self.cycle_focus(1),
            KeyInput::ShiftTab => self.cycle_focus(-1),
        }
    }

    /// 返回当前预览中的历史条目
    ///
    /// @return 未显示预览或条目已从结果中移除时返回 `None`
    pub fn preview_record(&self) -> Option<&ClipRecord> {
        if !self.preview_visible {
            return None;
        }
        let id = self.preview_record_id?;
        self.results.iter().find(|record| record.id == id)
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
            PointerInput::ToggleLock => {
                self.focused = FocusTarget::Lock;
                self.focus_visible = true;
                self.toggle_lock()
            }
            PointerInput::DeleteResult { index } => {
                self.focus_result(index);
                self.delete()
            }
            PointerInput::UndoDelete => self.undo_delete(),
            PointerInput::ToggleSelection { .. }
            | PointerInput::DeleteSelected
            | PointerInput::IgnoreSource { .. }
            | PointerInput::SetLibraryKindFilter(_)
            | PointerInput::SetLibraryPinnedFilter(_)
            | PointerInput::ResetLibraryFilters => PickerAction::Noop,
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
        let kind = localizer.text(record_kind_key(record.kind));
        let source =
            record_source(record).unwrap_or_else(|| localizer.text(StringKey::UnknownSource));
        let copied_at = format_copy_time(record.created_at_ms)
            .unwrap_or_else(|| localizer.text(StringKey::UnknownTime).to_owned());
        Some(SemanticNode {
            name: record_accessibility_label(record, localizer.locale),
            description: format!(
                "{kind}, {}: {source}, {}: {copied_at}",
                localizer.text(StringKey::Source),
                localizer.text(StringKey::CopiedAt),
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
            FocusTarget::Lock => SemanticNode {
                name: localizer
                    .text(if self.picker_locked {
                        StringKey::UnlockPicker
                    } else {
                        StringKey::LockPicker
                    })
                    .into(),
                description: localizer
                    .text(if self.picker_locked {
                        StringKey::PickerLocked
                    } else {
                        StringKey::PickerUnlocked
                    })
                    .into(),
            },
            FocusTarget::Preview => SemanticNode {
                name: localizer.text(StringKey::Preview).into(),
                description: localizer.text(StringKey::HistoryList).into(),
            },
            FocusTarget::LibraryAction(action) => {
                let pinned = action
                    .row_index()
                    .and_then(|index| self.results.get(index))
                    .is_some_and(|record| record.pinned);
                let key = match action {
                    LibraryActionTarget::ToggleSelection { .. } => StringKey::SelectItem,
                    LibraryActionTarget::TogglePinned { .. } if pinned => StringKey::Unpin,
                    LibraryActionTarget::TogglePinned { .. } => StringKey::Pin,
                    LibraryActionTarget::DeleteResult { .. } => StringKey::Delete,
                    LibraryActionTarget::IgnoreSource { .. } => StringKey::IgnoreSource,
                    LibraryActionTarget::DeleteSelected => StringKey::DeleteSelected,
                    LibraryActionTarget::UndoDelete => StringKey::UndoDelete,
                    LibraryActionTarget::ClearHistory => StringKey::ClearHistory,
                    LibraryActionTarget::ClearAll => StringKey::ClearAll,
                    LibraryActionTarget::ConfirmClearAll => StringKey::Confirm,
                    LibraryActionTarget::CancelClearAll => StringKey::Cancel,
                    LibraryActionTarget::Close => StringKey::ClosePicker,
                };
                SemanticNode {
                    name: localizer.text(key).into(),
                    description: String::new(),
                }
            }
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
            FocusTarget::LibraryAction(action) => {
                action.row_index().map(|index| index as isize).unwrap_or(-1)
            }
            _ => -1,
        };
        let last = self.results.len() as isize - 1;
        // 向下越过已加载结果的末尾时继续拉取下一页，而不是把焦点卡在最后一条
        // 偏移取自服务层返回值，排序在两次检索间变化时不会重复请求同一段结果
        if delta > 0 && current >= last {
            if let Some(offset) = self.next_offset {
                return PickerAction::LoadMore { offset };
            }
        }
        let next = (current + delta).clamp(0, last) as usize;
        self.focus_result(next);
        PickerAction::FocusChanged(self.focused)
    }

    /// 在搜索框、结果、预览和锁定按钮之间循环焦点
    ///
    /// @param delta 循环方向
    /// @return 焦点变化动作
    fn cycle_focus(&mut self, delta: isize) -> PickerAction {
        self.cycle_focus_with_lock(delta, true)
    }

    /// 在 Library 的搜索框、维护动作、当前结果行操作和预览之间循环焦点
    ///
    /// Library 对虚拟列表使用单一活动行，Tab 只进入当前结果行的四个维护按钮，
    /// 方向键负责切换活动行，避免上万条结果产生线性增长的 Tab 停靠点
    ///
    /// @param delta 循环方向
    /// @param result_count Library 当前结果数量
    /// @param delete_undo_available 是否存在可用的删除撤销动作
    /// @param clear_all_confirmation_pending 是否正在显示清空全部确认层
    /// @return 焦点变化动作
    pub(crate) fn cycle_library_focus(
        &mut self,
        delta: isize,
        result_count: usize,
        delete_undo_available: bool,
        clear_all_confirmation_pending: bool,
    ) -> PickerAction {
        let clamped_row = self.library_focus_row.min(result_count.saturating_sub(1));
        let active_row = match self.focused {
            FocusTarget::Result(index) => index.min(result_count.saturating_sub(1)),
            FocusTarget::LibraryAction(action) => action
                .row_index()
                .map(|index| index.min(result_count.saturating_sub(1)))
                .unwrap_or(clamped_row),
            _ => clamped_row,
        };
        let mut stops = Vec::with_capacity(13);
        stops.push(FocusTarget::Search);
        if delete_undo_available {
            stops.push(FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete));
        }
        stops.push(FocusTarget::LibraryAction(
            LibraryActionTarget::DeleteSelected,
        ));
        stops.push(FocusTarget::LibraryAction(
            LibraryActionTarget::ClearHistory,
        ));
        stops.push(FocusTarget::LibraryAction(LibraryActionTarget::ClearAll));
        stops.push(FocusTarget::LibraryAction(LibraryActionTarget::Close));
        if result_count > 0 {
            stops.push(FocusTarget::Result(active_row));
            stops.push(FocusTarget::LibraryAction(
                LibraryActionTarget::ToggleSelection { index: active_row },
            ));
            stops.push(FocusTarget::LibraryAction(
                LibraryActionTarget::TogglePinned { index: active_row },
            ));
            stops.push(FocusTarget::LibraryAction(
                LibraryActionTarget::DeleteResult { index: active_row },
            ));
            stops.push(FocusTarget::LibraryAction(
                LibraryActionTarget::IgnoreSource { index: active_row },
            ));
        }
        stops.push(FocusTarget::Preview);
        if clear_all_confirmation_pending {
            stops.push(FocusTarget::LibraryAction(
                LibraryActionTarget::ConfirmClearAll,
            ));
            stops.push(FocusTarget::LibraryAction(
                LibraryActionTarget::CancelClearAll,
            ));
        }
        let current = match stops.iter().position(|target| *target == self.focused) {
            Some(index) => index as isize,
            None if delta > 0 => -1,
            None => stops.len() as isize,
        };
        let next = (current + delta).rem_euclid(stops.len() as isize) as usize;
        self.focused = stops[next];
        if let Some(index) = match self.focused {
            FocusTarget::Result(index) => Some(index),
            FocusTarget::LibraryAction(action) => action.row_index(),
            _ => None,
        } {
            self.library_focus_row = index;
        }
        self.focus_visible = true;
        PickerAction::FocusChanged(self.focused)
    }

    /// 在焦点槽位间循环移动，并按页面决定是否包含撤销、预览与锁定按钮
    ///
    /// @param delta 循环方向
    /// @param include_lock 是否包含快速选择器锁定按钮
    /// @return 焦点变化动作
    fn cycle_focus_with_lock(&mut self, delta: isize, include_lock: bool) -> PickerAction {
        let undo_slot = usize::from(self.delete_undo_available);
        let preview_slot = usize::from(self.preview_visible);
        let lock_slot = usize::from(include_lock);
        let count = 1 + undo_slot + self.results.len() + preview_slot + lock_slot;
        let result_start = 1 + undo_slot;
        let preview_index = result_start + self.results.len();
        let lock_index = preview_index + preview_slot;
        let current = match self.focused {
            FocusTarget::Search => 0,
            FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
                if self.delete_undo_available =>
            {
                1
            }
            FocusTarget::Result(index) => result_start + index,
            FocusTarget::Preview => preview_index,
            FocusTarget::Lock => lock_index,
            FocusTarget::LibraryAction(_) => 0,
        } as isize;
        let next = (current + delta).rem_euclid(count as isize) as usize;
        self.focused = if next == 0 {
            FocusTarget::Search
        } else if undo_slot == 1 && next == 1 {
            FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
        } else if next < preview_index {
            FocusTarget::Result(next - result_start)
        } else if preview_slot == 1 && next == preview_index {
            FocusTarget::Preview
        } else {
            FocusTarget::Lock
        };
        self.focus_visible = true;
        PickerAction::FocusChanged(self.focused)
    }

    /// 将焦点设置到指定结果
    ///
    /// @param index 结果索引
    fn focus_result(&mut self, index: usize) {
        if let Some(last) = self.results.len().checked_sub(1) {
            let index = index.min(last);
            self.focused = FocusTarget::Result(index);
            self.library_focus_row = index;
            self.focus_visible = true;
        }
    }

    /// 为当前结果生成选择动作
    ///
    /// @param mode 剪切板写回模式
    /// @return 选择动作或空动作
    fn select(&self, mode: PasteMode) -> PickerAction {
        match self.focused {
            FocusTarget::Lock => PickerAction::Noop,
            FocusTarget::Preview => self
                .preview_record()
                .map(|record| PickerAction::Select {
                    id: record.id,
                    mode,
                })
                .unwrap_or(PickerAction::Noop),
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
        self.focused_record()
            .map(|record| PickerAction::TogglePinned { id: record.id })
            .unwrap_or(PickerAction::Noop)
    }

    /// 为当前结果生成删除动作
    ///
    /// @return 删除动作或空动作
    fn delete(&self) -> PickerAction {
        self.focused_record()
            .map(|record| PickerAction::Delete { id: record.id })
            .unwrap_or(PickerAction::Noop)
    }

    /// 在存在删除撤销槽时生成撤销动作
    ///
    /// @return 可撤销时返回撤销动作，否则返回空动作
    fn undo_delete(&self) -> PickerAction {
        if self.delete_undo_available {
            PickerAction::UndoDelete
        } else {
            PickerAction::Noop
        }
    }

    /// 返回当前键盘焦点对应的历史条目
    ///
    /// @return 结果条目或正在预览的条目，焦点在搜索框时返回 `None`
    fn focused_record(&self) -> Option<&ClipRecord> {
        match self.focused {
            FocusTarget::Result(index) => self.results.get(index),
            FocusTarget::LibraryAction(action) => {
                action.row_index().and_then(|index| self.results.get(index))
            }
            FocusTarget::Preview => self.preview_record(),
            FocusTarget::Search | FocusTarget::Lock => None,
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
    /// 设置页当前获得键盘焦点的操作索引
    pub settings_focus_index: usize,
    /// 最近一次需要用户注意的操作状态
    pub status_message: Option<String>,
    /// 当前已注册的全局快捷键描述
    pub registered_hotkey: String,
    /// 设置页是否正在录入新的全局快捷键
    pub hotkey_input_active: bool,
    /// 设置页正在录入的全局快捷键草案
    pub hotkey_draft: String,
    /// 当前已忽略来源应用的确定性升序规范化列表
    pub ignored_source_apps: Vec<String>,
    /// 设置页是否正在录入新的忽略来源应用
    pub ignored_source_app_input_active: bool,
    /// 设置页正在录入的忽略来源应用草案
    pub ignored_source_app_draft: String,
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
            settings_focus_index: 0,
            status_message: None,
            registered_hotkey: String::new(),
            hotkey_input_active: false,
            hotkey_draft: String::new(),
            ignored_source_apps: Vec::new(),
            ignored_source_app_input_active: false,
            ignored_source_app_draft: String::new(),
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

    /// 进入全局快捷键录入状态
    ///
    /// 录入期间设置页不再响应普通快捷键导航，只接受文本输入与确认取消
    ///
    /// @param current 当前已注册的快捷键描述
    pub fn begin_hotkey_input(&mut self, current: impl Into<String>) {
        self.ignored_source_app_input_active = false;
        self.registered_hotkey = current.into();
        self.hotkey_draft.clear();
        self.hotkey_input_active = true;
        self.status_message = Some(self.localizer().text(StringKey::HotkeyPrompt).to_owned());
    }

    /// 取消全局快捷键录入状态
    pub fn cancel_hotkey_input(&mut self) {
        self.hotkey_input_active = false;
        self.hotkey_draft.clear();
        self.status_message = None;
    }

    /// 完成全局快捷键录入并记录新的快捷键描述
    ///
    /// @param shortcut 注册成功的快捷键描述
    pub fn finish_hotkey_input(&mut self, shortcut: impl Into<String>) {
        self.registered_hotkey = shortcut.into();
        self.hotkey_input_active = false;
        self.hotkey_draft.clear();
        self.status_message = Some(self.localizer().text(StringKey::HotkeyUpdated).to_owned());
    }

    /// 同步完整的规范化已忽略来源应用列表（确定性升序去重）
    ///
    /// @param apps 已忽略来源应用标识列表
    pub fn set_ignored_source_apps(&mut self, mut apps: Vec<String>) {
        apps.retain(|name| !name.is_empty());
        apps.sort();
        apps.dedup();
        self.ignored_source_apps = apps;
    }

    /// 进入忽略来源应用录入状态
    pub fn begin_ignored_source_app_input(&mut self) {
        self.hotkey_input_active = false;
        self.hotkey_draft.clear();
        self.ignored_source_app_input_active = true;
        self.status_message = Some(
            self.localizer()
                .text(StringKey::IgnoredSourceAppInputPrompt)
                .to_owned(),
        );
    }

    /// 取消忽略来源应用录入状态
    pub fn cancel_ignored_source_app_input(&mut self) {
        self.ignored_source_app_input_active = false;
        self.ignored_source_app_draft.clear();
        self.status_message = None;
    }

    /// 完成忽略来源应用录入并清空草案
    pub fn finish_ignored_source_app_input(&mut self) {
        self.ignored_source_app_input_active = false;
        self.ignored_source_app_draft.clear();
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

    /// 设置快速选择器锁定状态
    ///
    /// @param locked 是否锁定快速选择器
    pub fn set_picker_locked(&mut self, locked: bool) {
        self.picker.set_locked(locked);
    }

    /// 切换快速选择器锁定状态
    ///
    /// @return 锁定状态变化动作
    pub fn toggle_picker_lock(&mut self) -> PickerAction {
        self.picker.toggle_lock()
    }

    /// 重置 Library 页面的初始搜索焦点并清除临时预览状态
    pub(crate) fn reset_library_focus(&mut self) {
        self.picker.focused = FocusTarget::Search;
        self.picker.focus_visible = true;
        self.picker.preview_visible = false;
        self.picker.plain_text_preview = false;
        self.picker.preview_record_id = None;
        self.picker.library_focus_row = 0;
    }

    /// 在 Library 页面的搜索、维护动作和结果行之间循环焦点
    ///
    /// @param delta 循环方向
    /// @param result_count Library 当前结果数量
    /// @param delete_undo_available 是否存在可用的删除撤销动作
    /// @param clear_all_confirmation_pending 是否正在显示清空全部确认层
    /// @return 焦点变化动作
    pub(crate) fn cycle_library_focus(
        &mut self,
        delta: isize,
        result_count: usize,
        delete_undo_available: bool,
        clear_all_confirmation_pending: bool,
    ) -> PickerAction {
        self.picker.cycle_library_focus(
            delta,
            result_count,
            delete_undo_available,
            clear_all_confirmation_pending,
        )
    }

    /// 将 Library 行级维护动作移动到相邻结果行
    ///
    /// @param delta 行移动方向
    /// @param result_count Library 当前结果数量
    /// @return 焦点变化时返回对应动作，否则返回 `None`
    pub(crate) fn move_library_row_action(
        &mut self,
        delta: isize,
        result_count: usize,
    ) -> Option<PickerAction> {
        let FocusTarget::LibraryAction(action) = self.picker.focused else {
            return None;
        };
        let current = action.row_index()?;
        if result_count == 0 {
            return None;
        }
        let next = (current as isize + delta).clamp(0, result_count as isize - 1) as usize;
        let next_action = action.at_row(next)?;
        self.picker.focused = FocusTarget::LibraryAction(next_action);
        self.picker.library_focus_row = next;
        self.picker.focus_visible = true;
        Some(PickerAction::FocusChanged(self.picker.focused))
    }

    /// 直接设置 Library 逻辑焦点并同步活动结果行
    ///
    /// @param target 新的焦点目标
    pub(crate) fn set_library_focus(&mut self, target: FocusTarget) {
        self.picker.focused = target;
        self.picker.focus_visible = true;
        if let Some(row) = match target {
            FocusTarget::Result(index) => Some(index),
            FocusTarget::LibraryAction(action) => action.row_index(),
            _ => None,
        } {
            self.picker.library_focus_row = row;
        }
    }

    /// 返回 Library 最近聚焦的结果行索引
    ///
    /// @return 活动结果行索引
    pub(crate) fn library_focus_row(&self) -> usize {
        self.picker.library_focus_row
    }

    /// 在设置操作之间循环移动键盘焦点
    ///
    /// @param delta 移动方向
    /// @param count 设置操作总数
    pub fn cycle_settings_focus(&mut self, delta: isize, count: usize) {
        if count == 0 {
            self.settings_focus_index = 0;
            return;
        }
        self.settings_focus_index =
            (self.settings_focus_index as isize + delta).rem_euclid(count as isize) as usize;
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
        if self.picker.delete_undo_available {
            nodes.push(SemanticNode {
                name: localizer.text(StringKey::UndoDelete).into(),
                description: localizer.format_count(
                    StringKey::DeleteUndoAvailableStatus,
                    self.picker.delete_undo_count,
                ),
            });
        }
        nodes.extend(
            (0..self.picker.results.len()).filter_map(|index| self.semantic_name_for_result(index)),
        );
        if let Some(record) = self.picker.preview_record() {
            nodes.push(SemanticNode {
                name: localizer.text(StringKey::Preview).into(),
                description: truncate_summary(&record.preview, 120),
            });
        }
        nodes.push(
            self.picker
                .semantic_name_for_target(FocusTarget::Lock, localizer),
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
            UiEvent::ClipboardRestored(record) => {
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
            UiEvent::ClipboardDeleted { id } => {
                let removed_index = self
                    .picker
                    .results
                    .iter()
                    .position(|record| record.id == *id);
                self.picker.results.retain(|record| record.id != *id);
                let preview_deleted = self.picker.preview_record_id == Some(*id);
                if preview_deleted {
                    self.picker.preview_visible = false;
                    self.picker.plain_text_preview = false;
                    self.picker.preview_record_id = None;
                }
                if self.picker.results.is_empty() {
                    self.picker.focused = FocusTarget::Search;
                } else if preview_deleted {
                    // 预览条目被删除后聚焦到删除位置的相邻有效结果，避免焦点停留在已清除的预览区
                    let neighbor = removed_index
                        .unwrap_or(0)
                        .min(self.picker.results.len() - 1);
                    self.picker.focused = FocusTarget::Result(neighbor);
                } else if let FocusTarget::Result(index) = self.picker.focused {
                    // 删除尾部结果可能让焦点索引越界，夹紧到最后一条仍有效的结果
                    self.picker.focused =
                        FocusTarget::Result(index.min(self.picker.results.len() - 1));
                }
                self.picker.focus_visible = true;
            }
            UiEvent::DeleteUndoAvailable { count } => {
                self.picker.delete_undo_available = true;
                self.picker.delete_undo_count = *count;
                self.status_message = Some(
                    self.localizer()
                        .format_count(StringKey::DeleteUndoAvailableStatus, *count),
                );
            }
            UiEvent::DeleteUndoUnavailable => {
                self.picker.delete_undo_available = false;
                self.picker.delete_undo_count = 0;
                self.status_message = Some(
                    self.localizer()
                        .text(StringKey::DeleteUndoUnavailableStatus)
                        .to_owned(),
                );
                if matches!(
                    self.picker.focused,
                    FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete)
                ) {
                    self.picker.focused = if self.picker.results.is_empty() {
                        FocusTarget::Search
                    } else {
                        FocusTarget::Result(0)
                    };
                }
            }
            UiEvent::DeleteUndoCompleted { count } => {
                self.picker.delete_undo_available = false;
                self.picker.delete_undo_count = 0;
                self.status_message = Some(
                    self.localizer()
                        .format_count(StringKey::DeleteUndoCompletedStatus, *count),
                );
                if self.picker.results.is_empty() {
                    self.picker.focused = FocusTarget::Search;
                } else {
                    self.picker.focused = match self.picker.focused {
                        FocusTarget::Search => FocusTarget::Result(0),
                        FocusTarget::Result(index) => {
                            FocusTarget::Result(index.min(self.picker.results.len() - 1))
                        }
                        FocusTarget::LibraryAction(action) => FocusTarget::Result(
                            action
                                .row_index()
                                .unwrap_or(0)
                                .min(self.picker.results.len() - 1),
                        ),
                        FocusTarget::Preview => FocusTarget::Result(0),
                        FocusTarget::Lock => FocusTarget::Lock,
                    };
                }
                self.picker.focus_visible = true;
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
                self.status_message = Some(
                    self.localizer()
                        .text(StringKey::ClipboardUpdatedStatus)
                        .to_owned(),
                );
            }
            UiEvent::PasteCompleted { .. } => {
                self.status_message = Some(
                    self.localizer()
                        .text(StringKey::PasteCompletedStatus)
                        .to_owned(),
                );
            }
            UiEvent::PasteFailed { reason, .. } => {
                let reason = self.localizer().paste_failure_message(*reason);
                self.status_message = Some(
                    self.localizer()
                        .template(StringKey::PasteFailedStatus, &[("reason", reason)]),
                );
            }
            UiEvent::SourceAppIgnoreChanged {
                process_name,
                ignored,
            } => {
                if *ignored {
                    if !process_name.is_empty() && !self.ignored_source_apps.contains(process_name)
                    {
                        self.ignored_source_apps.push(process_name.clone());
                        self.ignored_source_apps.sort();
                        self.ignored_source_apps.dedup();
                    }
                } else {
                    self.ignored_source_apps.retain(|name| name != process_name);
                }
            }
            UiEvent::IgnoredSourceAppsChanged { apps } => {
                self.set_ignored_source_apps(apps.clone());
            }
            UiEvent::Error { code } => {
                self.status_message = Some(self.localizer().error_message(*code).to_owned())
            }
            _ => {}
        }
    }
}

/// 将领域错误码映射为可翻译字符串键
pub const fn error_code_key(code: ErrorCode) -> StringKey {
    match code {
        ErrorCode::AutoPasteFailed => StringKey::ErrorAutoPasteFailed,
        ErrorCode::AutoPasteUnavailable => StringKey::ErrorAutoPasteUnavailable,
        ErrorCode::BlockingPathForbidden => StringKey::ErrorBlockingPathForbidden,
        ErrorCode::CaptureActorCaptureQueueFull => StringKey::ErrorCaptureActorCaptureQueueFull,
        ErrorCode::CaptureActorInputChannelClosed => StringKey::ErrorCaptureActorInputChannelClosed,
        ErrorCode::CaptureUnsupported => StringKey::ErrorCaptureUnsupported,
        ErrorCode::ClearAllConfirmationRequired => StringKey::ErrorClearAllConfirmationRequired,
        ErrorCode::ClipNotFound => StringKey::ErrorClipNotFound,
        ErrorCode::ClipboardChangeMonitorUnavailable => {
            StringKey::ErrorClipboardChangeMonitorUnavailable
        }
        ErrorCode::ClipboardChangedDuringRead => StringKey::ErrorClipboardChangedDuringRead,
        ErrorCode::ClipboardIdle => StringKey::ErrorClipboardIdle,
        ErrorCode::ClipboardReadFailed => StringKey::ErrorClipboardReadFailed,
        ErrorCode::ClipboardSizeLimitExceeded => StringKey::ErrorClipboardSizeLimitExceeded,
        ErrorCode::ClipboardUnavailable => StringKey::ErrorClipboardUnavailable,
        ErrorCode::ClipboardWriteFailed => StringKey::ErrorClipboardWriteFailed,
        ErrorCode::ClipboardWriteProtocolViolation => {
            StringKey::ErrorClipboardWriteProtocolViolation
        }
        ErrorCode::ClipboardWriteUnavailable => StringKey::ErrorClipboardWriteUnavailable,
        ErrorCode::ForegroundCaptureFailed => StringKey::ErrorForegroundCaptureFailed,
        ErrorCode::ForegroundRestoreFailed => StringKey::ErrorForegroundRestoreFailed,
        ErrorCode::ForegroundUnavailable => StringKey::ErrorForegroundUnavailable,
        ErrorCode::HistoryDecodeFailed => StringKey::ErrorHistoryDecodeFailed,
        ErrorCode::HistoryDeleteFailed => StringKey::ErrorHistoryDeleteFailed,
        ErrorCode::HistoryMirrorAborted => StringKey::ErrorHistoryMirrorAborted,
        ErrorCode::HistoryOpenFailed => StringKey::ErrorHistoryOpenFailed,
        ErrorCode::HistoryReadFailed => StringKey::ErrorHistoryReadFailed,
        ErrorCode::HistoryRecovered => StringKey::ErrorHistoryRecovered,
        ErrorCode::HistorySearchFailed => StringKey::ErrorHistorySearchFailed,
        ErrorCode::HistoryUnavailable => StringKey::ErrorHistoryUnavailable,
        ErrorCode::HistoryWriteFailed => StringKey::ErrorHistoryWriteFailed,
        ErrorCode::HotkeyConflict => StringKey::ErrorHotkeyConflict,
        ErrorCode::HotkeyInvalid => StringKey::ErrorHotkeyInvalid,
        ErrorCode::HotkeyRegistrationFailed => StringKey::ErrorHotkeyRegistrationFailed,
        ErrorCode::HotkeyUnavailable => StringKey::ErrorHotkeyUnavailable,
        ErrorCode::MacosClipboardReadFailed => StringKey::ErrorMacosClipboardReadFailed,
        ErrorCode::MarkUsedFailed => StringKey::ErrorMarkUsedFailed,
        ErrorCode::NativeClipboardUnavailable => StringKey::ErrorNativeClipboardUnavailable,
        ErrorCode::NativePasteboardUnavailable => StringKey::ErrorNativePasteboardUnavailable,
        ErrorCode::PlatformCommandFailed => StringKey::ErrorPlatformCommandFailed,
        ErrorCode::PlatformCommandTimeout => StringKey::ErrorPlatformCommandTimeout,
        ErrorCode::PlainTextUnavailable => StringKey::ErrorPlainTextUnavailable,
        ErrorCode::RichRejected => StringKey::ErrorRichRejected,
        ErrorCode::SettingsCorrupt => StringKey::ErrorSettingsCorrupt,
        ErrorCode::SettingsReadFailed => StringKey::ErrorSettingsReadFailed,
        ErrorCode::SettingsVersionUnsupported => StringKey::ErrorSettingsVersionUnsupported,
        ErrorCode::SettingsWriteFailed => StringKey::ErrorSettingsWriteFailed,
        ErrorCode::SourceAppInvalid => StringKey::ErrorSourceAppInvalid,
        ErrorCode::SourceIgnoreUnsupported => StringKey::ErrorSourceIgnoreUnsupported,
        ErrorCode::StartupDegraded => StringKey::ErrorStartupDegraded,
        ErrorCode::ThumbnailDegraded => StringKey::ErrorThumbnailDegraded,
        ErrorCode::ThumbnailGenerationUnavailable => StringKey::ErrorThumbnailGenerationUnavailable,
        ErrorCode::ThumbnailQueueFull => StringKey::ErrorThumbnailQueueFull,
        ErrorCode::ThumbnailScheduleFailed => StringKey::ErrorThumbnailScheduleFailed,
        ErrorCode::Unsupported => StringKey::ErrorUnsupported,
        ErrorCode::WaylandPortalEventStream => StringKey::ErrorWaylandPortalEventStream,
        ErrorCode::WindowGone => StringKey::ErrorWindowGone,
        ErrorCode::Unknown => StringKey::ErrorUnknown,
    }
}

/// 将自动粘贴失败原因映射为可翻译字符串键
pub const fn paste_failure_reason_key(reason: PasteFailureReason) -> StringKey {
    match reason {
        PasteFailureReason::AccessibilityRequired => StringKey::PasteFailureAccessibilityRequired,
        PasteFailureReason::PermissionDenied => StringKey::PasteFailurePermissionDenied,
        PasteFailureReason::AutomationUnavailable => StringKey::PasteFailureAutomationUnavailable,
        PasteFailureReason::ForegroundTargetMissing => {
            StringKey::PasteFailureForegroundTargetMissing
        }
        PasteFailureReason::ForegroundWindowGone => StringKey::PasteFailureForegroundWindowGone,
        PasteFailureReason::ForegroundRestoreFailed => {
            StringKey::PasteFailureForegroundRestoreFailed
        }
        PasteFailureReason::ForegroundUnavailable => StringKey::PasteFailureForegroundUnavailable,
        PasteFailureReason::WaylandUnsupported => StringKey::PasteFailureWaylandUnsupported,
        PasteFailureReason::AutoPasteUnavailable => StringKey::PasteFailureAutoPasteUnavailable,
        PasteFailureReason::AutoPasteFailed => StringKey::PasteFailureAutoPasteFailed,
        PasteFailureReason::Unknown => StringKey::PasteFailureUnknown,
    }
}

/// 将在线更新错误码映射为可翻译字符串键
pub const fn update_error_code_key(code: UpdateErrorCode) -> StringKey {
    match code {
        UpdateErrorCode::Disabled => StringKey::UpdateErrorDisabled,
        UpdateErrorCode::NetworkFailed => StringKey::UpdateErrorNetworkFailed,
        UpdateErrorCode::InvalidResponse => StringKey::UpdateErrorInvalidResponse,
        UpdateErrorCode::InsecureUrl => StringKey::UpdateErrorInsecureUrl,
        UpdateErrorCode::HostDisallowed => StringKey::UpdateErrorHostDisallowed,
        UpdateErrorCode::InvalidVersion => StringKey::UpdateErrorInvalidVersion,
        UpdateErrorCode::VersionNotNewer => StringKey::UpdateErrorVersionNotNewer,
        UpdateErrorCode::AssetMissing => StringKey::UpdateErrorAssetMissing,
        UpdateErrorCode::ChecksumMissing => StringKey::UpdateErrorChecksumMissing,
        UpdateErrorCode::ChecksumMismatch => StringKey::UpdateErrorChecksumMismatch,
        UpdateErrorCode::DownloadFailed => StringKey::UpdateErrorDownloadFailed,
        UpdateErrorCode::UnsupportedInstall => StringKey::UpdateErrorUnsupportedInstall,
        UpdateErrorCode::PermissionDenied => StringKey::UpdateErrorPermissionDenied,
        UpdateErrorCode::ApplyFailed => StringKey::UpdateErrorApplyFailed,
        UpdateErrorCode::Busy => StringKey::UpdateErrorBusy,
        UpdateErrorCode::Unknown => StringKey::UpdateErrorUnknown,
    }
}

/// 将字节数格式化为简明可读大小文本
fn format_byte_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / KB)
    } else {
        format!("{:.1} MB", bytes as f64 / MB)
    }
}

/// 提取可安全展示的有界稳定错误码
///
/// 只接受长度不超过 64、以小写 ASCII 字母开头且仅含小写字母、数字与下划线的标识，
/// 防止路径、剪贴板正文或原始系统说明被当作错误码回显
///
/// @param code 待检查的错误码
/// @return 合法时返回去除首尾空白后的稳定错误码，否则返回 `None`
pub(crate) fn stable_error_code(code: &str) -> Option<&str> {
    let trimmed = code.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    let mut chars = trimmed.chars();
    if !chars.next().is_some_and(|ch| ch.is_ascii_lowercase()) {
        return None;
    }
    chars
        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_')
        .then_some(trimmed)
}

/// 将强类型能力不可用原因映射为可翻译资源键
fn capability_unavailable_reason_key(reason: CapabilityUnavailableReason) -> StringKey {
    match reason {
        CapabilityUnavailableReason::HotkeyNotRegistered => {
            StringKey::CapabilityHotkeyNotRegistered
        }
        CapabilityUnavailableReason::HotkeyConflict => StringKey::CapabilityHotkeyConflict,
        CapabilityUnavailableReason::HotkeyUnavailable => StringKey::CapabilityHotkeyUnavailable,
        CapabilityUnavailableReason::ClipboardBoundaryNotConnected => {
            StringKey::CapabilityClipboardBoundaryNotConnected
        }
        CapabilityUnavailableReason::GlobalHotkeyBoundaryNotConnected => {
            StringKey::CapabilityGlobalHotkeyBoundaryNotConnected
        }
        CapabilityUnavailableReason::AutoPasteBoundaryNotConnected => {
            StringKey::CapabilityAutoPasteBoundaryNotConnected
        }
        CapabilityUnavailableReason::ForegroundWindowBoundaryNotConnected => {
            StringKey::CapabilityForegroundWindowBoundaryNotConnected
        }
        CapabilityUnavailableReason::HostProbedSeparately => {
            StringKey::CapabilityHostProbedSeparately
        }
        CapabilityUnavailableReason::MacosClipboardProbing => {
            StringKey::CapabilityMacosClipboardProbing
        }
        CapabilityUnavailableReason::MacosAccessibilityProbing => {
            StringKey::CapabilityMacosAccessibilityProbing
        }
        CapabilityUnavailableReason::MacosAutoPasteProbing => {
            StringKey::CapabilityMacosAutoPasteProbing
        }
        CapabilityUnavailableReason::MacosSourceAppProbing => {
            StringKey::CapabilityMacosSourceAppProbing
        }
        CapabilityUnavailableReason::MacosForegroundWindowProbing => {
            StringKey::CapabilityMacosForegroundWindowProbing
        }
        CapabilityUnavailableReason::MacosAccessibilityRequired => {
            StringKey::CapabilityMacosAccessibilityRequired
        }
        CapabilityUnavailableReason::MacosAccessibilityUnverifiable => {
            StringKey::CapabilityMacosAccessibilityUnverifiable
        }
        CapabilityUnavailableReason::MacosAccessibilityUnavailable => {
            StringKey::CapabilityMacosAccessibilityUnavailable
        }
        CapabilityUnavailableReason::MacosPasteboardUnavailable => {
            StringKey::CapabilityMacosPasteboardUnavailable
        }
        CapabilityUnavailableReason::MacosPasteboardFallbackPlainTextOnly => {
            StringKey::CapabilityMacosPasteboardFallbackPlainTextOnly
        }
        CapabilityUnavailableReason::MacosPasteboardProbingInBackground => {
            StringKey::CapabilityMacosPasteboardProbingInBackground
        }
        CapabilityUnavailableReason::MacosNoClipboardBoundary => {
            StringKey::CapabilityMacosNoClipboardBoundary
        }
        CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility => {
            StringKey::CapabilityMacosAutoPasteRequiresAccessibility
        }
        CapabilityUnavailableReason::MacosAutoPasteOsascriptUnavailable => {
            StringKey::CapabilityMacosAutoPasteOsascriptUnavailable
        }
        CapabilityUnavailableReason::MacosAutoPasteSystemEventsUnavailable => {
            StringKey::CapabilityMacosAutoPasteSystemEventsUnavailable
        }
        CapabilityUnavailableReason::MacosAutoPasteProbingInBackground => {
            StringKey::CapabilityMacosAutoPasteProbingInBackground
        }
        CapabilityUnavailableReason::MacosAutoPasteUnavailable => {
            StringKey::CapabilityMacosAutoPasteUnavailable
        }
        CapabilityUnavailableReason::MacosSourceAppUnavailable => {
            StringKey::CapabilityMacosSourceAppUnavailable
        }
        CapabilityUnavailableReason::MacosForegroundAppUnavailable => {
            StringKey::CapabilityMacosForegroundAppUnavailable
        }
        CapabilityUnavailableReason::MacosClipboardHelperUnavailable => {
            StringKey::CapabilityMacosClipboardHelperUnavailable
        }
        CapabilityUnavailableReason::MacosClipboardHelperTimedOut => {
            StringKey::CapabilityMacosClipboardHelperTimedOut
        }
        CapabilityUnavailableReason::MacosClipboardHelperProtocolError => {
            StringKey::CapabilityMacosClipboardHelperProtocolError
        }
        CapabilityUnavailableReason::MacosClipboardHelperProcessFailed => {
            StringKey::CapabilityMacosClipboardHelperProcessFailed
        }
        CapabilityUnavailableReason::MacosClipboardHelperQuarantined => {
            StringKey::CapabilityMacosClipboardHelperQuarantined
        }
        CapabilityUnavailableReason::MacosClipboardUnavailable => {
            StringKey::CapabilityMacosClipboardUnavailable
        }
        CapabilityUnavailableReason::MacosClipboardReadFailed => {
            StringKey::CapabilityMacosClipboardReadFailed
        }
        CapabilityUnavailableReason::MacosClipboardWriteFailed => {
            StringKey::CapabilityMacosClipboardWriteFailed
        }
        CapabilityUnavailableReason::MacosClipboardWriteOutcomeUnknown => {
            StringKey::CapabilityMacosClipboardWriteOutcomeUnknown
        }
        CapabilityUnavailableReason::MacosClipboardSizeLimitExceeded => {
            StringKey::CapabilityMacosClipboardSizeLimitExceeded
        }
        CapabilityUnavailableReason::MacosClipboardMetadataLimitExceeded => {
            StringKey::CapabilityMacosClipboardMetadataLimitExceeded
        }
        CapabilityUnavailableReason::MacosClipboardItemLimitExceeded => {
            StringKey::CapabilityMacosClipboardItemLimitExceeded
        }
        CapabilityUnavailableReason::MacosClipboardTypeLimitExceeded => {
            StringKey::CapabilityMacosClipboardTypeLimitExceeded
        }
        CapabilityUnavailableReason::MacosHotkeyLoopNotConnected => {
            StringKey::CapabilityMacosHotkeyLoopNotConnected
        }
        CapabilityUnavailableReason::WindowsPowerShellUnavailable => {
            StringKey::CapabilityWindowsPowerShellUnavailable
        }
        CapabilityUnavailableReason::WindowsHotkeyLoopNotConnected => {
            StringKey::CapabilityWindowsHotkeyLoopNotConnected
        }
        CapabilityUnavailableReason::X11DisplayUnavailable => {
            StringKey::CapabilityX11DisplayUnavailable
        }
        CapabilityUnavailableReason::X11XselOnlyMissingXclip => {
            StringKey::CapabilityX11XselOnlyMissingXclip
        }
        CapabilityUnavailableReason::X11ClipboardCommandUnavailable => {
            StringKey::CapabilityX11ClipboardCommandUnavailable
        }
        CapabilityUnavailableReason::X11XdotoolUnavailable => {
            StringKey::CapabilityX11XdotoolUnavailable
        }
        CapabilityUnavailableReason::X11HotkeyLoopNotConnected => {
            StringKey::CapabilityX11HotkeyLoopNotConnected
        }
        CapabilityUnavailableReason::WaylandNotWaylandSession => {
            StringKey::CapabilityWaylandNotWaylandSession
        }
        CapabilityUnavailableReason::WaylandDataControlNotProbed => {
            StringKey::CapabilityWaylandDataControlNotProbed
        }
        CapabilityUnavailableReason::WaylandDataControlProtocolUnavailable => {
            StringKey::CapabilityWaylandDataControlProtocolUnavailable
        }
        CapabilityUnavailableReason::WaylandWlClipboardUnavailable => {
            StringKey::CapabilityWaylandWlClipboardUnavailable
        }
        CapabilityUnavailableReason::WaylandGlobalShortcutsNotProbed => {
            StringKey::CapabilityWaylandGlobalShortcutsNotProbed
        }
        CapabilityUnavailableReason::WaylandGlobalShortcutsNotIntegrated => {
            StringKey::CapabilityWaylandGlobalShortcutsNotIntegrated
        }
        CapabilityUnavailableReason::WaylandGlobalShortcutsUnavailable => {
            StringKey::CapabilityWaylandGlobalShortcutsUnavailable
        }
        CapabilityUnavailableReason::WaylandAutoPasteUnsupported => {
            StringKey::CapabilityWaylandAutoPasteUnsupported
        }
        CapabilityUnavailableReason::WaylandForegroundRestoreUnsupported => {
            StringKey::CapabilityWaylandForegroundRestoreUnsupported
        }
        CapabilityUnavailableReason::ClipboardPermissionUnavailable => {
            StringKey::CapabilityClipboardPermissionUnavailable
        }
        CapabilityUnavailableReason::AutoPastePermissionUnavailable => {
            StringKey::CapabilityAutoPastePermissionUnavailable
        }
        CapabilityUnavailableReason::ForegroundRestoreUnavailable => {
            StringKey::CapabilityForegroundRestoreUnavailable
        }
        CapabilityUnavailableReason::SourceAppUnavailable => {
            StringKey::CapabilitySourceAppUnavailable
        }
        CapabilityUnavailableReason::WindowPropertiesUnavailable => {
            StringKey::CapabilityWindowPropertiesUnavailable
        }
        CapabilityUnavailableReason::Unknown => StringKey::CapabilityUnknown,
    }
}

/// 将强类型能力不可用原因转换为当前界面语言文案
///
/// @param locale 当前界面语言
/// @param reason 平台返回的强类型不可用原因
/// @return 面向用户的静态本地化文案
pub fn localized_unavailable_reason(
    locale: Locale,
    reason: CapabilityUnavailableReason,
) -> &'static str {
    Localizer::new(locale).capability_unavailable_message(reason)
}

/// 判断文本是否包含中日韩字符或全角标点
///
/// @param text 待检查文本
/// @return 包含需要本地化处理的中文等字符时返回 `true`
#[cfg(test)]
fn contains_cjk(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch,
            '\u{3000}'..='\u{303F}'
                | '\u{3040}'..='\u{30FF}'
                | '\u{3400}'..='\u{4DBF}'
                | '\u{4E00}'..='\u{9FFF}'
                | '\u{AC00}'..='\u{D7AF}'
                | '\u{F900}'..='\u{FAFF}'
                | '\u{FF00}'..='\u{FFEF}'
        )
    })
}

/// 按默认最近排序比较两个历史条目
///
/// @param left 左侧条目
/// @param right 右侧条目
/// @return 排序比较结果
fn compare_recent_records(left: &ClipRecord, right: &ClipRecord) -> Ordering {
    let left_activity = left
        .last_used_at_ms
        .unwrap_or(left.created_at_ms)
        .max(left.created_at_ms);
    let right_activity = right
        .last_used_at_ms
        .unwrap_or(right.created_at_ms)
        .max(right.created_at_ms);
    right_activity
        .cmp(&left_activity)
        .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
        .then_with(|| right.id.cmp(&left.id))
}

/// 将历史条目更新到默认最近排序位置并移除旧副本
///
/// @param records 待更新的历史条目列表
/// @param record 最新历史条目
fn upsert_recent_record(records: &mut Vec<ClipRecord>, record: &ClipRecord) {
    records.retain(|item| item.id != record.id);
    let insert_at = records
        .iter()
        .position(|item| compare_recent_records(record, item) == Ordering::Less)
        .unwrap_or(records.len());
    records.insert(insert_at, record.clone());
}

/// 截断屏幕阅读器摘要，避免超长正文阻塞导航
///
/// @param value 原始摘要
/// @param limit 最大字符数
/// @return 截断后的摘要
pub(crate) fn truncate_summary(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let summary: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{summary}…")
    } else {
        summary
    }
}

/// 返回历史条目类型对应的本地化字符串键
///
/// @param kind 历史条目类型
/// @return 类型字符串键
pub(crate) fn record_kind_key(kind: ClipKind) -> StringKey {
    match kind {
        ClipKind::Text => StringKey::TextItem,
        ClipKind::Html => StringKey::HtmlItem,
        ClipKind::Image => StringKey::ImageItem,
        ClipKind::FileUri => StringKey::FileItem,
    }
}

/// 返回历史条目来源应用的展示名称
///
/// @param item 历史条目
/// @return 来源应用可用时返回显示名称或进程标识
pub(crate) fn record_source(item: &ClipRecord) -> Option<&str> {
    item.source_app
        .as_ref()
        .and_then(|value| value.display_name.as_deref())
        .or_else(|| {
            item.source_app
                .as_ref()
                .map(|value| value.process_name.as_str())
        })
}

/// 生成不泄露敏感正文且不执行富文本标记的安全摘要
///
/// 敏感条目只返回隐藏说明，HTML 表示统一转换为纯文本后再截断
///
/// @param item 历史条目
/// @param plain_only 是否优先使用纯文本表示
/// @param representations 可选的内容表示集合
/// @param limit 最大字符数
/// @param localizer 本地化文本访问器
/// @return 可安全展示或朗读的摘要
pub(crate) fn safe_record_summary(
    item: &ClipRecord,
    plain_only: bool,
    representations: Option<&ClipboardRepresentations>,
    limit: usize,
    localizer: Localizer,
) -> String {
    if item.sensitive != SensitiveState::Normal {
        return localizer.text(StringKey::SensitiveSummaryHidden).to_owned();
    }
    let raw = if plain_only {
        item.plain_text
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| representations.and_then(|values| values.preview_source()))
            .unwrap_or_else(|| item.preview.clone())
    } else if !item.preview.is_empty() {
        item.preview.clone()
    } else {
        representations
            .and_then(|values| values.preview_source())
            .unwrap_or_default()
    };
    let plain = if item.kind == ClipKind::Html {
        ClipboardRepresentations::new([ClipboardRepresentation::Html(raw)])
            .preview_source()
            .unwrap_or_default()
    } else {
        raw
    };
    truncate_summary(&plain, limit)
}

/// 将 Unix 毫秒时间戳格式化为可读的 UTC 时间
///
/// 非法或超出支持范围的时间戳返回 `None`，由调用方使用本地化未知时间文案
///
/// @param created_at_ms 条目复制时间
/// @return 格式化为 `YYYY-MM-DD HH:MM:SS UTC` 的时间文本
pub(crate) fn format_copy_time(created_at_ms: i64) -> Option<String> {
    if created_at_ms < 0 {
        return None;
    }
    let total_seconds = created_at_ms / 1000;
    let days = total_seconds / 86_400;
    let seconds_of_day = total_seconds % 86_400;
    let shifted = days.checked_add(719_468)?;
    let era = shifted / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    if month <= 2 {
        year += 1;
    }
    if !(0..=9999).contains(&year) {
        return None;
    }
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC"
    ))
}

/// 将字节数格式化为紧凑可读的大小文本
///
/// @param bytes 字节数
/// @return 带单位的可读大小
#[cfg(any(feature = "native-gpui", test))]
fn format_size_bytes(bytes: usize) -> String {
    const KIB: usize = 1024;
    const MIB: usize = 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        format!("{:.1} KB", bytes as f64 / KIB as f64)
    } else {
        format!("{:.1} MB", bytes as f64 / MIB as f64)
    }
}

/// 计算历史条目在表示集合或记录字段中的字节数
///
/// @param item 历史条目
/// @param representations 可选的内容表示集合
/// @return 条目可展示的数据量
#[cfg(any(feature = "native-gpui", test))]
fn record_size_bytes(
    item: &ClipRecord,
    representations: Option<&ClipboardRepresentations>,
) -> usize {
    if let Some(values) = representations {
        if !values.is_empty() {
            return lumaclip_application::ClipboardObservation::with_representations(
                values.clone(),
                None,
                0,
            )
            .size_bytes();
        }
    }
    item.plain_text
        .as_ref()
        .map_or_else(|| item.preview.len(), String::len)
}

/// 生成包含类型、安全摘要、来源和复制时间的屏幕阅读器名称
///
/// @param item 历史条目
/// @param locale 当前界面语言
/// @return 可供屏幕阅读器读取的完整条目名称
pub(crate) fn record_accessibility_label(item: &ClipRecord, locale: Locale) -> String {
    let localizer = Localizer::new(locale);
    let kind = localizer.text(record_kind_key(item.kind));
    let summary = safe_record_summary(item, false, None, 120, localizer);
    let source = record_source(item).unwrap_or_else(|| localizer.text(StringKey::UnknownSource));
    let copied_at = format_copy_time(item.created_at_ms)
        .unwrap_or_else(|| localizer.text(StringKey::UnknownTime).to_owned());
    format!(
        "{kind}: {summary}, {}: {source}, {}: {copied_at}",
        localizer.text(StringKey::Source),
        localizer.text(StringKey::CopiedAt)
    )
}

/// 构造 Library 预览面的纯文本详情列表
///
/// 列表包含类型、安全摘要、来源、复制时间、格式数量、大小与隐私状态，
/// 敏感内容不展示正文，HTML 内容只以纯文本摘要出现
///
/// @param item 当前预览的历史条目
/// @param representations 可选的内容表示集合
/// @param locale 当前界面语言
/// @return 可直接逐行渲染或朗读的本地化纯文本列表
#[cfg(any(feature = "native-gpui", test))]
pub(crate) fn library_preview_lines(
    item: &ClipRecord,
    representations: Option<&ClipboardRepresentations>,
    locale: Locale,
) -> Vec<String> {
    let localizer = Localizer::new(locale);
    let summary = safe_record_summary(item, false, representations, 400, localizer);
    let source = record_source(item).unwrap_or_else(|| localizer.text(StringKey::UnknownSource));
    let copied_at = format_copy_time(item.created_at_ms)
        .unwrap_or_else(|| localizer.text(StringKey::UnknownTime).to_owned());
    let format_count = representations
        .filter(|values| !values.is_empty())
        .map(ClipboardRepresentations::len)
        .unwrap_or_else(|| usize::from(item.plain_text.is_some() || !item.preview.is_empty()));
    let privacy = match item.sensitive {
        SensitiveState::Normal => localizer.text(StringKey::PrivacyNormal),
        SensitiveState::Excluded => localizer.text(StringKey::PrivacyExcluded),
        SensitiveState::PendingReview => localizer.text(StringKey::PrivacyPendingReview),
    };
    vec![
        format!(
            "{}: {}",
            localizer.text(StringKey::TypeField),
            localizer.text(record_kind_key(item.kind))
        ),
        format!("{}: {summary}", localizer.text(StringKey::SummaryField)),
        format!("{}: {source}", localizer.text(StringKey::Source)),
        format!("{}: {copied_at}", localizer.text(StringKey::CopiedAt)),
        localizer.format_count(StringKey::RepresentationCount, format_count),
        format!(
            "{}: {}",
            localizer.text(StringKey::SizeField),
            format_size_bytes(record_size_bytes(item, representations))
        ),
        format!("{}: {privacy}", localizer.text(StringKey::PrivacyStatus)),
    ]
}

/// 虚拟列表统一行高计算边界
///
/// 根据窗口字体缩放与行高推导 Library 虚拟列表行高和缩略图尺寸，
/// 避免绘制路径写死固定像素导致系统字体缩放时行内容被裁切
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LibraryRowMetrics {
    /// 窗口基准字体大小（像素）
    rem_size: f32,
    /// 窗口当前文本行高（像素）
    line_height: f32,
}

impl LibraryRowMetrics {
    /// 创建虚拟列表行高计算边界
    ///
    /// @param rem_size 窗口基准字体大小（像素）
    /// @param line_height 窗口当前文本行高（像素）
    /// @return 可计算行高与缩略图尺寸的度量边界
    pub fn from_font_metrics(rem_size: f32, line_height: f32) -> Self {
        Self {
            rem_size,
            line_height,
        }
    }

    /// 计算虚拟列表的确定行高
    ///
    /// 正常字体缩放按基准 16px 对应 80px 线性缩放，并保留按行高计算的阅读底线；
    /// 非有限或非正的字体基准回退默认行高，极端缩放夹紧在可读上下界内
    ///
    /// @return 像素单位行高
    pub fn row_height(self) -> f32 {
        const DEFAULT_REM_SIZE: f32 = 16.0;
        const DEFAULT_LINE_HEIGHT: f32 = 20.0;
        const DEFAULT_ROW_HEIGHT: f32 = 80.0;
        const MIN_ROW_HEIGHT: f32 = 56.0;
        const MAX_ROW_HEIGHT: f32 = 192.0;

        if !self.rem_size.is_finite() || self.rem_size <= 0.0 {
            return DEFAULT_ROW_HEIGHT;
        }
        let scaled_from_rem = DEFAULT_ROW_HEIGHT * (self.rem_size / DEFAULT_REM_SIZE);
        let line_height = if self.line_height.is_finite() && self.line_height > 0.0 {
            self.line_height
        } else {
            DEFAULT_LINE_HEIGHT * (self.rem_size / DEFAULT_REM_SIZE)
        };
        let reading_floor = line_height * 3.0 + 20.0;
        scaled_from_rem
            .max(reading_floor)
            .clamp(MIN_ROW_HEIGHT, MAX_ROW_HEIGHT)
    }

    /// 计算行内缩略图的可适配边长
    ///
    /// @return 不超过 64px 且不会超出当前行高内容区的缩略图边长
    pub fn thumbnail_size(self) -> f32 {
        (self.row_height() - 16.0).clamp(24.0, 64.0)
    }
}

#[cfg(test)]
mod search_input_tests {
    use super::SearchInputState;

    /// 验证 IME 组合文本可标记并提交
    #[test]
    fn composition_text_can_be_marked_and_committed() {
        let mut input = SearchInputState::new("");

        input.replace_and_mark_text_in_range(None, "ni", Some(2..2));
        assert_eq!(input.content(), "ni");
        assert_eq!(input.marked_range_utf16(), Some(0..2));
        assert_eq!(input.selected_range_utf16(), 2..2);

        input.replace_text_in_range(None, "你");
        assert_eq!(input.content(), "你");
        assert_eq!(input.marked_range_utf16(), None);
        assert_eq!(input.selected_range_utf16(), 1..1);
    }

    /// 验证组合更新会替换已标记范围
    #[test]
    fn composition_updates_replace_the_marked_range() {
        let mut input = SearchInputState::new("abc");

        input.replace_and_mark_text_in_range(None, "n", Some(1..1));
        input.replace_and_mark_text_in_range(None, "ni", Some(2..2));
        assert_eq!(input.content(), "abcni");
        assert_eq!(input.marked_range_utf16(), Some(3..5));

        input.replace_and_mark_text_in_range(None, "你", Some(1..1));
        assert_eq!(input.content(), "abc你");
        assert_eq!(input.marked_range_utf16(), Some(3..4));

        input.replace_text_in_range(None, "你");
        assert_eq!(input.content(), "abc你");
        assert_eq!(input.marked_range_utf16(), None);
        assert_eq!(input.selected_range_utf16(), 4..4);
    }

    /// 验证用空文本替换可取消组合
    #[test]
    fn composition_can_be_cancelled_by_replacing_it_with_empty_text() {
        let mut input = SearchInputState::new("abc");

        input.replace_and_mark_text_in_range(None, "ni", Some(2..2));
        input.replace_and_mark_text_in_range(Some(3..5), "", Some(0..0));

        assert_eq!(input.content(), "abc");
        assert_eq!(input.marked_range_utf16(), None);
        assert_eq!(input.selected_range_utf16(), 3..3);
    }

    /// 验证取消组合只移除临时文本
    #[test]
    fn cancel_composition_removes_only_the_provisional_text() {
        let mut input = SearchInputState::new("abc");

        input.replace_and_mark_text_in_range(None, "ni", Some(2..2));
        input.cancel_composition();

        assert_eq!(input.content(), "abc");
        assert_eq!(input.marked_range_utf16(), None);
        assert_eq!(input.selected_range_utf16(), 3..3);
    }

    /// 验证取消标记保留组合文本并清除标记范围
    #[test]
    fn unmark_keeps_composed_text_and_clears_the_marked_range() {
        let mut input = SearchInputState::new("");

        input.replace_and_mark_text_in_range(None, "ni", Some(2..2));
        input.unmark_text();

        assert_eq!(input.content(), "ni");
        assert_eq!(input.marked_range_utf16(), None);
        assert_eq!(input.selected_range_utf16(), 2..2);
    }

    /// 验证 UTF-16 范围可选择和替换非 BMP 文本
    #[test]
    fn utf16_ranges_select_and_replace_non_bmp_text() {
        let mut input = SearchInputState::new("e🙂漢");

        assert_eq!(input.text_length_utf16(), 4);
        assert_eq!(input.text_for_range_utf16(1..3), ("🙂".to_owned(), 1..3));

        input.set_selected_range_utf16(1..3);
        assert_eq!(input.selected_range_utf16(), 1..3);
        input.replace_text_in_range(None, "界");
        assert_eq!(input.content(), "e界漢");
        assert_eq!(input.selected_range_utf16(), 2..2);
        assert_eq!(input.text_length_utf16(), 3);
    }

    /// 验证多表情替换后 UTF-16 光标位置正确
    #[test]
    fn utf16_ranges_track_caret_after_multi_emoji_replacement() {
        let mut input = SearchInputState::new("A🙂Z");

        input.set_selected_range_utf16(1..3);
        input.replace_text_in_range(Some(1..3), "🙂🙂");
        assert_eq!(input.content(), "A🙂🙂Z");
        assert_eq!(input.selected_range_utf16(), 5..5);

        input.replace_text_in_range(Some(1..5), "漢");
        assert_eq!(input.content(), "A漢Z");
        assert_eq!(input.selected_range_utf16(), 2..2);
    }

    /// 验证非 BMP 文本组合选区使用 UTF-16 偏移
    #[test]
    fn composition_marked_selection_uses_utf16_offsets_for_non_bmp_text() {
        let mut input = SearchInputState::new("A🙂Z");

        input.replace_and_mark_text_in_range(Some(1..3), "é🙂", Some(1..3));

        assert_eq!(input.content(), "Aé🙂Z");
        assert_eq!(input.marked_range_utf16(), Some(1..4));
        assert_eq!(input.selected_range_utf16(), 2..4);
    }

    /// 验证 UTF-16 范围不会拆分代理对
    #[test]
    fn utf16_ranges_never_split_of_surrogate_pair() {
        let input = SearchInputState::new("e🙂z");

        assert_eq!(input.text_for_range_utf16(1..2), (String::new(), 1..1));
        assert_eq!(input.text_for_range_utf16(2..3), ("🙂".to_owned(), 1..3));
        assert_eq!(input.text_for_range_utf16(0..99), ("e🙂z".to_owned(), 0..4));
    }

    /// 验证退格删除选区或前一个标量
    #[test]
    fn keyboard_backspace_removes_selection_or_previous_scalar() {
        let mut input = SearchInputState::new("A🙂B");
        input.set_selected_range_utf16(1..3);
        assert!(input.delete_backward());
        assert_eq!(input.content(), "AB");
        assert_eq!(input.selected_range_utf16(), 1..1);

        input.set_selected_range_utf16(2..2);
        assert!(input.delete_backward());
        assert_eq!(input.content(), "A");
        assert_eq!(input.selected_range_utf16(), 1..1);
    }

    /// 验证向前删除移除选区或后一个标量
    #[test]
    fn keyboard_forward_delete_removes_selection_or_next_scalar() {
        let mut input = SearchInputState::new("e🙂z");
        input.set_selected_range_utf16(1..1);
        assert!(input.delete_forward());
        assert_eq!(input.content(), "ez");
        assert_eq!(input.selected_range_utf16(), 1..1);

        input.set_selected_range_utf16(0..1);
        assert!(input.delete_forward());
        assert_eq!(input.content(), "z");
        assert_eq!(input.selected_range_utf16(), 0..0);
    }

    /// 验证左右导航跳过代理对
    #[test]
    fn keyboard_horizontal_navigation_skips_surrogate_pairs() {
        let mut input = SearchInputState::new("e🙂漢");

        input.move_cursor_left();
        assert_eq!(input.selected_range_utf16(), 3..3);
        input.move_cursor_left();
        assert_eq!(input.selected_range_utf16(), 1..1);
        input.move_cursor_left();
        assert_eq!(input.selected_range_utf16(), 0..0);

        input.move_cursor_right();
        assert_eq!(input.selected_range_utf16(), 1..1);
        input.move_cursor_right();
        assert_eq!(input.selected_range_utf16(), 3..3);
        input.move_cursor_right();
        assert_eq!(input.selected_range_utf16(), 4..4);
    }

    /// 验证键盘编辑清理清除组合标记但保留文本
    #[test]
    fn keyboard_cleanup_clears_marked_composition_without_dropping_text() {
        let mut input = SearchInputState::new("abc");
        input.replace_and_mark_text_in_range(None, "ni", Some(2..2));

        assert!(input.finish_keyboard_editing());
        assert_eq!(input.content(), "abcni");
        assert_eq!(input.marked_range_utf16(), None);
        assert_eq!(input.selected_range_utf16(), 5..5);
        assert!(!input.finish_keyboard_editing());
    }
}

#[cfg(test)]
mod quick_picker_focus_tests {
    use super::*;

    /// 构造快速选择器焦点测试使用的历史条目
    ///
    /// @param id 条目标识
    /// @param preview 预览文本
    /// @return 测试用历史条目
    fn focus_test_record(id: i64, preview: &str) -> ClipRecord {
        ClipRecord {
            id,
            kind: ClipKind::Text,
            preview: preview.into(),
            plain_text: Some(preview.into()),
            source_app: None,
            created_at_ms: id,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        }
    }

    /// 撤销删除可用时 Tab 循环必须包含快速选择器撤销按钮
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn quick_picker_tab_cycle_includes_undo_delete_when_available() {
        let mut picker = QuickPickerState {
            results: vec![
                focus_test_record(1, "first"),
                focus_test_record(2, "second"),
            ],
            preview_visible: true,
            delete_undo_available: true,
            ..QuickPickerState::default()
        };
        let undo = FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete);

        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(undo)
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Result(0))
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Result(1))
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Preview)
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Lock)
        );
        assert_eq!(
            picker.handle_key(KeyInput::Tab),
            PickerAction::FocusChanged(FocusTarget::Search)
        );

        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Lock)
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Preview)
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Result(1))
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Result(0))
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(undo)
        );
        assert_eq!(
            picker.handle_key(KeyInput::ShiftTab),
            PickerAction::FocusChanged(FocusTarget::Search)
        );
    }

    /// 快速选择器撤销按钮聚焦时确认键与空格键必须激活撤销动作
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-29
    #[test]
    fn quick_picker_undo_focus_activates_with_enter_and_space() {
        let undo = FocusTarget::LibraryAction(LibraryActionTarget::UndoDelete);
        let mut picker = QuickPickerState {
            delete_undo_available: true,
            focused: undo,
            ..QuickPickerState::default()
        };

        assert_eq!(picker.handle_key(KeyInput::Enter), PickerAction::UndoDelete);
        assert_eq!(
            picker.handle_key(KeyInput::ShiftEnter),
            PickerAction::UndoDelete
        );
        assert_eq!(picker.handle_key(KeyInput::Space), PickerAction::UndoDelete);

        picker.delete_undo_available = false;
        assert_eq!(picker.handle_key(KeyInput::Enter), PickerAction::Noop);
        assert_eq!(picker.handle_key(KeyInput::Space), PickerAction::Noop);
    }
}

#[cfg(test)]
mod localization_and_preview_tests {
    use super::*;
    use clipboard_domain::SourceApp;

    /// 构造可复用的本地化测试历史条目
    ///
    /// @param kind 条目类型
    /// @param preview 预览文本
    /// @param created_at_ms 复制时间戳
    /// @return 测试用历史条目
    fn preview_test_record(kind: ClipKind, preview: &str, created_at_ms: i64) -> ClipRecord {
        ClipRecord {
            id: 1,
            kind,
            preview: preview.into(),
            plain_text: (kind == ClipKind::Text).then(|| preview.to_owned()),
            source_app: Some(SourceApp {
                process_name: "notes".into(),
                display_name: Some("Notes".into()),
            }),
            created_at_ms,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        }
    }

    /// 结果数量、能力与提示模板应同时支持中英文且英文不混入中文
    #[test]
    fn localized_templates_support_english_and_chinese() {
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);

        assert_eq!(zh.format_count(StringKey::ResultCount, 4), "4 条结果");
        assert_eq!(en.format_count(StringKey::ResultCount, 4), "4 results");
        assert_eq!(zh.format_count(StringKey::HistoryCount, 12), "12 条历史");
        assert_eq!(
            en.format_count(StringKey::HistoryCount, 12),
            "12 history items"
        );
        assert_eq!(
            zh.format_count(StringKey::RepresentationCount, 2),
            "2 种格式"
        );
        assert_eq!(
            en.format_count(StringKey::RepresentationCount, 2),
            "2 formats"
        );

        let en_notice = en.format_code(StringKey::HotkeyUnavailableNotice, "hotkey_unavailable");
        assert!(en_notice.contains("hotkey_unavailable"));
        assert!(en_notice.contains("Global shortcuts"));
        assert!(!contains_cjk(&en_notice));

        let zh_notice = zh.format_code(StringKey::HotkeyUnavailableNotice, "hotkey_unavailable");
        assert!(zh_notice.contains("全局快捷键"));
        assert!(!contains_cjk(
            en.text(StringKey::OpenHistoryShortcutDescription)
        ));
        assert!(contains_cjk(
            zh.text(StringKey::OpenHistoryShortcutDescription)
        ));
    }

    /// 穷举验证每个 CapabilityUnavailableReason 变体在中英文下均通过资源正确渲染且无回退
    #[test]
    fn all_capability_unavailable_reasons_localize_without_fallback() {
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);
        let zh_fallback = zh.capability_unavailable_message(CapabilityUnavailableReason::Unknown);
        let en_fallback = en.capability_unavailable_message(CapabilityUnavailableReason::Unknown);
        let mut seen_codes = std::collections::HashSet::new();

        for &reason in CapabilityUnavailableReason::ALL {
            assert!(
                seen_codes.insert(reason.as_str()),
                "duplicate as_str for {reason:?}: {}",
                reason.as_str()
            );
            assert_eq!(reason.to_string(), reason.as_str());
            assert!(stable_error_code(reason.as_str()).is_some());

            let zh_text = zh.capability_unavailable_message(reason);
            let en_text = en.capability_unavailable_message(reason);
            assert!(
                !zh_text.trim().is_empty(),
                "empty zh-CN text for {reason:?}"
            );
            assert!(
                !en_text.trim().is_empty(),
                "empty en-US text for {reason:?}"
            );
            assert!(
                !contains_cjk(en_text),
                "en-US text for {reason:?} contains CJK: {en_text}"
            );
            assert_eq!(localized_unavailable_reason(Locale::ZhCn, reason), zh_text);
            assert_eq!(localized_unavailable_reason(Locale::EnUs, reason), en_text);
            if reason != CapabilityUnavailableReason::Unknown {
                assert_ne!(zh_text, zh_fallback, "zh-CN text fell back for {reason:?}");
                assert_ne!(en_text, en_fallback, "en-US text fell back for {reason:?}");
            }
        }
    }

    /// 穷举验证每个 ErrorCode 与 PasteFailureReason 变体在中英文下均映射为有效非回退文案
    #[test]
    fn all_error_codes_and_paste_failure_reasons_localize_without_fallback() {
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);

        for &code in ErrorCode::ALL {
            let zh_text = zh.error_message(code);
            let en_text = en.error_message(code);
            assert!(
                !zh_text.trim().is_empty(),
                "empty zh-CN message for ErrorCode::{code:?}"
            );
            assert!(
                !en_text.trim().is_empty(),
                "empty en-US message for ErrorCode::{code:?}"
            );
            assert!(
                !contains_cjk(en_text),
                "unexpected CJK in en-US message for ErrorCode::{code:?}: {en_text}"
            );
            if code != ErrorCode::Unknown {
                assert_ne!(
                    zh_text,
                    zh.text(StringKey::ErrorUnknown),
                    "zh-CN fell back to Unknown for ErrorCode::{code:?}"
                );
                assert_ne!(
                    en_text,
                    en.text(StringKey::ErrorUnknown),
                    "en-US fell back to Unknown for ErrorCode::{code:?}"
                );
            }
        }

        for &reason in PasteFailureReason::ALL {
            let zh_text = zh.paste_failure_message(reason);
            let en_text = en.paste_failure_message(reason);
            assert!(
                !zh_text.trim().is_empty(),
                "empty zh-CN message for PasteFailureReason::{reason:?}"
            );
            assert!(
                !en_text.trim().is_empty(),
                "empty en-US message for PasteFailureReason::{reason:?}"
            );
            assert!(
                !contains_cjk(en_text),
                "unexpected CJK in en-US message for PasteFailureReason::{reason:?}: {en_text}"
            );
            if reason != PasteFailureReason::Unknown {
                assert_ne!(
                    zh_text,
                    zh.text(StringKey::PasteFailureUnknown),
                    "zh-CN fell back to Unknown for PasteFailureReason::{reason:?}"
                );
                assert_ne!(
                    en_text,
                    en.text(StringKey::PasteFailureUnknown),
                    "en-US fell back to Unknown for PasteFailureReason::{reason:?}"
                );
            }
        }

        // 缩略图与设置降级默认提示均通过 StringKey 覆盖中英文
        assert!(!zh.text(StringKey::ThumbnailDegradedNotice).is_empty());
        assert!(!contains_cjk(en.text(StringKey::ThumbnailDegradedNotice)));
        assert!(!zh.text(StringKey::SettingsDegradationFallback).is_empty());
        assert!(!contains_cjk(
            en.text(StringKey::SettingsDegradationFallback)
        ));
    }

    /// 自动粘贴命令发送状态只确认命令已发送，不得宣称目标应用已完成插入
    #[test]
    fn paste_completed_status_reports_command_sent_without_claiming_insertion() {
        let mut zh = UiState::default();
        zh.set_locale(Locale::ZhCn);
        zh.apply_event(&UiEvent::PasteCompleted { id: 1 });
        assert_eq!(zh.status_message.as_deref(), Some("自动粘贴命令已发送"));
        assert!(!zh
            .status_message
            .as_deref()
            .unwrap_or_default()
            .contains("已自动粘贴"));

        let mut en = UiState::default();
        en.set_locale(Locale::EnUs);
        en.apply_event(&UiEvent::PasteCompleted { id: 1 });
        assert_eq!(
            en.status_message.as_deref(),
            Some("Automatic paste command sent")
        );
        assert!(!en
            .status_message
            .as_deref()
            .unwrap_or_default()
            .contains("Pasted automatically"));
    }

    /// 屏幕阅读器标签应读出类型、安全摘要、来源和可读复制时间
    #[test]
    fn accessibility_label_reads_kind_summary_source_and_time() {
        let record = preview_test_record(ClipKind::Text, "hello world", 1_700_000_000_000);

        let zh = record_accessibility_label(&record, Locale::ZhCn);
        assert!(zh.contains("文本"));
        assert!(zh.contains("hello world"));
        assert!(zh.contains("来源: Notes"));
        assert!(zh.contains("复制时间: 2023-11-14 22:13:20 UTC"));

        let en = record_accessibility_label(&record, Locale::EnUs);
        assert!(en.contains("Text: hello world"));
        assert!(en.contains("Source: Notes"));
        assert!(en.contains("Copied at: 2023-11-14 22:13:20 UTC"));
        assert!(!contains_cjk(&en));
    }

    /// 敏感条目与 HTML 条目的标签和详情都不得泄露正文或原始标记
    #[test]
    fn accessibility_and_preview_redact_sensitive_body_and_html() {
        let mut sensitive =
            preview_test_record(ClipKind::Text, "clipboard-secret-body", 1_700_000_000_000);
        sensitive.plain_text = Some("clipboard-secret-body".into());
        sensitive.sensitive = SensitiveState::Excluded;

        let label = record_accessibility_label(&sensitive, Locale::EnUs);
        assert!(!label.contains("clipboard-secret-body"));
        assert!(label.contains("Sensitive content hidden"));

        let lines = library_preview_lines(&sensitive, None, Locale::EnUs);
        let joined = lines.join("\n");
        assert!(!joined.contains("clipboard-secret-body"));
        assert!(joined.contains("Sensitive content hidden"));
        assert!(joined.contains("Sensitive content, not saved"));

        let html = preview_test_record(
            ClipKind::Html,
            "<script>evil()</script><b>Hello</b>",
            1_700_000_000_000,
        );
        let html_lines = library_preview_lines(&html, None, Locale::ZhCn);
        let html_joined = html_lines.join("\n");
        assert!(html_joined.contains("Hello"));
        assert!(!html_joined.contains("<script"));
        assert!(!html_joined.contains("<b>"));
        assert!(!html_joined.contains("evil()"));
    }

    /// Library 预览应逐项列出类型、来源、时间、格式数量、大小与隐私状态
    #[test]
    fn library_preview_lists_metadata_without_raw_html() {
        let record = preview_test_record(ClipKind::Html, "<b>Hello</b>", 1_700_000_000_000);
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("Hello".into()),
            ClipboardRepresentation::Html("<b>Hi</b>".into()),
        ]);

        let zh = library_preview_lines(&record, Some(&representations), Locale::ZhCn);
        assert_eq!(zh[0], "类型: 富文本");
        assert!(zh.iter().any(|line| line == "安全摘要: Hello"));
        assert!(zh.iter().any(|line| line == "来源: Notes"));
        assert!(zh
            .iter()
            .any(|line| line == "复制时间: 2023-11-14 22:13:20 UTC"));
        assert!(zh.iter().any(|line| line == "2 种格式"));
        assert!(zh.iter().any(|line| line == "大小: 14 B"));
        assert!(zh.iter().any(|line| line == "隐私状态: 普通内容"));

        let en = library_preview_lines(&record, Some(&representations), Locale::EnUs);
        assert_eq!(en[0], "Type: Rich text");
        assert!(en.iter().any(|line| line == "Safe summary: Hello"));
        assert!(en.iter().any(|line| line == "Source: Notes"));
        assert!(en.iter().all(|line| !contains_cjk(line)));
        assert!(!en.join("\n").contains("<b>"));
    }

    /// 复制时间格式化应稳定处理纪元、已知时间与非法范围
    #[test]
    fn copy_time_format_is_stable_and_bounded() {
        assert_eq!(
            format_copy_time(0).as_deref(),
            Some("1970-01-01 00:00:00 UTC")
        );
        assert_eq!(
            format_copy_time(1_700_000_000_000).as_deref(),
            Some("2023-11-14 22:13:20 UTC")
        );
        assert_eq!(format_copy_time(-1), None);
        assert_eq!(format_copy_time(i64::MAX), None);
    }

    /// 虚拟列表行高应随字体缩放变化，并对异常输入有确定默认与夹紧
    #[test]
    fn library_row_metrics_default_scale_and_clamp() {
        let default = LibraryRowMetrics::from_font_metrics(16.0, 20.0);
        assert_eq!(default.row_height(), 80.0);
        assert_eq!(default.thumbnail_size(), 64.0);

        let scaled = LibraryRowMetrics::from_font_metrics(24.0, 30.0);
        assert_eq!(scaled.row_height(), 120.0);
        assert_eq!(scaled.thumbnail_size(), 64.0);

        let reduced = LibraryRowMetrics::from_font_metrics(12.0, 15.0);
        assert_eq!(reduced.row_height(), 65.0);
        assert!(reduced.row_height() < default.row_height());
        assert_eq!(reduced.thumbnail_size(), 49.0);

        let tiny = LibraryRowMetrics::from_font_metrics(8.0, 10.0);
        assert_eq!(tiny.row_height(), 56.0);
        assert_eq!(tiny.thumbnail_size(), 40.0);

        let huge = LibraryRowMetrics::from_font_metrics(64.0, 80.0);
        assert_eq!(huge.row_height(), 192.0);
        assert_eq!(huge.thumbnail_size(), 64.0);

        assert_eq!(
            LibraryRowMetrics::from_font_metrics(f32::NAN, f32::NAN).row_height(),
            80.0
        );
        assert_eq!(
            LibraryRowMetrics::from_font_metrics(0.0, 0.0).row_height(),
            80.0
        );
        assert_eq!(
            LibraryRowMetrics::from_font_metrics(-4.0, 20.0).row_height(),
            80.0
        );
    }

    /// 验证 LibraryState 对类型与固定筛选的默认状态、事件过滤和重置行为
    #[test]
    fn library_state_filters_live_events_and_resets_cleanly() {
        let mut library = LibraryState::default();
        assert_eq!(library.kind_filter, None);
        assert_eq!(library.pinned_filter, PinnedFilter::All);
        assert!(!library.has_active_filters());

        let text_unpinned = ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: "text".into(),
            plain_text: Some("text".into()),
            source_app: None,
            created_at_ms: 100,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        };
        let mut html_pinned = text_unpinned.clone();
        html_pinned.id = 2;
        html_pinned.kind = ClipKind::Html;
        html_pinned.pinned = true;
        html_pinned.created_at_ms = 200;

        library.set_kind_filter(Some(ClipKind::Html));
        library.set_pinned_filter(PinnedFilter::PinnedOnly);
        assert!(library.has_active_filters());

        library.apply_event(&UiEvent::ClipboardAdded(text_unpinned.clone()));
        assert!(library.results.is_empty());

        library.apply_event(&UiEvent::ClipboardAdded(html_pinned.clone()));
        assert_eq!(library.results, vec![html_pinned.clone()]);
        library.toggle_selected(html_pinned.id);
        assert!(library.is_selected(html_pinned.id));

        // 取消固定后条目不再满足 PinnedOnly，应从列表与选中集合中移除
        let mut html_unpinned = html_pinned;
        html_unpinned.pinned = false;
        library.apply_event(&UiEvent::ClipboardUpdated(html_unpinned));
        assert!(library.results.is_empty());
        assert!(library.selected_ids.is_empty());

        library.set_search_text("hello");
        library.reset_filters();
        assert_eq!(library.search_text, "");
        assert_eq!(library.kind_filter, None);
        assert_eq!(library.pinned_filter, PinnedFilter::All);
        assert!(!library.has_active_filters());
    }

    /// 验证新增的 Library 筛选与重置文案在中英文环境下均提供本地化文本
    #[test]
    fn library_filter_string_keys_are_localized_in_both_locales() {
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);
        for key in [
            StringKey::FilterAll,
            StringKey::FilterKindLabel,
            StringKey::FilterPinnedLabel,
            StringKey::FilterPinnedOnly,
            StringKey::FilterUnpinnedOnly,
            StringKey::ResetFilters,
        ] {
            assert!(!zh.text(key).is_empty());
            assert!(!en.text(key).is_empty());
            assert_ne!(zh.text(key), en.text(key));
        }
    }

    #[test]
    fn ignored_source_apps_strings_are_localized_in_both_locales() {
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);
        for key in [
            StringKey::IgnoredSourceApps,
            StringKey::IgnoredSourceAppsEmpty,
            StringKey::IgnoredSourceAppPlaceholder,
            StringKey::AddIgnoredSourceApp,
            StringKey::UnignoreSourceApp,
            StringKey::IgnoredSourceAppInputPrompt,
        ] {
            let zh_text = zh.text(key);
            let en_text = en.text(key);
            assert!(!zh_text.is_empty(), "{key:?} zh-CN should not be empty");
            assert!(!en_text.is_empty(), "{key:?} en-US should not be empty");
            assert_ne!(zh_text, en_text, "{key:?} should differ between locales");
        }
    }

    #[test]
    fn ui_state_tracks_ignored_source_apps_events_and_input_lifecycle() {
        let mut ui = UiState::default();
        ui.apply_event(&UiEvent::IgnoredSourceAppsChanged {
            apps: vec![
                "zoom".into(),
                "1password".into(),
                "1password".into(),
                "".into(),
            ],
        });
        assert_eq!(ui.ignored_source_apps, vec!["1password", "zoom"]);

        ui.apply_event(&UiEvent::SourceAppIgnoreChanged {
            process_name: "bitwarden".into(),
            ignored: true,
        });
        assert_eq!(
            ui.ignored_source_apps,
            vec!["1password", "bitwarden", "zoom"]
        );

        ui.apply_event(&UiEvent::SourceAppIgnoreChanged {
            process_name: "zoom".into(),
            ignored: false,
        });
        assert_eq!(ui.ignored_source_apps, vec!["1password", "bitwarden"]);

        ui.begin_hotkey_input("Ctrl+Shift+V");
        assert!(ui.hotkey_input_active);
        ui.begin_ignored_source_app_input();
        assert!(!ui.hotkey_input_active);
        assert!(ui.ignored_source_app_input_active);
        ui.ignored_source_app_draft = "KeePassXC".into();
        ui.cancel_ignored_source_app_input();
        assert!(!ui.ignored_source_app_input_active);
        assert!(ui.ignored_source_app_draft.is_empty());

        ui.begin_ignored_source_app_input();
        ui.ignored_source_app_draft = "1Password".into();
        ui.finish_ignored_source_app_input();
        assert!(!ui.ignored_source_app_input_active);
        assert!(ui.ignored_source_app_draft.is_empty());
    }

    /// 每一个 UpdateErrorCode 在简体中文和英文下都应有非空、互异且符合语言边界的文案
    #[test]
    fn every_update_error_code_is_exhaustively_localized() {
        use std::collections::HashSet;
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);
        let mut seen_zh = HashSet::new();
        let mut seen_en = HashSet::new();

        for &code in UpdateErrorCode::ALL {
            let zh_msg = zh.update_error_message(code);
            let en_msg = en.update_error_message(code);
            assert!(!zh_msg.trim().is_empty(), "empty zh message for {code:?}");
            assert!(!en_msg.trim().is_empty(), "empty en message for {code:?}");
            assert!(
                contains_cjk(zh_msg),
                "zh message for {code:?} should contain CJK: {zh_msg}"
            );
            assert!(
                !contains_cjk(en_msg),
                "en message for {code:?} should not contain CJK: {en_msg}"
            );
            assert!(seen_zh.insert(zh_msg), "duplicate zh message for {code:?}");
            assert!(seen_en.insert(en_msg), "duplicate en message for {code:?}");
        }
    }

    /// 所有在线更新状态都应完整输出双语文案、进度、不支持原地替换链接与失败原因
    #[test]
    fn update_status_text_covers_all_states_in_both_locales() {
        use lumaclip_application::update::{UpdateAssetInfo, UpdateReleaseInfo};
        let zh = Localizer::new(Locale::ZhCn);
        let en = Localizer::new(Locale::EnUs);
        let release = UpdateReleaseInfo {
            version: "0.2.0".into(),
            release_url: "https://github.com/kevinjoy89/LumaClip/releases/tag/v0.2.0".into(),
            asset: UpdateAssetInfo {
                name: "lumaclip-0.2.0-darwin-arm64-app.tar.gz".into(),
                download_url: "https://github.com/kevinjoy89/LumaClip/releases/download/v0.2.0/lumaclip-0.2.0-darwin-arm64-app.tar.gz".into(),
                size_bytes: Some(2048),
            },
            checksum_asset: UpdateAssetInfo {
                name: "lumaclip-0.2.0-darwin-arm64-app.tar.gz.sha256".into(),
                download_url: "https://objects.githubusercontent.com/lumaclip/checksum".into(),
                size_bytes: Some(96),
            },
        };

        assert!(zh
            .update_status_text(&UpdateState::Idle, true)
            .contains("尚未"));
        assert!(!contains_cjk(
            &en.update_status_text(&UpdateState::Idle, true)
        ));
        assert!(zh
            .update_status_text(&UpdateState::Checking, true)
            .contains("检查"));
        assert!(en
            .update_status_text(&UpdateState::UpToDate, true)
            .contains("up to date"));

        let available_supported =
            en.update_status_text(&UpdateState::Available(release.clone()), true);
        assert!(available_supported.contains("0.2.0"));
        assert!(!available_supported.contains("In-place update is unsupported"));

        let available_unsupported =
            en.update_status_text(&UpdateState::Available(release.clone()), false);
        assert!(available_unsupported.contains("In-place update is unsupported"));
        assert!(available_unsupported.contains(&release.release_url));

        let downloading_known = zh.update_status_text(
            &UpdateState::Downloading {
                version: "0.2.0".into(),
                downloaded_bytes: 1024,
                total_bytes: Some(2048),
            },
            true,
        );
        assert!(downloading_known.contains("1.0 KB"));
        assert!(downloading_known.contains("2.0 KB"));

        let downloading_unknown = en.update_status_text(
            &UpdateState::Downloading {
                version: "0.2.0".into(),
                downloaded_bytes: 512,
                total_bytes: None,
            },
            true,
        );
        assert!(downloading_unknown.contains("512 B"));
        assert!(!contains_cjk(&downloading_unknown));

        assert!(zh
            .update_status_text(
                &UpdateState::Verifying {
                    version: "0.2.0".into(),
                },
                true
            )
            .contains("校验"));
        assert!(en
            .update_status_text(
                &UpdateState::Applying {
                    version: "0.2.0".into(),
                },
                true
            )
            .contains("Applying"));

        let failed = en.update_status_text(
            &UpdateState::Failed {
                code: UpdateErrorCode::ChecksumMismatch,
                release_url: Some(release.release_url.clone()),
            },
            true,
        );
        assert!(failed.contains("SHA-256 verification failed"));
        assert!(failed.contains(&release.release_url));
        assert!(!contains_cjk(&failed));

        for key in [
            StringKey::OpenReleasePage,
            StringKey::CopyReleaseLink,
            StringKey::ReleaseLinkCopied,
            StringKey::ReleaseLinkOpenFailed,
        ] {
            assert!(contains_cjk(zh.text(key)));
            assert!(!en.text(key).trim().is_empty());
            assert!(!contains_cjk(en.text(key)));
        }
    }
}
