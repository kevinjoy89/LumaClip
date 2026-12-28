#![forbid(unsafe_code)]

use clipboard_domain::{
    ClipKind, ClipRecord, ErrorCode, PasteFailureReason, PasteMode, PinnedFilter, SearchPage,
    SearchQuery, SensitiveState, SourceApp, UiCommand, UiEvent,
};
use history_core::HistoryCore;
use settings::{AppSettings, Locale, SettingsDegradation, SettingsStore, ThemeMode};
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// 单个剪切板观察对象允许保留的最大数据量
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub const MAX_CLIPBOARD_OBJECT_BYTES: usize = 16 * 1024 * 1024;

/// RTF 解析允许的最大嵌套组深度
///
/// @author LumaClip Contributors
/// @since 2026-12-27
const MAX_RTF_GROUP_DEPTH: usize = 256;

/// RTF 解析允许生成的最大可见文本字节数
///
/// @author LumaClip Contributors
/// @since 2026-12-27
const MAX_RTF_OUTPUT_BYTES: usize = 1024 * 1024;

/// RTF 解析单次字面量缓冲区允许累积的最大字节数
///
/// @author LumaClip Contributors
/// @since 2026-12-27
const MAX_RTF_LITERAL_BYTES: usize = 64 * 1024;

/// 需要按前缀与最小正文长度识别的敏感令牌规则
const SENSITIVE_TOKEN_PREFIXES: [(&str, usize); 15] = [
    ("sk_live_", 16),
    ("rk_live_", 16),
    ("ghp_", 20),
    ("gho_", 20),
    ("ghu_", 20),
    ("ghs_", 20),
    ("ghr_", 20),
    ("github_pat_", 20),
    ("glpat-", 20),
    ("xoxa-", 10),
    ("xoxb-", 10),
    ("xoxp-", 10),
    ("xoxr-", 10),
    ("xoxs-", 10),
    ("aiza", 30),
];

/// 常见 AWS access key 的固定四字符前缀
const AWS_ACCESS_KEY_PREFIXES: [&str; 9] = [
    "akia", "asia", "agpa", "aida", "aroa", "aipa", "anpa", "anva", "apka",
];

/// 单级删除撤销在内存中保留的默认时间窗口
///
/// @author LumaClip Contributors
/// @since 2026-12-26
pub const DELETE_UNDO_WINDOW: Duration = Duration::from_secs(10);

/// 剪切板对象超过单项大小限制时使用的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub const CLIPBOARD_SIZE_LIMIT_ERROR_CODE: &str = "clipboard_size_limit_exceeded";

/// 缩略图缓存最多保留的条目数量
///
/// @author LumaClip Contributors
/// @since 2026-12-25
pub const MAX_THUMBNAIL_CACHE_ENTRIES: usize = 256;

/// 缩略图缓存最多保留的派生数据字节数
///
/// @author LumaClip Contributors
/// @since 2026-12-25
pub const MAX_THUMBNAIL_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// 恢复阶段缩略图队列最多保留的待处理任务数量
///
/// @author LumaClip Contributors
/// @since 2026-12-26
pub const MAX_THUMBNAIL_RECOVERY_QUEUE_ENTRIES: usize = MAX_THUMBNAIL_CACHE_ENTRIES;

/// 恢复阶段缩略图队列最多保留的待处理观察字节数
///
/// @author LumaClip Contributors
/// @since 2026-12-26
pub const MAX_THUMBNAIL_RECOVERY_QUEUE_BYTES: usize = MAX_THUMBNAIL_CACHE_BYTES;

/// 单次恢复推进最多调度的缩略图任务数量
///
/// @author LumaClip Contributors
/// @since 2026-12-26
pub const MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES: usize = 32;

/// 单次恢复推进的缩略图观察字节目标
///
/// 批次开始后可读取的整批观察不超过该值，单个不可分割观察仍可在队列容量允许时单独推进
///
/// @author LumaClip Contributors
/// @since 2026-12-26
pub const MAX_THUMBNAIL_RECOVERY_BATCH_BYTES: usize = MAX_THUMBNAIL_CACHE_BYTES;

/// 单次恢复扫描最多读取的历史元数据条目数
///
/// @author LumaClip Contributors
/// @since 2026-12-26
pub const THUMBNAIL_RECOVERY_PAGE_SIZE: u32 = 64;

/// 单个剪切板内容表示
///
/// 表示保存可安全写回的内容，不要求平台同时支持全部格式
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardRepresentation {
    /// 纯文本内容
    PlainText(String),
    /// HTML 内容
    Html(String),
    /// 富文本内容及其 MIME 类型
    RichText { mime_type: String, data: Vec<u8> },
    /// 图片内容及其 MIME 类型
    Image { mime_type: String, data: Vec<u8> },
    /// 文件内容的名称、类型和 URI
    File {
        name: String,
        mime_type: Option<String>,
        uri: String,
    },
    /// URI 内容
    Uri { uri: String },
}

/// 表示集合的共享底层存储
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Debug, Default, PartialEq, Eq)]
struct ClipboardRepresentationStorage {
    /// 按插入顺序保存的内容表示
    values: Vec<ClipboardRepresentation>,
    /// 与 `values` 对齐的规范 item 分组编号
    groups: Vec<usize>,
    /// 是否来自显式平台分组；旧式扁平构造为 `false`
    explicit_groups: bool,
}

/// 同一剪切板条目的可用表示集合
///
/// 集合保持插入顺序，并保存每个表示所属的稳定 item 分组；旧构造方式仍按历史
/// 写回启发式推导分组，显式分组用于精确保留平台上的独立 item 边界；集合克隆只
/// 增加共享存储引用计数，避免主线程向多个等待方分发时复制整份正文
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, Default)]
pub struct ClipboardRepresentations {
    /// 只读共享的表示与分组存储
    inner: Arc<ClipboardRepresentationStorage>,
}

impl PartialEq for ClipboardRepresentations {
    fn eq(&self, other: &Self) -> bool {
        self.inner.as_ref() == other.inner.as_ref()
    }
}

impl Eq for ClipboardRepresentations {}

/// 按首次出现顺序把分组编号规范化为从零开始的连续编号
///
/// @param group_ids 原始分组编号
/// @return 规范化后的分组编号
fn canonicalize_group_ids(group_ids: &[usize]) -> Vec<usize> {
    let mut mapping = HashMap::new();
    let mut next_group = 0usize;
    group_ids
        .iter()
        .map(|group_id| {
            *mapping.entry(*group_id).or_insert_with(|| {
                let assigned = next_group;
                next_group += 1;
                assigned
            })
        })
        .collect()
}

impl ClipboardRepresentations {
    /// 创建表示集合
    ///
    /// 旧构造方式不携带平台 item 归属，写入端按历史格式序号启发式推导分组
    ///
    /// @param values 表示迭代器
    /// @return 表示集合
    pub fn new<I>(values: I) -> Self
    where
        I: IntoIterator<Item = ClipboardRepresentation>,
    {
        let values = values.into_iter().collect::<Vec<_>>();
        let groups = Self::legacy_group_ids(&values);
        Self {
            inner: Arc::new(ClipboardRepresentationStorage {
                values,
                groups,
                explicit_groups: false,
            }),
        }
    }

    /// 按显式 item 分组创建表示集合
    ///
    /// 每个内层集合对应一个独立平台 item，空分组会被忽略，分组顺序按首次出现保留
    ///
    /// @param groups 按 item 分组的表示集合迭代器
    /// @return 带有显式 item 归属的表示集合
    pub fn from_groups<I, G>(groups: I) -> Self
    where
        I: IntoIterator<Item = G>,
        G: IntoIterator<Item = ClipboardRepresentation>,
    {
        let mut values = Vec::new();
        let mut group_ids = Vec::new();
        let mut next_group = 0usize;
        for group in groups {
            let start = values.len();
            values.extend(group);
            if values.len() > start {
                group_ids.extend(std::iter::repeat_n(next_group, values.len() - start));
                next_group += 1;
            }
        }
        let explicit_groups = !values.is_empty();
        Self {
            inner: Arc::new(ClipboardRepresentationStorage {
                values,
                groups: canonicalize_group_ids(&group_ids),
                explicit_groups,
            }),
        }
    }

    /// 使用原始分组编号构造表示集合
    ///
    /// @param values 与分组编号对齐的表示集合
    /// @param group_ids 每个表示所属的分组编号
    /// @return 带有显式 item 归属的表示集合
    pub(crate) fn from_group_ids<I>(values: I, group_ids: Vec<usize>) -> Self
    where
        I: IntoIterator<Item = ClipboardRepresentation>,
    {
        let values = values.into_iter().collect::<Vec<_>>();
        if values.is_empty() {
            return Self::default();
        }
        if group_ids.len() != values.len() {
            return Self::new(values);
        }
        Self {
            inner: Arc::new(ClipboardRepresentationStorage {
                groups: canonicalize_group_ids(&group_ids),
                values,
                explicit_groups: true,
            }),
        }
    }

    /// 判断两个表示集合是否共享同一份底层存储
    ///
    /// @param other 另一个表示集合
    /// @return 共享同一份存储时返回 `true`
    #[cfg(test)]
    pub(crate) fn shares_storage_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// 按旧写回逻辑推导扁平表示集合的 item 分组编号
    ///
    /// 文本族和图片族分别按同类出现序号合并为多个分组，文件与 URI 各自独占分组
    ///
    /// @param values 按插入顺序排列的扁平表示
    /// @return 与表示对齐的分组编号
    pub(crate) fn legacy_group_ids(values: &[ClipboardRepresentation]) -> Vec<usize> {
        let mut group_ids = vec![0usize; values.len()];
        let mut text_group_indices = Vec::new();
        let mut image_group_indices = Vec::new();
        let mut text_occurrences = [0usize; 3];
        let mut png_occurrences = 0usize;
        let mut tiff_occurrences = 0usize;
        let mut other_image_occurrences = 0usize;
        let mut next_group = 0usize;
        for (position, value) in values.iter().enumerate() {
            let group_index = match value {
                ClipboardRepresentation::File { .. } | ClipboardRepresentation::Uri { .. } => {
                    let index = next_group;
                    next_group += 1;
                    index
                }
                _ => {
                    let (ordinal, group_indices): (usize, &mut Vec<usize>) = match value {
                        ClipboardRepresentation::PlainText(_) => {
                            let ordinal = text_occurrences[0];
                            text_occurrences[0] += 1;
                            (ordinal, &mut text_group_indices)
                        }
                        ClipboardRepresentation::Html(_) => {
                            let ordinal = text_occurrences[1];
                            text_occurrences[1] += 1;
                            (ordinal, &mut text_group_indices)
                        }
                        ClipboardRepresentation::RichText { .. } => {
                            let ordinal = text_occurrences[2];
                            text_occurrences[2] += 1;
                            (ordinal, &mut text_group_indices)
                        }
                        ClipboardRepresentation::Image { mime_type, .. }
                            if mime_type.eq_ignore_ascii_case("image/png") =>
                        {
                            let ordinal = png_occurrences;
                            png_occurrences += 1;
                            (ordinal, &mut image_group_indices)
                        }
                        ClipboardRepresentation::Image { mime_type, .. }
                            if mime_type.eq_ignore_ascii_case("image/tiff") =>
                        {
                            let ordinal = tiff_occurrences;
                            tiff_occurrences += 1;
                            (ordinal, &mut image_group_indices)
                        }
                        ClipboardRepresentation::Image { .. } => {
                            let ordinal = other_image_occurrences;
                            other_image_occurrences += 1;
                            (ordinal, &mut image_group_indices)
                        }
                        ClipboardRepresentation::File { .. }
                        | ClipboardRepresentation::Uri { .. } => unreachable!("已在外层分支处理"),
                    };
                    if ordinal < group_indices.len() {
                        group_indices[ordinal]
                    } else {
                        let index = next_group;
                        next_group += 1;
                        group_indices.push(index);
                        index
                    }
                }
            };
            group_ids[position] = group_index;
        }
        group_ids
    }

    /// 返回按稳定 item 分组后的表示引用
    ///
    /// @return 按分组首次出现顺序排列的分组列表
    pub fn groups(&self) -> Vec<Vec<&ClipboardRepresentation>> {
        let mut grouped = vec![Vec::new(); self.group_count()];
        for (value, group_id) in self.inner.values.iter().zip(self.inner.groups.iter()) {
            if let Some(group) = grouped.get_mut(*group_id) {
                group.push(value);
            }
        }
        grouped.retain(|group| !group.is_empty());
        grouped
    }

    /// 返回规范分组数量
    ///
    /// @return 分组数量
    pub(crate) fn group_count(&self) -> usize {
        self.inner
            .groups
            .iter()
            .copied()
            .max()
            .map(|max| max.saturating_add(1))
            .unwrap_or(0)
    }

    /// 返回单个表示所属的规范分组编号
    ///
    /// @param index 表示下标
    /// @return 分组编号
    pub(crate) fn group_id_at(&self, index: usize) -> Option<usize> {
        self.inner.groups.get(index).copied()
    }

    /// 判断集合是否携带显式平台 item 分组
    ///
    /// @return 显式分组时返回 `true`
    pub(crate) fn is_explicit_grouping(&self) -> bool {
        self.inner.explicit_groups
    }

    /// 创建只包含纯文本的表示集合
    ///
    /// @param text 纯文本内容
    /// @return 表示集合
    pub fn from_plain_text(text: impl Into<String>) -> Self {
        Self::new([ClipboardRepresentation::PlainText(text.into())])
    }

    /// 返回集合中的表示
    ///
    /// @return 表示切片
    pub fn as_slice(&self) -> &[ClipboardRepresentation] {
        &self.inner.values
    }

    /// 返回表示数量
    ///
    /// @return 表示数量
    pub fn len(&self) -> usize {
        self.inner.values.len()
    }

    /// 判断表示集合是否为空
    ///
    /// @return 为空时返回 `true`
    pub fn is_empty(&self) -> bool {
        self.inner.values.is_empty()
    }

    /// 迭代全部表示
    ///
    /// @return 表示迭代器
    pub fn iter(&self) -> impl Iterator<Item = &ClipboardRepresentation> {
        self.inner.values.iter()
    }

    /// 返回纯文本表示，没有时返回 `None`
    ///
    /// @return 纯文本内容
    pub fn plain_text(&self) -> Option<&str> {
        self.inner.values.iter().find_map(|value| match value {
            ClipboardRepresentation::PlainText(text) => Some(text.as_str()),
            _ => None,
        })
    }

    /// 按语义优先级返回列表预览摘要源文本
    ///
    /// 优先级：`Image` → `File` → `Uri` → 非空 `PlainText` → 非空净化 `Html` → 非空净化 `RichText` → 空串回退
    ///
    /// @return 可生成预览的文本；集合为空时返回 `None`
    pub fn preview_source(&self) -> Option<String> {
        let values = &self.inner.values;
        if let Some(mime_type) = values.iter().find_map(|value| match value {
            ClipboardRepresentation::Image { mime_type, .. } => Some(mime_type.as_str()),
            _ => None,
        }) {
            return Some(mime_type.to_owned());
        }
        if let Some(file_summary) = values.iter().find_map(|value| match value {
            ClipboardRepresentation::File {
                name, mime_type, ..
            } => Some(match mime_type {
                Some(mime_type) => format!("{name} ({mime_type})"),
                None => name.clone(),
            }),
            _ => None,
        }) {
            return Some(file_summary);
        }
        if let Some(uri) = values.iter().find_map(|value| match value {
            ClipboardRepresentation::Uri { uri } => Some(uri.as_str()),
            _ => None,
        }) {
            return Some(uri.to_owned());
        }
        if let Some(text) = values.iter().find_map(|value| match value {
            ClipboardRepresentation::PlainText(text) if !text.trim().is_empty() => {
                Some(text.as_str())
            }
            _ => None,
        }) {
            return Some(text.to_owned());
        }
        if let Some(html) = values.iter().find_map(|value| match value {
            ClipboardRepresentation::Html(html) => {
                let sanitized = sanitize_rich_text(html);
                (!sanitized.is_empty()).then_some(sanitized)
            }
            _ => None,
        }) {
            return Some(html);
        }
        if let Some(rich_text) = values.iter().find_map(|value| match value {
            ClipboardRepresentation::RichText { mime_type, data } => {
                rich_text_visible_text(mime_type, data).filter(|text| !text.is_empty())
            }
            _ => None,
        }) {
            return Some(rich_text);
        }
        (!values.is_empty()).then(String::new)
    }
}

/// 内容表示的兼容别名
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub type ContentRepresentation = ClipboardRepresentation;

/// 内容表示集合的兼容别名
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub type ContentRepresentations = ClipboardRepresentations;

/// 将 HTML 转换为不执行标记的纯文本
///
/// @param value HTML 字符串
/// @return 去除标签和脚本内容后的文本
fn sanitize_rich_text(value: &str) -> String {
    sanitize_rich_text_with_options(value, false)
}

/// 将 HTML 转换为包含脚本与不可见文本的安全扫描文本
///
/// @param value HTML 字符串
/// @return 去除标签但保留脚本和不可见文本的规范化文本
fn sanitize_rich_text_for_sensitive_scan(value: &str) -> String {
    sanitize_rich_text_with_options(value, true)
}

/// 将标签边界替换为空白以便扫描属性、注释等原始 HTML 文本
///
/// @param value HTML 字符串
/// @return 保留原始文本但把标签尖括号替换为空白的扫描文本
fn html_raw_sensitive_scan_view(value: &str) -> String {
    let mapped = value
        .chars()
        .map(|character| match character {
            '<' | '>' => ' ',
            other => other,
        })
        .collect::<String>();
    decode_html_entities(&mapped)
}

/// 将 HTML 转换为不执行标记的纯文本
///
/// @param value HTML 字符串
/// @param include_script 是否保留脚本等不可见文本内容
/// @return 去除标签后的文本
fn sanitize_rich_text_with_options(value: &str, include_script: bool) -> String {
    let mut output = String::with_capacity(value.len());
    let mut in_tag = false;
    let mut in_script = false;
    let mut tag_name = String::new();
    for character in value.chars() {
        if character == '<' {
            in_tag = true;
            tag_name.clear();
            continue;
        }
        if in_tag {
            if character == '>' {
                let normalized = tag_name
                    .trim()
                    .to_ascii_lowercase()
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                if normalized == "script" {
                    in_script = true;
                } else if normalized == "/script" {
                    in_script = false;
                }
                in_tag = false;
            } else {
                tag_name.push(character);
            }
            continue;
        }
        if include_script || !in_script {
            output.push(character);
        }
    }
    normalize_visible_text(&decode_html_entities(&output))
}

/// 从富文本表示中提取可见纯文本
///
/// @param mime_type 富文本 MIME 类型
/// @param data 富文本原始字节
/// @return 可安全展示的纯文本，无法解码时返回 `None`
fn rich_text_visible_text(mime_type: &str, data: &[u8]) -> Option<String> {
    if is_rtf_payload(mime_type, data) {
        Some(sanitize_rtf(data))
    } else {
        String::from_utf8(data.to_vec())
            .ok()
            .map(|value| sanitize_rich_text(&value))
    }
}

/// 判断富文本表示及其隐藏区域是否包含敏感标记
///
/// RTF 会同时扫描包含隐藏目标组的完整文本和原始可解码文本，HTML 类内容会额外扫描
/// 脚本、属性、注释和不可见文本，避免只检查预览可见文本而漏掉原始表示中的令牌
///
/// @param mime_type 富文本 MIME 类型
/// @param data 富文本原始字节
/// @return 任意扫描视图命中敏感标记时返回 `true`
fn rich_text_contains_sensitive(mime_type: &str, data: &[u8]) -> bool {
    if is_rtf_payload(mime_type, data) {
        if rtf_contains_sensitive_marker(data) {
            return true;
        }
        if !data.iter().any(u8::is_ascii_alphabetic) {
            return false;
        }
        return contains_sensitive_marker(&String::from_utf8_lossy(data));
    }
    let Ok(value) = String::from_utf8(data.to_vec()) else {
        return false;
    };
    html_contains_sensitive_marker(&value)
}

/// 敏感文本滚动扫描器允许保留的最近上下文字节数
const SENSITIVE_PATTERN_TAIL_BYTES: usize = 64;

/// 最多需要保存的令牌起始前缀字节数
const SENSITIVE_TOKEN_PREFIX_STORAGE: usize = 16;

/// 流式检查解码文本中的全部敏感模式
///
/// 扫描器只保留固定大小的模式尾部和当前令牌统计信息，不保存完整输出，
/// 因而可以在最大 16 MiB 的 RTF 输入上持续检测超出预览长度上限的令牌
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Default)]
struct SensitiveTextScanner {
    /// 最近的小写 ASCII 模式上下文字节
    pattern_tail: Vec<u8>,
    /// 是否已经出现私钥块起始标记
    saw_private_key_begin: bool,
    /// 是否已经出现私钥块结束短语
    saw_private_key_words: bool,
    /// 连续空白是否折叠为单个待输出空格
    pending_whitespace: bool,
    /// 当前连续令牌字符长度
    token_len: usize,
    /// 当前连续令牌字符的起始前缀
    token_prefix: [u8; SENSITIVE_TOKEN_PREFIX_STORAGE],
    /// 当前令牌正文是否包含大写字母
    token_body_upper: bool,
    /// 当前令牌正文是否包含小写字母
    token_body_lower: bool,
    /// 当前令牌正文是否包含数字
    token_body_digit: bool,
    /// 当前令牌正文已出现的 ASCII 字符集合
    token_body_mask: u128,
    /// 当前令牌第 4 至 19 位是否全部为字母数字
    token_aws_body_valid: bool,
    /// 是否正在收集 JWT 候选
    jwt_active: bool,
    /// JWT 候选已出现的段数
    jwt_segments: usize,
    /// JWT 候选是否超过三段
    jwt_invalid: bool,
    /// JWT 头部是否以 `eyj` 开头
    jwt_header_matches: bool,
    /// JWT 三段各自长度
    jwt_segment_lengths: [usize; 3],
    /// JWT 候选总长度
    jwt_length: usize,
    /// 是否已经命中敏感模式
    found: bool,
}

impl SensitiveTextScanner {
    /// 创建具有固定状态上界的敏感文本扫描器
    ///
    /// @return 新的滚动扫描器
    fn new() -> Self {
        let mut scanner = Self::default();
        scanner.pattern_tail.reserve(SENSITIVE_PATTERN_TAIL_BYTES);
        scanner.token_aws_body_valid = true;
        scanner.jwt_header_matches = true;
        scanner
    }

    /// 追加一个已完成解码的字符并更新敏感模式状态
    ///
    /// @param character 解码后的字符
    /// @return 命中敏感模式时返回 `true`
    fn push_char(&mut self, character: char) -> bool {
        if self.found {
            return true;
        }
        if character.is_whitespace() {
            self.pending_whitespace = true;
            self.finish_token_run();
            if !self.found {
                self.finish_jwt_candidate();
            }
            return self.found;
        }
        if self.pending_whitespace {
            self.pending_whitespace = false;
            self.feed_generic_lower_ascii(b' ');
            if self.found {
                return true;
            }
        }
        self.feed_normalized_character(character);
        self.found
    }

    /// 在输入结束时完成尚在进行的令牌与 JWT 判定
    ///
    /// @return 命中敏感模式时返回 `true`
    fn finish(&mut self) -> bool {
        if !self.found {
            self.finish_token_run();
        }
        if !self.found {
            self.finish_jwt_candidate();
        }
        self.found
    }

    /// 更新通用敏感子串和连续令牌状态
    ///
    /// @param character 已完成空白折叠的字符
    fn feed_normalized_character(&mut self, character: char) {
        if character.is_ascii() {
            self.feed_generic_lower_ascii(character.to_ascii_lowercase() as u8);
        } else {
            for lowered in character.to_lowercase() {
                let byte = if lowered.is_ascii() {
                    lowered as u8
                } else {
                    b'\0'
                };
                self.feed_generic_lower_ascii(byte);
                if self.found {
                    return;
                }
            }
        }
        if self.found {
            return;
        }

        if character.is_ascii() {
            let byte = character as u8;
            if is_sensitive_token_character(byte) {
                self.feed_token_character(byte);
                self.feed_jwt_byte(byte.to_ascii_lowercase());
            } else if byte == b'.' {
                self.finish_token_run();
                self.feed_jwt_byte(b'.');
            } else {
                self.finish_token_run();
                self.finish_jwt_candidate();
            }
        } else {
            self.finish_token_run();
            self.finish_jwt_candidate();
        }
    }

    /// 判断通用敏感子串是否在当前位置结束
    ///
    /// @param byte 已转小写的 ASCII 字节，非 ASCII 字符使用零字节作为分隔
    fn feed_generic_lower_ascii(&mut self, byte: u8) {
        self.pattern_tail.push(byte);
        if self.pattern_tail.len() > SENSITIVE_PATTERN_TAIL_BYTES {
            let excess = self.pattern_tail.len().saturating_sub(32);
            self.pattern_tail.drain(..excess);
        }
        let matched = match byte {
            b'=' => {
                self.pattern_tail.ends_with(b"password=")
                    || self.pattern_tail.ends_with(b"passwd=")
                    || self.pattern_tail.ends_with(b"passphrase=")
                    || self.pattern_tail.ends_with(b"token=")
                    || self.pattern_tail.ends_with(b"secret=")
            }
            b' ' => {
                if self.pattern_tail.ends_with(b"-----begin ") {
                    self.saw_private_key_begin = true;
                }
                self.pattern_tail.ends_with(b"authorization: bearer ")
            }
            b'y' => {
                if self.pattern_tail.ends_with(b"private key") {
                    self.saw_private_key_words = true;
                }
                self.pattern_tail.ends_with(b"private_key")
            }
            _ => false,
        };
        if matched || (self.saw_private_key_begin && self.saw_private_key_words) {
            self.found = true;
        }
    }

    /// 将连续令牌字符累积到当前令牌游程
    ///
    /// @param byte 当前 ASCII 令牌字符
    fn feed_token_character(&mut self, byte: u8) {
        let position = self.token_len;
        if position < self.token_prefix.len() {
            self.token_prefix[position] = byte;
        }
        if position >= 3 {
            self.token_body_upper |= byte.is_ascii_uppercase();
            self.token_body_lower |= byte.is_ascii_lowercase();
            self.token_body_digit |= byte.is_ascii_digit();
            self.token_body_mask |= 1u128 << usize::from(byte);
        }
        if (4..20).contains(&position) && !byte.is_ascii_alphanumeric() {
            self.token_aws_body_valid = false;
        }
        self.token_len = position.saturating_add(1);
    }

    /// 在连续令牌游程结束时检查全部前缀、`sk-` 与 AWS 规则
    fn finish_token_run(&mut self) {
        if self.token_len == 0 {
            return;
        }
        let prefix_len = self.token_len.min(self.token_prefix.len());
        let mut lower_prefix = [0u8; SENSITIVE_TOKEN_PREFIX_STORAGE];
        for (index, byte) in self.token_prefix[..prefix_len].iter().enumerate() {
            lower_prefix[index] = byte.to_ascii_lowercase();
        }

        let sk_matches = self.token_len >= 23
            && self.token_prefix[..3] == *b"sk-"
            && self.token_body_upper
            && self.token_body_lower
            && self.token_body_digit
            && self.token_body_mask.count_ones() >= 8;
        let prefixed_matches = SENSITIVE_TOKEN_PREFIXES.iter().any(|(prefix, minimum)| {
            let prefix = prefix.as_bytes();
            prefix.len() <= prefix_len
                && self.token_len >= prefix.len().saturating_add(*minimum)
                && lower_prefix[..prefix.len()] == *prefix
        });
        let aws_matches = self.token_len == 20
            && self.token_aws_body_valid
            && prefix_len >= 4
            && AWS_ACCESS_KEY_PREFIXES
                .iter()
                .any(|prefix| lower_prefix[..4] == *prefix.as_bytes());
        if sk_matches || prefixed_matches || aws_matches {
            self.found = true;
        }

        self.token_len = 0;
        self.token_body_upper = false;
        self.token_body_lower = false;
        self.token_body_digit = false;
        self.token_body_mask = 0;
        self.token_aws_body_valid = true;
    }

    /// 将 JWT 候选字符纳入三段式判定
    ///
    /// @param byte 已转小写的 ASCII 字符或点号
    fn feed_jwt_byte(&mut self, byte: u8) {
        if byte == b'.' {
            if !self.jwt_active {
                return;
            }
            self.jwt_length = self.jwt_length.saturating_add(1);
            if self.jwt_segments >= 3 {
                self.jwt_invalid = true;
            } else {
                self.jwt_segments += 1;
            }
            return;
        }
        if !self.jwt_active {
            self.jwt_active = true;
            self.jwt_segments = 1;
            self.jwt_invalid = false;
            self.jwt_header_matches = true;
            self.jwt_segment_lengths = [0; 3];
            self.jwt_length = 0;
        }
        self.jwt_length = self.jwt_length.saturating_add(1);
        if self.jwt_invalid {
            return;
        }
        let segment = self.jwt_segments - 1;
        if segment >= 3 {
            self.jwt_invalid = true;
            return;
        }
        let position = self.jwt_segment_lengths[segment];
        if segment == 0 && position < 3 && b"eyj".get(position).copied() != Some(byte) {
            self.jwt_header_matches = false;
        }
        self.jwt_segment_lengths[segment] = position.saturating_add(1);
    }

    /// 在 JWT 候选边界检查三段长度与头部特征
    fn finish_jwt_candidate(&mut self) {
        if self.jwt_active
            && !self.jwt_invalid
            && self.jwt_header_matches
            && self.jwt_segments == 3
            && self.jwt_length >= 32
            && self.jwt_segment_lengths[0] >= 10
            && self.jwt_segment_lengths[1] >= 8
            && self.jwt_segment_lengths[2] >= 8
        {
            self.found = true;
        }
        self.jwt_active = false;
        self.jwt_segments = 0;
        self.jwt_invalid = false;
        self.jwt_header_matches = true;
        self.jwt_segment_lengths = [0; 3];
        self.jwt_length = 0;
    }
}

/// 使用固定内存状态全量扫描最多 16 MiB RTF 中的敏感标记
///
/// 与预览提取不同，此路径不受 1 MiB 可见输出上限影响，并保留隐藏目标组中的文本；
/// 超过嵌套深度上界时保守判为敏感
///
/// @param data RTF 原始字节
/// @return 完整输入中包含敏感标记时返回 `true`
fn rtf_contains_sensitive_marker(data: &[u8]) -> bool {
    let input_limit = data.len().min(MAX_CLIPBOARD_OBJECT_BYTES);
    let mut scanner = SensitiveTextScanner::new();
    let mut literal = Vec::with_capacity(MAX_RTF_LITERAL_BYTES.min(input_limit));
    let mut unicode_skip = vec![1usize];
    let mut fallback_skip = vec![0usize];
    let mut depth = 1usize;
    let mut pending_high_surrogate = None;
    let mut index = 0;

    while index < input_limit {
        match data[index] {
            b'{' => {
                if depth >= MAX_RTF_GROUP_DEPTH {
                    return true;
                }
                if flush_rtf_literal_for_sensitive(
                    &mut literal,
                    &mut scanner,
                    &mut pending_high_surrogate,
                ) {
                    return true;
                }
                depth += 1;
                unicode_skip.push(*unicode_skip.last().unwrap_or(&1));
                fallback_skip.push(0);
                index += 1;
            }
            b'}' => {
                if flush_rtf_literal_for_sensitive(
                    &mut literal,
                    &mut scanner,
                    &mut pending_high_surrogate,
                ) {
                    return true;
                }
                if depth > 1 {
                    depth -= 1;
                    unicode_skip.pop();
                    fallback_skip.pop();
                }
                index += 1;
            }
            b'\\' => {
                if flush_rtf_literal_for_sensitive(
                    &mut literal,
                    &mut scanner,
                    &mut pending_high_surrogate,
                ) {
                    return true;
                }
                index += 1;
                if index >= input_limit {
                    break;
                }
                match data[index] {
                    b'\\' | b'{' | b'}' => {
                        if consume_rtf_fallback(fallback_skip.last_mut())
                            && feed_streaming_rtf_character(
                                &mut scanner,
                                &mut pending_high_surrogate,
                                char::from(data[index]),
                            )
                        {
                            return true;
                        }
                        index += 1;
                    }
                    b'\'' => {
                        while index + 2 < input_limit && data[index] == b'\'' {
                            let Some(high) = data.get(index + 1).and_then(|byte| hex_value(*byte))
                            else {
                                break;
                            };
                            let Some(low) = data.get(index + 2).and_then(|byte| hex_value(*byte))
                            else {
                                break;
                            };
                            if consume_rtf_fallback(fallback_skip.last_mut()) {
                                literal.push((high << 4) | low);
                                if literal.len() >= MAX_RTF_LITERAL_BYTES
                                    && flush_rtf_literal_for_sensitive(
                                        &mut literal,
                                        &mut scanner,
                                        &mut pending_high_surrogate,
                                    )
                                {
                                    return true;
                                }
                            }
                            index += 3;
                        }
                    }
                    b'~' => {
                        if feed_streaming_rtf_text(
                            &mut scanner,
                            &mut pending_high_surrogate,
                            "\u{00a0}",
                        ) {
                            return true;
                        }
                        index += 1;
                    }
                    b'_' => {
                        if consume_rtf_fallback(fallback_skip.last_mut())
                            && feed_streaming_rtf_character(
                                &mut scanner,
                                &mut pending_high_surrogate,
                                '-',
                            )
                        {
                            return true;
                        }
                        index += 1;
                    }
                    b'-' | b'*' | b'\n' | b'\r' => {
                        index += 1;
                    }
                    byte if byte.is_ascii_alphabetic() => {
                        let word_start = index;
                        while index < input_limit && data[index].is_ascii_alphabetic() {
                            index += 1;
                        }
                        let word = &data[word_start..index];
                        let mut parameter = None;
                        let mut sign = 1i64;
                        if index < input_limit && data[index] == b'-' {
                            sign = -1;
                            index += 1;
                        }
                        let digits_start = index;
                        let mut magnitude = 0i64;
                        while index < input_limit {
                            let Some(digit) = data
                                .get(index)
                                .and_then(|byte| (*byte as char).to_digit(10))
                            else {
                                break;
                            };
                            magnitude = magnitude
                                .saturating_mul(10)
                                .saturating_add(i64::from(digit));
                            index += 1;
                        }
                        if index > digits_start {
                            parameter = Some(sign.saturating_mul(magnitude));
                        }
                        if index < input_limit && data[index] == b' ' {
                            index += 1;
                        }
                        if let Some(value) = fallback_skip.last_mut() {
                            *value = 0;
                        }
                        if is_rtf_hidden_destination(word) && scanner.push_char(' ') {
                            return true;
                        }
                        let mut feed_result = false;
                        match word {
                            word if word.eq_ignore_ascii_case(b"uc") => {
                                let count = parameter.unwrap_or(1).max(0) as usize;
                                if let Some(value) = unicode_skip.last_mut() {
                                    *value = count;
                                }
                            }
                            word if word.eq_ignore_ascii_case(b"u") => {
                                let unit =
                                    parameter.unwrap_or(i64::from(u16::MAX)).rem_euclid(1 << 16)
                                        as u16;
                                feed_result = feed_streaming_rtf_unicode_unit(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    unit,
                                );
                                if let Some(value) = fallback_skip.last_mut() {
                                    *value = *unicode_skip.last().unwrap_or(&1);
                                }
                            }
                            word if word.eq_ignore_ascii_case(b"bin") => {
                                let count = parameter.unwrap_or_default().max(0) as usize;
                                index = index.saturating_add(count).min(input_limit);
                            }
                            word if word.eq_ignore_ascii_case(b"par")
                                || word.eq_ignore_ascii_case(b"line")
                                || word.eq_ignore_ascii_case(b"row")
                                || word.eq_ignore_ascii_case(b"sect")
                                || word.eq_ignore_ascii_case(b"page") =>
                            {
                                feed_result = feed_streaming_rtf_text(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    "\n",
                                );
                            }
                            word if word.eq_ignore_ascii_case(b"tab")
                                || word.eq_ignore_ascii_case(b"cell") =>
                            {
                                feed_result = feed_streaming_rtf_text(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    "\t",
                                );
                            }
                            word if word.eq_ignore_ascii_case(b"emdash") => {
                                feed_result = feed_streaming_rtf_character(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    '—',
                                );
                            }
                            word if word.eq_ignore_ascii_case(b"endash") => {
                                feed_result = feed_streaming_rtf_character(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    '–',
                                );
                            }
                            word if word.eq_ignore_ascii_case(b"lquote") => {
                                feed_result = feed_streaming_rtf_character(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    '‘',
                                );
                            }
                            word if word.eq_ignore_ascii_case(b"rquote") => {
                                feed_result = feed_streaming_rtf_character(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    '’',
                                );
                            }
                            word if word.eq_ignore_ascii_case(b"ldblquote") => {
                                feed_result = feed_streaming_rtf_character(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    '“',
                                );
                            }
                            word if word.eq_ignore_ascii_case(b"rdblquote") => {
                                feed_result = feed_streaming_rtf_character(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    '”',
                                );
                            }
                            word if word.eq_ignore_ascii_case(b"bullet") => {
                                feed_result = feed_streaming_rtf_character(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    '•',
                                );
                            }
                            word if word.eq_ignore_ascii_case(b"emspace")
                                || word.eq_ignore_ascii_case(b"enspace")
                                || word.eq_ignore_ascii_case(b"qmspace") =>
                            {
                                feed_result = feed_streaming_rtf_text(
                                    &mut scanner,
                                    &mut pending_high_surrogate,
                                    " ",
                                );
                            }
                            _ => {}
                        }
                        if feed_result {
                            return true;
                        }
                    }
                    _ => {
                        index += 1;
                    }
                }
            }
            b'\n' | b'\r' => {
                if flush_rtf_literal_for_sensitive(
                    &mut literal,
                    &mut scanner,
                    &mut pending_high_surrogate,
                ) {
                    return true;
                }
                index += 1;
            }
            _ => {
                if consume_rtf_fallback(fallback_skip.last_mut()) {
                    literal.push(data[index]);
                    if literal.len() >= MAX_RTF_LITERAL_BYTES
                        && flush_rtf_literal_for_sensitive(
                            &mut literal,
                            &mut scanner,
                            &mut pending_high_surrogate,
                        )
                    {
                        return true;
                    }
                }
                index += 1;
            }
        }
    }

    if flush_rtf_literal_for_sensitive(&mut literal, &mut scanner, &mut pending_high_surrogate) {
        return true;
    }
    if pending_high_surrogate.take().is_some() && scanner.push_char('\u{fffd}') {
        return true;
    }
    scanner.finish()
}

/// 将流式 RTF 解码字符追加到敏感扫描器
///
/// @param scanner 敏感文本滚动扫描器
/// @param pending_high 尚未配对的 UTF-16 高代理项
/// @param character 待追加字符
/// @return 命中敏感模式时返回 `true`
fn feed_streaming_rtf_character(
    scanner: &mut SensitiveTextScanner,
    pending_high: &mut Option<u16>,
    character: char,
) -> bool {
    if pending_high.take().is_some() && scanner.push_char('\u{fffd}') {
        return true;
    }
    scanner.push_char(character)
}

/// 将流式 RTF 解码文本片段追加到敏感扫描器
///
/// @param scanner 敏感文本滚动扫描器
/// @param pending_high 尚未配对的 UTF-16 高代理项
/// @param text 待追加文本
/// @return 命中敏感模式时返回 `true`
fn feed_streaming_rtf_text(
    scanner: &mut SensitiveTextScanner,
    pending_high: &mut Option<u16>,
    text: &str,
) -> bool {
    if pending_high.take().is_some() && scanner.push_char('\u{fffd}') {
        return true;
    }
    text.chars().any(|character| scanner.push_char(character))
}

/// 将流式 RTF Unicode UTF-16 码元追加到敏感扫描器
///
/// @param scanner 敏感文本滚动扫描器
/// @param pending_high 尚未配对的 UTF-16 高代理项
/// @param unit 当前 UTF-16 码元
/// @return 命中敏感模式时返回 `true`
fn feed_streaming_rtf_unicode_unit(
    scanner: &mut SensitiveTextScanner,
    pending_high: &mut Option<u16>,
    unit: u16,
) -> bool {
    if (0xd800..=0xdbff).contains(&unit) {
        if pending_high.replace(unit).is_some() {
            return scanner.push_char('\u{fffd}');
        }
        return false;
    }
    if (0xdc00..=0xdfff).contains(&unit) {
        let Some(high) = pending_high.take() else {
            return scanner.push_char('\u{fffd}');
        };
        let scalar = 0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00);
        return scanner.push_char(char::from_u32(scalar).unwrap_or('\u{fffd}'));
    }
    if pending_high.take().is_some() && scanner.push_char('\u{fffd}') {
        return true;
    }
    scanner.push_char(char::from_u32(u32::from(unit)).unwrap_or('\u{fffd}'))
}

/// 刷新流式 RTF 字面量缓冲区并继续敏感扫描
///
/// @param literal 当前可见字节缓冲
/// @param scanner 敏感文本滚动扫描器
/// @param pending_high 尚未配对的 UTF-16 高代理项
/// @return 命中敏感模式时返回 `true`
fn flush_rtf_literal_for_sensitive(
    literal: &mut Vec<u8>,
    scanner: &mut SensitiveTextScanner,
    pending_high: &mut Option<u16>,
) -> bool {
    if literal.is_empty() {
        return false;
    }
    let decoded = String::from_utf8(literal.clone()).unwrap_or_else(|_| {
        literal
            .iter()
            .map(|byte| decode_windows_1252(*byte))
            .collect()
    });
    let found = feed_streaming_rtf_text(scanner, pending_high, &decoded);
    literal.clear();
    found
}

/// 判断富文本表示是否为 RTF
///
/// @param mime_type 富文本 MIME 类型
/// @param data 富文本原始字节
/// @return MIME 或内容头声明 RTF 时返回 `true`
fn is_rtf_payload(mime_type: &str, data: &[u8]) -> bool {
    let media_type = mime_type.split(';').next().unwrap_or(mime_type).trim();
    if media_type.eq_ignore_ascii_case("text/rtf")
        || media_type.eq_ignore_ascii_case("application/rtf")
    {
        return true;
    }
    let start = data
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(data.len());
    data.get(start..start.saturating_add(5))
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"{\\rtf"))
}

/// 将 RTF 字节安全提取为可见纯文本
///
/// @param data RTF 原始字节
/// @return 去除控制字、隐藏目标组和转义后的文本
fn sanitize_rtf(data: &[u8]) -> String {
    sanitize_rtf_with_options(data, false)
}

/// 按是否包含隐藏目标提取 RTF 文本
///
/// 解析过程固定限制嵌套深度、输出长度和字面量缓冲大小，超限时安全截断
///
/// @param data RTF 原始字节
/// @param include_hidden 是否保留隐藏目标组和可忽略目标组中的文本
/// @return 规范化后的文本
fn sanitize_rtf_with_options(data: &[u8], include_hidden: bool) -> String {
    let input_limit = data.len().min(MAX_CLIPBOARD_OBJECT_BYTES);
    let mut output = String::with_capacity(input_limit.min(MAX_RTF_OUTPUT_BYTES));
    let mut literal = Vec::new();
    let mut suppressed = vec![false];
    let mut unicode_skip = vec![1usize];
    let mut fallback_skip = vec![0usize];
    let mut ignore_next_destination = vec![false];
    let mut pending_high_surrogate = None;
    let mut index = 0;

    while index < input_limit && output.len() < MAX_RTF_OUTPUT_BYTES {
        match data[index] {
            b'{' => {
                if suppressed.len() >= MAX_RTF_GROUP_DEPTH {
                    flush_rtf_literal(&mut literal, &mut output, &mut pending_high_surrogate);
                    break;
                }
                flush_rtf_literal(&mut literal, &mut output, &mut pending_high_surrogate);
                suppressed.push(*suppressed.last().unwrap_or(&false));
                unicode_skip.push(*unicode_skip.last().unwrap_or(&1));
                fallback_skip.push(0);
                ignore_next_destination.push(false);
                index += 1;
            }
            b'}' => {
                flush_rtf_literal(&mut literal, &mut output, &mut pending_high_surrogate);
                if suppressed.len() > 1 {
                    suppressed.pop();
                    unicode_skip.pop();
                    fallback_skip.pop();
                    ignore_next_destination.pop();
                }
                index += 1;
            }
            b'\\' => {
                flush_rtf_literal(&mut literal, &mut output, &mut pending_high_surrogate);
                index += 1;
                let Some(&symbol) = data.get(index) else {
                    break;
                };
                let hidden = *suppressed.last().unwrap_or(&false);
                match symbol {
                    b'\\' | b'{' | b'}' => {
                        if !hidden && consume_rtf_fallback(fallback_skip.last_mut()) {
                            append_rtf_character(
                                &mut output,
                                &mut pending_high_surrogate,
                                char::from(symbol),
                            );
                        }
                        index += 1;
                    }
                    b'\'' => {
                        while index + 2 < data.len() && data[index] == b'\'' {
                            let Some(high) = data.get(index + 1).and_then(|byte| hex_value(*byte))
                            else {
                                break;
                            };
                            let Some(low) = data.get(index + 2).and_then(|byte| hex_value(*byte))
                            else {
                                break;
                            };
                            if !hidden && consume_rtf_fallback(fallback_skip.last_mut()) {
                                literal.push((high << 4) | low);
                                if literal.len() >= MAX_RTF_LITERAL_BYTES {
                                    flush_rtf_literal(
                                        &mut literal,
                                        &mut output,
                                        &mut pending_high_surrogate,
                                    );
                                    if output.len() >= MAX_RTF_OUTPUT_BYTES {
                                        return normalize_visible_text(&output);
                                    }
                                }
                            }
                            index += 3;
                        }
                    }
                    b'~' => {
                        if !hidden {
                            append_rtf_text(&mut output, &mut pending_high_surrogate, "\u{00a0}");
                        }
                        index += 1;
                    }
                    b'_' => {
                        if !hidden && consume_rtf_fallback(fallback_skip.last_mut()) {
                            append_rtf_character(&mut output, &mut pending_high_surrogate, '-');
                        }
                        index += 1;
                    }
                    b'-' => {
                        index += 1;
                    }
                    b'*' => {
                        if !include_hidden {
                            if let Some(value) = ignore_next_destination.last_mut() {
                                *value = true;
                            }
                        }
                        index += 1;
                    }
                    b'\n' | b'\r' => {
                        index += 1;
                    }
                    byte if byte.is_ascii_alphabetic() => {
                        let word_start = index;
                        while data
                            .get(index)
                            .is_some_and(|byte| byte.is_ascii_alphabetic())
                        {
                            index += 1;
                        }
                        let word = &data[word_start..index];
                        let mut parameter = None;
                        let mut sign = 1i64;
                        if data.get(index) == Some(&b'-') {
                            sign = -1;
                            index += 1;
                        }
                        let digits_start = index;
                        let mut magnitude = 0i64;
                        while let Some(digit) = data
                            .get(index)
                            .and_then(|byte| (*byte as char).to_digit(10))
                        {
                            magnitude = magnitude
                                .saturating_mul(10)
                                .saturating_add(i64::from(digit));
                            index += 1;
                        }
                        if index > digits_start {
                            parameter = Some(sign.saturating_mul(magnitude));
                        }
                        if data.get(index) == Some(&b' ') {
                            index += 1;
                        }

                        let ignorable = ignore_next_destination
                            .last_mut()
                            .is_some_and(|value| std::mem::replace(value, false));
                        if !include_hidden && (ignorable || is_rtf_hidden_destination(word)) {
                            if let Some(value) = suppressed.last_mut() {
                                *value = true;
                            }
                        }
                        let hidden = *suppressed.last().unwrap_or(&false);
                        if let Some(value) = fallback_skip.last_mut() {
                            *value = 0;
                        }
                        match word {
                            word if word.eq_ignore_ascii_case(b"uc") => {
                                let count = parameter.unwrap_or(1).max(0) as usize;
                                if let Some(value) = unicode_skip.last_mut() {
                                    *value = count;
                                }
                            }
                            word if word.eq_ignore_ascii_case(b"u") && !hidden => {
                                let unit =
                                    parameter.unwrap_or(i64::from(u16::MAX)).rem_euclid(1 << 16)
                                        as u16;
                                append_rtf_unicode_unit(
                                    &mut output,
                                    &mut pending_high_surrogate,
                                    unit,
                                );
                                if let Some(value) = fallback_skip.last_mut() {
                                    *value = *unicode_skip.last().unwrap_or(&1);
                                }
                            }
                            word if word.eq_ignore_ascii_case(b"u") => {
                                if let Some(value) = fallback_skip.last_mut() {
                                    *value = *unicode_skip.last().unwrap_or(&1);
                                }
                            }
                            word if word.eq_ignore_ascii_case(b"bin") => {
                                let count = parameter.unwrap_or_default().max(0) as usize;
                                index = index.saturating_add(count).min(data.len());
                            }
                            word if !hidden
                                && (word.eq_ignore_ascii_case(b"par")
                                    || word.eq_ignore_ascii_case(b"line")
                                    || word.eq_ignore_ascii_case(b"row")
                                    || word.eq_ignore_ascii_case(b"sect")
                                    || word.eq_ignore_ascii_case(b"page")) =>
                            {
                                append_rtf_text(&mut output, &mut pending_high_surrogate, "\n");
                            }
                            word if !hidden
                                && (word.eq_ignore_ascii_case(b"tab")
                                    || word.eq_ignore_ascii_case(b"cell")) =>
                            {
                                append_rtf_text(&mut output, &mut pending_high_surrogate, "\t");
                            }
                            word if !hidden && word.eq_ignore_ascii_case(b"emdash") => {
                                append_rtf_character(&mut output, &mut pending_high_surrogate, '—');
                            }
                            word if !hidden && word.eq_ignore_ascii_case(b"endash") => {
                                append_rtf_character(&mut output, &mut pending_high_surrogate, '–');
                            }
                            word if !hidden && word.eq_ignore_ascii_case(b"lquote") => {
                                append_rtf_character(&mut output, &mut pending_high_surrogate, '‘');
                            }
                            word if !hidden && word.eq_ignore_ascii_case(b"rquote") => {
                                append_rtf_character(&mut output, &mut pending_high_surrogate, '’');
                            }
                            word if !hidden && word.eq_ignore_ascii_case(b"ldblquote") => {
                                append_rtf_character(&mut output, &mut pending_high_surrogate, '“');
                            }
                            word if !hidden && word.eq_ignore_ascii_case(b"rdblquote") => {
                                append_rtf_character(&mut output, &mut pending_high_surrogate, '”');
                            }
                            word if !hidden && word.eq_ignore_ascii_case(b"bullet") => {
                                append_rtf_character(&mut output, &mut pending_high_surrogate, '•');
                            }
                            word if !hidden
                                && (word.eq_ignore_ascii_case(b"emspace")
                                    || word.eq_ignore_ascii_case(b"enspace")
                                    || word.eq_ignore_ascii_case(b"qmspace")) =>
                            {
                                append_rtf_text(&mut output, &mut pending_high_surrogate, " ");
                            }
                            _ => {}
                        }
                    }
                    _ => {
                        index += 1;
                    }
                }
            }
            b'\n' | b'\r' => {
                flush_rtf_literal(&mut literal, &mut output, &mut pending_high_surrogate);
                index += 1;
            }
            _ => {
                if !*suppressed.last().unwrap_or(&false)
                    && consume_rtf_fallback(fallback_skip.last_mut())
                {
                    literal.push(data[index]);
                    if literal.len() >= MAX_RTF_LITERAL_BYTES {
                        flush_rtf_literal(&mut literal, &mut output, &mut pending_high_surrogate);
                        if output.len() >= MAX_RTF_OUTPUT_BYTES {
                            return normalize_visible_text(&output);
                        }
                    }
                }
                index += 1;
            }
        }
    }

    flush_rtf_literal(&mut literal, &mut output, &mut pending_high_surrogate);
    if pending_high_surrogate.take().is_some() {
        push_rtf_char(&mut output, '\u{fffd}');
    }
    normalize_visible_text(&output)
}

/// 判断 RTF 控制字是否开始一个不展示的目标组
///
/// @param word 控制字
/// @return 字体表、元数据、图片等隐藏目标返回 `true`
fn is_rtf_hidden_destination(word: &[u8]) -> bool {
    [
        "annotation",
        "atnauthor",
        "atndate",
        "atnid",
        "bkmkend",
        "bkmkstart",
        "colorschememapping",
        "colortbl",
        "datastore",
        "fldinst",
        "filetbl",
        "fonttbl",
        "footer",
        "footerf",
        "footerl",
        "footerr",
        "footnote",
        "generator",
        "header",
        "headerf",
        "headerl",
        "headerr",
        "info",
        "latentstyles",
        "listoverridetable",
        "listtable",
        "object",
        "objdata",
        "pict",
        "pn",
        "pntext",
        "revtbl",
        "rsidtbl",
        "stylesheet",
        "themedata",
        "xmlnstbl",
    ]
    .iter()
    .any(|destination| word.eq_ignore_ascii_case(destination.as_bytes()))
}

/// 输出一个 RTF Unicode UTF-16 码元
///
/// @param output 可见文本输出
/// @param pending_high 尚未配对的 UTF-16 高代理项
/// @param unit 当前 UTF-16 码元
fn append_rtf_unicode_unit(output: &mut String, pending_high: &mut Option<u16>, unit: u16) {
    if (0xd800..=0xdbff).contains(&unit) {
        if pending_high.replace(unit).is_some() {
            push_rtf_char(output, '\u{fffd}');
        }
        return;
    }
    if (0xdc00..=0xdfff).contains(&unit) {
        let Some(high) = pending_high.take() else {
            push_rtf_char(output, '\u{fffd}');
            return;
        };
        let scalar = 0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00);
        push_rtf_char(output, char::from_u32(scalar).unwrap_or('\u{fffd}'));
        return;
    }
    if pending_high.take().is_some() {
        push_rtf_char(output, '\u{fffd}');
    }
    push_rtf_char(
        output,
        char::from_u32(u32::from(unit)).unwrap_or('\u{fffd}'),
    );
}

/// 在输出长度上界内追加单个字符
///
/// @param output 可见文本输出
/// @param character 待追加字符
fn push_rtf_char(output: &mut String, character: char) {
    if output.len().saturating_add(character.len_utf8()) <= MAX_RTF_OUTPUT_BYTES {
        output.push(character);
    }
}

/// 将一个可见字符追加到 RTF 输出
///
/// @param output 可见文本输出
/// @param pending_high 尚未配对的 UTF-16 高代理项
/// @param character 待追加字符
fn append_rtf_character(output: &mut String, pending_high: &mut Option<u16>, character: char) {
    if pending_high.take().is_some() {
        push_rtf_char(output, '\u{fffd}');
    }
    push_rtf_char(output, character);
}

/// 将一段可见文本追加到 RTF 输出
///
/// @param output 可见文本输出
/// @param pending_high 尚未配对的 UTF-16 高代理项
/// @param text 待追加文本
fn append_rtf_text(output: &mut String, pending_high: &mut Option<u16>, text: &str) {
    if pending_high.take().is_some() {
        push_rtf_char(output, '\u{fffd}');
    }
    let remaining = MAX_RTF_OUTPUT_BYTES.saturating_sub(output.len());
    if remaining == 0 {
        return;
    }
    let mut end = remaining.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    output.push_str(&text[..end]);
}

/// 一次性消费当前组中剩余的 RTF Unicode fallback 计数
///
/// @param remaining 当前组剩余的 fallback 字符数
/// @return 当前字符需要输出时返回 `true`
fn consume_rtf_fallback(remaining: Option<&mut usize>) -> bool {
    match remaining {
        Some(value) if *value > 0 => {
            *value -= 1;
            false
        }
        _ => true,
    }
}

/// 刷新 RTF 可见字节缓冲并按其编码解码
///
/// @param literal 当前可见字节缓冲
/// @param output 可见文本输出
/// @param pending_high 尚未配对的 UTF-16 高代理项
fn flush_rtf_literal(literal: &mut Vec<u8>, output: &mut String, pending_high: &mut Option<u16>) {
    if literal.is_empty() {
        return;
    }
    let decoded = String::from_utf8(literal.clone()).unwrap_or_else(|_| {
        literal
            .iter()
            .map(|byte| decode_windows_1252(*byte))
            .collect()
    });
    append_rtf_text(output, pending_high, &decoded);
    literal.clear();
}

/// 解码 Windows-1252 单字节字符
///
/// @param byte RTF 十六进制或单字节内容
/// @return 对应字符，未定义控制位使用替换字符
fn decode_windows_1252(byte: u8) -> char {
    match byte {
        0x80 => '€',
        0x81 | 0x8d | 0x8f | 0x90 | 0x9d => '\u{fffd}',
        0x82 => '‚',
        0x83 => 'ƒ',
        0x84 => '„',
        0x85 => '…',
        0x86 => '†',
        0x87 => '‡',
        0x88 => 'ˆ',
        0x89 => '‰',
        0x8a => 'Š',
        0x8b => '‹',
        0x8c => 'Œ',
        0x8e => 'Ž',
        0x91 => '‘',
        0x92 => '’',
        0x93 => '“',
        0x94 => '”',
        0x95 => '•',
        0x96 => '–',
        0x97 => '—',
        0x98 => '˜',
        0x99 => '™',
        0x9a => 'š',
        0x9b => '›',
        0x9c => 'œ',
        0x9e => 'ž',
        0x9f => 'Ÿ',
        value if value < 0x20 && !matches!(value, b'\t' | b'\n' | b'\r') => '\u{fffd}',
        value => char::from(value),
    }
}

/// 将单个十六进制 ASCII 字符转换为数值
///
/// @param byte 待转换字节
/// @return 合法十六进制字符返回 `Some`，否则返回 `None`
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 解码 HTML 中常见命名字符实体和数字字符实体
///
/// @param value 已移除标签的 HTML 文本
/// @return 可见字符实体已还原的文本
fn decode_html_entities(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut cursor = 0;
    while let Some(relative_ampersand) = value[cursor..].find('&') {
        let ampersand = cursor + relative_ampersand;
        output.push_str(&value[cursor..ampersand]);
        let remaining = &value[ampersand + 1..];
        if let HtmlNumericReference::Decoded {
            character,
            consumed,
        } = parse_html_numeric_reference_prefix(remaining)
        {
            output.push(character);
            cursor = ampersand + 1 + consumed;
            continue;
        }
        let lookahead = remaining.len().min(MAX_HTML_ENTITY_LOOKAHEAD_BYTES);
        let Some(relative_semicolon) = remaining.as_bytes()[..lookahead]
            .iter()
            .position(|byte| *byte == b';')
        else {
            output.push('&');
            cursor = ampersand + 1;
            continue;
        };
        let semicolon = ampersand + 1 + relative_semicolon;
        let entity = &remaining[..relative_semicolon];
        if let Some(character) = decode_html_entity(entity) {
            output.push(character);
            cursor = semicolon + 1;
        } else {
            output.push('&');
            cursor = ampersand + 1;
        }
    }
    output.push_str(&value[cursor..]);
    output
}

/// HTML 命名实体主体的最大字节数
const MAX_HTML_ENTITY_NAME_BYTES: usize = 16;

/// 包含结束分号在内的 HTML 命名实体最大候选窗口
const MAX_HTML_ENTITY_LOOKAHEAD_BYTES: usize = MAX_HTML_ENTITY_NAME_BYTES + 1;

/// 单次 HTML 数字引用解析最多扫描的数字个数
const MAX_HTML_NUMERIC_REFERENCE_DIGITS: usize = 32;

/// HTML 数字引用候选的有界解析结果
///
/// @author LumaClip Contributors
/// @since 2026-12-28
enum HtmlNumericReference {
    /// 成功解码的字符与已消费字节数
    Decoded { character: char, consumed: usize },
    /// 数字游程超过固定窗口，需由敏感扫描保守处理
    Overlong,
    /// 当前位置并非数字引用
    NotNumeric,
}

/// 解码位于 `&` 之后的十进制或十六进制数字引用前缀
///
/// 浏览器会解析省略分号的数字引用，因此敏感扫描也按数字结束位置解码并返回已消费字节数
///
/// @param remaining `&` 之后的 HTML 文本
/// @return 有界解析得到的数字引用结果
fn parse_html_numeric_reference_prefix(remaining: &str) -> HtmlNumericReference {
    let bytes = remaining.as_bytes();
    if bytes.first() != Some(&b'#') {
        return HtmlNumericReference::NotNumeric;
    }
    let (radix, digits_start): (u32, usize) = if matches!(bytes.get(1), Some(b'x' | b'X')) {
        (16, 2)
    } else {
        (10, 1)
    };
    let digit_limit = digits_start.saturating_add(MAX_HTML_NUMERIC_REFERENCE_DIGITS);
    let mut digits_end = digits_start;
    while digits_end < bytes.len() && digits_end < digit_limit {
        if !(bytes[digits_end] as char).is_digit(radix) {
            break;
        }
        digits_end += 1;
    }
    if digits_end == digits_start {
        return HtmlNumericReference::NotNumeric;
    }
    if digits_end == digit_limit
        && bytes
            .get(digits_end)
            .is_some_and(|byte| (*byte as char).is_digit(radix))
    {
        return HtmlNumericReference::Overlong;
    }
    let Some(scalar) = u32::from_str_radix(&remaining[digits_start..digits_end], radix).ok() else {
        return HtmlNumericReference::NotNumeric;
    };
    let Some(character) = char::from_u32(scalar) else {
        return HtmlNumericReference::NotNumeric;
    };
    let consumed = if bytes.get(digits_end) == Some(&b';') {
        digits_end + 1
    } else {
        digits_end
    };
    HtmlNumericReference::Decoded {
        character,
        consumed,
    }
}

/// 判断 HTML 是否包含超过固定解析窗口的数字引用
///
/// 超长前导零数字引用可表达普通令牌字符，安全扫描无法在固定时间内穷举，
/// 因此采用保守拒绝策略，预览仍由常规解码路径处理
///
/// @param value HTML 原始文本
/// @return 存在超长数字引用时返回 `true`
fn html_contains_overlong_numeric_reference(value: &str) -> bool {
    let mut cursor = 0;
    while let Some(relative_ampersand) = value[cursor..].find('&') {
        let ampersand = cursor + relative_ampersand;
        if matches!(
            parse_html_numeric_reference_prefix(&value[ampersand + 1..]),
            HtmlNumericReference::Overlong
        ) {
            return true;
        }
        cursor = ampersand + 1;
    }
    false
}

/// 判断一段 HTML 的可见、隐藏与原始扫描视图是否包含敏感标记
///
/// @param value HTML 原始文本
/// @return 任意安全视图命中或存在无法有界解码的数字引用时返回 `true`
fn html_contains_sensitive_marker(value: &str) -> bool {
    html_contains_overlong_numeric_reference(value)
        || contains_sensitive_marker(&sanitize_rich_text_for_sensitive_scan(value))
        || contains_sensitive_marker(&html_raw_sensitive_scan_view(value))
        || contains_sensitive_marker(&sanitize_rich_text(value))
}

/// 解码一个不含首尾分隔符的 HTML 字符实体
///
/// @param entity 字符实体主体
/// @return 可识别实体返回对应字符
fn decode_html_entity(entity: &str) -> Option<char> {
    if let Some(number) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        return u32::from_str_radix(number, 16)
            .ok()
            .and_then(char::from_u32);
    }
    if let Some(number) = entity.strip_prefix('#') {
        return number.parse::<u32>().ok().and_then(char::from_u32);
    }
    // 完整覆盖 HTML5 中映射到 ASCII 令牌字符和标点的命名引用
    match entity.to_ascii_lowercase().as_str() {
        "tab" => Some('\t'),
        "newline" => Some('\n'),
        "excl" => Some('!'),
        "quot" => Some('"'),
        "num" => Some('#'),
        "dollar" => Some('$'),
        "percnt" => Some('%'),
        "amp" => Some('&'),
        "apos" => Some('\''),
        "lpar" => Some('('),
        "rpar" => Some(')'),
        "ast" | "midast" => Some('*'),
        "plus" => Some('+'),
        "comma" => Some(','),
        "period" => Some('.'),
        "sol" => Some('/'),
        "colon" => Some(':'),
        "semi" => Some(';'),
        "lt" => Some('<'),
        "equals" => Some('='),
        "gt" => Some('>'),
        "quest" => Some('?'),
        "commat" => Some('@'),
        "lsqb" | "lbrack" => Some('['),
        "bsol" => Some('\\'),
        "rsqb" | "rbrack" => Some(']'),
        "hat" => Some('^'),
        "lowbar" | "underbar" => Some('_'),
        "grave" | "diacriticalgrave" => Some('`'),
        "lcub" | "lbrace" => Some('{'),
        "verbar" | "vert" | "verticalline" => Some('|'),
        "rcub" | "rbrace" => Some('}'),
        "nbsp" | "nonbreakingspace" => Some('\u{00a0}'),
        // 排版连字符在浏览器中与令牌分隔符视觉等价，保守映射为 ASCII 连字符
        "hyphen" | "dash" => Some('-'),
        _ => None,
    }
}

/// 将可见文本中的连续空白规范为单个空格
///
/// @param value 待规范化文本
/// @return 不包含首尾空白和连续空白的文本
fn normalize_visible_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 外部端口返回的稳定错误
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortError {
    /// 面向调用方的稳定错误代码
    pub code: String,
    /// 用于展示或诊断的错误说明
    pub message: String,
}

/// 从系统剪切板观察到的一次变化
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardObservation {
    /// 观察到变化时的来源应用元数据
    pub source_app: Option<SourceApp>,
    /// 平台观察到变化的时间戳
    pub observed_at_ms: i64,
    /// 平台或上游规则给出的敏感状态
    pub sensitive: SensitiveState,
    /// 同一次观察中可用的全部内容表示
    pub representations: ClipboardRepresentations,
}

impl ClipboardObservation {
    /// 创建一次纯文本剪切板观察结果
    ///
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给应用服务处理的观察结果
    pub fn new(
        plain_text: impl Into<String>,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        let plain_text = plain_text.into();
        Self {
            source_app,
            observed_at_ms,
            sensitive: SensitiveState::Normal,
            representations: ClipboardRepresentations::from_plain_text(plain_text),
        }
    }

    /// 创建一条带有敏感状态的剪切板观察结果
    ///
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @param sensitive 平台或规则识别出的敏感状态
    /// @return 可交给应用服务处理的观察结果
    pub fn with_sensitive_state(
        plain_text: impl Into<String>,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
        sensitive: SensitiveState,
    ) -> Self {
        let plain_text = plain_text.into();
        Self {
            source_app,
            observed_at_ms,
            sensitive,
            representations: ClipboardRepresentations::from_plain_text(plain_text),
        }
    }

    /// 创建包含全部内容表示的剪切板观察结果
    ///
    /// @param representations 可用内容表示
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给应用服务处理的观察结果
    pub fn with_representations(
        representations: ClipboardRepresentations,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        Self {
            source_app,
            observed_at_ms,
            sensitive: SensitiveState::Normal,
            representations,
        }
    }

    /// 创建包含全部内容表示和敏感状态的观察结果
    ///
    /// @param representations 可用内容表示
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @param sensitive 平台或规则识别出的敏感状态
    /// @return 可交给应用服务处理的观察结果
    pub fn with_representations_and_sensitive_state(
        representations: ClipboardRepresentations,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
        sensitive: SensitiveState,
    ) -> Self {
        let mut observation =
            Self::with_representations(representations, source_app, observed_at_ms);
        observation.sensitive = sensitive;
        observation
    }

    /// 按需借用表示集合中的纯文本正文
    ///
    /// @return 存在纯文本表示时返回正文，否则返回空字符串
    pub fn plain_text(&self) -> &str {
        self.representations.plain_text().unwrap_or("")
    }

    /// 计算观察对象中全部内容表示占用的数据量
    ///
    /// @return 内容表示占用的字节数
    pub fn size_bytes(&self) -> usize {
        self.representations
            .iter()
            .fold(0usize, |size, representation| {
                size.saturating_add(representation_size_bytes(representation))
            })
    }

    /// 判断观察对象是否超过单项大小限制
    ///
    /// @return 超过限制时返回 `true`
    pub fn exceeds_size_limit(&self) -> bool {
        self.size_bytes() > MAX_CLIPBOARD_OBJECT_BYTES
    }

    /// 在采集线程预计算敏感状态、来源规范化与表示摘要
    ///
    /// 这些步骤只读取观察本身，不访问历史或 UI 状态；主线程可直接复用结果，
    /// 避免在界面线程重复执行 HTML/RTF 敏感扫描和大对象摘要
    ///
    /// @return 可随观察值一起投递的预计算结果
    pub fn prepare_capture(&self) -> PreparedCapture {
        let source_app = normalize_source_app(self.source_app.clone());
        let empty = self.representations.is_empty();
        let exceeds_size_limit = !empty && self.exceeds_size_limit();
        if self.sensitive != SensitiveState::Normal || empty || exceeds_size_limit {
            return PreparedCapture {
                source_app,
                exceeds_size_limit,
                contains_sensitive_content: false,
                representation_digest: 0,
            };
        }
        let contains_sensitive_content = contains_sensitive_marker(self.plain_text())
            || contains_sensitive_representation(&self.representations);
        let representation_digest = if contains_sensitive_content {
            0
        } else {
            crate::history::representations_digest(&self.representations)
        };
        PreparedCapture {
            source_app,
            exceeds_size_limit: false,
            contains_sensitive_content,
            representation_digest,
        }
    }
}

/// 采集线程预计算完成的观察信息
///
/// 敏感扫描、来源规范化和表示摘要都属于纯 Rust 计算，可在采集线程完成；
/// 主线程只保留需要访问历史状态与界面状态的步骤
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedCapture {
    /// 已规范化的来源应用
    source_app: Option<SourceApp>,
    /// 观察是否超过单项大小上限
    exceeds_size_limit: bool,
    /// 正文敏感扫描是否命中
    contains_sensitive_content: bool,
    /// 内容表示集合的固定大小去重摘要
    representation_digest: u128,
}

/// 计算单个内容表示占用的数据量
///
/// @param representation 内容表示
/// @return 内容表示占用的字节数
fn representation_size_bytes(representation: &ClipboardRepresentation) -> usize {
    match representation {
        ClipboardRepresentation::PlainText(text) | ClipboardRepresentation::Html(text) => {
            text.len()
        }
        ClipboardRepresentation::RichText { mime_type, data }
        | ClipboardRepresentation::Image { mime_type, data } => {
            mime_type.len().saturating_add(data.len())
        }
        ClipboardRepresentation::File {
            name,
            mime_type,
            uri,
        } => name
            .len()
            .saturating_add(mime_type.as_deref().unwrap_or_default().len())
            .saturating_add(uri.len()),
        ClipboardRepresentation::Uri { uri } => uri.len(),
    }
}

/// 平台观察端口单次轮询结果
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardObservationPoll {
    /// 平台暂无新的剪切板变化
    Idle,
    /// 平台已消费变化，但没有可交给应用服务的观察值
    Discarded,
    /// 平台产生了可交给应用服务的观察值
    Observed(ClipboardObservation),
}

/// 平台观察端口在失败时附带的上下文
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardObservationPollError {
    /// 平台返回的稳定错误
    pub error: PortError,
    /// 失败前是否已经观察到剪切板变化
    pub change_observed: bool,
}

/// 提供后台剪切板观察结果的端口
///
/// 平台监听线程只负责读取和去重快照，应用服务仍在常驻事件循环线程中执行敏感过滤、持久化和 UI 事件映射
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait ClipboardObservationPort: Send {
    /// 读取下一条尚未消费的观察结果
    ///
    /// @return 有变化时返回观察结果，没有变化时返回 `None`
    /// @throws PortError 平台剪切板读取失败时返回
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError>;

    /// 轮询一次平台观察结果并保留变化是否已被消费的语义
    ///
    /// 默认实现把旧端口映射为观察或空闲；能够区分无支持类型与空闲的平台实现应覆盖该入口
    ///
    /// @return 空闲、已丢弃变化或可投递的观察结果
    /// @throws ClipboardObservationPollError 平台读取失败时返回，并标明失败前是否已看到变化
    fn poll_observation(
        &mut self,
    ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
        match self.next_observation() {
            Ok(Some(observation)) => Ok(ClipboardObservationPoll::Observed(observation)),
            Ok(None) => Ok(ClipboardObservationPoll::Idle),
            Err(error) => Err(ClipboardObservationPollError {
                error,
                change_observed: false,
            }),
        }
    }

    /// 返回最近一次轮询实际消费的平台变化版本
    ///
    /// 原生平台若能提供精确变化令牌，应返回该令牌供写回抑制匹配；无法提供时返回 `None`
    ///
    /// @return 平台变化版本，无法提供或未消费变化时返回 `None`
    fn last_consumed_revision(&self) -> Option<u64> {
        None
    }
}

impl<T> ClipboardObservationPort for Box<T>
where
    T: ClipboardObservationPort + ?Sized,
{
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        (**self).next_observation()
    }

    fn poll_observation(
        &mut self,
    ) -> Result<ClipboardObservationPoll, ClipboardObservationPollError> {
        (**self).poll_observation()
    }

    fn last_consumed_revision(&self) -> Option<u64> {
        (**self).last_consumed_revision()
    }
}

/// 处理一次剪切板观察结果后的持久化结果
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureResult {
    /// 创建了新的历史条目
    Added(ClipRecord),
    /// 更新了等价历史条目的最近复制信息
    Updated(ClipRecord),
    /// 观察结果没有进入历史
    Ignored,
}

/// 一次采集提交的结果及同一事务内实际淘汰的条目标识
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureOutcome {
    /// 新增、更新或忽略结果
    pub result: CaptureResult,
    /// 本次采集内联保留清理实际删除的条目标识
    pub evicted_ids: Vec<i64>,
}

impl CaptureOutcome {
    /// 由兼容的旧采集结果构造不携带淘汰标识的结果
    ///
    /// @param result 旧采集结果
    /// @return 淘汰标识为空的采集结果
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    pub fn from_result(result: CaptureResult) -> Self {
        Self {
            result,
            evicted_ids: Vec::new(),
        }
    }
}

impl PortError {
    /// 创建一个外部端口错误
    ///
    /// @param code 稳定错误代码
    /// @param message 错误说明
    /// @return 新的外部端口错误
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// 平台能力不可用的强类型稳定原因
///
/// 原因枚举取代跨层传递的自由中文文本，界面层按该枚举映射到各语言的可翻译资源
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapabilityUnavailableReason {
    /// 全局快捷键尚未注册
    HotkeyNotRegistered,
    /// 全局快捷键已被其他应用占用
    HotkeyConflict,
    /// 全局快捷键后端暂时不可用
    HotkeyUnavailable,
    /// 当前平台未接入剪切板边界
    ClipboardBoundaryNotConnected,
    /// 当前平台未接入全局快捷键边界
    GlobalHotkeyBoundaryNotConnected,
    /// 当前平台未接入自动粘贴边界
    AutoPasteBoundaryNotConnected,
    /// 当前平台未接入前台窗口边界
    ForegroundWindowBoundaryNotConnected,
    /// 该能力由宿主应用单独探测
    HostProbedSeparately,
    /// macOS 剪切板能力正在后台探测
    MacosClipboardProbing,
    /// macOS Accessibility 授权状态正在后台探测
    MacosAccessibilityProbing,
    /// macOS 自动粘贴能力正在后台探测
    MacosAutoPasteProbing,
    /// macOS 来源应用能力正在后台探测
    MacosSourceAppProbing,
    /// macOS 原前台窗口能力正在后台探测
    MacosForegroundWindowProbing,
    /// 未获得 macOS Accessibility 辅助功能权限
    MacosAccessibilityRequired,
    /// 当前构建无法独立确认 macOS Accessibility 授权
    MacosAccessibilityUnverifiable,
    /// macOS Accessibility 授权状态当前不可用
    MacosAccessibilityUnavailable,
    /// 当前会话无法访问 NSPasteboard
    MacosPasteboardUnavailable,
    /// AppKit NSPasteboard 不可用，仅保留纯文本写回
    MacosPasteboardFallbackPlainTextOnly,
    /// AppKit NSPasteboard 不可用，外部命令能力由后台探测确认
    MacosPasteboardProbingInBackground,
    /// 未找到可用的 macOS 剪切板边界
    MacosNoClipboardBoundary,
    /// 自动粘贴需要可独立确认的 macOS Accessibility 授权
    MacosAutoPasteRequiresAccessibility,
    /// 未找到 osascript 自动粘贴边界
    MacosAutoPasteOsascriptUnavailable,
    /// System Events 自动化查询不可用
    MacosAutoPasteSystemEventsUnavailable,
    /// macOS 自动化能力由后台探测确认
    MacosAutoPasteProbingInBackground,
    /// macOS 自动粘贴能力当前不可用
    MacosAutoPasteUnavailable,
    /// macOS 来源应用信息当前不可用
    MacosSourceAppUnavailable,
    /// NSWorkspace 未返回当前前台应用
    MacosForegroundAppUnavailable,
    /// macOS 剪切板 helper 不可用
    MacosClipboardHelperUnavailable,
    /// macOS 剪切板 helper 请求超时
    MacosClipboardHelperTimedOut,
    /// macOS 剪切板 helper 响应无效
    MacosClipboardHelperProtocolError,
    /// macOS 剪切板 helper 进程不可用
    MacosClipboardHelperProcessFailed,
    /// 当前变化版本读取失败，等待下一次剪切板变化
    MacosClipboardHelperQuarantined,
    /// macOS 剪切板当前不可用
    MacosClipboardUnavailable,
    /// 无法读取 macOS 剪切板
    MacosClipboardReadFailed,
    /// 无法写入 macOS 剪切板
    MacosClipboardWriteFailed,
    /// 无法确认 macOS 剪切板写回结果
    MacosClipboardWriteOutcomeUnknown,
    /// 剪切板对象超过单项大小限制
    MacosClipboardSizeLimitExceeded,
    /// 剪切板元数据超过大小限制
    MacosClipboardMetadataLimitExceeded,
    /// 剪切板条目数量超过限制
    MacosClipboardItemLimitExceeded,
    /// 剪切板类型数量超过限制
    MacosClipboardTypeLimitExceeded,
    /// macOS 原生热键端口等待宿主消息循环接入
    MacosHotkeyLoopNotConnected,
    /// 未找到 powershell.exe 系统边界
    WindowsPowerShellUnavailable,
    /// Windows 原生热键端口等待宿主消息循环接入
    WindowsHotkeyLoopNotConnected,
    /// 当前进程没有可用的 X11 DISPLAY
    X11DisplayUnavailable,
    /// 仅找到 xsel，无法可靠查询 X11 敏感声明，需要 xclip
    X11XselOnlyMissingXclip,
    /// 未找到 xclip 或 xsel 剪切板命令
    X11ClipboardCommandUnavailable,
    /// 未找到 xdotool，窗口恢复和自动粘贴不可用
    X11XdotoolUnavailable,
    /// X11 原生热键端口等待宿主消息循环接入
    X11HotkeyLoopNotConnected,
    /// 当前进程不是 Wayland 会话
    WaylandNotWaylandSession,
    /// 尚未探测 data-control 协议
    WaylandDataControlNotProbed,
    /// compositor 未发布 data-control 协议
    WaylandDataControlProtocolUnavailable,
    /// 未找到可用的 wl-paste/wl-copy data-control 边界
    WaylandWlClipboardUnavailable,
    /// 尚未探测 GlobalShortcuts portal
    WaylandGlobalShortcutsNotProbed,
    /// Wayland GlobalShortcuts portal 尚未接入
    WaylandGlobalShortcutsNotIntegrated,
    /// GlobalShortcuts portal 不可用
    WaylandGlobalShortcutsUnavailable,
    /// Wayland compositor 安全策略不保证自动粘贴
    WaylandAutoPasteUnsupported,
    /// Wayland 不提供可靠的原前台窗口恢复接口
    WaylandForegroundRestoreUnsupported,
    /// 剪切板权限或能力不可用
    ClipboardPermissionUnavailable,
    /// 自动粘贴权限不可用
    AutoPastePermissionUnavailable,
    /// 前台窗口恢复权限或能力不可用
    ForegroundRestoreUnavailable,
    /// 来源应用信息不可用
    SourceAppUnavailable,
    /// 窗口属性不可见
    WindowPropertiesUnavailable,
    /// 未知或未分类的能力不可用原因
    Unknown,
}

impl CapabilityUnavailableReason {
    /// 全部能力不可用原因变体列表，供穷举本地化与契约测试使用
    pub const ALL: &'static [Self] = &[
        Self::HotkeyNotRegistered,
        Self::HotkeyConflict,
        Self::HotkeyUnavailable,
        Self::ClipboardBoundaryNotConnected,
        Self::GlobalHotkeyBoundaryNotConnected,
        Self::AutoPasteBoundaryNotConnected,
        Self::ForegroundWindowBoundaryNotConnected,
        Self::HostProbedSeparately,
        Self::MacosClipboardProbing,
        Self::MacosAccessibilityProbing,
        Self::MacosAutoPasteProbing,
        Self::MacosSourceAppProbing,
        Self::MacosForegroundWindowProbing,
        Self::MacosAccessibilityRequired,
        Self::MacosAccessibilityUnverifiable,
        Self::MacosAccessibilityUnavailable,
        Self::MacosPasteboardUnavailable,
        Self::MacosPasteboardFallbackPlainTextOnly,
        Self::MacosPasteboardProbingInBackground,
        Self::MacosNoClipboardBoundary,
        Self::MacosAutoPasteRequiresAccessibility,
        Self::MacosAutoPasteOsascriptUnavailable,
        Self::MacosAutoPasteSystemEventsUnavailable,
        Self::MacosAutoPasteProbingInBackground,
        Self::MacosAutoPasteUnavailable,
        Self::MacosSourceAppUnavailable,
        Self::MacosForegroundAppUnavailable,
        Self::MacosClipboardHelperUnavailable,
        Self::MacosClipboardHelperTimedOut,
        Self::MacosClipboardHelperProtocolError,
        Self::MacosClipboardHelperProcessFailed,
        Self::MacosClipboardHelperQuarantined,
        Self::MacosClipboardUnavailable,
        Self::MacosClipboardReadFailed,
        Self::MacosClipboardWriteFailed,
        Self::MacosClipboardWriteOutcomeUnknown,
        Self::MacosClipboardSizeLimitExceeded,
        Self::MacosClipboardMetadataLimitExceeded,
        Self::MacosClipboardItemLimitExceeded,
        Self::MacosClipboardTypeLimitExceeded,
        Self::MacosHotkeyLoopNotConnected,
        Self::WindowsPowerShellUnavailable,
        Self::WindowsHotkeyLoopNotConnected,
        Self::X11DisplayUnavailable,
        Self::X11XselOnlyMissingXclip,
        Self::X11ClipboardCommandUnavailable,
        Self::X11XdotoolUnavailable,
        Self::X11HotkeyLoopNotConnected,
        Self::WaylandNotWaylandSession,
        Self::WaylandDataControlNotProbed,
        Self::WaylandDataControlProtocolUnavailable,
        Self::WaylandWlClipboardUnavailable,
        Self::WaylandGlobalShortcutsNotProbed,
        Self::WaylandGlobalShortcutsNotIntegrated,
        Self::WaylandGlobalShortcutsUnavailable,
        Self::WaylandAutoPasteUnsupported,
        Self::WaylandForegroundRestoreUnsupported,
        Self::ClipboardPermissionUnavailable,
        Self::AutoPastePermissionUnavailable,
        Self::ForegroundRestoreUnavailable,
        Self::SourceAppUnavailable,
        Self::WindowPropertiesUnavailable,
        Self::Unknown,
    ];

    /// 返回对应的稳定小写蛇形诊断码
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HotkeyNotRegistered => "hotkey_not_registered",
            Self::HotkeyConflict => "hotkey_conflict",
            Self::HotkeyUnavailable => "hotkey_unavailable",
            Self::ClipboardBoundaryNotConnected => "clipboard_boundary_not_connected",
            Self::GlobalHotkeyBoundaryNotConnected => "global_hotkey_boundary_not_connected",
            Self::AutoPasteBoundaryNotConnected => "auto_paste_boundary_not_connected",
            Self::ForegroundWindowBoundaryNotConnected => {
                "foreground_window_boundary_not_connected"
            }
            Self::HostProbedSeparately => "host_probed_separately",
            Self::MacosClipboardProbing => "macos_clipboard_probing",
            Self::MacosAccessibilityProbing => "macos_accessibility_probing",
            Self::MacosAutoPasteProbing => "macos_auto_paste_probing",
            Self::MacosSourceAppProbing => "macos_source_app_probing",
            Self::MacosForegroundWindowProbing => "macos_foreground_window_probing",
            Self::MacosAccessibilityRequired => "macos_accessibility_required",
            Self::MacosAccessibilityUnverifiable => "macos_accessibility_unverifiable",
            Self::MacosAccessibilityUnavailable => "macos_accessibility_unavailable",
            Self::MacosPasteboardUnavailable => "macos_pasteboard_unavailable",
            Self::MacosPasteboardFallbackPlainTextOnly => {
                "macos_pasteboard_fallback_plain_text_only"
            }
            Self::MacosPasteboardProbingInBackground => "macos_pasteboard_probing_in_background",
            Self::MacosNoClipboardBoundary => "macos_no_clipboard_boundary",
            Self::MacosAutoPasteRequiresAccessibility => "macos_auto_paste_requires_accessibility",
            Self::MacosAutoPasteOsascriptUnavailable => "macos_auto_paste_osascript_unavailable",
            Self::MacosAutoPasteSystemEventsUnavailable => {
                "macos_auto_paste_system_events_unavailable"
            }
            Self::MacosAutoPasteProbingInBackground => "macos_auto_paste_probing_in_background",
            Self::MacosAutoPasteUnavailable => "macos_auto_paste_unavailable",
            Self::MacosSourceAppUnavailable => "macos_source_app_unavailable",
            Self::MacosForegroundAppUnavailable => "macos_foreground_app_unavailable",
            Self::MacosClipboardHelperUnavailable => "macos_clipboard_helper_unavailable",
            Self::MacosClipboardHelperTimedOut => "macos_clipboard_helper_timed_out",
            Self::MacosClipboardHelperProtocolError => "macos_clipboard_helper_protocol_error",
            Self::MacosClipboardHelperProcessFailed => "macos_clipboard_helper_process_failed",
            Self::MacosClipboardHelperQuarantined => "macos_clipboard_helper_quarantined",
            Self::MacosClipboardUnavailable => "macos_clipboard_unavailable",
            Self::MacosClipboardReadFailed => "macos_clipboard_read_failed",
            Self::MacosClipboardWriteFailed => "macos_clipboard_write_failed",
            Self::MacosClipboardWriteOutcomeUnknown => "macos_clipboard_write_outcome_unknown",
            Self::MacosClipboardSizeLimitExceeded => "macos_clipboard_size_limit_exceeded",
            Self::MacosClipboardMetadataLimitExceeded => "macos_clipboard_metadata_limit_exceeded",
            Self::MacosClipboardItemLimitExceeded => "macos_clipboard_item_limit_exceeded",
            Self::MacosClipboardTypeLimitExceeded => "macos_clipboard_type_limit_exceeded",
            Self::MacosHotkeyLoopNotConnected => "macos_hotkey_loop_not_connected",
            Self::WindowsPowerShellUnavailable => "windows_powershell_unavailable",
            Self::WindowsHotkeyLoopNotConnected => "windows_hotkey_loop_not_connected",
            Self::X11DisplayUnavailable => "x11_display_unavailable",
            Self::X11XselOnlyMissingXclip => "x11_xsel_only_missing_xclip",
            Self::X11ClipboardCommandUnavailable => "x11_clipboard_command_unavailable",
            Self::X11XdotoolUnavailable => "x11_xdotool_unavailable",
            Self::X11HotkeyLoopNotConnected => "x11_hotkey_loop_not_connected",
            Self::WaylandNotWaylandSession => "wayland_not_wayland_session",
            Self::WaylandDataControlNotProbed => "wayland_data_control_not_probed",
            Self::WaylandDataControlProtocolUnavailable => {
                "wayland_data_control_protocol_unavailable"
            }
            Self::WaylandWlClipboardUnavailable => "wayland_wl_clipboard_unavailable",
            Self::WaylandGlobalShortcutsNotProbed => "wayland_global_shortcuts_not_probed",
            Self::WaylandGlobalShortcutsNotIntegrated => "wayland_global_shortcuts_not_integrated",
            Self::WaylandGlobalShortcutsUnavailable => "wayland_global_shortcuts_unavailable",
            Self::WaylandAutoPasteUnsupported => "wayland_auto_paste_unsupported",
            Self::WaylandForegroundRestoreUnsupported => "wayland_foreground_restore_unsupported",
            Self::ClipboardPermissionUnavailable => "clipboard_permission_unavailable",
            Self::AutoPastePermissionUnavailable => "auto_paste_permission_unavailable",
            Self::ForegroundRestoreUnavailable => "foreground_restore_unavailable",
            Self::SourceAppUnavailable => "source_app_unavailable",
            Self::WindowPropertiesUnavailable => "window_properties_unavailable",
            Self::Unknown => "unknown_reason",
        }
    }
}

impl std::fmt::Display for CapabilityUnavailableReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 平台能力的单项状态
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityStatus {
    /// 能力可用
    Available,
    /// 能力不可用并附带强类型稳定原因
    Unavailable { reason: CapabilityUnavailableReason },
}

/// 当前平台对常驻壳所需能力的快照
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlatformCapabilities {
    /// 系统剪切板读写能力
    pub clipboard: CapabilityStatus,
    /// 全局快捷键能力
    pub global_hotkey: CapabilityStatus,
    /// 自动粘贴能力
    pub auto_paste: CapabilityStatus,
    /// 原前台窗口恢复能力
    pub foreground_window: CapabilityStatus,
}

/// 单条已删除历史及其完整内容表示快照
///
/// 快照只用于同一进程内撤销，不应写入持久化撤销记录
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeletedHistoryEntry {
    /// 被删除时的完整历史条目元数据
    pub record: ClipRecord,
    /// 被删除时该条目的全部可用内容表示
    pub representations: ClipboardRepresentations,
}

/// 单次删除操作返回的完整临时快照
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct DeletedHistorySnapshot {
    /// 按删除操作返回顺序排列的条目快照
    pub entries: Vec<DeletedHistoryEntry>,
}

impl DeletedHistorySnapshot {
    /// 返回快照中的条目数量
    ///
    /// @return 已删除条目数量
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 判断快照是否为空
    ///
    /// @return 没有条目时返回 `true`
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl PlatformCapabilities {
    /// 创建所有能力可用的快照
    ///
    /// @return 所有能力均可用的平台能力快照
    pub fn available() -> Self {
        Self {
            clipboard: CapabilityStatus::Available,
            global_hotkey: CapabilityStatus::Available,
            auto_paste: CapabilityStatus::Available,
            foreground_window: CapabilityStatus::Available,
        }
    }
}

/// 提供剪切板历史读写能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait HistoryPort: Send {
    /// 执行一页历史搜索
    ///
    /// @param query 搜索条件和分页参数
    /// @return 搜索结果页
    /// @throws PortError 历史存储不可用时返回
    fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError>;

    /// 读取指定历史条目
    ///
    /// @param id 条目标识
    /// @return 条目存在时返回条目，否则返回 `None`
    /// @throws PortError 历史存储不可用时返回
    fn get(&mut self, id: i64) -> Result<Option<ClipRecord>, PortError>;

    /// 切换指定条目的固定状态
    ///
    /// @param id 条目标识
    /// @return 更新后的条目
    /// @throws PortError 条目不存在或历史存储不可用时返回
    fn toggle_pinned(&mut self, id: i64) -> Result<ClipRecord, PortError>;

    /// 删除指定历史条目并返回同进程内存快照
    ///
    /// @param id 条目标识
    /// @return 被删除条目的完整快照，条目不存在时为空快照
    /// @throws PortError 历史存储不可用时返回
    fn delete(&mut self, id: i64) -> Result<DeletedHistorySnapshot, PortError>;

    /// 删除指定的多条历史记录并返回同进程内存快照
    ///
    /// @param ids 待删除的条目标识
    /// @return 实际删除条目的完整快照
    /// @throws PortError 历史存储不可用时返回
    fn delete_many(&mut self, ids: &[i64]) -> Result<DeletedHistorySnapshot, PortError> {
        let mut snapshot = DeletedHistorySnapshot::default();
        for id in ids {
            snapshot.entries.extend(self.delete(*id)?.entries);
        }
        Ok(snapshot)
    }

    /// 在同一事务中恢复删除快照中的普通条目
    ///
    /// 只恢复敏感状态为普通且当前不存在的原持久化条目，已存在的标识不得覆盖
    ///
    /// @param snapshot 删除时保留的临时快照
    /// @return 实际恢复的条目标识列表
    /// @throws PortError 历史存储不可用或提交失败时返回
    fn restore_deleted(&mut self, snapshot: &DeletedHistorySnapshot)
        -> Result<Vec<i64>, PortError>;

    /// 清理普通历史并返回已删除的标识
    ///
    /// @return 已删除条目标识列表
    /// @throws PortError 历史存储不可用时返回
    fn clear_history(&mut self) -> Result<Vec<i64>, PortError>;

    /// 清除全部历史记录，包括固定条目
    ///
    /// 默认实现通过一次完整搜索获得标识，具体存储可以覆盖以提高效率
    ///
    /// @return 已删除条目标识列表
    /// @throws PortError 历史存储不可用时返回
    fn clear_all(&mut self) -> Result<Vec<i64>, PortError> {
        let page = self.search(&SearchQuery {
            text: String::new(),
            offset: 0,
            limit: u32::MAX,
            kind: None,
            pinned_filter: PinnedFilter::All,
        })?;
        let ids = page
            .items
            .iter()
            .map(|record| record.id)
            .collect::<Vec<_>>();
        let snapshot = self.delete_many(&ids)?;
        Ok(snapshot
            .entries
            .into_iter()
            .map(|entry| entry.record.id)
            .collect())
    }

    /// 按历史端口默认策略执行一次自动保留清理
    ///
    /// @return 已删除条目标识列表
    /// @throws PortError 历史存储不可用时返回
    fn retention_cleanup(&mut self) -> Result<Vec<i64>, PortError> {
        Ok(Vec::new())
    }

    /// 处理一次系统剪切板纯文本观察结果
    ///
    /// 默认实现用于兼容尚未支持采集的历史端口
    ///
    /// @param _observation 剪切板观察结果
    /// @return 新建、更新或忽略结果
    /// @throws PortError 历史存储不可用或不支持采集时返回
    fn capture(&mut self, _observation: &ClipboardObservation) -> Result<CaptureResult, PortError> {
        Err(PortError::new(
            "capture_unsupported",
            "当前历史端口不支持剪切板采集",
        ))
    }

    /// 处理一次包含多种表示的剪切板观察结果
    ///
    /// 未升级的历史端口会回退到纯文本采集，保证旧端口仍可运行
    ///
    /// @param observation 剪切板观察结果
    /// @return 新建、更新或忽略结果
    /// @throws PortError 历史存储不可用时返回
    fn capture_with_representations(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureResult, PortError> {
        self.capture(observation)
    }

    /// 处理一次已完成敏感与大小预检的剪切板观察
    ///
    /// 默认实现回退到常规采集，兼容尚未接入预检摘要的历史端口
    ///
    /// @param observation 已通过预检的剪切板观察结果
    /// @param _incoming_digest 观察内容表示集合的固定大小摘要
    /// @return 新建、更新或忽略结果
    /// @throws PortError 历史存储不可用时返回
    fn capture_with_representations_prevalidated(
        &mut self,
        observation: &ClipboardObservation,
        _incoming_digest: u128,
    ) -> Result<CaptureResult, PortError> {
        self.capture_with_representations(observation)
    }

    /// 处理一次系统剪切板纯文本观察并返回内联淘汰标识
    ///
    /// 默认实现回退到兼容采集入口，旧历史端口不会报告淘汰条目
    ///
    /// @param observation 剪切板观察结果
    /// @return 采集结果及本次采集内联清理实际删除的条目标识
    /// @throws PortError 历史存储不可用或不支持采集时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    fn capture_outcome(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureOutcome, PortError> {
        self.capture(observation).map(CaptureOutcome::from_result)
    }

    /// 处理一次包含多种表示的观察结果并返回内联淘汰标识
    ///
    /// 默认实现回退到兼容采集入口，旧历史端口不会报告淘汰条目
    ///
    /// @param observation 剪切板观察结果
    /// @return 采集结果及本次采集内联清理实际删除的条目标识
    /// @throws PortError 历史存储不可用时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    fn capture_with_representations_outcome(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureOutcome, PortError> {
        self.capture_with_representations(observation)
            .map(CaptureOutcome::from_result)
    }

    /// 处理一次已完成预检的观察结果并返回内联淘汰标识
    ///
    /// 默认实现回退到兼容预检入口，旧历史端口不会报告淘汰条目
    ///
    /// @param observation 已通过预检的剪切板观察结果
    /// @param incoming_digest 观察内容表示集合的固定大小摘要
    /// @return 采集结果及本次采集内联清理实际删除的条目标识
    /// @throws PortError 历史存储不可用时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    fn capture_with_representations_prevalidated_outcome(
        &mut self,
        observation: &ClipboardObservation,
        incoming_digest: u128,
    ) -> Result<CaptureOutcome, PortError> {
        self.capture_with_representations_prevalidated(observation, incoming_digest)
            .map(CaptureOutcome::from_result)
    }

    /// 读取条目可用的全部内容表示
    ///
    /// 未升级的历史端口从旧的纯文本字段派生一个表示
    ///
    /// @param id 条目标识
    /// @return 表示集合，条目不存在时返回 `None`
    /// @throws PortError 历史存储不可用时返回
    fn representations(&mut self, id: i64) -> Result<Option<ClipboardRepresentations>, PortError> {
        Ok(self.get(id)?.map(|record| {
            record
                .plain_text
                .map(ClipboardRepresentations::from_plain_text)
                .unwrap_or_default()
        }))
    }

    /// 标记历史条目已被用户选择
    ///
    /// @param _id 条目标识
    /// @return 标记成功时返回 `Ok(())`
    /// @throws PortError 历史存储不可用时返回
    fn mark_used(&mut self, _id: i64) -> Result<(), PortError> {
        Ok(())
    }

    /// 在指定时间标记历史条目已被用户选择
    ///
    /// 默认实现兼容尚未支持确定性时钟的历史端口
    ///
    /// @param id 条目标识
    /// @param _now_ms 标记发生时的 Unix 毫秒时间戳
    /// @return 标记成功时返回 `Ok(())`
    /// @throws PortError 历史存储不可用时返回
    fn mark_used_at(&mut self, id: i64, _now_ms: i64) -> Result<(), PortError> {
        self.mark_used(id)
    }

    /// 返回已持久化的来源应用忽略规则
    ///
    /// @return 来源应用进程标识列表
    /// @throws PortError 历史存储不可用时返回
    fn ignored_source_apps(&mut self) -> Result<Vec<String>, PortError> {
        Ok(Vec::new())
    }

    /// 更新一个来源应用的持久忽略状态
    ///
    /// @param _process_name 来源应用进程标识
    /// @param _ignored `true` 表示忽略，`false` 表示恢复采集
    /// @return 成功时返回 `Ok(())`
    /// @throws PortError 忽略规则无法持久化时返回
    fn set_source_app_ignored(
        &mut self,
        _process_name: &str,
        _ignored: bool,
    ) -> Result<(), PortError> {
        Err(PortError::new(
            "source_ignore_unsupported",
            "当前历史端口不支持来源应用忽略规则",
        ))
    }
}

/// 供 Library 和 Quick Picker 共用的历史应用服务
///
/// 该服务只封装历史端口，不绑定任何 GUI 组件，两个界面可以通过同一个实例观察和修改同一份历史
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct HistoryService {
    port: Box<dyn HistoryPort>,
}

impl HistoryService {
    /// 创建共享历史服务
    ///
    /// @param port 历史存储端口
    /// @return 可供多个界面调用的历史服务
    pub fn new<P>(port: P) -> Self
    where
        P: HistoryPort + 'static,
    {
        Self {
            port: Box::new(port),
        }
    }

    /// 搜索历史记录
    ///
    /// @param query 搜索条件和分页参数
    /// @return 搜索结果页
    /// @throws PortError 历史存储不可用时返回
    pub fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
        self.port.search(query)
    }

    /// 读取一条历史记录
    ///
    /// @param id 条目标识
    /// @return 条目存在时返回条目，否则返回 `None`
    /// @throws PortError 历史存储不可用时返回
    pub fn get(&mut self, id: i64) -> Result<Option<ClipRecord>, PortError> {
        self.port.get(id)
    }

    /// 切换条目的固定状态
    ///
    /// @param id 条目标识
    /// @return 更新后的历史条目
    /// @throws PortError 条目不存在或历史存储不可用时返回
    pub fn toggle_pinned(&mut self, id: i64) -> Result<ClipRecord, PortError> {
        self.port.toggle_pinned(id)
    }

    /// 删除单条历史记录并返回完整临时快照
    ///
    /// @param id 条目标识
    /// @return 被删除条目的完整快照，条目不存在时为空快照
    /// @throws PortError 历史存储不可用时返回
    pub fn delete(&mut self, id: i64) -> Result<DeletedHistorySnapshot, PortError> {
        self.port.delete(id)
    }

    /// 删除多条历史记录并返回完整临时快照
    ///
    /// @param ids 待删除的条目标识
    /// @return 实际删除条目的完整快照
    /// @throws PortError 历史存储不可用时返回
    pub fn delete_many(&mut self, ids: &[i64]) -> Result<DeletedHistorySnapshot, PortError> {
        self.port.delete_many(ids)
    }

    /// 恢复删除快照中的普通持久化条目
    ///
    /// @param snapshot 删除时返回的临时快照
    /// @return 实际恢复的条目标识列表
    /// @throws PortError 历史存储不可用或提交失败时返回
    pub fn restore_deleted(
        &mut self,
        snapshot: &DeletedHistorySnapshot,
    ) -> Result<Vec<i64>, PortError> {
        self.port.restore_deleted(snapshot)
    }

    /// 清除普通历史并保留固定条目
    ///
    /// @return 已删除条目标识列表
    /// @throws PortError 历史存储不可用时返回
    pub fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
        self.port.clear_history()
    }

    /// 清除全部历史，包括固定条目
    ///
    /// @return 已删除条目标识列表
    /// @throws PortError 历史存储不可用时返回
    pub fn clear_all(&mut self) -> Result<Vec<i64>, PortError> {
        self.port.clear_all()
    }

    /// 执行一次数量和时间保留清理
    ///
    /// @return 已删除条目标识列表
    /// @throws PortError 历史存储不可用时返回
    pub fn retention_cleanup(&mut self) -> Result<Vec<i64>, PortError> {
        self.port.retention_cleanup()
    }

    /// 处理一次系统剪切板观察结果
    ///
    /// @param observation 剪切板观察结果
    /// @return 新建、更新或忽略结果
    /// @throws PortError 历史存储不可用或不支持采集时返回
    pub fn capture(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureResult, PortError> {
        self.port.capture(observation)
    }

    /// 处理一次包含多种表示的系统剪切板观察结果
    ///
    /// @param observation 剪切板观察结果
    /// @return 新建、更新或忽略结果
    /// @throws PortError 历史存储不可用时返回
    pub fn capture_with_representations(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureResult, PortError> {
        self.port.capture_with_representations(observation)
    }

    /// 处理一次已完成敏感与大小预检的剪切板观察
    ///
    /// @param observation 已通过预检的剪切板观察结果
    /// @param incoming_digest 观察内容表示集合的固定大小摘要
    /// @return 新建、更新或忽略结果
    /// @throws PortError 历史存储不可用时返回
    pub fn capture_with_representations_prevalidated(
        &mut self,
        observation: &ClipboardObservation,
        incoming_digest: u128,
    ) -> Result<CaptureResult, PortError> {
        self.port
            .capture_with_representations_prevalidated(observation, incoming_digest)
    }

    /// 处理一次系统剪切板观察并返回内联淘汰标识
    ///
    /// @param observation 剪切板观察结果
    /// @return 采集结果及本次采集内联清理实际删除的条目标识
    /// @throws PortError 历史存储不可用或不支持采集时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    pub fn capture_outcome(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureOutcome, PortError> {
        self.port.capture_outcome(observation)
    }

    /// 处理一次包含多种表示的观察结果并返回内联淘汰标识
    ///
    /// @param observation 剪切板观察结果
    /// @return 采集结果及本次采集内联清理实际删除的条目标识
    /// @throws PortError 历史存储不可用时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    pub fn capture_with_representations_outcome(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureOutcome, PortError> {
        self.port.capture_with_representations_outcome(observation)
    }

    /// 处理一次已完成预检的观察结果并返回内联淘汰标识
    ///
    /// @param observation 已通过预检的剪切板观察结果
    /// @param incoming_digest 观察内容表示集合的固定大小摘要
    /// @return 采集结果及本次采集内联清理实际删除的条目标识
    /// @throws PortError 历史存储不可用时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    pub fn capture_with_representations_prevalidated_outcome(
        &mut self,
        observation: &ClipboardObservation,
        incoming_digest: u128,
    ) -> Result<CaptureOutcome, PortError> {
        self.port
            .capture_with_representations_prevalidated_outcome(observation, incoming_digest)
    }

    /// 读取条目的全部内容表示
    ///
    /// @param id 条目标识
    /// @return 表示集合，条目不存在时返回 `None`
    /// @throws PortError 历史存储不可用时返回
    pub fn representations(
        &mut self,
        id: i64,
    ) -> Result<Option<ClipboardRepresentations>, PortError> {
        self.port.representations(id)
    }

    /// 标记历史条目已被用户选择
    ///
    /// @param id 条目标识
    /// @return 标记成功时返回 `Ok(())`
    /// @throws PortError 历史存储不可用时返回
    pub fn mark_used(&mut self, id: i64) -> Result<(), PortError> {
        self.port.mark_used(id)
    }

    /// 读取已持久化的来源应用忽略规则
    ///
    /// @return 来源应用进程标识列表
    /// @throws PortError 历史存储不可用时返回
    pub fn ignored_source_apps(&mut self) -> Result<Vec<String>, PortError> {
        self.port.ignored_source_apps()
    }

    /// 更新来源应用忽略规则
    ///
    /// @param process_name 来源应用进程标识
    /// @param ignored `true` 表示忽略，`false` 表示恢复采集
    /// @return 成功时返回 `Ok(())`
    /// @throws PortError 忽略规则无法持久化时返回
    pub fn set_source_app_ignored(
        &mut self,
        process_name: &str,
        ignored: bool,
    ) -> Result<(), PortError> {
        self.port.set_source_app_ignored(process_name, ignored)
    }
}

/// Library 使用的共享历史服务类型
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub type LibraryService = HistoryService;

/// Quick Picker 使用的共享历史服务类型
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub type QuickPickerService = HistoryService;

/// 提供系统剪切板写回能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait ClipboardPort: Send {
    /// 将条目的内容表示写回系统剪切板
    ///
    /// @param record 要写回的条目
    /// @param mode 写回模式
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError 系统剪切板不可用时返回
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError>;

    /// 将条目的全部可用表示一起写回系统剪切板
    ///
    /// 未升级的平台端口默认回退到旧的纯文本写回路径
    ///
    /// @param record 要写回的条目
    /// @param _representations 条目的全部可用表示
    /// @param mode 写回模式
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError 系统剪切板不可用时返回
    fn write_representations(
        &mut self,
        record: &ClipRecord,
        _representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<(), PortError> {
        self.write(record, mode)
    }

    /// 返回最近一次成功写回后的平台变化版本
    ///
    /// 能提供单调变化令牌的平台用其精确匹配自身写回后的观察；无法提供时返回 `None`
    ///
    /// @return 最近一次写回后的平台变化版本
    fn last_write_revision(&self) -> Option<u64> {
        None
    }
}

impl<T> ClipboardPort for Box<T>
where
    T: ClipboardPort + ?Sized,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        (**self).write(record, mode)
    }

    fn write_representations(
        &mut self,
        record: &ClipRecord,
        representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<(), PortError> {
        (**self).write_representations(record, representations, mode)
    }

    fn last_write_revision(&self) -> Option<u64> {
        (**self).last_write_revision()
    }
}

/// 提供自动粘贴能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait AutoPastePort: Send {
    /// 向被保存的原前台窗口发送粘贴动作
    ///
    /// @return 粘贴动作成功提交时返回 `Ok(())`
    /// @throws PortError 自动粘贴权限或目标窗口不可用时返回
    fn paste(&mut self) -> Result<(), PortError>;
}

impl<T> AutoPastePort for Box<T>
where
    T: AutoPastePort + ?Sized,
{
    fn paste(&mut self) -> Result<(), PortError> {
        (**self).paste()
    }
}

/// 提供原前台窗口恢复能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait ForegroundWindowPort: Send {
    /// 记录打开快速选择器之前的当前前台窗口
    ///
    /// 默认实现调用兼容别名，使未实现窗口捕获能力的端口仍可使用应用服务
    ///
    /// @return 记录成功时返回 `Ok(())`
    /// @throws PortError 无法读取或保存当前前台窗口时返回
    fn capture_current(&mut self) -> Result<(), PortError> {
        self.remember_current()
    }

    /// 兼容旧端口的前台窗口记录入口
    ///
    /// 默认实现表示平台没有提供窗口记录能力，不阻塞快速选择器打开
    ///
    /// @return 默认返回 `Ok(())`
    /// @throws PortError 平台实现记录窗口失败时返回
    fn remember_current(&mut self) -> Result<(), PortError> {
        Ok(())
    }

    /// 尝试恢复唤起选择器之前的前台窗口
    ///
    /// @return 恢复成功时返回 `Ok(())`
    /// @throws PortError 窗口恢复失败时返回
    fn restore_previous(&mut self) -> Result<(), PortError>;

    /// 启动一次原前台窗口恢复
    ///
    /// 同步端口默认直接完成恢复，异步端口可以只提交系统激活请求并返回挂起状态
    ///
    /// @return 恢复已完成时返回 `Completed`，需要在后续事件循环回合轮询时返回 `Pending`
    /// @throws PortError 无法提交恢复请求时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn begin_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
        self.restore_previous()
            .map(|()| ForegroundRestoreProgress::Completed)
    }

    /// 在后续主线程事件循环回合查询挂起的前台恢复
    ///
    /// 只有 `begin_restore_previous` 返回 `Pending` 后才会调用此方法
    ///
    /// @return 仍等待激活时返回 `Pending`，精确恢复完成时返回 `Completed`
    /// @throws PortError 目标退出、恢复失败或超时时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn poll_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
        Ok(ForegroundRestoreProgress::Completed)
    }

    /// 返回一次可在宿主事件循环顶层独立调用的挂起恢复主循环驱动器
    ///
    /// 默认实现用于不依赖平台主循环推进的端口；需要主循环的端口只在存在挂起恢复时返回句柄，
    /// 且句柄不借用端口，调用方可在释放全部界面借用后独立驱动
    ///
    /// @return 需要驱动主循环时返回独立驱动器，否则返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn restore_driver(&self) -> Option<ForegroundRestoreDriver> {
        None
    }

    /// 取消尚未完成的挂起恢复并丢弃端口内部等待状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn cancel_restore_previous(&mut self) {}
}

impl<T> ForegroundWindowPort for Box<T>
where
    T: ForegroundWindowPort + ?Sized,
{
    fn capture_current(&mut self) -> Result<(), PortError> {
        (**self).capture_current()
    }

    fn remember_current(&mut self) -> Result<(), PortError> {
        (**self).remember_current()
    }

    fn restore_previous(&mut self) -> Result<(), PortError> {
        (**self).restore_previous()
    }

    fn begin_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
        (**self).begin_restore_previous()
    }

    fn poll_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
        (**self).poll_restore_previous()
    }

    fn restore_driver(&self) -> Option<ForegroundRestoreDriver> {
        (**self).restore_driver()
    }

    fn cancel_restore_previous(&mut self) {
        (**self).cancel_restore_previous()
    }
}

/// 可在宿主事件循环顶层独立驱动一次挂起恢复主循环的句柄
///
/// 句柄内部共享平台驱动函数，不借用应用服务或宿主视图；调用方必须在释放全部界面借用后调用，
/// 避免在 GPUI 更新闭包或应用借用内部嵌套运行平台主循环
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone)]
pub struct ForegroundRestoreDriver {
    /// 平台提供的单步主循环驱动函数
    drive: Arc<dyn Fn() -> Result<(), PortError> + Send + Sync>,
}

impl ForegroundRestoreDriver {
    /// 使用平台驱动函数创建独立驱动器
    ///
    /// @param drive 单步驱动平台主循环的函数
    /// @return 可跨宿主更新闭包持有的独立驱动器
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn new<F>(drive: F) -> Self
    where
        F: Fn() -> Result<(), PortError> + Send + Sync + 'static,
    {
        Self {
            drive: Arc::new(drive),
        }
    }

    /// 驱动一次平台主循环
    ///
    /// @return 驱动成功时返回 `Ok(())`
    /// @throws PortError 当前不在主线程或主循环驱动失败时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn drive(&self) -> Result<(), PortError> {
        (self.drive)()
    }
}

impl std::fmt::Debug for ForegroundRestoreDriver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ForegroundRestoreDriver")
            .finish_non_exhaustive()
    }
}

/// 一次挂起前台恢复对应的顶层主循环驱动请求
///
/// 请求携带挂起恢复代次，宿主在嵌套事件循环期间发生取消或重新捕获时可以丢弃迟到的驱动结果
///
/// @author LumaClip Contributors
/// @since 2026-12-26
pub struct PendingForegroundRestoreDrive {
    /// 发起请求时挂起恢复的代次
    generation: u64,
    /// 平台主循环驱动句柄
    driver: ForegroundRestoreDriver,
}

impl PendingForegroundRestoreDrive {
    /// 返回本次驱动请求对应的挂起恢复代次
    ///
    /// @return 挂起恢复代次
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// 在宿主事件循环顶层驱动一次平台主循环
    ///
    /// @return 驱动成功时返回 `Ok(())`
    /// @throws PortError 当前不在主线程或主循环驱动失败时返回
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn drive(&self) -> Result<(), PortError> {
        self.driver.drive()
    }
}

impl std::fmt::Debug for PendingForegroundRestoreDrive {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingForegroundRestoreDrive")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// 一次原前台窗口恢复请求的当前进度
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForegroundRestoreProgress {
    /// 恢复步骤已经完成
    Completed,
    /// 已提交激活请求，等待后续事件循环回合确认
    Pending,
}

/// 挂起前台恢复在后续回合完成后的结果
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingForegroundRestoreOutcome {
    /// 目标尚未确认激活，需要继续等待
    Pending,
    /// 本轮完成恢复；选择流程会同时返回最终自动粘贴事件
    Completed {
        /// 完成的是条目选择时携带条目标识，关闭选择器时为 `None`
        selected_id: Option<i64>,
        /// 本轮恢复与自动粘贴产生的最终 UI 事件
        events: Vec<UiEvent>,
    },
}

/// 提供平台能力状态的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait CapabilitiesPort: Send {
    /// 读取当前平台能力快照
    ///
    /// @return 当前平台能力快照
    fn snapshot(&self) -> PlatformCapabilities;
}

impl<T> CapabilitiesPort for Box<T>
where
    T: CapabilitiesPort + ?Sized,
{
    fn snapshot(&self) -> PlatformCapabilities {
        (**self).snapshot()
    }
}

/// 持有启动时能力快照的生产端口
///
/// 平台集成层在进程启动时完成探测，应用服务只读取这个不可变快照
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug)]
pub struct StaticCapabilities {
    /// 平台探测得到的能力快照
    pub state: PlatformCapabilities,
}

impl StaticCapabilities {
    /// 创建持有指定快照的能力端口
    ///
    /// @param state 平台探测得到的能力快照
    /// @return 生产能力端口
    pub fn new(state: PlatformCapabilities) -> Self {
        Self { state }
    }
}

impl CapabilitiesPort for StaticCapabilities {
    fn snapshot(&self) -> PlatformCapabilities {
        self.state.clone()
    }
}

/// 诊断日志端口收到的脱敏记录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagnosticEvent {
    /// 稳定的诊断代码
    pub code: String,
    /// 不包含剪切板数据的说明
    pub message: String,
}

/// 提供脱敏诊断记录能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait DiagnosticsPort: Send {
    /// 记录一条不含剪切板数据的诊断信息
    ///
    /// @param event 已脱敏的诊断事件
    fn record(&mut self, event: DiagnosticEvent);
}

/// 用户通知端口收到的消息
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// 稳定的通知代码
    pub code: String,
    /// 面向用户的通知说明
    pub message: String,
}

/// 提供用户通知能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait NotificationsPort: Send {
    /// 发送一条不含剪切板数据的用户通知
    ///
    /// @param notification 已脱敏的通知
    fn notify(&mut self, notification: Notification);
}

/// 提供缩略图生成能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait ThumbnailPort: Send {
    /// 为普通剪切板条目生成缩略图
    ///
    /// 成功返回表示端口已经同步生成并处理该观察，或明确判断该观察不需要缩略图；
    /// 未接入生成能力的端口必须返回错误，不得用 `Ok(())` 表示无操作成功
    ///
    /// @param observation 普通剪切板观察结果
    /// @return 生成成功或明确无需生成时返回 `Ok(())`
    /// @throws PortError 缩略图生成失败时返回
    fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError>;

    /// 调度缩略图生成任务，不阻塞应用服务调用方
    ///
    /// 默认实现调用同步生成方法，异步平台端口可覆盖该方法放入后台执行器；
    /// 没有图片表示的观察应当直接跳过，不计入实时容量，也不报告虚假的调度成功
    ///
    /// @param observation 剪切板观察结果
    /// @return 调度成功时返回 `Ok(())`
    /// @throws PortError 调度失败时返回
    fn schedule(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        self.generate(observation)
    }

    /// 调度重启恢复阶段积压的缩略图任务
    ///
    /// 默认实现回退到实时调度，兼容未提供恢复队列的端口与测试 fake
    ///
    /// @param observation 需要恢复的剪切板观察结果
    /// @return 调度成功时返回 `Ok(())`
    /// @throws PortError 端口已关闭或无法调度时返回
    fn schedule_recovery(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        self.schedule(observation)
    }

    /// 尝试提交恢复缩略图任务并区分已排入、跳过与预算暂缓
    ///
    /// 默认实现回退到恢复调度接口；队列满等可退避状态应返回 `Deferred`，而不是制造错误
    ///
    /// @param observation 需要恢复的剪切板观察结果
    /// @return 调度结果；端口关闭或真实失败时返回稳定错误
    /// @throws PortError 端口已关闭或无法调度时返回
    fn try_schedule_recovery(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<ThumbnailScheduleOutcome, PortError> {
        self.schedule_recovery(observation)
            .map(|()| ThumbnailScheduleOutcome::Scheduled)
    }

    /// 查询恢复队列当前剩余的任务与字节预算
    ///
    /// 默认实现视为无限容量，兼容未实现预算管理的端口与测试 fake
    ///
    /// @return 恢复队列容量快照
    fn recovery_capacity(&self) -> ThumbnailRecoveryCapacity {
        ThumbnailRecoveryCapacity::Open {
            remaining_entries: usize::MAX,
            remaining_bytes: usize::MAX,
        }
    }

    /// 查询恢复队列的固定总容量上限
    ///
    /// 默认实现返回 `None`，表示端口无法声明固定上限；应用服务此时仍以 `Deferred` 保留可重试条目
    ///
    /// @return 固定总条目数与总字节数；无法确定时返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn recovery_capacity_limits(&self) -> Option<(usize, usize)> {
        None
    }

    /// 使指定缓存键对应的派生缩略图失效
    ///
    /// 默认实现为空操作，兼容不持有派生缓存的端口与测试 fake
    ///
    /// @param _key 缩略图缓存键
    fn invalidate(&mut self, _key: &str) {}

    /// 使全部派生缩略图失效
    ///
    /// 默认实现为空操作，兼容不持有派生缓存的端口与测试 fake
    fn invalidate_all(&mut self) {}
}

/// 恢复阶段缩略图任务的调度结果
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThumbnailScheduleOutcome {
    /// 任务已进入后台队列
    Scheduled,
    /// 任务已命中缓存、正在处理或观察不需要缩略图
    Skipped,
    /// 当前条目数或字节预算不足，调用方应保留待恢复项并在容量释放后重试
    Deferred,
}

/// 恢复缩略图队列的容量快照
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThumbnailRecoveryCapacity {
    /// 队列仍可接收任务，并给出当前剩余预算
    Open {
        /// 考虑处理中任务后剩余的条目预算
        remaining_entries: usize,
        /// 考虑处理中任务后剩余的字节预算
        remaining_bytes: usize,
    },
    /// 端口已经关闭，不应继续调度
    Closed,
}

/// 已生成的图片缩略图缓存项
///
/// 缓存只保存已经通过应用服务敏感内容检查的图片派生数据
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThumbnailArtifact {
    /// 缩略图编码格式
    pub mime_type: String,
    /// 编码后的缩略图数据
    pub data: Vec<u8>,
    /// 缩略图宽度
    pub width: u32,
    /// 缩略图高度
    pub height: u32,
}

/// 缩略图缓存内部的访问顺序记录
///
/// 保存缩略图产物、最近访问序号与占用字节数，供容量上限淘汰最久未访问条目
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct CachedThumbnail {
    artifact: ThumbnailArtifact,
    last_access: u64,
    byte_size: usize,
}

/// 缩略图缓存共享状态
///
/// 维护缓存条目表、累计派生数据字节数与访问序号计数
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Default)]
struct ThumbnailCacheState {
    entries: HashMap<String, CachedThumbnail>,
    total_bytes: usize,
    access_counter: u64,
}

/// 图片缩略图缓存
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone)]
pub struct ThumbnailCache {
    state: Arc<Mutex<ThumbnailCacheState>>,
    wake: Arc<Condvar>,
    revision: Arc<AtomicU64>,
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(ThumbnailCacheState::default())),
            wake: Arc::new(Condvar::new()),
            revision: Arc::new(AtomicU64::new(0)),
        }
    }
}

impl ThumbnailCache {
    /// 创建空的缩略图缓存
    ///
    /// @return 新的缩略图缓存
    pub fn new() -> Self {
        Self::default()
    }

    /// 为图片观察结果计算稳定缓存键
    ///
    /// @param observation 图片剪切板观察结果
    /// @return 图片存在时返回缓存键，否则返回 `None`
    pub fn key(observation: &ClipboardObservation) -> Option<String> {
        Self::key_for_representations(&observation.representations)
    }

    /// 为内容表示集合中的普通图片计算稳定缓存键
    ///
    /// @param representations 内容表示集合
    /// @return 存在图片表示时返回缓存键，否则返回 `None`
    pub fn key_for_representations(representations: &ClipboardRepresentations) -> Option<String> {
        representations.iter().find_map(|representation| {
            let ClipboardRepresentation::Image { mime_type, data } = representation else {
                return None;
            };
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            mime_type.hash(&mut hasher);
            data.hash(&mut hasher);
            Some(format!("image:{:016x}", hasher.finish()))
        })
    }

    /// 锁定缓存内部状态并在锁中毒时恢复
    ///
    /// @return 缓存状态互斥锁守卫
    fn lock_state(&self) -> std::sync::MutexGuard<'_, ThumbnailCacheState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 计算单个缩略图产物占用的缓存字节数
    ///
    /// @param artifact 缩略图产物
    /// @return MIME 类型和派生数据占用的总字节数
    fn artifact_byte_len(artifact: &ThumbnailArtifact) -> usize {
        artifact.data.len().saturating_add(artifact.mime_type.len())
    }

    /// 读取已经生成的缩略图
    ///
    /// @param key 缩略图缓存键
    /// @return 命中时返回缩略图，否则返回 `None`
    pub fn get(&self, key: &str) -> Option<ThumbnailArtifact> {
        let mut state = self.lock_state();
        let next_access = state.access_counter.wrapping_add(1);
        let artifact = {
            let entry = state.entries.get_mut(key)?;
            entry.last_access = next_access;
            entry.artifact.clone()
        };
        state.access_counter = next_access;
        Some(artifact)
    }

    /// 读取缓存的变更版本号
    ///
    /// 宿主线程据此判断是否需要重建渲染快照，避免空闲轮询重复克隆全部缩略图
    ///
    /// @return 每次写入缩略图后递增的版本号
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    /// 返回当前缓存条目数量
    ///
    /// @return 缓存中的缩略图产物数量
    pub fn len(&self) -> usize {
        self.lock_state().entries.len()
    }

    /// 判断缓存是否为空
    ///
    /// @return 缓存为空时返回 `true`
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 返回当前缓存占用的派生数据字节数
    ///
    /// @return 缓存中缩略图产物占用的总字节数
    pub fn byte_len(&self) -> usize {
        self.lock_state().total_bytes
    }

    /// 写入一项已经生成的缩略图
    ///
    /// @param key 缩略图缓存键
    /// @param artifact 缩略图派生数据
    fn insert(&self, key: String, artifact: ThumbnailArtifact) {
        let byte_size = Self::artifact_byte_len(&artifact);
        if byte_size > MAX_THUMBNAIL_CACHE_BYTES {
            return;
        }
        let mut state = self.lock_state();
        if let Some(previous) = state.entries.remove(&key) {
            state.total_bytes = state.total_bytes.saturating_sub(previous.byte_size);
        }
        let next_access = state.access_counter.wrapping_add(1);
        state.access_counter = next_access;
        state.entries.insert(
            key,
            CachedThumbnail {
                artifact,
                last_access: next_access,
                byte_size,
            },
        );
        state.total_bytes = state.total_bytes.saturating_add(byte_size);
        while state.entries.len() > MAX_THUMBNAIL_CACHE_ENTRIES
            || state.total_bytes > MAX_THUMBNAIL_CACHE_BYTES
        {
            let Some(oldest_key) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_access)
                .map(|(cached_key, _)| cached_key.clone())
            else {
                break;
            };
            if let Some(removed) = state.entries.remove(&oldest_key) {
                state.total_bytes = state.total_bytes.saturating_sub(removed.byte_size);
            }
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
        self.wake.notify_all();
    }

    /// 移除并失效指定缓存键的缩略图
    ///
    /// @param key 缩略图缓存键
    /// @return 原先存在时返回被移除的缩略图
    pub fn remove(&self, key: &str) -> Option<ThumbnailArtifact> {
        let mut state = self.lock_state();
        let removed = state.entries.remove(key)?;
        state.total_bytes = state.total_bytes.saturating_sub(removed.byte_size);
        self.revision.fetch_add(1, Ordering::Relaxed);
        self.wake.notify_all();
        Some(removed.artifact)
    }

    /// 清空全部缩略图缓存
    pub fn clear(&self) {
        let mut state = self.lock_state();
        if state.entries.is_empty() {
            return;
        }
        state.entries.clear();
        state.total_bytes = 0;
        self.revision.fetch_add(1, Ordering::Relaxed);
        self.wake.notify_all();
    }

    /// 等待指定缓存键全部命中，期间不依赖固定睡眠
    ///
    /// @param keys 期望命中的缓存键列表
    /// @param timeout 最长等待时间
    /// @return 在超时前全部命中时返回 `true`
    pub fn wait_for_keys(&self, keys: &[String], timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock_state();
        loop {
            if keys.iter().all(|key| state.entries.contains_key(key)) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next_state, wait_result) = self
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next_state;
            if wait_result.timed_out() && !keys.iter().all(|key| state.entries.contains_key(key)) {
                return false;
            }
        }
    }
}

/// 待处理的缩略图任务
///
/// 携带缓存键、原始观察结果、字节数及是否属于受容量限制的实时调度标记
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct QueuedThumbnailTask {
    key: Option<String>,
    observation: ClipboardObservation,
    byte_len: usize,
    live: bool,
}

/// 后台缩略图队列共享状态
///
/// 维护待处理队列、实时与恢复预算计数、去重键集合、处理中任务取消标记与关闭状态
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct ThumbnailQueueState {
    capacity: usize,
    recovery_capacity: usize,
    recovery_byte_capacity: usize,
    queue: VecDeque<QueuedThumbnailTask>,
    live_pending: usize,
    recovery_pending: usize,
    recovery_pending_bytes: usize,
    pending_keys: HashSet<String>,
    processing: Option<String>,
    processing_recovery_bytes: Option<usize>,
    processing_cancelled: bool,
    closed: bool,
}

impl Default for ThumbnailQueueState {
    fn default() -> Self {
        Self {
            capacity: 1,
            recovery_capacity: MAX_THUMBNAIL_RECOVERY_QUEUE_ENTRIES,
            recovery_byte_capacity: MAX_THUMBNAIL_RECOVERY_QUEUE_BYTES,
            queue: VecDeque::new(),
            live_pending: 0,
            recovery_pending: 0,
            recovery_pending_bytes: 0,
            pending_keys: HashSet::new(),
            processing: None,
            processing_recovery_bytes: None,
            processing_cancelled: false,
            closed: false,
        }
    }
}

/// 后台缩略图队列的共享观测句柄
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone)]
pub struct ThumbnailQueueStats {
    state: Arc<Mutex<ThumbnailQueueState>>,
}

impl ThumbnailQueueStats {
    /// 读取等待中的恢复任务数量
    ///
    /// @return 尚未被 worker 取出的恢复任务数量
    pub fn queued_recovery_entries(&self) -> usize {
        self.lock_state().recovery_pending
    }

    /// 读取等待中的恢复任务观察字节数
    ///
    /// @return 尚未被 worker 取出的恢复任务占用字节数
    pub fn queued_recovery_bytes(&self) -> usize {
        self.lock_state().recovery_pending_bytes
    }

    /// 读取包含处理中任务在内的恢复条目预留数量
    ///
    /// @return 当前占用恢复条目预算的任务数量
    pub fn reserved_recovery_entries(&self) -> usize {
        let state = self.lock_state();
        state
            .recovery_pending
            .saturating_add(usize::from(state.processing_recovery_bytes.is_some()))
    }

    /// 读取包含处理中任务在内的恢复字节预留量
    ///
    /// @return 当前占用恢复字节预算的观察字节数
    pub fn reserved_recovery_bytes(&self) -> usize {
        let state = self.lock_state();
        state
            .recovery_pending_bytes
            .saturating_add(state.processing_recovery_bytes.unwrap_or_default())
    }

    /// 判断后台队列是否已经关闭
    ///
    /// @return 队列关闭时返回 `true`
    pub fn is_closed(&self) -> bool {
        self.lock_state().closed
    }

    /// 锁定共享队列状态并在锁中毒时恢复
    ///
    /// @return 队列状态互斥锁守卫
    fn lock_state(&self) -> std::sync::MutexGuard<'_, ThumbnailQueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 后台缩略图端口与 worker 共享的生成回调
///
/// 通过互斥锁串行调用自定义生成函数，同步生成路径与后台 worker 复用同一闭包
///
/// @author LumaClip Contributors
/// @since 2026-12-25
type SharedThumbnailGenerator =
    Arc<Mutex<Box<dyn Fn(&ClipboardObservation) -> Option<ThumbnailArtifact> + Send>>>;

/// 在后台线程生成 PNG 缩略图并写入内存缓存的缩略图端口
///
/// 实时调度受有界容量约束，重启恢复任务进入独立可恢复积压队列，图片解码和缩放不会阻塞采集线程
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct AsyncThumbnailStore {
    state: Arc<Mutex<ThumbnailQueueState>>,
    wake: Arc<Condvar>,
    cache: ThumbnailCache,
    generator: SharedThumbnailGenerator,
}

impl AsyncThumbnailStore {
    /// 创建后台缩略图 worker
    ///
    /// @param capacity 待处理任务的最大数量
    /// @return 可生成并缓存缩略图的端口
    pub fn new(capacity: usize) -> Self {
        Self::new_with_generator(capacity, generate_thumbnail_artifact)
    }

    /// 创建使用自定义缩略图生成器的后台 worker
    ///
    /// @param capacity 实时调度允许排队等待的待处理任务最大数量
    /// @param generate 根据观察结果生成缩略图产物的函数，返回 `None` 表示跳过
    /// @return 可生成并缓存缩略图的端口
    pub fn new_with_generator<F>(capacity: usize, generate: F) -> Self
    where
        F: Fn(&ClipboardObservation) -> Option<ThumbnailArtifact> + Send + 'static,
    {
        let state = Arc::new(Mutex::new(ThumbnailQueueState {
            capacity: capacity.max(1),
            ..ThumbnailQueueState::default()
        }));
        let wake = Arc::new(Condvar::new());
        let cache = ThumbnailCache::new();
        let generator: SharedThumbnailGenerator = Arc::new(Mutex::new(Box::new(generate)));
        let worker_generator = Arc::clone(&generator);
        let worker_state = Arc::clone(&state);
        let worker_wake = Arc::clone(&wake);
        let worker_cache = cache.clone();
        std::thread::spawn(move || loop {
            let task = {
                let mut queue_state = worker_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                loop {
                    if queue_state.closed {
                        return;
                    }
                    if let Some(task) = queue_state.queue.pop_front() {
                        if task.live {
                            queue_state.live_pending = queue_state.live_pending.saturating_sub(1);
                        } else {
                            queue_state.recovery_pending =
                                queue_state.recovery_pending.saturating_sub(1);
                            queue_state.recovery_pending_bytes = queue_state
                                .recovery_pending_bytes
                                .saturating_sub(task.byte_len);
                            queue_state.processing_recovery_bytes = Some(task.byte_len);
                        }
                        queue_state.processing = task.key.clone();
                        queue_state.processing_cancelled = false;
                        break task;
                    }
                    queue_state = worker_wake
                        .wait(queue_state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            };
            let artifact = if should_skip_thumbnail(&task.observation) {
                None
            } else {
                let generator = worker_generator
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                generator(&task.observation)
            };
            let mut queue_state = worker_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let cancelled = task.key.is_some()
                && queue_state.processing == task.key
                && queue_state.processing_cancelled;
            let closed = queue_state.closed;
            if !cancelled && !closed {
                if let (Some(key), Some(artifact)) = (&task.key, artifact) {
                    worker_cache.insert(key.clone(), artifact);
                }
            }
            if let Some(key) = &task.key {
                let still_queued = queue_state
                    .queue
                    .iter()
                    .any(|queued| queued.key.as_deref() == Some(key.as_str()));
                if !still_queued {
                    queue_state.pending_keys.remove(key);
                }
            }
            if !task.live {
                queue_state.processing_recovery_bytes = None;
            }
            queue_state.processing = None;
            queue_state.processing_cancelled = false;
            drop(queue_state);
            worker_wake.notify_all();
        });
        Self {
            state,
            wake,
            cache,
            generator,
        }
    }

    /// 返回与 worker 共享的缩略图缓存
    ///
    /// @return 与后台 worker 共享的缓存
    pub fn cache(&self) -> ThumbnailCache {
        self.cache.clone()
    }

    /// 配置恢复队列的条目数和字节预算
    ///
    /// @param max_entries 恢复队列最多预留的任务数量
    /// @param max_bytes 恢复队列最多预留的观察字节数
    /// @return 使用指定恢复预算的后台存储
    pub fn with_recovery_budget(self, max_entries: usize, max_bytes: usize) -> Self {
        let mut queue_state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue_state.recovery_capacity = max_entries;
        queue_state.recovery_byte_capacity = max_bytes;
        drop(queue_state);
        self
    }

    /// 返回可克隆的后台队列观测句柄
    ///
    /// @return 读取实时与恢复队列计数及关闭状态的共享句柄
    pub fn queue_stats(&self) -> ThumbnailQueueStats {
        ThumbnailQueueStats {
            state: Arc::clone(&self.state),
        }
    }

    /// 计算当前恢复队列已预留的条目与字节数量
    ///
    /// @param queue_state 已锁定的队列状态
    /// @return 包含处理中任务在内的预留条目数与观察字节数
    fn recovery_reserved(queue_state: &ThumbnailQueueState) -> (usize, usize) {
        let entries = queue_state
            .recovery_pending
            .saturating_add(usize::from(queue_state.processing_recovery_bytes.is_some()));
        let bytes = queue_state
            .recovery_pending_bytes
            .saturating_add(queue_state.processing_recovery_bytes.unwrap_or_default());
        (entries, bytes)
    }

    /// 将观察结果放入后台队列
    ///
    /// @param observation 剪切板观察结果
    /// @param live `true` 表示受容量限制的实时调度，`false` 表示重启恢复积压
    /// @return 调度结果；实时队列满或端口关闭时返回稳定错误
    /// @throws PortError 实时队列已满或端口关闭时返回
    fn enqueue(
        &self,
        observation: &ClipboardObservation,
        live: bool,
    ) -> Result<ThumbnailScheduleOutcome, PortError> {
        if should_skip_thumbnail(observation) {
            return Ok(ThumbnailScheduleOutcome::Skipped);
        }
        let Some(key) = ThumbnailCache::key(observation) else {
            return Ok(ThumbnailScheduleOutcome::Skipped);
        };
        let mut queue_state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if queue_state.closed {
            return Err(PortError::new(
                "thumbnail_schedule_failed",
                "缩略图后台队列已关闭",
            ));
        }
        if queue_state.pending_keys.contains(&key)
            || (queue_state.processing.as_deref() == Some(key.as_str())
                && !queue_state.processing_cancelled)
            || self.cache.get(&key).is_some()
        {
            return Ok(ThumbnailScheduleOutcome::Skipped);
        }
        if live && queue_state.live_pending >= queue_state.capacity {
            return Err(PortError::new(
                "thumbnail_schedule_failed",
                "缩略图后台队列已满",
            ));
        }
        let byte_len = observation.size_bytes();
        if !live {
            let (reserved_entries, reserved_bytes) = Self::recovery_reserved(&queue_state);
            if reserved_entries >= queue_state.recovery_capacity
                || reserved_bytes.saturating_add(byte_len) > queue_state.recovery_byte_capacity
            {
                return Ok(ThumbnailScheduleOutcome::Deferred);
            }
        }
        queue_state.queue.push_back(QueuedThumbnailTask {
            key: Some(key.clone()),
            observation: observation.clone(),
            byte_len,
            live,
        });
        if live {
            queue_state.live_pending += 1;
        } else {
            queue_state.recovery_pending += 1;
            queue_state.recovery_pending_bytes =
                queue_state.recovery_pending_bytes.saturating_add(byte_len);
        }
        queue_state.pending_keys.insert(key);
        drop(queue_state);
        self.wake.notify_one();
        Ok(ThumbnailScheduleOutcome::Scheduled)
    }
}

impl Drop for AsyncThumbnailStore {
    fn drop(&mut self) {
        let mut queue_state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue_state.closed = true;
        queue_state.queue.clear();
        queue_state.pending_keys.clear();
        queue_state.live_pending = 0;
        queue_state.recovery_pending = 0;
        queue_state.recovery_pending_bytes = 0;
        drop(queue_state);
        self.wake.notify_all();
    }
}

impl ThumbnailPort for AsyncThumbnailStore {
    fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        if should_skip_thumbnail(observation) {
            return Ok(());
        }
        let Some(key) = ThumbnailCache::key(observation) else {
            return Ok(());
        };
        let artifact = {
            let generator = self
                .generator
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            generator(observation)
        };
        if let Some(artifact) = artifact {
            self.cache.insert(key, artifact);
        }
        Ok(())
    }

    fn schedule(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        self.enqueue(observation, true).map(|_| ())
    }

    fn schedule_recovery(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        self.try_schedule_recovery(observation).map(|_| ())
    }

    fn try_schedule_recovery(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<ThumbnailScheduleOutcome, PortError> {
        self.enqueue(observation, false)
    }

    fn recovery_capacity(&self) -> ThumbnailRecoveryCapacity {
        let queue_state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if queue_state.closed {
            return ThumbnailRecoveryCapacity::Closed;
        }
        let (reserved_entries, reserved_bytes) = Self::recovery_reserved(&queue_state);
        ThumbnailRecoveryCapacity::Open {
            remaining_entries: queue_state
                .recovery_capacity
                .saturating_sub(reserved_entries),
            remaining_bytes: queue_state
                .recovery_byte_capacity
                .saturating_sub(reserved_bytes),
        }
    }

    fn recovery_capacity_limits(&self) -> Option<(usize, usize)> {
        let queue_state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (!queue_state.closed).then_some((
            queue_state.recovery_capacity,
            queue_state.recovery_byte_capacity,
        ))
    }

    fn invalidate(&mut self, key: &str) {
        let mut queue_state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut retained = VecDeque::with_capacity(queue_state.queue.len());
        while let Some(task) = queue_state.queue.pop_front() {
            if task.key.as_deref() == Some(key) {
                if task.live {
                    queue_state.live_pending = queue_state.live_pending.saturating_sub(1);
                } else {
                    queue_state.recovery_pending = queue_state.recovery_pending.saturating_sub(1);
                    queue_state.recovery_pending_bytes = queue_state
                        .recovery_pending_bytes
                        .saturating_sub(task.byte_len);
                }
            } else {
                retained.push_back(task);
            }
        }
        queue_state.queue = retained;
        queue_state.pending_keys.remove(key);
        if queue_state.processing.as_deref() == Some(key) {
            queue_state.processing_cancelled = true;
        }
        self.cache.remove(key);
        drop(queue_state);
        self.wake.notify_all();
    }

    fn invalidate_all(&mut self) {
        let mut queue_state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue_state.queue.clear();
        queue_state.pending_keys.clear();
        queue_state.live_pending = 0;
        queue_state.recovery_pending = 0;
        queue_state.recovery_pending_bytes = 0;
        if queue_state.processing.is_some() {
            queue_state.processing_cancelled = true;
        }
        self.cache.clear();
        drop(queue_state);
        self.wake.notify_all();
    }
}

/// 解码图片表示并生成 PNG 缩略图产物
///
/// @param observation 剪切板观察结果
/// @return 图片可解码时返回缩略图产物，否则返回 `None`
fn generate_thumbnail_artifact(observation: &ClipboardObservation) -> Option<ThumbnailArtifact> {
    let data =
        observation
            .representations
            .iter()
            .find_map(|representation| match representation {
                ClipboardRepresentation::Image { data, .. } => Some(data),
                _ => None,
            })?;
    let image = image::load_from_memory(data).ok()?;
    let image = image.thumbnail(256, 256);
    let dimensions = image::GenericImageView::dimensions(&image);
    let mut encoded = Vec::new();
    image
        .write_to(
            &mut std::io::Cursor::new(&mut encoded),
            image::ImageFormat::Png,
        )
        .ok()?;
    Some(ThumbnailArtifact {
        mime_type: "image/png".into(),
        data: encoded,
        width: dimensions.0,
        height: dimensions.1,
    })
}

/// 判断观察结果是否不应进入缩略图队列
///
/// @param observation 剪切板观察结果
/// @return 敏感、超大或不适合生成缩略图时返回 `true`
fn should_skip_thumbnail(observation: &ClipboardObservation) -> bool {
    observation.sensitive != SensitiveState::Normal
        || observation.exceeds_size_limit()
        || contains_sensitive_marker(observation.plain_text())
        || contains_sensitive_representation(&observation.representations)
}

/// 提供全局快捷键注册能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait GlobalHotkeyPort: Send {
    /// 注册用户指定的全局快捷键
    ///
    /// @param shortcut 快捷键描述
    /// @return 注册成功时返回 `Ok(())`
    /// @throws PortError 快捷键冲突或平台能力不可用时返回
    fn register(&mut self, shortcut: &str) -> Result<(), PortError>;

    /// 注销当前已注册的全局快捷键
    ///
    /// 只有用户明确要求更换快捷键时才会调用，注册路径仍保持拒绝静默替换
    ///
    /// @return 注销成功或没有已注册快捷键时返回 `Ok(())`
    /// @throws PortError 平台注销失败时返回
    fn unregister(&mut self) -> Result<(), PortError> {
        Ok(())
    }
}

impl<T> GlobalHotkeyPort for Box<T>
where
    T: GlobalHotkeyPort + ?Sized,
{
    fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
        (**self).register(shortcut)
    }

    fn unregister(&mut self) -> Result<(), PortError> {
        (**self).unregister()
    }
}

/// 不执行任何动作的诊断端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Default)]
struct NoopDiagnostics;

impl DiagnosticsPort for NoopDiagnostics {
    fn record(&mut self, _event: DiagnosticEvent) {}
}

/// 不执行任何动作的通知端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Default)]
struct NoopNotifications;

impl NotificationsPort for NoopNotifications {
    fn notify(&mut self, _notification: Notification) {}
}

/// 未接入缩略图后端时使用的禁用端口
///
/// 异步调度返回成功仅表示服务选择不生成派生缩略图；直接同步生成会返回明确错误，
/// 不再用成功结果伪装已经生成缩略图
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Default)]
struct NoopThumbnail;

impl ThumbnailPort for NoopThumbnail {
    fn generate(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
        Err(PortError::new(
            "thumbnail_generation_unavailable",
            "当前未接入缩略图生成后端",
        ))
    }

    fn schedule(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
        Ok(())
    }

    fn schedule_recovery(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
        Ok(())
    }
}

/// 非阻塞缩略图调度器与 worker 共享的观察处理回调
///
/// 通过互斥锁串行调用后台处理函数，同步生成路径与队列 worker 共享同一闭包
///
/// @author LumaClip Contributors
/// @since 2026-12-25
type SharedObservationHandler = Arc<Mutex<Box<dyn Fn(ClipboardObservation) + Send>>>;

/// 通过有界队列异步执行缩略图任务的端口
///
/// 调度端只执行 `try_send`，不会因图片处理阻塞剪切板观察循环；队列满时返回稳定错误
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct NonBlockingThumbnailScheduler {
    sender: std::sync::mpsc::SyncSender<ClipboardObservation>,
    generator: SharedObservationHandler,
}

impl NonBlockingThumbnailScheduler {
    /// 创建后台缩略图调度器
    ///
    /// @param capacity 待处理任务的最大数量
    /// @param generate 后台处理单条观察结果的函数
    /// @return 可注入应用服务的缩略图端口
    pub fn new<F>(capacity: usize, generate: F) -> Self
    where
        F: Fn(ClipboardObservation) + Send + 'static,
    {
        let (sender, receiver) = std::sync::mpsc::sync_channel(capacity.max(1));
        let generator = Arc::new(Mutex::new(
            Box::new(generate) as Box<dyn Fn(ClipboardObservation) + Send>
        ));
        let worker_generator = Arc::clone(&generator);
        std::thread::spawn(move || {
            while let Ok(observation) = receiver.recv() {
                let generator = worker_generator
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                generator(observation);
            }
        });
        Self { sender, generator }
    }
}

impl ThumbnailPort for NonBlockingThumbnailScheduler {
    fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        if should_skip_thumbnail(observation) || ThumbnailCache::key(observation).is_none() {
            return Ok(());
        }
        let generator = self
            .generator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        generator(observation.clone());
        Ok(())
    }

    fn schedule(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        use std::sync::mpsc::TrySendError;
        if should_skip_thumbnail(observation) || ThumbnailCache::key(observation).is_none() {
            return Ok(());
        }
        self.sender.try_send(observation.clone()).map_err(|error| {
            let message = match error {
                TrySendError::Full(_) => "缩略图后台队列已满".to_owned(),
                TrySendError::Disconnected(_) => "缩略图后台队列已关闭".to_owned(),
            };
            PortError::new("thumbnail_schedule_failed", message)
        })
    }
}

/// 未接入桌面快捷键后端时明确报告不可用
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Default)]
struct NoopGlobalHotkey;

impl GlobalHotkeyPort for NoopGlobalHotkey {
    fn register(&mut self, _shortcut: &str) -> Result<(), PortError> {
        Err(PortError::new(
            "hotkey_unavailable",
            "当前进程未接入系统全局快捷键后端",
        ))
    }
}

/// 未接入全局快捷键宿主时的公开降级端口
///
/// 平台入口可以使用该端口表达能力缺失，而无需依赖测试 fake
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Default)]
pub struct UnavailableGlobalHotkey;

impl GlobalHotkeyPort for UnavailableGlobalHotkey {
    fn register(&mut self, _shortcut: &str) -> Result<(), PortError> {
        Err(PortError::new(
            "hotkey_unavailable",
            "当前平台未提供全局快捷键后端",
        ))
    }
}

/// 平台能力端口的语义别名
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub use CapabilitiesPort as PlatformCapabilitiesPort;

/// 挂起前台恢复完成后需要继续执行的业务动作
///
/// @author LumaClip Contributors
/// @since 2026-12-26
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingForegroundRestoreAction {
    /// 选择条目后等待原目标激活，再按启动时的自动粘贴意图执行粘贴
    Select {
        /// 已写回剪切板的条目标识
        id: i64,
        /// 启动选择流程时是否启用自动粘贴
        auto_paste_requested: bool,
    },
    /// 关闭快速选择器后仅恢复原前台，不模拟粘贴
    ClosePicker,
}

impl PendingForegroundRestoreAction {
    /// 返回该挂起动作关联的历史条目标识
    ///
    /// @return 选择流程返回条目标识，关闭流程返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn selected_id(self) -> Option<i64> {
        match self {
            Self::Select { id, .. } => Some(id),
            Self::ClosePicker => None,
        }
    }
}

/// 采集事件与自身写回共享的单调序号
///
/// 采集线程在事件入队时读取当前值，选择写回在写回前推进序号并绑定到抑制状态，
/// 使只有写回之后产生的事件能够清除或消耗新的写回抑制
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Debug, Default)]
pub struct CaptureSequence {
    /// 已分配的最大序号
    next: Arc<AtomicU64>,
}

impl CaptureSequence {
    /// 创建初始序号为零的共享序号
    ///
    /// @return 新的共享序号句柄
    pub fn new() -> Self {
        Self::default()
    }

    /// 读取当前已分配的最大序号
    ///
    /// @return 当前序号
    pub fn current(&self) -> u64 {
        self.next.load(Ordering::Acquire)
    }

    /// 推进序号并返回新的序号
    ///
    /// @return 推进后的序号
    pub fn advance(&self) -> u64 {
        self.next.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }
}

/// 接收 UI 命令并产生领域 UI 事件的应用服务
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub struct ApplicationService {
    core: HistoryCore,
    clipboard: Box<dyn ClipboardPort>,
    foreground: Box<dyn ForegroundWindowPort>,
    auto_paste: Box<dyn AutoPastePort>,
    capabilities: Box<dyn CapabilitiesPort>,
    diagnostics: Box<dyn DiagnosticsPort>,
    notifications: Box<dyn NotificationsPort>,
    hotkey: Box<dyn GlobalHotkeyPort>,
    /// 当前已注册的全局快捷键描述
    registered_hotkey: Option<String>,
    auto_paste_enabled: bool,
    /// 采集事件与自身写回共享的单调序号
    capture_sequence: CaptureSequence,
    /// 等待主线程后续回合确认的恢复与自动粘贴动作
    pending_foreground_restore: Option<PendingForegroundRestoreAction>,
    /// 当前挂起恢复的代次，用于丢弃取消或重新捕获后迟到的驱动结果
    pending_foreground_restore_generation: u64,
    /// 当前生效的应用设置
    settings: AppSettings,
    /// 应用设置持久化位置，未接入时仅保存在内存
    settings_store: Option<SettingsStore>,
    /// 启动加载设置时的脱敏降级诊断
    settings_degradation: Option<SettingsDegradation>,
    /// 启动设置降级诊断是否已写入诊断端口
    settings_degradation_recorded: bool,
    /// 是否已注入真实诊断端口
    diagnostics_injected: bool,
}

impl ApplicationService {
    /// 组装应用服务及其外部端口
    ///
    /// @param history 历史存储端口
    /// @param clipboard 系统剪切板端口
    /// @param foreground 原前台窗口端口
    /// @param auto_paste 自动粘贴端口
    /// @param capabilities 平台能力端口
    /// @return 可处理 UI 命令的应用服务
    pub fn new<H, C, F, A, K>(
        history: H,
        clipboard: C,
        foreground: F,
        auto_paste: A,
        capabilities: K,
    ) -> Self
    where
        H: HistoryPort + 'static,
        C: ClipboardPort + 'static,
        F: ForegroundWindowPort + 'static,
        A: AutoPastePort + 'static,
        K: CapabilitiesPort + 'static,
    {
        Self {
            core: HistoryCore::new(history),
            clipboard: Box::new(clipboard),
            foreground: Box::new(foreground),
            auto_paste: Box::new(auto_paste),
            capabilities: Box::new(capabilities),
            diagnostics: Box::new(NoopDiagnostics),
            notifications: Box::new(NoopNotifications),
            hotkey: Box::new(NoopGlobalHotkey),
            registered_hotkey: None,
            auto_paste_enabled: true,
            capture_sequence: CaptureSequence::new(),
            pending_foreground_restore: None,
            pending_foreground_restore_generation: 0,
            settings: AppSettings::default(),
            settings_store: None,
            settings_degradation: None,
            settings_degradation_recorded: false,
            diagnostics_injected: false,
        }
    }

    /// 配置删除撤销在内存中保留的时间窗口
    ///
    /// @param window 删除后可撤销的时间窗口
    /// @return 使用指定撤销窗口的应用服务
    pub fn with_delete_undo_window(mut self, window: Duration) -> Self {
        self.core = self.core.with_delete_undo_window(window);
        self
    }

    /// 注入诊断端口并返回更新后的应用服务
    ///
    /// @param diagnostics 诊断日志端口
    /// @return 使用指定诊断端口的应用服务
    pub fn with_diagnostics<D>(mut self, diagnostics: D) -> Self
    where
        D: DiagnosticsPort + 'static,
    {
        self.diagnostics = Box::new(diagnostics);
        self.diagnostics_injected = true;
        self.record_settings_degradation_if_needed();
        self
    }

    /// 注入设置持久化存储并加载已保存设置
    ///
    /// 缺失设置文件时使用规格默认值；文件损坏、版本未知或读取失败时
    /// 切换为关闭自动粘贴的安全默认值并保留脱敏降级诊断
    ///
    /// @param store 显式设置文件或数据目录对应的设置存储
    /// @return 使用已加载设置的应用服务
    pub fn with_settings(mut self, store: SettingsStore) -> Self {
        let loaded = store.load();
        self.settings = loaded.settings;
        self.auto_paste_enabled = self.settings.auto_paste_enabled;
        self.settings_degradation = loaded.degradation;
        self.settings_degradation_recorded = false;
        self.settings_store = Some(store);
        self.record_settings_degradation_if_needed();
        self
    }

    /// 在诊断端口已注入时记录一次启动设置降级诊断
    fn record_settings_degradation_if_needed(&mut self) {
        if !self.diagnostics_injected || self.settings_degradation_recorded {
            return;
        }
        let Some(degradation) = self.settings_degradation.clone() else {
            return;
        };
        self.diagnostics.record(DiagnosticEvent {
            code: degradation.code,
            message: degradation.message,
        });
        self.settings_degradation_recorded = true;
    }

    /// 注入通知端口并返回更新后的应用服务
    ///
    /// @param notifications 用户通知端口
    /// @return 使用指定通知端口的应用服务
    pub fn with_notifications<N>(mut self, notifications: N) -> Self
    where
        N: NotificationsPort + 'static,
    {
        self.notifications = Box::new(notifications);
        self
    }

    /// 注入缩略图端口并返回更新后的应用服务
    ///
    /// @param thumbnail 缩略图端口
    /// @return 使用指定缩略图端口的应用服务
    pub fn with_thumbnail<T>(mut self, thumbnail: T) -> Self
    where
        T: ThumbnailPort + 'static,
    {
        self.core = self.core.with_thumbnail(thumbnail);
        self
    }

    /// 配置单次缩略图恢复推进的条目数和字节预算
    ///
    /// @param max_entries 单次推进最多调度的任务数量
    /// @param max_bytes 单次推进最多读取的观察字节数
    /// @return 使用指定恢复推进预算的应用服务
    pub fn with_thumbnail_recovery_budget(mut self, max_entries: usize, max_bytes: usize) -> Self {
        self.core = self
            .core
            .with_thumbnail_recovery_budget(max_entries, max_bytes);
        self
    }

    /// 将已保存的普通图片重新送入异步缩略图缓存
    ///
    /// 启动时只读取一页历史元数据并调度单个有界批次，剩余条目由后续推进继续处理
    ///
    /// @return 本轮已调度条目的标识与缓存键
    pub fn resume_thumbnail_generation(&mut self) -> Vec<(i64, String)> {
        let advance = self.core.resume_thumbnail_generation();
        self.report_thumbnail_errors(&advance.errors);
        advance.resumed
    }

    /// 推进一轮有界缩略图恢复，继续扫描历史或调度待恢复条目
    ///
    /// 除超过单项上限或恢复队列总预算的遗留条目外，预算不足时静默保留待恢复标识，
    /// 待 worker 释放容量后由下一次推进继续
    ///
    /// @return 本轮已调度条目的标识与缓存键
    pub fn advance_thumbnail_recovery(&mut self) -> Vec<(i64, String)> {
        let advance = self.core.advance_thumbnail_recovery();
        self.report_thumbnail_errors(&advance.errors);
        advance.resumed
    }

    /// 判断是否仍有待推进的缩略图恢复工作
    ///
    /// @return 存在待恢复标识或仍在分页扫描时返回 `true`
    pub fn has_pending_thumbnail_recovery(&self) -> bool {
        self.core.has_pending_thumbnail_recovery()
    }

    /// 返回已经发现但尚未调度的恢复条目标识数量
    ///
    /// @return 待恢复标识队列长度
    pub fn pending_thumbnail_recovery_len(&self) -> usize {
        self.core.pending_thumbnail_recovery_len()
    }

    /// 读取历史条目当前登记的缩略图缓存键
    ///
    /// @param id 历史条目标识
    /// @return 条目存在普通图片表示时返回缓存键
    pub fn thumbnail_key(&self, id: i64) -> Option<&str> {
        self.core.thumbnail_key(id)
    }

    /// 注入全局快捷键端口并返回更新后的应用服务
    ///
    /// @param hotkey 全局快捷键端口
    /// @return 使用指定快捷键端口的应用服务
    pub fn with_hotkey<H>(mut self, hotkey: H) -> Self
    where
        H: GlobalHotkeyPort + 'static,
    {
        self.set_hotkey(hotkey);
        self
    }

    /// 替换全局快捷键端口
    ///
    /// 供已经共享所有权的壳层在启动阶段注入线程亲和的原生快捷键端口
    ///
    /// @param hotkey 原生或测试快捷键端口
    pub fn set_hotkey<H>(&mut self, hotkey: H)
    where
        H: GlobalHotkeyPort + 'static,
    {
        self.hotkey = Box::new(hotkey);
    }

    /// 记录宿主启动阶段已经注册的全局快捷键
    ///
    /// 启动注册发生在应用服务构造之前，记录结果可以让后续显式替换在失败时恢复原快捷键
    ///
    /// @param shortcut 已注册的快捷键描述
    /// @return 使用指定快捷键记录的应用服务
    pub fn with_registered_hotkey(mut self, shortcut: impl Into<String>) -> Self {
        self.registered_hotkey = Some(shortcut.into());
        self
    }

    /// 读取当前平台能力快照
    ///
    /// @return 当前平台能力快照
    pub fn capabilities(&self) -> PlatformCapabilities {
        self.capabilities.snapshot()
    }

    /// 设置来源应用的持久忽略规则
    ///
    /// @param process_name 来源应用进程标识
    /// @param ignored `true` 表示忽略，`false` 表示恢复采集
    /// @return 成功时返回来源应用状态事件，失败时返回稳定错误事件
    pub fn set_source_app_ignored(
        &mut self,
        process_name: impl AsRef<str>,
        ignored: bool,
    ) -> Vec<UiEvent> {
        match self
            .core
            .set_source_app_ignored(process_name.as_ref(), ignored, None)
        {
            Ok(result) => result.into_events(),
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 注册全局快捷键并报告冲突
    ///
    /// 实际端口是注册结果与可重试性的权威来源，能力快照只用于展示
    /// 发生冲突或输入无效时只返回错误，不会尝试替换为另一个快捷键
    ///
    /// @param shortcut 用户要求注册的快捷键
    /// @return 成功时返回空事件（持久化失败时为脱敏写入错误），失败时返回稳定错误事件
    pub fn register_global_hotkey(&mut self, shortcut: impl AsRef<str>) -> Vec<UiEvent> {
        match self.hotkey.register(shortcut.as_ref()) {
            Ok(()) => {
                self.registered_hotkey = Some(shortcut.as_ref().to_owned());
                let trimmed = shortcut.as_ref().trim();
                self.settings.hotkey = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                self.persist_settings()
            }
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 在用户明确要求时替换全局快捷键
    ///
    /// 注册路径自身仍拒绝静默替换，只有本方法会先注销旧快捷键再注册新快捷键
    /// 没有已注册快捷键时直接重试；新快捷键注册失败时尝试恢复旧快捷键
    ///
    /// @param shortcut 用户输入的新快捷键
    /// @return 成功时返回空事件（持久化失败时为脱敏写入错误），失败时返回稳定错误事件
    pub fn replace_global_hotkey(&mut self, shortcut: impl AsRef<str>) -> Vec<UiEvent> {
        let shortcut = shortcut.as_ref().trim();
        if shortcut.is_empty() {
            return vec![UiEvent::Error {
                code: ErrorCode::HotkeyInvalid,
            }];
        }
        if self.registered_hotkey.as_deref() == Some(shortcut) {
            if self.settings.hotkey.as_deref() != Some(shortcut) {
                self.settings.hotkey = Some(shortcut.to_owned());
                return self.persist_settings();
            }
            return Vec::new();
        }
        let previous = self.registered_hotkey.clone();
        if previous.is_some() {
            if let Err(error) = self.hotkey.unregister() {
                return vec![self.error_event(error)];
            }
        }
        match self.hotkey.register(shortcut) {
            Ok(()) => {
                self.registered_hotkey = Some(shortcut.to_owned());
                self.settings.hotkey = Some(shortcut.to_owned());
                self.persist_settings()
            }
            Err(error) => {
                self.registered_hotkey =
                    previous.filter(|previous| self.hotkey.register(previous).is_ok());
                vec![self.error_event(error)]
            }
        }
    }

    /// 读取当前已注册的全局快捷键
    ///
    /// @return 已注册时返回快捷键描述
    pub fn registered_hotkey(&self) -> Option<&str> {
        self.registered_hotkey.as_deref()
    }

    /// 读取启动时应优先注册的持久化全局快捷键
    ///
    /// @return 已配置持久化快捷键时返回其描述，否则返回 `None` 由宿主决定默认值
    pub fn startup_hotkey(&self) -> Option<&str> {
        self.settings.hotkey.as_deref()
    }

    /// 设置是否在写回剪切板后尝试自动粘贴
    ///
    /// @param enabled `true` 表示启用自动粘贴
    /// @return 持久化成功时返回空事件，写入失败时返回脱敏错误事件
    pub fn set_auto_paste_enabled(&mut self, enabled: bool) -> Vec<UiEvent> {
        if !enabled {
            self.cancel_pending_selection_restore();
        }
        self.auto_paste_enabled = enabled;
        self.settings.auto_paste_enabled = enabled;
        self.persist_settings()
    }

    /// 读取当前是否启用自动粘贴
    ///
    /// @return `true` 表示选择条目后会尝试自动粘贴
    pub fn auto_paste_enabled(&self) -> bool {
        self.auto_paste_enabled
    }

    /// 返回当前已忽略来源应用的确定性升序规范化列表
    ///
    /// @return 按字典序升序排列的规范化来源应用标识
    pub fn ignored_source_apps(&self) -> Vec<String> {
        self.core.ignored_source_apps()
    }

    /// 设置界面主题并持久化
    ///
    /// @param mode 用户选择的主题模式
    /// @return 持久化成功时返回空事件，写入失败时返回脱敏错误事件
    pub fn set_theme_mode(&mut self, mode: ThemeMode) -> Vec<UiEvent> {
        self.settings.theme = mode;
        self.persist_settings()
    }

    /// 设置界面语言并持久化
    ///
    /// @param locale 用户选择的界面语言
    /// @return 持久化成功时返回空事件，写入失败时返回脱敏错误事件
    pub fn set_locale(&mut self, locale: Locale) -> Vec<UiEvent> {
        self.settings.locale = locale;
        self.persist_settings()
    }

    /// 设置减少动效模式并持久化
    ///
    /// @param enabled `true` 表示关闭非必要过渡
    /// @return 持久化成功时返回空事件，写入失败时返回脱敏错误事件
    pub fn set_reduced_motion(&mut self, enabled: bool) -> Vec<UiEvent> {
        self.settings.reduced_motion = enabled;
        self.persist_settings()
    }

    /// 设置是否在启动时自动检查在线更新并持久化
    ///
    /// @param enabled `true` 表示启动时执行匿名只读更新检查
    /// @return 持久化成功时返回空事件，写入失败时返回脱敏错误事件
    pub fn set_auto_check_updates(&mut self, enabled: bool) -> Vec<UiEvent> {
        self.settings.auto_check_updates = enabled;
        self.persist_settings()
    }

    /// 读取当前应用设置
    ///
    /// @return 当前生效的设置快照
    pub fn settings(&self) -> &AppSettings {
        &self.settings
    }

    /// 读取启动加载设置时的脱敏降级诊断
    ///
    /// @return 设置加载发生降级时返回稳定代码与固定说明
    pub fn settings_degradation(&self) -> Option<&SettingsDegradation> {
        self.settings_degradation.as_ref()
    }

    /// 将当前内存设置写入已接入的持久化存储
    ///
    /// 写入失败时保留当前内存设置并记录脱敏诊断，不包含路径或原始内容
    ///
    /// @return 写入成功时返回空事件，失败时返回脱敏错误事件
    fn persist_settings(&mut self) -> Vec<UiEvent> {
        let Some(store) = self.settings_store.clone() else {
            return Vec::new();
        };
        match store.save(&self.settings) {
            Ok(()) => Vec::new(),
            Err(error) => {
                self.diagnostics.record(DiagnosticEvent {
                    code: error.code.clone(),
                    message: error.message.clone(),
                });
                vec![UiEvent::Error {
                    code: ErrorCode::from_code(&error.code),
                }]
            }
        }
    }

    /// 执行一次自动保留维护并转换为稳定 UI 事件
    ///
    /// 底层清理错误只暴露稳定错误代码和脱敏说明，不包含存储路径等实现细节
    ///
    /// @return 已删除条目的删除事件或脱敏后的稳定错误事件
    pub fn run_retention_maintenance(&mut self) -> Vec<UiEvent> {
        let mut events = Vec::new();
        if self.core.expire_delete_undo_if_needed() {
            events.push(UiEvent::DeleteUndoUnavailable);
        }
        match self.core.run_retention_cleanup(None) {
            Ok(result) => {
                events.extend(result.into_events());
                events
            }
            Err(error) => {
                self.diagnostics.record(DiagnosticEvent {
                    code: error.code.clone(),
                    message: "自动保留清理失败".into(),
                });
                events.push(UiEvent::Error {
                    code: ErrorCode::from_code(&error.code),
                });
                events
            }
        }
    }

    /// 记录快速选择器打开前的前台窗口
    ///
    /// 前台窗口捕获失败只生成错误事件，不阻止快速选择器继续显示
    ///
    /// @return 记录成功时返回空事件，失败时返回稳定错误事件
    pub fn open_picker(&mut self) -> Vec<UiEvent> {
        // 重新捕获目标前必须作废旧挂起流程，避免旧轮询用新目标恢复或粘贴
        self.cancel_pending_foreground_restore();
        if let CapabilityStatus::Unavailable { .. } = self.capabilities().foreground_window {
            return vec![UiEvent::Error {
                code: ErrorCode::ForegroundCaptureFailed,
            }];
        }

        match self.foreground.capture_current() {
            Ok(()) => Vec::new(),
            Err(_) => vec![UiEvent::Error {
                code: ErrorCode::ForegroundCaptureFailed,
            }],
        }
    }

    /// 将一个 UI 命令映射为稳定的 UI 事件序列
    ///
    /// @param command 来自 UI 的命令
    /// @return 按发生顺序排列的 UI 事件
    pub fn handle(&mut self, command: UiCommand) -> Vec<UiEvent> {
        let expired = self.core.expire_delete_undo_if_needed();
        let mut events = Vec::new();
        if expired {
            events.push(UiEvent::DeleteUndoUnavailable);
        }
        if expired && matches!(&command, UiCommand::UndoDelete) {
            return events;
        }
        match command {
            UiCommand::Search(query) => events.extend(self.search(&query)),
            UiCommand::Select { id, mode } => events.extend(self.select(id, mode)),
            UiCommand::TogglePinned { id } => events.extend(self.toggle_pinned(id)),
            UiCommand::Delete { id } => events.extend(self.delete(id)),
            UiCommand::DeleteMany { ids } => events.extend(self.delete_many(&ids)),
            UiCommand::UndoDelete => events.extend(self.undo_delete()),
            UiCommand::ClearHistory => events.extend(self.clear_history()),
            UiCommand::ClearAll => events.extend(self.core.request_clear_all()),
            UiCommand::ConfirmClearAll => events.extend(self.confirm_clear_all()),
            UiCommand::CancelClearAll => events.extend(self.core.cancel_clear_all()),
            UiCommand::PauseCapture { paused } => {
                events.extend(self.core.set_capture_paused(paused));
            }
            UiCommand::SetSourceAppIgnored {
                process_name,
                ignored,
            } => events.extend(self.set_source_app_ignored(process_name, ignored)),
            UiCommand::ClosePicker => events.extend(self.close_picker()),
        }
        events
    }

    /// 使用 dispatch 名称处理一个 UI 命令
    ///
    /// @param command 来自 UI 的命令
    /// @return 按发生顺序排列的 UI 事件
    pub fn dispatch(&mut self, command: UiCommand) -> Vec<UiEvent> {
        self.handle(command)
    }

    /// 读取当前是否处于暂停采集状态
    ///
    /// @return `true` 表示暂停采集
    pub fn capture_paused(&self) -> bool {
        self.core.capture_paused()
    }

    /// 清除尚未消费的自身写回抑制
    ///
    /// 平台已经消费一次变化但没有产生可交给 `capture` 的观察时，由常驻事件循环在
    /// 主线程调用该入口，避免旧抑制吞掉后续真实复制
    pub fn invalidate_suppressed_writeback(&mut self) {
        self.core.clear_suppressed_writeback();
    }

    /// 清除不早于给定事件序号的自身写回抑制
    ///
    /// 选择前已经入队的旧丢弃事件不得清除选择后设置的新抑制
    ///
    /// @param event_sequence 平台消费变化时读取的共享序号
    pub fn invalidate_suppressed_writeback_for_event(&mut self, event_sequence: u64) {
        self.core.clear_suppression_for_event(event_sequence, None);
    }

    /// 清除与给定平台事件版本匹配的自身写回抑制
    ///
    /// 平台版本精确匹配优先于共享序号回退，避免并发轮询跨越选择写回时误清新抑制
    ///
    /// @param event_sequence 平台消费变化时读取的共享序号
    /// @param event_revision 平台消费变化时的精确变化版本
    pub fn invalidate_suppressed_writeback_for_event_revision(
        &mut self,
        event_sequence: u64,
        event_revision: Option<u64>,
    ) {
        self.core
            .clear_suppression_for_event(event_sequence, event_revision);
    }

    /// 返回与应用服务共享的采集事件序号句柄
    ///
    /// @return 可交给采集线程与暂停门的共享序号
    pub fn capture_sequence(&self) -> CaptureSequence {
        self.capture_sequence.clone()
    }

    /// 判断当前是否仍有等待后续回合完成的原前台恢复
    ///
    /// @return 存在挂起恢复时返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn has_pending_foreground_restore(&self) -> bool {
        self.pending_foreground_restore.is_some()
    }

    /// 返回正在等待恢复完成的已选择条目标识
    ///
    /// @return 挂起的是条目选择时返回条目标识，其余情况返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn pending_selection_id(&self) -> Option<i64> {
        match self.pending_foreground_restore {
            Some(PendingForegroundRestoreAction::Select { id, .. }) => Some(id),
            Some(PendingForegroundRestoreAction::ClosePicker) | None => None,
        }
    }

    /// 取消任何尚未完成的前台恢复
    ///
    /// @return 取消前存在挂起恢复时返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn cancel_pending_foreground_restore(&mut self) -> bool {
        let pending = self.pending_foreground_restore.take().is_some();
        if pending {
            self.foreground.cancel_restore_previous();
        }
        pending
    }

    /// 仅取消尚未完成的条目选择恢复与自动粘贴
    ///
    /// @return 取消的是挂起选择流程时返回 `true`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn cancel_pending_selection_restore(&mut self) -> bool {
        if matches!(
            self.pending_foreground_restore,
            Some(PendingForegroundRestoreAction::Select { .. })
        ) {
            return self.cancel_pending_foreground_restore();
        }
        false
    }

    /// 返回当前挂起恢复对应的顶层主循环驱动请求
    ///
    /// 宿主应在释放全部界面借用后调用返回句柄，并在独立回合把驱动结果交回应用服务
    ///
    /// @return 存在挂起恢复且端口需要主循环推进时返回驱动请求，否则返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn pending_foreground_restore_drive(&self) -> Option<PendingForegroundRestoreDrive> {
        self.pending_foreground_restore?;
        let driver = self.foreground.restore_driver()?;
        Some(PendingForegroundRestoreDrive {
            generation: self.pending_foreground_restore_generation,
            driver,
        })
    }

    /// 记录一次顶层主循环驱动请求的结果
    ///
    /// 仅当挂起恢复仍处于请求时的代次才接受结果，取消或重新捕获后迟到的失败会被忽略
    ///
    /// @param generation 驱动请求对应的挂起恢复代次
    /// @param result 顶层驱动器返回的结果
    /// @return 驱动失败并因此结束挂起恢复时返回最终错误事件，否则返回 `None`
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn apply_foreground_restore_drive_result(
        &mut self,
        generation: u64,
        result: Result<(), PortError>,
    ) -> Option<Vec<UiEvent>> {
        if self.pending_foreground_restore.is_none()
            || self.pending_foreground_restore_generation != generation
        {
            return None;
        }
        match result {
            Ok(()) => None,
            Err(error) => {
                let action = self.pending_foreground_restore.take()?;
                // 驱动失败后丢弃端口内部的等待状态，避免残留目标影响后续捕获
                self.foreground.cancel_restore_previous();
                Some(self.foreground_restore_failure_events(
                    action,
                    paste_failure_reason_from_error(&error),
                ))
            }
        }
    }

    /// 在后续事件循环回合轮询挂起的前台恢复
    ///
    /// 观察到目标激活后才执行精确窗口恢复与自动粘贴，并在完成后一次性发出最终事件
    ///
    /// @return 没有挂起恢复时返回 `None`，否则返回本轮轮询结果
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn poll_pending_foreground_restore(&mut self) -> Option<PendingForegroundRestoreOutcome> {
        let action = self.pending_foreground_restore?;
        match self.foreground.poll_restore_previous() {
            Ok(ForegroundRestoreProgress::Pending) => {
                Some(PendingForegroundRestoreOutcome::Pending)
            }
            Ok(ForegroundRestoreProgress::Completed) => {
                self.pending_foreground_restore = None;
                let events = match action {
                    PendingForegroundRestoreAction::Select {
                        id,
                        auto_paste_requested,
                    } => self.complete_selection_auto_paste(id, auto_paste_requested),
                    PendingForegroundRestoreAction::ClosePicker => Vec::new(),
                };
                Some(PendingForegroundRestoreOutcome::Completed {
                    selected_id: action.selected_id(),
                    events,
                })
            }
            Err(error) => {
                self.pending_foreground_restore = None;
                self.foreground.cancel_restore_previous();
                Some(PendingForegroundRestoreOutcome::Completed {
                    selected_id: action.selected_id(),
                    events: self.foreground_restore_failure_events(
                        action,
                        paste_failure_reason_from_error(&error),
                    ),
                })
            }
        }
    }

    /// 在原生事件循环顶层驱动挂起恢复所需的平台主循环
    ///
    /// 该便捷入口只允许在已经释放全部界面借用的宿主顶层调用
    ///
    /// @return 无需驱动或驱动成功时返回 `None`，驱动失败导致挂起流程结束时返回最终错误事件
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    pub fn drive_pending_foreground_restore(&mut self) -> Option<Vec<UiEvent>> {
        let request = self.pending_foreground_restore_drive()?;
        let generation = request.generation();
        let result = request.drive();
        self.apply_foreground_restore_drive_result(generation, result)
    }

    /// 登记一次新的挂起恢复并推进代次
    ///
    /// @param action 等待后续回合完成的恢复动作
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn set_pending_foreground_restore(&mut self, action: PendingForegroundRestoreAction) {
        self.pending_foreground_restore_generation =
            self.pending_foreground_restore_generation.wrapping_add(1);
        self.pending_foreground_restore = Some(action);
    }

    /// 返回是否等待用户确认清空全部历史
    ///
    /// @return `true` 表示当前存在待确认的清空请求
    pub fn clear_all_confirmation_pending(&self) -> bool {
        self.core.clear_all_confirmation_pending()
    }

    /// 返回供 Library 和 Quick Picker 共用的历史服务
    ///
    /// @return 历史服务的可变引用
    pub fn history_service(&mut self) -> &mut HistoryService {
        self.core.history_service()
    }

    /// 丢弃当前内存中的删除撤销槽
    ///
    /// 退出进程或用户明确清空历史时调用，防止旧快照在后续操作中复活
    ///
    /// @return 丢弃前存在可撤销删除时返回 `true`
    pub fn discard_delete_undo(&mut self) -> bool {
        self.core.discard_delete_undo()
    }

    /// 处理一次系统剪切板观察结果并生成历史事件
    ///
    /// 暂停期间不补录内容；应用自己成功写回的下一次相同文本变化会被去重
    ///
    /// @param observation 系统剪切板观察结果
    /// @return 新增或更新事件，忽略和失败时返回空事件或错误事件
    pub fn capture(&mut self, observation: ClipboardObservation) -> Vec<UiEvent> {
        let sequence = self.capture_sequence.current();
        self.capture_at_with_revision(observation, sequence, None)
    }

    /// 处理一次带事件序号的系统剪切板观察结果
    ///
    /// 序号早于当前写回抑制的迟到观察不得清除或消耗新的自身写回抑制
    ///
    /// @param observation 系统剪切板观察结果
    /// @param sequence 事件入队时读取的共享序号
    /// @return 新增或更新事件，忽略和失败时返回空事件或错误事件
    pub fn capture_at(&mut self, observation: ClipboardObservation, sequence: u64) -> Vec<UiEvent> {
        self.capture_at_with_revision(observation, sequence, None)
    }

    /// 处理一次带共享序号与平台精确版本的剪切板观察
    ///
    /// @param observation 系统剪切板观察结果
    /// @param sequence 事件入队时读取的共享写回序号
    /// @param revision 平台消费变化时的精确变化版本
    /// @return 新增或更新事件，忽略和失败时返回空事件或错误事件
    pub fn capture_at_with_revision(
        &mut self,
        observation: ClipboardObservation,
        sequence: u64,
        revision: Option<u64>,
    ) -> Vec<UiEvent> {
        let prepared = observation.prepare_capture();
        self.capture_prepared_at_with_revision(observation, prepared, sequence, revision)
    }

    /// 处理一次携带采集线程预计算结果的剪切板观察
    ///
    /// 预计算结果必须由同一次观察生成；调用方在采集线程完成敏感扫描与摘要后，
    /// 主线程只需检查暂停、写回抑制并提交历史
    ///
    /// @param observation 系统剪切板观察结果
    /// @param prepared 与观察匹配的预计算结果
    /// @param sequence 事件入队时读取的共享写回序号
    /// @param revision 平台消费变化时的精确变化版本
    /// @return 新增或更新事件、内联淘汰产生的删除事件和撤销不可用事件，忽略和失败时返回空事件或错误事件
    pub fn capture_prepared_at_with_revision(
        &mut self,
        mut observation: ClipboardObservation,
        prepared: PreparedCapture,
        sequence: u64,
        revision: Option<u64>,
    ) -> Vec<UiEvent> {
        observation.source_app = prepared.source_app;
        if self.core.capture_paused() {
            self.core.clear_suppression_for_event(sequence, revision);
            return Vec::new();
        }
        if observation.representations.is_empty() {
            self.core.clear_suppression_for_event(sequence, revision);
            return Vec::new();
        }

        if let CapabilityStatus::Unavailable { .. } = self.capabilities().clipboard {
            self.core.clear_suppression_for_event(sequence, revision);
            return vec![UiEvent::Error {
                code: ErrorCode::ClipboardUnavailable,
            }];
        }

        // 平台敏感状态和来源忽略无需正文解析，先完成排除再做大小检查
        if observation.sensitive != SensitiveState::Normal
            || prepared.contains_sensitive_content
            || self.core.is_source_ignored(observation.source_app.as_ref())
        {
            self.core.clear_suppression_for_event(sequence, revision);
            return Vec::new();
        }

        // 大小检查必须先于正文敏感扫描，避免超限输入触发高成本解析
        if prepared.exceeds_size_limit {
            self.core.clear_suppression_for_event(sequence, revision);
            return vec![UiEvent::Error {
                code: ErrorCode::ClipboardSizeLimitExceeded,
            }];
        }
        match self.core.capture_prevalidated(
            &observation,
            prepared.representation_digest,
            sequence,
            revision,
            None,
        ) {
            Ok(result) => {
                if let Some(batch) = result.batch.as_ref() {
                    self.report_thumbnail_errors(&batch.thumbnail_errors);
                }
                result.into_events()
            }
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理搜索命令并将存储结果转为 UI 事件
    ///
    /// @param query 搜索条件
    /// @return 搜索结果或稳定错误事件
    fn search(&mut self, query: &SearchQuery) -> Vec<UiEvent> {
        match self.core.search(query) {
            Ok(result) => vec![UiEvent::SearchPage(result.page)],
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理选择命令并保持剪切板写回与自动粘贴的失败边界
    ///
    /// @param id 被选择的条目标识
    /// @param mode 剪切板写回模式
    /// @return 粘贴结果或稳定错误事件
    fn select(&mut self, id: i64, mode: PasteMode) -> Vec<UiEvent> {
        // 新选择必须作废旧挂起流程，包含目标不存在的失败路径，避免旧选择稍后粘贴
        self.cancel_pending_foreground_restore();
        let record = match self.core.get(id) {
            Ok(Some(record)) => record,
            Ok(None) => {
                return vec![UiEvent::Error {
                    code: ErrorCode::ClipNotFound,
                }]
            }
            Err(error) => return vec![self.error_event(error)],
        };

        let representations = match self.core.representations(id) {
            Ok(Some(representations)) => representations,
            Ok(None) => ClipboardRepresentations::default(),
            Err(error) => return vec![self.error_event(error)],
        };

        // 写回开始前清除旧抑制并推进共享序号，使写回期间及之后产生的事件序号不早于本次抑制
        self.core.clear_suppressed_writeback();
        let writeback_sequence = self.capture_sequence.advance();
        if let Err(error) = self
            .clipboard
            .write_representations(&record, &representations, mode)
        {
            return vec![self.error_event(error)];
        }
        let writeback_revision = self.clipboard.last_write_revision();

        let suppressed = if representations.is_empty() {
            ClipboardRepresentations::from_plain_text(record.plain_text.clone().unwrap_or_default())
        } else {
            representations
        };
        self.core
            .set_suppressed_writeback(suppressed, writeback_sequence, writeback_revision);
        let mut events = vec![UiEvent::ClipboardWriteCompleted { id }];
        if let Err(error) = self.core.mark_used(id, None) {
            events.push(self.error_event(error));
        }

        // 原窗口未恢复时绝不能继续模拟粘贴，否则内容可能进入错误的目标应用
        let auto_paste_requested = self.auto_paste_enabled;
        let action = PendingForegroundRestoreAction::Select {
            id,
            auto_paste_requested,
        };
        match self.capabilities().foreground_window {
            CapabilityStatus::Unavailable { reason } => {
                events.extend(self.foreground_restore_failure_events(
                    action,
                    paste_failure_reason_from_capability(reason),
                ));
            }
            CapabilityStatus::Available => match self.foreground.begin_restore_previous() {
                Ok(ForegroundRestoreProgress::Completed) => {
                    events.extend(self.complete_selection_auto_paste(id, auto_paste_requested));
                }
                Ok(ForegroundRestoreProgress::Pending) => {
                    self.set_pending_foreground_restore(action);
                }
                Err(error) => {
                    events.extend(self.foreground_restore_failure_events(
                        action,
                        paste_failure_reason_from_error(&error),
                    ));
                }
            },
        }
        events
    }

    /// 在目标前台已经恢复后完成一次选择的自动粘贴阶段
    ///
    /// @param id 已写回剪切板的条目标识
    /// @param auto_paste_requested 启动选择时的自动粘贴开关意图
    /// @return 自动粘贴成功、失败或关闭时的最终事件
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn complete_selection_auto_paste(
        &mut self,
        id: i64,
        auto_paste_requested: bool,
    ) -> Vec<UiEvent> {
        if !auto_paste_requested || !self.auto_paste_enabled {
            return Vec::new();
        }

        if let CapabilityStatus::Unavailable { reason } = self.capabilities().auto_paste {
            return vec![UiEvent::PasteFailed {
                id,
                reason: paste_failure_reason_from_capability(reason),
            }];
        }

        match self.auto_paste.paste() {
            Ok(()) => vec![UiEvent::PasteCompleted { id }],
            Err(error) => vec![UiEvent::PasteFailed {
                id,
                reason: paste_failure_reason_from_error(&error),
            }],
        }
    }

    /// 将前台恢复失败转换为对当前挂起动作的最终事件
    ///
    /// @param action 正在恢复的选择或关闭动作
    /// @param reason 前台恢复失败的强类型原因
    /// @return 前台恢复错误；仅在选择流程仍请求自动粘贴时追加粘贴失败事件
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    fn foreground_restore_failure_events(
        &self,
        action: PendingForegroundRestoreAction,
        reason: PasteFailureReason,
    ) -> Vec<UiEvent> {
        let mut events = vec![UiEvent::Error {
            code: ErrorCode::ForegroundRestoreFailed,
        }];
        if let PendingForegroundRestoreAction::Select {
            id,
            auto_paste_requested,
        } = action
        {
            if auto_paste_requested && self.auto_paste_enabled {
                events.push(UiEvent::PasteFailed { id, reason });
            }
        }
        events
    }

    /// 处理固定状态切换命令
    ///
    /// @param id 条目标识
    /// @return 条目更新事件或稳定错误事件
    fn toggle_pinned(&mut self, id: i64) -> Vec<UiEvent> {
        match self.core.toggle_pinned(id, None) {
            Ok(batch) => batch.events,
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理单条历史删除命令
    ///
    /// @param id 条目标识
    /// @return 删除事件或稳定错误事件
    fn delete(&mut self, id: i64) -> Vec<UiEvent> {
        match self.core.delete(id, None) {
            Ok(result) => {
                if let Some(batch) = result.batch.as_ref() {
                    self.report_thumbnail_errors(&batch.thumbnail_errors);
                }
                result.into_events()
            }
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理多条历史删除命令
    ///
    /// @param ids 待删除的条目标识
    /// @return 每个已删除条目的事件或稳定错误事件
    fn delete_many(&mut self, ids: &[i64]) -> Vec<UiEvent> {
        match self.core.delete_many(ids, None) {
            Ok(result) => {
                if let Some(batch) = result.batch.as_ref() {
                    self.report_thumbnail_errors(&batch.thumbnail_errors);
                }
                result.into_events()
            }
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理历史清理命令
    ///
    /// @return 每个已删除条目的事件或稳定错误事件
    fn clear_history(&mut self) -> Vec<UiEvent> {
        match self.core.clear_history(None) {
            Ok(result) => result.into_events(),
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 恢复最近一次删除内存快照中的普通条目
    ///
    /// 撤销槽在成功恢复、已过期或不再含可恢复条目时清空，恢复失败时保留槽以便重试
    ///
    /// @return 恢复事件、完成状态或不可用状态
    fn undo_delete(&mut self) -> Vec<UiEvent> {
        match self.core.undo_delete(None) {
            Ok(result) => {
                if let Some(batch) = result.batch.as_ref() {
                    self.report_thumbnail_errors(&batch.thumbnail_errors);
                }
                result.into_events()
            }
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 仅在用户已确认时清除全部历史
    ///
    /// @return 每个已删除条目的事件或稳定错误事件
    fn confirm_clear_all(&mut self) -> Vec<UiEvent> {
        match self.core.confirm_clear_all(None) {
            Ok(result) => result.into_events(),
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理选择器关闭并尝试恢复原前台窗口
    ///
    /// @return 恢复失败时返回错误事件
    fn close_picker(&mut self) -> Vec<UiEvent> {
        self.cancel_pending_foreground_restore();
        if let CapabilityStatus::Unavailable { .. } = self.capabilities().foreground_window {
            return vec![UiEvent::Error {
                code: ErrorCode::ForegroundRestoreFailed,
            }];
        }

        match self.foreground.begin_restore_previous() {
            Ok(ForegroundRestoreProgress::Completed) => Vec::new(),
            Ok(ForegroundRestoreProgress::Pending) => {
                self.set_pending_foreground_restore(PendingForegroundRestoreAction::ClosePicker);
                Vec::new()
            }
            Err(error) => self.foreground_restore_failure_events(
                PendingForegroundRestoreAction::ClosePicker,
                paste_failure_reason_from_error(&error),
            ),
        }
    }

    /// 将端口错误转换为稳定 UI 错误事件
    ///
    /// @param error 外部端口错误
    /// @return 稳定错误事件
    fn error_event(&mut self, error: PortError) -> UiEvent {
        self.diagnostics.record(DiagnosticEvent {
            code: error.code.clone(),
            message: "外部端口操作失败".into(),
        });
        UiEvent::Error {
            code: ErrorCode::from_code(&error.code),
        }
    }

    /// 记录缩略图任务降级并保持剪切板历史捕获继续进行
    ///
    /// 派生图片失败不应阻断原始内容保存，诊断和通知均不携带剪切板正文
    ///
    /// @param error 缩略图调度错误
    fn report_thumbnail_degradation(&mut self, error: &PortError) {
        self.diagnostics.record(DiagnosticEvent {
            code: error.code.clone(),
            message: "缩略图任务已降级，剪切板历史仍会保存".into(),
        });
        self.notifications.notify(Notification {
            code: ErrorCode::ThumbnailDegraded.as_str().into(),
            message: "图片缩略图暂时不可用，剪切板历史仍已保存".into(),
        });
    }

    /// 记录一组缩略图调度降级错误
    ///
    /// @param errors 缩略图端口返回的脱敏错误列表
    fn report_thumbnail_errors(&mut self, errors: &[PortError]) {
        for error in errors {
            self.report_thumbnail_degradation(error);
        }
    }
}

/// 将强类型能力不可用原因映射为强类型自动粘贴失败原因
///
/// 该映射收口于应用服务边界，避免界面层解析平台或适配器返回的中文文本
pub fn paste_failure_reason_from_capability(
    reason: CapabilityUnavailableReason,
) -> PasteFailureReason {
    match reason {
        CapabilityUnavailableReason::MacosAccessibilityRequired
        | CapabilityUnavailableReason::MacosAccessibilityUnverifiable
        | CapabilityUnavailableReason::MacosAccessibilityUnavailable
        | CapabilityUnavailableReason::MacosAccessibilityProbing
        | CapabilityUnavailableReason::MacosAutoPasteRequiresAccessibility => {
            PasteFailureReason::AccessibilityRequired
        }
        CapabilityUnavailableReason::MacosAutoPasteOsascriptUnavailable
        | CapabilityUnavailableReason::MacosAutoPasteSystemEventsUnavailable
        | CapabilityUnavailableReason::MacosAutoPasteProbingInBackground
        | CapabilityUnavailableReason::MacosAutoPasteProbing => {
            PasteFailureReason::AutomationUnavailable
        }
        CapabilityUnavailableReason::WaylandForegroundRestoreUnsupported
        | CapabilityUnavailableReason::ForegroundWindowBoundaryNotConnected
        | CapabilityUnavailableReason::ForegroundRestoreUnavailable
        | CapabilityUnavailableReason::MacosSourceAppUnavailable
        | CapabilityUnavailableReason::MacosForegroundAppUnavailable
        | CapabilityUnavailableReason::MacosSourceAppProbing
        | CapabilityUnavailableReason::MacosForegroundWindowProbing
        | CapabilityUnavailableReason::X11XdotoolUnavailable => {
            PasteFailureReason::ForegroundUnavailable
        }
        CapabilityUnavailableReason::WaylandAutoPasteUnsupported => {
            PasteFailureReason::WaylandUnsupported
        }
        CapabilityUnavailableReason::AutoPastePermissionUnavailable
        | CapabilityUnavailableReason::AutoPasteBoundaryNotConnected
        | CapabilityUnavailableReason::MacosAutoPasteUnavailable => {
            PasteFailureReason::AutoPasteUnavailable
        }
        _ => PasteFailureReason::Unknown,
    }
}

/// 将外部端口错误消息映射为强类型自动粘贴失败原因
fn paste_failure_reason_from_error_message(reason: &str) -> PasteFailureReason {
    let trimmed = reason.trim();
    match trimmed {
        "未获得 macOS Accessibility 辅助功能权限"
        | "当前构建无法独立确认 macOS Accessibility 授权"
        | "自动粘贴需要可独立确认的 macOS Accessibility 授权"
        | "需要在系统设置中允许辅助功能" => PasteFailureReason::AccessibilityRequired,
        "权限不足" => PasteFailureReason::PermissionDenied,
        "未找到 osascript 自动粘贴边界" | "System Events 自动化查询不可用" => {
            PasteFailureReason::AutomationUnavailable
        }
        "没有可恢复的 Windows 前台窗口"
        | "没有可恢复的 macOS 前台应用"
        | "没有可恢复的 X11 前台窗口"
        | "没有可恢复的前台目标"
        | "没有可恢复的测试前台目标" => PasteFailureReason::ForegroundTargetMissing,
        "原前台应用已退出，无法恢复窗口" | "原前台窗口已关闭或无法恢复" | "原前台窗口已关闭" => {
            PasteFailureReason::ForegroundWindowGone
        }
        "无法取消隐藏原前台应用"
        | "无法激活原前台应用"
        | "原前台应用未在限定时间内激活"
        | "无法确认原前台窗口状态"
        | "原前台应用在窗口恢复后不再处于激活状态"
        | "原前台应用尚未在后续事件循环回合激活"
        | "原前台应用尚未激活"
        | "macOS 前台窗口捕获必须在主线程执行"
        | "macOS 前台窗口恢复必须在主线程执行"
        | "无法驱动 macOS 主运行循环"
        | "无法驱动主运行循环"
        | "无法恢复原前台窗口" => PasteFailureReason::ForegroundRestoreFailed,
        "Wayland 不提供可靠的原前台窗口恢复接口"
        | "当前 Wayland 会话未提供可靠的前台窗口恢复能力"
        | "当前平台未接入前台窗口边界"
        | "当前平台未接入前台窗口后端"
        | "未找到 xdotool，窗口恢复和自动粘贴不可用" => {
            PasteFailureReason::ForegroundUnavailable
        }
        "Wayland compositor 安全策略不保证自动粘贴，请手动粘贴"
        | "当前 Wayland 会话未提供可靠的自动粘贴能力" => {
            PasteFailureReason::WaylandUnsupported
        }
        "自动粘贴权限不可用" | "当前平台未接入自动粘贴边界" | "当前平台未接入自动粘贴后端" => {
            PasteFailureReason::AutoPasteUnavailable
        }
        "自动粘贴失败，请手动粘贴" | "auto_paste_failed" => {
            PasteFailureReason::AutoPasteFailed
        }
        other => PasteFailureReason::from_code(other),
    }
}

/// 将外部端口错误映射为强类型自动粘贴失败原因
pub fn paste_failure_reason_from_error(error: &PortError) -> PasteFailureReason {
    let from_message = paste_failure_reason_from_error_message(&error.message);
    if from_message != PasteFailureReason::Unknown {
        return from_message;
    }
    match error.code.trim() {
        "window_gone" => PasteFailureReason::ForegroundWindowGone,
        "foreground_unavailable" => PasteFailureReason::ForegroundUnavailable,
        "foreground_restore_failed" => PasteFailureReason::ForegroundRestoreFailed,
        "auto_paste_unavailable" => PasteFailureReason::AutoPasteUnavailable,
        "auto_paste_failed" | "paste_failed" => PasteFailureReason::AutoPasteFailed,
        other => PasteFailureReason::from_code(other),
    }
}

/// 过滤删除快照，只保留原本已持久化的普通条目
///
/// 该边界防止敏感状态、敏感标记、重复标识或缺失标识进入内存撤销槽
///
/// @param snapshot 历史端口返回的删除快照
/// @return 可安全放入单级撤销槽的快照
fn restorable_deleted_snapshot(mut snapshot: DeletedHistorySnapshot) -> DeletedHistorySnapshot {
    let mut seen = HashSet::new();
    snapshot.entries.retain(|entry| {
        entry.record.sensitive == SensitiveState::Normal
            && seen.insert(entry.record.id)
            && !contains_sensitive_marker(&entry.record.preview)
            && !entry
                .record
                .plain_text
                .as_deref()
                .is_some_and(contains_sensitive_marker)
            && !contains_sensitive_representation(&entry.representations)
    });
    snapshot
}

/// 从已过滤的删除快照条目重建普通图片缩略图缓存键
///
/// 只检查元数据与表示类型，不复制图片字节，也不为敏感内容建立映射
///
/// @param entry 删除撤销快照条目
/// @return 普通图片存在时返回缩略图缓存键
fn restored_image_thumbnail_key(entry: &DeletedHistoryEntry) -> Option<String> {
    if entry.record.sensitive != SensitiveState::Normal
        || contains_sensitive_marker(&entry.record.preview)
        || entry
            .record
            .plain_text
            .as_deref()
            .is_some_and(contains_sensitive_marker)
        || contains_sensitive_representation(&entry.representations)
    {
        return None;
    }
    ThumbnailCache::key_for_representations(&entry.representations)
}

/// 提取来源应用标识中的应用名部分
///
/// 去掉引号、目录路径和以 `--` 开头的命令行参数，保留带空格的完整应用名，
/// 避免 `Visual Studio Code` 被截断成 `Visual` 后与其它应用发生忽略规则碰撞
///
/// @param raw 平台返回的应用名、进程名或用户输入的忽略标识
/// @return 保留原始大小写的应用名
fn source_app_identifier(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    let without_arguments = trimmed
        .split_whitespace()
        .take_while(|token| !token.starts_with("--"))
        .collect::<Vec<_>>()
        .join(" ");
    without_arguments
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .trim()
        .trim_matches('"')
        .to_owned()
}

/// 规范化来源应用进程标识
///
/// @param process_name 原始进程标识
/// @return 用于忽略规则比较和持久化的标识
fn normalize_source_app_name(process_name: &str) -> String {
    source_app_identifier(process_name).to_lowercase()
}

/// 仅保留来源应用的进程标识和显示名称
///
/// 显示名称同样执行路径与参数清理，避免平台返回值把完整路径带入持久化元数据
///
/// @param source_app 平台返回的来源应用元数据
/// @return 清理后的来源应用元数据，无法识别进程时返回 `None`
fn normalize_source_app(source_app: Option<SourceApp>) -> Option<SourceApp> {
    let source_app = source_app?;
    let process_name = source_app_identifier(&source_app.process_name);
    if process_name.is_empty() {
        return None;
    }
    let display_name = source_app
        .display_name
        .map(|name| source_app_identifier(&name))
        .filter(|name| !name.is_empty());
    Some(SourceApp {
        process_name,
        display_name,
    })
}

/// 识别常见的密码、令牌和授权文本模式
///
/// @param text 待判断的纯文本
/// @return `true` 表示文本应按敏感内容处理
fn contains_sensitive_marker(text: &str) -> bool {
    let value = text.to_lowercase();
    if [
        "password=",
        "passwd=",
        "passphrase=",
        "token=",
        "secret=",
        "authorization: bearer ",
        "private_key",
    ]
    .iter()
    .any(|marker| value.contains(marker))
    {
        return true;
    }

    SENSITIVE_TOKEN_PREFIXES
        .iter()
        .any(|(prefix, minimum)| contains_prefixed_sensitive_token(&value, prefix, *minimum))
        || contains_sk_sensitive_token(text)
        || contains_aws_access_key(&value)
        || contains_jwt(&value)
        || (value.contains("-----begin ") && value.contains("private key"))
}

/// 判断文本是否包含高置信的 OpenAI 风格 `sk-` 随机密钥
///
/// 除长度和完整边界外，还要求正文同时包含大小写字母与数字并具备足够字符多样性，
/// 避免把较长的 CSS 类名、设计变量或普通连字符标识符误判为密钥
///
/// @param text 保持原始大小写的文本
/// @return 找到高置信 `sk-` 密钥时返回 `true`
fn contains_sk_sensitive_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 3 {
        return false;
    }
    for start in 0..=bytes.len() - 3 {
        if !bytes[start..].starts_with(b"sk-")
            || !is_sensitive_token_boundary(start.checked_sub(1).map(|index| bytes[index]))
        {
            continue;
        }
        let mut end = start + 3;
        while end < bytes.len() && is_sensitive_token_character(bytes[end]) {
            end += 1;
        }
        let body = &bytes[start + 3..end];
        if body.len() >= 20
            && is_sensitive_token_boundary(bytes.get(end).copied())
            && looks_like_random_sk_body(body)
        {
            return true;
        }
    }
    false
}

/// 判断 `sk-` 正文字符串是否具备随机密钥特征
///
/// @param body 去除 `sk-` 前缀后的令牌正文
/// @return 同时具备大小写字母、数字和足够字符多样性时返回 `true`
fn looks_like_random_sk_body(body: &[u8]) -> bool {
    let mut has_upper = false;
    let mut has_lower = false;
    let mut has_digit = false;
    let mut seen = [false; 256];
    let mut distinct = 0usize;
    for byte in body {
        has_upper |= byte.is_ascii_uppercase();
        has_lower |= byte.is_ascii_lowercase();
        has_digit |= byte.is_ascii_digit();
        let index = usize::from(*byte);
        if !seen[index] {
            seen[index] = true;
            distinct += 1;
        }
    }
    has_upper && has_lower && has_digit && distinct >= 8
}

/// 判断文本是否在令牌边界内包含指定前缀的高置信令牌
///
/// @param value 已规范化为小写的文本
/// @param prefix 令牌前缀
/// @param minimum 前缀之后要求的最小字符数
/// @return 找到长度足够且边界完整的令牌时返回 `true`
fn contains_prefixed_sensitive_token(value: &str, prefix: &str, minimum: usize) -> bool {
    let bytes = value.as_bytes();
    let prefix = prefix.as_bytes();
    if prefix.is_empty() || bytes.len() < prefix.len().saturating_add(minimum) {
        return false;
    }
    for start in 0..=bytes.len().saturating_sub(prefix.len()) {
        if !is_sensitive_token_boundary(start.checked_sub(1).map(|index| bytes[index]))
            || !bytes[start..].starts_with(prefix)
        {
            continue;
        }
        let mut end = start + prefix.len();
        while end < bytes.len() && is_sensitive_token_character(bytes[end]) {
            end += 1;
        }
        if end.saturating_sub(start + prefix.len()) >= minimum
            && is_sensitive_token_boundary(bytes.get(end).copied())
        {
            return true;
        }
    }
    false
}

/// 判断文本是否包含常见 AWS access key 标识
///
/// @param value 已规范化为小写的文本
/// @return 找到固定前缀和十六位标识主体时返回 `true`
fn contains_aws_access_key(value: &str) -> bool {
    let bytes = value.as_bytes();
    for start in 0..bytes.len() {
        if !is_sensitive_token_boundary(start.checked_sub(1).map(|index| bytes[index]))
            || !AWS_ACCESS_KEY_PREFIXES
                .iter()
                .any(|prefix| bytes[start..].starts_with(prefix.as_bytes()))
        {
            continue;
        }
        let end = start + 20;
        if end <= bytes.len()
            && bytes[start + 4..end]
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric())
            && is_sensitive_token_boundary(bytes.get(end).copied())
        {
            return true;
        }
    }
    false
}

/// 判断文本是否包含三段式 JWT
///
/// @param value 已规范化为小写的文本
/// @return 找到具有标准头部特征和足够长度的 JWT 时返回 `true`
fn contains_jwt(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut start = 0;
    while start < bytes.len() {
        while start < bytes.len() && !is_jwt_character(bytes[start]) {
            start += 1;
        }
        let candidate_start = start;
        while start < bytes.len() && (is_jwt_character(bytes[start]) || bytes[start] == b'.') {
            start += 1;
        }
        let candidate = &bytes[candidate_start..start];
        if candidate.len() >= 32
            && is_sensitive_token_boundary(candidate_start.checked_sub(1).map(|index| bytes[index]))
            && is_sensitive_token_boundary(bytes.get(start).copied())
        {
            let segments = candidate.split(|byte| *byte == b'.').collect::<Vec<_>>();
            if matches!(segments.as_slice(), [header, payload, signature]
                if header.starts_with(b"eyj")
                    && header.len() >= 10
                    && payload.len() >= 8
                    && signature.len() >= 8)
            {
                return true;
            }
        }
        start = start.saturating_add(1);
    }
    false
}

/// 判断字节是否可以作为高置信令牌的组成部分
///
/// @param byte 待判断字节
/// @return 字母、数字、下划线或连字符时返回 `true`
fn is_sensitive_token_character(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// 判断相邻字节是否构成高置信令牌边界
///
/// @param byte 令牌之外的相邻字节
/// @return 不存在相邻令牌字符时返回 `true`
fn is_sensitive_token_boundary(byte: Option<u8>) -> bool {
    byte.is_none_or(|value| !is_sensitive_token_character(value))
}

/// 判断字节是否可以作为 JWT 的 base64url 内容
///
/// @param byte 待判断字节
/// @return 属于 base64url 字符集时返回 `true`
fn is_jwt_character(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

/// 判断内容表示集合是否包含敏感文本标记
///
/// @param representations 内容表示集合
/// @return 包含敏感标记时返回 `true`
pub(crate) fn contains_sensitive_representation(
    representations: &ClipboardRepresentations,
) -> bool {
    representations
        .iter()
        .any(|representation| match representation {
            ClipboardRepresentation::PlainText(value)
            | ClipboardRepresentation::Uri { uri: value } => contains_sensitive_marker(value),
            ClipboardRepresentation::Html(value) => html_contains_sensitive_marker(value),
            ClipboardRepresentation::RichText { mime_type, data } => {
                rich_text_contains_sensitive(mime_type, data)
            }
            ClipboardRepresentation::File { name, uri, .. } => {
                contains_sensitive_marker(name) || contains_sensitive_marker(uri)
            }
            ClipboardRepresentation::Image { .. } => false,
        })
}

/// 用于应用服务边界测试的 fake 外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub mod fakes {
    use super::*;
    use crate::history::{activity_time, RetentionPolicy};

    /// 可控制响应的历史端口 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    #[derive(Default)]
    pub struct FakeHistory {
        records: Vec<ClipRecord>,
        page: Option<SearchPage>,
        search_error: Option<PortError>,
        capture_error: Option<PortError>,
        delete_error: Option<PortError>,
        restore_deleted_error: Option<PortError>,
        mark_used_error: Option<PortError>,
        retention_cleanup_error: Option<PortError>,
        ignored_source_apps: HashSet<String>,
        representations: std::collections::HashMap<i64, ClipboardRepresentations>,
        retention: RetentionPolicy,
        retention_now_ms: Option<i64>,
        next_id: i64,
        #[cfg(test)]
        search_limits: Arc<Mutex<Vec<u32>>>,
        #[cfg(test)]
        representation_reads: Arc<Mutex<Vec<i64>>>,
    }

    impl FakeHistory {
        /// 创建包含一条记录的历史 fake
        ///
        /// @param record 初始历史记录
        /// @return 历史端口 fake
        pub fn with_record(record: ClipRecord) -> Self {
            let mut history = Self {
                records: vec![record],
                ..Self::default()
            };
            history.sync_next_id();
            history
        }

        /// 创建包含多条记录的历史 fake
        ///
        /// @param records 初始历史记录
        /// @return 历史端口 fake
        pub fn with_records<I>(records: I) -> Self
        where
            I: IntoIterator<Item = ClipRecord>,
        {
            let mut history = Self {
                records: records.into_iter().collect(),
                ..Self::default()
            };
            history.sync_next_id();
            history
        }

        /// 创建包含指定记录与内容表示的历史 fake
        ///
        /// @param entries 历史记录及其内容表示
        /// @return 历史端口 fake
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn with_stored_entries<I>(entries: I) -> Self
        where
            I: IntoIterator<Item = (ClipRecord, ClipboardRepresentations)>,
        {
            let mut history = Self::default();
            for (record, representations) in entries {
                history.representations.insert(record.id, representations);
                history.records.push(record);
            }
            history.sync_next_id();
            history
        }

        /// 创建返回固定搜索页的历史 fake
        ///
        /// @param page 搜索页
        /// @return 历史端口 fake
        pub fn with_page(page: SearchPage) -> Self {
            Self {
                page: Some(page),
                ..Self::default()
            }
        }

        /// 预置初始来源应用忽略规则
        ///
        /// @param apps 原始来源应用标识列表
        /// @return 更新后的历史端口 fake
        pub fn with_ignored_source_apps<I, S>(apps: I) -> Self
        where
            I: IntoIterator<Item = S>,
            S: AsRef<str>,
        {
            let ignored_source_apps = apps
                .into_iter()
                .map(|name| normalize_source_app_name(name.as_ref()))
                .filter(|name| !name.is_empty())
                .collect();
            Self {
                ignored_source_apps,
                ..Self::default()
            }
        }

        /// 按当前保留记录的最大标识同步下一个单调标识
        fn sync_next_id(&mut self) {
            self.next_id = self
                .records
                .iter()
                .map(|record| record.id)
                .max()
                .unwrap_or(0)
                .saturating_add(1)
                .max(1);
        }

        /// 读取搜索分页参数的测试观测句柄
        ///
        /// @return 搜索分页参数记录句柄
        #[cfg(test)]
        pub(crate) fn search_limits(&self) -> Arc<Mutex<Vec<u32>>> {
            Arc::clone(&self.search_limits)
        }

        /// 读取内容表示访问标识的测试观测句柄
        ///
        /// @return 内容表示访问标识记录句柄
        #[cfg(test)]
        pub(crate) fn representation_reads(&self) -> Arc<Mutex<Vec<i64>>> {
            Arc::clone(&self.representation_reads)
        }

        /// 配置搜索失败响应
        ///
        /// @param error 搜索错误
        /// @return 更新后的历史端口 fake
        pub fn failing_search(mut self, error: PortError) -> Self {
            self.search_error = Some(error);
            self
        }

        /// 配置下一次采集失败响应
        ///
        /// @param error 采集失败错误
        /// @return 更新后的历史端口 fake
        pub fn failing_capture(mut self, error: PortError) -> Self {
            self.capture_error = Some(error);
            self
        }

        /// 配置下一次删除失败响应
        ///
        /// @param error 删除失败错误
        /// @return 更新后的历史端口 fake
        pub fn failing_delete(mut self, error: PortError) -> Self {
            self.delete_error = Some(error);
            self
        }

        /// 配置下一次删除恢复失败响应
        ///
        /// @param error 删除恢复失败错误
        /// @return 更新后的历史端口 fake
        pub fn failing_restore_deleted(mut self, error: PortError) -> Self {
            self.restore_deleted_error = Some(error);
            self
        }

        /// 配置选择标记失败响应
        ///
        /// @param error 标记失败错误
        /// @return 更新后的历史端口 fake
        pub fn failing_mark_used(mut self, error: PortError) -> Self {
            self.mark_used_error = Some(error);
            self
        }

        /// 配置保留清理失败响应
        ///
        /// @param error 保留清理错误
        /// @return 更新后的历史端口 fake
        pub fn failing_retention_cleanup(mut self, error: PortError) -> Self {
            self.retention_cleanup_error = Some(error);
            self
        }

        /// 配置与真实存储一致的保留策略
        ///
        /// @param policy 历史保留策略
        /// @return 更新后的历史端口 fake
        pub fn with_retention_policy(mut self, policy: RetentionPolicy) -> Self {
            self.retention = policy;
            self
        }

        /// 配置周期保留清理使用的固定当前时间
        ///
        /// @param now_ms Unix 毫秒时间戳
        /// @return 更新后的历史端口 fake
        pub fn with_retention_now(mut self, now_ms: i64) -> Self {
            self.retention_now_ms = Some(now_ms);
            self
        }

        /// 按数量和年龄清理测试历史，语义与持久化历史保持一致
        ///
        /// @param now_ms 清理基准时间
        /// @return 已删除条目标识列表
        fn cleanup_at(&mut self, now_ms: i64) -> Vec<i64> {
            let cutoff = now_ms.saturating_sub(self.retention.max_age_ms.max(0));
            let mut candidates = self
                .records
                .iter()
                .filter(|record| !record.pinned)
                .cloned()
                .collect::<Vec<_>>();
            candidates.sort_by(|left, right| {
                activity_time(right)
                    .cmp(&activity_time(left))
                    .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
                    .then_with(|| right.id.cmp(&left.id))
            });
            let mut deleted = candidates
                .iter()
                .filter(|record| activity_time(record) < cutoff)
                .map(|record| record.id)
                .collect::<Vec<_>>();
            let remaining = candidates.len().saturating_sub(deleted.len());
            if remaining > self.retention.max_items {
                let extra = remaining - self.retention.max_items;
                let extra_ids = candidates
                    .iter()
                    .filter(|record| !deleted.contains(&record.id))
                    .rev()
                    .take(extra)
                    .map(|record| record.id)
                    .collect::<Vec<_>>();
                deleted.extend(extra_ids);
            }
            if !deleted.is_empty() {
                self.records.retain(|record| !deleted.contains(&record.id));
                for id in &deleted {
                    self.representations.remove(id);
                }
            }
            deleted
        }

        /// 按与持久化历史一致的保留语义执行一次采集并返回淘汰标识
        ///
        /// @param observation 剪切板观察结果
        /// @return 采集结果及本次保留策略实际删除的条目标识
        /// @throws PortError 历史端口配置为失败时返回
        fn capture_observation_outcome(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<CaptureOutcome, PortError> {
            let source_app = normalize_source_app(observation.source_app.clone());
            if observation.sensitive != SensitiveState::Normal
                || contains_sensitive_marker(observation.plain_text())
                || source_app.as_ref().is_some_and(|source| {
                    self.ignored_source_apps
                        .contains(&normalize_source_app_name(&source.process_name))
                })
            {
                return Ok(CaptureOutcome::from_result(CaptureResult::Ignored));
            }
            let incoming_identity =
                crate::history::representations_identity(&observation.representations);
            let existing_id = self.records.iter().find_map(|record| {
                let identity = self
                    .representations
                    .get(&record.id)
                    .map(crate::history::representations_identity)
                    .or_else(|| {
                        record.plain_text.as_ref().map(|text| {
                            crate::history::representations_identity(
                                &ClipboardRepresentations::from_plain_text(text.clone()),
                            )
                        })
                    });
                (identity.as_deref() == Some(incoming_identity.as_str())).then_some(record.id)
            });
            if let Some(record) = self
                .records
                .iter_mut()
                .find(|record| Some(record.id) == existing_id)
            {
                record.created_at_ms = observation.observed_at_ms;
                record.source_app = source_app.clone();
                record.kind = if observation.representations.iter().any(|representation| {
                    matches!(representation, ClipboardRepresentation::Image { .. })
                }) {
                    ClipKind::Image
                } else if observation.representations.iter().any(|representation| {
                    matches!(
                        representation,
                        ClipboardRepresentation::File { .. } | ClipboardRepresentation::Uri { .. }
                    )
                }) {
                    ClipKind::FileUri
                } else if observation.representations.iter().any(|representation| {
                    matches!(
                        representation,
                        ClipboardRepresentation::Html(_) | ClipboardRepresentation::RichText { .. }
                    )
                }) {
                    ClipKind::Html
                } else {
                    ClipKind::Text
                };
                self.representations
                    .insert(record.id, observation.representations.clone());
                let updated = record.clone();
                let evicted_ids = self.cleanup_at(observation.observed_at_ms);
                let result = if evicted_ids.contains(&updated.id) {
                    CaptureResult::Ignored
                } else {
                    CaptureResult::Updated(updated)
                };
                return Ok(CaptureOutcome {
                    result,
                    evicted_ids,
                });
            }
            let previous_next_id = self.next_id;
            let id = self.next_id.max(1);
            self.next_id = id.saturating_add(1);
            let kind = if observation.representations.iter().any(|representation| {
                matches!(representation, ClipboardRepresentation::Image { .. })
            }) {
                ClipKind::Image
            } else if observation.representations.iter().any(|representation| {
                matches!(
                    representation,
                    ClipboardRepresentation::File { .. } | ClipboardRepresentation::Uri { .. }
                )
            }) {
                ClipKind::FileUri
            } else if observation.representations.iter().any(|representation| {
                matches!(
                    representation,
                    ClipboardRepresentation::Html(_) | ClipboardRepresentation::RichText { .. }
                )
            }) {
                ClipKind::Html
            } else {
                ClipKind::Text
            };
            let record = ClipRecord {
                id,
                kind,
                preview: observation.plain_text().to_owned(),
                plain_text: (!observation.plain_text().is_empty())
                    .then(|| observation.plain_text().to_owned()),
                source_app,
                created_at_ms: observation.observed_at_ms,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            };
            self.records.push(record.clone());
            self.representations
                .insert(record.id, observation.representations.clone());
            let evicted_ids = self.cleanup_at(observation.observed_at_ms);
            if evicted_ids.contains(&record.id) {
                self.next_id = previous_next_id;
                return Ok(CaptureOutcome {
                    result: CaptureResult::Ignored,
                    evicted_ids,
                });
            }
            Ok(CaptureOutcome {
                result: CaptureResult::Added(record),
                evicted_ids,
            })
        }
    }

    impl HistoryPort for FakeHistory {
        fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
            #[cfg(test)]
            self.search_limits
                .lock()
                .expect("测试锁不应失败")
                .push(query.limit);
            if let Some(error) = &self.search_error {
                return Err(error.clone());
            }
            if let Some(page) = &self.page {
                return Ok(page.clone());
            }
            let mut records = self
                .records
                .iter()
                .filter(|record| query.kind.is_none_or(|kind| record.kind == kind))
                .filter(|record| query.pinned_filter.matches(record.pinned))
                .cloned()
                .collect::<Vec<_>>();
            records.sort_by_key(|record| std::cmp::Reverse(activity_time(record)));
            let start = query.offset as usize;
            let end = (start + query.limit as usize).min(records.len());
            let items = records.get(start..end).unwrap_or_default().to_vec();
            let next_offset = (end < records.len()).then_some(end as u32);
            Ok(SearchPage {
                total: records.len() as u32,
                items,
                next_offset,
            })
        }

        fn get(&mut self, id: i64) -> Result<Option<ClipRecord>, PortError> {
            Ok(self.records.iter().find(|record| record.id == id).cloned())
        }

        fn toggle_pinned(&mut self, id: i64) -> Result<ClipRecord, PortError> {
            let record = self
                .records
                .iter_mut()
                .find(|record| record.id == id)
                .ok_or_else(|| {
                    PortError::new("clip_not_found", format!("未找到剪切板条目 {id}"))
                })?;
            record.pinned = !record.pinned;
            Ok(record.clone())
        }

        fn delete(&mut self, id: i64) -> Result<DeletedHistorySnapshot, PortError> {
            if let Some(error) = self.delete_error.take() {
                return Err(error);
            }
            let Some(index) = self.records.iter().position(|record| record.id == id) else {
                return Ok(DeletedHistorySnapshot::default());
            };
            let record = self.records.remove(index);
            let representations = self
                .representations
                .remove(&id)
                .or_else(|| {
                    record
                        .plain_text
                        .as_ref()
                        .map(|text| ClipboardRepresentations::from_plain_text(text.clone()))
                })
                .unwrap_or_default();
            Ok(DeletedHistorySnapshot {
                entries: vec![DeletedHistoryEntry {
                    record,
                    representations,
                }],
            })
        }

        fn delete_many(&mut self, ids: &[i64]) -> Result<DeletedHistorySnapshot, PortError> {
            let requested = ids.iter().copied().collect::<HashSet<_>>();
            let mut snapshot = DeletedHistorySnapshot::default();
            let mut remaining = Vec::with_capacity(self.records.len());
            for record in std::mem::take(&mut self.records) {
                if requested.contains(&record.id) {
                    let representations =
                        self.representations
                            .remove(&record.id)
                            .or_else(|| {
                                record.plain_text.as_ref().map(|text| {
                                    ClipboardRepresentations::from_plain_text(text.clone())
                                })
                            })
                            .unwrap_or_default();
                    snapshot.entries.push(DeletedHistoryEntry {
                        record,
                        representations,
                    });
                } else {
                    remaining.push(record);
                }
            }
            self.records = remaining;
            Ok(snapshot)
        }

        fn restore_deleted(
            &mut self,
            snapshot: &DeletedHistorySnapshot,
        ) -> Result<Vec<i64>, PortError> {
            if let Some(error) = self.restore_deleted_error.take() {
                return Err(error);
            }
            let mut restored = Vec::new();
            for entry in &snapshot.entries {
                if entry.record.sensitive != SensitiveState::Normal
                    || self
                        .records
                        .iter()
                        .any(|record| record.id == entry.record.id)
                {
                    continue;
                }
                self.records.push(entry.record.clone());
                if !entry.representations.is_empty() {
                    self.representations
                        .insert(entry.record.id, entry.representations.clone());
                }
                self.next_id = self.next_id.max(entry.record.id.saturating_add(1));
                restored.push(entry.record.id);
            }
            self.records.sort_by_key(|record| record.id);
            Ok(restored)
        }

        fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
            let ids: Vec<i64> = self
                .records
                .iter()
                .filter(|record| !record.pinned)
                .map(|record| record.id)
                .collect();
            self.records.retain(|record| record.pinned);
            for id in &ids {
                self.representations.remove(id);
            }
            Ok(ids)
        }

        fn clear_all(&mut self) -> Result<Vec<i64>, PortError> {
            let ids = self.records.iter().map(|record| record.id).collect();
            self.records.clear();
            self.representations.clear();
            Ok(ids)
        }

        fn retention_cleanup(&mut self) -> Result<Vec<i64>, PortError> {
            if let Some(error) = &self.retention_cleanup_error {
                return Err(error.clone());
            }
            let now_ms = self.retention_now_ms.unwrap_or_else(|| {
                self.records
                    .iter()
                    .map(activity_time)
                    .max()
                    .unwrap_or_default()
            });
            Ok(self.cleanup_at(now_ms))
        }

        fn capture(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<CaptureResult, PortError> {
            self.capture_observation_outcome(observation)
                .map(|outcome| outcome.result)
        }

        fn capture_with_representations(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<CaptureResult, PortError> {
            self.capture_observation_outcome(observation)
                .map(|outcome| outcome.result)
        }

        fn capture_outcome(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<CaptureOutcome, PortError> {
            self.capture_observation_outcome(observation)
        }

        fn capture_with_representations_outcome(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<CaptureOutcome, PortError> {
            self.capture_observation_outcome(observation)
        }

        fn capture_with_representations_prevalidated(
            &mut self,
            observation: &ClipboardObservation,
            _incoming_digest: u128,
        ) -> Result<CaptureResult, PortError> {
            self.capture_observation_outcome(observation)
                .map(|outcome| outcome.result)
        }

        fn capture_with_representations_prevalidated_outcome(
            &mut self,
            observation: &ClipboardObservation,
            _incoming_digest: u128,
        ) -> Result<CaptureOutcome, PortError> {
            if let Some(error) = self.capture_error.take() {
                return Err(error);
            }
            self.capture_observation_outcome(observation)
        }

        fn representations(
            &mut self,
            id: i64,
        ) -> Result<Option<ClipboardRepresentations>, PortError> {
            #[cfg(test)]
            self.representation_reads
                .lock()
                .expect("测试锁不应失败")
                .push(id);
            Ok(self.representations.get(&id).cloned().or_else(|| {
                self.records
                    .iter()
                    .find(|record| record.id == id)
                    .and_then(|record| {
                        record
                            .plain_text
                            .as_ref()
                            .map(|text| ClipboardRepresentations::from_plain_text(text.clone()))
                    })
            }))
        }

        fn ignored_source_apps(&mut self) -> Result<Vec<String>, PortError> {
            Ok(self.ignored_source_apps.iter().cloned().collect())
        }

        fn mark_used(&mut self, id: i64) -> Result<(), PortError> {
            if let Some(error) = &self.mark_used_error {
                return Err(error.clone());
            }
            let record = self
                .records
                .iter_mut()
                .find(|record| record.id == id)
                .ok_or_else(|| {
                    PortError::new("clip_not_found", format!("未找到剪切板条目 {id}"))
                })?;
            record.last_used_at_ms = Some(record.created_at_ms.saturating_add(1));
            Ok(())
        }

        fn set_source_app_ignored(
            &mut self,
            process_name: &str,
            ignored: bool,
        ) -> Result<(), PortError> {
            let process_name = normalize_source_app_name(process_name);
            if ignored {
                self.ignored_source_apps.insert(process_name);
            } else {
                self.ignored_source_apps.remove(&process_name);
            }
            Ok(())
        }
    }

    /// 可控制写回响应的系统剪切板 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    pub struct FakeClipboard {
        /// 下一次写回的响应
        pub next_result: Result<(), PortError>,
        /// 已写回的条目标识和模式
        pub writes: Vec<(i64, PasteMode)>,
    }

    impl Default for FakeClipboard {
        fn default() -> Self {
            Self {
                next_result: Ok(()),
                writes: Vec::new(),
            }
        }
    }

    impl ClipboardPort for FakeClipboard {
        fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
            let result = self.next_result.clone();
            if result.is_ok() {
                self.writes.push((record.id, mode));
            }
            result
        }
    }

    /// 可控制窗口恢复响应的 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    pub struct FakeForeground {
        /// 下一次捕获的响应
        pub capture_result: Result<(), PortError>,
        /// 下一次恢复的响应
        pub next_result: Result<(), PortError>,
        /// 捕获调用次数
        pub capture_calls: usize,
        /// 恢复调用次数
        pub restore_calls: usize,
    }

    impl Default for FakeForeground {
        fn default() -> Self {
            Self {
                capture_result: Ok(()),
                next_result: Ok(()),
                capture_calls: 0,
                restore_calls: 0,
            }
        }
    }

    impl ForegroundWindowPort for FakeForeground {
        fn capture_current(&mut self) -> Result<(), PortError> {
            self.capture_calls += 1;
            self.capture_result.clone()
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            self.restore_calls += 1;
            self.next_result.clone()
        }
    }

    /// 异步前台窗口 fake 的共享状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    struct DeferredForegroundState {
        /// 模拟的当前前台应用标识
        current_target: String,
        /// 最近一次捕获保存的目标
        captured_target: Option<String>,
        /// 已提交但尚未确认激活的目标
        pending_target: Option<String>,
        /// 目标是否已进入激活状态
        active: bool,
        /// 下一次轮询预置的错误
        next_poll_error: Option<PortError>,
        /// 下一次顶层驱动预置的错误
        next_drive_error: Option<PortError>,
        /// 捕获调用次数
        capture_calls: usize,
        /// 开始恢复调用次数
        begin_calls: usize,
        /// 顶层驱动主循环调用次数
        drive_calls: usize,
        /// 取消挂起恢复调用次数
        cancel_calls: usize,
    }

    /// 跨事件循环回合确定性推进的异步前台窗口 fake
    ///
    /// 开始恢复只提交挂起目标并返回 `Pending`，宿主在顶层驱动主循环后目标才进入激活状态；
    /// 供宿主集成测试验证驱动与轮询分置不同回合的行为
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[derive(Clone)]
    pub struct FakeDeferredForeground {
        /// 与宿主测试共享的端口状态
        state: Arc<Mutex<DeferredForegroundState>>,
    }

    impl FakeDeferredForeground {
        /// 创建以指定目标为当前前台应用的异步端口
        ///
        /// @param target 当前前台应用标识
        /// @return 异步前台窗口 fake
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn new(target: impl Into<String>) -> Self {
            Self {
                state: Arc::new(Mutex::new(DeferredForegroundState {
                    current_target: target.into(),
                    captured_target: None,
                    pending_target: None,
                    active: false,
                    next_poll_error: None,
                    next_drive_error: None,
                    capture_calls: 0,
                    begin_calls: 0,
                    drive_calls: 0,
                    cancel_calls: 0,
                })),
            }
        }

        /// 切换下一次捕获看到的当前前台目标
        ///
        /// @param target 新的当前前台目标
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn set_current_target(&self, target: impl Into<String>) {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .current_target = target.into();
        }

        /// 预置下一次轮询返回的恢复错误
        ///
        /// @param error 下一次轮询返回的端口错误
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn fail_next_poll(&self, error: PortError) {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .next_poll_error = Some(error);
        }

        /// 预置下一次顶层驱动返回的错误
        ///
        /// @param error 下一次驱动返回的端口错误
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn fail_next_drive(&self, error: PortError) {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .next_drive_error = Some(error);
        }

        /// 读取端口内部仍挂起的目标
        ///
        /// @return 仍挂起的目标；没有时返回 `None`
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn pending_target(&self) -> Option<String> {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .pending_target
                .clone()
        }

        /// 读取捕获调用次数
        ///
        /// @return 捕获调用次数
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn capture_calls(&self) -> usize {
            self.state.lock().expect("测试状态锁不应失败").capture_calls
        }

        /// 读取开始恢复调用次数
        ///
        /// @return 开始恢复调用次数
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn begin_calls(&self) -> usize {
            self.state.lock().expect("测试状态锁不应失败").begin_calls
        }

        /// 读取顶层驱动主循环调用次数
        ///
        /// @return 驱动调用次数
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn drive_calls(&self) -> usize {
            self.state.lock().expect("测试状态锁不应失败").drive_calls
        }

        /// 读取取消挂起恢复调用次数
        ///
        /// @return 取消调用次数
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        pub fn cancel_calls(&self) -> usize {
            self.state.lock().expect("测试状态锁不应失败").cancel_calls
        }
    }

    impl ForegroundWindowPort for FakeDeferredForeground {
        fn remember_current(&mut self) -> Result<(), PortError> {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            state.capture_calls += 1;
            state.captured_target = Some(state.current_target.clone());
            state.pending_target = None;
            state.active = false;
            Ok(())
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            self.begin_restore_previous()?;
            match self.poll_restore_previous()? {
                ForegroundRestoreProgress::Completed => Ok(()),
                ForegroundRestoreProgress::Pending => Err(PortError::new(
                    "foreground_restore_failed",
                    "原前台应用尚未激活",
                )),
            }
        }

        fn begin_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            state.begin_calls += 1;
            let target = state.captured_target.clone().ok_or_else(|| {
                PortError::new("foreground_restore_failed", "没有可恢复的前台目标")
            })?;
            state.pending_target = Some(target);
            state.active = false;
            Ok(ForegroundRestoreProgress::Pending)
        }

        fn poll_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            if let Some(error) = state.next_poll_error.take() {
                state.pending_target = None;
                return Err(error);
            }
            if state.pending_target.is_none() {
                return Ok(ForegroundRestoreProgress::Completed);
            }
            if state.active {
                state.pending_target = None;
                return Ok(ForegroundRestoreProgress::Completed);
            }
            Ok(ForegroundRestoreProgress::Pending)
        }

        fn restore_driver(&self) -> Option<ForegroundRestoreDriver> {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .pending_target
                .as_ref()?;
            let state = Arc::clone(&self.state);
            Some(ForegroundRestoreDriver::new(move || {
                let mut state = state.lock().expect("测试状态锁不应失败");
                state.drive_calls += 1;
                if let Some(error) = state.next_drive_error.take() {
                    return Err(error);
                }
                state.active = true;
                Ok(())
            }))
        }

        fn cancel_restore_previous(&mut self) {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            state.cancel_calls += 1;
            state.pending_target = None;
            state.active = false;
        }
    }

    /// 可控制自动粘贴响应的 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    pub struct FakeAutoPaste {
        /// 下一次粘贴的响应
        pub next_result: Result<(), PortError>,
        /// 粘贴调用次数
        pub paste_calls: usize,
    }

    impl Default for FakeAutoPaste {
        fn default() -> Self {
            Self {
                next_result: Ok(()),
                paste_calls: 0,
            }
        }
    }

    impl FakeAutoPaste {
        /// 创建一个失败的自动粘贴 fake
        ///
        /// @param code 稳定错误代码
        /// @param message 错误说明
        /// @return 自动粘贴端口 fake
        pub fn failing(code: impl Into<String>, message: impl Into<String>) -> Self {
            Self {
                next_result: Err(PortError::new(code, message)),
                ..Self::default()
            }
        }
    }

    impl AutoPastePort for FakeAutoPaste {
        fn paste(&mut self) -> Result<(), PortError> {
            self.paste_calls += 1;
            self.next_result.clone()
        }
    }

    /// 可控制平台能力快照的 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    pub struct FakeCapabilities {
        /// 平台能力快照
        pub state: PlatformCapabilities,
    }

    impl FakeCapabilities {
        /// 创建所有能力可用的 fake
        ///
        /// @return 平台能力端口 fake
        pub fn available() -> Self {
            Self {
                state: PlatformCapabilities::available(),
            }
        }

        /// 创建带有单项降级状态的 fake
        ///
        /// @param capability 要标记为不可用的能力名称
        /// @param reason 能力不可用原因
        /// @return 平台能力端口 fake
        pub fn degraded(capability: &str, reason: CapabilityUnavailableReason) -> Self {
            let mut state = PlatformCapabilities::available();
            let value = CapabilityStatus::Unavailable { reason };
            match capability {
                "clipboard" => state.clipboard = value,
                "global_hotkey" => state.global_hotkey = value,
                "auto_paste" => state.auto_paste = value,
                "foreground_window" => state.foreground_window = value,
                _ => {}
            }
            Self { state }
        }
    }

    impl CapabilitiesPort for FakeCapabilities {
        fn snapshot(&self) -> PlatformCapabilities {
            self.state.clone()
        }
    }

    /// 记录脱敏诊断事件的 fake 端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Default)]
    pub struct FakeDiagnostics {
        /// 已收到的诊断事件
        pub events: std::sync::Arc<std::sync::Mutex<Vec<DiagnosticEvent>>>,
    }

    impl DiagnosticsPort for FakeDiagnostics {
        fn record(&mut self, event: DiagnosticEvent) {
            self.events.lock().expect("测试锁不应失败").push(event);
        }
    }

    /// 记录用户通知的 fake 端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Default)]
    pub struct FakeNotifications {
        /// 已收到的用户通知
        pub notifications: std::sync::Arc<std::sync::Mutex<Vec<Notification>>>,
    }

    impl NotificationsPort for FakeNotifications {
        fn notify(&mut self, notification: Notification) {
            self.notifications
                .lock()
                .expect("测试锁不应失败")
                .push(notification);
        }
    }

    /// 记录缩略图生成调用的 fake 端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Default)]
    pub struct FakeThumbnail {
        /// 已收到的观察结果
        pub observations: std::sync::Arc<std::sync::Mutex<Vec<ClipboardObservation>>>,
        /// 调度时可选的稳定错误
        pub schedule_error: Option<PortError>,
    }

    impl ThumbnailPort for FakeThumbnail {
        fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
            self.observations
                .lock()
                .expect("测试锁不应失败")
                .push(observation.clone());
            Ok(())
        }

        fn schedule(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
            if let Some(error) = self.schedule_error.take() {
                return Err(error);
            }
            self.generate(observation)
        }
    }

    /// 记录快捷键注册请求的 fake 端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone)]
    pub struct FakeGlobalHotkey {
        /// 已收到的快捷键注册请求
        pub registrations: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        /// 下一次注册响应
        pub next_result: Result<(), PortError>,
        /// 按顺序消费的注册响应，优先于默认响应
        pub queued_results:
            std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<Result<(), PortError>>>>,
        /// 已收到的注销请求数量
        pub unregisters: std::sync::Arc<std::sync::Mutex<usize>>,
    }

    impl Default for FakeGlobalHotkey {
        fn default() -> Self {
            Self {
                registrations: Default::default(),
                next_result: Ok(()),
                queued_results: Default::default(),
                unregisters: Default::default(),
            }
        }
    }

    impl FakeGlobalHotkey {
        /// 按顺序配置注册响应
        ///
        /// 队列耗尽后回退到 `next_result`，便于覆盖注册失败后恢复旧快捷键的路径
        ///
        /// @param results 注册响应序列
        /// @return 更新后的快捷键端口 fake
        pub fn queue_registration_results<I>(self, results: I) -> Self
        where
            I: IntoIterator<Item = Result<(), PortError>>,
        {
            self.queued_results
                .lock()
                .expect("测试锁不应失败")
                .extend(results);
            self
        }
    }

    impl GlobalHotkeyPort for FakeGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            self.registrations
                .lock()
                .expect("测试锁不应失败")
                .push(shortcut.into());
            self.queued_results
                .lock()
                .expect("测试锁不应失败")
                .pop_front()
                .unwrap_or_else(|| self.next_result.clone())
        }

        fn unregister(&mut self) -> Result<(), PortError> {
            *self.unregisters.lock().expect("测试锁不应失败") += 1;
            Ok(())
        }
    }

    /// 可控制变化序列和写回结果的 fake Windows 平台端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct FakeWindowsClipboard {
        /// 待消费的剪切板变化
        pub changes:
            std::collections::VecDeque<Result<crate::windows::WindowsClipboardSnapshot, PortError>>,
        /// 已写回的纯文本内容
        pub writes: Vec<String>,
        /// 下一次写回的响应
        pub write_result: Result<(), PortError>,
    }

    impl Default for FakeWindowsClipboard {
        fn default() -> Self {
            Self {
                changes: std::collections::VecDeque::new(),
                writes: Vec::new(),
                write_result: Ok(()),
            }
        }
    }

    impl FakeWindowsClipboard {
        /// 添加一条待消费的剪切板变化
        ///
        /// @param snapshot Windows 剪切板快照
        /// @return 更新后的 fake
        pub fn push_change(mut self, snapshot: crate::windows::WindowsClipboardSnapshot) -> Self {
            self.changes.push_back(Ok(snapshot));
            self
        }

        /// 配置下一次变化读取失败
        ///
        /// @param error 平台错误
        /// @return 更新后的 fake
        pub fn push_error(mut self, error: PortError) -> Self {
            self.changes.push_back(Err(error));
            self
        }
    }

    impl crate::windows::WindowsClipboardApi for FakeWindowsClipboard {
        fn next_change(&mut self) -> Result<crate::windows::WindowsClipboardSnapshot, PortError> {
            self.changes
                .pop_front()
                .unwrap_or_else(|| Err(PortError::new("clipboard_idle", "没有待消费的剪切板变化")))
        }

        fn write_text(&mut self, text: &str) -> Result<(), PortError> {
            if self.write_result.is_ok() {
                self.writes.push(text.into());
            }
            self.write_result.clone()
        }
    }

    /// 可控制变化序列和写回结果的 fake macOS 平台端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct FakeMacClipboard {
        /// 待消费的剪切板变化
        pub changes:
            std::collections::VecDeque<Result<crate::macos::MacClipboardSnapshot, PortError>>,
        /// 已写回的纯文本内容
        pub writes: Vec<String>,
        /// 下一次写回的响应
        pub write_result: Result<(), PortError>,
        /// 平台能力状态
        pub capabilities: crate::macos::MacClipboardCapabilities,
    }

    impl Default for FakeMacClipboard {
        fn default() -> Self {
            Self {
                changes: std::collections::VecDeque::new(),
                writes: Vec::new(),
                write_result: Ok(()),
                capabilities: crate::macos::MacClipboardCapabilities::available(),
            }
        }
    }

    impl FakeMacClipboard {
        /// 添加一条待消费的剪切板变化
        ///
        /// @param snapshot macOS 剪切板快照
        /// @return 更新后的 fake
        pub fn push_change(mut self, snapshot: crate::macos::MacClipboardSnapshot) -> Self {
            self.changes.push_back(Ok(snapshot));
            self
        }

        /// 配置下一次变化读取失败
        ///
        /// @param error 平台错误
        /// @return 更新后的 fake
        pub fn push_error(mut self, error: PortError) -> Self {
            self.changes.push_back(Err(error));
            self
        }
    }

    impl crate::macos::MacClipboardApi for FakeMacClipboard {
        fn next_change(&mut self) -> Result<crate::macos::MacClipboardSnapshot, PortError> {
            self.changes
                .pop_front()
                .unwrap_or_else(|| Err(PortError::new("clipboard_idle", "没有待消费的剪切板变化")))
        }

        fn write_text(&mut self, text: &str) -> Result<(), PortError> {
            if self.write_result.is_ok() {
                self.writes.push(text.into());
            }
            self.write_result.clone()
        }

        fn capabilities(&self) -> crate::macos::MacClipboardCapabilities {
            self.capabilities.clone()
        }
    }

    /// 可控制变化序列和写回结果的 fake Linux X11 平台端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct FakeX11Clipboard {
        /// 待消费的 X11 剪切板变化
        pub changes:
            std::collections::VecDeque<Result<crate::x11::X11ClipboardSnapshot, PortError>>,
        /// 已写回的纯文本内容
        pub writes: Vec<String>,
        /// 下一次写回的响应
        pub write_result: Result<(), PortError>,
    }

    impl Default for FakeX11Clipboard {
        fn default() -> Self {
            Self {
                changes: std::collections::VecDeque::new(),
                writes: Vec::new(),
                write_result: Ok(()),
            }
        }
    }

    impl FakeX11Clipboard {
        /// 添加一条待消费的 X11 剪切板变化
        ///
        /// @param snapshot X11 剪切板快照
        /// @return 更新后的 fake
        pub fn push_change(mut self, snapshot: crate::x11::X11ClipboardSnapshot) -> Self {
            self.changes.push_back(Ok(snapshot));
            self
        }

        /// 配置下一次 X11 变化读取失败
        ///
        /// @param error 平台错误
        /// @return 更新后的 fake
        pub fn push_error(mut self, error: PortError) -> Self {
            self.changes.push_back(Err(error));
            self
        }
    }

    impl crate::x11::X11ClipboardApi for FakeX11Clipboard {
        fn next_change(&mut self) -> Result<crate::x11::X11ClipboardSnapshot, PortError> {
            self.changes
                .pop_front()
                .unwrap_or_else(|| Err(PortError::new("clipboard_idle", "没有待消费的剪切板变化")))
        }

        fn write_text(&mut self, text: &str) -> Result<(), PortError> {
            if self.write_result.is_ok() {
                self.writes.push(text.into());
            }
            self.write_result.clone()
        }
    }
}

/// 捕获与历史存储单线程 actor
pub mod capture_actor;
/// 串行剪切板 I/O worker
pub mod clipboard_worker;
/// 独立自动粘贴效果线程
pub mod effect_worker;
/// 本地历史存储实现
pub mod history;
/// 共享历史与策略状态核心
pub mod history_core;
/// 轻量系统命令剪切板调用边界
pub(crate) mod native_command;
pub mod wayland;

/// Windows 文本剪切板平台边界
pub mod windows;

/// macOS 文本剪切板平台边界
pub mod macos;
#[cfg(target_os = "macos")]
/// macOS pasteboard helper 协议与监督边界
pub mod macos_helper;
/// 版本化应用设置持久化
pub mod settings;
/// 在线更新核心契约、策略与状态机
pub mod update;
/// 跨平台 GitHub Releases 下载与原子替换重启适配器
pub mod update_platform;
/// Linux X11 文本剪切板平台边界
pub mod x11;

#[cfg(feature = "native-hotkey")]
pub mod native_hotkey;

#[cfg(test)]
mod tests {
    use super::fakes::{
        FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeDiagnostics, FakeForeground,
        FakeGlobalHotkey, FakeHistory, FakeMacClipboard, FakeNotifications, FakeThumbnail,
        FakeWindowsClipboard, FakeX11Clipboard,
    };
    use super::*;
    use crate::history::PersistentHistory;
    use crate::macos::{MacClipboardSnapshot, MacTextCapture, MacTextClipboardAdapter};
    use crate::windows::{
        WindowsClipboardSnapshot, WindowsTextCapture, WindowsTextClipboardAdapter,
    };
    use crate::x11::{
        X11Capabilities, X11CapabilityTier, X11ClipboardSnapshot, X11SourceAppStatus,
        X11TextCapture, X11TextClipboardAdapter,
    };
    use image::GenericImageView;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};

    static TEST_HISTORY_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// 正常观察结果不得为纯文本和表示集合各保存一份正文
    #[test]
    fn clipboard_observation_shares_plain_text_without_duplicate_storage() {
        let text = "shared-plain-text-".repeat(64);
        let observation = ClipboardObservation::new(text.clone(), None, 1);

        assert_eq!(observation.plain_text(), text);
        assert_eq!(
            observation.plain_text().as_ptr(),
            observation
                .representations
                .plain_text()
                .expect("表示集合应保留纯文本")
                .as_ptr(),
            "按需读取必须直接借用表示集合中的正文"
        );

        let cloned = observation.clone();
        assert!(
            observation
                .representations
                .shares_storage_with(&cloned.representations),
            "克隆观察对象不得复制完整表示内容"
        );
    }

    /// 为历史恢复测试提供固定时间的时钟
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    struct FixedHistoryClock(i64);

    impl crate::history::HistoryClock for FixedHistoryClock {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    /// 生成体积可控且带稳定缓存键的测试缩略图产物
    ///
    /// @param observation 剪切板观察结果
    /// @return 图片观察结果对应的伪缩略图产物
    fn fake_thumbnail_generator(observation: &ClipboardObservation) -> Option<ThumbnailArtifact> {
        let key = ThumbnailCache::key(observation)?;
        Some(ThumbnailArtifact {
            mime_type: "image/png".into(),
            data: key.into_bytes(),
            width: 32,
            height: 32,
        })
    }

    /// 创建用于缩略图缓存测试的图片观察结果
    ///
    /// @param data 图片表示的原始字节
    /// @param observed_at_ms 观察时间戳
    /// @return 仅包含图片表示的观察结果
    fn test_image_observation(data: Vec<u8>, observed_at_ms: i64) -> ClipboardObservation {
        ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data,
            }]),
            None,
            observed_at_ms,
        )
    }

    /// 可观测且可控制恢复调度结果的测试缩略图端口
    ///
    /// 用于在不启动真实 worker 的情况下验证预算退避、关闭和失败降级路径
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-28
    #[derive(Clone)]
    struct ControlledThumbnail {
        capacity: Arc<Mutex<ThumbnailRecoveryCapacity>>,
        capacity_limits: Arc<Mutex<Option<(usize, usize)>>>,
        outcome: Arc<Mutex<ThumbnailScheduleOutcome>>,
        failure: Arc<Mutex<Option<PortError>>>,
        attempts: Arc<Mutex<Vec<ClipboardObservation>>>,
        scheduled: Arc<Mutex<Vec<ClipboardObservation>>>,
        invalidated: Arc<Mutex<Vec<String>>>,
    }

    impl ControlledThumbnail {
        /// 创建使用无限恢复容量和成功调度结果的测试端口
        ///
        /// @return 使用默认恢复行为的测试缩略图端口
        fn new() -> Self {
            Self {
                capacity: Arc::new(Mutex::new(ThumbnailRecoveryCapacity::Open {
                    remaining_entries: usize::MAX,
                    remaining_bytes: usize::MAX,
                })),
                capacity_limits: Arc::new(Mutex::new(None)),
                outcome: Arc::new(Mutex::new(ThumbnailScheduleOutcome::Scheduled)),
                failure: Arc::new(Mutex::new(None)),
                attempts: Arc::new(Mutex::new(Vec::new())),
                scheduled: Arc::new(Mutex::new(Vec::new())),
                invalidated: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// 设置恢复队列当前报告的容量快照
        ///
        /// @param capacity 恢复队列的新容量快照
        fn set_capacity(&self, capacity: ThumbnailRecoveryCapacity) {
            *self.capacity.lock().expect("测试锁不应失败") = capacity;
        }

        /// 设置恢复队列的固定总容量上限
        ///
        /// @param limits 总条目数与总字节数；未知时为 `None`
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn set_capacity_limits(&self, limits: Option<(usize, usize)>) {
            *self.capacity_limits.lock().expect("测试锁不应失败") = limits;
        }

        /// 设置恢复调度的返回结果
        ///
        /// @param outcome 后续恢复调度返回的结果
        fn set_outcome(&self, outcome: ThumbnailScheduleOutcome) {
            *self.outcome.lock().expect("测试锁不应失败") = outcome;
        }

        /// 设置恢复调度返回的真实错误
        ///
        /// @param failure 后续恢复调度返回的错误，`None` 表示成功
        fn set_failure(&self, failure: Option<PortError>) {
            *self.failure.lock().expect("测试锁不应失败") = failure;
        }
    }

    impl ThumbnailPort for ControlledThumbnail {
        fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
            self.scheduled
                .lock()
                .expect("测试锁不应失败")
                .push(observation.clone());
            Ok(())
        }

        fn try_schedule_recovery(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<ThumbnailScheduleOutcome, PortError> {
            self.attempts
                .lock()
                .expect("测试锁不应失败")
                .push(observation.clone());
            if let Some(error) = self.failure.lock().expect("测试锁不应失败").clone() {
                return Err(error);
            }
            let outcome = *self.outcome.lock().expect("测试锁不应失败");
            if outcome == ThumbnailScheduleOutcome::Scheduled {
                self.scheduled
                    .lock()
                    .expect("测试锁不应失败")
                    .push(observation.clone());
            }
            Ok(outcome)
        }

        fn recovery_capacity(&self) -> ThumbnailRecoveryCapacity {
            *self.capacity.lock().expect("测试锁不应失败")
        }

        fn recovery_capacity_limits(&self) -> Option<(usize, usize)> {
            *self.capacity_limits.lock().expect("测试锁不应失败")
        }

        fn invalidate(&mut self, key: &str) {
            self.invalidated
                .lock()
                .expect("测试锁不应失败")
                .push(key.to_owned());
        }
    }

    /// 记录剪切板写回的测试端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    struct RecordingClipboard {
        writes: Arc<Mutex<Vec<(i64, PasteMode)>>>,
    }

    /// 记录多表示写回内容的测试端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    struct RecordingRepresentationsClipboard {
        /// 已写回的表示集合
        representations: Arc<Mutex<Vec<ClipboardRepresentations>>>,
    }

    impl ClipboardPort for RecordingRepresentationsClipboard {
        fn write(&mut self, _record: &ClipRecord, _mode: PasteMode) -> Result<(), PortError> {
            Ok(())
        }

        fn write_representations(
            &mut self,
            _record: &ClipRecord,
            representations: &ClipboardRepresentations,
            _mode: PasteMode,
        ) -> Result<(), PortError> {
            self.representations
                .lock()
                .expect("测试锁不应失败")
                .push(representations.clone());
            Ok(())
        }
    }

    impl ClipboardPort for RecordingClipboard {
        fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
            self.writes
                .lock()
                .expect("测试锁不应失败")
                .push((record.id, mode));
            Ok(())
        }
    }

    /// 记录快速选择器打开时前台窗口捕获调用的测试端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    struct RecordingForeground {
        captures: Arc<Mutex<usize>>,
        restores: Arc<Mutex<usize>>,
        restore_result: Result<(), PortError>,
    }

    impl ForegroundWindowPort for RecordingForeground {
        fn capture_current(&mut self) -> Result<(), PortError> {
            *self.captures.lock().expect("测试锁不应失败") += 1;
            Ok(())
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            *self.restores.lock().expect("测试锁不应失败") += 1;
            self.restore_result.clone()
        }
    }

    /// 跨回合异步前台恢复端口共享状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    struct ScriptedForegroundState {
        /// 下一次捕获时应记录的当前前台目标
        current_target: String,
        /// 最近一次捕获保存的目标
        captured_target: Option<String>,
        /// 当前等待后续回合完成的目标
        pending_target: Option<String>,
        /// 每次轮询预置的返回结果
        poll_results: VecDeque<Result<ForegroundRestoreProgress, PortError>>,
        /// 捕获调用次数
        capture_calls: usize,
        /// 每次启动恢复时使用的目标
        begin_targets: Vec<String>,
        /// 每次轮询观察的目标
        poll_targets: Vec<String>,
        /// 驱动顶层主循环次数
        drive_calls: usize,
        /// 取消挂起恢复次数
        cancel_calls: usize,
        /// 下一次驱动顶层主循环返回的错误
        drive_error: Option<PortError>,
        /// 驱动时是否模拟系统完成激活
        activate_on_drive: bool,
        /// 模拟的目标激活状态
        active: bool,
    }

    /// 可确定性推进跨回合激活的异步前台端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[derive(Clone)]
    struct ScriptedAsyncForeground {
        /// 与测试共享的端口状态
        state: Arc<Mutex<ScriptedForegroundState>>,
    }

    impl ScriptedAsyncForeground {
        /// 创建以指定目标为当前前台的异步端口
        ///
        /// @param target 当前前台目标标识
        /// @return 异步前台端口及其共享状态
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn new(target: impl Into<String>) -> Self {
            Self {
                state: Arc::new(Mutex::new(ScriptedForegroundState {
                    current_target: target.into(),
                    captured_target: None,
                    pending_target: None,
                    poll_results: VecDeque::new(),
                    capture_calls: 0,
                    begin_targets: Vec::new(),
                    poll_targets: Vec::new(),
                    drive_calls: 0,
                    cancel_calls: 0,
                    drive_error: None,
                    activate_on_drive: false,
                    active: false,
                })),
            }
        }

        /// 切换下一次捕获看到的当前前台目标
        ///
        /// @param target 新的当前前台目标
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn set_current_target(&self, target: impl Into<String>) {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .current_target = target.into();
        }

        /// 预置一次轮询结果
        ///
        /// @param result 下一次轮询返回的结果
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn push_poll(&self, result: Result<ForegroundRestoreProgress, PortError>) {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .poll_results
                .push_back(result);
        }

        /// 设置下一次驱动主循环返回的错误
        ///
        /// @param error 驱动失败错误
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn set_drive_error(&self, error: PortError) {
            self.state.lock().expect("测试状态锁不应失败").drive_error = Some(error);
        }

        /// 设置驱动主循环时自动模拟目标激活
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn activate_on_drive(&self) {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .activate_on_drive = true;
        }

        /// 读取每次启动恢复时使用的目标序列
        ///
        /// @return 启动恢复目标序列
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn begin_targets(&self) -> Vec<String> {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .begin_targets
                .clone()
        }

        /// 读取每次轮询时观察的目标序列
        ///
        /// @return 轮询目标序列
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn poll_targets(&self) -> Vec<String> {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .poll_targets
                .clone()
        }

        /// 读取当前端口内部仍挂起的目标
        ///
        /// @return 挂起目标；没有时返回 `None`
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn pending_target(&self) -> Option<String> {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .pending_target
                .clone()
        }

        /// 读取捕获调用次数
        ///
        /// @return 捕获调用次数
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn capture_calls(&self) -> usize {
            self.state.lock().expect("测试状态锁不应失败").capture_calls
        }

        /// 读取顶层主循环驱动次数
        ///
        /// @return 驱动调用次数
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn drive_calls(&self) -> usize {
            self.state.lock().expect("测试状态锁不应失败").drive_calls
        }

        /// 读取取消挂起恢复次数
        ///
        /// @return 取消调用次数
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn cancel_calls(&self) -> usize {
            self.state.lock().expect("测试状态锁不应失败").cancel_calls
        }
    }

    impl ForegroundWindowPort for ScriptedAsyncForeground {
        fn remember_current(&mut self) -> Result<(), PortError> {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            state.capture_calls += 1;
            state.captured_target = Some(state.current_target.clone());
            state.pending_target = None;
            state.poll_results.clear();
            state.active = false;
            Ok(())
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            self.begin_restore_previous().map(|_| ())
        }

        fn begin_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            state.pending_target = state.captured_target.clone();
            let target = state.pending_target.clone().ok_or_else(|| {
                PortError::new("foreground_restore_failed", "没有可恢复的测试前台目标")
            })?;
            state.begin_targets.push(target);
            Ok(ForegroundRestoreProgress::Pending)
        }

        fn poll_restore_previous(&mut self) -> Result<ForegroundRestoreProgress, PortError> {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            let Some(target) = state.pending_target.clone() else {
                return Ok(ForegroundRestoreProgress::Completed);
            };
            state.poll_targets.push(target);
            let result = state.poll_results.pop_front().unwrap_or(if state.active {
                Ok(ForegroundRestoreProgress::Completed)
            } else {
                Ok(ForegroundRestoreProgress::Pending)
            });
            if !matches!(result, Ok(ForegroundRestoreProgress::Pending)) {
                state.pending_target = None;
            }
            result
        }

        fn restore_driver(&self) -> Option<ForegroundRestoreDriver> {
            self.state
                .lock()
                .expect("测试状态锁不应失败")
                .pending_target
                .as_ref()?;
            let state = Arc::clone(&self.state);
            Some(ForegroundRestoreDriver::new(move || {
                let mut state = state.lock().expect("测试状态锁不应失败");
                state.drive_calls += 1;
                if let Some(error) = state.drive_error.take() {
                    return Err(error);
                }
                if state.activate_on_drive {
                    state.active = true;
                }
                Ok(())
            }))
        }

        fn cancel_restore_previous(&mut self) {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            state.cancel_calls += 1;
            state.pending_target = None;
            state.poll_results.clear();
            state.active = false;
        }
    }

    /// 可共享观察调用次数的自动粘贴测试状态
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    struct RecordingAutoPasteState {
        /// 自动粘贴调用次数
        paste_calls: usize,
        /// 下一次粘贴返回结果
        next_result: Result<(), PortError>,
    }

    /// 可共享观察调用次数的自动粘贴假端口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[derive(Clone)]
    struct RecordingAutoPaste {
        /// 与测试共享的端口状态
        state: Arc<Mutex<RecordingAutoPasteState>>,
    }

    impl RecordingAutoPaste {
        /// 创建默认成功的自动粘贴假端口
        ///
        /// @return 自动粘贴假端口及其共享状态
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(RecordingAutoPasteState {
                    paste_calls: 0,
                    next_result: Ok(()),
                })),
            }
        }

        /// 设置下一次自动粘贴返回结果
        ///
        /// @param result 下一次粘贴结果
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn set_next_result(&self, result: Result<(), PortError>) {
            self.state.lock().expect("测试状态锁不应失败").next_result = result;
        }

        /// 读取自动粘贴调用次数
        ///
        /// @return 自动粘贴调用次数
        /// @author LumaClip Contributors
        /// @since 2026-12-26
        fn paste_calls(&self) -> usize {
            self.state.lock().expect("测试状态锁不应失败").paste_calls
        }
    }

    impl AutoPastePort for RecordingAutoPaste {
        fn paste(&mut self) -> Result<(), PortError> {
            let mut state = self.state.lock().expect("测试状态锁不应失败");
            state.paste_calls += 1;
            state.next_result.clone()
        }
    }

    /// 验证搜索命令映射为搜索页事件
    #[test]
    fn search_command_is_mapped_to_search_page_event() {
        let record = test_record(7);
        let history = FakeHistory::with_page(SearchPage {
            items: vec![record.clone()],
            total: 1,
            next_offset: None,
        });
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Search(SearchQuery {
            text: "hel".into(),
            offset: 0,
            limit: 10,
            kind: None,
            pinned_filter: PinnedFilter::All,
        }));

        assert_eq!(
            events,
            vec![UiEvent::SearchPage(SearchPage {
                items: vec![record],
                total: 1,
                next_offset: None,
            })]
        );
    }

    /// 验证自动粘贴失败时保留剪贴板写回
    #[test]
    fn selection_keeps_clipboard_when_auto_paste_fails() {
        let record = test_record(8);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            RecordingClipboard {
                writes: Arc::clone(&writes),
            },
            FakeForeground::default(),
            FakeAutoPaste::failing("accessibility_denied", "自动粘贴权限不可用"),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardWriteCompleted { id: record.id },
                UiEvent::PasteFailed {
                    id: record.id,
                    reason: PasteFailureReason::AutoPasteUnavailable,
                },
            ]
        );
        assert_eq!(
            *writes.lock().expect("测试锁不应失败"),
            vec![(record.id, PasteMode::Default)]
        );
    }

    /// 验证关闭自动粘贴时仅写回而不尝试粘贴
    #[test]
    fn disabled_auto_paste_keeps_writeback_without_attempting_paste() {
        let record = test_record(15);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            RecordingClipboard {
                writes: Arc::clone(&writes),
            },
            FakeForeground::default(),
            FakeAutoPaste::failing("paste_denied", "目标应用拒绝粘贴"),
            FakeCapabilities::available(),
        );
        service.set_auto_paste_enabled(false);

        let events = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert_eq!(
            events,
            vec![UiEvent::ClipboardWriteCompleted { id: record.id }]
        );
        assert_eq!(
            *writes.lock().expect("测试锁不应失败"),
            vec![(record.id, PasteMode::Default)]
        );
        assert!(!service.auto_paste_enabled());
    }

    /// 验证原窗口恢复失败时不会继续向未知目标模拟粘贴
    #[test]
    fn foreground_restore_failure_skips_auto_paste_and_keeps_clipboard() {
        let record = test_record(18);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground {
                next_result: Err(PortError::new(
                    "foreground_restore_failed",
                    "原前台窗口已关闭",
                )),
                ..FakeForeground::default()
            },
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardWriteCompleted { id: record.id },
                UiEvent::Error {
                    code: ErrorCode::ForegroundRestoreFailed,
                },
                UiEvent::PasteFailed {
                    id: record.id,
                    reason: PasteFailureReason::ForegroundWindowGone,
                },
            ]
        );
    }

    /// 验证关闭自动粘贴后同步恢复失败仍保留写回且不发出自动粘贴失败事件
    #[test]
    fn auto_paste_disabled_sync_restore_failure_keeps_writeback_without_paste_failed() {
        let record = test_record(44);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            RecordingClipboard {
                writes: Arc::clone(&writes),
            },
            FakeForeground {
                next_result: Err(PortError::new(
                    "foreground_restore_failed",
                    "原前台窗口已关闭",
                )),
                ..FakeForeground::default()
            },
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        assert!(service.set_auto_paste_enabled(false).is_empty());

        let events = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert_eq!(
            events,
            vec![
                UiEvent::ClipboardWriteCompleted { id: record.id },
                UiEvent::Error {
                    code: ErrorCode::ForegroundRestoreFailed,
                },
            ]
        );
        assert_eq!(
            *writes.lock().expect("测试锁不应失败"),
            vec![(record.id, PasteMode::Default)]
        );
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(!service.auto_paste_enabled());
    }

    /// 验证异步选择先返回挂起状态，跨回合确认激活后才执行自动粘贴并发出最终事件
    #[test]
    fn async_selection_waits_for_activation_before_auto_paste() {
        let record = test_record(30);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();

        let initial = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        assert_eq!(
            initial,
            vec![UiEvent::ClipboardWriteCompleted { id: record.id }]
        );
        assert_eq!(service.pending_selection_id(), Some(record.id));
        assert_eq!(auto_paste.paste_calls(), 0);
        assert_eq!(foreground.begin_targets(), ["editor"]);
        assert!(foreground.poll_targets().is_empty());

        foreground.push_poll(Ok(ForegroundRestoreProgress::Pending));
        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Pending)
        );
        assert_eq!(auto_paste.paste_calls(), 0);

        foreground.push_poll(Ok(ForegroundRestoreProgress::Completed));
        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: Some(record.id),
                events: vec![UiEvent::PasteCompleted { id: record.id }],
            })
        );
        assert_eq!(auto_paste.paste_calls(), 1);
        assert_eq!(foreground.poll_targets(), ["editor", "editor"]);
        assert!(!service.has_pending_foreground_restore());
    }

    /// 验证异步恢复失败会发出错误与自动粘贴失败事件并清除挂起状态
    #[test]
    fn async_restore_failure_emits_final_events_without_paste() {
        let record = test_record(31);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        foreground.push_poll(Err(PortError::new(
            "foreground_restore_failed",
            "原前台窗口已关闭",
        )));

        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: Some(record.id),
                events: vec![
                    UiEvent::Error {
                        code: ErrorCode::ForegroundRestoreFailed,
                    },
                    UiEvent::PasteFailed {
                        id: record.id,
                        reason: PasteFailureReason::ForegroundWindowGone,
                    },
                ],
            })
        );
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(!service.has_pending_foreground_restore());
    }

    /// 验证原生主循环驱动失败时挂起恢复失败关闭且不执行自动粘贴
    #[test]
    fn async_restore_driver_failure_fails_closed() {
        let record = test_record(32);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        foreground.set_drive_error(PortError::new(
            "foreground_restore_failed",
            "无法驱动主运行循环",
        ));

        assert_eq!(
            service.drive_pending_foreground_restore(),
            Some(vec![
                UiEvent::Error {
                    code: ErrorCode::ForegroundRestoreFailed,
                },
                UiEvent::PasteFailed {
                    id: record.id,
                    reason: PasteFailureReason::ForegroundRestoreFailed,
                },
            ])
        );
        assert_eq!(foreground.drive_calls(), 1);
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(!service.has_pending_foreground_restore());
        assert_eq!(service.poll_pending_foreground_restore(), None);
    }

    /// 验证顶层驱动令目标激活后轮询才执行自动粘贴并结束挂起
    #[test]
    fn async_restore_drive_activates_target_before_poll_completes_paste() {
        let record = test_record(39);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        foreground.activate_on_drive();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert_eq!(service.drive_pending_foreground_restore(), None);
        assert_eq!(foreground.drive_calls(), 1);
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(service.has_pending_foreground_restore());
        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: Some(record.id),
                events: vec![UiEvent::PasteCompleted { id: record.id }],
            })
        );
        assert_eq!(auto_paste.paste_calls(), 1);
        assert!(!service.has_pending_foreground_restore());
    }

    /// 验证激活完成后自动粘贴失败仍返回失败事件且不重新挂起
    #[test]
    fn async_restore_paste_failure_after_activation_emits_failed_event() {
        let record = test_record(40);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        auto_paste.set_next_result(Err(PortError::new("auto_paste_failed", "权限不足")));
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        foreground.push_poll(Ok(ForegroundRestoreProgress::Completed));

        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: Some(record.id),
                events: vec![UiEvent::PasteFailed {
                    id: record.id,
                    reason: PasteFailureReason::PermissionDenied,
                }],
            })
        );
        assert_eq!(auto_paste.paste_calls(), 1);
        assert!(!service.has_pending_foreground_restore());
    }

    /// 验证取消并重新捕获后迟到的驱动失败不会结束新的挂起恢复
    #[test]
    fn stale_drive_result_does_not_finish_new_pending_restore() {
        let record = test_record(41);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        let stale = service
            .pending_foreground_restore_drive()
            .expect("异步端口存在挂起恢复时应返回驱动请求");
        service.cancel_pending_foreground_restore();
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert_eq!(
            service.apply_foreground_restore_drive_result(
                stale.generation(),
                Err(PortError::new("foreground_restore_failed", "迟到失败")),
            ),
            None
        );
        assert!(service.has_pending_foreground_restore());
        assert_eq!(foreground.poll_targets().len(), 0);
        foreground.push_poll(Ok(ForegroundRestoreProgress::Completed));
        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: Some(record.id),
                events: vec![UiEvent::PasteCompleted { id: record.id }],
            })
        );
        assert_eq!(auto_paste.paste_calls(), 1);
    }

    /// 验证取消挂起选择后迟到的恢复结果不会触发错误目标粘贴
    #[test]
    fn cancel_pending_selection_prevents_late_auto_paste() {
        let record = test_record(33);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert!(service.cancel_pending_foreground_restore());
        assert_eq!(foreground.cancel_calls(), 1);
        assert_eq!(foreground.pending_target(), None);
        foreground.push_poll(Ok(ForegroundRestoreProgress::Completed));
        assert_eq!(service.poll_pending_foreground_restore(), None);
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(!service.has_pending_foreground_restore());
    }

    /// 验证新选择会取消旧挂起目标并且只完成新选择的粘贴
    #[test]
    fn new_selection_replaces_pending_restore_without_stale_paste() {
        let first = test_record(34);
        let second = test_record(35);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_records([first.clone(), second.clone()]),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        service.handle(UiCommand::Select {
            id: first.id,
            mode: PasteMode::Default,
        });
        service.handle(UiCommand::Select {
            id: second.id,
            mode: PasteMode::Default,
        });

        assert_eq!(foreground.cancel_calls(), 1);
        assert_eq!(service.pending_selection_id(), Some(second.id));
        assert_eq!(foreground.begin_targets(), ["editor", "editor"]);
        foreground.push_poll(Ok(ForegroundRestoreProgress::Completed));
        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: Some(second.id),
                events: vec![UiEvent::PasteCompleted { id: second.id }],
            })
        );
        assert_eq!(auto_paste.paste_calls(), 1);
        assert!(!service.has_pending_foreground_restore());
    }

    /// 验证挂起期间重新打开选择器会清理旧挂起并按新捕获目标恢复
    #[test]
    fn open_picker_during_pending_restore_cancels_old_target_and_recaptures() {
        let record = test_record(36);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        foreground.set_current_target("browser");

        assert!(service.open_picker().is_empty());

        assert_eq!(foreground.cancel_calls(), 1);
        assert_eq!(foreground.capture_calls(), 2);
        assert_eq!(foreground.pending_target(), None);
        assert_eq!(service.poll_pending_foreground_restore(), None);
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(foreground.poll_targets().is_empty());

        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        foreground.push_poll(Ok(ForegroundRestoreProgress::Completed));
        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: Some(record.id),
                events: vec![UiEvent::PasteCompleted { id: record.id }],
            })
        );
        assert_eq!(foreground.begin_targets(), ["editor", "browser"]);
        assert_eq!(foreground.poll_targets(), ["browser"]);
        assert_eq!(auto_paste.paste_calls(), 1);
    }

    /// 验证挂起期间关闭自动粘贴会取消选择流程且不遗留永久挂起
    #[test]
    fn disabling_auto_paste_during_pending_selection_cancels_without_paste() {
        let record = test_record(37);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        service.set_auto_paste_enabled(false);

        assert_eq!(foreground.cancel_calls(), 1);
        assert!(!service.has_pending_foreground_restore());
        assert_eq!(service.poll_pending_foreground_restore(), None);
        assert_eq!(auto_paste.paste_calls(), 0);
    }

    /// 验证选择开始前已关闭自动粘贴时仍可在恢复完成后清除挂起且不粘贴
    #[test]
    fn auto_paste_disabled_before_async_selection_clears_pending_without_paste() {
        let record = test_record(38);
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        )
        .with_hotkey(FakeGlobalHotkey::default());
        service.set_auto_paste_enabled(false);
        service.open_picker();
        service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        assert!(service.has_pending_foreground_restore());
        foreground.push_poll(Ok(ForegroundRestoreProgress::Completed));

        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: Some(record.id),
                events: Vec::new(),
            })
        );
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(!service.has_pending_foreground_restore());
    }

    /// 验证关闭自动粘贴后轮询恢复失败仍保留写回且只发出恢复错误
    #[test]
    fn auto_paste_disabled_async_restore_poll_failure_keeps_writeback_and_emits_restore_error() {
        let record = test_record(42);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            RecordingClipboard {
                writes: Arc::clone(&writes),
            },
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        assert!(service.set_auto_paste_enabled(false).is_empty());
        service.open_picker();
        let initial = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        assert_eq!(
            initial,
            vec![UiEvent::ClipboardWriteCompleted { id: record.id }]
        );
        assert!(service.has_pending_foreground_restore());
        foreground.push_poll(Err(PortError::new(
            "foreground_restore_failed",
            "原前台窗口已关闭",
        )));

        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: Some(record.id),
                events: vec![UiEvent::Error {
                    code: ErrorCode::ForegroundRestoreFailed,
                }],
            })
        );
        assert_eq!(
            *writes.lock().expect("测试锁不应失败"),
            vec![(record.id, PasteMode::Default)]
        );
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(!service.auto_paste_enabled());
        assert!(!service.has_pending_foreground_restore());
    }

    /// 验证关闭自动粘贴后顶层驱动恢复失败仍保留写回且只发出恢复错误
    #[test]
    fn auto_paste_disabled_async_restore_drive_failure_keeps_writeback_and_emits_restore_error() {
        let record = test_record(43);
        let writes = Arc::new(Mutex::new(Vec::new()));
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            RecordingClipboard {
                writes: Arc::clone(&writes),
            },
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        assert!(service.set_auto_paste_enabled(false).is_empty());
        service.open_picker();
        let initial = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });
        assert_eq!(
            initial,
            vec![UiEvent::ClipboardWriteCompleted { id: record.id }]
        );
        foreground.set_drive_error(PortError::new(
            "foreground_restore_failed",
            "无法驱动主运行循环",
        ));

        assert_eq!(
            service.drive_pending_foreground_restore(),
            Some(vec![UiEvent::Error {
                code: ErrorCode::ForegroundRestoreFailed,
            }])
        );
        assert_eq!(foreground.drive_calls(), 1);
        assert_eq!(
            *writes.lock().expect("测试锁不应失败"),
            vec![(record.id, PasteMode::Default)]
        );
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(!service.auto_paste_enabled());
        assert!(!service.has_pending_foreground_restore());
        assert_eq!(service.poll_pending_foreground_restore(), None);
    }

    /// 验证异步关闭在后续回合失败时只发出前台恢复错误且绝不粘贴
    #[test]
    fn async_close_picker_failure_clears_pending_without_paste() {
        let foreground = ScriptedAsyncForeground::new("editor");
        let auto_paste = RecordingAutoPaste::new();
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            foreground.clone(),
            auto_paste.clone(),
            FakeCapabilities::available(),
        );
        service.open_picker();
        assert!(service.handle(UiCommand::ClosePicker).is_empty());
        assert!(service.has_pending_foreground_restore());
        assert_eq!(service.pending_selection_id(), None);
        foreground.push_poll(Err(PortError::new(
            "foreground_restore_failed",
            "目标应用已退出",
        )));

        assert_eq!(
            service.poll_pending_foreground_restore(),
            Some(PendingForegroundRestoreOutcome::Completed {
                selected_id: None,
                events: vec![UiEvent::Error {
                    code: ErrorCode::ForegroundRestoreFailed,
                }],
            })
        );
        assert_eq!(auto_paste.paste_calls(), 0);
        assert!(!service.has_pending_foreground_restore());
    }

    /// 验证自动保留清理失败时只返回脱敏错误并记录稳定诊断
    #[test]
    fn retention_maintenance_redacts_port_errors() {
        let private_detail = "/private/lumaclip/history.sqlite";
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let mut service = ApplicationService::new(
            FakeHistory::default()
                .failing_retention_cleanup(PortError::new("history_write_failed", private_detail)),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_diagnostics(diagnostics);

        let events = service.run_retention_maintenance();

        assert_eq!(
            events,
            vec![UiEvent::Error {
                code: ErrorCode::HistoryWriteFailed,
            }]
        );
        assert!(!format!("{events:?}").contains(private_detail));
        assert_eq!(
            diagnostic_events.lock().unwrap().as_slice(),
            [DiagnosticEvent {
                code: "history_write_failed".into(),
                message: "自动保留清理失败".into(),
            }]
        );
    }

    /// 验证打开快速选择器时记录先前的前台窗口
    #[test]
    fn opening_picker_records_previous_foreground_window() {
        let captures = Arc::new(Mutex::new(0));
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            RecordingForeground {
                captures: Arc::clone(&captures),
                restores: Arc::new(Mutex::new(0)),
                restore_result: Ok(()),
            },
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert!(service.open_picker().is_empty());
        assert_eq!(*captures.lock().expect("测试锁不应失败"), 1);
    }

    /// 验证选择写回后恢复先前的前台窗口
    #[test]
    fn selection_restores_previous_foreground_window_after_writeback() {
        let restores = Arc::new(Mutex::new(0));
        let record = test_record(16);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            RecordingForeground {
                captures: Arc::new(Mutex::new(0)),
                restores: Arc::clone(&restores),
                restore_result: Ok(()),
            },
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert_eq!(*restores.lock().expect("测试锁不应失败"), 1);
        assert!(events.contains(&UiEvent::ClipboardWriteCompleted { id: record.id }));
    }

    /// 验证标记最近使用失败时仍保留写回成功并暴露错误
    #[test]
    fn mark_used_failure_is_visible_without_losing_writeback_success() {
        let record = test_record(17);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone())
                .failing_mark_used(PortError::new("mark_used_failed", "最近使用时间无法保存")),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::Default,
        });

        assert!(events.contains(&UiEvent::ClipboardWriteCompleted { id: record.id }));
        assert!(events.contains(&UiEvent::Error {
            code: ErrorCode::MarkUsedFailed,
        }));
    }

    /// 验证查询平台能力不会调用界面端口
    #[test]
    fn service_exposes_platform_capabilities_without_touching_ui_ports() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded(
                "global_hotkey",
                CapabilityUnavailableReason::HotkeyConflict,
            ),
        );

        assert_eq!(
            service.capabilities().global_hotkey,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::HotkeyConflict,
            }
        );
    }

    /// 验证采集和选择会保留并写回同一条目的全部内容表示
    #[test]
    fn capture_keeps_all_representations_and_selection_writes_them_together() {
        let path = std::env::temp_dir().join(format!(
            "lumaclip-ticket07-representations-{}",
            std::process::id()
        ));
        let mut history = PersistentHistory::open(&path).unwrap();
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("hello".into()),
            ClipboardRepresentation::Html("<b>hello</b><script>secret()</script>".into()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\\rtf1 hello}".to_vec(),
            },
            ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            },
            ClipboardRepresentation::File {
                name: "hello.txt".into(),
                mime_type: Some("text/plain".into()),
                uri: "file:///tmp/hello.txt".into(),
            },
            ClipboardRepresentation::Uri {
                uri: "https://example.com/hello".into(),
            },
        ]);
        let observation =
            ClipboardObservation::with_representations(representations.clone(), None, 123);
        let captured = history.capture_with_representations(&observation).unwrap();
        let record = match captured {
            CaptureResult::Added(record) => record,
            other => panic!("预期新增条目，实际为 {other:?}"),
        };
        assert_eq!(record.kind, ClipKind::Image);
        assert_eq!(record.preview, "image/png");

        let written = Arc::new(Mutex::new(Vec::new()));
        let mut service = ApplicationService::new(
            history,
            RecordingRepresentationsClipboard {
                representations: Arc::clone(&written),
            },
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        service.set_auto_paste_enabled(false);
        assert_eq!(
            service.handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::Default,
            }),
            vec![UiEvent::ClipboardWriteCompleted { id: record.id }]
        );
        assert_eq!(written.lock().unwrap().as_slice(), &[representations]);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("representations"));
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(".representations");
        let _ = fs::remove_file(sidecar);
    }

    /// 验证敏感富文本在缩略图和表示存储之前被过滤
    #[test]
    fn sensitive_html_is_rejected_before_thumbnail_or_representation_storage() {
        let thumbnail = FakeThumbnail::default();
        let observations = Arc::clone(&thumbnail.observations);
        let path = std::env::temp_dir().join(format!(
            "lumaclip-ticket07-sensitive-{}",
            std::process::id()
        ));
        let history = PersistentHistory::open(&path).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(thumbnail);
        let events = service.capture(ClipboardObservation::with_representations(
            ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("normal".into()),
                ClipboardRepresentation::Html("<p>token=do-not-store</p>".into()),
            ]),
            None,
            1,
        ));
        assert!(events.is_empty());
        assert!(observations.lock().unwrap().is_empty());
        assert!(service
            .history_service()
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap()
            .items
            .is_empty());
        let _ = fs::remove_file(&path);
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(".representations");
        let _ = fs::remove_file(sidecar);
    }

    /// 验证 HTML 会先移除标记再识别被标签分隔的独立敏感令牌
    #[test]
    fn html_sensitive_token_is_detected_after_visible_text_extraction() {
        let thumbnail = FakeThumbnail::default();
        let observations = Arc::clone(&thumbnail.observations);
        let path = test_history_path("html-visible-sensitive");
        let history = PersistentHistory::open(&path).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(thumbnail);
        let suffix = "K".repeat(32);
        let events = service.capture(ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Html(format!(
                "<p>ghp_<span>{suffix}</span></p>"
            ))]),
            None,
            1,
        ));

        assert!(events.is_empty());
        assert!(observations.lock().unwrap().is_empty());
        assert!(service
            .history_service()
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap()
            .items
            .is_empty());
        let _ = fs::remove_file(path);
    }

    /// 缩略图调度失败时应保留历史记录并发送脱敏降级提示
    #[test]
    fn thumbnail_schedule_failure_keeps_history_and_reports_redacted_degradation() {
        // 验证缩略图队列失败不会丢失原始剪切板条目
        let path = test_history_path("thumbnail-degradation");
        let diagnostics = FakeDiagnostics::default();
        let diagnostics_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let thumbnail = FakeThumbnail {
            schedule_error: Some(PortError::new("thumbnail_queue_full", "队列已满")),
            ..FakeThumbnail::default()
        };
        let history = PersistentHistory::open(&path).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_diagnostics(diagnostics)
        .with_notifications(notifications)
        .with_thumbnail(thumbnail);

        let events = service.capture(ClipboardObservation::new("kept-content", None, 1));

        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardAdded(_))));
        assert!(events.iter().any(|event| matches!(
            event,
            UiEvent::Error { code } if *code == ErrorCode::ThumbnailQueueFull
        )));
        assert_eq!(
            diagnostics_events.lock().unwrap()[0].code,
            "thumbnail_queue_full"
        );
        let notifications = notification_events.lock().unwrap();
        assert_eq!(notifications[0].code, "thumbnail_degraded");
        assert!(!notifications[0].message.contains("kept-content"));
        let page = service
            .history_service()
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(page.items.len(), 1);
        drop(service);
        let _ = fs::remove_file(&path);
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(".representations");
        let _ = fs::remove_file(sidecar);
    }

    /// 未覆盖调度方法的缩略图端口应回退到同步生成
    #[test]
    fn default_thumbnail_schedule_delegates_to_generate() {
        /// 用于验证默认调度回退的同步缩略图测试端口
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        struct SyncThumbnail(Arc<Mutex<usize>>);

        impl ThumbnailPort for SyncThumbnail {
            fn generate(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
                *self.0.lock().expect("测试锁不应失败") += 1;
                Ok(())
            }
        }

        let calls = Arc::new(Mutex::new(0));
        let path = test_history_path("thumbnail-default-schedule");
        let history = PersistentHistory::open(&path).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(SyncThumbnail(Arc::clone(&calls)));

        let events = service.capture(ClipboardObservation::new("sync-thumbnail", None, 1));

        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardAdded(_))));
        assert_eq!(*calls.lock().expect("测试锁不应失败"), 1);
        drop(service);
        let _ = fs::remove_file(&path);
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(".representations");
        let _ = fs::remove_file(sidecar);
    }

    /// 重启恢复图片历史时应只重新调度图片缩略图任务
    #[test]
    fn restart_reschedules_persisted_images_without_scheduling_text() {
        let path = test_history_path("thumbnail-restart");
        let image = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            }]),
            None,
            10,
        );
        {
            let mut history =
                PersistentHistory::open_with_clock(&path, FixedHistoryClock(100)).unwrap();
            assert!(matches!(
                history.capture_with_representations(&image).unwrap(),
                CaptureResult::Added(_)
            ));
            assert!(matches!(
                history
                    .capture_with_representations(&ClipboardObservation::new(
                        "not an image",
                        None,
                        11
                    ))
                    .unwrap(),
                CaptureResult::Added(_)
            ));
        }

        let resumed_history =
            PersistentHistory::open_with_clock(&path, FixedHistoryClock(200)).unwrap();
        let thumbnail = FakeThumbnail::default();
        let observations = Arc::clone(&thumbnail.observations);
        let mut service = ApplicationService::new(
            resumed_history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(thumbnail);

        let resumed = service.resume_thumbnail_generation();

        assert_eq!(resumed.len(), 1);
        assert_eq!(resumed[0].0, 1);
        assert_eq!(resumed[0].1, ThumbnailCache::key(&image).unwrap());
        let scheduled = observations.lock().unwrap();
        assert_eq!(scheduled.len(), 1);
        assert_eq!(scheduled[0].representations, image.representations);
        assert_eq!(scheduled[0].observed_at_ms, image.observed_at_ms);
        drop(service);
        for suffix in [
            "",
            ".representations",
            ".sqlite",
            ".sqlite-wal",
            ".sqlite-shm",
        ] {
            let mut companion = path.as_os_str().to_os_string();
            companion.push(suffix);
            let _ = fs::remove_file(companion);
        }
    }

    /// 重启恢复必须按批次和队列预算推进，并最终覆盖全部普通图片
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn restart_thumbnail_recovery_is_bounded_and_covers_backlog() {
        const IMAGE_COUNT: u8 = 100;
        let path = test_history_path("thumbnail-restart-backlog");
        let images = (0..IMAGE_COUNT)
            .map(|index| {
                ClipboardObservation::with_representations(
                    ClipboardRepresentations::new([ClipboardRepresentation::Image {
                        mime_type: "image/png".into(),
                        data: vec![
                            index,
                            index.wrapping_mul(3),
                            index.wrapping_add(1),
                            index ^ 0x5a,
                        ],
                    }]),
                    None,
                    i64::from(index) + 1,
                )
            })
            .collect::<Vec<_>>();
        {
            let mut history =
                PersistentHistory::open_with_clock(&path, FixedHistoryClock(1_000)).unwrap();
            for observation in &images {
                assert!(matches!(
                    history.capture_with_representations(observation).unwrap(),
                    CaptureResult::Added(_)
                ));
            }
        }

        let reopened = PersistentHistory::open_with_clock(&path, FixedHistoryClock(2_000)).unwrap();
        let store = AsyncThumbnailStore::new_with_generator(32, fake_thumbnail_generator);
        let cache = store.cache();
        let stats = store.queue_stats();
        let mut service = ApplicationService::new(
            reopened,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store);

        let first = service.resume_thumbnail_generation();
        assert!(!first.is_empty());
        assert!(first.len() <= MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES);
        assert!(stats.queued_recovery_entries() <= MAX_THUMBNAIL_RECOVERY_QUEUE_ENTRIES);
        assert!(stats.queued_recovery_bytes() <= MAX_THUMBNAIL_RECOVERY_QUEUE_BYTES);

        let mut resumed = first;
        let mut iterations = 0usize;
        while resumed.len() < usize::from(IMAGE_COUNT) || service.has_pending_thumbnail_recovery() {
            iterations += 1;
            assert!(iterations < 1_000, "恢复队列应在有限推进次数内完成");
            let batch = service.advance_thumbnail_recovery();
            assert!(batch.len() <= MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES);
            assert!(stats.queued_recovery_entries() <= MAX_THUMBNAIL_RECOVERY_QUEUE_ENTRIES);
            assert!(stats.queued_recovery_bytes() <= MAX_THUMBNAIL_RECOVERY_QUEUE_BYTES);
            if batch.is_empty() && !resumed.is_empty() {
                let scheduled_keys = resumed
                    .iter()
                    .map(|(_, key)| key.clone())
                    .collect::<Vec<_>>();
                assert!(cache.wait_for_keys(&scheduled_keys, Duration::from_secs(10)));
            }
            resumed.extend(batch);
        }
        assert_eq!(resumed.len(), usize::from(IMAGE_COUNT));
        let keys = resumed
            .iter()
            .map(|(_, key)| key.clone())
            .collect::<Vec<_>>();
        let unique_keys = keys.iter().cloned().collect::<HashSet<_>>();
        assert_eq!(unique_keys.len(), keys.len());
        assert!(cache.wait_for_keys(&keys, Duration::from_secs(10)));
        let (deleted_id, deleted_key) = resumed[0].clone();
        assert_eq!(
            service.handle(UiCommand::Delete { id: deleted_id }),
            vec![
                UiEvent::ClipboardDeleted { id: deleted_id },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert!(
            cache.get(&deleted_key).is_none(),
            "删除历史条目后应失效对应缩略图缓存"
        );
        drop(service);
        for suffix in [
            "",
            ".representations",
            ".sqlite",
            ".sqlite-wal",
            ".sqlite-shm",
            ".ignored-sources",
        ] {
            let mut companion = path.as_os_str().to_os_string();
            companion.push(suffix);
            let _ = fs::remove_file(companion);
        }
    }

    /// 恢复队列在阻塞 worker 时必须同时遵守条目数和字节预算，且预算释放后可继续调度
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn recovery_queue_enforces_entry_and_byte_budgets_without_schedule_errors() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let mut store = AsyncThumbnailStore::new_with_generator(4, move |observation| {
            let key = ThumbnailCache::key(observation)?;
            let _ = started_tx.send(key.clone());
            let _ = release_rx.lock().expect("测试锁不应失败").recv();
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 4,
                height: 4,
            })
        })
        .with_recovery_budget(2, 370);
        let stats = store.queue_stats();
        let observations = (0..4u8)
            .map(|index| test_image_observation(vec![index; 176], i64::from(index) + 1))
            .collect::<Vec<_>>();
        let byte_len = observations[0].size_bytes();
        assert_eq!(byte_len.saturating_mul(2), 370);
        assert!(byte_len.saturating_mul(2) <= 370);
        assert!(byte_len.saturating_mul(3) > 370);
        let mut zero_budget = AsyncThumbnailStore::new_with_generator(1, |_| None)
            .with_recovery_budget(0, usize::MAX);
        assert_eq!(
            zero_budget.try_schedule_recovery(&observations[0]).unwrap(),
            ThumbnailScheduleOutcome::Deferred
        );

        assert_eq!(
            store.try_schedule_recovery(&observations[0]).unwrap(),
            ThumbnailScheduleOutcome::Scheduled
        );
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert_eq!(
            store.try_schedule_recovery(&observations[1]).unwrap(),
            ThumbnailScheduleOutcome::Scheduled
        );
        assert_eq!(
            store.try_schedule_recovery(&observations[2]).unwrap(),
            ThumbnailScheduleOutcome::Deferred
        );
        assert_eq!(stats.queued_recovery_entries(), 1);
        assert!(stats.queued_recovery_bytes() <= 370);

        release_tx.send(()).unwrap();
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert_eq!(
            store.try_schedule_recovery(&observations[2]).unwrap(),
            ThumbnailScheduleOutcome::Scheduled
        );
        assert_eq!(
            store.try_schedule_recovery(&observations[3]).unwrap(),
            ThumbnailScheduleOutcome::Deferred
        );
        assert!(stats.queued_recovery_entries() <= 1);
        assert!(stats.queued_recovery_bytes() <= 370);

        release_tx.send(()).unwrap();
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        assert_eq!(
            store.try_schedule_recovery(&observations[3]).unwrap(),
            ThumbnailScheduleOutcome::Scheduled
        );
        release_tx.send(()).unwrap();
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        release_tx.send(()).unwrap();
        let cache = store.cache();
        let keys = observations
            .iter()
            .map(|observation| ThumbnailCache::key(observation).unwrap())
            .collect::<Vec<_>>();
        assert!(cache.wait_for_keys(&keys, Duration::from_secs(5)));
        assert!(stats.queued_recovery_entries() <= 2);
        assert!(stats.queued_recovery_bytes() <= 370);
    }

    /// 恢复队列使用小预算时不得复制敏感图片，且应逐步覆盖全部普通图片
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn restart_thumbnail_recovery_uses_small_budgets_and_skips_sensitive_images() {
        let normal_observations = (0..8u8)
            .map(|index| {
                ClipboardObservation::with_representations(
                    ClipboardRepresentations::new([ClipboardRepresentation::Image {
                        mime_type: "image/png".into(),
                        data: vec![index.wrapping_add(1); 512],
                    }]),
                    None,
                    i64::from(index) + 1,
                )
            })
            .collect::<Vec<_>>();
        let normal_keys = normal_observations
            .iter()
            .map(|observation| ThumbnailCache::key(observation).unwrap())
            .collect::<Vec<_>>();
        let sensitive_observations = [
            ClipboardObservation::with_representations_and_sensitive_state(
                ClipboardRepresentations::new([ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![200; 4_096],
                }]),
                None,
                20,
                SensitiveState::Excluded,
            ),
            ClipboardObservation::with_representations(
                ClipboardRepresentations::new([
                    ClipboardRepresentation::PlainText("token=should-not-leak".into()),
                    ClipboardRepresentation::Image {
                        mime_type: "image/png".into(),
                        data: vec![201; 4_096],
                    },
                ]),
                None,
                21,
            ),
        ];
        let sensitive_keys = sensitive_observations
            .iter()
            .map(|observation| ThumbnailCache::key(observation).unwrap())
            .collect::<Vec<_>>();
        let mut entries = normal_observations
            .iter()
            .enumerate()
            .map(|(index, observation)| {
                (
                    ClipRecord {
                        id: index as i64 + 1,
                        kind: ClipKind::Image,
                        preview: format!("image-{}", index + 1),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: i64::from(index as u8) + 1,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    observation.representations.clone(),
                )
            })
            .collect::<Vec<_>>();
        entries.push((
            ClipRecord {
                id: 20,
                kind: ClipKind::Image,
                preview: "excluded image".into(),
                plain_text: None,
                source_app: None,
                created_at_ms: 20,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Excluded,
            },
            sensitive_observations[0].representations.clone(),
        ));
        entries.push((
            ClipRecord {
                id: 21,
                kind: ClipKind::Image,
                preview: "token=should-not-leak".into(),
                plain_text: Some("token=should-not-leak".into()),
                source_app: None,
                created_at_ms: 21,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            },
            sensitive_observations[1].representations.clone(),
        ));

        let observation_bytes = normal_observations[0].size_bytes();
        let queue_budget_bytes = observation_bytes.saturating_mul(2);
        let batch_budget_bytes = observation_bytes.saturating_mul(4);
        let store = AsyncThumbnailStore::new_with_generator(4, fake_thumbnail_generator)
            .with_recovery_budget(2, queue_budget_bytes);
        let stats = store.queue_stats();
        let cache = store.cache();
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let history = FakeHistory::with_stored_entries(entries);
        let search_limits = history.search_limits();
        let representation_reads = history.representation_reads();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store)
        .with_thumbnail_recovery_budget(4, batch_budget_bytes)
        .with_diagnostics(diagnostics)
        .with_notifications(notifications);

        let first = service.resume_thumbnail_generation();
        assert!(!first.is_empty());
        assert!(first.len() <= 4);
        assert!(stats.queued_recovery_entries() <= 2);
        assert!(stats.queued_recovery_bytes() <= queue_budget_bytes);
        assert!(stats.reserved_recovery_entries() <= 2);
        assert!(stats.reserved_recovery_bytes() <= queue_budget_bytes);

        let mut resumed = first;
        let mut iterations = 0usize;
        while resumed.len() < normal_observations.len() || service.has_pending_thumbnail_recovery()
        {
            iterations += 1;
            assert!(iterations < 500, "小预算恢复应在有限次数内完成");
            let batch = service.advance_thumbnail_recovery();
            assert!(batch.len() <= 4);
            assert!(stats.queued_recovery_entries() <= 2);
            assert!(stats.queued_recovery_bytes() <= queue_budget_bytes);
            assert!(stats.reserved_recovery_entries() <= 2);
            assert!(stats.reserved_recovery_bytes() <= queue_budget_bytes);
            if batch.is_empty() {
                let last_key = resumed
                    .last()
                    .map(|(_, key)| key.clone())
                    .unwrap_or_else(|| normal_keys[0].clone());
                assert!(cache.wait_for_keys(&[last_key], Duration::from_secs(5)));
            }
            resumed.extend(batch);
        }
        assert_eq!(resumed.len(), normal_observations.len());
        let resumed_ids = resumed.iter().map(|(id, _)| *id).collect::<HashSet<_>>();
        assert_eq!(
            resumed_ids,
            (1..=8).collect::<HashSet<_>>(),
            "恢复只能覆盖普通图片条目"
        );
        assert!(cache.wait_for_keys(&normal_keys, Duration::from_secs(5)));
        for key in &sensitive_keys {
            assert!(cache.get(key).is_none(), "敏感图片不得进入缩略图缓存");
        }
        assert!(service.thumbnail_key(20).is_none());
        assert!(service.thumbnail_key(21).is_none());
        assert!(diagnostic_events.lock().unwrap().is_empty());
        assert!(notification_events.lock().unwrap().is_empty());
        assert!(search_limits
            .lock()
            .unwrap()
            .iter()
            .all(|limit| *limit <= 4));
        let reads = representation_reads.lock().unwrap();
        assert!(
            reads.iter().all(|id| (1..=8).contains(id)),
            "敏感记录不应读取内容表示：{reads:?}"
        );
        assert_eq!(
            reads.iter().copied().collect::<HashSet<_>>(),
            (1..=8).collect::<HashSet<_>>()
        );
    }

    /// 大量图片恢复应保持扫描、排队和缓存均有界，并最终覆盖全部普通图片
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn large_restart_thumbnail_recovery_stays_bounded_and_covers_backlog() {
        const IMAGE_COUNT: usize = 300;
        let entries = (0..IMAGE_COUNT)
            .map(|index| {
                let mut data = vec![0u8; 1_024];
                data[..8].copy_from_slice(&(index as u64).to_le_bytes());
                let representations =
                    ClipboardRepresentations::new([ClipboardRepresentation::Image {
                        mime_type: "image/png".into(),
                        data,
                    }]);
                (
                    ClipRecord {
                        id: index as i64 + 1,
                        kind: ClipKind::Image,
                        preview: format!("image-{index}"),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: index as i64 + 1,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    representations,
                )
            })
            .collect::<Vec<_>>();
        let observation_bytes =
            ClipboardObservation::with_representations(entries[0].1.clone(), None, 0).size_bytes();
        let queue_budget_bytes = observation_bytes.saturating_mul(3);
        let batch_budget_bytes = observation_bytes.saturating_mul(8);
        let generated = Arc::new(Mutex::new(Vec::new()));
        let generated_keys = Arc::clone(&generated);
        let store = AsyncThumbnailStore::new_with_generator(8, move |observation| {
            let key = ThumbnailCache::key(observation)?;
            generated_keys
                .lock()
                .expect("测试锁不应失败")
                .push(key.clone());
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 8,
                height: 8,
            })
        })
        .with_recovery_budget(3, queue_budget_bytes);
        let stats = store.queue_stats();
        let cache = store.cache();
        let history = FakeHistory::with_stored_entries(entries);
        let search_limits = history.search_limits();
        let representation_reads = history.representation_reads();
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store)
        .with_thumbnail_recovery_budget(32, batch_budget_bytes)
        .with_diagnostics(diagnostics)
        .with_notifications(notifications);

        let first = service.resume_thumbnail_generation();
        assert!(!first.is_empty());
        assert!(first.len() <= MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES);
        assert!(service.pending_thumbnail_recovery_len() <= THUMBNAIL_RECOVERY_PAGE_SIZE as usize);
        assert!(stats.queued_recovery_entries() <= 3);
        assert!(stats.reserved_recovery_entries() <= 3);
        assert!(stats.queued_recovery_bytes() <= queue_budget_bytes);
        assert!(stats.reserved_recovery_bytes() <= queue_budget_bytes);
        assert!(search_limits
            .lock()
            .unwrap()
            .iter()
            .all(|limit| *limit <= MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES as u32));
        let first_read_count = representation_reads.lock().unwrap().len();
        assert!(first_read_count < IMAGE_COUNT);
        assert!(first_read_count <= MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES);

        let mut resumed = first;
        let mut iterations = 0usize;
        while resumed.len() < IMAGE_COUNT || service.has_pending_thumbnail_recovery() {
            iterations += 1;
            assert!(iterations < 2_000, "大量图片恢复应在有限轮次内完成");
            let batch = service.advance_thumbnail_recovery();
            assert!(batch.len() <= MAX_THUMBNAIL_RECOVERY_BATCH_ENTRIES);
            assert!(
                service.pending_thumbnail_recovery_len() <= THUMBNAIL_RECOVERY_PAGE_SIZE as usize
            );
            assert!(stats.queued_recovery_entries() <= 3);
            assert!(stats.reserved_recovery_entries() <= 3);
            assert!(stats.queued_recovery_bytes() <= queue_budget_bytes);
            assert!(stats.reserved_recovery_bytes() <= queue_budget_bytes);
            if batch.is_empty() {
                let last_key = resumed
                    .last()
                    .map(|(_, key)| key.clone())
                    .expect("首次恢复应已经调度至少一个条目");
                assert!(cache.wait_for_keys(&[last_key], Duration::from_secs(5)));
            }
            resumed.extend(batch);
        }
        assert_eq!(resumed.len(), IMAGE_COUNT);
        let resumed_ids = resumed.iter().map(|(id, _)| *id).collect::<HashSet<_>>();
        assert_eq!(
            resumed_ids,
            (1..=IMAGE_COUNT as i64).collect::<HashSet<_>>()
        );
        let resumed_keys = resumed
            .iter()
            .map(|(_, key)| key.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            resumed_keys.iter().cloned().collect::<HashSet<_>>().len(),
            IMAGE_COUNT
        );
        let last_key = resumed_keys.last().cloned().unwrap();
        assert!(cache.wait_for_keys(&[last_key], Duration::from_secs(5)));
        assert_eq!(generated.lock().unwrap().len(), IMAGE_COUNT);
        assert!(cache.len() <= MAX_THUMBNAIL_CACHE_ENTRIES);
        assert!(cache.byte_len() <= MAX_THUMBNAIL_CACHE_BYTES);
        assert!(
            cache.get(&resumed_keys[0]).is_none(),
            "超过缓存容量的旧缩略图应被淘汰"
        );
        assert!(cache.get(resumed_keys.last().unwrap()).is_some());
        assert_eq!(
            representation_reads
                .lock()
                .unwrap()
                .iter()
                .copied()
                .collect::<HashSet<_>>(),
            (1..=IMAGE_COUNT as i64).collect::<HashSet<_>>()
        );
        assert!(diagnostic_events.lock().unwrap().is_empty());
        assert!(notification_events.lock().unwrap().is_empty());
    }

    /// 单批预算小于单张图片时仍应调度该不可分割条目，而不是静默丢弃恢复任务
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn recovery_schedules_an_oversized_single_item_instead_of_dropping_it() {
        let observations = [
            test_image_observation(vec![11; 512], 2),
            test_image_observation(vec![22; 512], 1),
        ];
        let keys = observations
            .iter()
            .map(|observation| ThumbnailCache::key(observation).unwrap())
            .collect::<Vec<_>>();
        let entries = observations
            .iter()
            .enumerate()
            .map(|(index, observation)| {
                (
                    ClipRecord {
                        id: index as i64 + 1,
                        kind: ClipKind::Image,
                        preview: format!("large-{index}"),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: observation.observed_at_ms,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    observation.representations.clone(),
                )
            })
            .collect::<Vec<_>>();
        let observation_bytes = observations[0].size_bytes();
        let store = AsyncThumbnailStore::new_with_generator(4, fake_thumbnail_generator)
            .with_recovery_budget(2, observation_bytes.saturating_mul(2));
        let cache = store.cache();
        let mut service = ApplicationService::new(
            FakeHistory::with_stored_entries(entries),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store)
        .with_thumbnail_recovery_budget(1, observation_bytes / 2);

        let first = service.resume_thumbnail_generation();
        assert_eq!(first.len(), 1, "超预算的单张图片不能从恢复队列丢失");
        assert_eq!(service.pending_thumbnail_recovery_len(), 0);

        let second = service.advance_thumbnail_recovery();
        assert_eq!(second.len(), 1);
        assert!(!service.has_pending_thumbnail_recovery());
        assert!(cache.wait_for_keys(&keys, Duration::from_secs(5)));
    }

    /// 恢复队列总预算装不下的历史图片应被跳过，并继续调度后续正常图片
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn recovery_skips_item_larger_than_total_queue_budget_and_continues() {
        let oversized = test_image_observation(vec![11; 512], 2);
        let normal = test_image_observation(vec![22; 64], 1);
        let oversized_key = ThumbnailCache::key(&oversized).unwrap();
        let normal_key = ThumbnailCache::key(&normal).unwrap();
        let entries = [(&oversized, 1, "oversized"), (&normal, 2, "normal")]
            .into_iter()
            .map(|(observation, id, preview)| {
                (
                    ClipRecord {
                        id,
                        kind: ClipKind::Image,
                        preview: preview.into(),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: observation.observed_at_ms,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    observation.representations.clone(),
                )
            })
            .collect::<Vec<_>>();
        let queue_budget_bytes = oversized.size_bytes().saturating_sub(1);
        let store = AsyncThumbnailStore::new_with_generator(4, fake_thumbnail_generator)
            .with_recovery_budget(2, queue_budget_bytes);
        let cache = store.cache();
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let mut service = ApplicationService::new(
            FakeHistory::with_stored_entries(entries),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store)
        .with_thumbnail_recovery_budget(4, oversized.size_bytes())
        .with_diagnostics(diagnostics)
        .with_notifications(notifications);

        let resumed = service.resume_thumbnail_generation();

        assert_eq!(resumed, vec![(2, normal_key.clone())]);
        assert_eq!(service.pending_thumbnail_recovery_len(), 0);
        assert!(!service.has_pending_thumbnail_recovery());
        assert!(service.thumbnail_key(1).is_none());
        assert_eq!(service.thumbnail_key(2), Some(normal_key.as_str()));
        assert!(cache.wait_for_keys(&[normal_key], Duration::from_secs(5)));
        assert!(cache.get(&oversized_key).is_none());
        assert!(diagnostic_events.lock().unwrap().is_empty());
        assert!(notification_events.lock().unwrap().is_empty());
    }

    /// 恢复队列仅暂时缺字节时应保留可恢复条目，并在容量释放后继续调度
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn recovery_retains_temporarily_deferred_item_until_capacity_is_released() {
        let observations = [
            test_image_observation(vec![31; 128], 2),
            test_image_observation(vec![32; 64], 1),
        ];
        let keys = observations
            .iter()
            .map(|observation| ThumbnailCache::key(observation).unwrap())
            .collect::<Vec<_>>();
        let entries = observations
            .iter()
            .enumerate()
            .map(|(index, observation)| {
                (
                    ClipRecord {
                        id: index as i64 + 1,
                        kind: ClipKind::Image,
                        preview: format!("temporary-{index}"),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: observation.observed_at_ms,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    observation.representations.clone(),
                )
            })
            .collect::<Vec<_>>();
        let deferred_bytes = observations[1].size_bytes();
        let total_bytes = observations[0].size_bytes() * 4;
        let controls = ControlledThumbnail::new();
        controls.set_capacity_limits(Some((2, total_bytes)));
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let mut service = ApplicationService::new(
            FakeHistory::with_stored_entries(entries),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(controls.clone())
        .with_thumbnail_recovery_budget(1, total_bytes)
        .with_diagnostics(diagnostics);

        let first = service.resume_thumbnail_generation();
        assert_eq!(first, vec![(1, keys[0].clone())]);
        assert_eq!(service.pending_thumbnail_recovery_len(), 0);
        assert!(service.has_pending_thumbnail_recovery());

        controls.set_capacity(ThumbnailRecoveryCapacity::Open {
            remaining_entries: 1,
            remaining_bytes: deferred_bytes.saturating_sub(1),
        });
        assert!(service.advance_thumbnail_recovery().is_empty());
        assert_eq!(service.pending_thumbnail_recovery_len(), 1);
        assert!(service.has_pending_thumbnail_recovery());
        assert!(service.advance_thumbnail_recovery().is_empty());
        assert_eq!(service.pending_thumbnail_recovery_len(), 1);
        assert_eq!(controls.scheduled.lock().unwrap().len(), 1);
        assert_eq!(controls.attempts.lock().unwrap().len(), 1);

        controls.set_capacity(ThumbnailRecoveryCapacity::Open {
            remaining_entries: 1,
            remaining_bytes: deferred_bytes,
        });
        assert_eq!(
            service.advance_thumbnail_recovery(),
            vec![(2, keys[1].clone())]
        );
        assert_eq!(service.pending_thumbnail_recovery_len(), 0);
        assert!(!service.has_pending_thumbnail_recovery());
        assert_eq!(controls.scheduled.lock().unwrap().len(), 2);
        assert!(diagnostic_events.lock().unwrap().is_empty());
    }

    /// 删除暂缓恢复的队首条目后，后续较小条目应立即重新评估预算并继续调度
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn deleting_deferred_recovery_head_retries_smaller_pending_item() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let first_call = Arc::new(AtomicBool::new(true));
        let store = AsyncThumbnailStore::new_with_generator(4, move |observation| {
            let key = ThumbnailCache::key(observation)?;
            if first_call.swap(false, AtomicOrdering::SeqCst) {
                let _ = started_tx.send(key.clone());
                let _ = release_rx.lock().expect("测试锁不应失败").recv();
            }
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 4,
                height: 4,
            })
        })
        .with_recovery_budget(2, 500);
        let cache = store.cache();
        let observations = [
            test_image_observation(vec![1; 400], 3),
            test_image_observation(vec![2; 200], 2),
            test_image_observation(vec![3; 50], 1),
        ];
        let keys = observations
            .iter()
            .map(|observation| ThumbnailCache::key(observation).unwrap())
            .collect::<Vec<_>>();
        let entries = observations
            .iter()
            .enumerate()
            .map(|(index, observation)| {
                (
                    ClipRecord {
                        id: index as i64 + 1,
                        kind: ClipKind::Image,
                        preview: format!("budget-{index}"),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: observation.observed_at_ms,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    observation.representations.clone(),
                )
            })
            .collect::<Vec<_>>();
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let history = FakeHistory::with_stored_entries(entries);
        let representation_reads = history.representation_reads();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store)
        .with_thumbnail_recovery_budget(8, 10_000)
        .with_diagnostics(diagnostics)
        .with_notifications(notifications);

        let first = service.resume_thumbnail_generation();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, 1);
        assert_eq!(service.pending_thumbnail_recovery_len(), 2);
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        let reads_before_stall = representation_reads.lock().unwrap().len();
        assert!(service.advance_thumbnail_recovery().is_empty());
        assert_eq!(
            representation_reads.lock().unwrap().len(),
            reads_before_stall,
            "容量未变化时不得反复读取并复制同一大图"
        );

        assert_eq!(
            service.handle(UiCommand::Delete { id: 2 }),
            vec![
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert_eq!(service.pending_thumbnail_recovery_len(), 1);

        let resumed = service.advance_thumbnail_recovery();
        assert_eq!(resumed.len(), 1, "队首移除后应重新评估剩余字节省略");
        assert_eq!(resumed[0].0, 3);
        assert_eq!(resumed[0].1, keys[2]);

        release_tx.send(()).unwrap();
        assert!(cache.wait_for_keys(&[keys[0].clone(), keys[2].clone()], Duration::from_secs(5)));
        assert!(diagnostic_events.lock().unwrap().is_empty());
        assert!(notification_events.lock().unwrap().is_empty());
    }

    /// 删除和清空历史必须回收待恢复标识，后续推进不得再次调度已删除条目
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn deleting_and_clearing_history_reclaims_pending_thumbnail_recovery() {
        let entries = (1..=6i64)
            .map(|id| {
                (
                    ClipRecord {
                        id,
                        kind: ClipKind::Image,
                        preview: format!("pending-{id}"),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: id,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    test_image_observation(vec![id as u8; 128], id).representations,
                )
            })
            .collect::<Vec<_>>();
        let observation_bytes =
            ClipboardObservation::with_representations(entries[0].1.clone(), None, 0).size_bytes();
        let controls = ControlledThumbnail::new();
        controls.set_capacity(ThumbnailRecoveryCapacity::Open {
            remaining_entries: 1,
            remaining_bytes: observation_bytes,
        });
        controls.set_outcome(ThumbnailScheduleOutcome::Deferred);
        let mut service = ApplicationService::new(
            FakeHistory::with_stored_entries(entries),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(controls.clone())
        .with_thumbnail_recovery_budget(6, observation_bytes.saturating_mul(6));

        assert!(service.resume_thumbnail_generation().is_empty());
        assert_eq!(service.pending_thumbnail_recovery_len(), 6);
        assert_eq!(controls.attempts.lock().unwrap().len(), 1);

        assert_eq!(
            service.handle(UiCommand::Delete { id: 2 }),
            vec![
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert_eq!(service.pending_thumbnail_recovery_len(), 5);
        assert!(service.thumbnail_key(2).is_none());

        let clear_events = service.handle(UiCommand::ClearHistory);
        assert_eq!(
            clear_events
                .iter()
                .filter(|event| matches!(event, UiEvent::ClipboardDeleted { .. }))
                .count(),
            5
        );
        assert_eq!(service.pending_thumbnail_recovery_len(), 0);
        let attempts_before_clear_retry = controls.attempts.lock().unwrap().len();
        controls.set_capacity(ThumbnailRecoveryCapacity::Open {
            remaining_entries: usize::MAX,
            remaining_bytes: usize::MAX,
        });
        controls.set_outcome(ThumbnailScheduleOutcome::Scheduled);
        let mut guard = 0usize;
        while service.has_pending_thumbnail_recovery() {
            guard += 1;
            assert!(guard < 10, "空历史补扫应有界结束");
            assert!(service.advance_thumbnail_recovery().is_empty());
        }
        assert_eq!(
            controls.attempts.lock().unwrap().len(),
            attempts_before_clear_retry,
            "已清空条目不得再次进入恢复调度"
        );
        assert!(controls.scheduled.lock().unwrap().is_empty());

        let clear_all_entries = (1..=4i64)
            .map(|id| {
                (
                    ClipRecord {
                        id,
                        kind: ClipKind::Image,
                        preview: format!("clear-all-{id}"),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: id,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    test_image_observation(vec![id as u8; 64], id).representations,
                )
            })
            .collect::<Vec<_>>();
        let clear_all_controls = ControlledThumbnail::new();
        clear_all_controls.set_capacity(ThumbnailRecoveryCapacity::Open {
            remaining_entries: 1,
            remaining_bytes: observation_bytes,
        });
        clear_all_controls.set_outcome(ThumbnailScheduleOutcome::Deferred);
        let mut clear_all_service = ApplicationService::new(
            FakeHistory::with_stored_entries(clear_all_entries),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(clear_all_controls.clone())
        .with_thumbnail_recovery_budget(4, observation_bytes.saturating_mul(4));
        assert!(clear_all_service.resume_thumbnail_generation().is_empty());
        assert_eq!(clear_all_service.pending_thumbnail_recovery_len(), 4);
        assert_eq!(
            clear_all_service.handle(UiCommand::ClearAll),
            vec![UiEvent::ClearAllConfirmationRequired]
        );
        clear_all_service.handle(UiCommand::ConfirmClearAll);
        assert_eq!(clear_all_service.pending_thumbnail_recovery_len(), 0);
        assert!(!clear_all_service.has_pending_thumbnail_recovery());
        let attempts_before_clear_all = clear_all_controls.attempts.lock().unwrap().len();
        assert!(clear_all_service.advance_thumbnail_recovery().is_empty());
        assert_eq!(
            clear_all_controls.attempts.lock().unwrap().len(),
            attempts_before_clear_all
        );

        let retention_entries = (1..=4i64)
            .map(|id| {
                (
                    ClipRecord {
                        id,
                        kind: ClipKind::Image,
                        preview: format!("retained-{id}"),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: id,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    test_image_observation(vec![id as u8; 64], id).representations,
                )
            })
            .collect::<Vec<_>>();
        let retention_controls = ControlledThumbnail::new();
        retention_controls.set_capacity(ThumbnailRecoveryCapacity::Open {
            remaining_entries: 1,
            remaining_bytes: observation_bytes,
        });
        retention_controls.set_outcome(ThumbnailScheduleOutcome::Deferred);
        let history = FakeHistory::with_stored_entries(retention_entries)
            .with_retention_policy(crate::history::RetentionPolicy::new(2, 100_000))
            .with_retention_now(1_000);
        let mut retention_service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(retention_controls.clone())
        .with_thumbnail_recovery_budget(4, observation_bytes.saturating_mul(4));
        assert!(retention_service.resume_thumbnail_generation().is_empty());
        assert_eq!(retention_service.pending_thumbnail_recovery_len(), 4);
        let retention_events = retention_service.run_retention_maintenance();
        assert_eq!(
            retention_events,
            vec![
                UiEvent::ClipboardDeleted { id: 1 },
                UiEvent::ClipboardDeleted { id: 2 },
            ]
        );
        assert_eq!(retention_service.pending_thumbnail_recovery_len(), 2);
        assert!(retention_service.thumbnail_key(1).is_none());
        assert!(retention_service.thumbnail_key(2).is_none());
    }

    /// 关闭恢复队列后应静默停止推进，真实调度失败仍输出脱敏降级报告
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn closed_recovery_queue_stops_silently_while_real_failures_report_redacted() {
        let entries = (1..=3i64)
            .map(|id| {
                (
                    ClipRecord {
                        id,
                        kind: ClipKind::Image,
                        preview: format!("close-{id}"),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: id,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    test_image_observation(vec![id as u8; 64], id).representations,
                )
            })
            .collect::<Vec<_>>();
        let observation_bytes =
            ClipboardObservation::with_representations(entries[0].1.clone(), None, 0).size_bytes();
        let controls = ControlledThumbnail::new();
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let mut service = ApplicationService::new(
            FakeHistory::with_stored_entries(entries),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(controls.clone())
        .with_thumbnail_recovery_budget(1, observation_bytes)
        .with_diagnostics(diagnostics)
        .with_notifications(notifications);

        let first = service.resume_thumbnail_generation();
        assert_eq!(first.len(), 1);
        assert!(service.has_pending_thumbnail_recovery());
        controls.set_capacity(ThumbnailRecoveryCapacity::Closed);
        assert!(service.advance_thumbnail_recovery().is_empty());
        assert!(service.advance_thumbnail_recovery().is_empty());
        assert!(!service.has_pending_thumbnail_recovery());
        assert_eq!(controls.scheduled.lock().unwrap().len(), 1);
        controls.set_capacity(ThumbnailRecoveryCapacity::Open {
            remaining_entries: usize::MAX,
            remaining_bytes: usize::MAX,
        });
        assert!(service.advance_thumbnail_recovery().is_empty());
        assert_eq!(controls.scheduled.lock().unwrap().len(), 1);
        assert!(diagnostic_events.lock().unwrap().is_empty());
        assert!(notification_events.lock().unwrap().is_empty());

        let failing_controls = ControlledThumbnail::new();
        failing_controls.set_failure(Some(PortError::new(
            "thumbnail_schedule_failed",
            "secret-pixels at /private/example/image.png",
        )));
        let failing_diagnostics = FakeDiagnostics::default();
        let failing_diagnostic_events = Arc::clone(&failing_diagnostics.events);
        let failing_notifications = FakeNotifications::default();
        let failing_notification_events = Arc::clone(&failing_notifications.notifications);
        let mut failing_service = ApplicationService::new(
            FakeHistory::with_record(ClipRecord {
                id: 1,
                kind: ClipKind::Image,
                preview: "failure".into(),
                plain_text: None,
                source_app: None,
                created_at_ms: 1,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            }),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(failing_controls.clone())
        .with_diagnostics(failing_diagnostics)
        .with_notifications(failing_notifications);
        failing_service
            .history_service()
            .capture_with_representations(&test_image_observation(vec![9; 32], 1))
            .unwrap();

        assert!(failing_service.resume_thumbnail_generation().is_empty());
        assert_eq!(failing_controls.attempts.lock().unwrap().len(), 1);
        assert!(failing_controls.scheduled.lock().unwrap().is_empty());
        let diagnostics = failing_diagnostic_events.lock().unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "thumbnail_schedule_failed");
        assert_eq!(
            diagnostics[0].message,
            "缩略图任务已降级，剪切板历史仍会保存"
        );
        assert!(!diagnostics[0].message.contains("secret-pixels"));
        assert!(!diagnostics[0].message.contains("/private/example"));
        let notifications = failing_notification_events.lock().unwrap();
        assert_eq!(notifications.len(), 1);
        assert_eq!(notifications[0].code, "thumbnail_degraded");
        assert_eq!(
            notifications[0].message,
            "图片缩略图暂时不可用，剪切板历史仍已保存"
        );
        assert!(!notifications[0].message.contains("secret-pixels"));
    }

    /// 验证异步缩略图存储生成有界 PNG 缩略图
    #[test]
    fn asynchronous_thumbnail_store_generates_a_bounded_png_thumbnail() {
        let mut source = image::RgbaImage::new(640, 480);
        for pixel in source.pixels_mut() {
            *pixel = image::Rgba([12, 34, 56, 255]);
        }
        let mut encoded = Vec::new();
        image::DynamicImage::ImageRgba8(source)
            .write_to(
                &mut std::io::Cursor::new(&mut encoded),
                image::ImageFormat::Png,
            )
            .unwrap();
        let observation = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: encoded,
            }]),
            None,
            1,
        );
        let store = AsyncThumbnailStore::new(1);
        let cache = store.cache();
        let key = ThumbnailCache::key(&observation).unwrap();
        let mut port = store;

        port.schedule(&observation).unwrap();
        assert!(cache.wait_for_keys(std::slice::from_ref(&key), Duration::from_secs(5)));
        let artifact = cache.get(&key).expect("后台 worker 应生成缩略图");
        let decoded = image::load_from_memory(&artifact.data).unwrap();
        assert_eq!(artifact.mime_type, "image/png");
        assert_eq!((artifact.width, artifact.height), decoded.dimensions());
        assert!(artifact.width <= 256);
        assert!(artifact.height <= 256);
    }

    /// macOS 会保存 image/tiff 表示，缩略图 worker 必须同样能解码 TIFF
    #[test]
    fn asynchronous_thumbnail_store_generates_thumbnail_for_tiff_representations() {
        let mut source = image::RgbaImage::new(320, 240);
        for pixel in source.pixels_mut() {
            *pixel = image::Rgba([90, 40, 10, 255]);
        }
        let mut encoded = Vec::new();
        image::DynamicImage::ImageRgba8(source)
            .write_to(
                &mut std::io::Cursor::new(&mut encoded),
                image::ImageFormat::Tiff,
            )
            .unwrap();
        let observation = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/tiff".into(),
                data: encoded,
            }]),
            None,
            2,
        );
        let store = AsyncThumbnailStore::new(1);
        let cache = store.cache();
        let key = ThumbnailCache::key(&observation).unwrap();
        let mut port = store;

        port.schedule(&observation).unwrap();
        assert!(cache.wait_for_keys(std::slice::from_ref(&key), Duration::from_secs(5)));
        let artifact = cache.get(&key).expect("TIFF 表示也应生成缩略图");
        assert_eq!(artifact.mime_type, "image/png");
        assert!(artifact.width <= 256);
    }

    /// 验证异步缩略图存储不缓存敏感图片
    #[test]
    fn asynchronous_thumbnail_store_does_not_cache_sensitive_images() {
        let observation = ClipboardObservation::with_representations_and_sensitive_state(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![0, 1, 2, 3],
            }]),
            None,
            1,
            SensitiveState::Excluded,
        );
        let store = AsyncThumbnailStore::new(1);
        let cache = store.cache();
        let key = ThumbnailCache::key(&observation).unwrap();
        let mut port = store;

        port.schedule(&observation).unwrap();
        assert!(cache.get(&key).is_none());
    }

    /// 重启恢复队列应保持调度顺序并合并重复图片任务
    #[test]
    fn recovery_queue_preserves_order_and_deduplicates_images() {
        let generated = Arc::new(Mutex::new(Vec::new()));
        let generated_keys = Arc::clone(&generated);
        let mut store = AsyncThumbnailStore::new_with_generator(2, move |observation| {
            let key = ThumbnailCache::key(observation)?;
            generated_keys
                .lock()
                .expect("测试锁不应失败")
                .push(key.clone());
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 8,
                height: 8,
            })
        });
        let cache = store.cache();
        let first = test_image_observation(vec![1, 2, 3], 1);
        let second = test_image_observation(vec![4, 5, 6], 2);
        let third = test_image_observation(vec![7, 8, 9], 3);
        let keys =
            [&first, &second, &third].map(|observation| ThumbnailCache::key(observation).unwrap());

        store.schedule_recovery(&first).unwrap();
        store.schedule_recovery(&second).unwrap();
        store.schedule_recovery(&second).unwrap();
        store.schedule_recovery(&third).unwrap();

        assert!(cache.wait_for_keys(&keys, Duration::from_secs(5)));
        assert_eq!(*generated.lock().expect("测试锁不应失败"), keys.to_vec());
    }

    /// 纯文本等没有图片缓存键的观察不得占用实时缩略图队列或触发后台生成
    #[test]
    fn live_thumbnail_schedule_skips_observations_without_image_cache_key() {
        let generated = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&generated);
        let store = AsyncThumbnailStore::new_with_generator(1, move |observation| {
            seen.lock()
                .expect("测试锁不应失败")
                .push(observation.clone());
            let key = ThumbnailCache::key(observation)?;
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 4,
                height: 4,
            })
        });
        let cache = store.cache();
        let image = test_image_observation(vec![9, 8, 7], 10);
        let image_key = ThumbnailCache::key(&image).unwrap();
        let mut store = store;

        store
            .schedule(&ClipboardObservation::new("纯文本不生成缩略图", None, 10))
            .unwrap();
        store.schedule(&image).unwrap();

        assert!(cache.wait_for_keys(&[image_key], Duration::from_secs(5)));
        let observations = generated.lock().expect("测试锁不应失败");
        assert_eq!(observations.len(), 1);
        assert!(ThumbnailCache::key(&observations[0]).is_some());
    }

    /// 异步存储的直接同步生成必须真正写入缓存，而不是返回空成功
    #[test]
    fn async_thumbnail_generate_writes_cache_synchronously() {
        let mut store = AsyncThumbnailStore::new_with_generator(1, |observation| {
            let key = ThumbnailCache::key(observation)?;
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 4,
                height: 4,
            })
        });
        let cache = store.cache();
        let image = test_image_observation(vec![1, 1, 2, 3], 11);
        let key = ThumbnailCache::key(&image).unwrap();

        store.generate(&image).unwrap();

        assert!(cache.get(&key).is_some());
    }

    /// 禁用缩略图端口不得用成功结果伪装同步生成
    #[test]
    fn disabled_thumbnail_generate_reports_unavailable_instead_of_noop_success() {
        let mut thumbnail = NoopThumbnail;
        let error = thumbnail
            .generate(&ClipboardObservation::new("text", None, 1))
            .expect_err("未接入生成后端时必须返回错误");

        assert_eq!(error.code, "thumbnail_generation_unavailable");
    }

    /// 实时队列满时异步缩略图端口应保持稳定错误语义且不丢失恢复任务
    #[test]
    fn live_thumbnail_schedule_reports_queue_full_while_recovery_still_enqueues() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let mut store = AsyncThumbnailStore::new_with_generator(1, move |observation| {
            let key = ThumbnailCache::key(observation)?;
            let _ = started_tx.send(());
            let _ = release_rx.lock().expect("测试锁不应失败").recv();
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 4,
                height: 4,
            })
        });
        let cache = store.cache();
        let first = test_image_observation(vec![1], 1);
        let second = test_image_observation(vec![2], 2);
        let third = test_image_observation(vec![3], 3);
        let recovery = test_image_observation(vec![4], 4);
        let first_key = ThumbnailCache::key(&first).unwrap();
        let second_key = ThumbnailCache::key(&second).unwrap();
        let recovery_key = ThumbnailCache::key(&recovery).unwrap();

        store.schedule(&first).unwrap();
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        store.schedule(&second).unwrap();
        let error = store.schedule(&third).unwrap_err();
        assert_eq!(error.code, "thumbnail_schedule_failed");
        assert_eq!(error.message, "缩略图后台队列已满");
        assert!(store.schedule_recovery(&recovery).is_ok());

        release_tx.send(()).unwrap();
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        release_tx.send(()).unwrap();
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());
        release_tx.send(()).unwrap();
        assert!(cache.wait_for_keys(
            &[first_key, second_key, recovery_key],
            Duration::from_secs(5)
        ));
    }

    /// 销毁异步缩略图端口不应等待阻塞中的后台生成任务
    #[test]
    fn dropping_async_thumbnail_store_does_not_wait_for_blocked_worker() {
        /// 在析构时通知后台任务退出的测试信号
        ///
        /// @author LumaClip Contributors
        /// @since 2026-12-28
        struct ExitSignal(std::sync::mpsc::Sender<()>);

        impl Drop for ExitSignal {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let exit_signal = ExitSignal(exit_tx);
        let mut store = AsyncThumbnailStore::new_with_generator(1, move |observation| {
            let _ = &exit_signal;
            let key = ThumbnailCache::key(observation)?;
            let _ = started_tx.send(());
            let _ = release_rx.lock().expect("测试锁不应失败").recv();
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: key.into_bytes(),
                width: 4,
                height: 4,
            })
        });
        store.schedule(&test_image_observation(vec![9], 1)).unwrap();
        assert!(started_rx.recv_timeout(Duration::from_secs(5)).is_ok());

        let (dropped_tx, dropped_rx) = std::sync::mpsc::channel();
        let drop_thread = std::thread::spawn(move || {
            drop(store);
            let _ = dropped_tx.send(());
        });

        assert!(dropped_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        release_tx.send(()).unwrap();
        drop_thread.join().unwrap();
        assert!(exit_rx.recv_timeout(Duration::from_secs(2)).is_ok());
    }

    /// 缩略图缓存应按条目数和字节上限执行 LRU 淘汰
    #[test]
    fn thumbnail_cache_enforces_entry_and_byte_limits_with_lru_eviction() {
        let cache = ThumbnailCache::new();
        for index in 0..MAX_THUMBNAIL_CACHE_ENTRIES {
            cache.insert(
                format!("entry-{index}"),
                ThumbnailArtifact {
                    mime_type: "image/png".into(),
                    data: vec![index as u8; 16],
                    width: 1,
                    height: 1,
                },
            );
        }
        assert_eq!(cache.len(), MAX_THUMBNAIL_CACHE_ENTRIES);
        assert!(cache.get("entry-0").is_some());
        cache.insert(
            "entry-extra".into(),
            ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: vec![0; 16],
                width: 1,
                height: 1,
            },
        );
        assert_eq!(cache.len(), MAX_THUMBNAIL_CACHE_ENTRIES);
        assert!(cache.get("entry-0").is_some());
        assert!(cache.get("entry-1").is_none());
        assert!(cache.get("entry-extra").is_some());

        let byte_cache = ThumbnailCache::new();
        for index in 0..40 {
            byte_cache.insert(
                format!("large-{index}"),
                ThumbnailArtifact {
                    mime_type: "image/png".into(),
                    data: vec![index as u8; 1_000_000],
                    width: 256,
                    height: 256,
                },
            );
        }
        assert!(byte_cache.len() < 40);
        assert!(byte_cache.len() <= MAX_THUMBNAIL_CACHE_ENTRIES);
        assert!(byte_cache.byte_len() <= MAX_THUMBNAIL_CACHE_BYTES);
        assert!(byte_cache.get("large-0").is_none());
        assert!(byte_cache.get("large-39").is_some());
    }

    /// 删除与批量删除历史条目时应失效应用服务持有的缩略图缓存
    #[test]
    fn delete_and_batch_delete_invalidate_thumbnail_cache() {
        let store = AsyncThumbnailStore::new_with_generator(32, fake_thumbnail_generator);
        let cache = store.cache();
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store);
        let observations = [
            test_image_observation(vec![10, 1], 1),
            test_image_observation(vec![10, 2], 2),
            test_image_observation(vec![10, 3], 3),
        ];
        let mut ids = Vec::new();
        let mut keys = Vec::new();
        for observation in &observations {
            keys.push(ThumbnailCache::key(observation).unwrap());
            let events = service.capture(observation.clone());
            let id = match &events[0] {
                UiEvent::ClipboardAdded(record) => record.id,
                other => panic!("应产生新增事件，实际为 {other:?}"),
            };
            ids.push(id);
        }
        assert!(cache.wait_for_keys(&keys, Duration::from_secs(5)));

        assert_eq!(
            service.handle(UiCommand::Delete { id: ids[0] }),
            vec![
                UiEvent::ClipboardDeleted { id: ids[0] },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert!(cache.get(&keys[0]).is_none());
        assert!(cache.get(&keys[1]).is_some());

        assert_eq!(
            service.handle(UiCommand::DeleteMany {
                ids: vec![ids[1], ids[2]]
            }),
            vec![
                UiEvent::ClipboardDeleted { id: ids[1] },
                UiEvent::ClipboardDeleted { id: ids[2] },
                UiEvent::DeleteUndoAvailable { count: 2 },
            ]
        );
        assert!(cache.get(&keys[1]).is_none());
        assert!(cache.get(&keys[2]).is_none());
    }

    /// 清理普通历史与清空全部历史时应失效对应缩略图缓存
    #[test]
    fn clear_history_and_clear_all_invalidate_thumbnail_cache() {
        let store = AsyncThumbnailStore::new_with_generator(32, fake_thumbnail_generator);
        let cache = store.cache();
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store);
        let pinned_observation = test_image_observation(vec![20, 1], 1);
        let unpinned_observation = test_image_observation(vec![20, 2], 2);
        let pinned_key = ThumbnailCache::key(&pinned_observation).unwrap();
        let unpinned_key = ThumbnailCache::key(&unpinned_observation).unwrap();
        let pinned_id = match &service.capture(pinned_observation)[0] {
            UiEvent::ClipboardAdded(record) => record.id,
            other => panic!("应产生新增事件，实际为 {other:?}"),
        };
        let unpinned_id = match &service.capture(unpinned_observation)[0] {
            UiEvent::ClipboardAdded(record) => record.id,
            other => panic!("应产生新增事件，实际为 {other:?}"),
        };
        assert!(cache.wait_for_keys(
            &[pinned_key.clone(), unpinned_key.clone()],
            Duration::from_secs(5)
        ));
        service.handle(UiCommand::TogglePinned { id: pinned_id });

        assert_eq!(
            service.handle(UiCommand::ClearHistory),
            vec![UiEvent::ClipboardDeleted { id: unpinned_id }]
        );
        assert!(cache.get(&pinned_key).is_some());
        assert!(cache.get(&unpinned_key).is_none());

        assert_eq!(
            service.handle(UiCommand::ClearAll),
            vec![UiEvent::ClearAllConfirmationRequired]
        );
        assert_eq!(
            service.handle(UiCommand::ConfirmClearAll),
            vec![UiEvent::ClipboardDeleted { id: pinned_id }]
        );
        assert!(cache.get(&pinned_key).is_none());
    }

    /// 自动保留清理删除条目时应失效对应缩略图缓存
    #[test]
    fn retention_cleanup_invalidates_thumbnail_cache() {
        use crate::history::RetentionPolicy;

        let history = FakeHistory::default()
            .with_retention_policy(RetentionPolicy::new(100, 500))
            .with_retention_now(1_000);
        let store = AsyncThumbnailStore::new_with_generator(32, fake_thumbnail_generator);
        let cache = store.cache();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store);
        let fresh_observation = test_image_observation(vec![30, 1], 900);
        let expired_observation = test_image_observation(vec![30, 2], 100);
        let fresh_key = ThumbnailCache::key(&fresh_observation).unwrap();
        let expired_key = ThumbnailCache::key(&expired_observation).unwrap();
        let _ = service.capture(fresh_observation);
        let expired_id = match &service.capture(expired_observation)[0] {
            UiEvent::ClipboardAdded(record) => record.id,
            other => panic!("应产生新增事件，实际为 {other:?}"),
        };
        assert!(cache.wait_for_keys(
            &[fresh_key.clone(), expired_key.clone()],
            Duration::from_secs(5)
        ));

        assert_eq!(
            service.run_retention_maintenance(),
            vec![UiEvent::ClipboardDeleted { id: expired_id }]
        );
        assert!(cache.get(&fresh_key).is_some());
        assert!(cache.get(&expired_key).is_none());
    }

    /// 采集内联淘汰应失效被删条目的缩略图并保留共享键与固定条目缓存
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn capture_inline_eviction_invalidates_thumbnails_and_preserves_shared_keys() {
        use crate::history::RetentionPolicy;

        let shared = test_image_observation(vec![61, 1], 100);
        let unique = test_image_observation(vec![61, 2], 200);
        let shared_key = ThumbnailCache::key(&shared).unwrap();
        let unique_key = ThumbnailCache::key(&unique).unwrap();
        let entries = vec![
            (
                ClipRecord {
                    id: 1,
                    kind: ClipKind::Image,
                    preview: "evicted-shared".into(),
                    plain_text: None,
                    source_app: None,
                    created_at_ms: 100,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                },
                shared.representations.clone(),
            ),
            (
                ClipRecord {
                    id: 2,
                    kind: ClipKind::Image,
                    preview: "pinned-shared".into(),
                    plain_text: None,
                    source_app: None,
                    created_at_ms: 150,
                    last_used_at_ms: None,
                    pinned: true,
                    sensitive: SensitiveState::Normal,
                },
                shared.representations.clone(),
            ),
            (
                ClipRecord {
                    id: 3,
                    kind: ClipKind::Image,
                    preview: "evicted-unique".into(),
                    plain_text: None,
                    source_app: None,
                    created_at_ms: 200,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                },
                unique.representations.clone(),
            ),
        ];
        let history = FakeHistory::with_stored_entries(entries)
            .with_retention_policy(RetentionPolicy::new(1, 30_000));
        let store = AsyncThumbnailStore::new_with_generator(8, fake_thumbnail_generator);
        let cache = store.cache();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store);
        let resumed = service.resume_thumbnail_generation();
        assert_eq!(resumed.len(), 3);
        assert!(cache.wait_for_keys(
            &[shared_key.clone(), unique_key.clone()],
            Duration::from_secs(5)
        ));
        assert_eq!(service.thumbnail_key(1), Some(shared_key.as_str()));
        assert_eq!(service.thumbnail_key(2), Some(shared_key.as_str()));
        assert_eq!(service.thumbnail_key(3), Some(unique_key.as_str()));

        let incoming = test_image_observation(vec![61, 3], 300);
        let incoming_key = ThumbnailCache::key(&incoming).unwrap();
        let events = service.capture(incoming);

        assert_eq!(events.len(), 3);
        assert!(matches!(&events[0], UiEvent::ClipboardAdded(record) if record.id == 4));
        assert_eq!(
            &events[1..],
            &[
                UiEvent::ClipboardDeleted { id: 1 },
                UiEvent::ClipboardDeleted { id: 3 },
            ]
        );
        assert!(service.thumbnail_key(1).is_none());
        assert!(service.thumbnail_key(3).is_none());
        assert_eq!(service.thumbnail_key(2), Some(shared_key.as_str()));
        assert_eq!(service.thumbnail_key(4), Some(incoming_key.as_str()));
        assert!(
            cache.get(&shared_key).is_some(),
            "共享缓存键仍由固定条目引用，不应被失效"
        );
        assert!(
            cache.get(&unique_key).is_none(),
            "仅被淘汰条目引用的缩略图缓存应被失效"
        );
        assert!(cache.wait_for_keys(std::slice::from_ref(&incoming_key), Duration::from_secs(5)));
        assert!(cache.get(&incoming_key).is_some());
        assert!(service
            .history_service()
            .get(2)
            .unwrap()
            .is_some_and(|record| record.pinned));
        assert!(service.history_service().get(1).unwrap().is_none());
        assert!(service.history_service().get(3).unwrap().is_none());
    }

    /// 采集内联淘汰应作废旧删除撤销槽并发出删除与撤销不可用事件
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn capture_inline_eviction_invalidates_delete_undo_slot() {
        use crate::history::RetentionPolicy;

        let history = FakeHistory::with_records([test_record(1), test_record(2)])
            .with_retention_policy(RetentionPolicy::new(1, 30_000));
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        assert_eq!(
            service.handle(UiCommand::Delete { id: 2 }),
            vec![
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );

        let events = service.capture(ClipboardObservation::new("item-3", None, 300));

        assert_eq!(events.len(), 3);
        assert!(matches!(&events[0], UiEvent::ClipboardAdded(record) if record.id == 3));
        assert_eq!(
            &events[1..],
            &[
                UiEvent::ClipboardDeleted { id: 1 },
                UiEvent::DeleteUndoUnavailable,
            ]
        );
        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
        assert!(service.history_service().get(1).unwrap().is_none());
        assert!(service.history_service().get(2).unwrap().is_none());
    }

    /// 新捕获被自身保留策略立即淘汰时不得登记或调度缩略图
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn capture_immediate_self_eviction_leaves_no_thumbnail_state() {
        use crate::history::RetentionPolicy;

        let history = FakeHistory::default().with_retention_policy(RetentionPolicy::new(0, 30_000));
        let controls = ControlledThumbnail::new();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(controls.clone());
        let observation = test_image_observation(vec![71, 1], 100);

        let events = service.capture(observation);

        assert_eq!(events, vec![UiEvent::ClipboardDeleted { id: 1 }]);
        assert!(service.thumbnail_key(1).is_none());
        assert!(controls.scheduled.lock().unwrap().is_empty());
        assert!(controls.attempts.lock().unwrap().is_empty());
        assert!(!service.has_pending_thumbnail_recovery());
        assert_eq!(service.pending_thumbnail_recovery_len(), 0);
        assert!(service.resume_thumbnail_generation().is_empty());
        assert!(controls.scheduled.lock().unwrap().is_empty());
    }

    /// 验证超大观察结果在进入历史和缩略图调度前被拒绝
    #[test]
    fn oversized_observation_is_rejected_before_history_or_thumbnail_schedule() {
        let path = test_history_path("oversized-observation");
        let thumbnail = FakeThumbnail::default();
        let observations = Arc::clone(&thumbnail.observations);
        let history = PersistentHistory::open(&path).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(thumbnail);

        let observation = ClipboardObservation::new(
            "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES.saturating_add(1)),
            None,
            1,
        );
        assert!(observation.exceeds_size_limit());
        assert_eq!(
            service.capture(observation),
            vec![UiEvent::Error {
                code: ErrorCode::ClipboardSizeLimitExceeded,
            }]
        );
        assert!(observations.lock().unwrap().is_empty());
        assert!(service
            .history_service()
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap()
            .items
            .is_empty());
        let _ = fs::remove_file(path);
    }

    /// 验证超限敏感输入先返回大小错误，不进入正文敏感扫描
    #[test]
    fn oversized_sensitive_input_returns_size_error_before_sensitive_scan() {
        let path = test_history_path("oversized-sensitive-order");
        let history = PersistentHistory::open(&path).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let excluded_oversized = ClipboardObservation::with_sensitive_state(
            "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES.saturating_add(1)),
            None,
            0,
            SensitiveState::Excluded,
        );
        assert!(excluded_oversized.exceeds_size_limit());
        assert!(
            service.capture(excluded_oversized).is_empty(),
            "显式敏感状态必须先于大小检查排除可疑内容"
        );
        let oversized_text = format!(
            "token=do-not-store-{}",
            "a".repeat(MAX_CLIPBOARD_OBJECT_BYTES)
        );
        let observation = ClipboardObservation::new(oversized_text, None, 1);
        assert!(observation.exceeds_size_limit());

        assert_eq!(
            service.capture(observation),
            vec![UiEvent::Error {
                code: ErrorCode::ClipboardSizeLimitExceeded,
            }]
        );

        let history_path = test_history_path("oversized-sensitive-order-history");
        let mut history = PersistentHistory::open(&history_path).unwrap();
        let oversized_rtf = format!(
            "{{\\rtf1 token=do-not-store {}}}",
            "b".repeat(MAX_CLIPBOARD_OBJECT_BYTES)
        );
        let observation = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: oversized_rtf.into_bytes(),
            }]),
            None,
            1,
        );
        assert!(observation.exceeds_size_limit());
        let excluded_observation = ClipboardObservation::with_representations_and_sensitive_state(
            ClipboardRepresentations::new([ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: format!(
                    "{{\\rtf1 token=do-not-store {}}}",
                    "b".repeat(MAX_CLIPBOARD_OBJECT_BYTES)
                )
                .into_bytes(),
            }]),
            None,
            0,
            SensitiveState::Excluded,
        );
        assert!(excluded_observation.exceeds_size_limit());
        assert_eq!(
            history.capture(&excluded_observation).unwrap(),
            CaptureResult::Ignored,
            "历史层显式敏感状态必须先于大小检查排除可疑内容"
        );
        let error = history
            .capture(&observation)
            .expect_err("超限 RTF 必须先返回大小错误");
        assert_eq!(error.code, CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&history_path);
    }

    /// 验证 HTML 预览只输出安全的纯文本并移除脚本内容
    #[test]
    fn html_preview_is_plain_text_and_strips_script_with_attributes() {
        let representations = ClipboardRepresentations::new([ClipboardRepresentation::Html(
            "<h1>Hello</h1><script type=\"text/javascript\">alert(1)</script> world".into(),
        )]);
        assert_eq!(
            representations.preview_source().as_deref(),
            Some("Hello world")
        );
    }

    /// 验证仅含 RTF 的表示不会把控制字和字体表展示到预览中
    #[test]
    fn rtf_only_preview_extracts_visible_plain_text() {
        let representations =
            ClipboardRepresentations::new([ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1\ansi\deff0{\fonttbl{\f0 Helvetica;}}{\colortbl;\red0\green0\blue0;}\pard\f0\fs24 Hello RTF\par}".to_vec(),
            }]);

        assert_eq!(
            representations.preview_source().as_deref(),
            Some("Hello RTF")
        );
    }

    /// 验证 RTF 预览会跳过隐藏目标组并保留嵌套组、换行、制表符与转义字符
    #[test]
    fn rtf_preview_handles_nested_groups_breaks_tabs_and_escapes() {
        let representations =
            ClipboardRepresentations::new([ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1\ansi{\info{\title hidden}}{\*\generator hidden} before {\b bold {\i nested}} after\par next\line line\tab col \ul underline\} done \{brace\} \\ slash \~space}".to_vec(),
            }]);

        assert_eq!(
            representations.preview_source().as_deref(),
            Some("before bold nested after next line col underline} done {brace} \\ slash space")
        );
    }

    /// 验证 RTF 预览会解码常见十六进制转义与有符号 Unicode 转义
    #[test]
    fn rtf_preview_decodes_hex_and_unicode_escapes() {
        let representations = ClipboardRepresentations::new([ClipboardRepresentation::RichText {
            mime_type: "text/rtf".into(),
            data: br"{\rtf1 caf\'e9 \'93quoted\'94 \u20320?\u22909?\u-10179?\u-8704?}".to_vec(),
        }]);

        assert_eq!(
            representations.preview_source().as_deref(),
            Some("café “quoted” 你好😀")
        );
    }

    /// 验证深嵌套 RTF 达到固定深度上界后立即停止解析
    #[test]
    fn deeply_nested_rtf_stops_at_fixed_depth_bound() {
        let mut data = Vec::new();
        data.extend(std::iter::repeat_n(b'{', 4096));
        data.extend_from_slice(b"hidden-after-depth-bound");
        data.extend(std::iter::repeat_n(b'}', 4096));

        let output = sanitize_rtf(&data);

        assert!(
            output.is_empty(),
            "超过深度上界后不应继续解析并输出后续文本：{output}"
        );
    }

    /// 验证 RTF 可见输出长度具有固定上界
    #[test]
    fn rtf_output_is_capped_at_fixed_limit() {
        let mut data = b"{\\rtf1 ".to_vec();
        data.extend(std::iter::repeat_n(b'a', 2 * 1024 * 1024));
        data.extend_from_slice(b"}");

        let output = sanitize_rtf(&data);

        assert!(
            output.len() <= 1024 * 1024,
            "RTF 可见输出超过固定上限：{}",
            output.len()
        );
    }

    /// 验证 HTML 预览解码完整 ASCII 标点命名实体且不暴露脚本内容
    #[test]
    fn html_preview_decodes_named_entities_without_exposing_script() {
        let representations = ClipboardRepresentations::new([ClipboardRepresentation::Html(
            "<p>plain &lt;text&gt; &amp; lowbar&lowbar;word</p><script>ghp&lowbar;hidden</script>"
                .into(),
        )]);

        assert_eq!(
            representations.preview_source().as_deref(),
            Some("plain <text> & lowbar_word")
        );
    }

    /// 验证 HTML 标准 ASCII 标点命名实体全部可解码并用于拼回令牌
    #[test]
    fn html_named_entity_decoding_covers_ascii_token_punctuation() {
        let mappings = [
            ("Tab", '\t'),
            ("NewLine", '\n'),
            ("excl", '!'),
            ("quot", '"'),
            ("QUOT", '"'),
            ("num", '#'),
            ("dollar", '$'),
            ("percnt", '%'),
            ("amp", '&'),
            ("AMP", '&'),
            ("apos", '\''),
            ("lpar", '('),
            ("rpar", ')'),
            ("ast", '*'),
            ("midast", '*'),
            ("plus", '+'),
            ("comma", ','),
            ("period", '.'),
            ("sol", '/'),
            ("colon", ':'),
            ("semi", ';'),
            ("lt", '<'),
            ("LT", '<'),
            ("equals", '='),
            ("gt", '>'),
            ("GT", '>'),
            ("quest", '?'),
            ("commat", '@'),
            ("lsqb", '['),
            ("lbrack", '['),
            ("bsol", '\\'),
            ("rsqb", ']'),
            ("rbrack", ']'),
            ("Hat", '^'),
            ("lowbar", '_'),
            ("UnderBar", '_'),
            ("grave", '`'),
            ("DiacriticalGrave", '`'),
            ("lcub", '{'),
            ("lbrace", '{'),
            ("verbar", '|'),
            ("vert", '|'),
            ("VerticalLine", '|'),
            ("rcub", '}'),
            ("rbrace", '}'),
            ("hyphen", '-'),
            ("dash", '-'),
        ];
        for (name, expected) in mappings {
            assert_eq!(
                decode_html_entity(name),
                Some(expected),
                "HTML 命名字符引用未完整解码：{name}"
            );
        }
        assert_eq!(
            decode_html_entities("ghp&lowbar;A&period;B&#95;&#x5f;&hyphen;&sol;&colon;"),
            "ghp_A.B__-/:"
        );
        assert_eq!(
            decode_html_entities("ghp&#95K&#x5fG"),
            "ghp_K_G",
            "无分号数字字符引用也应与浏览器解析保持等价"
        );
        let oversized_entity = format!("&{};", "a".repeat(64));
        assert_eq!(
            decode_html_entities(&oversized_entity),
            oversized_entity,
            "超过命名实体候选窗口的文本必须保持原样"
        );
        assert_eq!(decode_html_entity("unknown"), None);
    }

    /// 验证大量无分号实体候选以近线性时间完成且不产生二次耗时
    #[test]
    fn html_entity_decoding_scales_with_large_ampersand_input() {
        let value = "&".repeat(500_000);
        let started = Instant::now();

        let decoded = decode_html_entities(&value);

        assert_eq!(decoded, value);
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "大量无分号 HTML 实体候选解码耗时过长：{:?}",
            started.elapsed()
        );
    }

    /// 验证超过预览输出上限后仍流式解码 RTF 隐藏目标中的十六进制与 Unicode 令牌
    #[test]
    fn rtf_sensitive_scan_decodes_hidden_tokens_after_preview_limit() {
        let prefix_size = MAX_RTF_OUTPUT_BYTES + 4096;
        let hex_encoded = b"ghp_".iter().copied().chain(std::iter::repeat_n(b'K', 32));
        let mut hex_data = b"{\\rtf1\\ansi ".to_vec();
        hex_data.extend(std::iter::repeat_n(b'a', prefix_size));
        hex_data.extend_from_slice(b"{\\info{\\title ");
        for byte in hex_encoded {
            hex_data.extend_from_slice(format!("\\'{byte:02x}").as_bytes());
        }
        hex_data.extend_from_slice(b"}}}");
        assert!(hex_data.len() <= MAX_CLIPBOARD_OBJECT_BYTES);
        assert!(
            rich_text_contains_sensitive("text/rtf", &hex_data),
            "预览上限之后的 RTF 十六进制隐藏令牌必须命中敏感扫描"
        );
        assert!(
            sanitize_rtf(&hex_data).len() <= MAX_RTF_OUTPUT_BYTES,
            "敏感扫描修复不得放宽预览输出上限"
        );

        let mut unicode_data = b"{\\rtf1\\ansi ".to_vec();
        unicode_data.extend(std::iter::repeat_n(b'a', prefix_size));
        unicode_data.extend_from_slice(b"{\\fldinst ");
        for byte in b"ghp_".iter().copied().chain(std::iter::repeat_n(b'K', 32)) {
            unicode_data.extend_from_slice(format!("\\u{}?", u16::from(byte)).as_bytes());
        }
        unicode_data.extend_from_slice(b"}}");
        assert!(unicode_data.len() <= MAX_CLIPBOARD_OBJECT_BYTES);
        assert!(
            rich_text_contains_sensitive("text/rtf", &unicode_data),
            "预览上限之后的 RTF Unicode 隐藏令牌必须命中敏感扫描"
        );
        assert!(
            sanitize_rtf(&unicode_data).len() <= MAX_RTF_OUTPUT_BYTES,
            "敏感扫描修复不得放宽预览输出上限"
        );
    }

    /// 验证达到 RTF 嵌套深度上界后安全扫描保守拒绝而不漏掉深层隐藏令牌
    #[test]
    fn rtf_sensitive_scan_fails_closed_beyond_group_depth_limit() {
        let hex_token = b"ghp_"
            .iter()
            .copied()
            .chain(std::iter::repeat_n(b'K', 32))
            .map(|byte| format!("\\'{byte:02x}"))
            .collect::<String>();
        let unicode_token = b"ghp_"
            .iter()
            .copied()
            .chain(std::iter::repeat_n(b'L', 32))
            .map(|byte| format!("\\u{}?", u16::from(byte)))
            .collect::<String>();
        for hidden_token in [&hex_token, &unicode_token] {
            let mut data = b"{\\rtf1\\ansi ".to_vec();
            data.extend(std::iter::repeat_n(b'{', MAX_RTF_GROUP_DEPTH));
            data.extend_from_slice(b"{\\info{\\title ");
            data.extend_from_slice(hidden_token.as_bytes());
            data.extend_from_slice(b"}}");
            data.extend(std::iter::repeat_n(b'}', MAX_RTF_GROUP_DEPTH));
            data.push(b'}');

            assert!(
                rich_text_contains_sensitive("text/rtf", &data),
                "达到 RTF 嵌套深度上界后必须保守判为敏感"
            );
            assert!(sanitize_rtf(&data).len() <= MAX_RTF_OUTPUT_BYTES);
        }
    }

    /// 验证超过预览上限但没有敏感内容的普通 RTF 不会被保守误判
    #[test]
    fn large_clean_rtf_past_preview_limit_remains_normal() {
        let mut data = b"{\\rtf1\\ansi ".to_vec();
        data.extend(std::iter::repeat_n(b'a', MAX_RTF_OUTPUT_BYTES + 4096));
        data.push(b'}');

        assert!(!rich_text_contains_sensitive("text/rtf", &data));
        assert!(sanitize_rtf(&data).len() <= MAX_RTF_OUTPUT_BYTES);
    }

    /// 验证 16 MiB 全左括号 RTF 输入快速终止且安全扫描保守拒绝
    #[test]
    fn sixteen_megabyte_nested_rtf_terminates_quickly() {
        let data = vec![b'{'; MAX_CLIPBOARD_OBJECT_BYTES];
        let started = Instant::now();

        let output = sanitize_rtf(&data);

        assert!(output.is_empty());
        assert!(
            rich_text_contains_sensitive("text/rtf", &data),
            "超过深度上界的 RTF 在敏感扫描路径必须保守判为敏感"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "深嵌套 RTF 解析或敏感扫描耗时过长：{:?}",
            started.elapsed()
        );
    }

    /// 验证图片、文件和 URI 预览使用与界面语言无关的安全摘要
    #[test]
    fn non_text_preview_includes_safe_type_summary() {
        assert_eq!(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            }])
            .preview_source()
            .as_deref(),
            Some("image/png")
        );
        assert_eq!(
            ClipboardRepresentations::new([ClipboardRepresentation::File {
                name: "report.txt".into(),
                mime_type: Some("text/plain".into()),
                uri: "file:///tmp/report.txt".into(),
            }])
            .preview_source()
            .as_deref(),
            Some("report.txt (text/plain)")
        );
        assert_eq!(
            ClipboardRepresentations::new([ClipboardRepresentation::Uri {
                uri: "https://example.com".into(),
            }])
            .preview_source()
            .as_deref(),
            Some("https://example.com")
        );
    }

    /// 验证多表示预览源按语义优先级解析而不是插入顺序
    #[test]
    fn preview_source_follows_semantic_priority_over_insertion_order() {
        let image_with_others = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("caption".into()),
            ClipboardRepresentation::Uri {
                uri: "https://example.com".into(),
            },
            ClipboardRepresentation::File {
                name: "photo.png".into(),
                mime_type: Some("image/png".into()),
                uri: "file:///tmp/photo.png".into(),
            },
            ClipboardRepresentation::Html("<p>html</p>".into()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1 rtf}".to_vec(),
            },
            ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            },
        ]);
        assert_eq!(
            image_with_others.preview_source().as_deref(),
            Some("image/png")
        );

        let file_with_plain_and_uri = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("/tmp/report.txt".into()),
            ClipboardRepresentation::Uri {
                uri: "file:///tmp/report.txt".into(),
            },
            ClipboardRepresentation::File {
                name: "report.txt".into(),
                mime_type: Some("text/plain".into()),
                uri: "file:///tmp/report.txt".into(),
            },
        ]);
        assert_eq!(
            file_with_plain_and_uri.preview_source().as_deref(),
            Some("report.txt (text/plain)")
        );

        let uri_with_plain_and_html = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("link text".into()),
            ClipboardRepresentation::Html("<a href=\"https://example.com\">link</a>".into()),
            ClipboardRepresentation::Uri {
                uri: "https://example.com/docs".into(),
            },
        ]);
        assert_eq!(
            uri_with_plain_and_html.preview_source().as_deref(),
            Some("https://example.com/docs")
        );
    }

    /// 验证空白纯文本或空 HTML 会回退到更高优先级或后续非空净化富文本，全部为空时返回空串
    #[test]
    fn preview_source_skips_blank_text_and_falls_back_to_empty() {
        let blank_plain_with_html = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("   \t\n  ".into()),
            ClipboardRepresentation::Html("<div><span>Hello HTML</span></div>".into()),
        ]);
        assert_eq!(
            blank_plain_with_html.preview_source().as_deref(),
            Some("Hello HTML")
        );

        let blank_plain_and_html_with_rtf = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText(String::new()),
            ClipboardRepresentation::Html("<script>alert(1)</script>".into()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1\ansi Fallback RTF}".to_vec(),
            },
        ]);
        assert_eq!(
            blank_plain_and_html_with_rtf.preview_source().as_deref(),
            Some("Fallback RTF")
        );

        let all_blank = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("   ".into()),
            ClipboardRepresentation::Html("<p></p>".into()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1}".to_vec(),
            },
        ]);
        assert_eq!(all_blank.preview_source().as_deref(), Some(""));
        assert_eq!(ClipboardRepresentations::new([]).preview_source(), None);
    }

    /// 验证历史失败返回稳定错误事件
    #[test]
    fn history_failure_is_returned_as_stable_error_event() {
        let mut service = ApplicationService::new(
            FakeHistory::default()
                .failing_search(PortError::new("history_unavailable", "历史存储暂时不可用")),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            service.handle(UiCommand::Search(SearchQuery {
                text: "x".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::UnpinnedOnly,
            })),
            vec![UiEvent::Error {
                code: ErrorCode::HistoryUnavailable,
            }]
        );
    }

    /// 验证自动粘贴能力不可用时仍保持写回边界
    #[test]
    fn unavailable_auto_paste_capability_keeps_writeback_boundary() {
        let record = test_record(10);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded(
                "auto_paste",
                CapabilityUnavailableReason::AutoPastePermissionUnavailable,
            ),
        );

        assert_eq!(
            service.handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::Default,
            }),
            vec![
                UiEvent::ClipboardWriteCompleted { id: record.id },
                UiEvent::PasteFailed {
                    id: record.id,
                    reason: PasteFailureReason::AutoPasteUnavailable,
                },
            ]
        );
    }

    /// 验证剪贴板写回失败返回稳定错误且不触发自动粘贴
    #[test]
    fn clipboard_write_failure_becomes_stable_error_without_auto_paste() {
        let record = test_record(9);
        let clipboard = FakeClipboard {
            next_result: Err(PortError::new("clipboard_unavailable", "系统剪切板不可用")),
            ..FakeClipboard::default()
        };
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            clipboard,
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Select {
            id: record.id,
            mode: PasteMode::PlainText,
        });

        assert_eq!(
            events,
            vec![UiEvent::Error {
                code: ErrorCode::ClipboardUnavailable,
            }]
        );
    }

    /// 验证关闭选择器时报告恢复失败但不阻塞关闭
    #[test]
    fn close_picker_reports_restore_failure_without_blocking_close() {
        let foreground = FakeForeground {
            next_result: Err(PortError::new("window_gone", "原前台窗口已关闭")),
            ..FakeForeground::default()
        };
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            foreground,
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            service.handle(UiCommand::ClosePicker),
            vec![UiEvent::Error {
                code: ErrorCode::ForegroundRestoreFailed,
            }]
        );
    }

    /// 验证暂停采集发送状态事件
    #[test]
    fn pause_capture_emits_state_event() {
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            service.handle(UiCommand::PauseCapture { paused: true }),
            vec![UiEvent::CaptureStateChanged { paused: true }]
        );
        assert!(service.capture_paused());
    }

    /// 验证采集添加纯文本并保留来源应用元数据
    #[test]
    fn capture_adds_plain_text_and_keeps_source_application_metadata() {
        let source = SourceApp {
            process_name: "notepad.exe".into(),
            display_name: Some("记事本".into()),
        };
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = service.capture(ClipboardObservation::new(
            "来自记事本的文本",
            Some(source.clone()),
            42,
        ));

        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0],
            UiEvent::ClipboardAdded(ClipRecord {
                id: 1,
                kind: clipboard_domain::ClipKind::Text,
                preview: "来自记事本的文本".into(),
                plain_text: Some("来自记事本的文本".into()),
                source_app: Some(source),
                created_at_ms: 42,
                last_used_at_ms: None,
                pinned: false,
                sensitive: clipboard_domain::SensitiveState::Normal,
            })
        );
    }

    /// 验证采集对 LumaClip 写回只去重一次
    #[test]
    fn capture_deduplicates_lumaclip_writeback_once() {
        let record = test_record(3);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert!(service
            .handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::PlainText,
            })
            .iter()
            .any(|event| matches!(event, UiEvent::PasteCompleted { id } if *id == record.id)));
        assert!(service
            .capture(ClipboardObservation::new("item-3", None, 100))
            .is_empty());
        assert!(matches!(
            service.capture(ClipboardObservation::new("item-3", None, 101))[0],
            UiEvent::ClipboardUpdated(_)
        ));
    }

    /// 验证预计算采集与普通采集在敏感内容、大小限制和来源忽略上保持一致
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn prepared_capture_matches_normal_path_for_sensitive_size_and_ignored_source() {
        let ignored_source = SourceApp {
            process_name: "/Applications/Password Manager.app --hidden".into(),
            display_name: Some("\"/Applications/Password Manager.app\" --hidden".into()),
        };
        let normalized_source = SourceApp {
            process_name: "/Applications/Visual Studio Code.app --wait".into(),
            display_name: Some("\"/Applications/Visual Studio Code.app\" --wait".into()),
        };
        let expected_source = SourceApp {
            process_name: "Visual Studio Code.app".into(),
            display_name: Some("Visual Studio Code.app".into()),
        };
        let oversized_text = format!(
            "token=do-not-store-{}",
            "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES)
        );
        let observations = || {
            vec![
                ClipboardObservation::with_representations_and_sensitive_state(
                    ClipboardRepresentations::from_plain_text("platform-marked"),
                    None,
                    1,
                    SensitiveState::Excluded,
                ),
                ClipboardObservation::with_representations(
                    ClipboardRepresentations::new([ClipboardRepresentation::Html(
                        "<div data-secret=\"token=do-not-store\">visible</div>".into(),
                    )]),
                    None,
                    2,
                ),
                ClipboardObservation::new(oversized_text.clone(), None, 3),
                ClipboardObservation::new("ignored-source", Some(ignored_source.clone()), 4),
                ClipboardObservation::new("kept-source", Some(normalized_source.clone()), 5),
            ]
        };

        let prepared = observations()
            .into_iter()
            .map(|observation| observation.prepare_capture())
            .collect::<Vec<_>>();
        assert!(!prepared[0].contains_sensitive_content);
        assert!(prepared[1].contains_sensitive_content);
        assert_eq!(prepared[1].representation_digest, 0);
        assert!(prepared[2].exceeds_size_limit);
        assert!(!prepared[2].contains_sensitive_content);
        assert_eq!(prepared[2].representation_digest, 0);
        assert_eq!(prepared[4].source_app, Some(expected_source.clone()));

        let run = |precomputed: bool| {
            let mut service = ApplicationService::new(
                FakeHistory::default(),
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            );
            assert_eq!(
                service.set_source_app_ignored("Password Manager.app", true),
                vec![
                    UiEvent::SourceAppIgnoreChanged {
                        process_name: "password manager.app".into(),
                        ignored: true,
                    },
                    UiEvent::IgnoredSourceAppsChanged {
                        apps: vec!["password manager.app".into()],
                    },
                ]
            );
            let events = observations()
                .into_iter()
                .map(|observation| {
                    if precomputed {
                        let prepared = observation.prepare_capture();
                        let sequence = service.capture_sequence().current();
                        service.capture_prepared_at_with_revision(
                            observation,
                            prepared,
                            sequence,
                            None,
                        )
                    } else {
                        service.capture(observation)
                    }
                })
                .collect::<Vec<_>>();
            let records = service
                .history_service()
                .search(&SearchQuery {
                    text: String::new(),
                    offset: 0,
                    limit: 10,
                    kind: None,
                    pinned_filter: PinnedFilter::All,
                })
                .unwrap()
                .items;
            (events, records)
        };

        let (normal_events, normal_records) = run(false);
        let (prepared_events, prepared_records) = run(true);
        assert_eq!(prepared_events, normal_events);
        assert_eq!(prepared_records, normal_records);
        assert!(normal_events[0].is_empty());
        assert!(normal_events[1].is_empty());
        assert_eq!(
            normal_events[2],
            vec![UiEvent::Error {
                code: ErrorCode::ClipboardSizeLimitExceeded,
            }]
        );
        assert!(normal_events[3].is_empty());
        match normal_events[4].as_slice() {
            [UiEvent::ClipboardAdded(record)] => {
                assert_eq!(record.source_app, Some(expected_source));
            }
            other => panic!("预期新增规范化来源条目，实际为 {other:?}"),
        }
        assert_eq!(normal_records.len(), 1);
    }

    /// 验证预计算采集与普通采集对表示分组、去重和顺序语义保持一致
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn prepared_capture_matches_normal_path_for_grouped_representation_dedup() {
        let plain = ClipboardRepresentation::PlainText("same".into());
        let html = ClipboardRepresentation::Html("<b>same</b>".into());
        let image = ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3],
        };
        let first_representations = ClipboardRepresentations::from_groups([
            vec![plain.clone(), html.clone()],
            vec![image.clone()],
        ]);
        let equivalent_representations = ClipboardRepresentations::from_groups([
            vec![image.clone(), image.clone()],
            vec![html.clone(), plain.clone(), plain.clone()],
        ]);
        let regrouped_representations = ClipboardRepresentations::from_groups([
            vec![plain.clone()],
            vec![html.clone(), image.clone()],
        ]);
        let first =
            ClipboardObservation::with_representations(first_representations.clone(), None, 10);
        let equivalent = ClipboardObservation::with_representations(
            equivalent_representations.clone(),
            None,
            20,
        );
        let regrouped =
            ClipboardObservation::with_representations(regrouped_representations, None, 30);
        let first_prepared = first.prepare_capture();
        let equivalent_prepared = equivalent.prepare_capture();
        let regrouped_prepared = regrouped.prepare_capture();

        assert_eq!(
            first_prepared.representation_digest,
            crate::history::representations_digest(&first_representations)
        );
        assert_eq!(
            first_prepared.representation_digest,
            equivalent_prepared.representation_digest
        );
        assert_ne!(
            first_prepared.representation_digest,
            regrouped_prepared.representation_digest
        );

        let run = |precomputed: bool| {
            let mut service = ApplicationService::new(
                FakeHistory::default(),
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            );
            let events = [first.clone(), equivalent.clone(), regrouped.clone()]
                .into_iter()
                .map(|observation| {
                    if precomputed {
                        let prepared = observation.prepare_capture();
                        let sequence = service.capture_sequence().current();
                        service.capture_prepared_at_with_revision(
                            observation,
                            prepared,
                            sequence,
                            None,
                        )
                    } else {
                        service.capture(observation)
                    }
                })
                .collect::<Vec<_>>();
            let records = service
                .history_service()
                .search(&SearchQuery {
                    text: String::new(),
                    offset: 0,
                    limit: 10,
                    kind: None,
                    pinned_filter: PinnedFilter::All,
                })
                .unwrap()
                .items;
            (events, records)
        };

        let (normal_events, normal_records) = run(false);
        let (prepared_events, prepared_records) = run(true);
        assert_eq!(prepared_events, normal_events);
        assert_eq!(prepared_records, normal_records);
        assert!(matches!(
            normal_events[0].as_slice(),
            [UiEvent::ClipboardAdded(record)] if record.id == 1
        ));
        assert!(matches!(
            normal_events[1].as_slice(),
            [UiEvent::ClipboardUpdated(record)] if record.id == 1 && record.created_at_ms == 20
        ));
        assert!(matches!(
            normal_events[2].as_slice(),
            [UiEvent::ClipboardAdded(record)] if record.id == 2
        ));
        assert_eq!(normal_records.len(), 2);
    }

    /// 验证预计算采集与普通采集的写回抑制及早退清理行为保持一致
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-27
    #[test]
    fn prepared_capture_matches_normal_path_for_writeback_suppression() {
        let record = test_record(7);
        let run = |precomputed: bool| {
            let mut service = ApplicationService::new(
                FakeHistory::with_record(record.clone()),
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            );
            service.set_auto_paste_enabled(false);
            let capture = |service: &mut ApplicationService, observation: ClipboardObservation| {
                if precomputed {
                    let prepared = observation.prepare_capture();
                    let sequence = service.capture_sequence().current();
                    service.capture_prepared_at_with_revision(observation, prepared, sequence, None)
                } else {
                    service.capture(observation)
                }
            };

            let first_select = service.handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::Default,
            });
            assert!(first_select.iter().any(
                |event| matches!(event, UiEvent::ClipboardWriteCompleted { id } if *id == record.id)
            ));
            let suppressed = capture(&mut service, ClipboardObservation::new("item-7", None, 100));
            let updated = capture(&mut service, ClipboardObservation::new("item-7", None, 101));

            let second_select = service.handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::Default,
            });
            assert!(second_select.iter().any(
                |event| matches!(event, UiEvent::ClipboardWriteCompleted { id } if *id == record.id)
            ));
            let early_rejected = capture(
                &mut service,
                ClipboardObservation::new("token=do-not-store", None, 102),
            );
            let after_rejection =
                capture(&mut service, ClipboardObservation::new("item-7", None, 103));
            (
                vec![suppressed, updated, early_rejected, after_rejection],
                service
                    .history_service()
                    .get(record.id)
                    .unwrap()
                    .expect("测试条目应保留"),
            )
        };

        let (normal_events, normal_record) = run(false);
        let (prepared_events, prepared_record) = run(true);
        assert_eq!(prepared_events, normal_events);
        assert_eq!(prepared_record, normal_record);
        assert!(normal_events[0].is_empty());
        assert!(matches!(
            normal_events[1].as_slice(),
            [UiEvent::ClipboardUpdated(updated)] if updated.created_at_ms == 101
        ));
        assert!(normal_events[2].is_empty());
        assert!(matches!(
            normal_events[3].as_slice(),
            [UiEvent::ClipboardUpdated(updated)] if updated.created_at_ms == 103
        ));
    }

    /// 验证纯文本观察对象通过表示存储完成采集与搜索
    #[test]
    fn capture_plain_text_observations_deduplicates_and_searches() {
        let path = test_history_path("legacy-plain-text");
        let mut service = ApplicationService::new(
            PersistentHistory::open(&path).unwrap(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let legacy = ClipboardObservation::new;

        assert!(matches!(
            service.capture(legacy("first", None, 1)).as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert!(matches!(
            service.capture(legacy("second", None, 2)).as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert_eq!(
            service
                .history_service()
                .search(&SearchQuery {
                    text: String::new(),
                    offset: 0,
                    limit: 10,
                    kind: None,
                    pinned_filter: PinnedFilter::All,
                })
                .unwrap()
                .total,
            2
        );
        let _ = fs::remove_file(path);
    }

    /// 验证 fake 历史只按等价内容表示集合去重
    #[test]
    fn fake_history_deduplicates_equivalent_representation_sets_only() {
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let observation = |html: &str, timestamp| {
            ClipboardObservation::with_representations(
                ClipboardRepresentations::new([
                    ClipboardRepresentation::PlainText("same".into()),
                    ClipboardRepresentation::Html(html.into()),
                ]),
                None,
                timestamp,
            )
        };

        assert!(matches!(
            service.capture(observation("<b>one</b>", 1)).as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert!(matches!(
            service.capture(observation("<b>two</b>", 2)).as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert!(matches!(
            service.capture(observation("<b>one</b>", 3)).as_slice(),
            [UiEvent::ClipboardUpdated(_)]
        ));
    }

    /// 验证暂停期间捕获被消费且不补录
    #[test]
    fn paused_capture_is_consumed_without_backfill() {
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        service.handle(UiCommand::PauseCapture { paused: true });

        assert!(service
            .capture(ClipboardObservation::new("during-pause", None, 10))
            .is_empty());
        service.handle(UiCommand::PauseCapture { paused: false });
        assert!(service
            .capture(ClipboardObservation::new("after-resume", None, 20))
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardAdded(_))));
    }

    /// 验证敏感捕获在进入历史、缩略图、通知和诊断前被拒绝
    #[test]
    fn sensitive_capture_is_rejected_before_history_thumbnail_notification_or_diagnostic() {
        let path = test_history_path("sensitive");
        let diagnostics = FakeDiagnostics::default();
        let diagnostics_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let thumbnail = FakeThumbnail::default();
        let thumbnail_observations = Arc::clone(&thumbnail.observations);
        let history = PersistentHistory::open(&path).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_diagnostics(diagnostics)
        .with_notifications(notifications)
        .with_thumbnail(thumbnail);

        assert!(service
            .capture(ClipboardObservation::with_sensitive_state(
                "password=do-not-store",
                None,
                50,
                SensitiveState::Excluded,
            ))
            .is_empty());
        assert!(diagnostics_events.lock().unwrap().is_empty());
        assert!(notification_events.lock().unwrap().is_empty());
        assert!(thumbnail_observations.lock().unwrap().is_empty());
        drop(service);

        let mut reopened =
            PersistentHistory::open_with_clock(&path, FixedHistoryClock(100)).unwrap();
        let page = reopened
            .search(&SearchQuery {
                text: "password".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(page.total, 0);
        let _ = fs::remove_file(path);
    }

    /// 验证未携带平台标记的敏感内容也会被拒绝
    #[test]
    fn sensitive_marker_is_rejected_even_without_platform_flag() {
        let mut history = PersistentHistory::open(test_history_path("marker")).unwrap();
        let result = history
            .capture(&ClipboardObservation::new("token=do-not-store", None, 1))
            .unwrap();
        assert_eq!(result, CaptureResult::Ignored);
    }

    /// 验证与令牌前缀相似但长度或结构不足的普通短词不会被误判
    #[test]
    fn short_token_like_words_remain_normal_content() {
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        for (index, text) in [
            "sk-learn to rank search results",
            "desktop-task-runner notes",
            "ghp_short example",
            "AKIA1234 draft",
            "version.eyJ.short",
            "private key rotation notes",
        ]
        .iter()
        .enumerate()
        {
            assert!(
                !service
                    .capture(ClipboardObservation::new(*text, None, index as i64))
                    .is_empty(),
                "普通短词被误判为敏感内容"
            );
        }
    }

    /// 验证长 CSS 类名和设计变量不会被 sk- 规则误判为密钥
    #[test]
    fn sk_prefix_design_tokens_are_not_treated_as_sensitive() {
        for text in [
            "sk-button-primary-large-disabled",
            "sk-design-system-color-surface-primary",
            "sk-button-primary-large-disabled-2",
            "sk-marketing-button-primary-large-disabled",
            "sk-proj-button-primary-large-disabled",
        ] {
            assert!(
                !contains_sensitive_marker(text),
                "普通设计标识符被误判为敏感内容：{text}"
            );
        }
    }

    /// 验证真实 OpenAI 风格的 sk- 随机密钥仍会被识别
    #[test]
    fn realistic_openai_sk_keys_are_detected() {
        let random_body = format!("{}{}{}", "Alpha".repeat(5), "beta".repeat(5), "12345678");
        for sample in [
            format!("sk-{}", random_body.clone()),
            format!("sk-proj-{}", random_body.clone()),
            format!("sk-svcacct-{}", random_body.clone()),
            format!("sk-admin-{}", random_body),
        ] {
            assert!(
                contains_sensitive_marker(&sample),
                "真实 OpenAI 风格密钥未被识别：{sample}"
            );
        }
    }

    /// 验证 macOS 的 RTF-only 敏感令牌会在历史与派生副作用前被排除
    #[test]
    fn macos_rtf_only_sensitive_token_is_excluded_before_side_effects() {
        let path = test_history_path("macos-rtf-sensitive");
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let thumbnail = FakeThumbnail::default();
        let thumbnail_observations = Arc::clone(&thumbnail.observations);
        let history = PersistentHistory::open(&path).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_diagnostics(diagnostics)
        .with_notifications(notifications)
        .with_thumbnail(thumbnail);
        let suffix = "J".repeat(32);
        let rtf = format!("{{\\rtf1\\ansi ghp_\\b {suffix}}}");
        let snapshot = MacClipboardSnapshot::with_representations(
            1,
            ClipboardRepresentations::new([ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: rtf.into_bytes(),
            }]),
            None,
            1,
            SensitiveState::Normal,
        );
        let mut capture = MacTextCapture::new(FakeMacClipboard::default().push_change(snapshot));

        assert!(capture.poll(&mut service).unwrap().is_empty());
        assert!(diagnostic_events.lock().unwrap().is_empty());
        assert!(notification_events.lock().unwrap().is_empty());
        assert!(thumbnail_observations.lock().unwrap().is_empty());
        assert!(service
            .history_service()
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap()
            .items
            .is_empty());
        drop(service);
        let _ = fs::remove_file(path);
    }

    /// 验证来源应用忽略规则持久化并阻止后续采集
    #[test]
    fn ignored_source_app_is_persisted_and_blocks_future_capture() {
        let path = test_history_path("ignored-source");
        let source = SourceApp {
            process_name: "Password.Manager".into(),
            display_name: Some("密码管理器".into()),
        };
        {
            let history =
                PersistentHistory::open_with_clock(&path, FixedHistoryClock(100)).unwrap();
            let mut service = ApplicationService::new(
                history,
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            );
            assert_eq!(
                service.set_source_app_ignored("password.manager", true),
                vec![
                    UiEvent::SourceAppIgnoreChanged {
                        process_name: "password.manager".into(),
                        ignored: true,
                    },
                    UiEvent::IgnoredSourceAppsChanged {
                        apps: vec!["password.manager".into()],
                    },
                ]
            );
            assert!(service
                .capture(ClipboardObservation::new(
                    "secret from manager",
                    Some(source.clone()),
                    1
                ))
                .is_empty());
        }
        let mut reopened =
            PersistentHistory::open_with_clock(&path, FixedHistoryClock(200)).unwrap();
        let result = reopened
            .capture(&ClipboardObservation::new(
                "another secret",
                Some(source),
                2,
            ))
            .unwrap();
        assert_eq!(result, CaptureResult::Ignored);
        let _ = fs::remove_file(path);
    }

    /// 验证来源应用忽略命令会持久化规则并发出状态事件
    #[test]
    fn source_app_ignore_command_updates_persistent_rule_and_emits_state() {
        let path = test_history_path("ignored-source-command");
        let history = PersistentHistory::open(&path).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            service.handle(UiCommand::SetSourceAppIgnored {
                process_name: "/Applications/Password.Manager --private".into(),
                ignored: true,
            }),
            vec![
                UiEvent::SourceAppIgnoreChanged {
                    process_name: "password.manager".into(),
                    ignored: true,
                },
                UiEvent::IgnoredSourceAppsChanged {
                    apps: vec!["password.manager".into()],
                },
            ]
        );
        assert!(service
            .capture(ClipboardObservation::new(
                "secret from manager",
                Some(SourceApp {
                    process_name: "Password.Manager".into(),
                    display_name: None,
                }),
                1,
            ))
            .is_empty());

        let _ = fs::remove_file(path);
    }

    /// 带空格的来源应用名在显示与忽略规则中都必须完整保留
    #[test]
    fn source_app_names_with_spaces_do_not_collide_on_ignore_rules() {
        assert_eq!(
            normalize_source_app_name("Visual Studio Code"),
            "visual studio code"
        );
        assert_eq!(
            normalize_source_app_name("\"/Applications/Visual Studio Code.app\" --wait"),
            "visual studio code.app"
        );
        assert_ne!(
            normalize_source_app_name("Visual Studio Code"),
            normalize_source_app_name("Visual Studio")
        );

        let path = test_history_path("source-app-spaces");
        let mut service = ApplicationService::new(
            PersistentHistory::open(&path).unwrap(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let source = SourceApp {
            process_name: "Visual Studio Code".into(),
            display_name: Some("/Applications/Visual Studio Code.app".into()),
        };
        let events = service.capture(ClipboardObservation::new(
            "editor snippet",
            Some(source.clone()),
            1,
        ));
        match events.as_slice() {
            [UiEvent::ClipboardAdded(record)] => {
                let stored = record.source_app.as_ref().expect("来源应用应被保留");
                assert_eq!(stored.process_name, "Visual Studio Code");
                assert_eq!(
                    stored.display_name.as_deref(),
                    Some("Visual Studio Code.app")
                );
            }
            other => panic!("unexpected events: {other:?}"),
        }
        assert_eq!(
            service.set_source_app_ignored("Visual Studio Code", true),
            vec![
                UiEvent::SourceAppIgnoreChanged {
                    process_name: "visual studio code".into(),
                    ignored: true,
                },
                UiEvent::IgnoredSourceAppsChanged {
                    apps: vec!["visual studio code".into()],
                },
            ]
        );
        assert!(service
            .capture(ClipboardObservation::new("ignored", Some(source), 2))
            .is_empty());
        assert!(matches!(
            service
                .capture(ClipboardObservation::new(
                    "other editor",
                    Some(SourceApp {
                        process_name: "Visual Studio".into(),
                        display_name: None,
                    }),
                    3,
                ))
                .as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));

        for suffix in [
            "",
            ".representations",
            ".ignored-sources",
            ".sqlite",
            ".sqlite-wal",
            ".sqlite-shm",
        ] {
            let mut companion = path.as_os_str().to_os_string();
            companion.push(suffix);
            let _ = fs::remove_file(companion);
        }
    }

    /// 验证来源应用忽略规则支持启动同步、手动添加规范化、幂等重复、空值/非法校验、取消忽略与仅影响未来采集
    #[test]
    fn source_app_ignore_rules_sync_on_startup_and_support_full_lifecycle() {
        let history = FakeHistory::with_ignored_source_apps([
            "/Applications/Bitwarden.app --flag",
            "1Password",
            "1password",
            "   ",
        ]);
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        assert_eq!(
            service.ignored_source_apps(),
            vec!["1password".to_owned(), "bitwarden.app".to_owned()]
        );

        let keepass = SourceApp {
            process_name: "KeePassXC".into(),
            display_name: Some("KeePassXC".into()),
        };
        let added_normal = service.capture(ClipboardObservation::new(
            "existing normal",
            Some(keepass.clone()),
            1,
        ));
        let normal_id = match added_normal.as_slice() {
            [UiEvent::ClipboardAdded(record)] => record.id,
            other => panic!("unexpected events: {other:?}"),
        };
        let added_pinned = service.capture(ClipboardObservation::new(
            "existing pinned",
            Some(keepass.clone()),
            2,
        ));
        let pinned_id = match added_pinned.as_slice() {
            [UiEvent::ClipboardAdded(record)] => record.id,
            other => panic!("unexpected events: {other:?}"),
        };
        service.handle(UiCommand::TogglePinned { id: pinned_id });

        // 手动添加（带路径、引号、参数和大小写差异）
        let events = service.handle(UiCommand::SetSourceAppIgnored {
            process_name: "\"/Applications/KeePassXC\" --minimized".into(),
            ignored: true,
        });
        assert_eq!(
            events,
            vec![
                UiEvent::SourceAppIgnoreChanged {
                    process_name: "keepassxc".into(),
                    ignored: true,
                },
                UiEvent::IgnoredSourceAppsChanged {
                    apps: vec![
                        "1password".into(),
                        "bitwarden.app".into(),
                        "keepassxc".into(),
                    ],
                },
            ]
        );
        assert_eq!(
            service.ignored_source_apps(),
            vec!["1password", "bitwarden.app", "keepassxc"]
        );

        // 重复添加保持幂等
        let duplicate = service.handle(UiCommand::SetSourceAppIgnored {
            process_name: "  KEEPASSXC  ".into(),
            ignored: true,
        });
        assert_eq!(
            duplicate,
            vec![
                UiEvent::SourceAppIgnoreChanged {
                    process_name: "keepassxc".into(),
                    ignored: true,
                },
                UiEvent::IgnoredSourceAppsChanged {
                    apps: vec![
                        "1password".into(),
                        "bitwarden.app".into(),
                        "keepassxc".into(),
                    ],
                },
            ]
        );

        // 空值与非法标识返回强类型 SourceAppInvalid，且不改动规则列表
        for invalid in ["", "   ", "\"\"", "--only-flag", "///", "\\\\\\"] {
            assert_eq!(
                service.handle(UiCommand::SetSourceAppIgnored {
                    process_name: invalid.into(),
                    ignored: true,
                }),
                vec![UiEvent::Error {
                    code: ErrorCode::SourceAppInvalid,
                }]
            );
        }
        assert_eq!(
            service.ignored_source_apps(),
            vec!["1password", "bitwarden.app", "keepassxc"]
        );

        // 仅阻止未来采集，不删除或隐藏已有普通条目与固定条目
        assert!(service
            .capture(ClipboardObservation::new(
                "future secret",
                Some(keepass.clone()),
                3,
            ))
            .is_empty());
        let search_events = service.handle(UiCommand::Search(SearchQuery {
            text: String::new(),
            offset: 0,
            limit: 20,
            kind: None,
            pinned_filter: PinnedFilter::All,
        }));
        match search_events.as_slice() {
            [UiEvent::SearchPage(page)] => {
                let ids: Vec<i64> = page.items.iter().map(|record| record.id).collect();
                assert!(ids.contains(&normal_id));
                assert!(ids.contains(&pinned_id));
                assert_eq!(page.total, 2);
            }
            other => panic!("unexpected search events: {other:?}"),
        }

        // 取消忽略后恢复未来采集
        let unignored = service.handle(UiCommand::SetSourceAppIgnored {
            process_name: "KeePassXC".into(),
            ignored: false,
        });
        assert_eq!(
            unignored,
            vec![
                UiEvent::SourceAppIgnoreChanged {
                    process_name: "keepassxc".into(),
                    ignored: false,
                },
                UiEvent::IgnoredSourceAppsChanged {
                    apps: vec!["1password".into(), "bitwarden.app".into()],
                },
            ]
        );
        assert!(matches!(
            service
                .capture(ClipboardObservation::new(
                    "captured after unignore",
                    Some(keepass),
                    4,
                ))
                .as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
    }

    /// 验证剪贴板不可用时仅报告剪贴板能力失败
    #[test]
    fn unavailable_clipboard_reports_only_clipboard_capability_failure() {
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded(
                "clipboard",
                CapabilityUnavailableReason::ClipboardPermissionUnavailable,
            ),
        );
        assert_eq!(
            service.capture(ClipboardObservation::new("not captured", None, 1)),
            vec![UiEvent::Error {
                code: ErrorCode::ClipboardUnavailable,
            }]
        );
    }

    /// 验证快捷键冲突被报告且不注册替代快捷键
    #[test]
    fn hotkey_conflict_is_reported_without_registering_a_replacement() {
        let hotkey = FakeGlobalHotkey {
            next_result: Err(PortError::new("hotkey_conflict", "快捷键已被占用")),
            ..FakeGlobalHotkey::default()
        };
        let registrations = Arc::clone(&hotkey.registrations);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_hotkey(hotkey);
        assert_eq!(
            service.register_global_hotkey("Cmd+Shift+V"),
            vec![UiEvent::Error {
                code: ErrorCode::HotkeyConflict,
            }]
        );
        assert_eq!(registrations.lock().unwrap().as_slice(), &["Cmd+Shift+V"]);
    }

    /// 上次能力快照不可用或输入无效时，真实端口仍应获得后续重试机会
    #[test]
    fn hotkey_registration_retries_after_invalid_attempt_with_unavailable_snapshot() {
        let hotkey = FakeGlobalHotkey::default().queue_registration_results([
            Err(PortError::new("hotkey_invalid", "快捷键格式无效")),
            Ok(()),
        ]);
        let registrations = Arc::clone(&hotkey.registrations);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded(
                "global_hotkey",
                CapabilityUnavailableReason::HotkeyUnavailable,
            ),
        )
        .with_hotkey(hotkey);

        assert_eq!(
            service.register_global_hotkey("无效快捷键"),
            vec![UiEvent::Error {
                code: ErrorCode::HotkeyInvalid,
            }]
        );
        assert!(service.register_global_hotkey("Ctrl+Alt+L").is_empty());
        assert_eq!(service.registered_hotkey(), Some("Ctrl+Alt+L"));
        assert_eq!(
            registrations.lock().expect("测试锁不应失败").as_slice(),
            &["无效快捷键", "Ctrl+Alt+L"]
        );
    }

    /// 用户明确更换快捷键时应注销旧组合并记录新组合
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn hotkey_replacement_unregisters_previous_shortcut() {
        let hotkey = FakeGlobalHotkey::default();
        let registrations = Arc::clone(&hotkey.registrations);
        let unregisters = Arc::clone(&hotkey.unregisters);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_registered_hotkey("Ctrl+Shift+V")
        .with_hotkey(hotkey);

        assert!(service.replace_global_hotkey("Ctrl+Alt+L").is_empty());
        assert_eq!(service.registered_hotkey(), Some("Ctrl+Alt+L"));
        assert_eq!(*unregisters.lock().expect("测试锁不应失败"), 1);
        assert_eq!(
            registrations.lock().expect("测试锁不应失败").as_slice(),
            &["Ctrl+Alt+L"]
        );
    }

    /// 没有已注册快捷键时，显式替换不应被旧能力快照或空注销阻断
    #[test]
    fn hotkey_replacement_without_registration_ignores_unavailable_snapshot() {
        let hotkey = FakeGlobalHotkey::default();
        let registrations = Arc::clone(&hotkey.registrations);
        let unregisters = Arc::clone(&hotkey.unregisters);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded(
                "global_hotkey",
                CapabilityUnavailableReason::HotkeyUnavailable,
            ),
        )
        .with_hotkey(hotkey);

        assert!(service.replace_global_hotkey("Ctrl+Alt+L").is_empty());
        assert_eq!(service.registered_hotkey(), Some("Ctrl+Alt+L"));
        assert_eq!(*unregisters.lock().expect("测试锁不应失败"), 0);
        assert_eq!(
            registrations.lock().expect("测试锁不应失败").as_slice(),
            &["Ctrl+Alt+L"]
        );
    }

    /// 新快捷键冲突时应恢复旧组合并返回稳定错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-24
    #[test]
    fn hotkey_replacement_conflict_restores_previous_shortcut() {
        let hotkey = FakeGlobalHotkey::default().queue_registration_results([
            Err(PortError::new("hotkey_conflict", "快捷键已被占用")),
            Ok(()),
        ]);
        let registrations = Arc::clone(&hotkey.registrations);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_registered_hotkey("Ctrl+Shift+V")
        .with_hotkey(hotkey);

        assert_eq!(
            service.replace_global_hotkey("Ctrl+Alt+L"),
            vec![UiEvent::Error {
                code: ErrorCode::HotkeyConflict,
            }]
        );
        assert_eq!(service.registered_hotkey(), Some("Ctrl+Shift+V"));
        assert_eq!(
            registrations.lock().expect("测试锁不应失败").as_slice(),
            &["Ctrl+Alt+L", "Ctrl+Shift+V"]
        );
    }

    /// 验证默认快捷键端口报告缺少原生注册后端
    #[test]
    fn default_hotkey_port_reports_missing_native_registration_backend() {
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            service.register_global_hotkey("CmdOrCtrl+Shift+V"),
            vec![UiEvent::Error {
                code: ErrorCode::HotkeyUnavailable,
            }]
        );
    }

    /// 验证 Windows 采集消费每个序列并忽略非文本
    #[test]
    fn windows_capture_consumes_each_sequence_and_ignores_non_text() {
        let api = FakeWindowsClipboard::default()
            .push_change(WindowsClipboardSnapshot::text(7, "hello", None, 10))
            .push_change(WindowsClipboardSnapshot::text(7, "hello", None, 11))
            .push_change(WindowsClipboardSnapshot::without_text(8, None, 12));
        let mut capture = WindowsTextCapture::new(api);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert!(matches!(
            capture.poll(&mut service).unwrap().as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert!(capture.poll(&mut service).unwrap().is_empty());
        assert!(capture.poll(&mut service).unwrap().is_empty());
        assert_eq!(capture.last_sequence(), Some(8));
    }

    /// 验证 Windows 采集保留无纯文本的非文本表示
    #[test]
    fn windows_capture_keeps_non_text_representation_without_plain_text() {
        let representations = ClipboardRepresentations::new([ClipboardRepresentation::Html(
            "<p>rich-only</p>".into(),
        )]);
        let api = FakeWindowsClipboard::default().push_change(
            WindowsClipboardSnapshot::with_representations(
                9,
                representations,
                None,
                13,
                SensitiveState::Normal,
            ),
        );
        let mut capture = WindowsTextCapture::new(api);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert!(matches!(
            capture.poll(&mut service).unwrap().as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
    }

    /// 验证持久历史重开后仍可按来源应用名称搜索
    #[test]
    fn persistent_history_survives_reopen_and_searches_source_name() {
        let path = test_history_path("restart");
        let source = SourceApp {
            process_name: "chrome.exe".into(),
            display_name: Some("浏览器".into()),
        };
        {
            let mut history =
                PersistentHistory::open_with_clock(&path, FixedHistoryClock(200)).unwrap();
            let result = history
                .capture(&ClipboardObservation::new("持久化文本", Some(source), 123))
                .unwrap();
            assert!(matches!(result, CaptureResult::Added(_)));
        }
        let mut reopened =
            PersistentHistory::open_with_clock(&path, FixedHistoryClock(300)).unwrap();
        let page = reopened
            .search(&SearchQuery {
                text: "chrome".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].plain_text.as_deref(), Some("持久化文本"));
        let _ = fs::remove_file(path);
    }

    /// 验证 Windows 文本适配器写入纯文本表示
    #[test]
    fn windows_text_adapter_writes_plain_text_representation() {
        let mut adapter = WindowsTextClipboardAdapter::new(FakeWindowsClipboard::default());
        let record = test_record(12);
        adapter.write(&record, PasteMode::Default).unwrap();
        assert_eq!(adapter.api_mut().writes, vec!["item-12"]);
    }

    /// 验证平台文本适配器对仅富文本内容回退到安全预览
    #[test]
    fn platform_text_adapter_falls_back_to_safe_preview_for_rich_only_content() {
        let mut adapter = WindowsTextClipboardAdapter::new(FakeWindowsClipboard::default());
        let record = test_record(12);
        let representations = ClipboardRepresentations::new([ClipboardRepresentation::Html(
            "<b>rich fallback</b>".into(),
        )]);

        adapter
            .write_representations(&record, &representations, PasteMode::Default)
            .unwrap();

        assert_eq!(adapter.api_mut().writes, vec!["rich fallback"]);
    }

    /// 验证 macOS 采集消费每个变化计数并忽略非文本
    #[test]
    fn macos_capture_consumes_each_change_count_and_ignores_non_text() {
        let api = FakeMacClipboard::default()
            .push_change(MacClipboardSnapshot::text(12, "hello", None, 10))
            .push_change(MacClipboardSnapshot::text(12, "hello", None, 11))
            .push_change(MacClipboardSnapshot::without_text(13, None, 12));
        let mut capture = MacTextCapture::new(api);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert!(matches!(
            capture.poll(&mut service).unwrap().as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert!(capture.poll(&mut service).unwrap().is_empty());
        assert!(capture.poll(&mut service).unwrap().is_empty());
        assert_eq!(capture.last_change_count(), Some(13));
    }

    /// 验证 X11 采集消费每个序列并保留来源应用
    #[test]
    fn x11_capture_consumes_each_sequence_and_preserves_source_application() {
        let source = SourceApp {
            process_name: "org.example.Editor".into(),
            display_name: Some("编辑器".into()),
        };
        let api = FakeX11Clipboard::default()
            .push_change(X11ClipboardSnapshot::text(
                17,
                "hello-x11",
                Some(source.clone()),
                10,
            ))
            .push_change(X11ClipboardSnapshot::text(
                17,
                "hello-x11",
                Some(source),
                11,
            ))
            .push_change(X11ClipboardSnapshot::without_text(18, None, 12));
        let mut capture = X11TextCapture::new(api);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = capture.poll(&mut service).unwrap();
        assert!(
            matches!(&events[..], [UiEvent::ClipboardAdded(record)] if record.source_app.as_ref().is_some_and(|value| value.process_name == "org.example.Editor"))
        );
        assert!(capture.poll(&mut service).unwrap().is_empty());
        assert!(capture.poll(&mut service).unwrap().is_empty());
        assert_eq!(capture.last_sequence(), Some(18));
        assert!(matches!(
            X11ClipboardSnapshot::without_text(19, None, 13).source_app_status(),
            X11SourceAppStatus::Unavailable { .. }
        ));
    }

    /// 验证 X11 选择序列变化时仍接受相同内容
    #[test]
    fn x11_capture_accepts_same_content_when_selection_sequence_changes() {
        let api = FakeX11Clipboard::default()
            .push_change(X11ClipboardSnapshot::text(21, "相同内容", None, 100))
            .push_change(X11ClipboardSnapshot::text(22, "相同内容", None, 200))
            .push_change(X11ClipboardSnapshot::text(22, "相同内容", None, 201));
        let mut capture = X11TextCapture::new(api);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert!(matches!(
            capture.poll(&mut service).unwrap().as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert!(matches!(
            capture.poll(&mut service).unwrap().as_slice(),
            [UiEvent::ClipboardUpdated(record)] if record.created_at_ms == 200
        ));
        assert!(
            capture.poll(&mut service).unwrap().is_empty(),
            "同一变化令牌仍应去重"
        );
    }

    /// 验证 macOS 写回仅抑制一次且来源元数据可选
    #[test]
    fn macos_writeback_is_suppressed_once_and_source_metadata_is_optional() {
        let source = SourceApp {
            process_name: "com.apple.TextEdit".into(),
            display_name: Some("文本编辑".into()),
        };
        let api = FakeMacClipboard::default();
        let capture = MacTextCapture::new(api);
        let record = test_record(13);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            capture.into_clipboard_port(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert!(service
            .handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::Default,
            })
            .iter()
            .any(|event| matches!(event, UiEvent::PasteCompleted { id } if *id == record.id)));
        assert!(service
            .capture(ClipboardObservation::new(
                "item-13",
                Some(source.clone()),
                20,
            ))
            .is_empty());
        let events = service.capture(ClipboardObservation::new(
            "item-13",
            Some(source.clone()),
            21,
        ));
        assert!(
            matches!(events.as_slice(), [UiEvent::ClipboardUpdated(record)] if record.source_app == Some(source))
        );
    }

    /// 验证提前拒绝的观察会清除写回抑制
    #[test]
    fn suppressed_writeback_is_cleared_by_early_rejected_observation() {
        let record = test_record(17);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        assert!(service
            .handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::Default,
            })
            .iter()
            .any(
                |event| matches!(event, UiEvent::ClipboardWriteCompleted { id } if *id == record.id)
            ));

        let empty = ClipboardObservation::with_representations(
            ClipboardRepresentations::default(),
            None,
            99,
        );
        assert!(service.capture(empty).is_empty());
        let events = service.capture(ClipboardObservation::new("item-17", None, 100));
        assert!(
            events.iter().any(
                |event| matches!(event, UiEvent::ClipboardUpdated(updated) if updated.id == record.id)
            ),
            "空观察值早退后不得继续抑制真实复制：{events:?}"
        );

        assert!(service
            .handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::Default,
            })
            .iter()
            .any(
                |event| matches!(event, UiEvent::ClipboardWriteCompleted { id } if *id == record.id)
            ));
        let oversized = ClipboardObservation::new(
            "x".repeat(MAX_CLIPBOARD_OBJECT_BYTES.saturating_add(1)),
            None,
            101,
        );
        assert!(matches!(
            service.capture(oversized).as_slice(),
            [UiEvent::Error { code }] if *code == ErrorCode::ClipboardSizeLimitExceeded
        ));

        // 早退拒绝一次观察后，抑制状态必须失效，后续相同内容的真实复制仍应入库
        let events = service.capture(ClipboardObservation::new("item-17", None, 102));
        assert!(
            events.iter().any(
                |event| matches!(event, UiEvent::ClipboardUpdated(updated) if updated.id == record.id)
            ),
            "早退后不得继续抑制真实复制：{events:?}"
        );
    }

    /// 验证应用服务对 X11 适配器写回去重
    #[test]
    fn x11_adapter_writeback_is_deduplicated_by_application_service() {
        let record = test_record(13);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            X11TextClipboardAdapter::new(FakeX11Clipboard::default()),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert!(service
            .handle(UiCommand::Select {
                id: record.id,
                mode: PasteMode::PlainText,
            })
            .iter()
            .any(|event| matches!(event, UiEvent::PasteCompleted { id } if *id == record.id)));
        assert!(service
            .capture(ClipboardObservation::new("item-13", None, 100))
            .is_empty());
        assert!(matches!(
            service.capture(ClipboardObservation::new("item-13", None, 101))[0],
            UiEvent::ClipboardUpdated(_)
        ));
    }

    /// 验证 macOS 平台能力暴露辅助功能与自动粘贴状态
    #[test]
    fn macos_platform_capabilities_expose_accessibility_and_auto_paste_status() {
        let api = FakeMacClipboard {
            capabilities: crate::macos::MacClipboardCapabilities {
                clipboard: CapabilityStatus::Available,
                accessibility: CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::MacosAccessibilityRequired,
                },
                auto_paste: CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::AutoPastePermissionUnavailable,
                },
                source_app: CapabilityStatus::Unavailable {
                    reason: CapabilityUnavailableReason::SourceAppUnavailable,
                },
                foreground_window: CapabilityStatus::Available,
            },
            ..FakeMacClipboard::default()
        };
        let capture = MacTextCapture::new(api);
        let capabilities = capture.capabilities();
        assert!(matches!(
            capabilities.accessibility,
            CapabilityStatus::Unavailable { .. }
        ));
        assert!(matches!(
            capabilities.auto_paste,
            CapabilityStatus::Unavailable { .. }
        ));
        let platform = capabilities.platform_capabilities_with_hotkey(CapabilityStatus::Available);
        assert_eq!(platform.clipboard, CapabilityStatus::Available);
        assert_eq!(platform.global_hotkey, CapabilityStatus::Available);
        assert_eq!(
            platform.auto_paste,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::AutoPastePermissionUnavailable,
            }
        );
        assert_eq!(platform.foreground_window, CapabilityStatus::Available);
    }

    /// 验证 macOS 文本适配器写入纯文本表示
    #[test]
    fn macos_text_adapter_writes_plain_text_representation() {
        let mut adapter = MacTextClipboardAdapter::new(FakeMacClipboard::default());
        let record = test_record(14);
        adapter.write(&record, PasteMode::Default).unwrap();
        assert_eq!(adapter.api_mut().writes, vec!["item-14"]);
    }

    /// 验证 macOS 采集向上传播平台读取失败
    #[test]
    fn macos_capture_propagates_platform_read_failure() {
        let api = FakeMacClipboard::default().push_error(PortError::new(
            "macos_clipboard_read_failed",
            "无法读取 NSPasteboard",
        ));
        let mut capture = MacTextCapture::new(api);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            capture.poll(&mut service),
            Err(PortError::new(
                "macos_clipboard_read_failed",
                "无法读取 NSPasteboard",
            ))
        );
    }

    /// 验证 macOS 采集运行器结束后历史在重启后仍保留
    #[test]
    fn macos_history_survives_restart_after_capture_runner() {
        let path = test_history_path("macos-restart");
        let source = SourceApp {
            process_name: "com.apple.Terminal".into(),
            display_name: None,
        };
        {
            let history =
                PersistentHistory::open_with_clock(&path, FixedHistoryClock(600)).unwrap();
            let api = FakeMacClipboard::default().push_change(MacClipboardSnapshot::text(
                41,
                "macOS 持久化文本",
                Some(source.clone()),
                500,
            ));
            let mut capture = MacTextCapture::new(api);
            let mut service = ApplicationService::new(
                history,
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            );
            assert!(matches!(
                capture.poll(&mut service).unwrap().as_slice(),
                [UiEvent::ClipboardAdded(_)]
            ));
        }
        let mut reopened =
            PersistentHistory::open_with_clock(&path, FixedHistoryClock(700)).unwrap();
        let page = reopened
            .search(&SearchQuery {
                text: "terminal".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(
            page.items[0].plain_text.as_deref(),
            Some("macOS 持久化文本")
        );
        let _ = fs::remove_file(path);
    }

    /// 验证 macOS RTF-only 条目会持久化提取后的安全纯文本预览
    #[test]
    fn macos_rtf_only_capture_persists_safe_plain_text_preview() {
        let path = test_history_path("macos-rtf-preview");
        let history = PersistentHistory::open_with_clock(&path, FixedHistoryClock(100)).unwrap();
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let snapshot = MacClipboardSnapshot::with_representations(
            11,
            ClipboardRepresentations::new([ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1\ansi{\fonttbl{\f0 Helvetica;}}Safe {\b RTF} preview\par}".to_vec(),
            }]),
            None,
            10,
            SensitiveState::Normal,
        );
        let mut capture = MacTextCapture::new(FakeMacClipboard::default().push_change(snapshot));

        let events = capture.poll(&mut service).unwrap();
        let record = match events.as_slice() {
            [UiEvent::ClipboardAdded(record)] => record,
            other => panic!("预期 RTF-only 新增事件，实际为 {other:?}"),
        };
        assert_eq!(record.preview, "Safe RTF preview");
        let page = service
            .history_service()
            .search(&SearchQuery {
                text: "Safe RTF preview".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].preview, "Safe RTF preview");
        drop(service);

        let mut reopened =
            PersistentHistory::open_with_clock(&path, FixedHistoryClock(100)).unwrap();
        let page = reopened
            .search(&SearchQuery {
                text: "Safe RTF preview".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].preview, "Safe RTF preview");
        let _ = fs::remove_file(path);
    }

    /// 验证来源应用不可用时 X11 能力仍保持 Tier A
    #[test]
    fn x11_capabilities_keep_tier_a_when_source_application_is_unavailable() {
        let capabilities = X11Capabilities::tier_a_without_source_app(
            CapabilityUnavailableReason::WindowPropertiesUnavailable,
        );
        assert_eq!(capabilities.tier, X11CapabilityTier::TierA);
        assert_eq!(capabilities.clipboard, CapabilityStatus::Available);
        assert_eq!(
            capabilities.source_app,
            CapabilityStatus::Unavailable {
                reason: CapabilityUnavailableReason::WindowPropertiesUnavailable,
            }
        );
        assert_eq!(
            capabilities.platform_capabilities(),
            PlatformCapabilities::available()
        );

        let source = SourceApp {
            process_name: "editor".into(),
            display_name: None,
        };
        assert_eq!(
            X11SourceAppStatus::available(source.clone()).into_option(),
            Some(source)
        );
        assert_eq!(
            X11SourceAppStatus::unavailable("X11 窗口属性不可用").into_option(),
            None
        );
    }

    /// 批量删除命令应只产生实际删除条目的事件
    #[test]
    fn delete_many_command_emits_deleted_events_for_existing_ids() {
        let first = test_record(21);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(first.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let _ = service.capture(ClipboardObservation::new("item-22", None, 22));

        assert_eq!(
            service.handle(UiCommand::DeleteMany {
                ids: vec![21, 999, 22]
            }),
            vec![
                UiEvent::ClipboardDeleted { id: 21 },
                UiEvent::ClipboardDeleted { id: 22 },
                UiEvent::DeleteUndoAvailable { count: 2 },
            ]
        );
    }

    /// Clear History 应保留固定条目，Clear All 应明确删除全部条目
    #[test]
    fn clear_commands_keep_pinned_until_clear_all() {
        let first = test_record(23);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(first.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let _ = service.capture(ClipboardObservation::new("item-24", None, 24));
        let _ = service.handle(UiCommand::TogglePinned { id: first.id });

        assert_eq!(
            service.handle(UiCommand::ClearHistory),
            vec![UiEvent::ClipboardDeleted { id: 24 }]
        );
        assert_eq!(
            service.handle(UiCommand::ClearAll),
            vec![UiEvent::ClearAllConfirmationRequired]
        );
        assert_eq!(
            service.handle(UiCommand::ConfirmClearAll),
            vec![UiEvent::ClipboardDeleted { id: 23 }]
        );
    }

    /// 单条删除成功后应保留完整快照并在同进程内恢复全部信息
    #[test]
    fn single_delete_can_undo_full_record_and_representations() {
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("full undo text".into()),
            ClipboardRepresentation::Html("<p>full undo text</p>".into()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: b"{\\rtf1 full undo}".to_vec(),
            },
            ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![137, 80, 78, 71],
            },
            ClipboardRepresentation::File {
                name: "report.pdf".into(),
                mime_type: Some("application/pdf".into()),
                uri: "file:///tmp/report.pdf".into(),
            },
            ClipboardRepresentation::Uri {
                uri: "https://example.com/full".into(),
            },
        ]);
        let source = SourceApp {
            process_name: "Editor".into(),
            display_name: Some("Editor".into()),
        };
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let events = service.capture(ClipboardObservation::with_representations(
            representations.clone(),
            Some(source.clone()),
            1_234,
        ));
        let id = match events.as_slice() {
            [UiEvent::ClipboardAdded(record)] => record.id,
            other => panic!("unexpected capture events: {other:?}"),
        };
        service.handle(UiCommand::TogglePinned { id });
        service.history_service().mark_used(id).unwrap();
        let expected_record = service.history_service().get(id).unwrap().unwrap();

        let delete_events = service.handle(UiCommand::Delete { id });
        assert_eq!(
            delete_events,
            vec![
                UiEvent::ClipboardDeleted { id },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert!(service.history_service().get(id).unwrap().is_none());

        let undo_events = service.handle(UiCommand::UndoDelete);
        assert_eq!(
            undo_events,
            vec![
                UiEvent::ClipboardRestored(expected_record.clone()),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert_eq!(
            service.history_service().get(id).unwrap(),
            Some(expected_record)
        );
        assert_eq!(
            service.history_service().representations(id).unwrap(),
            Some(representations)
        );
        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
    }

    /// 图片单删和批删撤销后应立即重建映射，并在预算内重新调度缩略图
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn undo_delete_rebuilds_image_thumbnail_keys_and_reschedules_generation() {
        let store = AsyncThumbnailStore::new_with_generator(8, fake_thumbnail_generator);
        let cache = store.cache();
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store)
        .with_thumbnail_recovery_budget(1, MAX_THUMBNAIL_RECOVERY_BATCH_BYTES);
        let observations = [
            test_image_observation(vec![41, 1], 1),
            test_image_observation(vec![41, 2], 2),
            test_image_observation(vec![41, 3], 3),
        ];
        let mut ids = Vec::new();
        let mut keys = Vec::new();
        for observation in &observations {
            keys.push(ThumbnailCache::key(observation).unwrap());
            let events = service.capture(observation.clone());
            let id = match events.as_slice() {
                [UiEvent::ClipboardAdded(record)] => record.id,
                other => panic!("应产生新增事件，实际为 {other:?}"),
            };
            ids.push(id);
        }
        assert!(cache.wait_for_keys(&keys, Duration::from_secs(5)));

        service.handle(UiCommand::Delete { id: ids[0] });
        assert!(service.thumbnail_key(ids[0]).is_none());
        assert!(cache.get(&keys[0]).is_none());
        let undo = service.handle(UiCommand::UndoDelete);
        assert_eq!(
            undo,
            vec![
                UiEvent::ClipboardRestored(service.history_service().get(ids[0]).unwrap().unwrap()),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert_eq!(service.thumbnail_key(ids[0]), Some(keys[0].as_str()));
        assert!(cache.wait_for_keys(std::slice::from_ref(&keys[0]), Duration::from_secs(5)));

        service.handle(UiCommand::DeleteMany {
            ids: vec![ids[1], ids[2]],
        });
        assert!(service.thumbnail_key(ids[1]).is_none());
        assert!(service.thumbnail_key(ids[2]).is_none());
        let batch_undo = service.handle(UiCommand::UndoDelete);
        assert_eq!(
            batch_undo.last(),
            Some(&UiEvent::DeleteUndoCompleted { count: 2 })
        );
        app_assert_batch_undo(&mut service, &ids[1..], &keys[1..], &cache);

        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
        assert_eq!(service.thumbnail_key(ids[1]), Some(keys[1].as_str()));
        assert_eq!(service.thumbnail_key(ids[2]), Some(keys[2].as_str()));
    }

    /// 删除后立即撤销必须取消处理中的旧任务，并只缓存撤销后的新产物
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn immediate_undo_after_delete_ignores_cancelled_worker_artifact() {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let generation = Arc::new(AtomicU64::new(0));
        let worker_generation = Arc::clone(&generation);
        let store = AsyncThumbnailStore::new_with_generator(4, move |observation| {
            let key = ThumbnailCache::key(observation)?;
            let current = worker_generation.fetch_add(1, AtomicOrdering::SeqCst) + 1;
            let _ = started_tx.send((current, key));
            let _ = release_rx.lock().expect("测试锁不应失败").recv();
            Some(ThumbnailArtifact {
                mime_type: "image/png".into(),
                data: format!("artifact-{current}").into_bytes(),
                width: 4,
                height: 4,
            })
        });
        let cache = store.cache();
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(store)
        .with_diagnostics(diagnostics)
        .with_notifications(notifications);
        let observation = test_image_observation(vec![77; 64], 1);
        let key = ThumbnailCache::key(&observation).unwrap();
        let id = match service.capture(observation).as_slice() {
            [UiEvent::ClipboardAdded(record)] => record.id,
            other => panic!("应产生新增事件，实际为 {other:?}"),
        };
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            (1, key.clone())
        );

        assert_eq!(
            service.handle(UiCommand::Delete { id }),
            vec![
                UiEvent::ClipboardDeleted { id },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );
        assert!(service.thumbnail_key(id).is_none());
        assert!(cache.get(&key).is_none());
        assert_eq!(
            service.handle(UiCommand::Delete { id }),
            vec![UiEvent::Error {
                code: ErrorCode::ClipNotFound,
            }]
        );
        assert!(service.thumbnail_key(id).is_none());

        let undo = service.handle(UiCommand::UndoDelete);
        assert!(undo
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardRestored(record) if record.id == id)));
        assert_eq!(service.thumbnail_key(id), Some(key.as_str()));

        release_tx.send(()).unwrap();
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            (2, key.clone())
        );
        assert!(
            cache.get(&key).is_none(),
            "已删除任务即便先完成也不得写入缩略图缓存"
        );
        release_tx.send(()).unwrap();
        assert!(cache.wait_for_keys(std::slice::from_ref(&key), Duration::from_secs(5)));
        assert_eq!(
            cache.get(&key).unwrap().data,
            b"artifact-2".to_vec(),
            "缓存应来自撤销后的新任务而非陈旧任务"
        );
        assert!(diagnostic_events.lock().unwrap().is_empty());
        assert!(notification_events.lock().unwrap().is_empty());
    }

    /// 启动恢复与实时采集并存时，批量撤销后的剩余项和新建条目都应保持正确映射
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn startup_recovery_and_live_capture_keep_current_thumbnail_keys() {
        let observations = (1..=5i64)
            .map(|id| test_image_observation(vec![id as u8, 7, 9], id))
            .collect::<Vec<_>>();
        let mut keys = observations
            .iter()
            .map(|observation| ThumbnailCache::key(observation).unwrap())
            .collect::<Vec<_>>();
        let entries = observations
            .iter()
            .enumerate()
            .map(|(index, observation)| {
                (
                    ClipRecord {
                        id: index as i64 + 1,
                        kind: ClipKind::Image,
                        preview: format!("startup-{}", index + 1),
                        plain_text: None,
                        source_app: None,
                        created_at_ms: observation.observed_at_ms,
                        last_used_at_ms: None,
                        pinned: false,
                        sensitive: SensitiveState::Normal,
                    },
                    observation.representations.clone(),
                )
            })
            .collect::<Vec<_>>();
        let observation_bytes = observations[0].size_bytes();
        let controls = ControlledThumbnail::new();
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let notifications = FakeNotifications::default();
        let notification_events = Arc::clone(&notifications.notifications);
        let mut service = ApplicationService::new(
            FakeHistory::with_stored_entries(entries),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(controls.clone())
        .with_thumbnail_recovery_budget(1, observation_bytes)
        .with_diagnostics(diagnostics)
        .with_notifications(notifications);

        let first = service.resume_thumbnail_generation();
        assert_eq!(first.len(), 1);
        let live_one = test_image_observation(vec![6, 7, 8], 100);
        let live_two = test_image_observation(vec![9, 10, 11], 101);
        keys.push(ThumbnailCache::key(&live_one).unwrap());
        keys.push(ThumbnailCache::key(&live_two).unwrap());
        for (observation, expected_id) in [(&live_one, 6), (&live_two, 7)] {
            let events = service.capture(observation.clone());
            let id = match events.as_slice() {
                [UiEvent::ClipboardAdded(record)] => record.id,
                other => panic!("应产生新增事件，实际为 {other:?}"),
            };
            assert_eq!(id, expected_id);
        }
        for (index, id) in [6, 7].into_iter().enumerate() {
            assert_eq!(
                service.thumbnail_key(id),
                Some(keys[5 + index].as_str()),
                "实时采集条目应即时登记当前缓存键"
            );
        }

        assert_eq!(
            service.handle(UiCommand::DeleteMany { ids: vec![4, 5] }),
            vec![
                UiEvent::ClipboardDeleted { id: 4 },
                UiEvent::ClipboardDeleted { id: 5 },
                UiEvent::DeleteUndoAvailable { count: 2 },
            ]
        );
        let undo = service.handle(UiCommand::UndoDelete);
        assert_eq!(
            undo.last(),
            Some(&UiEvent::DeleteUndoCompleted { count: 2 })
        );
        assert_eq!(service.thumbnail_key(4), Some(keys[3].as_str()));
        assert_eq!(service.thumbnail_key(5), Some(keys[4].as_str()));
        assert_eq!(
            service.pending_thumbnail_recovery_len(),
            1,
            "批量撤销只应立即调度当前单批预算内的条目"
        );

        let live_three = test_image_observation(vec![12, 13, 14], 102);
        keys.push(ThumbnailCache::key(&live_three).unwrap());
        let events = service.capture(live_three);
        assert!(events
            .iter()
            .any(|event| matches!(event, UiEvent::ClipboardAdded(record) if record.id == 8)));
        assert_eq!(service.thumbnail_key(8), Some(keys[7].as_str()));

        let mut resumed = first;
        let mut guard = 0usize;
        while service.has_pending_thumbnail_recovery() {
            guard += 1;
            assert!(guard < 200, "启动恢复应在有界轮次内结束");
            let batch = service.advance_thumbnail_recovery();
            assert!(batch.len() <= 1);
            assert!(service.pending_thumbnail_recovery_len() <= 1);
            resumed.extend(batch);
        }
        assert!(!service.has_pending_thumbnail_recovery());
        for (index, key) in keys.iter().enumerate() {
            let id = index as i64 + 1;
            assert_eq!(
                service.thumbnail_key(id),
                Some(key.as_str()),
                "条目 {id} 的缓存键应与当前历史保持一致"
            );
        }
        let resumed_ids = resumed.iter().map(|(id, _)| *id).collect::<HashSet<_>>();
        assert!(resumed_ids.contains(&1));
        assert!(resumed_ids.contains(&2));
        assert!(resumed_ids.contains(&3));
        assert!(resumed_ids.contains(&5));
        assert!(!resumed_ids.contains(&6));
        assert!(!resumed_ids.contains(&7));
        assert!(!resumed_ids.contains(&8));
        assert!(diagnostic_events.lock().unwrap().is_empty());
        assert!(notification_events.lock().unwrap().is_empty());
    }

    /// 重启后的恢复扫描不得重新调度重启前已经删除的图片
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn restart_thumbnail_recovery_skips_images_deleted_before_shutdown() {
        let path = test_history_path("thumbnail-restart-deleted");
        let observations = [
            test_image_observation(vec![1, 2, 3], 100),
            test_image_observation(vec![4, 5, 6], 200),
            test_image_observation(vec![7, 8, 9], 300),
        ];
        let keys = observations
            .iter()
            .map(|observation| ThumbnailCache::key(observation).unwrap())
            .collect::<Vec<_>>();
        {
            let history =
                PersistentHistory::open_with_clock(&path, FixedHistoryClock(1_000)).unwrap();
            let mut service = ApplicationService::new(
                history,
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            );
            for observation in &observations {
                assert!(matches!(
                    service.capture(observation.clone()).as_slice(),
                    [UiEvent::ClipboardAdded(_)]
                ));
            }
            service.handle(UiCommand::Delete { id: 2 });
        }

        let reopened = PersistentHistory::open_with_clock(&path, FixedHistoryClock(2_000)).unwrap();
        let thumbnail = FakeThumbnail::default();
        let scheduled = Arc::clone(&thumbnail.observations);
        let mut service = ApplicationService::new(
            reopened,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(thumbnail)
        .with_thumbnail_recovery_budget(2, MAX_THUMBNAIL_RECOVERY_BATCH_BYTES);

        let mut resumed = service.resume_thumbnail_generation();
        while service.has_pending_thumbnail_recovery() {
            resumed.extend(service.advance_thumbnail_recovery());
        }
        assert_eq!(
            resumed.iter().map(|(id, _)| *id).collect::<HashSet<_>>(),
            HashSet::from([1, 3])
        );
        assert!(service.thumbnail_key(2).is_none());
        let scheduled = scheduled.lock().unwrap();
        assert_eq!(scheduled.len(), 2);
        assert!(scheduled
            .iter()
            .all(|observation| ThumbnailCache::key(observation).as_ref() != Some(&keys[1])));
        assert!(scheduled
            .iter()
            .any(|observation| ThumbnailCache::key(observation).as_ref() == Some(&keys[0])));
        assert!(scheduled
            .iter()
            .any(|observation| ThumbnailCache::key(observation).as_ref() == Some(&keys[2])));
        drop(service);
        for suffix in [
            "",
            ".representations",
            ".sqlite",
            ".sqlite-wal",
            ".sqlite-shm",
            ".ignored-sources",
        ] {
            let mut companion = path.as_os_str().to_os_string();
            companion.push(suffix);
            let _ = fs::remove_file(companion);
        }
    }

    /// 敏感图片删除后不得读取表示、建立缓存键或进入撤销槽
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-26
    #[test]
    fn sensitive_image_delete_and_undo_never_reads_or_schedules_thumbnail() {
        let excluded = test_image_observation(vec![200; 4_096], 20);
        let marked = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("token=should-not-leak".into()),
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![201; 4_096],
                },
            ]),
            None,
            21,
        );
        let entries = vec![
            (
                ClipRecord {
                    id: 20,
                    kind: ClipKind::Image,
                    preview: "excluded image".into(),
                    plain_text: None,
                    source_app: None,
                    created_at_ms: 20,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Excluded,
                },
                excluded.representations.clone(),
            ),
            (
                ClipRecord {
                    id: 21,
                    kind: ClipKind::Image,
                    preview: "token=should-not-leak".into(),
                    plain_text: Some("token=should-not-leak".into()),
                    source_app: None,
                    created_at_ms: 21,
                    last_used_at_ms: None,
                    pinned: false,
                    sensitive: SensitiveState::Normal,
                },
                marked.representations.clone(),
            ),
        ];
        let history = FakeHistory::with_stored_entries(entries);
        let representation_reads = history.representation_reads();
        let thumbnail = FakeThumbnail::default();
        let scheduled = Arc::clone(&thumbnail.observations);
        let diagnostics = FakeDiagnostics::default();
        let diagnostic_events = Arc::clone(&diagnostics.events);
        let mut service = ApplicationService::new(
            history,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_thumbnail(thumbnail)
        .with_diagnostics(diagnostics);

        for id in [20, 21] {
            assert_eq!(
                service.handle(UiCommand::Delete { id }),
                vec![
                    UiEvent::ClipboardDeleted { id },
                    UiEvent::DeleteUndoUnavailable,
                ]
            );
            assert_eq!(
                service.handle(UiCommand::UndoDelete),
                vec![UiEvent::DeleteUndoUnavailable]
            );
            assert!(service.thumbnail_key(id).is_none());
            assert!(service.history_service().get(id).unwrap().is_none());
        }
        assert!(representation_reads.lock().unwrap().is_empty());
        assert!(scheduled.lock().unwrap().is_empty());
        assert!(diagnostic_events.lock().unwrap().is_empty());
    }

    /// 在单批预算下推进批量撤销的缩略图恢复，直到缓存全部命中
    ///
    /// @param service 正在处理删除撤销的应用服务
    /// @param ids 已恢复条目标识
    /// @param keys 已恢复缩略图缓存键
    /// @param cache 缩略图缓存
    fn app_assert_batch_undo(
        service: &mut ApplicationService,
        ids: &[i64],
        keys: &[String],
        cache: &ThumbnailCache,
    ) {
        assert_eq!(
            service.pending_thumbnail_recovery_len(),
            1,
            "批量撤销应只立即调度单批预算内的一个条目"
        );
        for id in ids {
            assert!(service.thumbnail_key(*id).is_some());
        }
        let mut guard = 0usize;
        while service.has_pending_thumbnail_recovery() {
            guard += 1;
            assert!(guard < 100, "撤销恢复应在前推进次数内完成");
            service.advance_thumbnail_recovery();
        }
        assert!(cache.wait_for_keys(keys, Duration::from_secs(5)));
    }

    /// 批量删除成功后应一次恢复所有条目，而不是只恢复摘要
    #[test]
    fn batch_delete_can_undo_every_restorable_entry() {
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        for (index, text) in ["batch one", "batch two", "batch three"].iter().enumerate() {
            let representations = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText((*text).into()),
                ClipboardRepresentation::Html(format!("<p>{text}</p>")),
            ]);
            let _ = service.capture(ClipboardObservation::with_representations(
                representations,
                Some(SourceApp {
                    process_name: format!("App{}", index + 1),
                    display_name: None,
                }),
                (index as i64 + 1) * 1_000,
            ));
        }
        service.handle(UiCommand::TogglePinned { id: 2 });
        service.history_service().mark_used(3).unwrap();
        let expected = [1, 2]
            .into_iter()
            .map(|id| {
                (
                    service.history_service().get(id).unwrap().unwrap(),
                    service
                        .history_service()
                        .representations(id)
                        .unwrap()
                        .unwrap(),
                )
            })
            .collect::<Vec<_>>();

        assert_eq!(
            service.handle(UiCommand::DeleteMany {
                ids: vec![1, 2, 999]
            }),
            vec![
                UiEvent::ClipboardDeleted { id: 1 },
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoAvailable { count: 2 },
            ]
        );

        let undo_events = service.handle(UiCommand::UndoDelete);
        assert_eq!(
            undo_events,
            vec![
                UiEvent::ClipboardRestored(expected[0].0.clone()),
                UiEvent::ClipboardRestored(expected[1].0.clone()),
                UiEvent::DeleteUndoCompleted { count: 2 },
            ]
        );
        for (record, representations) in expected {
            assert_eq!(
                service.history_service().get(record.id).unwrap(),
                Some(record.clone())
            );
            assert_eq!(
                service
                    .history_service()
                    .representations(record.id)
                    .unwrap(),
                Some(representations)
            );
        }
    }

    /// 新的删除必须替换旧撤销槽，不能让旧快照在后续撤销中复活
    #[test]
    fn newer_delete_replaces_previous_undo_slot() {
        let mut service = ApplicationService::new(
            FakeHistory::with_records([test_record(1), test_record(2)]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        service.handle(UiCommand::Delete { id: 1 });
        assert_eq!(
            service.handle(UiCommand::Delete { id: 2 }),
            vec![
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoAvailable { count: 1 },
            ]
        );

        let undo_events = service.handle(UiCommand::UndoDelete);
        assert_eq!(
            undo_events,
            vec![
                UiEvent::ClipboardRestored(test_record(2)),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert!(service.history_service().get(1).unwrap().is_none());
        assert_eq!(
            service.history_service().get(2).unwrap(),
            Some(test_record(2))
        );
    }

    /// 撤销槽过期、清空历史或完成过一次撤销后不得再恢复旧快照
    #[test]
    fn expired_and_invalidated_undo_slots_do_not_restore_old_records() {
        let mut expired = ApplicationService::new(
            FakeHistory::with_record(test_record(1)),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        )
        .with_delete_undo_window(Duration::ZERO);
        expired.handle(UiCommand::Delete { id: 1 });
        assert_eq!(
            expired.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
        assert!(expired.history_service().get(1).unwrap().is_none());

        let mut cleared = ApplicationService::new(
            FakeHistory::with_records([test_record(1), test_record(2)]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        cleared.handle(UiCommand::Delete { id: 1 });
        let clear_events = cleared.handle(UiCommand::ClearHistory);
        assert_eq!(
            clear_events,
            vec![
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoUnavailable,
            ]
        );
        assert_eq!(
            cleared.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
        assert!(cleared.history_service().get(1).unwrap().is_none());
        assert!(cleared.history_service().get(2).unwrap().is_none());
    }

    /// 再次删除与原撤销完成后的新撤销只能恢复对应槽，旧条目保持已删除
    #[test]
    fn repeated_delete_and_unrelated_undo_never_resurrect_older_records() {
        let mut service = ApplicationService::new(
            FakeHistory::with_records([test_record(1), test_record(2)]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        service.handle(UiCommand::Delete { id: 1 });
        service.handle(UiCommand::UndoDelete);
        service.handle(UiCommand::Delete { id: 2 });
        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![
                UiEvent::ClipboardRestored(test_record(2)),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
        assert_eq!(
            service.history_service().get(1).unwrap(),
            Some(test_record(1))
        );
        assert_eq!(
            service.history_service().get(2).unwrap(),
            Some(test_record(2))
        );

        service.handle(UiCommand::Delete { id: 1 });
        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![
                UiEvent::ClipboardRestored(test_record(1)),
                UiEvent::DeleteUndoCompleted { count: 1 },
            ]
        );
        assert!(service.history_service().get(1).unwrap().is_some());
        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
    }

    /// 确认清空全部历史后必须同时丢弃尚未使用的删除撤销槽
    #[test]
    fn confirmed_clear_all_discards_delete_undo_slot() {
        let mut service = ApplicationService::new(
            FakeHistory::with_records([test_record(1), test_record(2)]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        service.handle(UiCommand::Delete { id: 1 });
        assert_eq!(
            service.handle(UiCommand::ClearAll),
            vec![UiEvent::ClearAllConfirmationRequired]
        );
        assert_eq!(
            service.handle(UiCommand::ConfirmClearAll),
            vec![
                UiEvent::ClipboardDeleted { id: 2 },
                UiEvent::DeleteUndoUnavailable,
            ]
        );
        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
        assert!(service.history_service().get(1).unwrap().is_none());
        assert!(service.history_service().get(2).unwrap().is_none());
    }

    /// 进程重启只恢复持久化历史，不得恢复仅存在于旧进程内存的删除撤销槽
    #[test]
    fn process_restart_does_not_restore_in_memory_delete_undo() {
        let path = test_history_path("delete-undo-restart");
        {
            let history =
                PersistentHistory::open_with_clock(&path, FixedHistoryClock(1_000)).unwrap();
            let mut service = ApplicationService::new(
                history,
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            );
            service.capture(ClipboardObservation::new("transient undo", None, 900));
            assert_eq!(
                service.handle(UiCommand::Delete { id: 1 }),
                vec![
                    UiEvent::ClipboardDeleted { id: 1 },
                    UiEvent::DeleteUndoAvailable { count: 1 },
                ]
            );
        }

        let reopened = PersistentHistory::open_with_clock(&path, FixedHistoryClock(2_000)).unwrap();
        let mut service = ApplicationService::new(
            reopened,
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        assert!(service.history_service().get(1).unwrap().is_none());
        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
        assert!(service.history_service().get(1).unwrap().is_none());
        drop(service);
        for suffix in [
            "",
            ".representations",
            ".sqlite",
            ".sqlite-wal",
            ".sqlite-shm",
            ".ignored-sources",
        ] {
            let mut companion = path.as_os_str().to_os_string();
            companion.push(suffix);
            let _ = fs::remove_file(companion);
        }
    }

    /// 非普通隐私状态条目即使来自历史端口也不得进入撤销槽
    #[test]
    fn sensitive_deleted_record_is_never_restored() {
        let mut excluded = test_record(41);
        excluded.sensitive = SensitiveState::Excluded;
        let mut service = ApplicationService::new(
            FakeHistory::with_record(excluded),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        assert_eq!(
            service.handle(UiCommand::Delete { id: 41 }),
            vec![
                UiEvent::ClipboardDeleted { id: 41 },
                UiEvent::DeleteUndoUnavailable,
            ]
        );
        assert_eq!(
            service.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
        assert!(service.history_service().get(41).unwrap().is_none());
    }

    /// 明确锁定删除撤销窗口为 10 秒，且清空全部会立即作废撤销槽
    #[test]
    fn delete_undo_window_is_ten_seconds_and_clear_all_invalidates_slot() {
        assert_eq!(DELETE_UNDO_WINDOW, Duration::from_secs(10));

        // 清空全部（ConfirmClearAll）也会立即作废单条删除后的撤销槽
        let mut clear_all = ApplicationService::new(
            FakeHistory::with_records([test_record(10), test_record(11)]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        clear_all.handle(UiCommand::TogglePinned { id: 11 });
        clear_all.handle(UiCommand::Delete { id: 10 });
        assert_eq!(
            clear_all.handle(UiCommand::ClearAll),
            vec![UiEvent::ClearAllConfirmationRequired]
        );
        assert_eq!(
            clear_all.handle(UiCommand::ConfirmClearAll),
            vec![
                UiEvent::ClipboardDeleted { id: 11 },
                UiEvent::DeleteUndoUnavailable,
            ]
        );
        assert_eq!(
            clear_all.handle(UiCommand::UndoDelete),
            vec![UiEvent::DeleteUndoUnavailable]
        );
        assert!(clear_all.history_service().get(10).unwrap().is_none());
        assert!(clear_all.history_service().get(11).unwrap().is_none());
    }

    /// 验证 ApplicationService 搜索命令转发类型与固定状态筛选
    #[test]
    fn service_search_command_filters_by_kind_and_pinned_state() {
        let mut html_pinned = test_record(1);
        html_pinned.kind = ClipKind::Html;
        html_pinned.pinned = true;
        let mut html_unpinned = test_record(2);
        html_unpinned.kind = ClipKind::Html;
        let mut text_pinned = test_record(3);
        text_pinned.pinned = true;
        let mut service = ApplicationService::new(
            FakeHistory::with_records([html_pinned.clone(), html_unpinned.clone(), text_pinned]),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );

        let events = service.handle(UiCommand::Search(SearchQuery {
            text: String::new(),
            offset: 0,
            limit: 10,
            kind: Some(ClipKind::Html),
            pinned_filter: PinnedFilter::PinnedOnly,
        }));
        assert_eq!(
            events,
            vec![UiEvent::SearchPage(SearchPage {
                items: vec![html_pinned],
                total: 1,
                next_offset: None,
            })]
        );

        let events = service.handle(UiCommand::Search(SearchQuery {
            text: String::new(),
            offset: 0,
            limit: 10,
            kind: Some(ClipKind::Html),
            pinned_filter: PinnedFilter::UnpinnedOnly,
        }));
        assert_eq!(
            events,
            vec![UiEvent::SearchPage(SearchPage {
                items: vec![html_unpinned],
                total: 1,
                next_offset: None,
            })]
        );
    }

    /// 创建测试用的普通文本条目
    ///
    /// @param id 条目标识
    /// @return 普通文本条目
    fn test_record(id: i64) -> ClipRecord {
        ClipRecord {
            id,
            kind: clipboard_domain::ClipKind::Text,
            preview: format!("item-{id}"),
            plain_text: Some(format!("item-{id}")),
            source_app: None,
            created_at_ms: 0,
            last_used_at_ms: None,
            pinned: false,
            sensitive: clipboard_domain::SensitiveState::Normal,
        }
    }

    /// 创建当前测试独占的临时历史文件路径
    ///
    /// @param label 测试场景标签
    /// @return 临时历史文件路径
    fn test_history_path(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "lumaclip-{label}-{}-{timestamp}.db",
            std::process::id(),
            timestamp = TEST_HISTORY_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = fs::remove_file(&path);
        for suffix in [".representations", ".ignored-sources"] {
            let mut companion = path.as_os_str().to_os_string();
            companion.push(suffix);
            let _ = fs::remove_file(companion);
        }
        path
    }
}
