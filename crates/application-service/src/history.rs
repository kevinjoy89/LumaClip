use super::{CaptureResult, ClipboardObservation, HistoryPort, PortError};
use clipboard_domain::{ClipKind, ClipRecord, SearchPage, SearchQuery, SensitiveState, SourceApp};
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 仅保存纯文本条目的本地历史存储
///
/// 该实现使用无依赖的行式编码，便于在 Windows、macOS 和 Linux 上复用同一套测试
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct PersistentHistory {
    path: PathBuf,
    records: Vec<ClipRecord>,
    next_id: i64,
    ignored_source_apps: Vec<String>,
}

impl PersistentHistory {
    /// 打开本地历史文件并恢复已保存的条目
    ///
    /// @param path 历史文件路径
    /// @return 已恢复的历史存储
    /// @throws PortError 文件读取或解析失败时返回
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, PortError> {
        let path = path.into();
        let records = if path.exists() {
            let bytes = fs::read(&path).map_err(|error| {
                PortError::new("history_read_failed", format!("读取历史文件失败: {error}"))
            })?;
            decode_records(&bytes)?
        } else {
            Vec::new()
        };
        let next_id = records
            .iter()
            .map(|record| record.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let ignored_source_apps = read_ignored_source_apps(&path)?;
        Ok(Self {
            path,
            records,
            next_id,
            ignored_source_apps,
        })
    }

    /// 创建一个内存历史并在需要时绑定持久化路径
    ///
    /// 该构造方法主要用于测试首次写入路径，文件存在时仍会恢复已有内容
    ///
    /// @param path 历史文件路径
    /// @return 已打开的历史存储
    /// @throws PortError 文件读取或解析失败时返回
    pub fn new(path: impl Into<PathBuf>) -> Result<Self, PortError> {
        Self::open(path)
    }

    /// 返回当前历史文件路径
    ///
    /// @return 历史文件路径
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 返回当前已保存条目的只读视图
    ///
    /// @return 历史条目切片
    pub fn records(&self) -> &[ClipRecord] {
        &self.records
    }

    /// 将当前历史编码并写入本地文件
    ///
    /// @return 写入成功时返回 `Ok(())`
    /// @throws PortError 创建目录或写文件失败时返回
    fn persist(&self) -> Result<(), PortError> {
        let encoded = encode_records(&self.records);
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|error| {
                PortError::new("history_write_failed", format!("创建历史目录失败: {error}"))
            })?;
        }
        fs::write(&self.path, encoded).map_err(|error| {
            PortError::new("history_write_failed", format!("写入历史文件失败: {error}"))
        })
    }

    /// 将来源应用忽略规则写入独立的本地文件
    ///
    /// @return 写入成功时返回 `Ok(())`
    /// @throws PortError 创建目录或写文件失败时返回
    fn persist_ignored_source_apps(&self) -> Result<(), PortError> {
        let path = ignored_source_path(&self.path);
        let encoded = self
            .ignored_source_apps
            .iter()
            .map(|name| hex_encode(name))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|error| {
                PortError::new(
                    "history_write_failed",
                    format!("创建忽略规则目录失败: {error}"),
                )
            })?;
        }
        fs::write(path, encoded).map_err(|error| {
            PortError::new("history_write_failed", format!("写入忽略规则失败: {error}"))
        })
    }
}

impl HistoryPort for PersistentHistory {
    fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
        let needle = query.text.trim().to_lowercase();
        let mut matches = self
            .records
            .iter()
            .filter(|record| query.include_pinned || !record.pinned)
            .filter(|record| needle.is_empty() || searchable(record).contains(&needle))
            .cloned()
            .collect::<Vec<_>>();
        matches.sort_by(compare_recent);

        let total = matches.len() as u32;
        let start = query.offset as usize;
        let end = start
            .saturating_add(query.limit as usize)
            .min(matches.len());
        let items = if start < matches.len() {
            matches[start..end].to_vec()
        } else {
            Vec::new()
        };
        let next_offset = (end < matches.len()).then_some(end as u32);
        Ok(SearchPage {
            items,
            total,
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
            .ok_or_else(|| PortError::new("clip_not_found", format!("未找到剪切板条目 {id}")))?;
        record.pinned = !record.pinned;
        let updated = record.clone();
        self.persist()?;
        Ok(updated)
    }

    fn delete(&mut self, id: i64) -> Result<bool, PortError> {
        let before = self.records.len();
        self.records.retain(|record| record.id != id);
        if self.records.len() != before {
            self.persist()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
        let deleted = self
            .records
            .iter()
            .filter(|record| !record.pinned)
            .map(|record| record.id)
            .collect::<Vec<_>>();
        self.records.retain(|record| record.pinned);
        self.persist()?;
        Ok(deleted)
    }

    fn capture(&mut self, observation: &ClipboardObservation) -> Result<CaptureResult, PortError> {
        if observation.plain_text.is_empty()
            || observation.sensitive != SensitiveState::Normal
            || super::contains_sensitive_marker(&observation.plain_text)
            || observation.source_app.as_ref().is_some_and(|source| {
                self.ignored_source_apps
                    .iter()
                    .any(|name| name == &source.process_name.trim().to_lowercase())
            })
        {
            return Ok(CaptureResult::Ignored);
        }

        if let Some(record) = self.records.iter_mut().find(|record| {
            record.kind == ClipKind::Text
                && record.plain_text.as_deref() == Some(observation.plain_text.as_str())
        }) {
            record.created_at_ms = observation.observed_at_ms;
            record.preview = preview(&observation.plain_text);
            record.source_app = observation.source_app.clone();
            let updated = record.clone();
            self.persist()?;
            return Ok(CaptureResult::Updated(updated));
        }

        let record = ClipRecord {
            id: self.next_id,
            kind: ClipKind::Text,
            preview: preview(&observation.plain_text),
            plain_text: Some(observation.plain_text.clone()),
            source_app: observation.source_app.clone(),
            created_at_ms: observation.observed_at_ms,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        };
        self.next_id = self.next_id.saturating_add(1);
        self.records.push(record.clone());
        self.persist()?;
        Ok(CaptureResult::Added(record))
    }

    fn mark_used(&mut self, id: i64) -> Result<(), PortError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| PortError::new("clock_failed", format!("读取系统时间失败: {error}")))?
            .as_millis() as i64;
        let record = self
            .records
            .iter_mut()
            .find(|record| record.id == id)
            .ok_or_else(|| PortError::new("clip_not_found", format!("未找到剪切板条目 {id}")))?;
        record.last_used_at_ms = Some(now);
        self.persist()
    }

    fn ignored_source_apps(&mut self) -> Result<Vec<String>, PortError> {
        Ok(self.ignored_source_apps.clone())
    }

    fn set_source_app_ignored(
        &mut self,
        process_name: &str,
        ignored: bool,
    ) -> Result<(), PortError> {
        let process_name = process_name.trim().to_lowercase();
        if ignored {
            if !self
                .ignored_source_apps
                .iter()
                .any(|name| name == &process_name)
            {
                self.ignored_source_apps.push(process_name);
            }
        } else {
            self.ignored_source_apps
                .retain(|name| name != &process_name);
        }
        self.persist_ignored_source_apps()
    }
}

/// 返回来源应用忽略规则的伴随文件路径
///
/// @param history_path 历史文件路径
/// @return 忽略规则伴随文件路径
fn ignored_source_path(history_path: &Path) -> PathBuf {
    let mut path = history_path.as_os_str().to_os_string();
    path.push(".ignored-sources");
    PathBuf::from(path)
}

/// 读取来源应用忽略规则
///
/// @param history_path 历史文件路径
/// @return 已规范化的来源应用进程标识
/// @throws PortError 忽略规则文件读取或解析失败时返回
fn read_ignored_source_apps(history_path: &Path) -> Result<Vec<String>, PortError> {
    let path = ignored_source_path(history_path);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path).map_err(|error| {
        PortError::new("history_read_failed", format!("读取忽略规则失败: {error}"))
    })?;
    content
        .lines()
        .map(|line| hex_decode(line).map(|value| value.trim().to_lowercase()))
        .collect()
}

/// 组合历史条目中可用于搜索的文本字段
///
/// @param record 历史条目
/// @return 统一为小写的搜索文本
fn searchable(record: &ClipRecord) -> String {
    let mut value = record.preview.to_lowercase();
    if let Some(text) = &record.plain_text {
        value.push(' ');
        value.push_str(&text.to_lowercase());
    }
    if let Some(source) = &record.source_app {
        value.push(' ');
        value.push_str(&source.process_name.to_lowercase());
        if let Some(display_name) = &source.display_name {
            value.push(' ');
            value.push_str(&display_name.to_lowercase());
        }
    }
    value
}

/// 按最近使用和最近复制时间倒序比较历史条目
///
/// @param left 左侧条目
/// @param right 右侧条目
/// @return 排序比较结果
fn compare_recent(left: &ClipRecord, right: &ClipRecord) -> Ordering {
    let left_time = left.last_used_at_ms.unwrap_or(left.created_at_ms);
    let right_time = right.last_used_at_ms.unwrap_or(right.created_at_ms);
    right_time
        .cmp(&left_time)
        .then_with(|| right.created_at_ms.cmp(&left.created_at_ms))
        .then_with(|| right.id.cmp(&left.id))
}

/// 生成受长度限制的纯文本预览
///
/// @param text 原始文本
/// @return 最多包含 240 个字符的预览
fn preview(text: &str) -> String {
    text.chars().take(240).collect()
}

/// 将历史条目编码为无依赖的行式格式
///
/// @param records 历史条目
/// @return 可写入文件的编码文本
fn encode_records(records: &[ClipRecord]) -> String {
    records
        .iter()
        .map(|record| {
            let source_process = record
                .source_app
                .as_ref()
                .map(|source| hex_encode(&source.process_name))
                .unwrap_or_default();
            let source_display = record
                .source_app
                .as_ref()
                .and_then(|source| source.display_name.as_deref())
                .map(hex_encode)
                .unwrap_or_default();
            let plain_text = record
                .plain_text
                .as_deref()
                .map(hex_encode)
                .unwrap_or_default();
            let last_used = record
                .last_used_at_ms
                .map(|value| value.to_string())
                .unwrap_or_default();
            format!(
                "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}\n",
                record.id,
                kind_code(record.kind),
                hex_encode(&record.preview),
                plain_text,
                source_process,
                source_display,
                record.created_at_ms,
                last_used,
                if record.pinned { 1 } else { 0 },
                sensitive_code(record.sensitive),
            )
        })
        .collect()
}

/// 从行式格式恢复历史条目
///
/// @param bytes 历史文件字节
/// @return 恢复后的历史条目
/// @throws PortError 文件不是合法编码时返回
fn decode_records(bytes: &[u8]) -> Result<Vec<ClipRecord>, PortError> {
    let content = String::from_utf8(bytes.to_vec()).map_err(|error| {
        PortError::new(
            "history_decode_failed",
            format!("历史文件不是 UTF-8: {error}"),
        )
    })?;
    content
        .lines()
        .enumerate()
        .map(|(line_number, line)| {
            decode_record(line).map_err(|error| {
                PortError::new(
                    "history_decode_failed",
                    format!("历史文件第 {} 行无效: {}", line_number + 1, error.message),
                )
            })
        })
        .collect()
}

/// 解码一行历史记录
///
/// @param line 历史记录行
/// @return 解码后的历史条目
/// @throws PortError 字段无效时返回
fn decode_record(line: &str) -> Result<ClipRecord, PortError> {
    let fields = line.split('|').collect::<Vec<_>>();
    if fields.len() != 10 {
        return Err(PortError::new("history_decode_failed", "字段数量不正确"));
    }
    let id = parse_field(fields[0], "条目标识")?;
    let kind = parse_kind(fields[1])?;
    let preview = hex_decode(fields[2])?;
    let plain_text = (!fields[3].is_empty())
        .then(|| hex_decode(fields[3]))
        .transpose()?;
    let source_app = if fields[4].is_empty() {
        None
    } else {
        Some(SourceApp {
            process_name: hex_decode(fields[4])?,
            display_name: (!fields[5].is_empty())
                .then(|| hex_decode(fields[5]))
                .transpose()?,
        })
    };
    let created_at_ms = parse_field(fields[6], "创建时间")?;
    let last_used_at_ms = (!fields[7].is_empty())
        .then(|| parse_field(fields[7], "最近使用时间"))
        .transpose()?;
    let pinned = match fields[8] {
        "0" => false,
        "1" => true,
        _ => return Err(PortError::new("history_decode_failed", "固定状态无效")),
    };
    let sensitive = parse_sensitive(fields[9])?;
    Ok(ClipRecord {
        id,
        kind,
        preview,
        plain_text,
        source_app,
        created_at_ms,
        last_used_at_ms,
        pinned,
        sensitive,
    })
}

/// 解析带字段名称的整数
///
/// @param value 字段文本
/// @param name 字段名称
/// @return 解析后的整数
/// @throws PortError 字段不是整数时返回
fn parse_field(value: &str, name: &str) -> Result<i64, PortError> {
    value
        .parse()
        .map_err(|error| PortError::new("history_decode_failed", format!("{name}无效: {error}")))
}

/// 将内容类型编码为稳定字符串
///
/// @param kind 内容类型
/// @return 内容类型编码
fn kind_code(kind: ClipKind) -> &'static str {
    match kind {
        ClipKind::Text => "text",
        ClipKind::Html => "html",
        ClipKind::Image => "image",
        ClipKind::FileUri => "file",
    }
}

/// 从稳定字符串解析内容类型
///
/// @param value 内容类型编码
/// @return 内容类型
/// @throws PortError 编码未知时返回
fn parse_kind(value: &str) -> Result<ClipKind, PortError> {
    match value {
        "text" => Ok(ClipKind::Text),
        "html" => Ok(ClipKind::Html),
        "image" => Ok(ClipKind::Image),
        "file" => Ok(ClipKind::FileUri),
        _ => Err(PortError::new("history_decode_failed", "内容类型无效")),
    }
}

/// 将敏感状态编码为稳定字符串
///
/// @param state 敏感状态
/// @return 敏感状态编码
fn sensitive_code(state: SensitiveState) -> &'static str {
    match state {
        SensitiveState::Normal => "normal",
        SensitiveState::Excluded => "excluded",
        SensitiveState::PendingReview => "pending",
    }
}

/// 从稳定字符串解析敏感状态
///
/// @param value 敏感状态编码
/// @return 敏感状态
/// @throws PortError 编码未知时返回
fn parse_sensitive(value: &str) -> Result<SensitiveState, PortError> {
    match value {
        "normal" => Ok(SensitiveState::Normal),
        "excluded" => Ok(SensitiveState::Excluded),
        "pending" => Ok(SensitiveState::PendingReview),
        _ => Err(PortError::new("history_decode_failed", "敏感状态无效")),
    }
}

/// 将文本编码为不含分隔符的十六进制文本
///
/// @param value 原始文本
/// @return 十六进制编码
fn hex_encode(value: &str) -> String {
    value
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 将十六进制文本还原为 UTF-8 文本
///
/// @param value 十六进制编码
/// @return 还原后的文本
/// @throws PortError 编码或 UTF-8 无效时返回
fn hex_decode(value: &str) -> Result<String, PortError> {
    if !value.len().is_multiple_of(2) {
        return Err(PortError::new(
            "history_decode_failed",
            "十六进制字段长度无效",
        ));
    }
    let bytes = (0..value.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&value[index..index + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            PortError::new(
                "history_decode_failed",
                format!("十六进制字段无效: {error}"),
            )
        })?;
    String::from_utf8(bytes).map_err(|error| {
        PortError::new(
            "history_decode_failed",
            format!("文本字段不是 UTF-8: {error}"),
        )
    })
}
