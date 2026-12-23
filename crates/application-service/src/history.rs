use super::{
    CaptureResult, ClipboardObservation, ClipboardRepresentation, ClipboardRepresentations,
    HistoryPort, PortError,
};
use clipboard_domain::{ClipKind, ClipRecord, SearchPage, SearchQuery, SensitiveState, SourceApp};
use rusqlite::{params, types::Type, Connection};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 提供历史服务当前时间的端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait HistoryClock: Send {
    /// 返回当前 Unix 毫秒时间戳
    ///
    /// @return 当前时间戳
    fn now_ms(&self) -> i64;
}

/// 使用系统时钟的历史时间端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Default)]
pub struct SystemHistoryClock;

impl HistoryClock for SystemHistoryClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or_default()
    }
}

/// 历史自动保留策略
///
/// 固定条目不计入数量和时间清理，默认最多保留 10000 条且保留最近 30 天
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// 非固定条目的最大数量
    pub max_items: usize,
    /// 非固定条目的最大年龄，单位为毫秒
    pub max_age_ms: i64,
}

impl RetentionPolicy {
    /// 创建一个历史保留策略
    ///
    /// @param max_items 非固定条目的最大数量
    /// @param max_age_ms 非固定条目的最大年龄，单位为毫秒
    /// @return 历史保留策略
    pub const fn new(max_items: usize, max_age_ms: i64) -> Self {
        Self {
            max_items,
            max_age_ms,
        }
    }
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self::new(10_000, 30 * 24 * 60 * 60 * 1_000)
    }
}

/// 历史保留策略的语义别名
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub type HistoryRetentionPolicy = RetentionPolicy;

/// 可用于计算条目身份的内容表示
///
/// 该类型只参与去重身份计算，不代表历史持久化格式
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentRepresentation {
    /// 纯文本表示
    PlainText(String),
    /// HTML 表示
    Html(String),
    /// 图片内容的稳定指纹
    ImageFingerprint(String),
    /// 文件或 URI 表示
    FileUri(String),
}

/// 同一剪切板条目的内容表示集合
///
/// 表示顺序不会影响身份，集合内容本身不会被 PersistentHistory 持久化
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepresentationSet {
    representations: Vec<ContentRepresentation>,
}

impl RepresentationSet {
    /// 创建内容表示集合
    ///
    /// @param representations 内容表示迭代器
    /// @return 内容表示集合
    pub fn new<I>(representations: I) -> Self
    where
        I: IntoIterator<Item = ContentRepresentation>,
    {
        Self {
            representations: representations.into_iter().collect(),
        }
    }

    /// 返回不受表示顺序影响的稳定身份
    ///
    /// @return 内容表示集合身份
    pub fn identity(&self) -> String {
        let mut values = self
            .representations
            .iter()
            .map(ContentRepresentation::identity)
            .collect::<Vec<_>>();
        values.sort_unstable();
        values.dedup();
        values.join("\u{1f}")
    }

    /// 判断两个表示集合是否等价
    ///
    /// @param other 待比较的表示集合
    /// @return 表示集合身份相同时返回 `true`
    pub fn equivalent_to(&self, other: &Self) -> bool {
        self.identity() == other.identity()
    }
}

impl ContentRepresentation {
    /// 生成单个表示的稳定身份片段
    ///
    /// @param self 当前内容表示
    /// @return 带类型前缀的身份片段
    fn identity(&self) -> String {
        match self {
            Self::PlainText(value) => format!("text:{}", hex_encode(value)),
            Self::Html(value) => format!("html:{}", hex_encode(value)),
            Self::ImageFingerprint(value) => format!("image:{}", hex_encode(value)),
            Self::FileUri(value) => format!("file:{}", hex_encode(value)),
        }
    }
}

/// 仅保存纯文本条目的本地历史存储
///
/// 该实现使用无依赖的行式编码，便于在 Windows、macOS 和 Linux 上复用同一套测试
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct PersistentHistory {
    path: PathBuf,
    sqlite_path: PathBuf,
    records: Vec<ClipRecord>,
    next_id: i64,
    clock: Box<dyn HistoryClock>,
    retention: RetentionPolicy,
    ignored_source_apps: Vec<String>,
    representations: HashMap<i64, ClipboardRepresentations>,
}

impl PersistentHistory {
    /// 打开本地历史文件并恢复已保存的条目
    ///
    /// @param path 历史文件路径
    /// @return 已恢复的历史存储
    /// @throws PortError 文件读取或解析失败时返回
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, PortError> {
        Self::open_with_clock(path, SystemHistoryClock)
    }

    /// 使用指定时钟打开本地历史文件
    ///
    /// @param path 历史文件路径
    /// @param clock 历史时间端口
    /// @return 已恢复的历史存储
    /// @throws PortError 文件读取或解析失败时返回
    pub fn open_with_clock<C>(path: impl Into<PathBuf>, clock: C) -> Result<Self, PortError>
    where
        C: HistoryClock + 'static,
    {
        let path = path.into();
        let sqlite_path = sqlite_history_path(&path);
        let sqlite_state = if sqlite_path.exists() {
            read_sqlite_state(&sqlite_path)?
        } else {
            None
        };
        let mut records = if let Some((records, _, _)) = sqlite_state.as_ref() {
            records.clone()
        } else if path.exists() {
            let bytes = fs::read(&path).map_err(|error| {
                PortError::new("history_read_failed", format!("读取历史文件失败: {error}"))
            })?;
            decode_records(&bytes)?
        } else {
            Vec::new()
        };
        for record in &mut records {
            record.source_app = super::normalize_source_app(record.source_app.take());
        }
        let next_id = records
            .iter()
            .map(|record| record.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        let ignored_source_apps = sqlite_state
            .as_ref()
            .map(|(_, _, ignored)| ignored.clone())
            .unwrap_or(read_ignored_source_apps(&path)?);
        let mut representations: HashMap<i64, ClipboardRepresentations> = records
            .iter()
            .filter_map(|record| {
                record.plain_text.as_ref().map(|text| {
                    (
                        record.id,
                        ClipboardRepresentations::from_plain_text(text.clone()),
                    )
                })
            })
            .collect();
        for (id, values) in sqlite_state
            .as_ref()
            .map(|(_, representations, _)| representations.clone())
            .unwrap_or(read_representations(&path)?)
        {
            if records.iter().any(|record| record.id == id) {
                representations.insert(id, values);
            }
        }
        let history = Self {
            path,
            sqlite_path,
            records,
            next_id,
            clock: Box::new(clock),
            retention: RetentionPolicy::default(),
            ignored_source_apps,
            representations,
        };
        if sqlite_state.is_none() {
            history.persist_sqlite()?;
        }
        Ok(history)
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

    /// 使用指定时钟创建历史存储
    ///
    /// @param path 历史文件路径
    /// @param clock 历史时间端口
    /// @return 已打开的历史存储
    /// @throws PortError 文件读取或解析失败时返回
    pub fn new_with_clock<C>(path: impl Into<PathBuf>, clock: C) -> Result<Self, PortError>
    where
        C: HistoryClock + 'static,
    {
        Self::open_with_clock(path, clock)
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

    /// 返回当前自动保留策略
    ///
    /// @return 自动保留策略
    pub fn retention_policy(&self) -> RetentionPolicy {
        self.retention
    }

    /// 更新自动保留策略
    ///
    /// @param policy 新的自动保留策略
    pub fn set_retention_policy(&mut self, policy: RetentionPolicy) {
        self.retention = policy;
    }

    /// 返回当前历史时钟读取的时间
    ///
    /// @return 当前 Unix 毫秒时间戳
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// 按指定时间执行数量和年龄清理
    ///
    /// 固定条目始终保留，先删除超龄条目，再删除最旧的超出数量上限的普通条目
    ///
    /// @param now_ms 清理基准时间
    /// @return 已删除条目标识列表
    /// @throws PortError 历史文件写入失败时返回
    pub fn cleanup_at(&mut self, now_ms: i64) -> Result<Vec<i64>, PortError> {
        let cutoff = now_ms.saturating_sub(self.retention.max_age_ms.max(0));
        let mut candidates = self
            .records
            .iter()
            .filter(|record| !record.pinned)
            .cloned()
            .collect::<Vec<_>>();
        candidates.sort_by(compare_recent);

        let mut delete_ids = candidates
            .iter()
            .filter(|record| activity_time(record) < cutoff)
            .map(|record| record.id)
            .collect::<Vec<_>>();

        let remaining_count = candidates.len().saturating_sub(delete_ids.len());
        if remaining_count > self.retention.max_items {
            let extra = remaining_count - self.retention.max_items;
            let extra_ids = candidates
                .iter()
                .filter(|record| !delete_ids.contains(&record.id))
                .rev()
                .take(extra)
                .map(|record| record.id)
                .collect::<Vec<_>>();
            delete_ids.extend(extra_ids);
        }

        if delete_ids.is_empty() {
            return Ok(delete_ids);
        }
        self.records
            .retain(|record| !delete_ids.contains(&record.id));
        for id in &delete_ids {
            self.representations.remove(id);
        }
        self.persist()?;
        Ok(delete_ids)
    }

    /// 使用注入的时钟执行数量和年龄清理
    ///
    /// @return 已删除条目标识列表
    /// @throws PortError 历史文件写入失败时返回
    pub fn cleanup(&mut self) -> Result<Vec<i64>, PortError> {
        self.cleanup_at(self.now_ms())
    }

    /// 显式删除全部历史记录，包括固定条目
    ///
    /// @return 已删除条目标识列表
    /// @throws PortError 历史文件写入失败时返回
    pub fn clear_all_records(&mut self) -> Result<Vec<i64>, PortError> {
        let deleted = self
            .records
            .iter()
            .map(|record| record.id)
            .collect::<Vec<_>>();
        if !deleted.is_empty() {
            self.records.clear();
            self.representations.clear();
            self.persist()?;
        }
        Ok(deleted)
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
        atomic_write(&self.path, encoded, "写入历史文件失败")?;
        self.persist_representations()?;
        self.persist_sqlite()
    }

    fn persist_sqlite(&self) -> Result<(), PortError> {
        let parent = self
            .sqlite_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty());
        if let Some(parent) = parent {
            fs::create_dir_all(parent).map_err(|e| {
                PortError::new(
                    "history_write_failed",
                    format!("创建 SQLite 历史目录失败: {e}"),
                )
            })?;
        }
        let mut connection = Connection::open(&self.sqlite_path).map_err(|e| {
            PortError::new("history_write_failed", format!("打开 SQLite 历史失败: {e}"))
        })?;
        connection.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS schema_version(version INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS clips(id INTEGER PRIMARY KEY,kind INTEGER NOT NULL,preview TEXT NOT NULL,plain_text TEXT,source_process TEXT,source_display TEXT,created_at_ms INTEGER NOT NULL,last_used_at_ms INTEGER,pinned INTEGER NOT NULL,sensitive INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS representations(clip_id INTEGER NOT NULL,ordinal INTEGER NOT NULL,kind TEXT NOT NULL,mime_type TEXT,name TEXT,uri TEXT,data BLOB,PRIMARY KEY(clip_id,ordinal)); CREATE TABLE IF NOT EXISTS ignored_source_apps(process_name TEXT PRIMARY KEY); CREATE VIRTUAL TABLE IF NOT EXISTS clips_fts USING fts5(clip_id UNINDEXED, searchable);").map_err(|e| PortError::new("history_write_failed", format!("初始化 SQLite 历史失败: {e}")))?;
        let transaction = connection.transaction().map_err(|e| {
            PortError::new("history_write_failed", format!("开启 SQLite 事务失败: {e}"))
        })?;
        transaction
            .execute("INSERT INTO schema_version(version) SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM schema_version)", [])
            .map_err(|e| PortError::new("history_write_failed", format!("写入 SQLite schema 版本失败: {e}")))?;
        transaction
            .execute_batch("DELETE FROM clips; DELETE FROM representations; DELETE FROM ignored_source_apps; DELETE FROM clips_fts;")
            .map_err(|e| PortError::new("history_write_failed", format!("清理 SQLite 历史失败: {e}")))?;
        for record in &self.records {
            transaction
                .execute(
                    "INSERT INTO clips VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                    params![
                        record.id,
                        encode_clip_kind(record.kind),
                        record.preview,
                        record.plain_text,
                        record.source_app.as_ref().map(|s| s.process_name.clone()),
                        record
                            .source_app
                            .as_ref()
                            .and_then(|s| s.display_name.clone()),
                        record.created_at_ms,
                        record.last_used_at_ms,
                        i64::from(record.pinned),
                        encode_sensitive_state(record.sensitive)
                    ],
                )
                .map_err(|e| {
                    PortError::new("history_write_failed", format!("写入 SQLite 条目失败: {e}"))
                })?;
            if let Some(values) = self.representations.get(&record.id) {
                for (ordinal, value) in values.iter().enumerate() {
                    let (kind, mime, name, uri, data) = sqlite_representation(value);
                    transaction
                        .execute(
                            "INSERT INTO representations VALUES (?1,?2,?3,?4,?5,?6,?7)",
                            params![record.id, ordinal as i64, kind, mime, name, uri, data],
                        )
                        .map_err(|e| {
                            PortError::new(
                                "history_write_failed",
                                format!("写入 SQLite 表示失败: {e}"),
                            )
                        })?;
                }
            }
            transaction
                .execute(
                    "INSERT INTO clips_fts(clip_id, searchable) VALUES (?1, ?2)",
                    params![
                        record.id,
                        searchable_fields_with_representations(
                            record,
                            self.representations.get(&record.id),
                        )
                        .join(" ")
                    ],
                )
                .map_err(|e| {
                    PortError::new(
                        "history_write_failed",
                        format!("写入 SQLite 搜索索引失败: {e}"),
                    )
                })?;
        }
        for name in &self.ignored_source_apps {
            transaction
                .execute("INSERT INTO ignored_source_apps VALUES (?1)", [name])
                .map_err(|e| {
                    PortError::new(
                        "history_write_failed",
                        format!("写入 SQLite 忽略规则失败: {e}"),
                    )
                })?;
        }
        transaction.commit().map_err(|e| {
            PortError::new("history_write_failed", format!("提交 SQLite 事务失败: {e}"))
        })
    }

    /// 将内容表示写入独立伴随文件，避免改变旧历史文件的字段契约
    ///
    /// @return 写入成功时返回 `Ok(())`
    /// @throws PortError 创建目录或写文件失败时返回
    fn persist_representations(&self) -> Result<(), PortError> {
        let path = representations_path(&self.path);
        let encoded = self
            .representations
            .iter()
            .filter(|(id, _)| self.records.iter().any(|record| record.id == **id))
            .map(|(id, values)| format!("{}|{}", id, encode_representations(values)))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|error| {
                PortError::new("history_write_failed", format!("创建表示目录失败: {error}"))
            })?;
        }
        atomic_write(&path, encoded, "写入表示失败")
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
        atomic_write(&path, encoded, "写入忽略规则失败")
    }
}

/// 通过同目录临时文件和原子替换写入持久化内容
///
/// 同目录替换避免进程中断时留下半截主文件；临时文件名包含进程和时间，避免并行实例互相覆盖。
///
/// @param path 目标文件路径
/// @param contents 待写入内容
/// @param context 面向用户的错误上下文
/// @return 写入并替换成功时返回 `Ok(())`
/// @throws PortError 文件系统写入或替换失败时返回
fn atomic_write(path: &Path, contents: String, context: &str) -> Result<(), PortError> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temporary = path.with_extension(format!("tmp.{}.{}", std::process::id(), stamp));
    if let Err(error) = fs::write(&temporary, contents) {
        let _ = fs::remove_file(&temporary);
        return Err(PortError::new(
            "history_write_failed",
            format!("{context}: {error}"),
        ));
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(PortError::new(
            "history_write_failed",
            format!("{context}: {error}"),
        ));
    }
    Ok(())
}

impl HistoryPort for PersistentHistory {
    fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
        let tokens = query
            .text
            .split_whitespace()
            .map(normalize_search_text)
            .filter(|token| !token.is_empty())
            .collect::<Vec<_>>();
        let mut matches = self
            .records
            .iter()
            .filter(|record| query.include_pinned || !record.pinned)
            .filter(|record| record.sensitive != SensitiveState::Excluded)
            .filter_map(|record| {
                relevance_score(record, self.representations.get(&record.id), &tokens)
                    .map(|score| (score, record.clone()))
            })
            .collect::<Vec<_>>();
        matches.sort_by(|(left_score, left), (right_score, right)| {
            right_score
                .cmp(left_score)
                .then_with(|| right.pinned.cmp(&left.pinned))
                .then_with(|| compare_recent(left, right))
        });

        let total = matches.len() as u32;
        let start = query.offset as usize;
        let end = start
            .saturating_add(query.limit as usize)
            .min(matches.len());
        let items = if start < matches.len() {
            matches[start..end]
                .iter()
                .map(|(_, record)| record.clone())
                .collect()
        } else {
            Vec::new()
        };
        let next_offset = (query.limit != 0 && end < matches.len()).then_some(end as u32);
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
            self.representations.remove(&id);
            self.persist()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn delete_many(&mut self, ids: &[i64]) -> Result<Vec<i64>, PortError> {
        let mut deleted = Vec::new();
        self.records.retain(|record| {
            if ids.contains(&record.id) {
                deleted.push(record.id);
                false
            } else {
                true
            }
        });
        for id in &deleted {
            self.representations.remove(id);
        }
        if !deleted.is_empty() {
            self.persist()?;
        }
        Ok(deleted)
    }

    fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
        let deleted = self
            .records
            .iter()
            .filter(|record| !record.pinned)
            .map(|record| record.id)
            .collect::<Vec<_>>();
        self.records.retain(|record| record.pinned);
        for id in &deleted {
            self.representations.remove(id);
        }
        self.persist()?;
        Ok(deleted)
    }

    fn clear_all(&mut self) -> Result<Vec<i64>, PortError> {
        let deleted = self.clear_all_records()?;
        self.representations.clear();
        self.persist_representations()?;
        self.persist_sqlite()?;
        Ok(deleted)
    }

    fn retention_cleanup(&mut self) -> Result<Vec<i64>, PortError> {
        self.cleanup()
    }

    fn capture(&mut self, observation: &ClipboardObservation) -> Result<CaptureResult, PortError> {
        self.capture_with_representations(observation)
    }

    fn capture_with_representations(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureResult, PortError> {
        let source_app = super::normalize_source_app(observation.source_app.clone());
        if (observation.plain_text.is_empty() && observation.representations.as_slice().is_empty())
            || observation.sensitive != SensitiveState::Normal
            || super::contains_sensitive_marker(&observation.plain_text)
            || super::contains_sensitive_representation(&observation.representations)
        {
            return Ok(CaptureResult::Ignored);
        }
        if observation.exceeds_size_limit() {
            return Err(PortError::new(
                super::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                "剪切板对象超过单项大小限制",
            ));
        }
        if source_app.as_ref().is_some_and(|source| {
            self.ignored_source_apps
                .iter()
                .any(|name| name == &source.process_name.trim().to_lowercase())
        }) {
            return Ok(CaptureResult::Ignored);
        }

        let incoming_identity = representations_identity(&observation.representations);
        let existing_id = self.records.iter().find_map(|record| {
            let identity = self
                .representations
                .get(&record.id)
                .map(representations_identity)
                .or_else(|| {
                    record.plain_text.as_ref().map(|text| {
                        representations_identity(&ClipboardRepresentations::from_plain_text(
                            text.clone(),
                        ))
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
            record.preview =
                representation_preview(&observation.representations, &observation.plain_text);
            record.source_app = source_app.clone();
            let updated = record.clone();
            self.representations
                .insert(record.id, observation.representations.clone());
            self.persist()?;
            self.cleanup_at(observation.observed_at_ms)?;
            return Ok(CaptureResult::Updated(updated));
        }

        let record = ClipRecord {
            id: self.next_id,
            kind: representation_kind(&observation.representations),
            preview: representation_preview(&observation.representations, &observation.plain_text),
            plain_text: (!observation.plain_text.is_empty())
                .then(|| observation.plain_text.clone()),
            source_app,
            created_at_ms: observation.observed_at_ms,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        };
        self.next_id = self.next_id.saturating_add(1);
        self.records.push(record.clone());
        self.representations
            .insert(record.id, observation.representations.clone());
        self.persist()?;
        self.cleanup_at(observation.observed_at_ms)?;
        Ok(CaptureResult::Added(record))
    }

    fn mark_used(&mut self, id: i64) -> Result<(), PortError> {
        self.mark_used_at(id, self.now_ms())
    }

    fn mark_used_at(&mut self, id: i64, now: i64) -> Result<(), PortError> {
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
        self.persist_ignored_source_apps()?;
        self.persist_sqlite()
    }

    fn representations(&mut self, id: i64) -> Result<Option<ClipboardRepresentations>, PortError> {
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

/// 返回内容表示伴随文件路径
///
/// @param history_path 历史文件路径
/// @return 内容表示伴随文件路径
fn representations_path(history_path: &Path) -> PathBuf {
    let mut path = history_path.as_os_str().to_os_string();
    path.push(".representations");
    PathBuf::from(path)
}

/// 返回 SQLite 历史数据库路径。
fn sqlite_history_path(history_path: &Path) -> PathBuf {
    let mut path = history_path.as_os_str().to_os_string();
    path.push(".sqlite");
    PathBuf::from(path)
}

type SqliteState = (
    Vec<ClipRecord>,
    Vec<(i64, ClipboardRepresentations)>,
    Vec<String>,
);

fn read_sqlite_state(path: &Path) -> Result<Option<SqliteState>, PortError> {
    let connection = Connection::open(path).map_err(|error| {
        PortError::new(
            "history_read_failed",
            format!("打开 SQLite 历史失败: {error}"),
        )
    })?;
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (version INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS clips (
                 id INTEGER PRIMARY KEY,
                 kind INTEGER NOT NULL,
                 preview TEXT NOT NULL,
                 plain_text TEXT,
                 source_process TEXT,
                 source_display TEXT,
                 created_at_ms INTEGER NOT NULL,
                 last_used_at_ms INTEGER,
                 pinned INTEGER NOT NULL,
                 sensitive INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS representations (
                 clip_id INTEGER NOT NULL,
                 ordinal INTEGER NOT NULL,
                 kind TEXT NOT NULL,
                 mime_type TEXT,
                 name TEXT,
                 uri TEXT,
                 data BLOB,
                 PRIMARY KEY (clip_id, ordinal)
             );
             CREATE TABLE IF NOT EXISTS ignored_source_apps (process_name TEXT PRIMARY KEY);
             CREATE VIRTUAL TABLE IF NOT EXISTS clips_fts USING fts5(clip_id UNINDEXED, searchable);
             INSERT INTO schema_version(version) SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM schema_version);",
        )
        .map_err(|error| PortError::new("history_write_failed", format!("初始化 SQLite 历史失败: {error}")))?;
    let mut statement = connection
        .prepare("SELECT id, kind, preview, plain_text, source_process, source_display, created_at_ms, last_used_at_ms, pinned, sensitive FROM clips ORDER BY id")
        .map_err(|error| PortError::new("history_read_failed", format!("读取 SQLite 条目失败: {error}")))?;
    let rows = statement
        .query_map([], |row| {
            let source_process: Option<String> = row.get(4)?;
            let source_display: Option<String> = row.get(5)?;
            Ok(ClipRecord {
                id: row.get(0)?,
                kind: decode_clip_kind(row.get::<_, i64>(1)?)?,
                preview: row.get(2)?,
                plain_text: row.get(3)?,
                source_app: source_process.map(|process_name| SourceApp {
                    process_name,
                    display_name: source_display,
                }),
                created_at_ms: row.get(6)?,
                last_used_at_ms: row.get(7)?,
                pinned: row.get::<_, i64>(8)? != 0,
                sensitive: decode_sensitive_state(row.get::<_, i64>(9)?)?,
            })
        })
        .map_err(|error| {
            PortError::new(
                "history_read_failed",
                format!("读取 SQLite 条目失败: {error}"),
            )
        })?;
    let records = rows.collect::<Result<Vec<_>, _>>().map_err(|error| {
        PortError::new(
            "history_read_failed",
            format!("解析 SQLite 条目失败: {error}"),
        )
    })?;
    let mut representations = Vec::new();
    let mut statement = connection.prepare("SELECT clip_id, ordinal, kind, mime_type, name, uri, data FROM representations ORDER BY clip_id, ordinal").map_err(|error| PortError::new("history_read_failed", format!("读取 SQLite 表示失败: {error}")))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<Vec<u8>>>(6)?,
            ))
        })
        .map_err(|error| {
            PortError::new(
                "history_read_failed",
                format!("读取 SQLite 表示失败: {error}"),
            )
        })?;
    let mut grouped: HashMap<i64, Vec<ClipboardRepresentation>> = HashMap::new();
    for row in rows {
        let (clip_id, _, kind, mime, name, uri, data) = row.map_err(|error| {
            PortError::new(
                "history_read_failed",
                format!("解析 SQLite 表示失败: {error}"),
            )
        })?;
        let value = match kind.as_str() {
            "plain" => ClipboardRepresentation::PlainText(sqlite_utf8(data, "纯文本")?),
            "html" => ClipboardRepresentation::Html(sqlite_utf8(data, "HTML")?),
            "rich" => ClipboardRepresentation::RichText {
                mime_type: sqlite_required(mime, "富文本 MIME")?,
                data: sqlite_required(data, "富文本数据")?,
            },
            "image" => ClipboardRepresentation::Image {
                mime_type: sqlite_required(mime, "图片 MIME")?,
                data: sqlite_required(data, "图片数据")?,
            },
            "file" => ClipboardRepresentation::File {
                name: sqlite_required(name, "文件名")?,
                mime_type: mime,
                uri: sqlite_required(uri, "文件 URI")?,
            },
            "uri" => ClipboardRepresentation::Uri {
                uri: sqlite_required(uri, "URI")?,
            },
            _ => continue,
        };
        grouped.entry(clip_id).or_default().push(value);
    }
    for (id, values) in grouped {
        representations.push((id, ClipboardRepresentations::new(values)));
    }
    let ignored = connection
        .prepare("SELECT process_name FROM ignored_source_apps ORDER BY process_name")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get(0))
                .and_then(|rows| rows.collect())
        })
        .map_err(|error| {
            PortError::new(
                "history_read_failed",
                format!("读取 SQLite 忽略规则失败: {error}"),
            )
        })?;
    Ok(Some((records, representations, ignored)))
}

fn decode_clip_kind(value: i64) -> rusqlite::Result<ClipKind> {
    match value {
        0 => Ok(ClipKind::Text),
        1 => Ok(ClipKind::Html),
        2 => Ok(ClipKind::Image),
        3 => Ok(ClipKind::FileUri),
        value => Err(rusqlite::Error::FromSqlConversionFailure(
            1,
            Type::Integer,
            format!("未知的 SQLite 剪贴板类型: {value}").into(),
        )),
    }
}
fn sqlite_required<T>(value: Option<T>, field: &str) -> Result<T, PortError> {
    value.ok_or_else(|| PortError::new("history_decode_failed", format!("SQLite 表示缺少 {field}")))
}
fn sqlite_utf8(value: Option<Vec<u8>>, field: &str) -> Result<String, PortError> {
    let bytes = sqlite_required(value, field)?;
    String::from_utf8(bytes).map_err(|error| {
        PortError::new(
            "history_decode_failed",
            format!("SQLite {field}不是 UTF-8: {error}"),
        )
    })
}
fn decode_sensitive_state(value: i64) -> rusqlite::Result<SensitiveState> {
    match value {
        0 => Ok(SensitiveState::Normal),
        1 => Ok(SensitiveState::Excluded),
        2 => Ok(SensitiveState::PendingReview),
        value => Err(rusqlite::Error::FromSqlConversionFailure(
            9,
            Type::Integer,
            format!("未知的 SQLite 敏感状态: {value}").into(),
        )),
    }
}
fn encode_clip_kind(value: ClipKind) -> i64 {
    match value {
        ClipKind::Text => 0,
        ClipKind::Html => 1,
        ClipKind::Image => 2,
        ClipKind::FileUri => 3,
    }
}
fn encode_sensitive_state(value: SensitiveState) -> i64 {
    match value {
        SensitiveState::Normal => 0,
        SensitiveState::Excluded => 1,
        SensitiveState::PendingReview => 2,
    }
}

type SqliteRepresentation = (
    &'static str,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Vec<u8>>,
);

fn sqlite_representation(value: &ClipboardRepresentation) -> SqliteRepresentation {
    match value {
        ClipboardRepresentation::PlainText(text) => {
            ("plain", None, None, None, Some(text.as_bytes().to_vec()))
        }
        ClipboardRepresentation::Html(text) => {
            ("html", None, None, None, Some(text.as_bytes().to_vec()))
        }
        ClipboardRepresentation::RichText { mime_type, data } => (
            "rich",
            Some(mime_type.clone()),
            None,
            None,
            Some(data.clone()),
        ),
        ClipboardRepresentation::Image { mime_type, data } => (
            "image",
            Some(mime_type.clone()),
            None,
            None,
            Some(data.clone()),
        ),
        ClipboardRepresentation::File {
            name,
            mime_type,
            uri,
        } => (
            "file",
            mime_type.clone(),
            Some(name.clone()),
            Some(uri.clone()),
            None,
        ),
        ClipboardRepresentation::Uri { uri } => ("uri", None, None, Some(uri.clone()), None),
    }
}

/// 生成全部表示集合的稳定身份
///
/// @param representations 内容表示集合
/// @return 与顺序无关的身份字符串
pub(crate) fn representations_identity(representations: &ClipboardRepresentations) -> String {
    let mut values = representations
        .as_slice()
        .iter()
        .map(|value| match value {
            ClipboardRepresentation::PlainText(text) => format!("text:{}", hex_encode(text)),
            ClipboardRepresentation::Html(html) => format!("html:{}", hex_encode(html)),
            ClipboardRepresentation::RichText { mime_type, data } => {
                format!("rich:{}:{}", hex_encode(mime_type), hex_encode_bytes(data))
            }
            ClipboardRepresentation::Image { mime_type, data } => {
                format!("image:{}:{}", hex_encode(mime_type), hex_encode_bytes(data))
            }
            ClipboardRepresentation::File {
                name,
                mime_type,
                uri,
            } => format!(
                "file:{}:{}:{}",
                hex_encode(name),
                mime_type.as_deref().map(hex_encode).unwrap_or_default(),
                hex_encode(uri)
            ),
            ClipboardRepresentation::Uri { uri } => format!("uri:{}", hex_encode(uri)),
        })
        .collect::<Vec<_>>();
    values.sort_unstable();
    values.dedup();
    values.join("\u{1f}")
}

/// 根据表示集合选择兼容的历史内容类型
///
/// @param representations 内容表示集合
/// @return 历史内容类型
fn representation_kind(representations: &ClipboardRepresentations) -> ClipKind {
    if representations
        .as_slice()
        .iter()
        .any(|value| matches!(value, ClipboardRepresentation::Image { .. }))
    {
        ClipKind::Image
    } else if representations.as_slice().iter().any(|value| {
        matches!(
            value,
            ClipboardRepresentation::File { .. } | ClipboardRepresentation::Uri { .. }
        )
    }) {
        ClipKind::FileUri
    } else if representations.as_slice().iter().any(|value| {
        matches!(
            value,
            ClipboardRepresentation::Html(_) | ClipboardRepresentation::RichText { .. }
        )
    }) {
        ClipKind::Html
    } else {
        ClipKind::Text
    }
}

/// 从表示集合生成安全且有限的列表预览
///
/// @param representations 内容表示集合
/// @param fallback 兼容旧观察结果的纯文本
/// @return 纯文本预览
fn representation_preview(representations: &ClipboardRepresentations, fallback: &str) -> String {
    let source = representations
        .preview_source()
        .unwrap_or_else(|| fallback.to_owned());
    preview(&source)
}

/// 将表示集合编码为伴随文件文本
///
/// @param representations 内容表示集合
/// @return 表示编码
fn encode_representations(representations: &ClipboardRepresentations) -> String {
    representations
        .as_slice()
        .iter()
        .map(|value| match value {
            ClipboardRepresentation::PlainText(text) => format!("p,{}", hex_encode(text)),
            ClipboardRepresentation::Html(html) => format!("h,{}", hex_encode(html)),
            ClipboardRepresentation::RichText { mime_type, data } => {
                format!("r,{},{}", hex_encode(mime_type), hex_encode_bytes(data))
            }
            ClipboardRepresentation::Image { mime_type, data } => {
                format!("i,{},{}", hex_encode(mime_type), hex_encode_bytes(data))
            }
            ClipboardRepresentation::File {
                name,
                mime_type,
                uri,
            } => format!(
                "f,{},{},{}",
                hex_encode(name),
                mime_type.as_deref().map(hex_encode).unwrap_or_default(),
                hex_encode(uri)
            ),
            ClipboardRepresentation::Uri { uri } => format!("u,{}", hex_encode(uri)),
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// 读取表示伴随文件
///
/// @param history_path 历史文件路径
/// @return 已保存的表示集合
/// @throws PortError 文件读取或解析失败时返回
fn read_representations(
    history_path: &Path,
) -> Result<Vec<(i64, ClipboardRepresentations)>, PortError> {
    let path = representations_path(history_path);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let content = fs::read_to_string(path)
        .map_err(|error| PortError::new("history_read_failed", format!("读取表示失败: {error}")))?;
    content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let (id, encoded) = line
                .split_once('|')
                .ok_or_else(|| PortError::new("history_decode_failed", "表示字段缺少条目标识"))?;
            let id = id.parse().map_err(|error| {
                PortError::new(
                    "history_decode_failed",
                    format!("表示条目标识无效: {error}"),
                )
            })?;
            Ok((id, decode_representations(encoded)?))
        })
        .collect()
}

/// 解码表示集合
///
/// @param value 表示编码
/// @return 表示集合
/// @throws PortError 编码无效时返回
fn decode_representations(value: &str) -> Result<ClipboardRepresentations, PortError> {
    let mut values = Vec::new();
    for item in value.split(';').filter(|item| !item.is_empty()) {
        let fields = item.split(',').collect::<Vec<_>>();
        let decode = |field: &str| hex_decode(field);
        let representation = match fields.as_slice() {
            ["p", text] => ClipboardRepresentation::PlainText(decode(text)?),
            ["h", html] => ClipboardRepresentation::Html(decode(html)?),
            ["r", mime, data] => ClipboardRepresentation::RichText {
                mime_type: decode(mime)?,
                data: hex_decode_bytes(data)?,
            },
            ["i", mime, data] => ClipboardRepresentation::Image {
                mime_type: decode(mime)?,
                data: hex_decode_bytes(data)?,
            },
            ["f", name, mime, uri] => ClipboardRepresentation::File {
                name: decode(name)?,
                mime_type: (!mime.is_empty()).then(|| decode(mime)).transpose()?,
                uri: decode(uri)?,
            },
            ["u", uri] => ClipboardRepresentation::Uri { uri: decode(uri)? },
            _ => return Err(PortError::new("history_decode_failed", "表示编码无效")),
        };
        values.push(representation);
    }
    Ok(ClipboardRepresentations::new(values))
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

/// 返回条目的最近活动时间
///
/// @param record 历史条目
/// @return 最近使用时间或最近复制时间
fn activity_time(record: &ClipRecord) -> i64 {
    record.last_used_at_ms.unwrap_or(record.created_at_ms)
}

/// 组合历史条目中可用于搜索的字段
///
/// @param record 历史条目
/// @return 包含正文、URL、文件名和来源应用的搜索字段
fn searchable_fields(record: &ClipRecord) -> Vec<String> {
    let mut fields = vec![record.preview.clone()];
    if let Some(text) = &record.plain_text {
        fields.push(text.clone());
    }
    if let Some(source) = &record.source_app {
        fields.push(source.process_name.clone());
        if let Some(display_name) = &source.display_name {
            fields.push(display_name.clone());
        }
    }
    append_file_name_fields(&mut fields);
    fields
}

/// 组合历史条目及其全部内容表示的搜索字段
///
/// @param record 历史条目
/// @param representations 条目持久化的内容表示
/// @return 包含正文、文件名、URI、来源应用和表示内容的搜索字段
fn searchable_fields_with_representations(
    record: &ClipRecord,
    representations: Option<&ClipboardRepresentations>,
) -> Vec<String> {
    let mut fields = searchable_fields(record);
    let mut representation_fields = Vec::new();
    if let Some(representations) = representations {
        for representation in representations.iter() {
            match representation {
                ClipboardRepresentation::PlainText(value)
                | ClipboardRepresentation::Html(value) => representation_fields.push(value.clone()),
                ClipboardRepresentation::RichText { data, .. } => {
                    if let Ok(value) = String::from_utf8(data.clone()) {
                        representation_fields.push(value);
                    }
                }
                ClipboardRepresentation::File {
                    name,
                    mime_type,
                    uri,
                } => {
                    representation_fields.push(name.clone());
                    if let Some(mime_type) = mime_type {
                        representation_fields.push(mime_type.clone());
                    }
                    representation_fields.push(uri.clone());
                }
                ClipboardRepresentation::Uri { uri } => representation_fields.push(uri.clone()),
                ClipboardRepresentation::Image { .. } => {}
            }
        }
    }
    append_file_name_fields(&mut representation_fields);
    fields.extend(representation_fields);
    fields
}

/// 为搜索字段补充路径和 URI 的文件名
///
/// @param fields 待补充的搜索字段
fn append_file_name_fields(fields: &mut Vec<String>) {
    for value in fields.clone() {
        if let Some(file_name) = file_name_from_value(&value) {
            fields.push(file_name);
        }
    }
}

/// 规范化搜索文本
///
/// @param value 原始搜索文本
/// @return 小写且压缩空白后的文本
fn normalize_search_text(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// 从路径或 URI 中提取文件名
///
/// @param value 待解析文本
/// @return 找到文件名时返回文件名
fn file_name_from_value(value: &str) -> Option<String> {
    let trimmed = value.trim_end_matches(['/', '\\']);
    let candidate = trimmed.rsplit(['/', '\\']).next()?;
    let candidate = candidate.split('?').next()?.split('#').next()?;
    (candidate != trimmed || value.starts_with("file://") || value.contains('/'))
        .then(|| candidate.to_string())
}

/// 计算条目相对于搜索词的相关性
///
/// @param record 历史条目
/// @param representations 条目保存的全部内容表示
/// @param tokens 已规范化的搜索词
/// @return 匹配时返回相关性分数，否则返回 `None`
fn relevance_score(
    record: &ClipRecord,
    representations: Option<&ClipboardRepresentations>,
    tokens: &[String],
) -> Option<i32> {
    if tokens.is_empty() {
        return Some(0);
    }
    let fields = searchable_fields_with_representations(record, representations)
        .into_iter()
        .map(|field| normalize_search_text(&field))
        .collect::<Vec<_>>();
    let mut total = 0;
    for token in tokens {
        let best = fields
            .iter()
            .filter_map(|field| fuzzy_field_score(field, token))
            .max()?;
        total += best;
    }
    Some(total)
}

/// 计算一个字段对搜索词的轻量匹配分数
///
/// @param field 已规范化的字段
/// @param token 已规范化的搜索词
/// @return 匹配时返回分数，否则返回 `None`
fn fuzzy_field_score(field: &str, token: &str) -> Option<i32> {
    if field == token {
        return Some(1_000);
    }
    if field.starts_with(token) {
        return Some(850);
    }
    if field.split_whitespace().any(|word| word == token) {
        return Some(800);
    }
    if field.contains(token) {
        return Some(600);
    }
    if is_subsequence(token, field) {
        return Some(200 - token.len().min(100) as i32);
    }
    None
}

/// 判断搜索词是否以字符子序列形式出现在字段中
///
/// @param needle 搜索词
/// @param haystack 字段文本
/// @return 搜索词可按顺序匹配时返回 `true`
fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut haystack_chars = haystack.chars();
    needle
        .chars()
        .all(|needle_char| haystack_chars.any(|haystack_char| haystack_char == needle_char))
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
    hex_encode_bytes(value.as_bytes())
}

/// 将二进制内容编码为十六进制文本
///
/// @param value 二进制内容
/// @return 十六进制编码
fn hex_encode_bytes(value: &[u8]) -> String {
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 将十六进制文本还原为二进制内容
///
/// @param value 十六进制编码
/// @return 二进制内容
/// @throws PortError 编码无效时返回
fn hex_decode_bytes(value: &str) -> Result<Vec<u8>, PortError> {
    if !value.len().is_multiple_of(2) {
        return Err(PortError::new(
            "history_decode_failed",
            "十六进制字段长度无效",
        ));
    }
    (0..value.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&value[index..index + 2], 16))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| {
            PortError::new(
                "history_decode_failed",
                format!("十六进制字段无效: {error}"),
            )
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClipboardObservation, HistoryPort};
    use clipboard_domain::{fixtures::generate_records, SourceApp};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::{Duration, Instant};

    static TEST_PATH_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// 提供测试用的确定性历史时间
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    struct FixedClock(i64);

    impl HistoryClock for FixedClock {
        fn now_ms(&self) -> i64 {
            self.0
        }
    }

    /// 创建测试历史文件路径
    ///
    /// @return 当前测试进程独占的临时路径
    fn test_path() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "lumaclip-history-ticket07-{}-{}",
            std::process::id(),
            TEST_PATH_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(".representations");
        let _ = std::fs::remove_file(sidecar);
        let mut sqlite = path.as_os_str().to_os_string();
        sqlite.push(".sqlite");
        let _ = std::fs::remove_file(sqlite);
        path
    }

    /// 表示顺序和重复值不会改变集合身份
    #[test]
    fn representation_set_deduplicates_order_for_identity() {
        let first = RepresentationSet::new([
            ContentRepresentation::PlainText("hello".into()),
            ContentRepresentation::Html("<b>hello</b>".into()),
            ContentRepresentation::PlainText("hello".into()),
        ]);
        let second = RepresentationSet::new([
            ContentRepresentation::Html("<b>hello</b>".into()),
            ContentRepresentation::PlainText("hello".into()),
        ]);

        assert!(first.equivalent_to(&second));
    }

    /// 验证富内容表示可跨重启恢复并继续去重
    #[test]
    fn persistent_representations_survive_restart_and_deduplicate() {
        let path = test_path();
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("hello".into()),
            ClipboardRepresentation::Html("<b>hello</b>".into()),
            ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![9, 8, 7],
            },
        ]);
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
            let observation =
                ClipboardObservation::with_representations(representations.clone(), None, 100);
            let first = history.capture_with_representations(&observation).unwrap();
            assert!(matches!(first, CaptureResult::Added(_)));
        }
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(".representations");
        let encoded = std::fs::read_to_string(&sidecar).unwrap();
        assert_eq!(
            encoded,
            "1|p,68656c6c6f;h,3c623e68656c6c6f3c2f623e;i,696d6167652f706e67,090807"
        );
        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        let restored = reopened.representations(1).unwrap().unwrap();
        assert_eq!(restored, representations);
        let second = reopened
            .capture_with_representations(&ClipboardObservation::with_representations(
                representations,
                None,
                200,
            ))
            .unwrap();
        assert!(matches!(second, CaptureResult::Updated(_)));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(sidecar);
    }

    /// SQLite 主存储必须在重启后恢复全部表示、忽略规则和最近使用状态。
    #[test]
    fn sqlite_backend_survives_restart_with_representations_and_ignore_rules() {
        let path = test_path();
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("sqlite text".into()),
            ClipboardRepresentation::Html("<b>sqlite</b>".into()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\\rtf1 sqlite}".to_vec(),
            },
        ]);
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(7_000)).unwrap();
            history
                .capture_with_representations(&ClipboardObservation::with_representations(
                    representations.clone(),
                    Some(SourceApp {
                        process_name: "Editor".into(),
                        display_name: Some("Editor".into()),
                    }),
                    6_500,
                ))
                .unwrap();
            history.mark_used_at(1, 6_900).unwrap();
            history
                .set_source_app_ignored("Password Manager", true)
                .unwrap();
        }

        let sqlite_path = {
            let mut path = path.as_os_str().to_os_string();
            path.push(".sqlite");
            PathBuf::from(path)
        };
        assert!(sqlite_path.exists());

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(8_000)).unwrap();
        let record = reopened.get(1).unwrap().expect("SQLite 条目应恢复");
        assert_eq!(record.last_used_at_ms, Some(6_900));
        assert_eq!(record.source_app.unwrap().process_name, "Editor");
        assert_eq!(reopened.representations(1).unwrap(), Some(representations));
        assert_eq!(
            reopened.ignored_source_apps().unwrap(),
            vec!["password manager"]
        );

        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(sqlite_path);
    }

    /// 损坏的历史文件必须返回可展示的稳定解码错误
    #[test]
    fn corrupted_history_reports_stable_decode_error() {
        let path = test_path();
        std::fs::write(&path, "not|a|valid|history").unwrap();

        let error = match PersistentHistory::open(&path) {
            Ok(_) => panic!("损坏历史应拒绝打开"),
            Err(error) => error,
        };

        assert_eq!(error.code, "history_decode_failed");
        assert!(!error.message.is_empty());

        let _ = std::fs::remove_file(path);
    }

    /// 历史恢复时也必须清理旧版本可能保存的来源应用路径
    #[test]
    fn reopening_history_normalizes_legacy_source_paths() {
        let path = test_path();
        let legacy = ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: "legacy".into(),
            plain_text: Some("legacy".into()),
            source_app: Some(SourceApp {
                process_name: "/Applications/Editor.app/Contents/MacOS/Editor --flag".into(),
                display_name: Some("  Editor  ".into()),
            }),
            created_at_ms: 1,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        };
        std::fs::write(&path, encode_records(&[legacy])).unwrap();

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        let page = reopened
            .search(&SearchQuery {
                text: "editor".into(),
                offset: 0,
                limit: 10,
                include_pinned: true,
            })
            .unwrap();
        assert_eq!(
            page.items[0].source_app.as_ref().unwrap().process_name,
            "Editor"
        );
        assert_eq!(
            page.items[0]
                .source_app
                .as_ref()
                .unwrap()
                .display_name
                .as_deref(),
            Some("Editor")
        );
        let _ = std::fs::remove_file(path);
    }

    /// 搜索应覆盖 URL、文件名、来源应用并支持轻量模糊匹配
    #[test]
    fn search_indexes_url_file_name_source_and_fuzzy_text() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        history
            .capture(&ClipboardObservation::new(
                "https://example.com/docs/rust-guide",
                Some(SourceApp {
                    process_name: "browser".into(),
                    display_name: Some("浏览器".into()),
                }),
                1_000,
            ))
            .unwrap();
        history
            .capture(&ClipboardObservation::new(
                "/tmp/report-final.txt",
                Some(SourceApp {
                    process_name: "code-editor".into(),
                    display_name: Some("代码编辑器".into()),
                }),
                2_000,
            ))
            .unwrap();

        let mut query = |text: &str| {
            history
                .search(&SearchQuery {
                    text: text.into(),
                    offset: 0,
                    limit: 10,
                    include_pinned: true,
                })
                .unwrap()
        };
        assert_eq!(query("example.com").items[0].id, 1);
        assert_eq!(query("report-final.txt").items[0].id, 2);
        assert_eq!(query("代码编辑").items[0].id, 2);
        assert_eq!(query("rsg").items[0].id, 1);

        let _ = std::fs::remove_file(path);
    }

    /// 含纯文本和文件表示的条目也应能按文件名和 URI 搜索
    /// 验证含纯文本的文件和 URI 表示可参与搜索
    #[test]
    fn search_indexes_file_representations_when_plain_text_is_present() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        history
            .capture_with_representations(&ClipboardObservation::with_representations(
                ClipboardRepresentations::new([
                    ClipboardRepresentation::PlainText("复制的文件".into()),
                    ClipboardRepresentation::File {
                        name: "report-final.txt".into(),
                        mime_type: Some("text/plain".into()),
                        uri: "file:///tmp/report-final.txt".into(),
                    },
                    ClipboardRepresentation::Uri {
                        uri: "https://example.com/report-final.txt".into(),
                    },
                ]),
                None,
                1_000,
            ))
            .unwrap();

        let mut query = |text: &str| {
            history
                .search(&SearchQuery {
                    text: text.into(),
                    offset: 0,
                    limit: 10,
                    include_pinned: true,
                })
                .unwrap()
        };
        assert_eq!(query("report-final.txt").items[0].id, 1);
        assert_eq!(query("example.com").items[0].id, 1);

        let _ = std::fs::remove_file(path);
    }

    /// 验证一万条确定性记录可以在质量门槛内完成分页搜索
    #[test]
    fn search_handles_10k_deterministic_fixture() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        history.records = generate_records(10_000);
        let started = Instant::now();
        let page = history
            .search(&SearchQuery {
                text: "rust".into(),
                offset: 0,
                limit: 50,
                include_pinned: true,
            })
            .unwrap();
        assert!(!page.items.is_empty());
        assert!(page.next_offset.is_some());
        let elapsed = started.elapsed();
        eprintln!("test.search_10k_ms={}", elapsed.as_secs_f64() * 1_000.0);
        assert!(elapsed < Duration::from_secs(2));
        let _ = std::fs::remove_file(path);
    }

    /// 相关性应优先于固定状态和最近时间
    #[test]
    fn search_prioritizes_relevance_then_pinned_then_recent() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        history
            .capture(&ClipboardObservation::new("rust guide", None, 100))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("rust", None, 50))
            .unwrap();
        history.toggle_pinned(1).unwrap();
        let page = history
            .search(&SearchQuery {
                text: "rust".into(),
                offset: 0,
                limit: 10,
                include_pinned: true,
            })
            .unwrap();

        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [2, 1]
        );
        let _ = std::fs::remove_file(path);
    }

    /// 注入的确定性时钟应驱动最近使用排序
    #[test]
    fn deterministic_clock_moves_marked_item_to_recent_position() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(9_000)).unwrap();
        history
            .capture(&ClipboardObservation::new("first", None, 100))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("second", None, 200))
            .unwrap();
        history.mark_used(1).unwrap();

        let page = history
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                include_pinned: true,
            })
            .unwrap();
        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(page.items[0].last_used_at_ms, Some(9_000));
        let _ = std::fs::remove_file(path);
    }

    /// 保留清理应删除超龄和超出数量的普通项，但保留固定项
    #[test]
    fn retention_cleanup_keeps_pinned_and_applies_age_and_count() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(1_000)).unwrap();
        history
            .capture(&ClipboardObservation::new("old", None, 700))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("middle", None, 950))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("new", None, 990))
            .unwrap();
        history.toggle_pinned(1).unwrap();
        history.set_retention_policy(RetentionPolicy::new(2, 20));

        let deleted = history.cleanup_at(1_000).unwrap();
        assert_eq!(deleted, vec![2]);
        assert_eq!(
            history
                .records()
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        let _ = std::fs::remove_file(path);
    }

    /// Clear History 只清理普通项，Clear All 才会删除固定项
    #[test]
    fn clear_history_preserves_pinned_and_clear_all_is_explicit() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(1_000)).unwrap();
        history
            .capture(&ClipboardObservation::new("normal", None, 1))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("pinned", None, 2))
            .unwrap();
        history.toggle_pinned(2).unwrap();

        assert_eq!(history.clear_history().unwrap(), vec![1]);
        assert_eq!(
            history
                .records()
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(history.clear_all_records().unwrap(), vec![2]);
        assert!(history.records().is_empty());
        let _ = std::fs::remove_file(path);
    }
}
