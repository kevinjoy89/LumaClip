#![forbid(unsafe_code)]

use clipboard_domain::{
    ClipKind, ClipRecord, PasteMode, SearchPage, SearchQuery, SensitiveState, SourceApp, UiCommand,
    UiEvent,
};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

/// 单个剪切板观察对象允许保留的最大数据量
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub const MAX_CLIPBOARD_OBJECT_BYTES: usize = 16 * 1024 * 1024;

/// 剪切板对象超过单项大小限制时使用的稳定错误代码
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub const CLIPBOARD_SIZE_LIMIT_ERROR_CODE: &str = "clipboard_size_limit_exceeded";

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

/// 同一剪切板条目的可用表示集合
///
/// 集合保持插入顺序，身份计算由历史端口完成
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipboardRepresentations {
    values: Vec<ClipboardRepresentation>,
}

impl ClipboardRepresentations {
    /// 创建表示集合
    ///
    /// @param values 表示迭代器
    /// @return 表示集合
    pub fn new<I>(values: I) -> Self
    where
        I: IntoIterator<Item = ClipboardRepresentation>,
    {
        Self {
            values: values.into_iter().collect(),
        }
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
        &self.values
    }

    /// 返回表示数量
    ///
    /// @return 表示数量
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// 判断表示集合是否为空
    ///
    /// @return 为空时返回 `true`
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// 迭代全部表示
    ///
    /// @return 表示迭代器
    pub fn iter(&self) -> impl Iterator<Item = &ClipboardRepresentation> {
        self.values.iter()
    }

    /// 返回纯文本表示，没有时返回 `None`
    ///
    /// @return 纯文本内容
    pub fn plain_text(&self) -> Option<&str> {
        self.values.iter().find_map(|value| match value {
            ClipboardRepresentation::PlainText(text) => Some(text.as_str()),
            _ => None,
        })
    }

    /// 返回 HTML 或富文本的安全纯文本预览源
    ///
    /// @return 可生成预览的文本
    pub fn preview_source(&self) -> Option<String> {
        self.values.iter().find_map(|value| match value {
            ClipboardRepresentation::PlainText(text) => Some(text.clone()),
            ClipboardRepresentation::Html(html) => Some(sanitize_rich_text(html)),
            ClipboardRepresentation::RichText { data, .. } => String::from_utf8(data.clone())
                .ok()
                .map(|text| sanitize_rich_text(&text)),
            ClipboardRepresentation::File {
                name, mime_type, ..
            } => Some(match mime_type {
                Some(mime_type) => format!("{name} ({mime_type})"),
                None => name.clone(),
            }),
            ClipboardRepresentation::Uri { uri } => Some(format!("链接: {uri}")),
            ClipboardRepresentation::Image { mime_type, .. } => Some(format!("图片 ({mime_type})")),
        })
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

/// 将富文本转换为不执行标记的纯文本
///
/// @param value HTML 或富文本字符串
/// @return 去除标签和脚本内容后的文本
fn sanitize_rich_text(value: &str) -> String {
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
        if !in_script {
            output.push(character);
        }
    }
    output.split_whitespace().collect::<Vec<_>>().join(" ")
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

/// 从系统剪切板观察到的一次纯文本变化
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardObservation {
    /// 系统剪切板中的纯文本内容
    pub plain_text: String,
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
            plain_text: plain_text.clone(),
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
            plain_text: plain_text.clone(),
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
        let plain_text = representations.plain_text().unwrap_or_default().to_owned();
        Self {
            plain_text,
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

    /// 计算观察对象中全部内容表示占用的数据量
    ///
    /// @return 内容表示占用的字节数
    pub fn size_bytes(&self) -> usize {
        if self.representations.is_empty() {
            return self.plain_text.len();
        }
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

/// 提供后台剪切板观察结果的端口
///
/// 平台监听线程只负责读取和去重快照，应用服务仍在常驻事件循环线程中执行敏感过滤、持久化和 UI 事件映射。
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait ClipboardObservationPort: Send {
    /// 读取下一条尚未消费的观察结果
    ///
    /// @return 有变化时返回观察结果，没有变化时返回 `None`
    /// @throws PortError 平台剪切板读取失败时返回
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError>;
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

/// 平台能力的单项状态
///
/// @author LumaClip Contributors
/// @since 2026-12-22
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapabilityStatus {
    /// 能力可用
    Available,
    /// 能力不可用并附带用户可读原因
    Unavailable { reason: String },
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

    /// 删除指定历史条目
    ///
    /// @param id 条目标识
    /// @return 条目存在并删除时返回 `true`
    /// @throws PortError 历史存储不可用时返回
    fn delete(&mut self, id: i64) -> Result<bool, PortError>;

    /// 删除指定的多条历史记录，并返回实际删除的标识
    ///
    /// @param ids 待删除的条目标识
    /// @return 实际删除的条目标识列表
    /// @throws PortError 历史存储不可用时返回
    fn delete_many(&mut self, ids: &[i64]) -> Result<Vec<i64>, PortError> {
        let mut deleted = Vec::new();
        for id in ids {
            if self.delete(*id)? {
                deleted.push(*id);
            }
        }
        Ok(deleted)
    }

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
            include_pinned: true,
        })?;
        let ids = page
            .items
            .iter()
            .map(|record| record.id)
            .collect::<Vec<_>>();
        self.delete_many(&ids)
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
    /// @param observation 剪切板观察结果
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
    fn ignored_source_apps(&mut self) -> Result<Vec<String>, PortError> {
        Ok(Vec::new())
    }

    /// 更新一个来源应用的持久忽略状态
    ///
    /// @param process_name 来源应用进程标识
    /// @param ignored `true` 表示忽略，`false` 表示恢复采集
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

    /// 删除单条历史记录
    ///
    /// @param id 条目标识
    /// @return 条目存在并删除时返回 `true`
    /// @throws PortError 历史存储不可用时返回
    pub fn delete(&mut self, id: i64) -> Result<bool, PortError> {
        self.port.delete(id)
    }

    /// 删除多条历史记录
    ///
    /// @param ids 待删除的条目标识
    /// @return 实际删除的标识列表
    /// @throws PortError 历史存储不可用时返回
    pub fn delete_many(&mut self, ids: &[i64]) -> Result<Vec<i64>, PortError> {
        self.port.delete_many(ids)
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
    pub fn ignored_source_apps(&mut self) -> Result<Vec<String>, PortError> {
        self.port.ignored_source_apps()
    }

    /// 更新来源应用忽略规则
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
    /// @throws PortError 系统剪切板不可用时返回
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError>;

    /// 将条目的全部可用表示一起写回系统剪切板
    ///
    /// 未升级的平台端口默认回退到旧的纯文本写回路径
    ///
    /// @param record 要写回的条目
    /// @param representations 条目的全部可用表示
    /// @param mode 写回模式
    /// @throws PortError 系统剪切板不可用时返回
    fn write_representations(
        &mut self,
        record: &ClipRecord,
        _representations: &ClipboardRepresentations,
        mode: PasteMode,
    ) -> Result<(), PortError> {
        self.write(record, mode)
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
}

/// 提供自动粘贴能力的外部端口
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub trait AutoPastePort: Send {
    /// 向被保存的原前台窗口发送粘贴动作
    ///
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
    /// @throws PortError 窗口恢复失败时返回
    fn restore_previous(&mut self) -> Result<(), PortError>;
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
    /// @param observation 普通剪切板观察结果
    /// @throws PortError 缩略图生成失败时返回
    fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError>;

    /// 调度缩略图生成任务，不阻塞应用服务调用方
    ///
    /// 默认实现调用同步生成方法，异步平台端口可覆盖该方法放入后台执行器
    ///
    /// @param observation 剪切板观察结果
    /// @throws PortError 调度失败时返回
    fn schedule(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        let _ = observation;
        Ok(())
    }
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

/// 图片缩略图缓存
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Default)]
pub struct ThumbnailCache {
    entries: Arc<Mutex<HashMap<String, ThumbnailArtifact>>>,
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
        observation
            .representations
            .iter()
            .find_map(|representation| {
                let ClipboardRepresentation::Image { mime_type, data } = representation else {
                    return None;
                };
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                mime_type.hash(&mut hasher);
                data.hash(&mut hasher);
                Some(format!("image:{:016x}", hasher.finish()))
            })
    }

    /// 读取已经生成的缩略图
    ///
    /// @param key 缩略图缓存键
    /// @return 命中时返回缩略图，否则返回 `None`
    pub fn get(&self, key: &str) -> Option<ThumbnailArtifact> {
        self.entries.lock().ok()?.get(key).cloned()
    }

    /// 写入一项已经生成的缩略图
    ///
    /// @param key 缩略图缓存键
    /// @param artifact 缩略图派生数据
    fn insert(&self, key: String, artifact: ThumbnailArtifact) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.insert(key, artifact);
        }
    }
}

/// 在后台线程生成 PNG 缩略图并写入内存缓存的缩略图端口
///
/// 调度调用只向有界队列投递观察结果，图片解码和缩放不会阻塞采集线程
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct AsyncThumbnailStore {
    sender: std::sync::mpsc::SyncSender<ClipboardObservation>,
    cache: ThumbnailCache,
}

impl AsyncThumbnailStore {
    /// 创建后台缩略图 worker
    ///
    /// @param capacity 待处理任务的最大数量
    /// @return 可生成并缓存缩略图的端口
    pub fn new(capacity: usize) -> Self {
        let (sender, receiver) =
            std::sync::mpsc::sync_channel::<ClipboardObservation>(capacity.max(1));
        let cache = ThumbnailCache::new();
        let worker_cache = cache.clone();
        std::thread::spawn(move || {
            while let Ok(observation) = receiver.recv() {
                if should_skip_thumbnail(&observation) {
                    continue;
                }
                let Some(key) = ThumbnailCache::key(&observation) else {
                    continue;
                };
                let Some(data) = observation
                    .representations
                    .iter()
                    .find_map(|representation| match representation {
                        ClipboardRepresentation::Image { data, .. } => Some(data),
                        _ => None,
                    })
                else {
                    continue;
                };
                let Ok(image) = image::load_from_memory(data) else {
                    continue;
                };
                let image = image.thumbnail(256, 256);
                let dimensions = image::GenericImageView::dimensions(&image);
                let mut encoded = Vec::new();
                if image
                    .write_to(
                        &mut std::io::Cursor::new(&mut encoded),
                        image::ImageFormat::Png,
                    )
                    .is_err()
                {
                    continue;
                }
                worker_cache.insert(
                    key,
                    ThumbnailArtifact {
                        mime_type: "image/png".into(),
                        data: encoded,
                        width: dimensions.0,
                        height: dimensions.1,
                    },
                );
            }
        });
        Self { sender, cache }
    }

    /// 返回与 worker 共享的缩略图缓存
    ///
    /// @return 与后台 worker 共享的缓存
    pub fn cache(&self) -> ThumbnailCache {
        self.cache.clone()
    }
}

impl ThumbnailPort for AsyncThumbnailStore {
    fn generate(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        let _ = observation;
        Ok(())
    }

    fn schedule(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        if should_skip_thumbnail(observation) {
            return Ok(());
        }
        self.sender.try_send(observation.clone()).map_err(|error| {
            let message = match error {
                std::sync::mpsc::TrySendError::Full(_) => "缩略图后台队列已满",
                std::sync::mpsc::TrySendError::Disconnected(_) => "缩略图后台队列已关闭",
            };
            PortError::new("thumbnail_schedule_failed", message)
        })
    }
}

/// 判断观察结果是否不应进入缩略图队列
///
/// @param observation 剪切板观察结果
/// @return 敏感、超大或不适合生成缩略图时返回 `true`
fn should_skip_thumbnail(observation: &ClipboardObservation) -> bool {
    observation.sensitive != SensitiveState::Normal
        || observation.exceeds_size_limit()
        || contains_sensitive_marker(&observation.plain_text)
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
    /// @throws PortError 快捷键冲突或平台能力不可用时返回
    fn register(&mut self, shortcut: &str) -> Result<(), PortError>;
}

impl<T> GlobalHotkeyPort for Box<T>
where
    T: GlobalHotkeyPort + ?Sized,
{
    fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
        (**self).register(shortcut)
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

/// 不执行任何动作的缩略图端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Default)]
struct NoopThumbnail;

impl ThumbnailPort for NoopThumbnail {
    fn generate(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
        Ok(())
    }
}

/// 通过有界队列异步执行缩略图任务的端口
///
/// 调度端只执行 `try_send`，不会因图片处理阻塞剪切板观察循环；队列满时返回稳定错误
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct NonBlockingThumbnailScheduler {
    sender: std::sync::mpsc::SyncSender<ClipboardObservation>,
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
        std::thread::spawn(move || {
            while let Ok(observation) = receiver.recv() {
                generate(observation);
            }
        });
        Self { sender }
    }
}

impl ThumbnailPort for NonBlockingThumbnailScheduler {
    fn generate(&mut self, _observation: &ClipboardObservation) -> Result<(), PortError> {
        Ok(())
    }

    fn schedule(&mut self, observation: &ClipboardObservation) -> Result<(), PortError> {
        use std::sync::mpsc::TrySendError;
        if should_skip_thumbnail(observation) {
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

/// 接收 UI 命令并产生领域 UI 事件的应用服务
///
/// @author LumaClip Contributors
/// @since 2026-12-22
pub struct ApplicationService {
    history: HistoryService,
    clipboard: Box<dyn ClipboardPort>,
    foreground: Box<dyn ForegroundWindowPort>,
    auto_paste: Box<dyn AutoPastePort>,
    capabilities: Box<dyn CapabilitiesPort>,
    diagnostics: Box<dyn DiagnosticsPort>,
    notifications: Box<dyn NotificationsPort>,
    thumbnail: Box<dyn ThumbnailPort>,
    hotkey: Box<dyn GlobalHotkeyPort>,
    ignored_source_apps: HashSet<String>,
    capture_paused: bool,
    auto_paste_enabled: bool,
    suppressed_writeback: Option<ClipboardRepresentations>,
    clear_all_confirmation_pending: bool,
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
        let mut history = history;
        let ignored_source_apps = history
            .ignored_source_apps()
            .unwrap_or_default()
            .into_iter()
            .map(|name| normalize_source_app_name(&name))
            .collect();
        Self {
            history: HistoryService::new(history),
            clipboard: Box::new(clipboard),
            foreground: Box::new(foreground),
            auto_paste: Box::new(auto_paste),
            capabilities: Box::new(capabilities),
            diagnostics: Box::new(NoopDiagnostics),
            notifications: Box::new(NoopNotifications),
            thumbnail: Box::new(NoopThumbnail),
            hotkey: Box::new(NoopGlobalHotkey),
            ignored_source_apps,
            capture_paused: false,
            auto_paste_enabled: true,
            suppressed_writeback: None,
            clear_all_confirmation_pending: false,
        }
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
        self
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
        self.thumbnail = Box::new(thumbnail);
        self
    }

    /// 注入全局快捷键端口并返回更新后的应用服务
    ///
    /// @param hotkey 全局快捷键端口
    /// @return 使用指定快捷键端口的应用服务
    pub fn with_hotkey<H>(mut self, hotkey: H) -> Self
    where
        H: GlobalHotkeyPort + 'static,
    {
        self.hotkey = Box::new(hotkey);
        self
    }

    /// 读取应用启动时的平台能力快照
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
        let process_name = normalize_source_app_name(process_name.as_ref());
        if process_name.is_empty() {
            return vec![UiEvent::Error {
                code: "source_app_invalid".into(),
                message: "来源应用标识不能为空".into(),
            }];
        }
        if let Err(error) = self.history.set_source_app_ignored(&process_name, ignored) {
            return vec![self.error_event(error)];
        }
        if ignored {
            self.ignored_source_apps.insert(process_name.clone());
        } else {
            self.ignored_source_apps.remove(&process_name);
        }
        vec![UiEvent::SourceAppIgnoreChanged {
            process_name,
            ignored,
        }]
    }

    /// 注册全局快捷键并报告冲突
    ///
    /// 发生冲突时只返回错误，不会尝试替换为另一个快捷键
    ///
    /// @param shortcut 用户要求注册的快捷键
    /// @return 成功时返回空事件，失败时返回稳定错误事件
    pub fn register_global_hotkey(&mut self, shortcut: impl AsRef<str>) -> Vec<UiEvent> {
        if let CapabilityStatus::Unavailable { reason } = self.capabilities().global_hotkey {
            return vec![UiEvent::Error {
                code: "hotkey_unavailable".into(),
                message: reason,
            }];
        }
        match self.hotkey.register(shortcut.as_ref()) {
            Ok(()) => Vec::new(),
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 设置是否在写回剪切板后尝试自动粘贴
    ///
    /// @param enabled `true` 表示启用自动粘贴
    pub fn set_auto_paste_enabled(&mut self, enabled: bool) {
        self.auto_paste_enabled = enabled;
    }

    /// 读取当前是否启用自动粘贴
    ///
    /// @return `true` 表示选择条目后会尝试自动粘贴
    pub fn auto_paste_enabled(&self) -> bool {
        self.auto_paste_enabled
    }

    /// 记录快速选择器打开前的前台窗口
    ///
    /// 前台窗口捕获失败只生成错误事件，不阻止快速选择器继续显示
    ///
    /// @return 记录成功时返回空事件，失败时返回稳定错误事件
    pub fn open_picker(&mut self) -> Vec<UiEvent> {
        if let CapabilityStatus::Unavailable { reason } = self.capabilities().foreground_window {
            return vec![UiEvent::Error {
                code: "foreground_capture_failed".into(),
                message: reason,
            }];
        }

        match self.foreground.capture_current() {
            Ok(()) => Vec::new(),
            Err(error) => vec![UiEvent::Error {
                code: "foreground_capture_failed".into(),
                message: error.message,
            }],
        }
    }

    /// 将一个 UI 命令映射为稳定的 UI 事件序列
    ///
    /// @param command 来自 UI 的命令
    /// @return 按发生顺序排列的 UI 事件
    pub fn handle(&mut self, command: UiCommand) -> Vec<UiEvent> {
        match command {
            UiCommand::Search(query) => self.search(&query),
            UiCommand::Select { id, mode } => self.select(id, mode),
            UiCommand::TogglePinned { id } => self.toggle_pinned(id),
            UiCommand::Delete { id } => self.delete(id),
            UiCommand::DeleteMany { ids } => self.delete_many(&ids),
            UiCommand::ClearHistory => self.clear_history(),
            UiCommand::ClearAll => {
                self.clear_all_confirmation_pending = true;
                vec![UiEvent::ClearAllConfirmationRequired]
            }
            UiCommand::ConfirmClearAll => self.confirm_clear_all(),
            UiCommand::CancelClearAll => {
                self.clear_all_confirmation_pending = false;
                vec![UiEvent::ClearAllConfirmationCancelled]
            }
            UiCommand::PauseCapture { paused } => {
                self.capture_paused = paused;
                vec![UiEvent::CaptureStateChanged { paused }]
            }
            UiCommand::SetSourceAppIgnored {
                process_name,
                ignored,
            } => self.set_source_app_ignored(process_name, ignored),
            UiCommand::ClosePicker => self.close_picker(),
        }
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
        self.capture_paused
    }

    /// 返回是否等待用户确认清空全部历史
    ///
    /// @return `true` 表示当前存在待确认的清空请求
    pub fn clear_all_confirmation_pending(&self) -> bool {
        self.clear_all_confirmation_pending
    }

    /// 返回供 Library 和 Quick Picker 共用的历史服务
    ///
    /// @return 历史服务的可变引用
    pub fn history_service(&mut self) -> &mut HistoryService {
        &mut self.history
    }

    /// 处理一次系统剪切板观察结果并生成历史事件
    ///
    /// 暂停期间不补录内容；应用自己成功写回的下一次相同文本变化会被去重
    ///
    /// @param observation 系统剪切板观察结果
    /// @return 新增或更新事件，忽略和失败时返回空事件或错误事件
    pub fn capture(&mut self, mut observation: ClipboardObservation) -> Vec<UiEvent> {
        observation.source_app = normalize_source_app(observation.source_app);
        if observation.representations.is_empty() && !observation.plain_text.is_empty() {
            observation.representations =
                ClipboardRepresentations::from_plain_text(observation.plain_text.clone());
        }
        if self.capture_paused
            || (observation.plain_text.is_empty()
                && observation.representations.as_slice().is_empty())
        {
            return Vec::new();
        }

        if let CapabilityStatus::Unavailable { reason } = self.capabilities().clipboard {
            return vec![UiEvent::Error {
                code: "clipboard_unavailable".into(),
                message: reason,
            }];
        }

        if self.is_sensitive(&observation)
            || self.is_source_ignored(observation.source_app.as_ref())
        {
            return Vec::new();
        }

        if observation.exceeds_size_limit() {
            return vec![UiEvent::Error {
                code: CLIPBOARD_SIZE_LIMIT_ERROR_CODE.into(),
                message: "剪切板对象超过单项大小限制".into(),
            }];
        }

        if let Some(expected) = &self.suppressed_writeback {
            if expected == &observation.representations
                || expected.plain_text() == Some(observation.plain_text.as_str())
            {
                self.suppressed_writeback = None;
                return Vec::new();
            }
            self.suppressed_writeback = None;
        }

        if let Err(error) = self.thumbnail.schedule(&observation) {
            return vec![self.error_event(error)];
        }

        match self.history.capture_with_representations(&observation) {
            Ok(CaptureResult::Added(record)) => vec![UiEvent::ClipboardAdded(record)],
            Ok(CaptureResult::Updated(record)) => vec![UiEvent::ClipboardUpdated(record)],
            Ok(CaptureResult::Ignored) => Vec::new(),
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理搜索命令并将存储结果转为 UI 事件
    ///
    /// @param query 搜索条件
    /// @return 搜索结果或稳定错误事件
    fn search(&mut self, query: &SearchQuery) -> Vec<UiEvent> {
        match self.history.search(query) {
            Ok(page) => vec![UiEvent::SearchPage(page)],
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理选择命令并保持剪切板写回与自动粘贴的失败边界
    ///
    /// @param id 被选择的条目标识
    /// @param mode 剪切板写回模式
    /// @return 粘贴结果或稳定错误事件
    fn select(&mut self, id: i64, mode: PasteMode) -> Vec<UiEvent> {
        let record = match self.history.get(id) {
            Ok(Some(record)) => record,
            Ok(None) => {
                return vec![UiEvent::Error {
                    code: "clip_not_found".into(),
                    message: format!("未找到剪切板条目 {id}"),
                }]
            }
            Err(error) => return vec![self.error_event(error)],
        };

        let representations = match self.history.representations(id) {
            Ok(Some(representations)) => representations,
            Ok(None) => ClipboardRepresentations::default(),
            Err(error) => return vec![self.error_event(error)],
        };

        if let Err(error) = self
            .clipboard
            .write_representations(&record, &representations, mode)
        {
            return vec![self.error_event(error)];
        }

        self.suppressed_writeback = Some(if representations.is_empty() {
            ClipboardRepresentations::from_plain_text(record.plain_text.clone().unwrap_or_default())
        } else {
            representations
        });
        let mut events = vec![UiEvent::ClipboardWriteCompleted { id }];
        if let Err(error) = self.history.mark_used(id) {
            events.push(self.error_event(error));
        }

        match self.capabilities().foreground_window {
            CapabilityStatus::Unavailable { reason } => events.push(UiEvent::Error {
                code: "foreground_restore_failed".into(),
                message: reason,
            }),
            CapabilityStatus::Available => {
                if let Err(error) = self.foreground.restore_previous() {
                    events.push(UiEvent::Error {
                        code: "foreground_restore_failed".into(),
                        message: error.message,
                    });
                }
            }
        }

        if !self.auto_paste_enabled {
            return events;
        }

        if let CapabilityStatus::Unavailable { reason } = self.capabilities().auto_paste {
            events.push(UiEvent::PasteFailed { id, reason });
            return events;
        }

        match self.auto_paste.paste() {
            Ok(()) => events.push(UiEvent::PasteCompleted { id }),
            Err(error) => events.push(UiEvent::PasteFailed {
                id,
                reason: error.message,
            }),
        }
        events
    }

    /// 处理固定状态切换命令
    ///
    /// @param id 条目标识
    /// @return 条目更新事件或稳定错误事件
    fn toggle_pinned(&mut self, id: i64) -> Vec<UiEvent> {
        match self.history.toggle_pinned(id) {
            Ok(record) => vec![UiEvent::ClipboardUpdated(record)],
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理单条历史删除命令
    ///
    /// @param id 条目标识
    /// @return 删除事件或稳定错误事件
    fn delete(&mut self, id: i64) -> Vec<UiEvent> {
        match self.history.delete(id) {
            Ok(true) => vec![UiEvent::ClipboardDeleted { id }],
            Ok(false) => vec![UiEvent::Error {
                code: "clip_not_found".into(),
                message: format!("未找到剪切板条目 {id}"),
            }],
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理多条历史删除命令
    ///
    /// @param ids 待删除的条目标识
    /// @return 每个已删除条目的事件或稳定错误事件
    fn delete_many(&mut self, ids: &[i64]) -> Vec<UiEvent> {
        match self.history.delete_many(ids) {
            Ok(deleted) => deleted
                .into_iter()
                .map(|id| UiEvent::ClipboardDeleted { id })
                .collect(),
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理历史清理命令
    ///
    /// @return 每个已删除条目的事件或稳定错误事件
    fn clear_history(&mut self) -> Vec<UiEvent> {
        match self.history.clear_history() {
            Ok(ids) => ids
                .into_iter()
                .map(|id| UiEvent::ClipboardDeleted { id })
                .collect(),
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 处理明确的全部历史清除命令
    ///
    /// @return 每个已删除条目的事件或稳定错误事件
    fn clear_all(&mut self) -> Vec<UiEvent> {
        match self.history.clear_all() {
            Ok(ids) => ids
                .into_iter()
                .map(|id| UiEvent::ClipboardDeleted { id })
                .collect(),
            Err(error) => vec![self.error_event(error)],
        }
    }

    /// 仅在用户已确认时清除全部历史
    ///
    /// @return 每个已删除条目的事件或稳定错误事件
    fn confirm_clear_all(&mut self) -> Vec<UiEvent> {
        if !self.clear_all_confirmation_pending {
            return vec![UiEvent::Error {
                code: "clear_all_confirmation_required".into(),
                message: "清空全部历史前需要明确确认".into(),
            }];
        }
        self.clear_all_confirmation_pending = false;
        self.clear_all()
    }

    /// 处理选择器关闭并尝试恢复原前台窗口
    ///
    /// @return 恢复失败时返回错误事件
    fn close_picker(&mut self) -> Vec<UiEvent> {
        if let CapabilityStatus::Unavailable { reason } = self.capabilities().foreground_window {
            return vec![UiEvent::Error {
                code: "foreground_restore_failed".into(),
                message: reason,
            }];
        }

        match self.foreground.restore_previous() {
            Ok(()) => Vec::new(),
            Err(error) => vec![UiEvent::Error {
                code: "foreground_restore_failed".into(),
                message: error.message,
            }],
        }
    }

    /// 判断观察结果是否包含需要排除的敏感内容
    ///
    /// @param observation 剪切板观察结果
    /// @return `true` 表示不应创建任何持久化或派生数据
    fn is_sensitive(&self, observation: &ClipboardObservation) -> bool {
        observation.sensitive != SensitiveState::Normal
            || contains_sensitive_marker(&observation.plain_text)
            || contains_sensitive_representation(&observation.representations)
    }

    /// 判断来源应用是否命中持久忽略规则
    ///
    /// @param source_app 来源应用元数据
    /// @return `true` 表示不应采集该来源应用内容
    fn is_source_ignored(&self, source_app: Option<&SourceApp>) -> bool {
        source_app
            .map(|source| {
                self.ignored_source_apps
                    .contains(&normalize_source_app_name(&source.process_name))
            })
            .unwrap_or(false)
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
            code: error.code,
            message: error.message,
        }
    }
}

/// 规范化来源应用进程标识
///
/// @param process_name 原始进程标识
/// @return 用于忽略规则比较和持久化的标识
fn normalize_source_app_name(process_name: &str) -> String {
    process_name
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches('"')
        .to_lowercase()
}

/// 仅保留来源应用的进程标识和显示名称
///
/// @param source_app 平台返回的来源应用元数据
/// @return 清理后的来源应用元数据，无法识别进程时返回 `None`
fn normalize_source_app(source_app: Option<SourceApp>) -> Option<SourceApp> {
    let source_app = source_app?;
    let process_name = source_app
        .process_name
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_matches('"')
        .to_owned();
    if process_name.is_empty() {
        return None;
    }
    let display_name = source_app
        .display_name
        .map(|name| name.trim().to_owned())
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
    [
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
            | ClipboardRepresentation::Html(value)
            | ClipboardRepresentation::Uri { uri: value } => contains_sensitive_marker(value),
            ClipboardRepresentation::RichText { data, .. } => {
                contains_sensitive_marker(&String::from_utf8_lossy(data))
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

    /// 可控制响应的历史端口 fake
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-22
    #[derive(Default)]
    pub struct FakeHistory {
        records: Vec<ClipRecord>,
        page: Option<SearchPage>,
        search_error: Option<PortError>,
        mark_used_error: Option<PortError>,
        ignored_source_apps: HashSet<String>,
        representations: std::collections::HashMap<i64, ClipboardRepresentations>,
    }

    impl FakeHistory {
        /// 创建包含一条记录的历史 fake
        ///
        /// @param record 初始历史记录
        /// @return 历史端口 fake
        pub fn with_record(record: ClipRecord) -> Self {
            Self {
                records: vec![record],
                ..Self::default()
            }
        }

        /// 创建包含多条记录的历史 fake
        ///
        /// @param records 初始历史记录
        /// @return 历史端口 fake
        pub fn with_records<I>(records: I) -> Self
        where
            I: IntoIterator<Item = ClipRecord>,
        {
            Self {
                records: records.into_iter().collect(),
                ..Self::default()
            }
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

        /// 配置搜索失败响应
        ///
        /// @param error 搜索错误
        /// @return 更新后的历史端口 fake
        pub fn failing_search(mut self, error: PortError) -> Self {
            self.search_error = Some(error);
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
    }

    impl HistoryPort for FakeHistory {
        fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
            if let Some(error) = &self.search_error {
                return Err(error.clone());
            }
            if let Some(page) = &self.page {
                return Ok(page.clone());
            }
            let start = query.offset as usize;
            let end = (start + query.limit as usize).min(self.records.len());
            let items = self.records.get(start..end).unwrap_or_default().to_vec();
            let next_offset = (end < self.records.len()).then_some(end as u32);
            Ok(SearchPage {
                total: self.records.len() as u32,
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

        fn delete(&mut self, id: i64) -> Result<bool, PortError> {
            let before = self.records.len();
            self.records.retain(|record| record.id != id);
            Ok(before != self.records.len())
        }

        fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
            let ids = self
                .records
                .iter()
                .filter(|record| !record.pinned)
                .map(|record| record.id)
                .collect();
            self.records.retain(|record| record.pinned);
            Ok(ids)
        }

        fn clear_all(&mut self) -> Result<Vec<i64>, PortError> {
            let ids = self.records.iter().map(|record| record.id).collect();
            self.records.clear();
            Ok(ids)
        }

        fn capture(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<CaptureResult, PortError> {
            self.capture_with_representations(observation)
        }

        fn capture_with_representations(
            &mut self,
            observation: &ClipboardObservation,
        ) -> Result<CaptureResult, PortError> {
            let source_app = normalize_source_app(observation.source_app.clone());
            if observation.sensitive != SensitiveState::Normal
                || contains_sensitive_marker(&observation.plain_text)
                || source_app.as_ref().is_some_and(|source| {
                    self.ignored_source_apps
                        .contains(&normalize_source_app_name(&source.process_name))
                })
            {
                return Ok(CaptureResult::Ignored);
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
                self.representations
                    .insert(record.id, observation.representations.clone());
                return Ok(CaptureResult::Updated(record.clone()));
            }
            let id = self
                .records
                .iter()
                .map(|record| record.id)
                .max()
                .unwrap_or(0)
                + 1;
            let record = ClipRecord {
                id,
                kind: ClipKind::Text,
                preview: observation.plain_text.clone(),
                plain_text: Some(observation.plain_text.clone()),
                source_app,
                created_at_ms: observation.observed_at_ms,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            };
            self.records.push(record.clone());
            self.representations
                .insert(record.id, observation.representations.clone());
            Ok(CaptureResult::Added(record))
        }

        fn representations(
            &mut self,
            id: i64,
        ) -> Result<Option<ClipboardRepresentations>, PortError> {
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
        pub fn degraded(capability: &str, reason: &str) -> Self {
            let mut state = PlatformCapabilities::available();
            let value = CapabilityStatus::Unavailable {
                reason: reason.into(),
            };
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
    }

    impl Default for FakeGlobalHotkey {
        fn default() -> Self {
            Self {
                registrations: Default::default(),
                next_result: Ok(()),
            }
        }
    }

    impl GlobalHotkeyPort for FakeGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            self.registrations
                .lock()
                .expect("测试锁不应失败")
                .push(shortcut.into());
            self.next_result.clone()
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

/// 本地历史存储实现
pub mod history;
/// 轻量系统命令剪切板调用边界
pub(crate) mod native_command;
pub mod wayland;

/// Windows 文本剪切板平台边界
pub mod windows;

/// macOS 文本剪切板平台边界
pub mod macos;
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
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};

    static TEST_HISTORY_COUNTER: AtomicU64 = AtomicU64::new(0);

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
            include_pinned: true,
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
                    reason: "自动粘贴权限不可用".into(),
                },
            ]
        );
        assert_eq!(
            *writes.lock().expect("测试锁不应失败"),
            vec![(record.id, PasteMode::Default)]
        );
    }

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
            code: "mark_used_failed".into(),
            message: "最近使用时间无法保存".into(),
        }));
    }

    #[test]
    fn service_exposes_platform_capabilities_without_touching_ui_ports() {
        let service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded("global_hotkey", "快捷键已被其他应用占用"),
        );

        assert_eq!(
            service.capabilities().global_hotkey,
            CapabilityStatus::Unavailable {
                reason: "快捷键已被其他应用占用".into(),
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
        assert_eq!(record.preview, "hello");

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
                include_pinned: true,
            })
            .unwrap()
            .items
            .is_empty());
        let _ = fs::remove_file(&path);
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(".representations");
        let _ = fs::remove_file(sidecar);
    }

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
        let artifact = (0..100).find_map(|_| {
            let artifact = cache.get(&key);
            if artifact.is_none() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            artifact
        });

        let artifact = artifact.expect("后台 worker 应生成缩略图");
        let decoded = image::load_from_memory(&artifact.data).unwrap();
        assert_eq!(artifact.mime_type, "image/png");
        assert_eq!((artifact.width, artifact.height), decoded.dimensions());
        assert!(artifact.width <= 256);
        assert!(artifact.height <= 256);
    }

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
        std::thread::sleep(std::time::Duration::from_millis(25));

        assert!(cache.get(&key).is_none());
    }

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
                code: CLIPBOARD_SIZE_LIMIT_ERROR_CODE.into(),
                message: "剪切板对象超过单项大小限制".into(),
            }]
        );
        assert!(observations.lock().unwrap().is_empty());
        assert!(service
            .history_service()
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                include_pinned: true,
            })
            .unwrap()
            .items
            .is_empty());
        let _ = fs::remove_file(path);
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

    /// 验证图片、文件和 URI 预览包含安全的类型或名称摘要
    #[test]
    fn non_text_preview_includes_safe_type_summary() {
        assert_eq!(
            ClipboardRepresentations::new([ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            }])
            .preview_source()
            .as_deref(),
            Some("图片 (image/png)")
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
            Some("链接: https://example.com")
        );
    }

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
                include_pinned: false,
            })),
            vec![UiEvent::Error {
                code: "history_unavailable".into(),
                message: "历史存储暂时不可用".into(),
            }]
        );
    }

    #[test]
    fn unavailable_auto_paste_capability_keeps_writeback_boundary() {
        let record = test_record(10);
        let mut service = ApplicationService::new(
            FakeHistory::with_record(record.clone()),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded("auto_paste", "自动粘贴权限不可用"),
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
                    reason: "自动粘贴权限不可用".into(),
                },
            ]
        );
    }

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
                code: "clipboard_unavailable".into(),
                message: "系统剪切板不可用".into(),
            }]
        );
    }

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
                code: "foreground_restore_failed".into(),
                message: "原前台窗口已关闭".into(),
            }]
        );
    }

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

    /// 验证旧版仅提供纯文本的观察对象会先补齐表示再去重
    #[test]
    fn capture_normalizes_legacy_plain_text_observation_before_deduplication() {
        let path = test_history_path("legacy-plain-text");
        let mut service = ApplicationService::new(
            PersistentHistory::open(&path).unwrap(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::available(),
        );
        let legacy = |text: &str, timestamp| ClipboardObservation {
            plain_text: text.into(),
            source_app: None,
            observed_at_ms: timestamp,
            sensitive: SensitiveState::Normal,
            representations: ClipboardRepresentations::default(),
        };

        assert!(matches!(
            service.capture(legacy("first", 1)).as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert!(matches!(
            service.capture(legacy("second", 2)).as_slice(),
            [UiEvent::ClipboardAdded(_)]
        ));
        assert_eq!(
            service
                .history_service()
                .search(&SearchQuery {
                    text: String::new(),
                    offset: 0,
                    limit: 10,
                    include_pinned: true,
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

        let mut reopened = PersistentHistory::open(&path).unwrap();
        let page = reopened
            .search(&SearchQuery {
                text: "password".into(),
                offset: 0,
                limit: 10,
                include_pinned: true,
            })
            .unwrap();
        assert_eq!(page.total, 0);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn sensitive_marker_is_rejected_even_without_platform_flag() {
        let mut history = PersistentHistory::open(test_history_path("marker")).unwrap();
        let result = history
            .capture(&ClipboardObservation::new("token=do-not-store", None, 1))
            .unwrap();
        assert_eq!(result, CaptureResult::Ignored);
    }

    #[test]
    fn ignored_source_app_is_persisted_and_blocks_future_capture() {
        let path = test_history_path("ignored-source");
        let source = SourceApp {
            process_name: "Password.Manager".into(),
            display_name: Some("密码管理器".into()),
        };
        {
            let history = PersistentHistory::open(&path).unwrap();
            let mut service = ApplicationService::new(
                history,
                FakeClipboard::default(),
                FakeForeground::default(),
                FakeAutoPaste::default(),
                FakeCapabilities::available(),
            );
            assert_eq!(
                service.set_source_app_ignored("password.manager", true),
                vec![UiEvent::SourceAppIgnoreChanged {
                    process_name: "password.manager".into(),
                    ignored: true,
                }]
            );
            assert!(service
                .capture(ClipboardObservation::new(
                    "secret from manager",
                    Some(source.clone()),
                    1
                ))
                .is_empty());
        }
        let mut reopened = PersistentHistory::open(&path).unwrap();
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
            vec![UiEvent::SourceAppIgnoreChanged {
                process_name: "password.manager".into(),
                ignored: true,
            }]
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

    #[test]
    fn unavailable_clipboard_reports_only_clipboard_capability_failure() {
        let mut service = ApplicationService::new(
            FakeHistory::default(),
            FakeClipboard::default(),
            FakeForeground::default(),
            FakeAutoPaste::default(),
            FakeCapabilities::degraded("clipboard", "剪切板权限不可用"),
        );
        assert_eq!(
            service.capture(ClipboardObservation::new("not captured", None, 1)),
            vec![UiEvent::Error {
                code: "clipboard_unavailable".into(),
                message: "剪切板权限不可用".into(),
            }]
        );
    }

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
                code: "hotkey_conflict".into(),
                message: "快捷键已被占用".into(),
            }]
        );
        assert_eq!(registrations.lock().unwrap().as_slice(), &["Cmd+Shift+V"]);
    }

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
                code: "hotkey_unavailable".into(),
                message: "当前进程未接入系统全局快捷键后端".into(),
            }]
        );
    }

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

    #[test]
    fn persistent_history_survives_reopen_and_searches_source_name() {
        let path = test_history_path("restart");
        let source = SourceApp {
            process_name: "chrome.exe".into(),
            display_name: Some("浏览器".into()),
        };
        {
            let mut history = PersistentHistory::open(&path).unwrap();
            let result = history
                .capture(&ClipboardObservation::new("持久化文本", Some(source), 123))
                .unwrap();
            assert!(matches!(result, CaptureResult::Added(_)));
        }
        let mut reopened = PersistentHistory::open(&path).unwrap();
        let page = reopened
            .search(&SearchQuery {
                text: "chrome".into(),
                offset: 0,
                limit: 10,
                include_pinned: true,
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].plain_text.as_deref(), Some("持久化文本"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn windows_text_adapter_writes_plain_text_representation() {
        let mut adapter = WindowsTextClipboardAdapter::new(FakeWindowsClipboard::default());
        let record = test_record(12);
        adapter.write(&record, PasteMode::Default).unwrap();
        assert_eq!(adapter.api_mut().writes, vec!["item-12"]);
    }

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

    #[test]
    fn macos_platform_capabilities_expose_accessibility_and_auto_paste_status() {
        let api = FakeMacClipboard {
            capabilities: crate::macos::MacClipboardCapabilities {
                clipboard: CapabilityStatus::Available,
                accessibility: CapabilityStatus::Unavailable {
                    reason: "需要在系统设置中允许辅助功能".into(),
                },
                auto_paste: CapabilityStatus::Unavailable {
                    reason: "自动粘贴权限不可用".into(),
                },
                source_app: CapabilityStatus::Unavailable {
                    reason: "来源应用信息不可用".into(),
                },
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
    }

    #[test]
    fn macos_text_adapter_writes_plain_text_representation() {
        let mut adapter = MacTextClipboardAdapter::new(FakeMacClipboard::default());
        let record = test_record(14);
        adapter.write(&record, PasteMode::Default).unwrap();
        assert_eq!(adapter.api_mut().writes, vec!["item-14"]);
    }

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

    #[test]
    fn macos_history_survives_restart_after_capture_runner() {
        let path = test_history_path("macos-restart");
        let source = SourceApp {
            process_name: "com.apple.Terminal".into(),
            display_name: None,
        };
        {
            let history = PersistentHistory::open(&path).unwrap();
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
        let mut reopened = PersistentHistory::open(&path).unwrap();
        let page = reopened
            .search(&SearchQuery {
                text: "terminal".into(),
                offset: 0,
                limit: 10,
                include_pinned: true,
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(
            page.items[0].plain_text.as_deref(),
            Some("macOS 持久化文本")
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn x11_capabilities_keep_tier_a_when_source_application_is_unavailable() {
        let capabilities = X11Capabilities::tier_a_without_source_app("窗口属性不可见");
        assert_eq!(capabilities.tier, X11CapabilityTier::TierA);
        assert_eq!(capabilities.clipboard, CapabilityStatus::Available);
        assert_eq!(
            capabilities.source_app,
            CapabilityStatus::Unavailable {
                reason: "窗口属性不可见".into(),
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
