use super::{
    normalize_source_app_name, CaptureOutcome, CaptureResult, ClipboardObservation,
    ClipboardRepresentation, ClipboardRepresentations, DeletedHistoryEntry, DeletedHistorySnapshot,
    HistoryPort, PortError,
};
use clipboard_domain::{ClipKind, ClipRecord, SearchPage, SearchQuery, SensitiveState, SourceApp};
use rusqlite::{params, types::Type, Connection, ErrorCode, OpenFlags};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::thread::JoinHandle;
#[cfg(test)]
use std::time::Instant;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 后台镜像写入器允许排队的最大待处理提交数
///
/// 达到上限时调用线程会以完整快照覆盖尚未应用的增量，避免内存与延迟无限增长
const MAX_PENDING_MIRROR_COMMANDS: usize = 16;

/// 后台镜像写入器允许排队增量携带的常规估算字节预算
///
/// 单条超过该预算的合法大对象仍可在队列为空时单独入队，避免退化为完整历史快照
const MAX_PENDING_MIRROR_BYTES: usize = 64 * 1024 * 1024;

/// 镜像文件流式写入使用的缓冲区大小
const MIRROR_WRITE_BUFFER_BYTES: usize = 64 * 1024;

/// 小写十六进制编码使用的字符表
const HEX_LOWER_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// 正常关闭时等待后台镜像刷盘的最长耗时
const MIRROR_FLUSH_ON_DROP_TIMEOUT: Duration = Duration::from_millis(1_500);

/// 关闭超时后取消进行中镜像写入使用的稳定错误码
const MIRROR_ABORTED_ERROR_CODE: &str = "history_mirror_aborted";

/// 为同进程内并行写盘提供唯一临时文件后缀
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 同进程内按历史路径共享的镜像发布代次注册表
static MIRROR_PUBLICATION_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<MirrorPublication>>>> =
    OnceLock::new();

/// 同一历史路径在进程内共享的镜像发布代次状态
///
/// 入队时分配全局单调递增的代次，写盘线程在原子替换前于发布锁内校验代次，确保较旧任务不能覆盖较新发布
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct MirrorPublication {
    /// 下一个待分配的发布代次
    next_generation: AtomicU64,
    /// 最近已发布的代次，同时作为发布临界区互斥锁
    published_generation: Mutex<u64>,
}

impl MirrorPublication {
    /// 分配一个单调递增的发布代次
    ///
    /// @return 新的发布代次
    fn allocate_generation(&self) -> u64 {
        self.next_generation
            .fetch_add(1, AtomicOrdering::SeqCst)
            .saturating_add(1)
    }

    /// 在发布锁内校验代次并执行原子替换
    ///
    /// 发布锁覆盖代次校验、实际替换与已发布代次推进，已发布更新代次时旧代次直接跳过
    ///
    /// @param generation 当前写盘任务对应的发布代次
    /// @param publish 在发布锁内执行的实际替换动作
    /// @return 执行替换时返回 `Ok(true)`，旧代次被跳过时返回 `Ok(false)`
    /// @throws E 替换动作失败时原样返回错误
    fn publish_if_current<E>(
        &self,
        generation: u64,
        publish: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        let mut published = self
            .published_generation
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *published > generation {
            return Ok(false);
        }
        publish()?;
        if generation > *published {
            *published = generation;
        }
        Ok(true)
    }
}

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
    /// 各条目的表示集合摘要索引，避免每次采集重新编码全部历史正文
    representation_digests: HashMap<i64, RepresentationDigest>,
    startup_degradation: Option<String>,
    sqlite_requires_initialization: bool,
    sqlite_requires_schema_migration: bool,
    /// SQLite 历史包含当前版本无法安全写入的内容或更高结构版本
    sqlite_write_blocked: bool,
    mirror_writer: Option<MirrorWriter>,
    /// 复用的 SQLite 搜索会话及其索引一致性校验缓存
    search_session: Option<SqliteSearchSession>,
    /// 测试用生产搜索 FTS 查询次数
    #[cfg(test)]
    search_fts_query_count: u64,
    /// 测试用最近一次 FTS 返回的候选数量
    #[cfg(test)]
    last_search_fts_candidates: usize,
    /// 测试用最近一次实际参与相关性打分的记录数量
    #[cfg(test)]
    last_search_scored_records: usize,
}

/// 内容表示集合的固定大小去重摘要
///
/// 摘要只用于快速筛选候选条目；命中后仍会比较规范表示集合，避免哈希碰撞误合并
///
/// @author LumaClip Contributors
/// @since 2026-12-28
pub(crate) type RepresentationDigest = u128;

/// 128 位 FNV-1a 摘要偏移基
const DIGEST_OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;

/// 128 位 FNV-1a 摘要质数
const DIGEST_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// 内容表示摘要的域分隔标记
const DIGEST_DOMAIN_REPRESENTATIONS: u8 = 0x51;

/// 逐字节累积固定大小摘要，避免为大对象分配十六进制身份字符串
///
/// @author LumaClip Contributors
/// @since 2026-12-28
struct RepresentationDigestHasher {
    state: u128,
}

impl RepresentationDigestHasher {
    /// 创建带域分隔的摘要器
    ///
    /// @param domain 区分摘要用途的域标记
    /// @return 新的摘要器
    fn new(domain: u8) -> Self {
        let mut hasher = Self {
            state: DIGEST_OFFSET_BASIS,
        };
        hasher.write_byte(domain);
        hasher
    }

    /// 写入单个字节
    ///
    /// @param byte 待写入的字节
    fn write_byte(&mut self, byte: u8) {
        self.state ^= u128::from(byte);
        self.state = self.state.wrapping_mul(DIGEST_PRIME);
    }

    /// 按小端字节写入无符号整数
    ///
    /// @param value 待写入的无符号整数
    fn write_u64(&mut self, value: u64) {
        for byte in value.to_le_bytes() {
            self.write_byte(byte);
        }
    }

    /// 写入带长度前缀的字节序列，避免不同字段拼接产生歧义
    ///
    /// @param bytes 待写入的字节序列
    fn write_length_prefixed(&mut self, bytes: &[u8]) {
        self.write_u64(bytes.len() as u64);
        for &byte in bytes {
            self.write_byte(byte);
        }
    }

    /// 返回最终摘要
    ///
    /// @return 累积得到的 128 位摘要
    fn finish(self) -> RepresentationDigest {
        self.state
    }
}

/// 描述单条 SQLite 历史条目的增量变更
///
/// 仅改写指定条目，避免常规操作重写整张历史表
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Debug)]
enum SqliteClipMutation {
    /// 完整替换条目的元数据、内容表示和搜索索引
    Replace(i64),
    /// 仅更新固定状态
    UpdatePinned {
        /// 条目标识
        id: i64,
        /// 新的固定状态
        pinned: bool,
    },
    /// 仅更新最近使用时间
    UpdateLastUsed {
        /// 条目标识
        id: i64,
        /// 新的最近使用时间
        last_used_at_ms: Option<i64>,
    },
}

/// 描述一次 SQLite 权威提交所需的增量操作
///
/// 所有操作在同一事务内提交，调用方无需一次性重写全部历史
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Debug, Default)]
struct SqliteMutation {
    /// 需要删除的条目标识
    deleted_clip_ids: Vec<i64>,
    /// 需要增量写入的条目变更
    clip_mutations: Vec<SqliteClipMutation>,
    /// 是否需要同步来源应用忽略规则
    ignored_source_apps_changed: bool,
    /// 是否从内存快照重建全部 SQLite 历史
    replace_all: bool,
    /// 是否将既有 SQLite 结构迁移到当前版本
    migrate_sqlite_schema: bool,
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
        let requested_path = path.into();
        let requested_sqlite_path = sqlite_history_path(&requested_path);
        restrict_history_files(&requested_path);
        let mut path = requested_path.clone();
        let mut sqlite_path = requested_sqlite_path.clone();
        // SQLite 在只读目录或 WAL 共享内存不可写时连读取都会失败，
        // 此时回退到同步写入的 JSON 侧文件，历史仍可读取并记录降级
        let mut startup_degradation = None;
        // SQLite 主存储存在但非损坏读取失败时不能用 JSON 侧文件反向覆盖，
        // 也不切换到恢复库，历史保持只读降级等待主存储恢复
        let mut sqlite_unreadable = false;
        let mut sqlite_write_blocked = false;
        let mut recovered_from_corruption = false;
        let mut recovery_needs_initialization = false;
        let sqlite_state = if requested_sqlite_path.exists() {
            match read_sqlite_state(&requested_sqlite_path) {
                Ok(state) => state,
                Err(SqliteReadFailure::Corrupt(error)) => {
                    eprintln!("{}", sqlite_unavailable_log_message(&error));
                    recovered_from_corruption = true;
                    let recovery_path = recovery_history_path(&requested_path);
                    let recovery_sqlite_path = sqlite_history_path(&recovery_path);
                    restrict_history_files(&recovery_path);
                    let recovery_state = if recovery_sqlite_path.exists() {
                        match read_sqlite_state(&recovery_sqlite_path) {
                            Ok(state) => state,
                            Err(failure) => {
                                let error = failure.into_port_error();
                                eprintln!("{}", history_recovery_log_message(&error));
                                return Err(sanitized_recovery_error(&error));
                            }
                        }
                    } else {
                        None
                    };
                    path = recovery_path;
                    sqlite_path = recovery_sqlite_path;
                    recovery_needs_initialization = recovery_state.is_none();
                    recovery_state
                }
                Err(SqliteReadFailure::Unavailable(error)) => {
                    eprintln!("{}", sqlite_unavailable_log_message(&error));
                    startup_degradation = Some(error.code);
                    sqlite_unreadable = true;
                    None
                }
                Err(SqliteReadFailure::Incompatible(error)) => {
                    eprintln!("{}", sqlite_unavailable_log_message(&error));
                    startup_degradation = Some(error.code);
                    sqlite_unreadable = true;
                    sqlite_write_blocked = true;
                    None
                }
            }
        } else {
            None
        };
        let mut records = if let Some(state) = sqlite_state.as_ref() {
            state.records.clone()
        } else if requested_path.exists() {
            let bytes = fs::read(&requested_path).map_err(|error| {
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
        let (ignored_source_apps, stored_representations) =
            if let Some(state) = sqlite_state.as_ref() {
                (
                    state.ignored_source_apps.clone(),
                    state.representations.clone(),
                )
            } else {
                (
                    read_ignored_source_apps(&requested_path)?,
                    read_representations(&requested_path)?,
                )
            };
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
        for (id, values) in stored_representations {
            if records.iter().any(|record| record.id == id) {
                representations.insert(id, values);
            }
        }
        let representation_digests = records
            .iter()
            .filter_map(|record| {
                stored_representations_for_identity(record, &representations)
                    .map(|values| (record.id, representations_digest(&values)))
            })
            .collect();
        let sqlite_requires_initialization = !sqlite_unreadable && sqlite_state.is_none();
        let sqlite_requires_schema_migration = sqlite_state.as_ref().is_some_and(|state| {
            state.schema_version < SQLITE_SCHEMA_VERSION || !state.fts_index_consistent
        });
        let mut history = Self {
            path,
            sqlite_path,
            records,
            next_id,
            clock: Box::new(clock),
            retention: RetentionPolicy::default(),
            ignored_source_apps,
            representations,
            representation_digests,
            startup_degradation,
            sqlite_requires_initialization,
            sqlite_requires_schema_migration,
            sqlite_write_blocked,
            mirror_writer: None,
            search_session: None,
            #[cfg(test)]
            search_fts_query_count: 0,
            #[cfg(test)]
            last_search_fts_candidates: 0,
            #[cfg(test)]
            last_search_scored_records: 0,
        };
        if recovery_needs_initialization {
            if let Err(error) = history.persist_sqlite(&SqliteMutation {
                replace_all: true,
                ..SqliteMutation::default()
            }) {
                eprintln!("{}", history_recovery_log_message(&error));
                return Err(sanitized_recovery_error(&error));
            }
        }
        if recovered_from_corruption {
            history.startup_degradation = Some("history_recovered".to_owned());
        }
        if !sqlite_unreadable && history.sqlite_requires_schema_migration {
            if let Err(error) = history.persist_sqlite(&SqliteMutation {
                migrate_sqlite_schema: true,
                ..SqliteMutation::default()
            }) {
                history
                    .startup_degradation
                    .get_or_insert_with(|| error.code.clone());
            }
        }
        // 启动恢复后立即按注入时钟清理超龄条目，避免长期空闲时遗留过期历史
        // 启动清理与首次迁移都是可降级动作：只读目录或磁盘写满不应让历史无法读取
        // 主存储读取失败时跳过启动写入，保留无法读取的数据库原样，等待人工恢复
        let deleted = if sqlite_unreadable {
            Vec::new()
        } else {
            match history.cleanup() {
                Ok(deleted) => deleted,
                Err(error) => {
                    history
                        .startup_degradation
                        .get_or_insert_with(|| error.code.clone());
                    Vec::new()
                }
            }
        };
        // 首次迁移且启动清理未发生写入时，仍需初始化 SQLite 主存储
        if !sqlite_unreadable
            && !recovery_needs_initialization
            && sqlite_state.is_none()
            && deleted.is_empty()
        {
            if let Err(error) = history.persist_sqlite(&SqliteMutation {
                replace_all: true,
                ..SqliteMutation::default()
            }) {
                history
                    .startup_degradation
                    .get_or_insert_with(|| error.code.clone());
            }
        }
        // 后台镜像写入器统一负责派生镜像，SQLite 可读时安排一次初始修复
        let mirrors_need_refresh = !sqlite_unreadable
            && (sqlite_state.is_some() || recovery_needs_initialization || !deleted.is_empty());
        history.start_mirror_writer(mirrors_need_refresh);
        Ok(history)
    }

    /// 返回启动期可降级动作的稳定错误码
    ///
    /// 启动期历史损坏恢复、保留清理或首次迁移写入失败时历史仍可读取，调用方据此提示降级
    ///
    /// @return 启动期降级错误码，没有降级时返回 `None`
    pub fn startup_degradation(&self) -> Option<&str> {
        self.startup_degradation.as_deref()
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
        let delete_ids = self.cleanup_delete_ids(now_ms);
        if delete_ids.is_empty() {
            return Ok(delete_ids);
        }
        let removed_records = self.remove_records(&delete_ids);
        let mutation = SqliteMutation {
            deleted_clip_ids: delete_ids.clone(),
            ..SqliteMutation::default()
        };
        if let Err(error) = self.persist(&mutation) {
            // 写盘失败时恢复内存状态，使调用方仍能按原样读取历史
            self.restore_removed_records(removed_records);
            return Err(error);
        }
        Ok(delete_ids)
    }

    /// 计算当前保留策略下应删除的条目标识
    ///
    /// 固定条目不参与筛选，先收集超龄普通条目，再补足超过数量上限的最旧普通条目
    ///
    /// @param now_ms 清理基准时间
    /// @return 按稳定顺序排列的待删除条目标识
    fn cleanup_delete_ids(&self, now_ms: i64) -> Vec<i64> {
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

        let expired_ids = delete_ids.iter().copied().collect::<HashSet<_>>();
        let remaining_count = candidates.len().saturating_sub(delete_ids.len());
        if remaining_count > self.retention.max_items {
            let extra = remaining_count - self.retention.max_items;
            let extra_ids = candidates
                .iter()
                .filter(|record| !expired_ids.contains(&record.id))
                .rev()
                .take(extra)
                .map(|record| record.id)
                .collect::<Vec<_>>();
            delete_ids.extend(extra_ids);
        }
        delete_ids
    }

    /// 从内存状态移除指定条目及其内容表示
    ///
    /// 保留条目的原始位置与内容表示，以便权威写入失败时精确回滚
    ///
    /// @param delete_ids 待删除条目标识
    /// @return 被移除条目的原位置及完整临时快照条目
    fn remove_records(&mut self, delete_ids: &[i64]) -> Vec<(usize, DeletedHistoryEntry)> {
        if delete_ids.is_empty() {
            return Vec::new();
        }
        let delete_set = delete_ids.iter().copied().collect::<HashSet<_>>();
        let mut removed_records = Vec::new();
        let mut remaining_records = Vec::with_capacity(self.records.len());
        for (position, record) in std::mem::take(&mut self.records).into_iter().enumerate() {
            if delete_set.contains(&record.id) {
                self.representation_digests.remove(&record.id);
                let representations = self
                    .representations
                    .remove(&record.id)
                    .or_else(|| {
                        record
                            .plain_text
                            .as_ref()
                            .map(|text| ClipboardRepresentations::from_plain_text(text.clone()))
                    })
                    .unwrap_or_default();
                removed_records.push((
                    position,
                    DeletedHistoryEntry {
                        record,
                        representations,
                    },
                ));
            } else {
                remaining_records.push(record);
            }
        }
        self.records = remaining_records;
        removed_records
    }

    /// 将已移除条目及其内容表示恢复到原始位置
    ///
    /// @param removed_records 被移除条目的原位置及完整临时快照条目
    fn restore_removed_records(&mut self, removed_records: Vec<(usize, DeletedHistoryEntry)>) {
        for (position, entry) in removed_records {
            let id = entry.record.id;
            self.records
                .insert(position.min(self.records.len()), entry.record);
            if !entry.representations.is_empty() {
                let digest = representations_digest(&entry.representations);
                self.representations.insert(id, entry.representations);
                self.representation_digests.insert(id, digest);
            }
        }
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
        if deleted.is_empty() {
            return Ok(deleted);
        }
        let removed_records = std::mem::take(&mut self.records);
        let removed_representations = std::mem::take(&mut self.representations);
        let removed_digests = std::mem::take(&mut self.representation_digests);
        let mutation = SqliteMutation {
            deleted_clip_ids: deleted.clone(),
            ..SqliteMutation::default()
        };
        if let Err(error) = self.persist(&mutation) {
            self.records = removed_records;
            self.representations = removed_representations;
            self.representation_digests = removed_digests;
            return Err(error);
        }
        Ok(deleted)
    }

    /// 将当前历史提交到权威存储并尽力同步本地镜像
    ///
    /// @param mutation 已通过校验的 SQLite 增量变更
    /// @return 写入成功时返回 `Ok(())`
    /// @throws PortError SQLite 权威提交失败时返回
    fn persist(&mut self, mutation: &SqliteMutation) -> Result<(), PortError> {
        // SQLite 事务是权威提交；失败时调用方回滚内存，派生镜像保持未修改
        self.persist_sqlite(mutation)?;
        // 权威提交成功后只调度后台镜像同步，镜像失败不能误报操作失败
        self.schedule_mirror_sync(mutation);
        Ok(())
    }

    /// 将一次已提交的权威变更调度给后台镜像写入器
    ///
    /// @param mutation 已成功提交的 SQLite 增量变更
    fn schedule_mirror_sync(&mut self, mutation: &SqliteMutation) {
        let Some(writer) = self.mirror_writer.as_ref() else {
            return;
        };
        let snapshot_needed = match self.build_mirror_mutation(mutation) {
            Some(payload) => matches!(writer.enqueue_mutation(payload), MirrorEnqueueOutcome::Full),
            None => true,
        };
        if snapshot_needed {
            let snapshot = Arc::new(MirrorState::from_history(self));
            writer.enqueue_snapshot(snapshot);
        }
    }

    /// 根据已提交的 SQLite 增量构造等价的镜像增量
    ///
    /// @param mutation 已成功提交的 SQLite 增量变更
    /// @return 可合并到镜像状态的增量，需要完整快照时返回 `None`
    fn build_mirror_mutation(&self, mutation: &SqliteMutation) -> Option<MirrorMutation> {
        if mutation.replace_all || mutation.migrate_sqlite_schema {
            return None;
        }
        let mut clip_mutations = Vec::with_capacity(mutation.clip_mutations.len());
        for change in &mutation.clip_mutations {
            match change {
                SqliteClipMutation::Replace(clip_id) => {
                    let record = self.records.iter().find(|record| record.id == *clip_id)?;
                    let representations = self.representations.get(clip_id).cloned();
                    clip_mutations.push(MirrorClipMutation::Replace {
                        record: MirrorRecord::from_parts(record, representations.as_ref()),
                        representations,
                    });
                }
                SqliteClipMutation::UpdatePinned { id, pinned } => {
                    clip_mutations.push(MirrorClipMutation::UpdatePinned {
                        id: *id,
                        pinned: *pinned,
                    });
                }
                SqliteClipMutation::UpdateLastUsed {
                    id,
                    last_used_at_ms,
                } => {
                    clip_mutations.push(MirrorClipMutation::UpdateLastUsed {
                        id: *id,
                        last_used_at_ms: *last_used_at_ms,
                    });
                }
            }
        }
        Some(MirrorMutation {
            deleted_clip_ids: mutation.deleted_clip_ids.clone(),
            clip_mutations,
            ignored_source_apps: mutation
                .ignored_source_apps_changed
                .then(|| self.ignored_source_apps.clone()),
        })
    }

    /// 启动后台镜像写入器并以当前历史状态作为增量基线
    ///
    /// @param repair_mirrors 是否立即安排一次完整镜像修复
    fn start_mirror_writer(&mut self, repair_mirrors: bool) {
        let initial_state = Arc::new(MirrorState::from_history(self));
        match MirrorWriter::spawn(self.path.clone(), initial_state, repair_mirrors) {
            Some(writer) => self.mirror_writer = Some(writer),
            None => eprintln!(
                "{}",
                mirror_sync_log_message(&PortError::new(
                    "history_write_failed",
                    "background mirror writer unavailable"
                ))
            ),
        }
    }

    /// 将指定增量变更原子提交到 SQLite 权威存储
    ///
    /// 常规操作只删除或更新目标条目及关联表示和 FTS 行，全量快照仅用于首次迁移或恢复初始化
    ///
    /// @param mutation 本次需要提交的增量变更
    /// @return 事务提交成功时返回 `Ok(())`
    /// @throws PortError 目录、数据库、事务或 SQL 执行失败时返回
    fn persist_sqlite(&mut self, mutation: &SqliteMutation) -> Result<(), PortError> {
        if self.sqlite_write_blocked {
            return Err(PortError::new(
                "history_write_failed",
                "SQLite 历史包含当前版本不支持的内容，已拒绝写入",
            ));
        }
        // 写路径使用独立连接，先释放搜索会话以保持原有 WAL 文件生命周期与只读目录失败语义
        self.search_session = None;
        let replace_all = mutation.replace_all || self.sqlite_requires_initialization;
        let migrate_sqlite_schema = !replace_all
            && (mutation.migrate_sqlite_schema || self.sqlite_requires_schema_migration);
        ensure_history_parent(&self.sqlite_path, "创建 SQLite 历史目录失败")?;
        prepare_sqlite_file(&self.sqlite_path).map_err(|e| {
            PortError::new(
                "history_write_failed",
                format!("准备 SQLite 历史文件失败: {e}"),
            )
        })?;
        restrict_sqlite_files(&self.sqlite_path).map_err(|e| {
            PortError::new(
                "history_write_failed",
                format!("收紧 SQLite 历史文件权限失败: {e}"),
            )
        })?;
        let mut connection = Connection::open(&self.sqlite_path).map_err(|e| {
            PortError::new("history_write_failed", format!("打开 SQLite 历史失败: {e}"))
        })?;
        connection.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE IF NOT EXISTS schema_version(version INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS clips(id INTEGER PRIMARY KEY,kind INTEGER NOT NULL,preview TEXT NOT NULL,plain_text TEXT,source_process TEXT,source_display TEXT,created_at_ms INTEGER NOT NULL,last_used_at_ms INTEGER,pinned INTEGER NOT NULL,sensitive INTEGER NOT NULL); CREATE TABLE IF NOT EXISTS representations(clip_id INTEGER NOT NULL,ordinal INTEGER NOT NULL,group_id INTEGER,kind TEXT NOT NULL,mime_type TEXT,name TEXT,uri TEXT,data BLOB,PRIMARY KEY(clip_id,ordinal)); CREATE TABLE IF NOT EXISTS ignored_source_apps(process_name TEXT PRIMARY KEY);").map_err(|e| PortError::new("history_write_failed", format!("初始化 SQLite 历史失败: {e}")))?;
        restrict_sqlite_files(&self.sqlite_path).map_err(|e| {
            PortError::new(
                "history_write_failed",
                format!("收紧 SQLite 历史文件权限失败: {e}"),
            )
        })?;
        ensure_sqlite_representation_group_column(&connection).map_err(|e| {
            PortError::new(
                "history_write_failed",
                format!("升级 SQLite 表示分组结构失败: {e}"),
            )
        })?;
        let transaction = connection.transaction().map_err(|e| {
            PortError::new("history_write_failed", format!("开启 SQLite 事务失败: {e}"))
        })?;
        let fts_schema_recreated = ensure_sqlite_fts_schema(&transaction).map_err(|e| {
            PortError::new(
                "history_write_failed",
                format!("升级 SQLite 搜索索引结构失败: {e}"),
            )
        })?;
        let rebuild_fts = migrate_sqlite_schema || fts_schema_recreated;
        if replace_all {
            replace_all_sqlite(
                &transaction,
                &self.records,
                &self.representations,
                &self.ignored_source_apps,
            )?;
        } else {
            for clip_id in &mutation.deleted_clip_ids {
                delete_sqlite_clip_rows(&transaction, *clip_id)?;
            }
            for change in &mutation.clip_mutations {
                match change {
                    SqliteClipMutation::Replace(clip_id) => {
                        let record = self
                            .records
                            .iter()
                            .find(|record| record.id == *clip_id)
                            .ok_or_else(|| {
                                PortError::new(
                                    "history_write_failed",
                                    format!("写入 SQLite 前未找到条目 {clip_id}"),
                                )
                            })?;
                        delete_sqlite_clip_rows(&transaction, *clip_id)?;
                        insert_sqlite_clip_rows(
                            &transaction,
                            record,
                            self.representations.get(clip_id),
                        )?;
                    }
                    SqliteClipMutation::UpdatePinned { id, pinned } => {
                        let updated = transaction
                            .execute(
                                "UPDATE clips SET pinned = ?1 WHERE id = ?2",
                                params![i64::from(*pinned), *id],
                            )
                            .map_err(|e| {
                                PortError::new(
                                    "history_write_failed",
                                    format!("更新 SQLite 固定状态失败: {e}"),
                                )
                            })?;
                        if updated != 1 {
                            return Err(PortError::new(
                                "history_write_failed",
                                format!("更新 SQLite 固定状态未命中条目 {id}"),
                            ));
                        }
                    }
                    SqliteClipMutation::UpdateLastUsed {
                        id,
                        last_used_at_ms,
                    } => {
                        let updated = transaction
                            .execute(
                                "UPDATE clips SET last_used_at_ms = ?1 WHERE id = ?2",
                                params![last_used_at_ms, *id],
                            )
                            .map_err(|e| {
                                PortError::new(
                                    "history_write_failed",
                                    format!("更新 SQLite 最近使用时间失败: {e}"),
                                )
                            })?;
                        if updated != 1 {
                            return Err(PortError::new(
                                "history_write_failed",
                                format!("更新 SQLite 最近使用时间未命中条目 {id}"),
                            ));
                        }
                    }
                }
            }
            if mutation.ignored_source_apps_changed {
                reconcile_ignored_source_apps(&transaction, &self.ignored_source_apps)?;
            }
            if rebuild_fts {
                rebuild_sqlite_fts(&transaction, &self.records, &self.representations)?;
            }
        }
        if replace_all || rebuild_fts {
            set_sqlite_schema_version(&transaction, SQLITE_SCHEMA_VERSION)?;
        }
        transaction.commit().map_err(|e| {
            PortError::new("history_write_failed", format!("提交 SQLite 事务失败: {e}"))
        })?;
        let _ = restrict_sqlite_files(&self.sqlite_path);
        if replace_all {
            self.sqlite_requires_initialization = false;
            self.sqlite_requires_schema_migration = false;
        } else if rebuild_fts {
            self.sqlite_requires_schema_migration = false;
        }
        if replace_all || rebuild_fts {
            // 全量重建后索引已与内存一致，提前刷新缓存可避免下一次搜索再次扫描索引
            let _ = self.refresh_search_session_after_rebuild();
        }
        Ok(())
    }
}

/// 后台镜像状态中的单条历史记录
///
/// 当纯文本正文已由共享内容表示持有时，记录本身不再复制一份大字符串
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[derive(Clone)]
struct MirrorRecord {
    /// 条目的元数据与未共享时的纯文本正文
    record: ClipRecord,
    /// 是否从共享内容表示中读取纯文本正文
    plain_text_from_representation: bool,
}

impl MirrorRecord {
    /// 从权威条目及其内容表示构造镜像记录
    ///
    /// @param record 权威历史条目
    /// @param representations 与该条目对应的内容表示
    /// @return 复用共享正文后的镜像记录
    fn from_parts(record: &ClipRecord, representations: Option<&ClipboardRepresentations>) -> Self {
        let shared_plain_text = record
            .plain_text
            .as_deref()
            .zip(representations.and_then(ClipboardRepresentations::plain_text))
            .is_some_and(|(record_text, representation_text)| record_text == representation_text);
        let plain_text = if shared_plain_text {
            None
        } else {
            record.plain_text.clone()
        };
        Self {
            record: ClipRecord {
                id: record.id,
                kind: record.kind,
                preview: record.preview.clone(),
                plain_text,
                source_app: record.source_app.clone(),
                created_at_ms: record.created_at_ms,
                last_used_at_ms: record.last_used_at_ms,
                pinned: record.pinned,
                sensitive: record.sensitive,
            },
            plain_text_from_representation: shared_plain_text,
        }
    }

    /// 返回该镜像记录用于写盘的纯文本正文
    ///
    /// @param representations 当前镜像状态持有的内容表示
    /// @return 纯文本正文，缺失时返回空字符串
    fn plain_text<'a>(
        &'a self,
        representations: &'a HashMap<i64, ClipboardRepresentations>,
    ) -> &'a str {
        if self.plain_text_from_representation {
            representations
                .get(&self.record.id)
                .and_then(ClipboardRepresentations::plain_text)
                .unwrap_or_default()
        } else {
            self.record.plain_text.as_deref().unwrap_or_default()
        }
    }
}

/// 后台镜像写入器维护的完整派生镜像状态
///
/// 该状态只存在于镜像写入线程，由调用线程按提交顺序传递的增量推进
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone)]
struct MirrorState {
    /// 历史条目顺序与内存权威视图一致
    records: Vec<MirrorRecord>,
    /// 条目标识到内容表示的映射
    representations: HashMap<i64, ClipboardRepresentations>,
    /// 来源应用忽略规则
    ignored_source_apps: Vec<String>,
}

impl MirrorState {
    /// 从最新历史状态构造单次完整镜像快照
    ///
    /// @param history 当前历史存储
    /// @return 完整镜像状态
    fn from_history(history: &PersistentHistory) -> Self {
        Self {
            records: history
                .records
                .iter()
                .map(|record| {
                    MirrorRecord::from_parts(record, history.representations.get(&record.id))
                })
                .collect(),
            representations: history.representations.clone(),
            ignored_source_apps: history.ignored_source_apps.clone(),
        }
    }

    /// 按权威提交顺序把增量应用到镜像状态
    ///
    /// @param mutation 已成功提交的增量变更
    fn apply_mutation(&mut self, mutation: MirrorMutation) {
        for clip_id in mutation.deleted_clip_ids {
            self.records.retain(|record| record.record.id != clip_id);
            self.representations.remove(&clip_id);
        }
        for change in mutation.clip_mutations {
            match change {
                MirrorClipMutation::Replace {
                    record,
                    representations,
                } => {
                    let clip_id = record.record.id;
                    if let Some(existing) = self
                        .records
                        .iter_mut()
                        .find(|existing| existing.record.id == clip_id)
                    {
                        *existing = record;
                    } else {
                        self.records.push(record);
                    }
                    match representations {
                        Some(values) => {
                            self.representations.insert(clip_id, values);
                        }
                        None => {
                            self.representations.remove(&clip_id);
                        }
                    }
                }
                MirrorClipMutation::UpdatePinned { id, pinned } => {
                    if let Some(record) = self
                        .records
                        .iter_mut()
                        .find(|record| record.record.id == id)
                    {
                        record.record.pinned = pinned;
                    }
                }
                MirrorClipMutation::UpdateLastUsed {
                    id,
                    last_used_at_ms,
                } => {
                    if let Some(record) = self
                        .records
                        .iter_mut()
                        .find(|record| record.record.id == id)
                    {
                        record.record.last_used_at_ms = last_used_at_ms;
                    }
                }
            }
        }
        if let Some(ignored_source_apps) = mutation.ignored_source_apps {
            self.ignored_source_apps = ignored_source_apps;
        }
        // 删除撤销可能把旧标识恢复到较早位置，镜像继续按标识排序以匹配 SQLite 读取顺序
        self.records.sort_by_key(|record| record.record.id);
    }
}

/// 描述一次已提交变更对应的后台镜像增量
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct MirrorMutation {
    /// 需要从镜像删除的条目标识
    deleted_clip_ids: Vec<i64>,
    /// 需要增量更新的条目字段
    clip_mutations: Vec<MirrorClipMutation>,
    /// 发生变化的完整忽略规则列表
    ignored_source_apps: Option<Vec<String>>,
}

impl MirrorMutation {
    /// 估算该增量在队列中占用的内存字节数
    ///
    /// 估算只用于队列容量控制，不参与任何持久化内容生成
    ///
    /// @return 估算字节数
    fn estimated_bytes(&self) -> usize {
        let mut bytes = self
            .deleted_clip_ids
            .len()
            .saturating_mul(std::mem::size_of::<i64>());
        for change in &self.clip_mutations {
            match change {
                MirrorClipMutation::Replace {
                    record,
                    representations,
                } => {
                    bytes = bytes
                        .saturating_add(record.record.preview.len())
                        .saturating_add(record.record.plain_text.as_ref().map_or(0, String::len))
                        .saturating_add(record.record.source_app.as_ref().map_or(0, |source| {
                            source
                                .process_name
                                .len()
                                .saturating_add(source.display_name.as_ref().map_or(0, String::len))
                        }));
                    if let Some(values) = representations {
                        for value in values.as_slice() {
                            bytes = bytes.saturating_add(match value {
                                ClipboardRepresentation::PlainText(text) => text.len(),
                                ClipboardRepresentation::Html(html) => html.len(),
                                ClipboardRepresentation::RichText { mime_type, data } => {
                                    mime_type.len().saturating_add(data.len())
                                }
                                ClipboardRepresentation::Image { mime_type, data } => {
                                    mime_type.len().saturating_add(data.len())
                                }
                                ClipboardRepresentation::File {
                                    name,
                                    mime_type,
                                    uri,
                                } => name
                                    .len()
                                    .saturating_add(mime_type.as_ref().map_or(0, String::len))
                                    .saturating_add(uri.len()),
                                ClipboardRepresentation::Uri { uri } => uri.len(),
                            });
                        }
                    }
                }
                MirrorClipMutation::UpdatePinned { .. }
                | MirrorClipMutation::UpdateLastUsed { .. } => {
                    bytes = bytes.saturating_add(32);
                }
            }
        }
        if let Some(apps) = &self.ignored_source_apps {
            for app in apps {
                bytes = bytes.saturating_add(app.len());
            }
        }
        bytes
    }
}

/// 描述单条条目的镜像增量操作
///
/// @author LumaClip Contributors
/// @since 2026-12-24
enum MirrorClipMutation {
    /// 完整替换条目的元数据与内容表示
    Replace {
        /// 提交后的最新历史条目
        record: MirrorRecord,
        /// 提交后的最新内容表示
        representations: Option<ClipboardRepresentations>,
    },
    /// 仅更新固定状态
    UpdatePinned {
        /// 条目标识
        id: i64,
        /// 新的固定状态
        pinned: bool,
    },
    /// 仅更新最近使用时间
    UpdateLastUsed {
        /// 条目标识
        id: i64,
        /// 新的最近使用时间
        last_used_at_ms: Option<i64>,
    },
}

/// 描述一次镜像入队结果
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MirrorEnqueueOutcome {
    /// 增量已进入待处理队列
    Queued,
    /// 待处理队列已满，调用线程应改为提交完整快照
    Full,
    /// 写入器已关闭或已放弃，当前仅保留权威提交
    Closed,
}

/// 调用线程与后台镜像线程共享的队列状态
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct MirrorQueueState {
    /// 尚未应用的按序增量
    pending: VecDeque<MirrorMutation>,
    /// 尚未应用增量的估算内存字节数
    pending_bytes: usize,
    /// 队列饱和时替换全部待处理增量的最新完整快照
    snapshot: Option<Arc<MirrorState>>,
    /// 最近一次入队对应的全局发布代次
    enqueued_generation: u64,
    /// 最近一次写盘尝试完成的全局发布代次
    completed_generation: u64,
    /// 调用线程是否已请求关闭
    shutdown: bool,
    /// 关闭等待超时后是否应放弃进行中的写入
    abandoned: bool,
    /// 队列允许的常规估算字节预算
    pending_byte_limit: usize,
    /// 测试用确定性写盘门控
    #[cfg(test)]
    write_gate: Option<Arc<MirrorTestGate>>,
}

impl Default for MirrorQueueState {
    /// 构造使用生产默认预算的镜像队列状态
    ///
    /// @return 空的镜像队列状态
    fn default() -> Self {
        Self {
            pending: VecDeque::new(),
            pending_bytes: 0,
            snapshot: None,
            enqueued_generation: 0,
            completed_generation: 0,
            shutdown: false,
            abandoned: false,
            pending_byte_limit: MAX_PENDING_MIRROR_BYTES,
            #[cfg(test)]
            write_gate: None,
        }
    }
}

impl MirrorQueueState {
    /// 在给定字节预算下尝试接纳一条镜像增量
    ///
    /// 队列为空时允许单条超过预算的合法大对象独立入队，避免仅因对象自身超过预算而退化为完整快照
    ///
    /// @param mutation 待入队的镜像增量
    /// @param byte_limit 队列允许的常规估算字节预算
    /// @return 入队结果，超预算或达到命令上限时返回 `Full`
    fn try_enqueue_mutation(
        &mut self,
        mutation: MirrorMutation,
        byte_limit: usize,
    ) -> MirrorEnqueueOutcome {
        if self.shutdown || self.abandoned {
            return MirrorEnqueueOutcome::Closed;
        }
        let payload_bytes = mutation.estimated_bytes();
        let pending_commands = self.pending.len() + usize::from(self.snapshot.is_some());
        let exceeds_byte_budget = self.pending_bytes.saturating_add(payload_bytes) > byte_limit;
        // 队列为空时始终允许单条大对象独立入队，避免仅因对象自身超过预算而复制完整历史
        let allows_single_oversized =
            self.pending.is_empty() && self.snapshot.is_none() && payload_bytes > byte_limit;
        if pending_commands >= MAX_PENDING_MIRROR_COMMANDS
            || (exceeds_byte_budget && !allows_single_oversized)
        {
            return MirrorEnqueueOutcome::Full;
        }
        self.pending_bytes = self.pending_bytes.saturating_add(payload_bytes);
        self.pending.push_back(mutation);
        MirrorEnqueueOutcome::Queued
    }

    /// 用最新完整快照替换尚未应用的增量队列
    ///
    /// @param state 最新完整镜像状态
    /// @return 写入器未关闭时返回 `true`，已关闭或已放弃时返回 `false`
    fn try_enqueue_snapshot(&mut self, state: Arc<MirrorState>) -> bool {
        if self.shutdown || self.abandoned {
            return false;
        }
        self.pending.clear();
        self.pending_bytes = 0;
        self.snapshot = Some(state);
        true
    }
}

/// 管理后台镜像写入线程的句柄
///
/// 所有磁盘编码与写入都在后台线程执行，调用线程只做短时间加锁入队
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct MirrorWriter {
    /// 共享队列与唤醒条件变量
    shared: Arc<(Mutex<MirrorQueueState>, Condvar)>,
    /// 后台线程正常结束时发送完成信号
    done: mpsc::Receiver<()>,
    /// 后台线程句柄，超时关闭时放弃等待
    handle: Option<JoinHandle<()>>,
    /// 关闭超时后通知后台线程在安全点停止
    abandoned: Arc<AtomicBool>,
    /// 同路径共享的镜像发布代次状态
    publication: Arc<MirrorPublication>,
}

impl MirrorWriter {
    /// 启动后台镜像写入线程
    ///
    /// @param history_path 历史文件基路径
    /// @param initial_state 与当前权威状态一致的初始镜像基线
    /// @param repair_mirrors 是否立即安排一次完整镜像修复
    /// @return 写入器句柄，线程创建失败时返回 `None`
    fn spawn(
        history_path: PathBuf,
        initial_state: Arc<MirrorState>,
        repair_mirrors: bool,
    ) -> Option<Self> {
        let publication = mirror_publication_lock(&history_path);
        let mut queue = MirrorQueueState::default();
        if repair_mirrors {
            queue.enqueued_generation = publication.allocate_generation();
            queue.snapshot = Some(Arc::clone(&initial_state));
        }
        let shared = Arc::new((Mutex::new(queue), Condvar::new()));
        let abandoned = Arc::new(AtomicBool::new(false));
        let (done_sender, done_receiver) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);
        let worker_abandoned = Arc::clone(&abandoned);
        let worker_publication = Arc::clone(&publication);
        let handle = std::thread::Builder::new()
            .name("lumaclip-history-mirror".to_owned())
            .spawn(move || {
                run_mirror_writer(
                    history_path,
                    initial_state,
                    worker_shared,
                    worker_abandoned,
                    worker_publication,
                );
                let _ = done_sender.send(());
            })
            .ok()?;
        Some(Self {
            shared,
            done: done_receiver,
            handle: Some(handle),
            abandoned,
            publication,
        })
    }

    /// 尝试把一条增量放入有界待处理队列
    ///
    /// @param mutation 已成功提交的镜像增量
    /// @return 入队结果
    fn enqueue_mutation(&self, mutation: MirrorMutation) -> MirrorEnqueueOutcome {
        let (lock, wake) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let byte_limit = queue.pending_byte_limit;
        let outcome = queue.try_enqueue_mutation(mutation, byte_limit);
        if outcome == MirrorEnqueueOutcome::Queued {
            queue.enqueued_generation = self.publication.allocate_generation();
            drop(queue);
            wake.notify_all();
        }
        outcome
    }

    /// 用最新完整快照替换尚未应用的增量队列
    ///
    /// @param state 最新完整镜像状态
    /// @return 成功入队时返回 `true`，写入器已关闭时返回 `false`
    fn enqueue_snapshot(&self, state: Arc<MirrorState>) -> bool {
        let (lock, wake) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !queue.try_enqueue_snapshot(state) {
            return false;
        }
        queue.enqueued_generation = self.publication.allocate_generation();
        drop(queue);
        wake.notify_all();
        true
    }

    /// 请求写入器刷出已排队工作后退出，并在超时后放弃等待
    ///
    /// @param timeout 等待正常刷盘完成的最长耗时
    fn shutdown(mut self, timeout: Duration) {
        let (lock, wake) = &*self.shared;
        {
            let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.shutdown = true;
            wake.notify_all();
        }
        match self.done.recv_timeout(timeout) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                self.abandoned.store(true, AtomicOrdering::SeqCst);
                let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                queue.abandoned = true;
                wake.notify_all();
                eprintln!(
                    "{}",
                    mirror_sync_log_message(&PortError::new(
                        "history_write_failed",
                        "mirror flush timed out"
                    ))
                );
                // 超时后不再 join，后台线程会在观察到取消标记后清理临时文件退出
            }
        }
    }

    /// 返回尚未处理完成的已入队工作数量
    ///
    /// @return 待增量数与待快照数之和
    #[cfg(test)]
    fn pending_len(&self) -> usize {
        let (lock, _) = &*self.shared;
        let queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.pending.len() + usize::from(queue.snapshot.is_some())
    }

    /// 设置测试用确定性写盘门控
    ///
    /// @param gate 写入线程在落盘前等待的门控
    #[cfg(test)]
    fn set_test_gate(&self, gate: Arc<MirrorTestGate>) {
        let (lock, _) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.write_gate = Some(gate);
    }

    /// 设置测试用待处理队列字节预算
    ///
    /// @param byte_limit 队列允许的常规估算字节预算
    #[cfg(test)]
    fn set_test_byte_limit(&self, byte_limit: usize) {
        let (lock, _) = &*self.shared;
        let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.pending_byte_limit = byte_limit;
    }

    /// 等待所有已入队提交完成一次写盘尝试
    ///
    /// @param timeout 等待完成的最长耗时
    /// @throws 超时仍未完成时 panic
    #[cfg(test)]
    fn wait_until_idle(&self, timeout: Duration) {
        let (lock, wake) = &*self.shared;
        let deadline = Instant::now() + timeout;
        let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if queue.pending.is_empty()
                && queue.snapshot.is_none()
                && queue.completed_generation >= queue.enqueued_generation
            {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                panic!("等待后台镜像写入完成超时");
            }
            let (guard, wait_result) = wake
                .wait_timeout(queue, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue = guard;
            if wait_result.timed_out()
                && queue.snapshot.is_none()
                && queue.pending.is_empty()
                && queue.completed_generation >= queue.enqueued_generation
            {
                return;
            }
            if wait_result.timed_out() {
                panic!("等待后台镜像写入完成超时");
            }
        }
    }
}

/// 描述一次后台镜像写盘任务
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct MirrorWriteJob {
    /// 覆盖待处理增量的最新完整快照
    snapshot: Option<Arc<MirrorState>>,
    /// 快照之后按序到达的未应用增量
    pending: VecDeque<MirrorMutation>,
    /// 本批任务对应的最新提交代际
    target_generation: u64,
    /// 测试用确定性写盘门控
    #[cfg(test)]
    gate: Option<Arc<MirrorTestGate>>,
}

/// 后台镜像写入线程的主循环
///
/// @param history_path 历史文件基路径
/// @param state 初始镜像状态，之后只由本线程推进
/// @param shared 共享队列与条件变量
/// @param abandoned 关闭超时后取消写入的共享标记
/// @param publication 同路径共享的镜像发布代次状态
fn run_mirror_writer(
    history_path: PathBuf,
    mut state: Arc<MirrorState>,
    shared: Arc<(Mutex<MirrorQueueState>, Condvar)>,
    abandoned: Arc<AtomicBool>,
    publication: Arc<MirrorPublication>,
) {
    let (lock, wake) = &*shared;
    loop {
        let job = {
            let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if queue.abandoned || abandoned.load(AtomicOrdering::SeqCst) {
                    return;
                }
                if queue.snapshot.is_none() && queue.pending.is_empty() {
                    if queue.shutdown {
                        return;
                    }
                    queue = wake
                        .wait(queue)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    continue;
                }
                let pending = std::mem::take(&mut queue.pending);
                queue.pending_bytes = 0;
                break MirrorWriteJob {
                    snapshot: queue.snapshot.take(),
                    pending,
                    target_generation: queue.enqueued_generation,
                    #[cfg(test)]
                    gate: queue.write_gate.clone(),
                };
            }
        };
        #[cfg(test)]
        {
            if let Some(gate) = &job.gate {
                gate.block_until_released(Duration::from_secs(120));
            }
        }
        if abandoned.load(AtomicOrdering::SeqCst) {
            return;
        }
        if let Some(snapshot) = job.snapshot {
            state = snapshot;
        }
        for mutation in job.pending {
            Arc::make_mut(&mut state).apply_mutation(mutation);
        }
        let write_result = write_mirror_files(
            &history_path,
            &state,
            MirrorWriteContext {
                abort: Some(&abandoned),
                publication: Some(&publication),
                generation: job.target_generation,
            },
        );
        let aborted = matches!(
            &write_result,
            Err(error) if error.code == MIRROR_ABORTED_ERROR_CODE
        );
        {
            let mut queue = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.completed_generation = queue.completed_generation.max(job.target_generation);
            wake.notify_all();
        }
        if aborted {
            return;
        }
    }
}

/// 镜像原子写入共享的取消与发布上下文
///
/// 收敛跨多个镜像写盘函数重复传递的取消标记与发布代次参数
///
/// @author LumaClip Contributors
/// @since 2026-12-27
#[derive(Clone, Copy, Default)]
struct MirrorWriteContext<'a> {
    /// 关闭超时后的取消标记
    abort: Option<&'a AtomicBool>,
    /// 同路径共享的镜像发布代次状态
    publication: Option<&'a MirrorPublication>,
    /// 本次写盘任务对应的发布代次
    generation: u64,
}

/// 依次写入三个派生镜像文件，单个文件失败只记录脱敏降级
///
/// 三类文件各自通过同目录临时文件原子替换，但跨文件发布不保证崩溃原子性
///
/// @param history_path 历史文件基路径
/// @param state 待写入的完整镜像状态
/// @param write_context 镜像写入共享的取消与发布上下文
/// @return 全部写入成功时返回 `Ok(())`，取消时返回取消错误码，其他失败返回通用写错误
/// @throws PortError 任一镜像写入失败或写入被取消时返回
fn write_mirror_files(
    history_path: &Path,
    state: &MirrorState,
    write_context: MirrorWriteContext<'_>,
) -> Result<(), PortError> {
    let mut failed = false;
    collect_mirror_result(
        persist_records_mirror(
            history_path,
            &state.records,
            &state.representations,
            write_context,
        ),
        &mut failed,
    )?;
    collect_mirror_result(
        persist_representations_mirror(
            history_path,
            &state.records,
            &state.representations,
            write_context,
        ),
        &mut failed,
    )?;
    collect_mirror_result(
        persist_ignored_source_apps_mirror(history_path, &state.ignored_source_apps, write_context),
        &mut failed,
    )?;
    if failed {
        Err(PortError::new("history_write_failed", "派生镜像同步失败"))
    } else {
        Ok(())
    }
}

/// 归并单个镜像文件的写入结果
///
/// 取消错误立即向上返回以停止后续文件写入，普通失败只记录脱敏降级日志
///
/// @param result 单个镜像文件的写入结果
/// @param failed 是否已有普通写入失败
/// @return 取消时返回取消错误，其他情况返回 `Ok(())`
/// @throws PortError 写入被取消时返回
fn collect_mirror_result(
    result: Result<(), PortError>,
    failed: &mut bool,
) -> Result<(), PortError> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if error.code == MIRROR_ABORTED_ERROR_CODE => Err(error),
        Err(error) => {
            *failed = true;
            eprintln!("{}", mirror_sync_log_message(&error));
            Ok(())
        }
    }
}

/// 测试用确定性写盘门控
///
/// 门控允许测试阻塞后台线程的再次写盘，再以事件而非固定等待断言调用线程行为
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[cfg(test)]
#[derive(Default)]
struct MirrorTestGate {
    /// 门控内部状态
    state: Mutex<MirrorTestGateState>,
    /// 状态变化时唤醒测试与后台线程
    wake: Condvar,
}

/// 测试写盘门控内部状态
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[cfg(test)]
#[derive(Default)]
struct MirrorTestGateState {
    /// 已到达门控的后台写盘次数
    entered: u64,
    /// 当前允许通过门控的一次性许可数量
    permits: usize,
    /// 是否永久放行后续写盘
    unbounded: bool,
    /// 是否因等待超时而自动放行
    timed_out: bool,
}

#[cfg(test)]
impl MirrorTestGate {
    /// 等待后台线程至少到达门控一次
    ///
    /// @param timeout 等待的最长耗时
    /// @return 在超时前观察到后台线程到达时返回 `true`
    fn wait_until_entered(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if state.entered > 0 {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (guard, wait_result) = self
                .wake
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
            if wait_result.timed_out() && state.entered == 0 {
                return false;
            }
        }
    }

    /// 永久放行后续全部写盘
    fn release_all(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.unbounded = true;
        self.wake.notify_all();
    }

    /// 判断门控是否曾因等待超时自动放行
    ///
    /// @return 发生过超时放行时返回 `true`
    fn timed_out(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .timed_out
    }

    /// 在后台写盘前等待释放许可
    ///
    /// @param timeout 最长等待时间
    /// @return 获得许可时返回 `true`，等待超时时返回 `false`
    fn block_until_released(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.entered = state.entered.saturating_add(1);
        self.wake.notify_all();
        loop {
            if state.unbounded || state.permits > 0 {
                if !state.unbounded {
                    state.permits -= 1;
                }
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                state.timed_out = true;
                self.wake.notify_all();
                return false;
            }
            let (guard, wait_result) = self
                .wake
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
            if wait_result.timed_out() && !state.unbounded && state.permits == 0 {
                state.timed_out = true;
                self.wake.notify_all();
                return false;
            }
        }
    }
}

/// 仅在单元测试中使用的镜像等待与注入入口
#[cfg(test)]
impl PersistentHistory {
    /// 为后台镜像写入器注入确定性写盘门控
    ///
    /// @param gate 控制后台写盘的门控
    fn set_mirror_test_gate(&self, gate: Arc<MirrorTestGate>) {
        if let Some(writer) = &self.mirror_writer {
            writer.set_test_gate(gate);
        }
    }

    /// 为后台镜像写入器注入测试用小字节预算
    ///
    /// @param byte_limit 队列允许的常规估算字节预算
    fn set_mirror_test_byte_limit(&self, byte_limit: usize) {
        if let Some(writer) = &self.mirror_writer {
            writer.set_test_byte_limit(byte_limit);
        }
    }

    /// 等待后台镜像写入器完成当前所有已入队提交
    fn wait_for_mirror_idle(&self) {
        if let Some(writer) = &self.mirror_writer {
            writer.wait_until_idle(Duration::from_secs(5));
        }
    }

    /// 返回后台镜像写入器尚未处理完成的已入队工作数量
    ///
    /// @return 待补增量数与待快照数之和
    fn mirror_pending_len(&self) -> usize {
        self.mirror_writer
            .as_ref()
            .map(MirrorWriter::pending_len)
            .unwrap_or(0)
    }

    /// 替换内存历史并同步重建 SQLite 搜索索引
    ///
    /// @param records 测试注入的完整历史条目
    /// @throws SQLite 写入失败时 panic
    fn replace_records_and_rebuild_index_for_test(&mut self, records: Vec<ClipRecord>) {
        self.records = records;
        self.representations.clear();
        self.representation_digests.clear();
        for record in &self.records {
            if let Some(text) = &record.plain_text {
                let values = ClipboardRepresentations::from_plain_text(text.clone());
                self.representation_digests
                    .insert(record.id, representations_digest(&values));
                self.representations.insert(record.id, values);
            }
        }
        self.next_id = self
            .records
            .iter()
            .map(|record| record.id)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.persist_sqlite(&SqliteMutation {
            replace_all: true,
            ..SqliteMutation::default()
        })
        .expect("测试记录应写入 SQLite 搜索索引");
    }

    /// 返回生产搜索路径累计执行的 FTS5 查询次数
    ///
    /// @return FTS5 查询次数
    fn search_fts_query_count(&self) -> u64 {
        self.search_fts_query_count
    }

    /// 返回最近一次搜索由 FTS5 返回的候选数量
    ///
    /// @return 候选条目标识数量
    fn last_search_fts_candidates(&self) -> usize {
        self.last_search_fts_candidates
    }

    /// 返回最近一次搜索实际执行相关性打分的记录数量
    ///
    /// @return 参与打分的记录数量
    fn last_search_scored_records(&self) -> usize {
        self.last_search_scored_records
    }
}

/// 生成 SQLite 历史不可用时的脱敏日志文案
///
/// 只保留稳定错误码，不输出底层依赖错误、存储路径或剪切板正文
///
/// @param error 历史读取端口错误
/// @return 可写入诊断输出的固定脱敏文案
fn sqlite_unavailable_log_message(error: &PortError) -> String {
    format!("sqlite history unavailable ({})", error.code)
}

/// 生成恢复历史无法读取或创建时的脱敏日志文案
///
/// 只保留稳定错误码，不输出路径、剪切板正文或底层错误详情
///
/// @param error 恢复历史端口错误
/// @return 可写入诊断输出的固定脱敏文案
fn history_recovery_log_message(error: &PortError) -> String {
    format!("history recovery unavailable ({})", error.code)
}

/// 生成恢复历史对外返回的脱敏错误
///
/// 保留稳定错误码，丢弃可能携带路径或底层详情的原始错误说明
///
/// @param error 恢复历史端口错误
/// @return 仅包含稳定错误码与固定说明的端口错误
fn sanitized_recovery_error(error: &PortError) -> PortError {
    PortError::new(error.code.clone(), "恢复历史无法读取或创建".to_owned())
}

/// 生成派生镜像同步失败时的脱敏日志文案
///
/// 只保留稳定错误码，不输出存储路径、剪切板正文或底层错误详情
///
/// @param error 镜像同步端口错误
/// @return 可写入诊断输出的固定脱敏文案
fn mirror_sync_log_message(error: &PortError) -> String {
    format!("history mirror sync deferred ({})", error.code)
}

/// 判断镜像写入是否已因关闭超时被取消
///
/// @param abort 关闭超时后的取消标记
/// @return 标记已取消时返回 `true`
fn mirror_write_aborted(abort: Option<&AtomicBool>) -> bool {
    abort.is_some_and(|flag| flag.load(AtomicOrdering::SeqCst))
}

/// 构造镜像写入被取消时的稳定错误
///
/// @param context 面向用户的写入上下文
/// @return 带取消错误码的端口错误
fn mirror_write_aborted_error(context: &str) -> PortError {
    PortError::new(
        MIRROR_ABORTED_ERROR_CODE,
        format!("{context}: 镜像写入已取消"),
    )
}

/// 获取同一历史路径在同进程内共享的镜像发布代次状态
///
/// 新打开的写入器会复用尚未退出的旧写入器所持状态，从而让旧线程即使关闭超时后仍存活也只能使用旧代次并被较新发布忽略
///
/// @param history_path 历史文件基路径
/// @return 该路径对应的镜像发布代次状态
fn mirror_publication_lock(history_path: &Path) -> Arc<MirrorPublication> {
    let registry = MIRROR_PUBLICATION_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut locks = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if locks.len() > 64 {
        locks.retain(|_, weak| weak.strong_count() > 0);
    }
    if let Some(existing) = locks.get(history_path).and_then(Weak::upgrade) {
        return existing;
    }
    let publication = Arc::new(MirrorPublication {
        next_generation: AtomicU64::new(0),
        published_generation: Mutex::new(0),
    });
    locks.insert(history_path.to_path_buf(), Arc::downgrade(&publication));
    publication
}

/// 在写入目标前创建其父目录
///
/// @param path 目标文件路径
/// @param context 目录创建失败时的错误上下文
/// @return 父目录存在或创建成功时返回 `Ok(())`
/// @throws PortError 创建目录失败时返回
fn ensure_history_parent(path: &Path, context: &str) -> Result<(), PortError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        ensure_private_history_directory(parent).map_err(|error| {
            PortError::new("history_write_failed", format!("{context}: {error}"))
        })?;
    }
    Ok(())
}

/// 创建历史数据目录并确保由本模块新建的目录仅当前用户可访问
///
/// 已存在的父目录保持原权限不变，不修改已有符号链接指向目录的权限
///
/// @param directory 历史数据目录
/// @return 目录已存在或创建成功时返回 `Ok(())`
/// @throws io::Error 路径不是目录、权限不足或创建失败时返回
fn ensure_private_history_directory(directory: &Path) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut current = Some(directory);
    while let Some(path) = current {
        if path.as_os_str().is_empty() {
            break;
        }
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => break,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "历史数据路径已存在但不是目录",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(path.to_path_buf());
                current = path.parent();
            }
            Err(error) => return Err(error),
        }
    }
    for path in missing.into_iter().rev() {
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            builder
        };
        #[cfg(not(unix))]
        let builder = fs::DirBuilder::new();
        match builder.create(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let is_directory = fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir());
                if !is_directory {
                    return Err(error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// 在路径末尾追加原始后缀
///
/// @param path 原始路径
/// @param suffix 待追加后缀
/// @return 追加后缀后的路径
fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

/// 收紧单个历史文件的 Unix 权限
///
/// 仅处理普通文件，不跟随符号链接，文件不存在时视为无需处理
///
/// @param path 历史文件路径
/// @return 普通文件已收紧或无需处理时返回 `Ok(())`
/// @throws io::Error 读取元数据或修改权限失败时返回
#[cfg(unix)]
fn restrict_history_file_mode(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_file() {
        return Ok(());
    }
    if metadata.permissions().mode() & 0o7777 == 0o600 {
        return Ok(());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

/// 收紧单个历史文件的 Unix 权限
///
/// Windows 保持现有文件权限语义不变
///
/// @param _path 历史文件路径
/// @return 始终返回 `Ok(())`
/// @throws io::Error 当前实现不会返回错误
#[cfg(not(unix))]
fn restrict_history_file_mode(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// 收紧历史基名对应的全部现有文件权限
///
/// @param history_path 历史文件基路径
fn restrict_history_files(history_path: &Path) {
    let sqlite_path = sqlite_history_path(history_path);
    for path in [
        history_path.to_path_buf(),
        representations_path(history_path),
        ignored_source_path(history_path),
        sqlite_path.clone(),
        path_with_suffix(&sqlite_path, "-wal"),
        path_with_suffix(&sqlite_path, "-shm"),
    ] {
        let _ = restrict_history_file_mode(&path);
    }
}

/// 收紧 SQLite 主库及其 WAL、SHM 伴随文件权限
///
/// @param sqlite_path SQLite 主库路径
/// @return 全部现有文件已收紧或无需处理时返回 `Ok(())`
/// @throws io::Error 权限修改失败时返回
fn restrict_sqlite_files(sqlite_path: &Path) -> io::Result<()> {
    for path in [
        sqlite_path.to_path_buf(),
        path_with_suffix(sqlite_path, "-wal"),
        path_with_suffix(sqlite_path, "-shm"),
    ] {
        restrict_history_file_mode(&path)?;
    }
    Ok(())
}

/// 准备具有私有权限的 SQLite 主库文件
///
/// 文件不存在时以独占方式创建为 `0600`，已存在时仅收紧普通文件权限，
/// 使 SQLite 后续创建的 WAL 与 SHM 文件继承相同权限
///
/// @param sqlite_path SQLite 主库路径
/// @return 主库文件已就绪时返回 `Ok(())`
/// @throws io::Error 创建或收紧权限失败时返回
fn prepare_sqlite_file(sqlite_path: &Path) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(sqlite_path) {
        Ok(file) => {
            drop(file);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            restrict_history_file_mode(sqlite_path)
        }
        Err(error) => Err(error),
    }
}

/// 将历史条目流式写入兼容旧格式的镜像文件
///
/// @param history_path 历史文件基路径
/// @param records 镜像记录
/// @param representations 当前镜像状态持有的内容表示
/// @param write_context 镜像写入共享的取消与发布上下文
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError 创建目录、写文件或写入被取消时返回
fn persist_records_mirror(
    history_path: &Path,
    records: &[MirrorRecord],
    representations: &HashMap<i64, ClipboardRepresentations>,
    write_context: MirrorWriteContext<'_>,
) -> Result<(), PortError> {
    if mirror_write_aborted(write_context.abort) {
        return Err(mirror_write_aborted_error("写入历史文件失败"));
    }
    ensure_history_parent(history_path, "创建历史目录失败")?;
    atomic_write_stream(
        history_path,
        "写入历史文件失败",
        write_context,
        |writer| write_records_mirror(writer, records, representations),
    )
}

/// 将内容表示流式写入独立伴随文件，避免改变旧历史文件的字段契约
///
/// @param history_path 历史文件基路径
/// @param records 镜像记录
/// @param representations 条目标识到内容表示的映射
/// @param write_context 镜像写入共享的取消与发布上下文
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError 创建目录、写文件或写入被取消时返回
fn persist_representations_mirror(
    history_path: &Path,
    records: &[MirrorRecord],
    representations: &HashMap<i64, ClipboardRepresentations>,
    write_context: MirrorWriteContext<'_>,
) -> Result<(), PortError> {
    if mirror_write_aborted(write_context.abort) {
        return Err(mirror_write_aborted_error("写入表示失败"));
    }
    let path = representations_path(history_path);
    ensure_history_parent(&path, "创建表示目录失败")?;
    atomic_write_stream(&path, "写入表示失败", write_context, |writer| {
        write_representations_mirror(writer, records, representations)
    })
}

/// 将来源应用忽略规则流式写入独立的本地文件
///
/// @param history_path 历史文件基路径
/// @param ignored_source_apps 已规范化的来源应用忽略规则
/// @param write_context 镜像写入共享的取消与发布上下文
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError 创建目录、写文件或写入被取消时返回
fn persist_ignored_source_apps_mirror(
    history_path: &Path,
    ignored_source_apps: &[String],
    write_context: MirrorWriteContext<'_>,
) -> Result<(), PortError> {
    if mirror_write_aborted(write_context.abort) {
        return Err(mirror_write_aborted_error("写入忽略规则失败"));
    }
    let path = ignored_source_path(history_path);
    ensure_history_parent(&path, "创建忽略规则目录失败")?;
    atomic_write_stream(&path, "写入忽略规则失败", write_context, |writer| {
        write_ignored_source_apps_mirror(writer, ignored_source_apps)
    })
}

/// 将镜像记录流式编码到目标写入器
///
/// @param writer 目标写入器
/// @param records 镜像记录
/// @param representations 当前镜像状态持有的内容表示
/// @return 写入成功时返回 `Ok(())`
/// @throws io::Error 写入目标失败或写入被取消时返回
fn write_records_mirror<W: Write>(
    writer: &mut W,
    records: &[MirrorRecord],
    representations: &HashMap<i64, ClipboardRepresentations>,
) -> io::Result<()> {
    for record in records {
        let plain_text = record.plain_text(representations);
        write_record_mirror(writer, &record.record, plain_text)?;
    }
    Ok(())
}

/// 将单条镜像记录按旧行式格式流式编码到目标写入器
///
/// @param writer 目标写入器
/// @param record 镜像记录元数据
/// @param plain_text 用于编码的纯文本正文
/// @return 写入成功时返回 `Ok(())`
/// @throws io::Error 写入目标失败或写入被取消时返回
fn write_record_mirror<W: Write>(
    writer: &mut W,
    record: &ClipRecord,
    plain_text: &str,
) -> io::Result<()> {
    write!(writer, "{}|{}|", record.id, kind_code(record.kind))?;
    write_hex_bytes(writer, record.preview.as_bytes())?;
    writer.write_all(b"|")?;
    write_hex_bytes(writer, plain_text.as_bytes())?;
    writer.write_all(b"|")?;
    if let Some(source) = &record.source_app {
        write_hex_bytes(writer, source.process_name.as_bytes())?;
    }
    writer.write_all(b"|")?;
    if let Some(display_name) = record
        .source_app
        .as_ref()
        .and_then(|source| source.display_name.as_deref())
    {
        write_hex_bytes(writer, display_name.as_bytes())?;
    }
    writer.write_all(b"|")?;
    write!(writer, "{}|", record.created_at_ms)?;
    if let Some(last_used_at_ms) = record.last_used_at_ms {
        write!(writer, "{last_used_at_ms}")?;
    }
    writer.write_all(b"|")?;
    writeln!(
        writer,
        "{}|{}",
        u8::from(record.pinned),
        sensitive_code(record.sensitive)
    )
}

/// 将内容表示伴随文件按旧格式流式编码到目标写入器
///
/// @param writer 目标写入器
/// @param records 镜像记录
/// @param representations 条目标识到内容表示的映射
/// @return 写入成功时返回 `Ok(())`
/// @throws io::Error 写入目标失败或写入被取消时返回
fn write_representations_mirror<W: Write>(
    writer: &mut W,
    records: &[MirrorRecord],
    representations: &HashMap<i64, ClipboardRepresentations>,
) -> io::Result<()> {
    let mut first_line = true;
    for record in records {
        let Some(values) = representations.get(&record.record.id) else {
            continue;
        };
        if !first_line {
            writer.write_all(b"\n")?;
        }
        first_line = false;
        write!(writer, "{}|", record.record.id)?;
        write_representations_encoded(writer, values)?;
    }
    Ok(())
}

/// 将单个表示集合按旧格式流式编码到目标写入器
///
/// @param writer 目标写入器
/// @param representations 待编码的内容表示集合
/// @return 写入成功时返回 `Ok(())`
/// @throws io::Error 写入目标失败或写入被取消时返回
fn write_representations_encoded<W: Write>(
    writer: &mut W,
    representations: &ClipboardRepresentations,
) -> io::Result<()> {
    let explicit_grouping = representations.is_explicit_grouping();
    for (index, value) in representations.as_slice().iter().enumerate() {
        if index > 0 {
            writer.write_all(b";")?;
        }
        if explicit_grouping {
            let group = representations.group_id_at(index).unwrap_or_default();
            write!(writer, "@{group},")?;
        }
        match value {
            ClipboardRepresentation::PlainText(text) => {
                writer.write_all(b"p,")?;
                write_hex_bytes(writer, text.as_bytes())?;
            }
            ClipboardRepresentation::Html(html) => {
                writer.write_all(b"h,")?;
                write_hex_bytes(writer, html.as_bytes())?;
            }
            ClipboardRepresentation::RichText { mime_type, data } => {
                writer.write_all(b"r,")?;
                write_hex_bytes(writer, mime_type.as_bytes())?;
                writer.write_all(b",")?;
                write_hex_bytes(writer, data)?;
            }
            ClipboardRepresentation::Image { mime_type, data } => {
                writer.write_all(b"i,")?;
                write_hex_bytes(writer, mime_type.as_bytes())?;
                writer.write_all(b",")?;
                write_hex_bytes(writer, data)?;
            }
            ClipboardRepresentation::File {
                name,
                mime_type,
                uri,
            } => {
                writer.write_all(b"f,")?;
                write_hex_bytes(writer, name.as_bytes())?;
                writer.write_all(b",")?;
                if let Some(mime_type) = mime_type {
                    write_hex_bytes(writer, mime_type.as_bytes())?;
                }
                writer.write_all(b",")?;
                write_hex_bytes(writer, uri.as_bytes())?;
            }
            ClipboardRepresentation::Uri { uri } => {
                writer.write_all(b"u,")?;
                write_hex_bytes(writer, uri.as_bytes())?;
            }
        }
    }
    Ok(())
}

/// 将来源应用忽略规则流式编码到目标写入器
///
/// @param writer 目标写入器
/// @param ignored_source_apps 已规范化的来源应用忽略规则
/// @return 写入成功时返回 `Ok(())`
/// @throws io::Error 写入目标失败或写入被取消时返回
fn write_ignored_source_apps_mirror<W: Write>(
    writer: &mut W,
    ignored_source_apps: &[String],
) -> io::Result<()> {
    for (index, name) in ignored_source_apps.iter().enumerate() {
        if index > 0 {
            writer.write_all(b"\n")?;
        }
        write_hex_bytes(writer, name.as_bytes())?;
    }
    Ok(())
}

/// 将二进制字段按小写十六进制流式写入目标写入器
///
/// @param writer 目标写入器
/// @param bytes 待编码的原始字节
/// @return 写入成功时返回 `Ok(())`
/// @throws io::Error 写入目标失败或写入被取消时返回
fn write_hex_bytes<W: Write>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    const CHUNK_BYTES: usize = 4096;
    let mut buffer = [0u8; CHUNK_BYTES * 2];
    for chunk in bytes.chunks(CHUNK_BYTES) {
        for (index, byte) in chunk.iter().enumerate() {
            buffer[index * 2] = HEX_LOWER_DIGITS[(byte >> 4) as usize];
            buffer[index * 2 + 1] = HEX_LOWER_DIGITS[(byte & 0x0f) as usize];
        }
        writer.write_all(&buffer[..chunk.len() * 2])?;
    }
    Ok(())
}

/// 带取消检查的镜像临时文件写入器
///
/// 只有显式调用 `finish` 才会把缓冲区刷入文件，出错、取消或提前析构都会丢弃缓冲并关闭文件，避免 `BufWriter` 析构自动刷盘
///
/// @author LumaClip Contributors
/// @since 2026-12-25
struct MirrorFileWriter<'a> {
    /// 有界缓冲的文件写入器，显式结束后为空
    writer: Option<BufWriter<fs::File>>,
    /// 关闭超时后的取消标记
    abort: Option<&'a AtomicBool>,
}

impl<'a> MirrorFileWriter<'a> {
    /// 使用有界缓冲区包装镜像临时文件
    ///
    /// @param file 已创建的临时文件
    /// @param abort 关闭超时后的取消标记
    /// @return 新的镜像文件写入器
    fn new(file: fs::File, abort: Option<&'a AtomicBool>) -> Self {
        Self {
            writer: Some(BufWriter::with_capacity(MIRROR_WRITE_BUFFER_BYTES, file)),
            abort,
        }
    }

    /// 丢弃尚未落盘的缓冲区并关闭临时文件
    fn discard(&mut self) {
        if let Some(writer) = self.writer.take() {
            // 使用 into_parts 拆解 BufWriter，阻止其析构函数自动刷盘
            let (_file, _buffer) = writer.into_parts();
        }
    }

    /// 成功结束写入并显式刷新缓冲区
    ///
    /// @return 刷新成功时返回 `Ok(())`
    /// @throws io::Error 写入已取消或刷新失败时返回
    fn finish(mut self) -> io::Result<()> {
        if mirror_write_aborted(self.abort) {
            self.discard();
            return Err(io::Error::other("镜像写入已取消"));
        }
        let Some(mut writer) = self.writer.take() else {
            return Ok(());
        };
        let flush_result = writer.flush();
        // 无论刷新成功与否都拆解 BufWriter，避免失败路径在析构时再次刷盘
        let (_file, _buffer) = writer.into_parts();
        flush_result
    }
}

impl Drop for MirrorFileWriter<'_> {
    /// 未显式成功结束时丢弃缓冲并关闭文件
    fn drop(&mut self) {
        self.discard();
    }
}

impl Write for MirrorFileWriter<'_> {
    /// 在取消检查通过后写入一段字节
    ///
    /// @param buf 待写入字节
    /// @return 实际写入字节数
    /// @throws io::Error 写入失败或写入已取消时返回
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if mirror_write_aborted(self.abort) {
            return Err(io::Error::other("镜像写入已取消"));
        }
        self.writer
            .as_mut()
            .ok_or_else(|| io::Error::other("镜像写入器已结束"))?
            .write(buf)
    }

    /// 在取消检查通过后刷新缓冲区
    ///
    /// @return 刷新成功时返回 `Ok(())`
    /// @throws io::Error 刷新失败或写入已取消时返回
    fn flush(&mut self) -> io::Result<()> {
        if mirror_write_aborted(self.abort) {
            return Err(io::Error::other("镜像写入已取消"));
        }
        self.writer
            .as_mut()
            .ok_or_else(|| io::Error::other("镜像写入器已结束"))?
            .flush()
    }
}

/// 以独占方式创建仅当前用户可访问的临时文件
///
/// @param path 临时文件路径
/// @return 新建的临时文件
/// @throws io::Error 路径已存在、权限不足或创建失败时返回
fn create_private_temporary_file(path: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// 通过同目录临时文件流式写入并原子替换目标镜像
///
/// 同目录替换避免进程中断时留下半截主文件；临时文件名包含进程和时间，避免并行实例互相覆盖
///
/// @param path 目标文件路径
/// @param context 面向用户的错误上下文
/// @param write_context 镜像写入共享的取消与发布上下文
/// @param write_contents 将内容流式写入临时文件的回调
/// @return 写入并替换成功时返回 `Ok(())`
/// @throws PortError 文件系统写入、替换失败或写入被取消时返回
fn atomic_write_stream<F>(
    path: &Path,
    context: &str,
    write_context: MirrorWriteContext<'_>,
    write_contents: F,
) -> Result<(), PortError>
where
    F: FnOnce(&mut MirrorFileWriter<'_>) -> io::Result<()>,
{
    if mirror_write_aborted(write_context.abort) {
        return Err(mirror_write_aborted_error(context));
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = TEMP_FILE_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
    let temporary =
        path.with_extension(format!("tmp.{}.{}.{}", std::process::id(), stamp, sequence));
    let file = match create_private_temporary_file(&temporary) {
        Ok(file) => file,
        Err(error) => {
            return Err(PortError::new(
                "history_write_failed",
                format!("{context}: {error}"),
            ));
        }
    };
    let write_result = (|| -> io::Result<()> {
        let mut writer = MirrorFileWriter::new(file, write_context.abort);
        write_contents(&mut writer)?;
        writer.finish()
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(mirror_stream_error(context, error, write_context.abort));
    }
    let rename = || -> Result<(), PortError> {
        // 在发布锁内复核取消标记并完成原子替换，确保超时残留线程不会覆盖更新的镜像
        if mirror_write_aborted(write_context.abort) {
            return Err(mirror_write_aborted_error(context));
        }
        fs::rename(&temporary, path)
            .map_err(|error| PortError::new("history_write_failed", format!("{context}: {error}")))
    };
    let publish_result = match write_context.publication {
        Some(publication) => publication.publish_if_current(write_context.generation, rename),
        None => rename().map(|()| true),
    };
    match publish_result {
        Ok(true) => Ok(()),
        Ok(false) => {
            let _ = fs::remove_file(&temporary);
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error)
        }
    }
}

/// 将流式写入错误转换为稳定端口错误
///
/// @param context 不含敏感内容的固定错误上下文
/// @param error 底层写入错误
/// @param abort 关闭超时后的取消标记
/// @return 取消时返回取消错误码，其他情况返回通用写错误
fn mirror_stream_error(context: &str, error: io::Error, abort: Option<&AtomicBool>) -> PortError {
    if mirror_write_aborted(abort) {
        mirror_write_aborted_error(context)
    } else {
        PortError::new("history_write_failed", format!("{context}: {error}"))
    }
}

/// 正常关闭时等待后台镜像写入器刷出已排队的最近提交
///
/// 等待上限约束关闭耗时，超时后写入器会在观察到取消标记后的安全点自行退出
impl Drop for PersistentHistory {
    fn drop(&mut self) {
        if let Some(writer) = self.mirror_writer.take() {
            writer.shutdown(MIRROR_FLUSH_ON_DROP_TIMEOUT);
        }
    }
}

impl PersistentHistory {
    /// 在调用方已完成敏感与大小校验后提交一次采集
    ///
    /// 使用摘要索引筛选候选条目，命中后仍做精确等价比较，确保不会因哈希碰撞误合并
    ///
    /// @param observation 已通过预检的剪切板观察
    /// @param source_app 已规范化的来源应用
    /// @param incoming_digest 观察内容表示集合的摘要
    /// @return 新建、更新或忽略结果及本次事务实际删除的条目标识
    /// @throws PortError 历史存储不可用时返回
    fn capture_validated(
        &mut self,
        observation: &ClipboardObservation,
        source_app: Option<SourceApp>,
        incoming_digest: RepresentationDigest,
    ) -> Result<CaptureOutcome, PortError> {
        if observation.representations.is_empty() || observation.sensitive != SensitiveState::Normal
        {
            return Ok(CaptureOutcome::from_result(CaptureResult::Ignored));
        }
        let existing_index = self.records.iter().position(|record| {
            self.representation_digests.get(&record.id) == Some(&incoming_digest)
                && stored_representations_for_identity(record, &self.representations).is_some_and(
                    |stored| representations_equivalent(&stored, &observation.representations),
                )
        });
        let previous_next_id = self.next_id;
        let subject_was_added;
        let subject_id;
        let previous_record;
        let previous_representations;
        let previous_digest;
        if let Some(index) = existing_index {
            let id = self.records[index].id;
            previous_record = Some(self.records[index].clone());
            previous_representations = self.representations.get(&id).cloned();
            previous_digest = self.representation_digests.get(&id).copied();
            self.records[index].created_at_ms = observation.observed_at_ms;
            self.records[index].preview =
                representation_preview(&observation.representations, observation.plain_text());
            if source_app.is_some() {
                self.records[index].source_app = source_app.clone();
            }
            self.representations
                .insert(id, observation.representations.clone());
            self.representation_digests.insert(id, incoming_digest);
            subject_id = id;
            subject_was_added = false;
        } else {
            subject_id = self.next_id;
            self.next_id = self.next_id.saturating_add(1);
            previous_record = None;
            previous_representations = self.representations.get(&subject_id).cloned();
            previous_digest = self.representation_digests.get(&subject_id).copied();
            let record = ClipRecord {
                id: subject_id,
                kind: representation_kind(&observation.representations),
                preview: representation_preview(
                    &observation.representations,
                    observation.plain_text(),
                ),
                plain_text: (!observation.plain_text().is_empty())
                    .then(|| observation.plain_text().to_owned()),
                source_app: source_app.clone(),
                created_at_ms: observation.observed_at_ms,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            };
            self.records.push(record);
            self.representations
                .insert(subject_id, observation.representations.clone());
            self.representation_digests
                .insert(subject_id, incoming_digest);
            subject_was_added = true;
        }

        // 新增或更新与保留清理在同一内存状态上计算，并且只提交一次
        let delete_ids = self.cleanup_delete_ids(observation.observed_at_ms);
        let removed_records = self.remove_records(&delete_ids);
        let mut mutation = SqliteMutation {
            deleted_clip_ids: delete_ids.clone(),
            ..SqliteMutation::default()
        };
        if self.records.iter().any(|record| record.id == subject_id) {
            mutation
                .clip_mutations
                .push(SqliteClipMutation::Replace(subject_id));
        }
        if let Err(error) = self.persist(&mutation) {
            self.restore_removed_records(removed_records);
            if subject_was_added {
                if let Some(index) = self
                    .records
                    .iter()
                    .position(|record| record.id == subject_id)
                {
                    self.records.remove(index);
                }
            } else if let Some(previous_record) = previous_record {
                if let Some(record) = self
                    .records
                    .iter_mut()
                    .find(|record| record.id == subject_id)
                {
                    *record = previous_record;
                }
            }
            match previous_representations {
                Some(values) => {
                    self.representations.insert(subject_id, values);
                }
                None => {
                    self.representations.remove(&subject_id);
                }
            }
            match previous_digest {
                Some(digest) => {
                    self.representation_digests.insert(subject_id, digest);
                }
                None => {
                    self.representation_digests.remove(&subject_id);
                }
            }
            self.next_id = previous_next_id;
            return Err(error);
        }

        let Some(record) = self
            .records
            .iter()
            .find(|record| record.id == subject_id)
            .cloned()
        else {
            // 新条目被同一保留策略立即清理时，不得返回实际未保留的新增或更新事件
            self.representation_digests.remove(&subject_id);
            self.next_id = previous_next_id;
            return Ok(CaptureOutcome {
                result: CaptureResult::Ignored,
                evicted_ids: delete_ids,
            });
        };
        let result = if subject_was_added {
            CaptureResult::Added(record)
        } else {
            CaptureResult::Updated(record)
        };
        Ok(CaptureOutcome {
            result,
            evicted_ids: delete_ids,
        })
    }
}

/// SQLite 数据库文件的平台身份标识
///
/// 用于检测搜索会话打开后数据库路径是否被替换为其他文件
///
/// @author LumaClip Contributors
/// @since 2026-12-24
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SqliteFileIdentity {
    /// Unix 设备号或 Windows 文件大小
    device: u64,
    /// Unix inode 或 Windows 创建时间
    file: u64,
}

/// 搜索复用的 SQLite 只读会话
///
/// 会话以 `PRAGMA data_version` 识别其他连接提交并缓存最近一次校验结果
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct SqliteSearchSession {
    /// 只读 SQLite 连接
    connection: Connection,
    /// 打开连接时数据库文件的身份
    file_identity: SqliteFileIdentity,
    /// 最近一次完成校验时观察到的 data_version
    validated_data_version: Option<i64>,
    /// 最近一次校验是否通过
    consistent: bool,
}

/// 读取 SQLite 数据库文件的平台身份
///
/// @param path 数据库文件路径
/// @return 路径为普通文件时返回其身份，不存在或不是普通文件时返回 `None`
fn sqlite_file_identity(path: &Path) -> Option<SqliteFileIdentity> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(SqliteFileIdentity {
            device: metadata.dev(),
            file: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        Some(SqliteFileIdentity {
            device: metadata.file_size(),
            file: metadata.creation_time(),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or_default();
        Some(SqliteFileIdentity {
            device: metadata.len(),
            file: modified,
        })
    }
}

impl PersistentHistory {
    /// 确保搜索会话存在且仍指向当前数据库文件
    ///
    /// @return 会话已就绪时返回 `Ok(())`
    /// @throws PortError 数据库文件不存在、已被替换或无法以只读方式打开时返回
    fn ensure_search_session(&mut self) -> Result<(), PortError> {
        let current_identity =
            sqlite_file_identity(&self.sqlite_path).ok_or_else(search_index_unavailable_error)?;
        let reusable = self
            .search_session
            .as_ref()
            .is_some_and(|session| session.file_identity == current_identity);
        if reusable {
            return Ok(());
        }
        let connection =
            Connection::open_with_flags(&self.sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .map_err(|_| search_index_unavailable_error())?;
        let opened_identity =
            sqlite_file_identity(&self.sqlite_path).ok_or_else(search_index_unavailable_error)?;
        if opened_identity != current_identity {
            return Err(search_index_unavailable_error());
        }
        self.search_session = Some(SqliteSearchSession {
            connection,
            file_identity: opened_identity,
            validated_data_version: None,
            consistent: false,
        });
        Ok(())
    }

    /// 在搜索索引全量重建提交后刷新搜索会话缓存
    ///
    /// 先读取 data_version 再执行校验，使缓存结果只覆盖读取时刻之后的数据库快照
    ///
    /// @return 缓存刷新成功时返回 `Ok(())`
    /// @throws PortError 数据库不可读或索引校验失败时返回
    fn refresh_search_session_after_rebuild(&mut self) -> Result<(), PortError> {
        self.ensure_search_session()?;
        let data_version = self
            .search_session
            .as_ref()
            .ok_or_else(search_index_unavailable_error)?
            .connection
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .map_err(|_| search_index_unavailable_error())?;
        let consistent = {
            let session = self
                .search_session
                .as_ref()
                .ok_or_else(search_index_unavailable_error)?;
            Self::validate_fts_index_consistency(&session.connection, &self.records).is_ok()
        };
        if let Some(session) = self.search_session.as_mut() {
            session.validated_data_version = Some(data_version);
            session.consistent = consistent;
        }
        Ok(())
    }

    /// 校验 SQLite 搜索索引的条目标识集合与内存历史一致
    ///
    /// @param connection 只读 SQLite 连接
    /// @param records 内存历史条目
    /// @return 索引结构完整且条目标识集合一致时返回 `Ok(())`
    /// @throws PortError 索引缺失、读取失败或条目标识集合不一致时返回
    fn validate_fts_index_consistency(
        connection: &Connection,
        records: &[ClipRecord],
    ) -> Result<(), PortError> {
        let columns =
            sqlite_fts_columns(connection).map_err(|_| search_index_unavailable_error())?;
        let has_searchable = columns.iter().any(|column| column == "searchable");
        let has_char_signature = columns.iter().any(|column| column == "char_signature");
        if !has_searchable || !has_char_signature {
            return Err(search_index_unavailable_error());
        }
        let consistent = sqlite_fts_ids_match_records(connection, records)
            .map_err(|_| search_index_unavailable_error())?;
        if !consistent {
            return Err(search_index_unavailable_error());
        }
        Ok(())
    }

    /// 通过 FTS5 字符签名查询获取候选条目标识
    ///
    /// 同一会话内只要 data_version 未变化就复用上次一致性校验结果，外部提交会触发重新校验
    ///
    /// @param tokens 已规范化的非空查询词
    /// @return 满足全部查询字符存在条件的候选条目标识集合
    /// @throws PortError 搜索索引不可用、结构不匹配或查询失败时返回
    fn query_fts_candidate_ids(&mut self, tokens: &[String]) -> Result<HashSet<i64>, PortError> {
        self.ensure_search_session()?;
        let data_version = match self
            .search_session
            .as_ref()
            .ok_or_else(search_index_unavailable_error)?
            .connection
            .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
        {
            Ok(version) => version,
            Err(_) => {
                self.search_session = None;
                return Err(search_index_unavailable_error());
            }
        };
        let needs_validation = self
            .search_session
            .as_ref()
            .is_some_and(|session| session.validated_data_version != Some(data_version));
        if needs_validation {
            let consistent = {
                let session = self
                    .search_session
                    .as_ref()
                    .ok_or_else(search_index_unavailable_error)?;
                Self::validate_fts_index_consistency(&session.connection, &self.records).is_ok()
            };
            if let Some(session) = self.search_session.as_mut() {
                session.validated_data_version = Some(data_version);
                session.consistent = consistent;
            }
        }
        let session = self
            .search_session
            .as_ref()
            .ok_or_else(search_index_unavailable_error)?;
        if !session.consistent {
            return Err(search_index_unavailable_error());
        }
        let expression = search_query_signature(tokens);
        let mut statement = session
            .connection
            .prepare("SELECT CAST(clip_id AS INTEGER) FROM clips_fts WHERE clips_fts MATCH ?1")
            .map_err(|_| search_index_unavailable_error())?;
        let rows = statement
            .query_map([expression.as_str()], |row| row.get::<_, i64>(0))
            .map_err(|_| search_index_unavailable_error())?;
        let mut candidate_ids = HashSet::new();
        let mut returned_rows = 0usize;
        for row in rows {
            returned_rows += 1;
            let id = row.map_err(|_| search_index_unavailable_error())?;
            candidate_ids.insert(id);
        }
        if returned_rows != candidate_ids.len() {
            return Err(search_index_unavailable_error());
        }
        Ok(candidate_ids)
    }
}

impl HistoryPort for PersistentHistory {
    fn search(&mut self, query: &SearchQuery) -> Result<SearchPage, PortError> {
        let tokens = query
            .text
            .split_whitespace()
            .map(normalize_search_text)
            .filter(|token| !token.is_empty())
            .collect::<Vec<_>>();
        let candidate_ids = if tokens.is_empty() {
            None
        } else {
            let ids = self.query_fts_candidate_ids(&tokens)?;
            #[cfg(test)]
            {
                self.search_fts_query_count = self.search_fts_query_count.saturating_add(1);
                self.last_search_fts_candidates = ids.len();
            }
            Some(ids)
        };
        #[cfg(test)]
        let mut scored_records = 0usize;
        let mut matches = Vec::new();
        for record in &self.records {
            if let Some(ids) = &candidate_ids {
                if !ids.contains(&record.id) {
                    continue;
                }
            }
            if let Some(kind) = query.kind {
                if record.kind != kind {
                    continue;
                }
            }
            if !query.pinned_filter.matches(record.pinned) {
                continue;
            }
            if record.sensitive != SensitiveState::Normal {
                continue;
            }
            #[cfg(test)]
            {
                scored_records += 1;
            }
            if let Some(score) =
                relevance_score(record, self.representations.get(&record.id), &tokens)
            {
                matches.push((score, record));
            }
        }
        #[cfg(test)]
        {
            self.last_search_scored_records = scored_records;
            if candidate_ids.is_none() {
                self.last_search_fts_candidates = 0;
            }
        }
        matches.sort_by(|(left_score, left), (right_score, right)| {
            right_score
                .cmp(left_score)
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
                .map(|(_, record)| (*record).clone())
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
        let previous = record.pinned;
        record.pinned = !previous;
        let updated = record.clone();
        let mutation = SqliteMutation {
            clip_mutations: vec![SqliteClipMutation::UpdatePinned {
                id,
                pinned: updated.pinned,
            }],
            ..SqliteMutation::default()
        };
        if let Err(error) = self.persist(&mutation) {
            if let Some(record) = self.records.iter_mut().find(|record| record.id == id) {
                record.pinned = previous;
            }
            return Err(error);
        }
        Ok(updated)
    }

    fn delete(&mut self, id: i64) -> Result<DeletedHistorySnapshot, PortError> {
        let Some(index) = self.records.iter().position(|record| record.id == id) else {
            return Ok(DeletedHistorySnapshot::default());
        };
        let record = self.records.remove(index);
        let previous_digest = self.representation_digests.remove(&id);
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
        let entry = DeletedHistoryEntry {
            record,
            representations,
        };
        let mutation = SqliteMutation {
            deleted_clip_ids: vec![id],
            ..SqliteMutation::default()
        };
        if let Err(error) = self.persist(&mutation) {
            if !entry.representations.is_empty() {
                self.representations
                    .insert(id, entry.representations.clone());
            }
            if let Some(digest) = previous_digest {
                self.representation_digests.insert(id, digest);
            }
            self.records.insert(index, entry.record);
            return Err(error);
        }
        Ok(DeletedHistorySnapshot {
            entries: vec![entry],
        })
    }

    fn delete_many(&mut self, ids: &[i64]) -> Result<DeletedHistorySnapshot, PortError> {
        let removed = self.remove_records(ids);
        if removed.is_empty() {
            return Ok(DeletedHistorySnapshot::default());
        }
        let removed_ids = removed
            .iter()
            .map(|(_, entry)| entry.record.id)
            .collect::<Vec<_>>();
        let mutation = SqliteMutation {
            deleted_clip_ids: removed_ids.clone(),
            ..SqliteMutation::default()
        };
        if let Err(error) = self.persist(&mutation) {
            self.restore_removed_records(removed);
            return Err(error);
        }
        Ok(DeletedHistorySnapshot {
            entries: removed.into_iter().map(|(_, entry)| entry).collect(),
        })
    }

    fn restore_deleted(
        &mut self,
        snapshot: &DeletedHistorySnapshot,
    ) -> Result<Vec<i64>, PortError> {
        let mut seen = HashSet::new();
        let mut restorable = Vec::new();
        for entry in &snapshot.entries {
            let id = entry.record.id;
            if entry.record.sensitive != SensitiveState::Normal
                || !seen.insert(id)
                || self.records.iter().any(|record| record.id == id)
                || super::contains_sensitive_marker(&entry.record.preview)
                || entry
                    .record
                    .plain_text
                    .as_deref()
                    .is_some_and(super::contains_sensitive_marker)
                || super::contains_sensitive_representation(&entry.representations)
            {
                continue;
            }
            restorable.push(entry.clone());
        }
        if restorable.is_empty() {
            return Ok(Vec::new());
        }
        let restored_ids = restorable
            .iter()
            .map(|entry| entry.record.id)
            .collect::<Vec<_>>();
        for entry in &restorable {
            if !entry.representations.is_empty() {
                self.representations
                    .insert(entry.record.id, entry.representations.clone());
            }
            self.records.push(entry.record.clone());
            if let Some(values) =
                stored_representations_for_identity(&entry.record, &self.representations)
            {
                self.representation_digests
                    .insert(entry.record.id, representations_digest(&values));
            }
        }
        self.records.sort_by_key(|record| record.id);
        let mutation = SqliteMutation {
            clip_mutations: restored_ids
                .iter()
                .map(|id| SqliteClipMutation::Replace(*id))
                .collect(),
            ..SqliteMutation::default()
        };
        if let Err(error) = self.persist(&mutation) {
            let restored = restored_ids.iter().copied().collect::<HashSet<_>>();
            self.records.retain(|record| !restored.contains(&record.id));
            for id in restored_ids {
                self.representations.remove(&id);
                self.representation_digests.remove(&id);
            }
            return Err(error);
        }
        for id in &restored_ids {
            self.next_id = self.next_id.max(id.saturating_add(1));
        }
        Ok(restored_ids)
    }

    fn clear_history(&mut self) -> Result<Vec<i64>, PortError> {
        let mut removed = Vec::new();
        let mut remaining = Vec::with_capacity(self.records.len());
        for (position, record) in std::mem::take(&mut self.records).into_iter().enumerate() {
            if record.pinned {
                remaining.push(record);
            } else {
                removed.push((position, record));
            }
        }
        self.records = remaining;
        if removed.is_empty() {
            return Ok(Vec::new());
        }
        let mut removed_representations = Vec::new();
        let mut removed_digests = Vec::new();
        for (_, record) in &removed {
            if let Some(values) = self.representations.remove(&record.id) {
                removed_representations.push((record.id, values));
            }
            if let Some(digest) = self.representation_digests.remove(&record.id) {
                removed_digests.push((record.id, digest));
            }
        }
        let removed_ids = removed
            .iter()
            .map(|(_, record)| record.id)
            .collect::<Vec<_>>();
        let mutation = SqliteMutation {
            deleted_clip_ids: removed_ids.clone(),
            ..SqliteMutation::default()
        };
        if let Err(error) = self.persist(&mutation) {
            for (position, record) in removed {
                self.records
                    .insert(position.min(self.records.len()), record);
            }
            for (id, values) in removed_representations {
                self.representations.insert(id, values);
            }
            for (id, digest) in removed_digests {
                self.representation_digests.insert(id, digest);
            }
            return Err(error);
        }
        Ok(removed_ids)
    }

    fn clear_all(&mut self) -> Result<Vec<i64>, PortError> {
        self.clear_all_records()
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
        self.capture_with_representations_outcome(observation)
            .map(|outcome| outcome.result)
    }

    fn capture_outcome(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureOutcome, PortError> {
        self.capture_with_representations_outcome(observation)
    }

    fn capture_with_representations_outcome(
        &mut self,
        observation: &ClipboardObservation,
    ) -> Result<CaptureOutcome, PortError> {
        let source_app = super::normalize_source_app(observation.source_app.clone());
        // 先按无需正文解析的平台敏感状态、空内容和来源忽略规则排除
        if observation.representations.is_empty()
            || observation.sensitive != SensitiveState::Normal
            || source_app.as_ref().is_some_and(|source| {
                self.ignored_source_apps
                    .iter()
                    .any(|name| name == &source.process_name.trim().to_lowercase())
            })
        {
            return Ok(CaptureOutcome::from_result(CaptureResult::Ignored));
        }
        // 大小检查必须先于正文敏感扫描，避免超限输入被完整解析
        if observation.exceeds_size_limit() {
            return Err(PortError::new(
                super::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                "剪切板对象超过单项大小限制",
            ));
        }
        if super::contains_sensitive_marker(observation.plain_text())
            || super::contains_sensitive_representation(&observation.representations)
        {
            return Ok(CaptureOutcome::from_result(CaptureResult::Ignored));
        }
        let incoming_digest = representations_digest(&observation.representations);
        self.capture_validated(observation, source_app, incoming_digest)
    }

    fn capture_with_representations_prevalidated(
        &mut self,
        observation: &ClipboardObservation,
        incoming_digest: RepresentationDigest,
    ) -> Result<CaptureResult, PortError> {
        self.capture_with_representations_prevalidated_outcome(observation, incoming_digest)
            .map(|outcome| outcome.result)
    }

    fn capture_with_representations_prevalidated_outcome(
        &mut self,
        observation: &ClipboardObservation,
        incoming_digest: RepresentationDigest,
    ) -> Result<CaptureOutcome, PortError> {
        let source_app = super::normalize_source_app(observation.source_app.clone());
        self.capture_validated(observation, source_app, incoming_digest)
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
        let previous = record.last_used_at_ms;
        record.last_used_at_ms = Some(now);
        let mutation = SqliteMutation {
            clip_mutations: vec![SqliteClipMutation::UpdateLastUsed {
                id,
                last_used_at_ms: Some(now),
            }],
            ..SqliteMutation::default()
        };
        if let Err(error) = self.persist(&mutation) {
            if let Some(record) = self.records.iter_mut().find(|record| record.id == id) {
                record.last_used_at_ms = previous;
            }
            return Err(error);
        }
        Ok(())
    }

    fn ignored_source_apps(&mut self) -> Result<Vec<String>, PortError> {
        Ok(self.ignored_source_apps.clone())
    }

    fn set_source_app_ignored(
        &mut self,
        process_name: &str,
        ignored: bool,
    ) -> Result<(), PortError> {
        let process_name = normalize_source_app_name(process_name);
        let previous = self.ignored_source_apps.clone();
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
        let mutation = SqliteMutation {
            ignored_source_apps_changed: true,
            ..SqliteMutation::default()
        };
        if let Err(error) = self.persist(&mutation) {
            self.ignored_source_apps = previous;
            return Err(error);
        }
        Ok(())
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

/// 返回 SQLite 历史数据库路径
///
/// @param history_path 历史文件基路径
/// @return 带 `.sqlite` 后缀的数据库路径
fn sqlite_history_path(history_path: &Path) -> PathBuf {
    let mut path = history_path.as_os_str().to_os_string();
    path.push(".sqlite");
    PathBuf::from(path)
}

/// 返回损坏历史对应的恢复历史基名
///
/// @param history_path 原始历史文件路径
/// @return 与二进制入口约定一致的恢复历史基名
fn recovery_history_path(history_path: &Path) -> PathBuf {
    history_path.with_extension("recovery")
}

const SQLITE_SCHEMA_VERSION: i64 = 1;

/// 判断 SQLite 表示表是否已包含显式 item 分组列
///
/// @param connection SQLite 连接
/// @return 存在 `group_id` 列时返回 `true`
/// @throws rusqlite::Error 读取表结构失败时返回
fn sqlite_representation_has_group_column(
    connection: &Connection,
) -> Result<bool, rusqlite::Error> {
    let mut statement = connection.prepare("PRAGMA table_info(representations)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns.iter().any(|column| column == "group_id"))
}

/// 为仍使用旧结构的 SQLite 表示表补充分组列
///
/// @param connection SQLite 连接
/// @return 补充成功或列已存在时返回 `Ok(())`
/// @throws rusqlite::Error 结构检查或列迁移失败时返回
fn ensure_sqlite_representation_group_column(
    connection: &Connection,
) -> Result<(), rusqlite::Error> {
    if !sqlite_representation_has_group_column(connection)? {
        connection.execute(
            "ALTER TABLE representations ADD COLUMN group_id INTEGER",
            [],
        )?;
    }
    Ok(())
}

/// 读取 SQLite FTS5 搜索索引表的列定义
///
/// @param connection SQLite 连接
/// @return 搜索索引表的列名列表，表不存在时返回空列表
/// @throws rusqlite::Error 读取表结构失败时返回
fn sqlite_fts_columns(connection: &Connection) -> Result<Vec<String>, rusqlite::Error> {
    sqlite_table_columns(connection, "clips_fts")
}

/// 读取指定 SQLite 表的列定义
///
/// @param connection SQLite 连接
/// @param table 表名
/// @return 表的列名列表，表不存在时返回空列表
/// @throws rusqlite::Error 读取表结构失败时返回
fn sqlite_table_columns(
    connection: &Connection,
    table: &str,
) -> Result<Vec<String>, rusqlite::Error> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns)
}

/// 确保 SQLite FTS5 搜索索引表包含当前查询所需的全部列
///
/// @param connection SQLite 连接或事务
/// @return 创建或重建索引表时返回 `true`，结构已就绪时返回 `false`
/// @throws rusqlite::Error 读取结构或执行建表语句失败时返回
fn ensure_sqlite_fts_schema(connection: &Connection) -> Result<bool, rusqlite::Error> {
    let columns = sqlite_fts_columns(connection)?;
    if columns.is_empty() {
        connection.execute_batch(
            "CREATE VIRTUAL TABLE clips_fts USING fts5(clip_id UNINDEXED, searchable, char_signature)",
        )?;
        return Ok(true);
    }
    let has_searchable = columns.iter().any(|column| column == "searchable");
    let has_char_signature = columns.iter().any(|column| column == "char_signature");
    if !has_searchable || !has_char_signature {
        connection.execute_batch(
            "DROP TABLE clips_fts;
             CREATE VIRTUAL TABLE clips_fts USING fts5(clip_id UNINDEXED, searchable, char_signature);",
        )?;
        return Ok(true);
    }
    Ok(false)
}

/// 校验 SQLite FTS5 搜索索引的条目标识集合与内存历史完全一致
///
/// @param connection SQLite 连接
/// @param records 内存历史条目
/// @return 索引行数与唯一标识集合均与历史一致时返回 `true`
/// @throws rusqlite::Error 读取搜索索引失败时返回
fn sqlite_fts_ids_match_records(
    connection: &Connection,
    records: &[ClipRecord],
) -> Result<bool, rusqlite::Error> {
    if let Some(consistent) = sqlite_fts_shadow_ids_match_records(connection, records)? {
        return Ok(consistent);
    }
    let mut statement =
        connection.prepare("SELECT rowid, CAST(clip_id AS INTEGER) FROM clips_fts")?;
    let rows = statement.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))?;
    let mut row_count = 0usize;
    let mut fts_ids = HashSet::with_capacity(records.len());
    for row in rows {
        let (rowid, clip_id) = row?;
        if rowid != clip_id {
            return Ok(false);
        }
        row_count += 1;
        fts_ids.insert(clip_id);
    }
    if row_count != records.len() || fts_ids.len() != records.len() {
        return Ok(false);
    }
    Ok(records.iter().all(|record| fts_ids.contains(&record.id)))
}

/// 通过 FTS5 内容影子表校验搜索索引条目标识集合
///
/// 仅当索引列顺序与当前结构完全一致且内容影子表可用时执行，否则返回 `None` 交由虚拟表校验
///
/// @param connection SQLite 连接
/// @param records 内存历史条目
/// @return 影子表不可用时返回 `None`，可用时返回条目标识集合是否一致
/// @throws rusqlite::Error 查询影子表失败时返回
fn sqlite_fts_shadow_ids_match_records(
    connection: &Connection,
    records: &[ClipRecord],
) -> Result<Option<bool>, rusqlite::Error> {
    let columns = sqlite_fts_columns(connection)?;
    if columns.len() != 3
        || columns[0] != "clip_id"
        || columns[1] != "searchable"
        || columns[2] != "char_signature"
    {
        return Ok(None);
    }
    let content_columns = sqlite_table_columns(connection, "clips_fts_content")?;
    if content_columns.len() < 2 || content_columns[0] != "id" || content_columns[1] != "c0" {
        return Ok(None);
    }
    let misaligned: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM clips_fts_content WHERE c0 IS NULL OR CAST(c0 AS INTEGER) != id)",
        [],
        |row| row.get(0),
    )?;
    if misaligned != 0 {
        return Ok(Some(false));
    }
    let mut statement = connection.prepare("SELECT id FROM clips_fts_content")?;
    let rows = statement.query_map([], |row| row.get::<_, i64>(0))?;
    let mut row_count = 0usize;
    let mut fts_ids = HashSet::with_capacity(records.len());
    for row in rows {
        let clip_id = row?;
        row_count += 1;
        fts_ids.insert(clip_id);
    }
    if row_count != records.len() || fts_ids.len() != records.len() {
        return Ok(Some(false));
    }
    Ok(Some(
        records.iter().all(|record| fts_ids.contains(&record.id)),
    ))
}

/// 从 SQLite 主存储读取出的完整历史快照
///
/// 同时携带结构版本，供启动阶段决定是否需要一次性升级搜索索引
///
/// @author LumaClip Contributors
/// @since 2026-12-24
struct SqliteState {
    /// 历史条目
    records: Vec<ClipRecord>,
    /// 条目内容表示
    representations: Vec<(i64, ClipboardRepresentations)>,
    /// 来源应用忽略规则
    ignored_source_apps: Vec<String>,
    /// SQLite 结构版本
    schema_version: i64,
    /// FTS5 搜索索引结构是否包含字符签名列且条目集合与历史一致
    fts_index_consistent: bool,
}

/// SQLite 历史读取失败的分类结果
///
/// @author LumaClip Contributors
/// @since 2026-12-24
enum SqliteReadFailure {
    /// 数据库文件损坏或不是 SQLite 数据库
    Corrupt(PortError),
    /// 权限、锁、只读或结构解码导致的读取失败
    Unavailable(PortError),
    /// 数据库包含当前版本无法解析的表示或更高结构版本
    Incompatible(PortError),
}

impl SqliteReadFailure {
    /// 根据底层 SQLite 错误分类读取失败
    ///
    /// @param error SQLite 底层错误
    /// @param context 错误上下文
    /// @return 分类后的读取失败
    fn from_sqlite(error: rusqlite::Error, context: &str) -> Self {
        let corrupt = error.sqlite_error_code().is_some_and(|code| {
            matches!(code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        });
        let port_error = PortError::new("history_read_failed", format!("{context}: {error}"));
        if corrupt {
            Self::Corrupt(port_error)
        } else {
            Self::Unavailable(port_error)
        }
    }

    /// 包装 SQLite 内容解码产生的端口错误
    ///
    /// @param error 历史端口错误
    /// @return 非损坏类别的读取失败
    fn from_port(error: PortError) -> Self {
        Self::Unavailable(error)
    }

    /// 取出包装的稳定端口错误
    ///
    /// @return 历史端口错误
    fn into_port_error(self) -> PortError {
        match self {
            Self::Corrupt(error) | Self::Unavailable(error) | Self::Incompatible(error) => error,
        }
    }
}

/// 以只读方式加载 SQLite 历史状态
///
/// @param path SQLite 历史数据库路径
/// @return 数据库存在时返回加载后的状态，尚未建立历史表时返回 `None`
/// @throws SqliteReadFailure 打开、读取或版本兼容性检查失败时返回
fn read_sqlite_state(path: &Path) -> Result<Option<SqliteState>, SqliteReadFailure> {
    // 读取路径以只读方式打开，既避免只读目录下的历史无法读取，也防止读操作产生写副作用
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "打开 SQLite 历史失败"))?;
    let has_schema_version_table = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_version'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 结构失败"))?;
    let schema_version = if has_schema_version_table {
        connection
            .query_row(
                "SELECT COALESCE(MAX(version), 0) FROM schema_version",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 结构失败"))?
    } else {
        0
    };
    if schema_version > SQLITE_SCHEMA_VERSION {
        return Err(SqliteReadFailure::Incompatible(PortError::new(
            "history_read_failed",
            "SQLite 历史版本高于当前支持范围",
        )));
    }
    let has_clips_table = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'clips'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count > 0)
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 结构失败"))?;
    if !has_clips_table {
        // 结构尚未建立时视为没有 SQLite 主存储，首次写入会由写路径建表
        return Ok(None);
    }
    let mut statement = connection
        .prepare("SELECT id, kind, preview, plain_text, source_process, source_display, created_at_ms, last_used_at_ms, pinned, sensitive FROM clips ORDER BY id")
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 条目失败"))?;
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
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 条目失败"))?;
    let records = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "解析 SQLite 条目失败"))?;
    let mut representations = Vec::new();
    let has_group_column = sqlite_representation_has_group_column(&connection)
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 表示结构失败"))?;
    let query = if has_group_column {
        "SELECT clip_id, ordinal, group_id, kind, mime_type, name, uri, data FROM representations ORDER BY clip_id, ordinal"
    } else {
        "SELECT clip_id, ordinal, NULL, kind, mime_type, name, uri, data FROM representations ORDER BY clip_id, ordinal"
    };
    let mut statement = connection
        .prepare(query)
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 表示失败"))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<Vec<u8>>>(7)?,
            ))
        })
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 表示失败"))?;
    let mut grouped: HashMap<i64, Vec<(ClipboardRepresentation, Option<usize>)>> = HashMap::new();
    for row in rows {
        let (clip_id, _, group_id, kind, mime, name, uri, data) =
            row.map_err(|error| SqliteReadFailure::from_sqlite(error, "解析 SQLite 表示失败"))?;
        let value = match kind.as_str() {
            "plain" => ClipboardRepresentation::PlainText(
                sqlite_utf8(data, "纯文本").map_err(SqliteReadFailure::from_port)?,
            ),
            "html" => ClipboardRepresentation::Html(
                sqlite_utf8(data, "HTML").map_err(SqliteReadFailure::from_port)?,
            ),
            "rich" => ClipboardRepresentation::RichText {
                mime_type: sqlite_required(mime, "富文本 MIME")
                    .map_err(SqliteReadFailure::from_port)?,
                data: sqlite_required(data, "富文本数据").map_err(SqliteReadFailure::from_port)?,
            },
            "image" => ClipboardRepresentation::Image {
                mime_type: sqlite_required(mime, "图片 MIME")
                    .map_err(SqliteReadFailure::from_port)?,
                data: sqlite_required(data, "图片数据").map_err(SqliteReadFailure::from_port)?,
            },
            "file" => ClipboardRepresentation::File {
                name: sqlite_required(name, "文件名").map_err(SqliteReadFailure::from_port)?,
                mime_type: mime,
                uri: sqlite_required(uri, "文件 URI").map_err(SqliteReadFailure::from_port)?,
            },
            "uri" => ClipboardRepresentation::Uri {
                uri: sqlite_required(uri, "URI").map_err(SqliteReadFailure::from_port)?,
            },
            _ => {
                return Err(SqliteReadFailure::Incompatible(PortError::new(
                    "history_read_failed",
                    "SQLite 历史包含不支持的表示类型",
                )));
            }
        };
        let group_id = group_id.and_then(|value| usize::try_from(value).ok());
        grouped.entry(clip_id).or_default().push((value, group_id));
    }
    for (id, entries) in grouped {
        let has_group_metadata = entries.iter().any(|(_, group)| group.is_some());
        let missing_group_metadata = entries.iter().any(|(_, group)| group.is_none());
        let representations_value = if has_group_metadata && !missing_group_metadata {
            let mut values = Vec::with_capacity(entries.len());
            let mut group_ids = Vec::with_capacity(entries.len());
            for (value, group_id) in entries {
                values.push(value);
                group_ids.push(group_id.unwrap_or_default());
            }
            ClipboardRepresentations::from_group_ids(values, group_ids)
        } else {
            // 旧数据库缺少分组元数据时按旧写回启发式重建可预测的兼容分组
            ClipboardRepresentations::new(entries.into_iter().map(|(value, _)| value))
        };
        representations.push((id, representations_value));
    }
    let ignored = connection
        .prepare("SELECT process_name FROM ignored_source_apps ORDER BY process_name")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get(0))
                .and_then(|rows| rows.collect())
        })
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 忽略规则失败"))?;
    let fts_columns = sqlite_fts_columns(&connection)
        .map_err(|error| SqliteReadFailure::from_sqlite(error, "读取 SQLite 搜索索引结构失败"))?;
    let fts_schema_ready = fts_columns.iter().any(|column| column == "searchable")
        && fts_columns.iter().any(|column| column == "char_signature");
    let fts_index_consistent = if fts_schema_ready {
        sqlite_fts_ids_match_records(&connection, &records)
            .map_err(|error| SqliteReadFailure::from_sqlite(error, "校验 SQLite 搜索索引失败"))?
    } else {
        false
    };
    Ok(Some(SqliteState {
        records,
        representations,
        ignored_source_apps: ignored,
        schema_version,
        fts_index_consistent,
    }))
}

/// 将 SQLite 写入错误转换为稳定的历史端口错误
///
/// @param context 不含敏感内容的固定错误上下文
/// @param error SQLite 底层错误
/// @return 统一的 SQLite 写入失败错误
fn sqlite_write_error(context: &str, error: rusqlite::Error) -> PortError {
    PortError::new("history_write_failed", format!("{context}: {error}"))
}

/// 在事务中移除单条历史及其关联表示和搜索索引
///
/// 删除语句均按条目标识限定范围，不触碰其他历史条目
///
/// @param transaction 当前 SQLite 写事务
/// @param clip_id 待删除条目标识
/// @return 删除成功时返回 `Ok(())`
/// @throws PortError SQLite 删除失败时返回
fn delete_sqlite_clip_rows(
    transaction: &rusqlite::Transaction<'_>,
    clip_id: i64,
) -> Result<(), PortError> {
    let deleted_clips = transaction
        .execute("DELETE FROM clips WHERE id = ?1", [clip_id])
        .map_err(|error| sqlite_write_error("删除 SQLite 条目失败", error))?;
    transaction
        .execute("DELETE FROM representations WHERE clip_id = ?1", [clip_id])
        .map_err(|error| sqlite_write_error("删除 SQLite 表示失败", error))?;
    let deleted_fts = transaction
        .execute("DELETE FROM clips_fts WHERE rowid = ?1", [clip_id])
        .map_err(|error| sqlite_write_error("删除 SQLite 搜索索引失败", error))?;
    // 兼容旧索引行未将 rowid 对齐 clip_id 的情况，仅在实际删除到条目时回退扫描
    if deleted_clips > 0 && deleted_fts == 0 {
        transaction
            .execute(
                "DELETE FROM clips_fts WHERE CAST(clip_id AS INTEGER) = ?1",
                [clip_id],
            )
            .map_err(|error| sqlite_write_error("删除 SQLite 搜索索引失败", error))?;
    }
    Ok(())
}

/// 在事务中插入单条历史及其内容表示和搜索索引
///
/// @param transaction 当前 SQLite 写事务
/// @param record 待写入历史条目
/// @param representations 条目内容表示，缺失时仅写入条目元数据和搜索字段
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError SQLite 写入失败时返回
fn insert_sqlite_clip_rows(
    transaction: &rusqlite::Transaction<'_>,
    record: &ClipRecord,
    representations: Option<&ClipboardRepresentations>,
) -> Result<(), PortError> {
    transaction
        .execute(
            "INSERT INTO clips(id,kind,preview,plain_text,source_process,source_display,created_at_ms,last_used_at_ms,pinned,sensitive) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                record.id,
                encode_clip_kind(record.kind),
                record.preview,
                record.plain_text,
                record
                    .source_app
                    .as_ref()
                    .map(|source| source.process_name.clone()),
                record
                    .source_app
                    .as_ref()
                    .and_then(|source| source.display_name.clone()),
                record.created_at_ms,
                record.last_used_at_ms,
                i64::from(record.pinned),
                encode_sensitive_state(record.sensitive)
            ],
        )
        .map_err(|error| sqlite_write_error("写入 SQLite 条目失败", error))?;
    if let Some(values) = representations {
        for (ordinal, value) in values.iter().enumerate() {
            let (kind, mime, name, uri, data) = sqlite_representation(value);
            let group_id = values
                .is_explicit_grouping()
                .then(|| values.group_id_at(ordinal).map(|group| group as i64))
                .flatten();
            transaction
                .execute(
                    "INSERT INTO representations(clip_id,ordinal,group_id,kind,mime_type,name,uri,data) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![
                        record.id,
                        ordinal as i64,
                        group_id,
                        kind,
                        mime,
                        name,
                        uri,
                        data
                    ],
                )
                .map_err(|error| sqlite_write_error("写入 SQLite 表示失败", error))?;
        }
    }
    insert_sqlite_fts_row(transaction, record, representations)?;
    Ok(())
}

/// 在事务中写入单条历史及其表示对应的 FTS5 搜索索引行
///
/// @param transaction 当前 SQLite 写事务
/// @param record 待写入的历史条目
/// @param representations 条目内容表示，缺失时仅使用条目自身字段
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError SQLite 写入失败时返回
fn insert_sqlite_fts_row(
    transaction: &rusqlite::Transaction<'_>,
    record: &ClipRecord,
    representations: Option<&ClipboardRepresentations>,
) -> Result<(), PortError> {
    let fields = searchable_fields_with_representations(record, representations);
    let searchable = join_search_fields(&fields);
    let char_signature = search_character_signature(&fields);
    transaction
        .execute(
            "INSERT INTO clips_fts(rowid, clip_id, searchable, char_signature) VALUES (?1, ?1, ?2, ?3)",
            params![record.id, searchable, char_signature],
        )
        .map_err(|error| sqlite_write_error("写入 SQLite 搜索索引失败", error))?;
    Ok(())
}

/// 在事务中按内存快照重建全部 SQLite 历史镜像
///
/// 仅用于首次迁移、损坏恢复初始化或测试注入，先清空旧表再逐条写入完整快照
///
/// @param transaction 当前 SQLite 写事务
/// @param records 完整历史快照
/// @param representations 条目标识到内容表示的映射
/// @param ignored_source_apps 完整忽略规则快照
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError SQLite 查询或写入失败时返回
fn replace_all_sqlite(
    transaction: &rusqlite::Transaction<'_>,
    records: &[ClipRecord],
    representations: &HashMap<i64, ClipboardRepresentations>,
    ignored_source_apps: &[String],
) -> Result<(), PortError> {
    transaction
        .execute("DELETE FROM clips_fts", [])
        .map_err(|error| sqlite_write_error("清理 SQLite 搜索索引失败", error))?;
    transaction
        .execute("DELETE FROM representations", [])
        .map_err(|error| sqlite_write_error("清理 SQLite 表示失败", error))?;
    transaction
        .execute("DELETE FROM clips", [])
        .map_err(|error| sqlite_write_error("清理 SQLite 条目失败", error))?;
    for record in records {
        insert_sqlite_clip_rows(transaction, record, representations.get(&record.id))?;
    }
    reconcile_ignored_source_apps(transaction, ignored_source_apps)
}

/// 在事务中按差异同步来源应用忽略规则
///
/// 只删除已取消的规则并插入新增规则，避免每次变更重写整张规则表
///
/// @param transaction 当前 SQLite 写事务
/// @param desired 当前应保留的全部忽略规则
/// @return 同步成功时返回 `Ok(())`
/// @throws PortError SQLite 查询或写入失败时返回
fn reconcile_ignored_source_apps(
    transaction: &rusqlite::Transaction<'_>,
    desired: &[String],
) -> Result<(), PortError> {
    let existing = {
        let mut statement = transaction
            .prepare("SELECT process_name FROM ignored_source_apps")
            .map_err(|error| sqlite_write_error("读取 SQLite 忽略规则失败", error))?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| sqlite_write_error("读取 SQLite 忽略规则失败", error))?;
        rows.collect::<Result<HashSet<_>, _>>()
            .map_err(|error| sqlite_write_error("解析 SQLite 忽略规则失败", error))?
    };
    let desired_names = desired.iter().map(String::as_str).collect::<HashSet<_>>();
    for name in &existing {
        if !desired_names.contains(name.as_str()) {
            transaction
                .execute(
                    "DELETE FROM ignored_source_apps WHERE process_name = ?1",
                    [name],
                )
                .map_err(|error| sqlite_write_error("删除 SQLite 忽略规则失败", error))?;
        }
    }
    for name in desired {
        if !existing.contains(name) {
            transaction
                .execute("INSERT INTO ignored_source_apps VALUES (?1)", [name])
                .map_err(|error| sqlite_write_error("写入 SQLite 忽略规则失败", error))?;
        }
    }
    Ok(())
}

/// 在事务中统一更新 SQLite 结构版本
///
/// @param transaction 当前 SQLite 写事务
/// @param version 当前代码使用的结构版本
/// @return 写入成功时返回 `Ok(())`
/// @throws PortError SQLite 更新或插入失败时返回
fn set_sqlite_schema_version(
    transaction: &rusqlite::Transaction<'_>,
    version: i64,
) -> Result<(), PortError> {
    let updated = transaction
        .execute("UPDATE schema_version SET version = ?1", [version])
        .map_err(|error| sqlite_write_error("更新 SQLite schema 版本失败", error))?;
    if updated == 0 {
        transaction
            .execute("INSERT INTO schema_version(version) VALUES (?1)", [version])
            .map_err(|error| sqlite_write_error("写入 SQLite schema 版本失败", error))?;
    }
    Ok(())
}

/// 在事务中从内存快照重建 SQLite 搜索索引
///
/// 仅用于结构升级，确保旧版本数据库的全部条目都拥有与当前内容一致的 FTS 行
///
/// @param transaction 当前 SQLite 写事务
/// @param records 完整历史条目
/// @param representations 条目标识到内容表示的映射
/// @return 重建成功时返回 `Ok(())`
/// @throws PortError SQLite 查询、删除或写入失败时返回
fn rebuild_sqlite_fts(
    transaction: &rusqlite::Transaction<'_>,
    records: &[ClipRecord],
    representations: &HashMap<i64, ClipboardRepresentations>,
) -> Result<(), PortError> {
    transaction
        .execute("DELETE FROM clips_fts", [])
        .map_err(|error| sqlite_write_error("清理 SQLite 搜索索引失败", error))?;
    for record in records {
        insert_sqlite_fts_row(transaction, record, representations.get(&record.id))?;
    }
    Ok(())
}

/// 解码 SQLite 存储的剪贴板类型
///
/// @param value SQLite 中的类型整数
/// @return 对应的剪贴板类型
/// @throws rusqlite::Error 类型值未知时返回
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
/// 读取 SQLite 必填字段
///
/// @param value 从 SQLite 读取的可选值
/// @param field 字段名称
/// @return 字段存在时的实际值
/// @throws PortError 字段缺失时返回
fn sqlite_required<T>(value: Option<T>, field: &str) -> Result<T, PortError> {
    value.ok_or_else(|| PortError::new("history_decode_failed", format!("SQLite 表示缺少 {field}")))
}
/// 将 SQLite 字节字段解码为 UTF-8 文本
///
/// @param value 从 SQLite 读取的可选字节
/// @param field 字段名称
/// @return 解码后的 UTF-8 文本
/// @throws PortError 字段缺失或字节不是有效 UTF-8 时返回
fn sqlite_utf8(value: Option<Vec<u8>>, field: &str) -> Result<String, PortError> {
    let bytes = sqlite_required(value, field)?;
    String::from_utf8(bytes).map_err(|error| {
        PortError::new(
            "history_decode_failed",
            format!("SQLite {field}不是 UTF-8: {error}"),
        )
    })
}
/// 解码 SQLite 存储的敏感状态
///
/// @param value SQLite 中的敏感状态整数
/// @return 对应的敏感状态
/// @throws rusqlite::Error 敏感状态值未知时返回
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
/// 将剪贴板类型编码为 SQLite 整数
///
/// @param value 剪贴板类型
/// @return SQLite 使用的类型整数
fn encode_clip_kind(value: ClipKind) -> i64 {
    match value {
        ClipKind::Text => 0,
        ClipKind::Html => 1,
        ClipKind::Image => 2,
        ClipKind::FileUri => 3,
    }
}
/// 将敏感状态编码为 SQLite 整数
///
/// @param value 敏感状态
/// @return SQLite 使用的敏感状态整数
fn encode_sensitive_state(value: SensitiveState) -> i64 {
    match value {
        SensitiveState::Normal => 0,
        SensitiveState::Excluded => 1,
        SensitiveState::PendingReview => 2,
    }
}

/// SQLite 表示表中一行内容表示的字段元组
///
/// 依次保存表示类型、MIME 类型、文件名、URI 和原始字节
///
/// @author LumaClip Contributors
/// @since 2026-12-28
type SqliteRepresentation = (
    &'static str,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Vec<u8>>,
);

/// 将内容表示转换为 SQLite 字段元组
///
/// @param value 待持久化的内容表示
/// @return 可直接写入 SQLite 的字段元组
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

/// 返回单个内容表示在规范排序中的类型次序
///
/// @param value 待排序的内容表示
/// @return 该表示类型在规范排序中的次序
fn representation_order_rank(value: &ClipboardRepresentation) -> u8 {
    match value {
        ClipboardRepresentation::PlainText(_) => 0,
        ClipboardRepresentation::Html(_) => 1,
        ClipboardRepresentation::RichText { .. } => 2,
        ClipboardRepresentation::Image { .. } => 3,
        ClipboardRepresentation::File { .. } => 4,
        ClipboardRepresentation::Uri { .. } => 5,
    }
}

/// 按确定的总序比较两个内容表示
///
/// 规范排序用于让摘要与等价性比较都忽略表示顺序和重复项
///
/// @param left 左侧内容表示
/// @param right 右侧内容表示
/// @return 两个表示的排序结果
fn compare_representations(
    left: &ClipboardRepresentation,
    right: &ClipboardRepresentation,
) -> Ordering {
    let rank = representation_order_rank(left).cmp(&representation_order_rank(right));
    if rank != Ordering::Equal {
        return rank;
    }
    match (left, right) {
        (
            ClipboardRepresentation::PlainText(left_text),
            ClipboardRepresentation::PlainText(right_text),
        ) => left_text.cmp(right_text),
        (ClipboardRepresentation::Html(left_html), ClipboardRepresentation::Html(right_html)) => {
            left_html.cmp(right_html)
        }
        (
            ClipboardRepresentation::RichText {
                mime_type: left_mime,
                data: left_data,
            },
            ClipboardRepresentation::RichText {
                mime_type: right_mime,
                data: right_data,
            },
        )
        | (
            ClipboardRepresentation::Image {
                mime_type: left_mime,
                data: left_data,
            },
            ClipboardRepresentation::Image {
                mime_type: right_mime,
                data: right_data,
            },
        ) => left_mime
            .cmp(right_mime)
            .then_with(|| left_data.cmp(right_data)),
        (
            ClipboardRepresentation::File {
                name: left_name,
                mime_type: left_mime,
                uri: left_uri,
            },
            ClipboardRepresentation::File {
                name: right_name,
                mime_type: right_mime,
                uri: right_uri,
            },
        ) => left_name
            .cmp(right_name)
            .then_with(|| left_mime.cmp(right_mime))
            .then_with(|| left_uri.cmp(right_uri)),
        (
            ClipboardRepresentation::Uri { uri: left_uri },
            ClipboardRepresentation::Uri { uri: right_uri },
        ) => left_uri.cmp(right_uri),
        _ => Ordering::Equal,
    }
}

/// 按确定的总序比较两个规范分组
///
/// @param left 左侧规范分组
/// @param right 右侧规范分组
/// @return 两个分组的排序结果
fn compare_representation_groups(
    left: &[&ClipboardRepresentation],
    right: &[&ClipboardRepresentation],
) -> Ordering {
    for (left_value, right_value) in left.iter().zip(right.iter()) {
        let ordering = compare_representations(left_value, right_value);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left.len().cmp(&right.len())
}

/// 将表示集合规范化为与输入顺序无关的分组
///
/// 显式多 item 分组保留 item 边界；扁平或单组集合按无序集合处理
/// 每组内排序并去除重复项，再对整组排序并去除重复组
///
/// @param representations 待规范化的内容表示集合
/// @return 去重并按确定顺序排列的分组列表
fn canonical_representation_groups(
    representations: &ClipboardRepresentations,
) -> Vec<Vec<&ClipboardRepresentation>> {
    let mut groups = if representations.is_explicit_grouping() && representations.group_count() > 1
    {
        representations.groups()
    } else {
        vec![representations.as_slice().iter().collect()]
    };
    for group in &mut groups {
        group.sort_unstable_by(|left, right| compare_representations(left, right));
        group.dedup();
    }
    groups.retain(|group| !group.is_empty());
    groups.sort_unstable_by(|left, right| compare_representation_groups(left, right));
    groups.dedup();
    groups
}

/// 将单个内容表示喂入摘要器
///
/// @param hasher 目标摘要器
/// @param value 待写入摘要的内容表示
fn feed_representation_digest(
    hasher: &mut RepresentationDigestHasher,
    value: &ClipboardRepresentation,
) {
    match value {
        ClipboardRepresentation::PlainText(text) => {
            hasher.write_byte(1);
            hasher.write_length_prefixed(text.as_bytes());
        }
        ClipboardRepresentation::Html(html) => {
            hasher.write_byte(2);
            hasher.write_length_prefixed(html.as_bytes());
        }
        ClipboardRepresentation::RichText { mime_type, data } => {
            hasher.write_byte(3);
            hasher.write_length_prefixed(mime_type.as_bytes());
            hasher.write_length_prefixed(data);
        }
        ClipboardRepresentation::Image { mime_type, data } => {
            hasher.write_byte(4);
            hasher.write_length_prefixed(mime_type.as_bytes());
            hasher.write_length_prefixed(data);
        }
        ClipboardRepresentation::File {
            name,
            mime_type,
            uri,
        } => {
            hasher.write_byte(5);
            hasher.write_length_prefixed(name.as_bytes());
            match mime_type {
                Some(mime_type) => {
                    hasher.write_byte(1);
                    hasher.write_length_prefixed(mime_type.as_bytes());
                }
                None => hasher.write_byte(0),
            }
            hasher.write_length_prefixed(uri.as_bytes());
        }
        ClipboardRepresentation::Uri { uri } => {
            hasher.write_byte(6);
            hasher.write_length_prefixed(uri.as_bytes());
        }
    }
}

/// 计算内容表示集合的固定大小去重摘要
///
/// 摘要流式处理原始字节，不再为图片或大文本分配十六进制身份字符串；
/// 去重命中时必须再通过 `representations_equivalent` 做无碰撞验证
///
/// @param representations 待计算摘要的内容表示集合
/// @return 固定大小的内容去重摘要
pub(crate) fn representations_digest(
    representations: &ClipboardRepresentations,
) -> RepresentationDigest {
    let groups = canonical_representation_groups(representations);
    let mut hasher = RepresentationDigestHasher::new(DIGEST_DOMAIN_REPRESENTATIONS);
    hasher.write_u64(groups.len() as u64);
    for group in groups {
        hasher.write_u64(group.len() as u64);
        for value in group {
            feed_representation_digest(&mut hasher, value);
        }
    }
    hasher.finish()
}

/// 判断两个表示集合是否在语义上等价
///
/// 该比较不依赖摘要，用于摘要命中后的精确碰撞校验
///
/// @param left 左侧内容表示集合
/// @param right 右侧内容表示集合
/// @return 两个表示集合语义等价时返回 `true`
pub(crate) fn representations_equivalent(
    left: &ClipboardRepresentations,
    right: &ClipboardRepresentations,
) -> bool {
    canonical_representation_groups(left) == canonical_representation_groups(right)
}

/// 读取条目用于身份计算的内容表示
///
/// 旧数据没有独立表示记录时回退到纯文本字段
///
/// @param record 历史条目
/// @param representations 按条目标识索引的表示集合
/// @return 存在表示记录或纯文本时返回对应表示集合
fn stored_representations_for_identity(
    record: &ClipRecord,
    representations: &HashMap<i64, ClipboardRepresentations>,
) -> Option<ClipboardRepresentations> {
    representations.get(&record.id).cloned().or_else(|| {
        record
            .plain_text
            .as_ref()
            .map(|text| ClipboardRepresentations::from_plain_text(text.clone()))
    })
}

/// 生成全部表示集合的稳定身份
///
/// 携带显式多 item 分组时身份包含每个 item 的组合语义，分组之间及组内表示顺序无关；
/// 旧式扁平构造保持历史的无序集合身份，避免破坏旧数据与旧构造方式
///
/// @param representations 内容表示集合
/// @return 与顺序无关的身份字符串
pub(crate) fn representations_identity(representations: &ClipboardRepresentations) -> String {
    let member_identity = |value: &ClipboardRepresentation| match value {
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
    };
    if !representations.is_explicit_grouping() || representations.group_count() <= 1 {
        let mut values = representations
            .as_slice()
            .iter()
            .map(&member_identity)
            .collect::<Vec<_>>();
        values.sort_unstable();
        values.dedup();
        return values.join("\u{1f}");
    }
    let mut groups = representations
        .groups()
        .into_iter()
        .map(|group| {
            let mut members = group.into_iter().map(member_identity).collect::<Vec<_>>();
            members.sort_unstable();
            members.dedup();
            members.join("\u{1e}")
        })
        .collect::<Vec<_>>();
    groups.sort_unstable();
    groups.dedup();
    format!("groups:{}", groups.join("\u{1f}"))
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
#[cfg(test)]
fn encode_representations(representations: &ClipboardRepresentations) -> String {
    representations
        .as_slice()
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let encoded = match value {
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
            };
            if representations.is_explicit_grouping() {
                let group = representations.group_id_at(index).unwrap_or_default();
                format!("@{group},{encoded}")
            } else {
                encoded
            }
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
    let mut group_ids = Vec::new();
    let mut has_group_metadata = false;
    let mut missing_group_metadata = false;
    for item in value.split(';').filter(|item| !item.is_empty()) {
        let mut fields = item.split(',').collect::<Vec<_>>();
        let group_id = if fields.first().is_some_and(|field| field.starts_with('@')) {
            let parsed = fields[0][1..].parse::<usize>().map_err(|error| {
                PortError::new(
                    "history_decode_failed",
                    format!("表示分组编号无效: {error}"),
                )
            })?;
            fields.remove(0);
            has_group_metadata = true;
            Some(parsed)
        } else {
            missing_group_metadata = true;
            None
        };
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
        group_ids.push(group_id);
    }
    if has_group_metadata && !missing_group_metadata {
        let group_ids = group_ids.into_iter().flatten().collect::<Vec<_>>();
        Ok(ClipboardRepresentations::from_group_ids(values, group_ids))
    } else if !has_group_metadata {
        Ok(ClipboardRepresentations::new(values))
    } else {
        Err(PortError::new(
            "history_decode_failed",
            "表示编码混合了带分组与不带分组的条目",
        ))
    }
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
        .map(|line| hex_decode(line).map(|value| normalize_source_app_name(&value)))
        .collect()
}

/// 返回条目的最近活动时间
///
/// @param record 历史条目
/// @return 最近使用时间或最近复制时间
pub(crate) fn activity_time(record: &ClipRecord) -> i64 {
    record
        .last_used_at_ms
        .unwrap_or(record.created_at_ms)
        .max(record.created_at_ms)
}

/// 组合历史条目中可用于搜索的字段
///
/// @param record 历史条目
/// @return 包含正文、URL、文件名和来源应用的搜索字段
fn searchable_fields(record: &ClipRecord) -> Vec<Cow<'_, str>> {
    let mut fields = Vec::new();
    push_unique_search_field(&mut fields, Cow::Borrowed(record.preview.as_str()));
    if let Some(text) = &record.plain_text {
        push_unique_search_field(&mut fields, Cow::Borrowed(text.as_str()));
    }
    if let Some(source) = &record.source_app {
        push_unique_search_field(&mut fields, Cow::Borrowed(source.process_name.as_str()));
        if let Some(display_name) = &source.display_name {
            push_unique_search_field(&mut fields, Cow::Borrowed(display_name.as_str()));
        }
    }
    append_file_name_fields(&mut fields);
    fields
}

/// 向搜索字段列表追加不重复的借用或拥有字段
///
/// @param fields 搜索字段列表
/// @param value 待追加字段
fn push_unique_search_field<'a>(fields: &mut Vec<Cow<'a, str>>, value: Cow<'a, str>) {
    if !fields
        .iter()
        .any(|existing| existing.as_ref() == value.as_ref())
    {
        fields.push(value);
    }
}

/// 组合历史条目及其全部内容表示的搜索字段
///
/// @param record 历史条目
/// @param representations 条目持久化的内容表示
/// @return 包含正文、文件名、URI、来源应用和表示内容的搜索字段
fn searchable_fields_with_representations<'a>(
    record: &'a ClipRecord,
    representations: Option<&'a ClipboardRepresentations>,
) -> Vec<Cow<'a, str>> {
    let mut fields = searchable_fields(record);
    let mut representation_fields = Vec::new();
    if let Some(representations) = representations {
        for representation in representations.iter() {
            match representation {
                ClipboardRepresentation::PlainText(value) => push_unique_search_field(
                    &mut representation_fields,
                    Cow::Borrowed(value.as_str()),
                ),
                ClipboardRepresentation::Html(value) => {
                    let sanitized = super::sanitize_rich_text(value);
                    if !sanitized.is_empty() {
                        push_unique_search_field(&mut representation_fields, Cow::Owned(sanitized));
                    }
                }
                ClipboardRepresentation::RichText { mime_type, data } => {
                    if let Some(value) = super::rich_text_visible_text(mime_type, data)
                        .filter(|text| !text.is_empty())
                    {
                        push_unique_search_field(&mut representation_fields, Cow::Owned(value));
                    }
                }
                ClipboardRepresentation::File {
                    name,
                    mime_type,
                    uri,
                } => {
                    push_unique_search_field(
                        &mut representation_fields,
                        Cow::Borrowed(name.as_str()),
                    );
                    if let Some(mime_type) = mime_type {
                        push_unique_search_field(
                            &mut representation_fields,
                            Cow::Borrowed(mime_type.as_str()),
                        );
                    }
                    push_unique_search_field(
                        &mut representation_fields,
                        Cow::Borrowed(uri.as_str()),
                    );
                }
                ClipboardRepresentation::Uri { uri } => {
                    push_unique_search_field(
                        &mut representation_fields,
                        Cow::Borrowed(uri.as_str()),
                    );
                }
                ClipboardRepresentation::Image { .. } => {}
            }
        }
    }
    append_file_name_fields(&mut representation_fields);
    for field in representation_fields {
        push_unique_search_field(&mut fields, field);
    }
    fields
}

/// 为搜索字段补充路径和 URI 的文件名
///
/// @param fields 待补充的搜索字段
fn append_file_name_fields<'a>(fields: &mut Vec<Cow<'a, str>>) {
    let existing_len = fields.len();
    for index in 0..existing_len {
        if let Some(file_name) = file_name_from_value(fields[index].as_ref()) {
            fields.push(Cow::Owned(file_name));
        }
    }
}

/// 使用单个空格拼接搜索字段
///
/// @param fields 搜索字段列表
/// @return 拼接后的搜索文本
fn join_search_fields(fields: &[Cow<'_, str>]) -> String {
    let capacity = fields
        .iter()
        .map(|field| field.len())
        .sum::<usize>()
        .saturating_add(fields.len().saturating_sub(1));
    let mut joined = String::with_capacity(capacity);
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            joined.push(' ');
        }
        joined.push_str(field.as_ref());
    }
    joined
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

/// 将单个 Unicode 标量编码为 FTS5 可安全查询的字符标记
///
/// @param value 待编码字符
/// @return 由字母与十六进制数字组成的唯一标记
fn search_char_token(value: char) -> String {
    format!("c{:x}", u32::from(value))
}

/// 从规范化前的搜索字段生成字符签名
///
/// 签名覆盖字段经小写转换后出现的全部非空白字符，作为精确、前缀、单词、子串与子序列命中的必要条件
///
/// @param fields 条目的原始搜索字段
/// @return 以空格分隔且排序稳定的字符标记
fn search_character_signature(fields: &[Cow<'_, str>]) -> String {
    let mut characters = HashSet::new();
    for field in fields {
        for value in field.chars() {
            for lower in value.to_lowercase() {
                if !lower.is_whitespace() {
                    characters.insert(lower);
                }
            }
        }
    }
    let mut tokens = characters
        .into_iter()
        .map(search_char_token)
        .collect::<Vec<_>>();
    tokens.sort_unstable();
    tokens.join(" ")
}

/// 从已规范化的查询词生成 FTS5 字符签名查询表达式
///
/// @param tokens 已规范化的非空查询词
/// @return 限定在字符签名列上的 AND 查询表达式
fn search_query_signature(tokens: &[String]) -> String {
    let mut characters = HashSet::new();
    for token in tokens {
        for value in token.chars() {
            if !value.is_whitespace() {
                characters.insert(value);
            }
        }
    }
    let mut encoded = characters
        .into_iter()
        .map(search_char_token)
        .collect::<Vec<_>>();
    encoded.sort_unstable();
    format!("char_signature : ({})", encoded.join(" AND "))
}

/// 构造不泄露路径与用户正文的搜索索引错误
///
/// @return 稳定的历史搜索失败端口错误
fn search_index_unavailable_error() -> PortError {
    PortError::new("history_search_failed", "历史搜索索引不可用")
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
    let fields = searchable_fields_with_representations(record, representations);
    let mut total = 0;
    for token in tokens {
        let best = fields
            .iter()
            .filter_map(|field| normalized_field_score(field.as_ref(), token))
            .max()?;
        total += best;
    }
    Some(total)
}

/// 在不分配规范化文本的前提下计算字段对搜索词的匹配分数
///
/// 查询词已经过小写和空白切分，因此可直接在流式小写字符上保持与规范化字段一致的匹配顺序
///
/// @param field 原始搜索字段
/// @param token 已规范化的非空查询词
/// @return 匹配时返回相关性分数，否则返回 `None`
fn normalized_field_score(field: &str, token: &str) -> Option<i32> {
    if token.is_empty() {
        return Some(if field.chars().all(char::is_whitespace) {
            1_000
        } else {
            850
        });
    }
    let token_chars = token.chars().collect::<Vec<_>>();
    let token_len = token_chars.len();
    let mut prefix_table = vec![0usize; token_len];
    let mut matched = 0usize;
    for index in 1..token_len {
        while matched > 0 && token_chars[index] != token_chars[matched] {
            matched = prefix_table[matched - 1];
        }
        if token_chars[index] == token_chars[matched] {
            matched += 1;
        }
        prefix_table[index] = matched;
    }

    let mut exact_started = false;
    let mut exact_valid = true;
    let mut exact_matched = 0usize;
    let mut saw_internal_whitespace = false;
    let mut prefix_matched = 0usize;
    let mut prefix_valid = true;
    let mut word_matched = 0usize;
    let mut word_valid = true;
    let mut word_match = false;
    let mut contains_state = 0usize;
    let mut contains_match = false;
    let mut subsequence_state = 0usize;

    for lowered in field.chars().flat_map(char::to_lowercase) {
        let is_whitespace = lowered.is_whitespace();
        if is_whitespace {
            if exact_started {
                saw_internal_whitespace = true;
            }
        } else {
            if !exact_started {
                exact_started = true;
            } else if saw_internal_whitespace {
                exact_valid = false;
            }
            if exact_valid && exact_matched < token_len && lowered == token_chars[exact_matched] {
                exact_matched += 1;
            } else {
                exact_valid = false;
            }
        }

        if prefix_valid && prefix_matched < token_len {
            if is_whitespace {
                if prefix_matched > 0 {
                    prefix_valid = false;
                }
            } else if lowered == token_chars[prefix_matched] {
                prefix_matched += 1;
            } else {
                prefix_valid = false;
            }
        }

        if is_whitespace {
            if word_valid && word_matched == token_len {
                word_match = true;
            }
            word_matched = 0;
            word_valid = true;
        } else if word_valid && word_matched < token_len && lowered == token_chars[word_matched] {
            word_matched += 1;
        } else {
            word_valid = false;
        }

        if !contains_match {
            while contains_state > 0 && lowered != token_chars[contains_state] {
                contains_state = prefix_table[contains_state - 1];
            }
            if lowered == token_chars[contains_state] {
                contains_state += 1;
                if contains_state == token_len {
                    contains_match = true;
                }
            }
        }

        if subsequence_state < token_len && lowered == token_chars[subsequence_state] {
            subsequence_state += 1;
        }
    }
    if word_valid && word_matched == token_len {
        word_match = true;
    }

    let exact = exact_started && exact_valid && exact_matched == token_len;
    if exact {
        Some(1_000)
    } else if prefix_valid && prefix_matched == token_len {
        Some(850)
    } else if word_match {
        Some(800)
    } else if contains_match {
        Some(600)
    } else if subsequence_state == token_len {
        Some(200 - token_len.min(100) as i32)
    } else {
        None
    }
}

/// 计算一个已规范化字段对搜索词的轻量匹配分数
///
/// @param field 已规范化的字段
/// @param token 已规范化的搜索词
/// @return 匹配时返回分数，否则返回 `None`
#[cfg(test)]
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
#[cfg(test)]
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
    activity_time(right)
        .cmp(&activity_time(left))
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
#[cfg(test)]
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
    let content = String::from_utf8(bytes.to_vec())
        .map_err(|_| PortError::new("history_decode_failed", "历史文件不是有效 UTF-8"))?;
    content
        .lines()
        .enumerate()
        .map(|(line_number, line)| {
            decode_record(line).map_err(|error| {
                PortError::new(
                    "history_decode_failed",
                    format!("历史文件第 {} 行无效（{}）", line_number + 1, error.code),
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
    let mut encoded = String::with_capacity(value.len().saturating_mul(2));
    for &byte in value {
        encoded.push(HEX_LOWER_DIGITS[(byte >> 4) as usize] as char);
        encoded.push(HEX_LOWER_DIGITS[(byte & 0x0f) as usize] as char);
    }
    encoded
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
    use clipboard_domain::{fixtures::generate_records, PinnedFilter, SourceApp};
    use std::path::{Path, PathBuf};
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

    /// 返回历史文件对应的伴随路径
    ///
    /// @param path 历史文件路径
    /// @param suffix 追加到文件名后的后缀
    /// @return 伴随文件路径
    fn companion_path(path: &Path, suffix: &str) -> PathBuf {
        let mut companion = path.as_os_str().to_os_string();
        companion.push(suffix);
        PathBuf::from(companion)
    }

    /// 移除可能为文件或目录的测试路径
    ///
    /// @param path 待移除路径
    fn remove_path_if_present(path: &Path) {
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        } else {
            let _ = std::fs::remove_file(path);
        }
    }

    /// 清理测试历史及其全部伴随文件与目录
    ///
    /// @param path 历史文件路径
    fn cleanup_test_history(path: &Path) {
        cleanup_history_files(path);
        cleanup_history_files(&path.with_extension("recovery"));
    }

    /// 清理单个历史基名对应的全部伴随文件与目录
    ///
    /// @param path 历史文件路径
    fn cleanup_history_files(path: &Path) {
        for suffix in [
            "",
            ".representations",
            ".ignored-sources",
            ".sqlite",
            ".sqlite-wal",
            ".sqlite-shm",
        ] {
            remove_path_if_present(&companion_path(path, suffix));
        }
    }

    /// 读取可选文件内容，用于比对失败操作前后的镜像
    ///
    /// @param path 文件路径
    /// @return 文件存在时返回字节内容，不存在时返回 `None`
    fn read_optional_file(path: &Path) -> Option<Vec<u8>> {
        match std::fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("读取测试文件失败: {error}"),
        }
    }

    /// 列出目录中残留的镜像临时文件
    ///
    /// @param dir 待检查目录
    /// @return 残留的镜像临时文件路径列表
    /// @throws 读取目录失败时 panic
    fn mirror_temporary_entries(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| {
                let path = entry.ok()?.path();
                let name = path.file_name()?.to_string_lossy();
                name.contains(".tmp.").then_some(path)
            })
            .collect()
    }

    /// 让 SQLite 路径变成不可写目录，确定性注入权威提交失败
    ///
    /// @param history_path 历史文件路径
    /// @return 被替换为目录的 SQLite 路径
    fn block_sqlite_storage(history_path: &Path) -> PathBuf {
        let sqlite_path = sqlite_history_path(history_path);
        remove_path_if_present(&sqlite_path);
        let sqlite_wal = companion_path(&sqlite_path, "-wal");
        let sqlite_shm = companion_path(&sqlite_path, "-shm");
        remove_path_if_present(&sqlite_wal);
        remove_path_if_present(&sqlite_shm);
        std::fs::create_dir(&sqlite_path).unwrap();
        sqlite_path
    }

    /// 让内容表示镜像路径变成目录，确定性注入权威提交后的镜像失败
    ///
    /// @param history_path 历史文件路径
    /// @return 被替换为目录的内容表示镜像路径
    fn block_representation_mirror(history_path: &Path) -> PathBuf {
        let path = representations_path(history_path);
        remove_path_if_present(&path);
        std::fs::create_dir(&path).unwrap();
        path
    }

    /// 使用与生产实现一致的全量扫描逻辑计算参考搜索结果
    ///
    /// @param history 历史存储
    /// @param query 搜索条件
    /// @return 参考搜索结果页
    fn reference_search(history: &PersistentHistory, query: &SearchQuery) -> SearchPage {
        let tokens = query
            .text
            .split_whitespace()
            .map(normalize_search_text)
            .filter(|token| !token.is_empty())
            .collect::<Vec<_>>();
        let mut matches = history
            .records
            .iter()
            .filter(|record| query.kind.is_none_or(|kind| record.kind == kind))
            .filter(|record| query.pinned_filter.matches(record.pinned))
            .filter(|record| record.sensitive == SensitiveState::Normal)
            .filter_map(|record| {
                relevance_score(record, history.representations.get(&record.id), &tokens)
                    .map(|score| (score, record.clone()))
            })
            .collect::<Vec<_>>();
        matches.sort_by(|(left_score, left), (right_score, right)| {
            right_score
                .cmp(left_score)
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
        SearchPage {
            items,
            total,
            next_offset,
        }
    }

    /// 断言 SQLite FTS5 索引结构与内存历史的条目集合完全一致
    ///
    /// @param history 历史存储
    /// @throws 索引列缺失或条目标识集合不一致时 panic
    fn assert_fts_index_matches_memory(history: &PersistentHistory) {
        let connection =
            Connection::open_with_flags(&history.sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let columns = sqlite_fts_columns(&connection).unwrap();
        assert!(columns.iter().any(|column| column == "searchable"));
        assert!(columns.iter().any(|column| column == "char_signature"));
        assert!(
            sqlite_fts_ids_match_records(&connection, &history.records).unwrap(),
            "FTS5 索引条目集合必须与内存历史一致"
        );
    }

    /// 使用内存历史重建 SQLite FTS5 索引行
    ///
    /// @param history 历史存储
    /// @throws SQLite 执行失败时 panic
    fn rebuild_fts_from_memory(history: &PersistentHistory) {
        let connection = Connection::open(&history.sqlite_path).unwrap();
        connection.execute("DELETE FROM clips_fts", []).unwrap();
        for record in &history.records {
            let fields = searchable_fields_with_representations(
                record,
                history.representations.get(&record.id),
            );
            let searchable = join_search_fields(&fields);
            let char_signature = search_character_signature(&fields);
            connection
                .execute(
                    "INSERT INTO clips_fts(rowid, clip_id, searchable, char_signature) VALUES (?1, ?1, ?2, ?3)",
                    params![record.id, searchable, char_signature],
                )
                .unwrap();
        }
    }

    /// 断言全部查询结果与参考实现一致且非空查询真实执行了 FTS5 查询
    ///
    /// @param history 历史存储
    /// @param queries 待验证的搜索条件列表
    /// @throws 搜索结果不一致或 FTS5 查询计数异常时 panic
    fn assert_search_matches_reference(history: &mut PersistentHistory, queries: &[SearchQuery]) {
        let before_queries = history.search_fts_query_count();
        let mut non_empty_queries = 0u64;
        for query in queries {
            let expected = reference_search(history, query);
            let actual = history.search(query).unwrap();
            assert_eq!(actual, expected, "搜索结果必须与全量参考实现一致");
            let has_tokens = query
                .text
                .split_whitespace()
                .map(normalize_search_text)
                .any(|token| !token.is_empty());
            if has_tokens {
                non_empty_queries += 1;
                assert!(history.last_search_fts_candidates() <= history.records().len());
                assert!(
                    history.last_search_scored_records() <= history.last_search_fts_candidates()
                );
            }
        }
        assert_eq!(
            history.search_fts_query_count(),
            before_queries + non_empty_queries,
            "每个非空查询都必须真实执行 FTS5 MATCH"
        );
        assert_fts_index_matches_memory(history);
    }

    /// 将 SQLite 搜索索引替换为旧版两列结构并写入指定旧索引行
    ///
    /// @param connection SQLite 连接
    /// @param schema_version 要写入的结构版本
    /// @param searchable_rows 旧索引中的条目标识与可搜索文本
    /// @throws SQLite 执行失败时 panic
    fn replace_with_legacy_fts_table(
        connection: &Connection,
        schema_version: i64,
        searchable_rows: &[(i64, &str)],
    ) {
        connection
            .execute_batch(
                "DROP TABLE clips_fts;
                 CREATE VIRTUAL TABLE clips_fts USING fts5(clip_id UNINDEXED, searchable);",
            )
            .unwrap();
        for (clip_id, searchable) in searchable_rows {
            connection
                .execute(
                    "INSERT INTO clips_fts(clip_id, searchable) VALUES (?1, ?2)",
                    params![clip_id, searchable],
                )
                .unwrap();
        }
        connection
            .execute_batch("DELETE FROM schema_version")
            .unwrap();
        connection
            .execute(
                "INSERT INTO schema_version(version) VALUES (?1)",
                [schema_version],
            )
            .unwrap();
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

    /// 多个同 kind 表示必须原样持久化，同时等价集合仍按无序去重
    #[test]
    fn persistent_history_preserves_multiple_same_kind_representations() {
        let path = test_path();
        let first_png = ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3],
        };
        let second_png = ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![4, 5, 6],
        };
        let first_rtf = ClipboardRepresentation::RichText {
            mime_type: "text/rtf".into(),
            data: br"{\rtf1 first}".to_vec(),
        };
        let second_rtf = ClipboardRepresentation::RichText {
            mime_type: "text/rtf".into(),
            data: br"{\rtf1 second}".to_vec(),
        };
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("回退文本".into()),
            first_png,
            second_png,
            first_rtf,
            second_rtf,
        ]);
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
            let capture = history
                .capture_with_representations(&ClipboardObservation::with_representations(
                    representations.clone(),
                    None,
                    100,
                ))
                .unwrap();
            assert!(matches!(capture, CaptureResult::Added(_)));
        }

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        let restored = reopened.representations(1).unwrap().unwrap();
        assert_eq!(restored, representations);
        assert_eq!(restored.len(), 5);

        let reordered = ClipboardRepresentations::new(
            representations
                .as_slice()
                .iter()
                .rev()
                .cloned()
                .collect::<Vec<_>>(),
        );
        let capture = reopened
            .capture_with_representations(&ClipboardObservation::with_representations(
                reordered, None, 200,
            ))
            .unwrap();
        assert!(matches!(capture, CaptureResult::Updated(_)));
        assert_eq!(reopened.records.len(), 1);

        cleanup_test_history(&path);
    }

    /// SQLite 主存储必须在重启后恢复全部表示、忽略规则和最近使用状态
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

    /// 直接调用历史端口时必须复用应用服务的来源应用规范化语义
    #[test]
    fn direct_history_port_normalizes_and_persists_ignored_source_apps() {
        let path = test_path();
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
            history
                .set_source_app_ignored(
                    "  /Applications/Password Manager.app/Contents/MacOS/Password Manager --private  ",
                    true,
                )
                .unwrap();
            assert_eq!(
                history.ignored_source_apps().unwrap(),
                vec!["password manager"]
            );

            history
                .set_source_app_ignored("PASSWORD MANAGER", true)
                .unwrap();
            assert_eq!(
                history.ignored_source_apps().unwrap(),
                vec!["password manager"]
            );
        }

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(6_000)).unwrap();
        assert_eq!(
            reopened.ignored_source_apps().unwrap(),
            vec!["password manager"]
        );
        reopened
            .set_source_app_ignored(
                "/Applications/Password Manager.app/Contents/MacOS/Password Manager",
                false,
            )
            .unwrap();
        assert!(reopened.ignored_source_apps().unwrap().is_empty());
        drop(reopened);

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(7_000)).unwrap();
        assert!(reopened.ignored_source_apps().unwrap().is_empty());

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
            let _ = std::fs::remove_file(companion);
        }
    }

    /// 旧忽略规则文件在恢复时必须按统一来源应用标识规范化
    #[test]
    fn legacy_ignored_source_sidecar_reuses_application_normalization() {
        let path = test_path();
        let encoded = [
            hex_encode(
                "  /Applications/Password Manager.app/Contents/MacOS/Password Manager --private  ",
            ),
            hex_encode(r"C:\Program Files\Password Manager\PasswordManager.exe --wait"),
        ]
        .join("\n");
        std::fs::write(ignored_source_path(&path), encoded).unwrap();

        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        assert_eq!(
            history.ignored_source_apps().unwrap(),
            vec!["password manager", "passwordmanager.exe"]
        );
        drop(history);

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(6_000)).unwrap();
        assert_eq!(
            reopened.ignored_source_apps().unwrap(),
            vec!["password manager", "passwordmanager.exe"]
        );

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
            let _ = std::fs::remove_file(companion);
        }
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
                kind: None,
                pinned_filter: PinnedFilter::All,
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
                    kind: None,
                    pinned_filter: PinnedFilter::All,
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
                    kind: None,
                    pinned_filter: PinnedFilter::All,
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
        history.replace_records_and_rebuild_index_for_test(generate_records(10_000));
        // 清空重建后预热的会话，使首次计时包含新会话的完整一致性校验
        history.search_session = None;
        let query = SearchQuery {
            text: "rust".into(),
            offset: 0,
            limit: 50,
            kind: None,
            pinned_filter: PinnedFilter::All,
        };
        let started = Instant::now();
        let page = history.search(&query).unwrap();
        let elapsed = started.elapsed();
        assert!(!page.items.is_empty());
        assert!(page.next_offset.is_some());
        assert_eq!(history.search_fts_query_count(), 1);
        assert!(history.last_search_fts_candidates() > 0);
        assert!(history.last_search_scored_records() <= history.last_search_fts_candidates());
        let expected = reference_search(&history, &query);
        assert_eq!(page, expected);
        eprintln!("test.search_10k_ms={}", elapsed.as_secs_f64() * 1_000.0);
        assert!(elapsed < Duration::from_secs(2));

        let started = Instant::now();
        let warm_page = history.search(&query).unwrap();
        let warm_elapsed = started.elapsed();
        assert_eq!(warm_page, expected);
        assert_eq!(history.search_fts_query_count(), 2);
        assert!(history.last_search_fts_candidates() > 0);
        assert!(history.last_search_scored_records() <= history.last_search_fts_candidates());
        eprintln!(
            "test.search_10k_warm_ms={}",
            warm_elapsed.as_secs_f64() * 1_000.0
        );
        assert!(warm_elapsed < Duration::from_secs(2));
        drop(history);
        cleanup_test_history(&path);
    }

    /// 相关性应优先于最近时间
    #[test]
    fn search_prioritizes_relevance_then_recent() {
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
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();

        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [2, 1]
        );
        let _ = std::fs::remove_file(path);
    }

    /// 流式相关性评分必须与旧规范化字段评分完全一致
    #[test]
    fn streaming_relevance_score_matches_normalized_field_reference() {
        let fields = [
            "",
            "   ",
            "alpha",
            "  ALPHA  ",
            "alpha beta",
            "alpha\tbeta",
            "xalpha",
            "alpha-x",
            "αβγ 001",
            "İstanbul",
            "foo/bar/report.pdf",
            "file:///tmp/报告.pdf",
            "abracadabra",
            "a b c d",
            "prefix-suffix",
            "multiple   spaces",
            "emoji 😀 alpha",
            "Ωmega",
        ];
        let tokens = [
            "",
            "alpha",
            "alp",
            "beta",
            "a",
            "ab",
            "abc",
            "foo",
            "report.pdf",
            "αβγ",
            "001",
            "i\u{307}",
            "stanbul",
            "😀",
            "omega",
            "ωmega",
            "spaces",
            "zzz",
        ];
        for field in fields {
            let normalized_field = normalize_search_text(field);
            for token in tokens {
                let normalized_token = normalize_search_text(token);
                assert_eq!(
                    normalized_field_score(field, &normalized_token),
                    fuzzy_field_score(&normalized_field, &normalized_token),
                    "field={field:?} token={normalized_token:?}"
                );
            }
        }
    }

    /// 固定状态不应覆盖规格要求的最近使用平局排序
    #[test]
    fn pinned_item_does_not_override_recent_tie_breaker() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        history
            .capture(&ClipboardObservation::new("alpha rust", None, 100))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("beta rust", None, 200))
            .unwrap();
        history.toggle_pinned(1).unwrap();

        let page = history
            .search(&SearchQuery {
                text: "rust".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();

        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [2, 1]
        );
        let _ = std::fs::remove_file(path);
    }

    /// 验证待复核的敏感条目不会通过搜索泄露
    #[test]
    fn search_excludes_all_non_normal_sensitive_states() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        history.replace_records_and_rebuild_index_for_test(vec![
            ClipRecord {
                id: 1,
                kind: ClipKind::Text,
                preview: "等待复核的敏感内容".into(),
                plain_text: Some("等待复核的敏感内容".into()),
                source_app: None,
                created_at_ms: 100,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::PendingReview,
            },
            ClipRecord {
                id: 2,
                kind: ClipKind::Text,
                preview: "普通内容".into(),
                plain_text: Some("普通内容".into()),
                source_app: None,
                created_at_ms: 200,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            },
        ]);

        let page = history
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();

        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [2]
        );

        let sensitive = history
            .search(&SearchQuery {
                text: "敏感".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert!(sensitive.items.is_empty());
        assert_eq!(history.search_fts_query_count(), 1);
        assert_eq!(history.last_search_fts_candidates(), 1);
        assert_eq!(history.last_search_scored_records(), 0);
        cleanup_test_history(&path);
    }

    /// 验证生产搜索通过 FTS5 字符签名过滤候选并保持模糊、CJK、多词、分页与排序语义
    #[test]
    fn search_fts_candidates_preserve_fuzzy_cjk_multi_token_pagination_and_ranking() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
        history
            .capture(&ClipboardObservation::new(
                "rust guide",
                Some(SourceApp {
                    process_name: "code-editor".into(),
                    display_name: Some("代码编辑器".into()),
                }),
                1_000,
            ))
            .unwrap();
        history
            .capture(&ClipboardObservation::new(
                "https://example.com/docs/rust-guide",
                Some(SourceApp {
                    process_name: "browser".into(),
                    display_name: Some("浏览器".into()),
                }),
                2_000,
            ))
            .unwrap();
        history
            .capture(&ClipboardObservation::new(
                "/tmp/report-final.txt",
                Some(SourceApp {
                    process_name: "code-editor".into(),
                    display_name: Some("代码编辑器".into()),
                }),
                3_000,
            ))
            .unwrap();
        history
            .capture(&ClipboardObservation::new(
                "alpha beta",
                Some(SourceApp {
                    process_name: "notes".into(),
                    display_name: Some("笔记".into()),
                }),
                4_000,
            ))
            .unwrap();

        let queries = vec![
            SearchQuery {
                text: "rust guide".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "rust guide".into(),
                offset: 0,
                limit: 1,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "rust guide".into(),
                offset: 1,
                limit: 1,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "rsg".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "代码编辑".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "example.com".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "report-final.txt".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "browser".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "rust missing".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "alpha".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::UnpinnedOnly,
            },
            SearchQuery {
                text: "alpha".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "   ".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
        ];
        assert_search_matches_reference(&mut history, &queries);

        let multi_token = history.search(&queries[0]).unwrap();
        assert_eq!(
            multi_token
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        let first_page = history.search(&queries[1]).unwrap();
        assert_eq!(first_page.total, 2);
        assert_eq!(
            first_page
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(first_page.next_offset, Some(1));
        let second_page = history.search(&queries[2]).unwrap();
        assert_eq!(
            second_page
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(second_page.next_offset, None);

        let fuzzy = history.search(&queries[3]).unwrap();
        assert_eq!(
            fuzzy.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [2, 1]
        );
        assert!(history.last_search_fts_candidates() < history.records().len());
        assert!(history.last_search_scored_records() <= history.last_search_fts_candidates());

        history.toggle_pinned(4).unwrap();
        let unpinned = history.search(&queries[9]).unwrap();
        assert_eq!(unpinned.total, 0);
        let pinned = history.search(&queries[10]).unwrap();
        assert_eq!(
            pinned.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [4]
        );
        assert_search_matches_reference(&mut history, &queries);

        let connection =
            Connection::open_with_flags(&history.sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let signature: String = connection
            .query_row(
                "SELECT char_signature FROM clips_fts WHERE CAST(clip_id AS INTEGER) = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        for token in ["c72", "c75", "c73", "c74"] {
            assert!(signature.split_whitespace().any(|value| value == token));
        }
        let mut statement = connection
            .prepare(
                "SELECT CAST(clip_id AS INTEGER) FROM clips_fts WHERE clips_fts MATCH 'char_signature : (c72 AND c73 AND c67)' ORDER BY 1",
            )
            .unwrap();
        let matched_ids = statement
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(matched_ids, [1, 2]);
        drop(statement);
        drop(connection);
        drop(history);
        cleanup_test_history(&path);
    }

    /// 验证新增、更新、重排、删除、恢复、保留清理与清空后 FTS5 索引与内存结果始终一致
    #[test]
    fn search_fts_index_stays_consistent_across_all_mutations() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(20_000)).unwrap();
        history
            .capture(&ClipboardObservation::new(
                "rust guide",
                Some(SourceApp {
                    process_name: "OldEditor".into(),
                    display_name: Some("旧编辑器".into()),
                }),
                1_000,
            ))
            .unwrap();
        history
            .capture(&ClipboardObservation::new(
                "alpha beta",
                Some(SourceApp {
                    process_name: "browser".into(),
                    display_name: None,
                }),
                2_000,
            ))
            .unwrap();
        history
            .capture(&ClipboardObservation::new(
                "https://example.com/docs/rust-guide",
                Some(SourceApp {
                    process_name: "code-editor".into(),
                    display_name: Some("代码编辑器".into()),
                }),
                3_000,
            ))
            .unwrap();
        history
            .capture(&ClipboardObservation::new(
                "/tmp/report-final.txt",
                Some(SourceApp {
                    process_name: "code-editor".into(),
                    display_name: Some("代码编辑器".into()),
                }),
                4_000,
            ))
            .unwrap();
        let queries = vec![
            SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "rust".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "rsg".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::UnpinnedOnly,
            },
            SearchQuery {
                text: "代码编辑".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "example.com".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "report-final.txt".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "OldEditor".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "NewEditor".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "新编辑器".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "rust guide".into(),
                offset: 0,
                limit: 1,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "rust guide".into(),
                offset: 1,
                limit: 1,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "nonexistent".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
        ];
        assert_search_matches_reference(&mut history, &queries);

        history
            .capture(&ClipboardObservation::new(
                "rust guide",
                Some(SourceApp {
                    process_name: "NewEditor".into(),
                    display_name: Some("新编辑器".into()),
                }),
                5_000,
            ))
            .unwrap();
        assert_search_matches_reference(&mut history, &queries);
        assert_eq!(history.search(&queries[6]).unwrap().total, 0);
        assert_eq!(history.search(&queries[7]).unwrap().items[0].id, 1);

        history.mark_used_at(2, 6_000).unwrap();
        assert_search_matches_reference(&mut history, &queries);

        history.toggle_pinned(2).unwrap();
        assert_search_matches_reference(&mut history, &queries);

        let deleted_one = history.delete(3).unwrap();
        assert_search_matches_reference(&mut history, &queries);
        assert_eq!(history.restore_deleted(&deleted_one).unwrap(), vec![3]);
        assert_search_matches_reference(&mut history, &queries);

        let deleted_many = history.delete_many(&[1, 4]).unwrap();
        assert_search_matches_reference(&mut history, &queries);
        let mut restored = history.restore_deleted(&deleted_many).unwrap();
        restored.sort_unstable();
        assert_eq!(restored, vec![1, 4]);
        assert_search_matches_reference(&mut history, &queries);

        history.set_retention_policy(RetentionPolicy::new(2, 30_000));
        let deleted_by_retention = history.cleanup_at(20_000).unwrap();
        assert!(!deleted_by_retention.is_empty());
        assert_search_matches_reference(&mut history, &queries);

        let cleared = history.clear_history().unwrap();
        assert!(!cleared.is_empty());
        assert_search_matches_reference(&mut history, &queries);

        history
            .capture(&ClipboardObservation::new("fresh rust", None, 21_000))
            .unwrap();
        assert_search_matches_reference(&mut history, &queries);

        assert!(!history.clear_all_records().unwrap().is_empty());
        assert_search_matches_reference(&mut history, &queries);
        assert!(history.records().is_empty());
        assert_fts_index_matches_memory(&history);

        drop(history);
        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(20_000)).unwrap();
        assert_search_matches_reference(&mut reopened, &queries);
        assert!(reopened.records().is_empty());
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// 验证搜索会话缓存命中时仍执行 FTS5 查询，并在内部变更或外部篡改后重新校验
    #[test]
    fn search_session_cache_keeps_match_and_detects_fts_tampering() {
        let path = test_path();
        let now = 20_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("rust guide", None, 1_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("alpha beta", None, 2_000))
            .unwrap();
        let sqlite_path = sqlite_history_path(&path);
        let rust_query = SearchQuery {
            text: "rust".into(),
            offset: 0,
            limit: 10,
            kind: None,
            pinned_filter: PinnedFilter::All,
        };
        let alpha_query = SearchQuery {
            text: "alpha".into(),
            offset: 0,
            limit: 10,
            kind: None,
            pinned_filter: PinnedFilter::All,
        };

        // 连续多次搜索必须每次都执行 FTS5 MATCH，且缓存命中时语义保持不变
        let first = history.search(&rust_query).unwrap();
        assert_eq!(
            first.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(history.search_fts_query_count(), 1);
        assert_eq!(history.last_search_fts_candidates(), 1);
        assert_eq!(history.last_search_scored_records(), 1);
        let second = history.search(&rust_query).unwrap();
        assert_eq!(second, first);
        assert_eq!(history.search_fts_query_count(), 2);
        assert_eq!(history.last_search_fts_candidates(), 1);
        assert_eq!(history.last_search_scored_records(), 1);
        let third = history.search(&alpha_query).unwrap();
        assert_eq!(
            third.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(history.search_fts_query_count(), 3);

        // 内部新增、固定、最近使用、删除、恢复、保留清理后第一次搜索仍与参考结果一致
        history
            .capture(&ClipboardObservation::new("fresh rust token", None, 3_000))
            .unwrap();
        assert_search_matches_reference(&mut history, &[rust_query.clone(), alpha_query.clone()]);
        history.toggle_pinned(2).unwrap();
        assert_search_matches_reference(&mut history, &[rust_query.clone(), alpha_query.clone()]);
        history.mark_used_at(1, 4_000).unwrap();
        assert_search_matches_reference(&mut history, &[rust_query.clone(), alpha_query.clone()]);
        let deleted = history.delete(2).unwrap();
        assert_search_matches_reference(&mut history, &[rust_query.clone(), alpha_query.clone()]);
        history.restore_deleted(&deleted).unwrap();
        assert_search_matches_reference(&mut history, &[rust_query.clone(), alpha_query.clone()]);
        history.set_retention_policy(RetentionPolicy::new(1, 30_000));
        assert!(!history.cleanup_at(now).unwrap().is_empty());
        assert_search_matches_reference(&mut history, &[rust_query.clone(), alpha_query.clone()]);

        let assert_search_failed = |history: &mut PersistentHistory| {
            let queries_before = history.search_fts_query_count();
            let error = history.search(&rust_query).unwrap_err();
            assert_eq!(error.code, "history_search_failed");
            assert_eq!(error.message, "历史搜索索引不可用");
            assert_eq!(history.search_fts_query_count(), queries_before);
        };

        // 缓存命中后外部清空索引行必须立即失败，失败状态在版本未变时重复命中
        history.search(&rust_query).unwrap();
        let cached_count = history.search_fts_query_count();
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection.execute("DELETE FROM clips_fts", []).unwrap();
        }
        assert_search_failed(&mut history);
        assert_search_failed(&mut history);
        assert_eq!(history.search_fts_query_count(), cached_count);

        // 外部删除单行后必须失败
        rebuild_fts_from_memory(&history);
        assert_search_matches_reference(&mut history, std::slice::from_ref(&rust_query));
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            let first_rowid: i64 = connection
                .query_row("SELECT MIN(rowid) FROM clips_fts", [], |row| row.get(0))
                .unwrap();
            connection
                .execute("DELETE FROM clips_fts WHERE rowid = ?1", [first_rowid])
                .unwrap();
        }
        assert_search_failed(&mut history);

        // 外部制造 rowid 不对齐后必须失败
        rebuild_fts_from_memory(&history);
        assert_search_matches_reference(&mut history, std::slice::from_ref(&rust_query));
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            let first_rowid: i64 = connection
                .query_row("SELECT MIN(rowid) FROM clips_fts", [], |row| row.get(0))
                .unwrap();
            connection
                .execute(
                    "UPDATE clips_fts SET clip_id = ?1 WHERE rowid = ?2",
                    params![first_rowid + 100, first_rowid],
                )
                .unwrap();
        }
        assert_search_failed(&mut history);

        // 外部制造重复 FTS 行后必须失败
        rebuild_fts_from_memory(&history);
        assert_search_matches_reference(&mut history, std::slice::from_ref(&rust_query));
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection
                .execute(
                    "INSERT INTO clips_fts(clip_id, searchable, char_signature) VALUES (1, 'rust duplicate', 'c72')",
                    [],
                )
                .unwrap();
        }
        assert_search_failed(&mut history);

        // 外部替换为行数相同但集合不同的索引行后必须失败
        rebuild_fts_from_memory(&history);
        assert_search_matches_reference(&mut history, std::slice::from_ref(&rust_query));
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            let first_rowid: i64 = connection
                .query_row("SELECT MIN(rowid) FROM clips_fts", [], |row| row.get(0))
                .unwrap();
            connection
                .execute("DELETE FROM clips_fts WHERE rowid = ?1", [first_rowid])
                .unwrap();
            connection
                .execute(
                    "INSERT INTO clips_fts(rowid, clip_id, searchable, char_signature) VALUES (999, 999, 'rust ghost', 'c72')",
                    [],
                )
                .unwrap();
        }
        assert_search_failed(&mut history);

        // 外部恢复一致索引后无需重开即可恢复搜索
        rebuild_fts_from_memory(&history);
        assert_search_matches_reference(&mut history, &[rust_query.clone(), alpha_query.clone()]);

        // 外部制造 rowid 不对齐后重开应由启动迁移自愈
        rebuild_fts_from_memory(&history);
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            let first_rowid: i64 = connection
                .query_row("SELECT MIN(rowid) FROM clips_fts", [], |row| row.get(0))
                .unwrap();
            connection
                .execute(
                    "UPDATE clips_fts SET clip_id = ?1 WHERE rowid = ?2",
                    params![first_rowid + 100, first_rowid],
                )
                .unwrap();
        }
        assert_search_failed(&mut history);
        drop(history);
        let mut repaired = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(repaired.startup_degradation(), None);
        assert_search_matches_reference(&mut repaired, &[rust_query, alpha_query]);
        drop(repaired);
        cleanup_test_history(&path);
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
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(page.items[0].last_used_at_ms, Some(9_000));
        let _ = std::fs::remove_file(path);
    }

    /// 验证已使用过的条目再次复制后仍会按最新复制时间回到顶部
    #[test]
    fn recopy_updates_recent_copy_activity_after_previous_use() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        history
            .capture(&ClipboardObservation::new("repeat", None, 100))
            .unwrap();
        history.mark_used(1).unwrap();
        history
            .capture(&ClipboardObservation::new("other", None, 5_500))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("repeat", None, 6_000))
            .unwrap();

        let page = history
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();

        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(page.items[0].created_at_ms, 6_000);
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

    /// 启动打开历史时应立即清理超龄普通条目并保留固定条目
    #[test]
    fn startup_cleanup_removes_expired_unpinned_records_and_keeps_pinned_records() {
        let path = test_path();
        let initial_now = 1_000_000;
        {
            let mut history =
                PersistentHistory::open_with_clock(&path, FixedClock(initial_now)).unwrap();
            history
                .capture(&ClipboardObservation::new("expired", None, initial_now))
                .unwrap();
            history
                .capture(&ClipboardObservation::new("pinned", None, initial_now + 1))
                .unwrap();
            history.toggle_pinned(2).unwrap();
        }

        let reopened_now = initial_now
            .saturating_add(RetentionPolicy::default().max_age_ms)
            .saturating_add(1);
        let mut reopened =
            PersistentHistory::open_with_clock(&path, FixedClock(reopened_now)).unwrap();
        assert_eq!(reopened.now_ms(), reopened_now);
        assert_eq!(
            reopened
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(reopened.get(1).unwrap(), None);
        assert!(reopened.get(2).unwrap().is_some_and(|record| record.pinned));
        drop(reopened);

        // 再次打开确认启动清理结果已写回持久化存储
        let verified = PersistentHistory::open_with_clock(&path, FixedClock(reopened_now)).unwrap();
        assert_eq!(
            verified
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [2]
        );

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
            let _ = std::fs::remove_file(companion);
        }
    }

    /// 只读目录下的启动清理失败不应阻止历史读取，内存状态也要回滚
    #[cfg(unix)]
    #[test]
    fn read_only_directory_degrades_startup_cleanup_without_losing_records() {
        use std::os::unix::fs::PermissionsExt;

        let directory = std::env::temp_dir().join(format!(
            "lumaclip-history-readonly-{}-{}",
            std::process::id(),
            TEST_PATH_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("history");
        let now = 1_000_000;
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::new("保留我", None, now))
                .unwrap();
        }

        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
        let reopened =
            PersistentHistory::open_with_clock(&path, FixedClock(now + 31 * 24 * 3600 * 1000));
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();

        let reopened = reopened.expect("只读目录不应让历史无法打开");
        assert!(
            reopened.startup_degradation().is_some(),
            "只读目录应记录启动降级"
        );
        assert_eq!(
            reopened
                .records()
                .iter()
                .map(|record| record.plain_text.as_deref())
                .collect::<Vec<_>>(),
            [Some("保留我")]
        );

        let _ = std::fs::remove_dir_all(&directory);
    }

    /// 写盘失败时所有变更入口都要回滚内存状态，避免 UI 看到未持久化的结果
    #[cfg(unix)]
    #[test]
    fn failed_persistent_writes_roll_back_in_memory_state() {
        use std::os::unix::fs::PermissionsExt;

        let directory = std::env::temp_dir().join(format!(
            "lumaclip-history-atomic-{}-{}",
            std::process::id(),
            TEST_PATH_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("history");
        let now = 1_000_000;

        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("alpha", None, now))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("beta", None, now + 1))
            .unwrap();
        history.toggle_pinned(1).unwrap();
        let before_records = history.records().to_vec();
        let before_representations = history.representations(2).unwrap();
        let before_ignored = history.ignored_source_apps().unwrap();

        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();

        assert!(history.toggle_pinned(2).is_err());
        assert!(history.delete(2).is_err());
        assert!(history.delete_many(&[1, 2]).is_err());
        assert!(history.clear_history().is_err());
        assert!(history.clear_all_records().is_err());
        assert!(history.clear_all().is_err());
        assert!(history.mark_used_at(2, now + 5).is_err());
        assert!(history.set_source_app_ignored("Secret.App", true).is_err());
        assert!(history
            .capture(&ClipboardObservation::new("gamma", None, now + 2))
            .is_err());
        assert!(history
            .capture(&ClipboardObservation::new("alpha", None, now + 3))
            .is_err());

        assert_eq!(history.records(), before_records.as_slice());
        assert!(history.records()[0].pinned);
        assert!(!history.records()[1].pinned);
        assert_eq!(history.records()[1].last_used_at_ms, None);
        assert_eq!(history.representations(2).unwrap(), before_representations);
        assert_eq!(history.ignored_source_apps().unwrap(), before_ignored);

        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), before_records.as_slice());
        drop(reopened);
        assert!(matches!(
            history
                .capture(&ClipboardObservation::new("gamma", None, now + 2))
                .unwrap(),
            CaptureResult::Added(record) if record.id == 3
        ));

        let _ = std::fs::remove_dir_all(&directory);
    }

    /// 新增条目触发保留清理时，权威写盘失败必须原子回滚新增与清理
    #[test]
    fn failed_capture_add_and_cleanup_are_not_resurrected_by_fallback() {
        let path = test_path();
        let now = 4_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("old", None, 1_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("recent", None, 2_000))
            .unwrap();
        // 异步镜像写入是派生路径，先等待其追平权威存储再模拟 SQLite 不可用
        history.wait_for_mirror_idle();
        let before_records = history.records().to_vec();
        let before_representations = history.representations(2).unwrap();
        history.set_retention_policy(RetentionPolicy::new(1, 30_000));

        block_sqlite_storage(&path);
        let error = history
            .capture(&ClipboardObservation::new("gamma", None, 3_000))
            .unwrap_err();

        assert_eq!(error.code, "history_write_failed");
        assert_eq!(history.records(), before_records.as_slice());
        assert_eq!(history.representations(2).unwrap(), before_representations);
        assert_eq!(history.representations(3).unwrap(), None);

        let mut fallback = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(fallback.startup_degradation(), Some("history_read_failed"));
        assert_eq!(fallback.records(), before_records.as_slice());
        assert_eq!(fallback.representations(2).unwrap(), before_representations);
        assert_eq!(fallback.representations(3).unwrap(), None);
        drop(fallback);

        remove_path_if_present(&sqlite_history_path(&path));
        assert!(matches!(
            history
                .capture(&ClipboardObservation::new("gamma", None, 3_000))
                .unwrap(),
            CaptureResult::Added(record) if record.id == 3
        ));
        assert_eq!(
            history
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [3]
        );
        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), history.records());
        cleanup_test_history(&path);
    }

    /// 去重更新触发保留清理时，权威写盘失败必须原子回滚更新与清理
    #[test]
    fn failed_capture_update_and_cleanup_are_not_resurrected_by_fallback() {
        let path = test_path();
        let now = 4_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("old", None, 1_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("repeat", None, 2_000))
            .unwrap();
        // 异步镜像写入是派生路径，先等待其追平权威存储再模拟 SQLite 不可用
        history.wait_for_mirror_idle();
        let before_records = history.records().to_vec();
        let before_representations = history.representations(2).unwrap();
        history.set_retention_policy(RetentionPolicy::new(1, 30_000));
        let updated_source = SourceApp {
            process_name: "UpdatedEditor".into(),
            display_name: Some("Updated Editor".into()),
        };
        let update = ClipboardObservation::new("repeat", Some(updated_source.clone()), 3_000);

        block_sqlite_storage(&path);
        let error = history.capture(&update).unwrap_err();

        assert_eq!(error.code, "history_write_failed");
        assert_eq!(history.records(), before_records.as_slice());
        assert_eq!(history.representations(2).unwrap(), before_representations);

        let mut fallback = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(fallback.startup_degradation(), Some("history_read_failed"));
        assert_eq!(fallback.records(), before_records.as_slice());
        assert_eq!(fallback.representations(2).unwrap(), before_representations);
        drop(fallback);

        remove_path_if_present(&sqlite_history_path(&path));
        let result = history.capture(&update).unwrap();
        assert!(matches!(
            result,
            CaptureResult::Updated(record)
                if record.id == 2
                    && record.created_at_ms == 3_000
                    && record.source_app == Some(updated_source.clone())
        ));
        assert_eq!(
            history
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [2]
        );
        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), history.records());
        cleanup_test_history(&path);
    }

    /// SQLite 权威提交失败时任何镜像都不得提前变化，回退重开不得复活失败操作
    #[test]
    fn failed_sqlite_commit_leaves_mirrors_untouched_for_fallback_reopen() {
        let path = test_path();
        let now = 5_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("alpha", None, 4_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("beta", None, 4_100))
            .unwrap();
        history
            .set_source_app_ignored("Existing.App", true)
            .unwrap();
        history.wait_for_mirror_idle();
        let before_records = history.records().to_vec();
        let before_representations = history.representations(2).unwrap();
        let before_ignored = history.ignored_source_apps().unwrap();
        let mirrors = [
            path.clone(),
            representations_path(&path),
            ignored_source_path(&path),
        ];
        let before_mirrors = mirrors
            .iter()
            .map(|mirror| read_optional_file(mirror))
            .collect::<Vec<_>>();

        block_sqlite_storage(&path);
        assert!(history.delete(1).is_err());
        assert!(history.mark_used_at(2, now + 100).is_err());
        assert!(history.set_source_app_ignored("Secret.App", true).is_err());
        assert!(history
            .capture(&ClipboardObservation::new("gamma", None, now + 200))
            .is_err());

        assert_eq!(history.records(), before_records.as_slice());
        assert_eq!(history.representations(2).unwrap(), before_representations);
        assert_eq!(history.ignored_source_apps().unwrap(), before_ignored);
        assert_eq!(
            mirrors
                .iter()
                .map(|mirror| read_optional_file(mirror))
                .collect::<Vec<_>>(),
            before_mirrors
        );

        let mut fallback = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(fallback.startup_degradation(), Some("history_read_failed"));
        assert_eq!(fallback.records(), before_records.as_slice());
        assert_eq!(fallback.representations(2).unwrap(), before_representations);
        assert_eq!(fallback.ignored_source_apps().unwrap(), before_ignored);
        cleanup_test_history(&path);
    }

    /// 常规变更只能改写目标条目，并保持 SQLite FTS 索引与条目一致
    #[test]
    fn incremental_mutations_touch_only_target_rows_and_keep_fts_consistent() {
        let path = test_path();
        let now = 5_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new(
                "alpha token",
                Some(SourceApp {
                    process_name: "OldEditor".into(),
                    display_name: None,
                }),
                1_000,
            ))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("beta token", None, 2_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("gamma token", None, 3_000))
            .unwrap();

        let sqlite_path = sqlite_history_path(&path);
        let connection = Connection::open(&sqlite_path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE history_write_audit(operation TEXT NOT NULL, clip_id INTEGER NOT NULL);
                 CREATE TRIGGER audit_clips_insert AFTER INSERT ON clips BEGIN
                   INSERT INTO history_write_audit VALUES('clip_insert', NEW.id);
                 END;
                 CREATE TRIGGER audit_clips_update AFTER UPDATE ON clips BEGIN
                   INSERT INTO history_write_audit VALUES('clip_update', OLD.id);
                 END;
                 CREATE TRIGGER audit_clips_delete AFTER DELETE ON clips BEGIN
                   INSERT INTO history_write_audit VALUES('clip_delete', OLD.id);
                 END;
                 CREATE TRIGGER audit_representations_insert AFTER INSERT ON representations BEGIN
                   INSERT INTO history_write_audit VALUES('representation_insert', NEW.clip_id);
                 END;
                 CREATE TRIGGER audit_representations_delete AFTER DELETE ON representations BEGIN
                   INSERT INTO history_write_audit VALUES('representation_delete', OLD.clip_id);
                 END;",
            )
            .unwrap();

        let take_touched_ids = || {
            let mut statement = connection
                .prepare("SELECT DISTINCT clip_id FROM history_write_audit ORDER BY clip_id")
                .unwrap();
            let ids = statement
                .query_map([], |row| row.get::<_, i64>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            connection
                .execute("DELETE FROM history_write_audit", [])
                .unwrap();
            ids
        };

        history.toggle_pinned(1).unwrap();
        assert_eq!(take_touched_ids(), [1], "固定操作不得重写其他条目");

        history
            .capture(&ClipboardObservation::new("delta token", None, 4_000))
            .unwrap();
        assert_eq!(take_touched_ids(), [4], "新增操作不得重写历史条目");

        history
            .capture(&ClipboardObservation::new(
                "alpha token",
                Some(SourceApp {
                    process_name: "NewEditor".into(),
                    display_name: None,
                }),
                4_500,
            ))
            .unwrap();
        assert_eq!(take_touched_ids(), [1], "去重更新不得重写其他条目");

        assert!(!history.delete(2).unwrap().is_empty());
        assert_eq!(take_touched_ids(), [2], "删除操作不得重写其他条目");

        let mut clip_ids = connection
            .prepare("SELECT id FROM clips ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        clip_ids.sort_unstable();
        assert_eq!(clip_ids, [1, 3, 4]);

        let mut fts_ids = connection
            .prepare("SELECT CAST(clip_id AS INTEGER) FROM clips_fts ORDER BY 1")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        fts_ids.sort_unstable();
        assert_eq!(fts_ids, clip_ids, "FTS 条目集合必须与权威条目一致");

        let new_source_match = connection
            .query_row(
                "SELECT CAST(clip_id AS INTEGER) FROM clips_fts WHERE clips_fts MATCH 'NewEditor'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!(new_source_match, 1);
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM clips_fts WHERE clips_fts MATCH 'OldEditor'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM clips_fts WHERE clips_fts MATCH 'beta'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
        drop(connection);

        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), history.records());
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// 打开旧结构 SQLite 时应一次性重建缺失的 FTS 索引并升级结构版本
    #[test]
    fn startup_migrates_legacy_sqlite_fts_index() {
        let path = test_path();
        let now = 5_000;
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::new("migrated token", None, 1_000))
                .unwrap();
            history
                .capture(&ClipboardObservation::new("secondary token", None, 2_000))
                .unwrap();
        }
        let sqlite_path = sqlite_history_path(&path);
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection.execute("DELETE FROM clips_fts", []).unwrap();
            connection
                .execute("UPDATE schema_version SET version = 0", [])
                .unwrap();
        }

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();

        assert_eq!(reopened.startup_degradation(), None);
        let connection = Connection::open(&sqlite_path).unwrap();
        let schema_version = connection
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(schema_version, SQLITE_SCHEMA_VERSION);
        let mut fts_ids = connection
            .prepare("SELECT CAST(clip_id AS INTEGER) FROM clips_fts ORDER BY 1")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        fts_ids.sort_unstable();
        assert_eq!(fts_ids, [1, 2]);
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM clips_fts WHERE clips_fts MATCH 'migrated'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            1
        );
        drop(connection);
        assert_fts_index_matches_memory(&reopened);
        let page = reopened
            .search(&SearchQuery {
                text: "migrated".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(reopened.search_fts_query_count(), 1);

        reopened
            .capture(&ClipboardObservation::new("post migration", None, now))
            .unwrap();
        assert!(!reopened.delete(2).unwrap().is_empty());
        drop(reopened);

        let verified = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(
            verified
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [1, 3]
        );
        drop(verified);
        cleanup_test_history(&path);
    }

    /// 打开两列旧版 FTS5 表时应重建为含字符签名的结构并补齐缺失索引行
    #[test]
    fn startup_migrates_two_column_fts_schema_and_backfills_character_signatures() {
        let path = test_path();
        let now = 10_000;
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::new(
                    "rust guide",
                    Some(SourceApp {
                        process_name: "OldEditor".into(),
                        display_name: None,
                    }),
                    1_000,
                ))
                .unwrap();
            history
                .capture(&ClipboardObservation::new("代码编辑器", None, 2_000))
                .unwrap();
            history
                .capture(&ClipboardObservation::new(
                    "/tmp/report-final.txt",
                    Some(SourceApp {
                        process_name: "code-editor".into(),
                        display_name: Some("代码编辑器".into()),
                    }),
                    3_000,
                ))
                .unwrap();
        }
        let sqlite_path = sqlite_history_path(&path);
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            replace_with_legacy_fts_table(
                &connection,
                0,
                &[(1, "rust guide OldEditor"), (2, "代码编辑器")],
            );
        }

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.startup_degradation(), None);
        assert_fts_index_matches_memory(&reopened);
        let connection = Connection::open(&sqlite_path).unwrap();
        let schema_version = connection
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(schema_version, SQLITE_SCHEMA_VERSION);
        let columns = sqlite_fts_columns(&connection).unwrap();
        assert!(columns.iter().any(|column| column == "char_signature"));
        drop(connection);

        let queries = vec![
            SearchQuery {
                text: "rsg".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "代码编辑".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "report-final.txt".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
            SearchQuery {
                text: "OldEditor".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            },
        ];
        assert_search_matches_reference(&mut reopened, &queries);
        assert!(reopened.search_fts_query_count() >= queries.len() as u64);
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// HTML 与 RTF 搜索只索引安全可见纯文本，不应误命中标记或控制字
    #[test]
    fn html_and_rtf_search_ignores_markup_and_control_words() {
        let path = test_path();
        let now = 20_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        let html_observation = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::Html(
                "<div class=\"box\" style=\"color:red\"><span>Visible HTML</span></div>".into(),
            )]),
            None,
            1_000,
        );
        let rtf_observation = ClipboardObservation::with_representations(
            ClipboardRepresentations::new([ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: br"{\rtf1\ansi{\fonttbl{\f0 Helvetica;}}\pard Visible RTF\par}".to_vec(),
            }]),
            None,
            2_000,
        );
        history.capture(&html_observation).unwrap();
        history.capture(&rtf_observation).unwrap();

        for markup in ["div", "span", "style", "rtf1", "fonttbl"] {
            let page = history
                .search(&SearchQuery {
                    text: markup.into(),
                    offset: 0,
                    limit: 10,
                    kind: None,
                    pinned_filter: PinnedFilter::All,
                })
                .unwrap();
            assert!(
                page.items.is_empty(),
                "标记或控制字 {markup} 不应命中 HTML/RTF 条目"
            );
        }

        let html_page = history
            .search(&SearchQuery {
                text: "Visible HTML".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(
            html_page
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [1]
        );
        let rtf_page = history
            .search(&SearchQuery {
                text: "Visible RTF".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(
            rtf_page
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [2]
        );

        drop(history);
        cleanup_test_history(&path);
    }

    /// 打开旧版 SQLite 历史库（schema 0）时应升至初始版本 1 并重建 FTS 索引，消除旧标记误命中
    #[test]
    fn startup_migrates_legacy_sqlite_fts_without_markup_false_hits() {
        let path = test_path();
        let now = 20_000;
        let html_raw = "<div class=\"box\" style=\"color:red\"><span>Visible HTML</span></div>";
        let rtf_raw = r"{\rtf1\ansi{\fonttbl{\f0 Helvetica;}}\pard Visible RTF\par}";
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::with_representations(
                    ClipboardRepresentations::new([ClipboardRepresentation::Html(html_raw.into())]),
                    None,
                    1_000,
                ))
                .unwrap();
            history
                .capture(&ClipboardObservation::with_representations(
                    ClipboardRepresentations::new([ClipboardRepresentation::RichText {
                        mime_type: "text/rtf".into(),
                        data: rtf_raw.as_bytes().to_vec(),
                    }]),
                    None,
                    2_000,
                ))
                .unwrap();
        }
        let sqlite_path = sqlite_history_path(&path);
        {
            // 模拟旧库：schema_version=0 且 FTS 中包含原始 HTML/RTF 标记与控制字
            let connection = Connection::open(&sqlite_path).unwrap();
            connection.execute("DELETE FROM clips_fts", []).unwrap();
            let html_sig = search_character_signature(&[Cow::Borrowed(html_raw)]);
            let rtf_sig = search_character_signature(&[Cow::Borrowed(rtf_raw)]);
            connection
                .execute(
                    "INSERT INTO clips_fts(rowid, clip_id, searchable, char_signature) VALUES (1, 1, ?1, ?2)",
                    params![normalize_search_text(html_raw), html_sig],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO clips_fts(rowid, clip_id, searchable, char_signature) VALUES (2, 2, ?1, ?2)",
                    params![normalize_search_text(rtf_raw), rtf_sig],
                )
                .unwrap();
            connection
                .execute("UPDATE schema_version SET version = 0", [])
                .unwrap();
        }

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.startup_degradation(), None);
        assert_fts_index_matches_memory(&reopened);

        let connection = Connection::open(&sqlite_path).unwrap();
        let schema_version = connection
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(schema_version, 1);
        assert_eq!(SQLITE_SCHEMA_VERSION, 1);

        for markup in ["div", "span", "style", "rtf1"] {
            let count: i64 = connection
                .query_row(
                    "SELECT count(*) FROM clips_fts WHERE clips_fts MATCH ?1",
                    [markup],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, 0, "迁移后 clips_fts 不应再命中 {markup}");
        }
        let html_fts_hits: i64 = connection
            .query_row(
                "SELECT count(*) FROM clips_fts WHERE clips_fts MATCH '\"visible\" AND \"html\"'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let rtf_fts_hits: i64 = connection
            .query_row(
                "SELECT count(*) FROM clips_fts WHERE clips_fts MATCH '\"visible\" AND \"rtf\"'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(html_fts_hits, 1);
        assert_eq!(rtf_fts_hits, 1);
        drop(connection);

        for markup in ["div", "span", "style", "rtf1"] {
            let page = reopened
                .search(&SearchQuery {
                    text: markup.into(),
                    offset: 0,
                    limit: 10,
                    kind: None,
                    pinned_filter: PinnedFilter::All,
                })
                .unwrap();
            assert!(page.items.is_empty(), "搜索 {markup} 不应返回误命中");
        }
        let html_page = reopened
            .search(&SearchQuery {
                text: "Visible HTML".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(
            html_page
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [1]
        );
        let rtf_page = reopened
            .search(&SearchQuery {
                text: "Visible RTF".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(
            rtf_page
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [2]
        );

        drop(reopened);
        cleanup_test_history(&path);
    }

    /// 只读目录中的旧版 SQLite 历史库（schema 0）在尝试升至 1 时应安全降级且不丢失记录
    #[cfg(unix)]
    #[test]
    fn startup_degrades_safely_for_readonly_legacy_sqlite_database() {
        use std::os::unix::fs::PermissionsExt;

        let directory = std::env::temp_dir().join(format!(
            "lumaclip-history-legacy-readonly-{}-{}",
            std::process::id(),
            TEST_PATH_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("history");
        let now = 20_000;
        let html_raw = "<div style=\"color:red\"><span>Readonly Visible</span></div>";
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::with_representations(
                    ClipboardRepresentations::new([ClipboardRepresentation::Html(html_raw.into())]),
                    None,
                    1_000,
                ))
                .unwrap();
        }
        let sqlite_path = sqlite_history_path(&path);
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection
                .execute("UPDATE schema_version SET version = 0", [])
                .unwrap();
        }

        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
        let opened = PersistentHistory::open_with_clock(&path, FixedClock(now));
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();

        let history = opened.expect("只读旧版 SQLite 历史库应安全降级而非打开失败");
        assert!(
            history.startup_degradation().is_some(),
            "只读旧库迁移失败时应记录启动降级"
        );
        assert_eq!(history.records().len(), 1);
        assert_eq!(history.records()[0].preview, "Readonly Visible");
        drop(history);

        let connection = Connection::open(&sqlite_path).unwrap();
        let schema_version = connection
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(schema_version, 0, "只读降级不应部分篡改原数据库版本");
        drop(connection);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// 等价去重更新时，新观察缺少来源应用应保留已有来源，存在新来源时才更新
    #[test]
    fn dedup_update_preserves_existing_source_app_when_incoming_is_none() {
        let path = test_path();
        let now = 30_000;
        let source_a = SourceApp {
            process_name: "notes".into(),
            display_name: Some("Notes".into()),
        };
        let source_b = SourceApp {
            process_name: "editor".into(),
            display_name: Some("Editor".into()),
        };
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();

        let created = history
            .capture(&ClipboardObservation::new(
                "shared content",
                Some(source_a.clone()),
                1_000,
            ))
            .unwrap();
        assert!(matches!(created, CaptureResult::Added(record) if record.id == 1));

        let preserved = history
            .capture(&ClipboardObservation::new("shared content", None, 2_000))
            .unwrap();
        assert!(matches!(
            preserved,
            CaptureResult::Updated(record)
                if record.id == 1
                    && record.created_at_ms == 2_000
                    && record.source_app == Some(source_a.clone())
        ));
        assert_eq!(history.records()[0].source_app, Some(source_a));

        let updated = history
            .capture(&ClipboardObservation::new(
                "shared content",
                Some(source_b.clone()),
                3_000,
            ))
            .unwrap();
        assert!(matches!(
            updated,
            CaptureResult::Updated(record)
                if record.id == 1
                    && record.created_at_ms == 3_000
                    && record.source_app == Some(source_b.clone())
        ));
        drop(history);

        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records().len(), 1);
        assert_eq!(reopened.records()[0].created_at_ms, 3_000);
        assert_eq!(reopened.records()[0].source_app, Some(source_b));
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// 当前结构版本下缺失或重复 FTS5 行时，重新打开历史应自动重建索引
    #[test]
    fn startup_repairs_missing_or_duplicate_fts_rows_with_current_schema_version() {
        let path = test_path();
        let now = 10_000;
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::new("first rust guide", None, 1_000))
                .unwrap();
            history
                .capture(&ClipboardObservation::new(
                    "second report-final.txt",
                    None,
                    2_000,
                ))
                .unwrap();
        }
        let sqlite_path = sqlite_history_path(&path);
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection
                .execute(
                    "DELETE FROM clips_fts WHERE CAST(clip_id AS INTEGER) = 1",
                    [],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO clips_fts(clip_id, searchable, char_signature) VALUES (2, 'second report-final.txt', 'c73')",
                    [],
                )
                .unwrap();
        }

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.startup_degradation(), None);
        assert_fts_index_matches_memory(&reopened);
        let page = reopened
            .search(&SearchQuery {
                text: "first".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(reopened.search_fts_query_count(), 1);
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// SQLite 中出现未知表示类型时必须以稳定错误降级且不得改写主库与镜像
    #[test]
    fn unknown_sqlite_representation_degrades_without_rewriting_storage() {
        let path = test_path();
        let now = 10_000;
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("unknown representation body".into()),
            ClipboardRepresentation::Html("<b>unknown representation body</b>".into()),
        ]);
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture_with_representations(&ClipboardObservation::with_representations(
                    representations,
                    None,
                    now,
                ))
                .unwrap();
            history.wait_for_mirror_idle();
        }
        let sqlite_path = sqlite_history_path(&path);
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection
                .execute(
                    "UPDATE representations SET kind = 'future-kind' WHERE clip_id = 1 AND ordinal = 1",
                    [],
                )
                .unwrap();
            connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
        }
        let sqlite_before = std::fs::read(&sqlite_path).unwrap();
        let mirrors = [
            path.clone(),
            representations_path(&path),
            ignored_source_path(&path),
        ];
        let mirrors_before = mirrors
            .iter()
            .map(|mirror| read_optional_file(mirror))
            .collect::<Vec<_>>();

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        reopened.wait_for_mirror_idle();

        assert_eq!(reopened.startup_degradation(), Some("history_read_failed"));
        assert_eq!(reopened.records().len(), 1);
        assert_eq!(std::fs::read(&sqlite_path).unwrap(), sqlite_before);
        assert_eq!(
            mirrors
                .iter()
                .map(|mirror| read_optional_file(mirror))
                .collect::<Vec<_>>(),
            mirrors_before
        );

        let write_error = reopened
            .capture(&ClipboardObservation::new("blocked", None, now + 1))
            .unwrap_err();
        assert_eq!(write_error.code, "history_write_failed");
        assert_eq!(std::fs::read(&sqlite_path).unwrap(), sqlite_before);
        assert_eq!(
            mirrors
                .iter()
                .map(|mirror| read_optional_file(mirror))
                .collect::<Vec<_>>(),
            mirrors_before
        );
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// 未来 schema 版本必须以稳定错误降级且不得迁移、重建索引或修复镜像
    #[test]
    fn future_sqlite_schema_degrades_without_rewriting_storage() {
        let path = test_path();
        let now = 10_000;
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::new("future schema body", None, now))
                .unwrap();
            history.wait_for_mirror_idle();
        }
        let sqlite_path = sqlite_history_path(&path);
        let future_version = SQLITE_SCHEMA_VERSION + 1;
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection
                .execute_batch("DELETE FROM schema_version")
                .unwrap();
            connection
                .execute(
                    "INSERT INTO schema_version(version) VALUES (?1)",
                    [future_version],
                )
                .unwrap();
            connection.execute("DELETE FROM clips_fts", []).unwrap();
            connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
        }
        let sqlite_before = std::fs::read(&sqlite_path).unwrap();
        let mirrors = [
            path.clone(),
            representations_path(&path),
            ignored_source_path(&path),
        ];
        let mirrors_before = mirrors
            .iter()
            .map(|mirror| read_optional_file(mirror))
            .collect::<Vec<_>>();

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        reopened.wait_for_mirror_idle();

        assert_eq!(reopened.startup_degradation(), Some("history_read_failed"));
        assert_eq!(reopened.records().len(), 1);
        assert_eq!(std::fs::read(&sqlite_path).unwrap(), sqlite_before);
        assert_eq!(
            mirrors
                .iter()
                .map(|mirror| read_optional_file(mirror))
                .collect::<Vec<_>>(),
            mirrors_before
        );
        let connection =
            Connection::open_with_flags(&sqlite_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let schema_version = connection
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(schema_version, future_version);
        let fts_rows = connection
            .query_row("SELECT count(*) FROM clips_fts", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        assert_eq!(fts_rows, 0);
        drop(connection);

        let write_error = reopened
            .capture(&ClipboardObservation::new("blocked", None, now + 1))
            .unwrap_err();
        assert_eq!(write_error.code, "history_write_failed");
        assert_eq!(std::fs::read(&sqlite_path).unwrap(), sqlite_before);
        assert_eq!(
            mirrors
                .iter()
                .map(|mirror| read_optional_file(mirror))
                .collect::<Vec<_>>(),
            mirrors_before
        );
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// Unix 下新建历史目录与历史文件必须收紧为仅当前用户可访问
    #[cfg(unix)]
    #[test]
    fn unix_history_creates_private_directory_and_files() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "lumaclip-history-permissions-{}-{}",
            std::process::id(),
            TEST_PATH_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let data_dir = root.join("private-data");
        let path = data_dir.join("history");
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("private body", None, now))
            .unwrap();
        history.set_source_app_ignored("Secret.App", true).unwrap();
        history.wait_for_mirror_idle();

        let sqlite_path = sqlite_history_path(&path);
        let wal_path = companion_path(&sqlite_path, "-wal");
        let shm_path = companion_path(&sqlite_path, "-shm");
        let mode = |value: &Path| std::fs::metadata(value).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&root), 0o755, "已有共享父目录权限不得被修改");
        assert_eq!(mode(&data_dir), 0o700, "新建历史数据目录应为 0700");
        for file in [
            path.clone(),
            representations_path(&path),
            ignored_source_path(&path),
            sqlite_path.clone(),
        ] {
            assert_eq!(mode(&file), 0o600, "历史文件应为 0600: {}", file.display());
        }

        for sidecar in [&wal_path, &shm_path] {
            let _ = std::fs::remove_file(sidecar);
        }
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection.execute_batch("BEGIN IMMEDIATE").unwrap();
            assert_eq!(mode(&wal_path), 0o600, "SQLite WAL 文件应为 0600");
            assert_eq!(mode(&shm_path), 0o600, "SQLite SHM 文件应为 0600");
            connection.execute_batch("ROLLBACK").unwrap();
        }

        for sidecar in [&wal_path, &shm_path] {
            if sidecar.exists() {
                std::fs::set_permissions(sidecar, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        drop(history);

        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        reopened.wait_for_mirror_idle();
        assert_eq!(mode(&root), 0o755, "重开历史不得修改共享父目录权限");
        assert_eq!(mode(&path), 0o600, "既有历史文件权限应被收紧");
        for sidecar in [&wal_path, &shm_path] {
            if sidecar.exists() {
                assert_eq!(mode(sidecar), 0o600, "既有 WAL/SHM 权限应被收紧");
            }
        }
        assert!(mirror_temporary_entries(&data_dir).is_empty());
        drop(reopened);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Unix 下历史文件位于已有共享目录时不得修改父目录权限但必须收紧文件权限
    #[cfg(unix)]
    #[test]
    fn unix_history_in_shared_directory_keeps_parent_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let shared = std::env::temp_dir().join(format!(
            "lumaclip-history-shared-{}-{}",
            std::process::id(),
            TEST_PATH_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&shared);
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = shared.join("history");
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("shared parent body", None, now))
            .unwrap();
        history.wait_for_mirror_idle();

        let sqlite_path = sqlite_history_path(&path);
        let mode = |value: &Path| std::fs::metadata(value).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&shared), 0o755, "已有共享父目录权限不得被修改");
        for file in [
            path.clone(),
            representations_path(&path),
            ignored_source_path(&path),
            sqlite_path.clone(),
            companion_path(&sqlite_path, "-wal"),
            companion_path(&sqlite_path, "-shm"),
        ] {
            if file.exists() {
                assert_eq!(
                    mode(&file),
                    0o600,
                    "共享目录中的历史文件应为 0600: {}",
                    file.display()
                );
            }
        }
        drop(history);
        cleanup_test_history(&path);
        let _ = std::fs::remove_dir_all(&shared);
    }

    /// Unix 下原子镜像临时文件必须独占创建并拒绝预创建文件或符号链接
    #[cfg(unix)]
    #[test]
    fn unix_private_temporary_file_creation_rejects_preexisting_paths() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let directory = std::env::temp_dir().join(format!(
            "lumaclip-history-temp-file-{}-{}",
            std::process::id(),
            TEST_PATH_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();

        let victim = directory.join("victim");
        std::fs::write(&victim, b"original").unwrap();
        let link = directory.join("history.tmp.preexisting");
        symlink(&victim, &link).unwrap();
        let link_error = create_private_temporary_file(&link).unwrap_err();
        assert_eq!(link_error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&victim).unwrap(), b"original");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        let existing = directory.join("history.tmp.existing");
        std::fs::write(&existing, b"keep").unwrap();
        let existing_error = create_private_temporary_file(&existing).unwrap_err();
        assert_eq!(existing_error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&existing).unwrap(), b"keep");

        let created = directory.join("history.tmp.created");
        let file = create_private_temporary_file(&created).unwrap();
        drop(file);
        let mode = std::fs::metadata(&created).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "独占创建的临时文件应为 0600");
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// FTS5 索引缺失或与内存不一致时搜索必须返回稳定错误并在重开后自动修复
    #[test]
    fn search_returns_stable_error_when_fts_index_missing_or_inconsistent() {
        let path = test_path();
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new(
                "secret-body rust guide",
                Some(SourceApp {
                    process_name: "Editor".into(),
                    display_name: None,
                }),
                1_000,
            ))
            .unwrap();
        let sqlite_path = sqlite_history_path(&path);
        let query = SearchQuery {
            text: "rust".into(),
            offset: 0,
            limit: 10,
            kind: None,
            pinned_filter: PinnedFilter::All,
        };
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection.execute("DROP TABLE clips_fts", []).unwrap();
        }

        let error = history.search(&query).unwrap_err();
        assert_eq!(error.code, "history_search_failed");
        assert_eq!(error.message, "历史搜索索引不可用");
        assert!(!error.message.contains("secret-body"));
        assert!(!error.message.contains('/'));
        assert_eq!(history.search_fts_query_count(), 0);
        let empty = history
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(empty.total, 1);
        drop(history);

        let mut repaired = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(repaired.startup_degradation(), None);
        assert_fts_index_matches_memory(&repaired);
        let page = repaired.search(&query).unwrap();
        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(repaired.search_fts_query_count(), 1);

        {
            let connection = Connection::open(&sqlite_path).unwrap();
            connection.execute("DELETE FROM clips_fts", []).unwrap();
        }
        let error = repaired.search(&query).unwrap_err();
        assert_eq!(error.code, "history_search_failed");
        assert_eq!(repaired.search_fts_query_count(), 1);
        drop(repaired);
        cleanup_test_history(&path);
    }

    /// 只读目录下旧版 FTS5 索引无法迁移时搜索应返回稳定错误，恢复权限后重开可自愈
    #[cfg(unix)]
    #[test]
    fn read_only_legacy_schema_search_returns_stable_error_until_migration() {
        use std::os::unix::fs::PermissionsExt;

        let directory = std::env::temp_dir().join(format!(
            "lumaclip-history-fts-readonly-{}-{}",
            std::process::id(),
            TEST_PATH_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("history");
        let now = 10_000;
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::new("legacy rust guide", None, 1_000))
                .unwrap();
        }
        let sqlite_path = sqlite_history_path(&path);
        {
            let connection = Connection::open(&sqlite_path).unwrap();
            replace_with_legacy_fts_table(&connection, 0, &[(1, "legacy rust guide")]);
        }
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
        let opened = PersistentHistory::open_with_clock(&path, FixedClock(now));
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut history = opened.expect("只读目录不应阻止历史打开");
        assert!(history.startup_degradation().is_some());
        assert_eq!(history.records().len(), 1);

        let query = SearchQuery {
            text: "rust".into(),
            offset: 0,
            limit: 10,
            kind: None,
            pinned_filter: PinnedFilter::All,
        };
        let error = history.search(&query).unwrap_err();
        assert_eq!(error.code, "history_search_failed");
        assert!(!error.message.contains("legacy rust guide"));
        drop(history);

        let mut migrated = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(migrated.startup_degradation(), None);
        assert_fts_index_matches_memory(&migrated);
        let page = migrated.search(&query).unwrap();
        assert_eq!(
            page.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(migrated.search_fts_query_count(), 1);
        drop(migrated);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// 增量事务中途失败时必须回滚同一事务中已执行的删除与索引变更
    #[test]
    fn incremental_transaction_rolls_back_prior_deletes_on_failure() {
        let path = test_path();
        let now = 4_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("old", None, 1_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("recent", None, 2_000))
            .unwrap();
        history.set_retention_policy(RetentionPolicy::new(1, 30_000));
        let before_records = history.records().to_vec();
        let before_first_representations = history.representations(1).unwrap();
        let before_representations = history.representations(2).unwrap();

        let sqlite_path = sqlite_history_path(&path);
        let connection = Connection::open(&sqlite_path).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_gamma_insert BEFORE INSERT ON clips
                 WHEN NEW.id = 3
                 BEGIN
                   SELECT RAISE(ABORT, 'forced incremental failure');
                 END;",
            )
            .unwrap();

        let error = history
            .capture(&ClipboardObservation::new("gamma", None, 3_000))
            .unwrap_err();

        assert_eq!(error.code, "history_write_failed");
        assert_eq!(history.records(), before_records.as_slice());
        assert_eq!(history.representations(2).unwrap(), before_representations);
        assert_eq!(
            history.representations(1).unwrap(),
            before_first_representations
        );
        assert_eq!(history.representations(3).unwrap(), None);

        let mut stored_ids = connection
            .prepare("SELECT id FROM clips ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        stored_ids.sort_unstable();
        assert_eq!(stored_ids, [1, 2]);
        let mut fts_ids = connection
            .prepare("SELECT CAST(clip_id AS INTEGER) FROM clips_fts ORDER BY 1")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        fts_ids.sort_unstable();
        assert_eq!(fts_ids, [1, 2]);
        let representation_owners = connection
            .prepare("SELECT DISTINCT clip_id FROM representations ORDER BY clip_id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(representation_owners, [1, 2]);

        connection
            .execute("DROP TRIGGER fail_gamma_insert", [])
            .unwrap();
        drop(connection);

        assert!(matches!(
            history
                .capture(&ClipboardObservation::new("gamma", None, 3_000))
                .unwrap(),
            CaptureResult::Added(record) if record.id == 3
        ));
        assert_eq!(
            history
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [3]
        );
        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), history.records());
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// 权威提交成功后的镜像失败必须报告操作成功，并在重开时保留与修复派生数据
    #[test]
    fn successful_sqlite_commit_survives_mirror_failure_and_repairs_mirror() {
        let path = test_path();
        let now = 10_000;
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("repeat".into()),
            ClipboardRepresentation::Html("<b>repeat</b>".into()),
        ]);
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("old", None, 1_000))
            .unwrap();
        history
            .capture_with_representations(&ClipboardObservation::with_representations(
                representations.clone(),
                None,
                2_000,
            ))
            .unwrap();
        history.set_retention_policy(RetentionPolicy::new(1, 30_000));
        history.wait_for_mirror_idle();
        let representation_mirror = block_representation_mirror(&path);

        let result = history
            .capture_with_representations(&ClipboardObservation::with_representations(
                representations.clone(),
                None,
                3_000,
            ))
            .unwrap();
        history.wait_for_mirror_idle();

        assert!(matches!(
            result,
            CaptureResult::Updated(record) if record.id == 2 && record.created_at_ms == 3_000
        ));
        assert_eq!(
            history
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(
            history.representations(2).unwrap(),
            Some(representations.clone())
        );

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.startup_degradation(), None);
        assert_eq!(
            reopened
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(reopened.records()[0].created_at_ms, 3_000);
        assert_eq!(
            reopened.representations(2).unwrap(),
            Some(representations.clone())
        );
        drop(reopened);

        remove_path_if_present(&representation_mirror);
        let mut repaired = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(
            repaired.representations(2).unwrap(),
            Some(representations.clone())
        );
        drop(repaired);
        assert!(
            representations_path(&path).is_file(),
            "重新打开权威存储后应修复派生镜像"
        );

        let sqlite_path = sqlite_history_path(&path);
        remove_path_if_present(&sqlite_path);
        remove_path_if_present(&companion_path(&sqlite_path, "-wal"));
        remove_path_if_present(&companion_path(&sqlite_path, "-shm"));
        std::fs::write(&sqlite_path, b"not a sqlite database").unwrap();
        let mut fallback = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(fallback.path(), path.with_extension("recovery").as_path());
        assert_eq!(fallback.startup_degradation(), Some("history_recovered"));
        assert_eq!(
            fallback
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [2]
        );
        assert_eq!(fallback.records()[0].created_at_ms, 3_000);
        assert_eq!(
            fallback.representations(2).unwrap(),
            Some(representations.clone())
        );
        assert_eq!(
            std::fs::read(&sqlite_path).unwrap(),
            b"not a sqlite database".to_vec(),
            "恢复过程不得覆盖损坏的 SQLite 主存储"
        );
        cleanup_test_history(&path);
    }

    /// 被自身清理删除的捕获不得返回新增或更新事件，保留策略结果应持久化
    #[test]
    fn immediately_cleaned_capture_returns_ignored_and_persists_cleanup() {
        let path = test_path();
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("pinned", None, 1_000))
            .unwrap();
        history.toggle_pinned(1).unwrap();
        history.set_retention_policy(RetentionPolicy::new(0, 30_000));

        let added = history
            .capture(&ClipboardObservation::new("ephemeral", None, 2_000))
            .unwrap();

        assert_eq!(added, CaptureResult::Ignored);
        assert_eq!(
            history
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(history.representations(2).unwrap(), None);
        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), history.records());
        cleanup_test_history(&path);

        let update_path = test_path();
        let mut update_history =
            PersistentHistory::open_with_clock(&update_path, FixedClock(now)).unwrap();
        update_history
            .capture(&ClipboardObservation::new("repeat", None, 1_000))
            .unwrap();
        update_history.set_retention_policy(RetentionPolicy::new(0, 30_000));

        let updated = update_history
            .capture(&ClipboardObservation::new("repeat", None, 2_000))
            .unwrap();

        assert_eq!(updated, CaptureResult::Ignored);
        assert!(update_history.records().is_empty());
        let reopened = PersistentHistory::open_with_clock(&update_path, FixedClock(now)).unwrap();
        assert!(reopened.records().is_empty());
        cleanup_test_history(&update_path);
    }

    /// 捕获触发的清理应同时遵守固定保护、超龄和数量上限
    #[test]
    fn capture_applies_pinned_age_and_count_retention_before_commit() {
        let path = test_path();
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("oldest", None, 1_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("expired", None, 2_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("pinned", None, 3_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("recent", None, 9_900))
            .unwrap();
        history.toggle_pinned(3).unwrap();
        history.set_retention_policy(RetentionPolicy::new(2, 5_000));

        let result = history
            .capture(&ClipboardObservation::new("new", None, 10_000))
            .unwrap();

        assert!(matches!(result, CaptureResult::Added(record) if record.id == 5));
        assert_eq!(
            history
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [3, 4, 5]
        );
        assert!(history.records()[0].pinned);
        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), history.records());
        cleanup_test_history(&path);
    }

    /// 捕获触发年龄与数量清理时应返回实际淘汰标识并在 SQLite 重开后保持一致
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn capture_outcome_reports_age_and_capacity_evictions_after_reopen() {
        let path = test_path();
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("expired", None, 1_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("pinned", None, 2_000))
            .unwrap();
        history.toggle_pinned(2).unwrap();
        history
            .capture(&ClipboardObservation::new("old-unpinned", None, 6_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("recent", None, 9_500))
            .unwrap();
        history.set_retention_policy(RetentionPolicy::new(2, 5_000));

        let outcome = history
            .capture_with_representations_outcome(&ClipboardObservation::new("new", None, 10_000))
            .unwrap();

        assert!(matches!(&outcome.result, CaptureResult::Added(record) if record.id == 5));
        assert_eq!(outcome.evicted_ids, vec![1, 3]);
        assert_eq!(
            history
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [2, 4, 5]
        );
        assert!(history.records()[0].pinned);
        assert_eq!(history.representations(1).unwrap(), None);
        assert_eq!(history.representations(3).unwrap(), None);

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), history.records());
        assert_eq!(reopened.get(1).unwrap(), None);
        assert_eq!(reopened.get(3).unwrap(), None);
        assert!(reopened.get(2).unwrap().is_some_and(|record| record.pinned));
        drop(reopened);
        history.wait_for_mirror_idle();
        drop(history);
        cleanup_test_history(&path);
    }

    /// 新增或更新条目被自身保留策略立即淘汰时应返回真实淘汰标识
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn capture_outcome_reports_immediate_add_and_update_evictions() {
        let path = test_path();
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("pinned", None, 1_000))
            .unwrap();
        history.toggle_pinned(1).unwrap();
        history.set_retention_policy(RetentionPolicy::new(0, 30_000));

        let added = history
            .capture_outcome(&ClipboardObservation::new("ephemeral", None, 2_000))
            .unwrap();

        assert_eq!(added.result, CaptureResult::Ignored);
        assert_eq!(added.evicted_ids, vec![2]);
        assert_eq!(
            history
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [1]
        );
        assert_eq!(history.representations(2).unwrap(), None);
        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), history.records());
        drop(reopened);
        history.wait_for_mirror_idle();
        drop(history);

        let update_path = test_path();
        let mut update_history =
            PersistentHistory::open_with_clock(&update_path, FixedClock(now)).unwrap();
        update_history
            .capture(&ClipboardObservation::new("repeat", None, 1_000))
            .unwrap();
        update_history.set_retention_policy(RetentionPolicy::new(0, 30_000));

        let updated = update_history
            .capture_outcome(&ClipboardObservation::new("repeat", None, 2_000))
            .unwrap();

        assert_eq!(updated.result, CaptureResult::Ignored);
        assert_eq!(updated.evicted_ids, vec![1]);
        assert!(update_history.records().is_empty());
        let reopened_update =
            PersistentHistory::open_with_clock(&update_path, FixedClock(now)).unwrap();
        assert!(reopened_update.records().is_empty());
        drop(reopened_update);
        update_history.wait_for_mirror_idle();
        drop(update_history);
        cleanup_test_history(&path);
        cleanup_test_history(&update_path);
    }

    /// SQLite 提交失败时不得返回淘汰结果且内存与数据库状态必须完整回滚
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-25
    #[test]
    fn failed_capture_outcome_rolls_back_without_evicted_ids() {
        let path = test_path();
        let now = 4_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        history
            .capture(&ClipboardObservation::new("old", None, 1_000))
            .unwrap();
        history
            .capture(&ClipboardObservation::new("recent", None, 2_000))
            .unwrap();
        history.wait_for_mirror_idle();
        let before_records = history.records().to_vec();
        let before_first = history.representations(1).unwrap();
        let before_second = history.representations(2).unwrap();
        let before_next_id = history.next_id;
        history.set_retention_policy(RetentionPolicy::new(2, 30_000));

        let sqlite_path = sqlite_history_path(&path);
        let connection = Connection::open(&sqlite_path).unwrap();
        connection
            .execute_batch(
                "CREATE TRIGGER fail_outcome_insert BEFORE INSERT ON clips
                 WHEN NEW.id = 3
                 BEGIN
                   SELECT RAISE(ABORT, 'forced outcome failure');
                 END;",
            )
            .unwrap();

        let error = history
            .capture_with_representations_outcome(&ClipboardObservation::new("gamma", None, 3_000))
            .unwrap_err();

        assert_eq!(error.code, "history_write_failed");
        assert_eq!(history.records(), before_records.as_slice());
        assert_eq!(history.representations(1).unwrap(), before_first);
        assert_eq!(history.representations(2).unwrap(), before_second);
        assert_eq!(history.representations(3).unwrap(), None);
        assert_eq!(history.next_id, before_next_id);
        let stored_ids = connection
            .prepare("SELECT id FROM clips ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(stored_ids, [1, 2]);
        let mut fts_ids = connection
            .prepare("SELECT CAST(clip_id AS INTEGER) FROM clips_fts ORDER BY 1")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        fts_ids.sort_unstable();
        assert_eq!(fts_ids, [1, 2]);
        let representation_owners = connection
            .prepare("SELECT DISTINCT clip_id FROM representations ORDER BY clip_id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(representation_owners, [1, 2]);
        connection
            .execute("DROP TRIGGER fail_outcome_insert", [])
            .unwrap();
        drop(connection);

        let retried = history
            .capture_with_representations_outcome(&ClipboardObservation::new("gamma", None, 3_000))
            .unwrap();
        assert!(matches!(&retried.result, CaptureResult::Added(record) if record.id == 3));
        assert_eq!(retried.evicted_ids, vec![1]);
        assert_eq!(
            history
                .records()
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [2, 3]
        );
        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        assert_eq!(reopened.records(), history.records());
        drop(reopened);
        history.wait_for_mirror_idle();
        drop(history);
        cleanup_test_history(&path);
    }

    /// 损坏的 SQLite 主库应切换到可写恢复历史且保持原损坏字节不变
    #[test]
    fn corrupted_sqlite_recovers_to_writable_history_without_overwriting_main() {
        let path = test_path();
        let now = 1_000_000;
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("主存储内容".into()),
            ClipboardRepresentation::Html("<b>主存储内容</b>".into()),
            ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3, 4],
            },
        ]);
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture_with_representations(&ClipboardObservation::with_representations(
                    representations.clone(),
                    None,
                    now,
                ))
                .unwrap();
            history
                .set_source_app_ignored("Password Manager", true)
                .unwrap();
        }
        let sqlite_path = sqlite_history_path(&path);
        assert!(sqlite_path.exists(), "首次写入应建立 SQLite 主存储");
        remove_path_if_present(&companion_path(&sqlite_path, "-wal"));
        remove_path_if_present(&companion_path(&sqlite_path, "-shm"));
        // 破坏文件头，使只读打开成功但查询失败，模拟需要人工恢复的损坏数据库
        std::fs::write(&sqlite_path, b"not a sqlite database").unwrap();
        let corrupted = std::fs::read(&sqlite_path).unwrap();
        let recovery_path = path.with_extension("recovery");
        let recovery_sqlite_path = sqlite_history_path(&recovery_path);

        let mut recovered =
            PersistentHistory::open_with_clock(&path, FixedClock(now + 100)).unwrap();

        assert_eq!(recovered.path(), recovery_path.as_path());
        assert_eq!(recovered.startup_degradation(), Some("history_recovered"));
        assert_eq!(
            recovered
                .records()
                .iter()
                .map(|record| record.plain_text.as_deref())
                .collect::<Vec<_>>(),
            [Some("主存储内容")]
        );
        assert_eq!(
            recovered.representations(1).unwrap(),
            Some(representations.clone())
        );
        assert_eq!(
            recovered.ignored_source_apps().unwrap(),
            vec!["password manager"]
        );
        assert!(recovery_sqlite_path.exists(), "恢复历史应建立独立 SQLite");
        assert_eq!(
            std::fs::read(&sqlite_path).unwrap(),
            corrupted,
            "恢复初始化不得覆盖损坏的 SQLite 主存储"
        );

        let added = recovered
            .capture(&ClipboardObservation::new("恢复后新增", None, now + 200))
            .unwrap();
        assert!(matches!(added, CaptureResult::Added(record) if record.id == 2));
        recovered.toggle_pinned(1).unwrap();
        let temporary = recovered
            .capture(&ClipboardObservation::new("恢复后删除", None, now + 250))
            .unwrap();
        assert!(matches!(temporary, CaptureResult::Added(record) if record.id == 3));
        assert!(!recovered.delete(3).unwrap().is_empty());
        assert_eq!(
            std::fs::read(&sqlite_path).unwrap(),
            corrupted,
            "捕获、固定和删除都不得覆盖损坏的主存储"
        );
        drop(recovered);

        let mut reopened_recovery =
            PersistentHistory::open_with_clock(&recovery_path, FixedClock(now + 300)).unwrap();
        assert_eq!(reopened_recovery.path(), recovery_path.as_path());
        assert_eq!(reopened_recovery.startup_degradation(), None);
        assert_eq!(
            reopened_recovery
                .get(2)
                .unwrap()
                .and_then(|record| record.plain_text),
            Some("恢复后新增".to_owned())
        );
        assert!(reopened_recovery.get(3).unwrap().is_none());
        assert!(reopened_recovery.get(1).unwrap().unwrap().pinned);
        assert_eq!(
            reopened_recovery.representations(1).unwrap(),
            Some(representations)
        );
        drop(reopened_recovery);

        let mut reopened_main =
            PersistentHistory::open_with_clock(&path, FixedClock(now + 400)).unwrap();
        assert_eq!(reopened_main.path(), recovery_path.as_path());
        assert_eq!(
            reopened_main.startup_degradation(),
            Some("history_recovered")
        );
        assert!(reopened_main.get(2).unwrap().is_some());
        assert_eq!(
            std::fs::read(&sqlite_path).unwrap(),
            corrupted,
            "再次启动仍不得覆盖损坏的 SQLite 主存储"
        );
        drop(reopened_main);
        cleanup_test_history(&path);
    }

    /// 存在有效恢复 SQLite 时必须优先加载它而不是原始镜像
    #[test]
    fn valid_recovery_sqlite_is_preferred_over_corrupted_main_sources() {
        let path = test_path();
        let now = 10_000;
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::new("原始镜像", None, now))
                .unwrap();
        }
        let recovery_path = path.with_extension("recovery");
        {
            let mut recovery =
                PersistentHistory::open_with_clock(&recovery_path, FixedClock(now + 100)).unwrap();
            recovery
                .capture(&ClipboardObservation::new("恢复库内容", None, now + 100))
                .unwrap();
        }
        let sqlite_path = sqlite_history_path(&path);
        remove_path_if_present(&companion_path(&sqlite_path, "-wal"));
        remove_path_if_present(&companion_path(&sqlite_path, "-shm"));
        std::fs::write(&sqlite_path, b"main sqlite corrupt").unwrap();
        let corrupted_main = std::fs::read(&sqlite_path).unwrap();
        std::fs::write(&path, b"main mirror corrupt").unwrap();
        let corrupted_mirror = std::fs::read(&path).unwrap();

        let reopened = PersistentHistory::open_with_clock(&path, FixedClock(now + 200)).unwrap();

        assert_eq!(reopened.path(), recovery_path.as_path());
        assert_eq!(reopened.startup_degradation(), Some("history_recovered"));
        assert_eq!(
            reopened
                .records()
                .iter()
                .map(|record| record.plain_text.as_deref())
                .collect::<Vec<_>>(),
            [Some("恢复库内容")]
        );
        assert_eq!(std::fs::read(&sqlite_path).unwrap(), corrupted_main);
        assert_eq!(std::fs::read(&path).unwrap(), corrupted_mirror);
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// 主库与恢复库同时损坏时必须返回稳定错误且保持两者原样
    #[test]
    fn corrupted_main_and_corrupted_recovery_return_stable_error_without_overwriting() {
        let path = test_path();
        let recovery_path = path.with_extension("recovery");
        let sqlite_path = sqlite_history_path(&path);
        let recovery_sqlite_path = sqlite_history_path(&recovery_path);
        std::fs::write(&sqlite_path, b"corrupted main sqlite").unwrap();
        std::fs::write(&recovery_sqlite_path, b"corrupted recovery sqlite").unwrap();
        let main_before = std::fs::read(&sqlite_path).unwrap();
        let recovery_before = std::fs::read(&recovery_sqlite_path).unwrap();

        let error = match PersistentHistory::open_with_clock(&path, FixedClock(1_000)) {
            Ok(_) => panic!("主库与恢复库同时损坏时不应静默返回空历史"),
            Err(error) => error,
        };

        assert_eq!(error.code, "history_read_failed");
        assert!(!error.message.contains('/') && !error.message.contains('\\'));
        assert_eq!(std::fs::read(&sqlite_path).unwrap(), main_before);
        assert_eq!(
            std::fs::read(&recovery_sqlite_path).unwrap(),
            recovery_before
        );
        cleanup_test_history(&path);
    }

    /// 主库与镜像同时损坏时不得静默创建空恢复历史并宣称成功
    #[test]
    fn corrupted_main_and_corrupted_mirror_return_decode_error_without_creating_recovery() {
        let path = test_path();
        let now = 20_000;
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
            history
                .capture(&ClipboardObservation::new("原条目", None, now))
                .unwrap();
        }
        let sqlite_path = sqlite_history_path(&path);
        remove_path_if_present(&companion_path(&sqlite_path, "-wal"));
        remove_path_if_present(&companion_path(&sqlite_path, "-shm"));
        std::fs::write(&sqlite_path, b"corrupted main sqlite").unwrap();
        std::fs::write(&path, b"corrupted main mirror").unwrap();
        let main_before = std::fs::read(&sqlite_path).unwrap();
        let mirror_before = std::fs::read(&path).unwrap();
        let recovery_path = path.with_extension("recovery");
        let recovery_sqlite_path = sqlite_history_path(&recovery_path);

        let error = match PersistentHistory::open_with_clock(&path, FixedClock(now + 100)) {
            Ok(_) => panic!("主库与镜像同时损坏时不应静默返回空历史"),
            Err(error) => error,
        };

        assert_eq!(error.code, "history_decode_failed");
        assert!(!recovery_sqlite_path.exists());
        assert_eq!(std::fs::read(&sqlite_path).unwrap(), main_before);
        assert_eq!(std::fs::read(&path).unwrap(), mirror_before);
        cleanup_test_history(&path);
    }

    /// SQLite 降级日志只能输出稳定错误码，不得泄漏路径或剪切板正文
    #[test]
    fn sqlite_unavailable_log_message_redacts_paths_and_content() {
        let error = PortError::new(
            "history_read_failed",
            "无法打开 /Users/wei/private/history.sqlite: clipboard-secret-body",
        );

        let log = sqlite_unavailable_log_message(&error);

        assert!(log.contains("history_read_failed"));
        assert!(!log.contains("/Users/wei/private/history.sqlite"));
        assert!(!log.contains("clipboard-secret-body"));
        assert!(!log.contains("无法打开"));
    }

    /// 镜像降级日志只能输出稳定错误码，不得泄漏路径或剪切板正文
    #[test]
    fn mirror_sync_log_message_redacts_paths_and_content() {
        let error = PortError::new(
            "history_write_failed",
            "写入 /Users/wei/private/history.representations 失败: clipboard-secret-body",
        );

        let log = mirror_sync_log_message(&error);

        assert!(log.contains("history_write_failed"));
        assert!(!log.contains("/Users/wei/private/history.representations"));
        assert!(!log.contains("clipboard-secret-body"));
        assert!(!log.contains("写入"));
    }

    /// 恢复历史失败日志只能输出稳定错误码，不得泄漏路径或剪切板正文
    #[test]
    fn history_recovery_log_message_redacts_paths_and_content() {
        let error = PortError::new(
            "history_write_failed",
            "创建 /Users/wei/private/history.recovery.sqlite 失败: clipboard-secret-body",
        );

        let log = history_recovery_log_message(&error);

        assert!(log.contains("history_write_failed"));
        assert!(!log.contains("/Users/wei/private/history.recovery.sqlite"));
        assert!(!log.contains("clipboard-secret-body"));
        assert!(!log.contains("创建"));
    }

    /// 历史解码失败信息只保留稳定错误码，不得回显损坏行中的路径或正文
    #[test]
    fn corrupted_history_error_redacts_paths_and_content() {
        let path = test_path();
        let secret_body = "token=history-secret-body";
        let secret_path = "/Users/wei/private/notes.txt";
        std::fs::write(
            &path,
            format!("not|a|valid|history|{secret_body}|{secret_path}"),
        )
        .unwrap();

        let error = match PersistentHistory::open(&path) {
            Ok(_) => panic!("损坏历史应拒绝打开"),
            Err(error) => error,
        };

        assert_eq!(error.code, "history_decode_failed");
        assert!(error.message.contains("history_decode_failed"));
        assert!(!error.message.contains(secret_body));
        assert!(!error.message.contains(secret_path));
        assert!(!error.message.contains("字段数量不正确"));

        let _ = std::fs::remove_file(path);
    }

    /// 后台镜像写盘被阻塞时调用线程仍立即完成权威提交，放行后发布最新快照
    #[test]
    fn async_mirror_keeps_commits_non_blocking_and_publishes_latest_snapshot() {
        let path = test_path();
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        let gate = Arc::new(MirrorTestGate::default());
        history.set_mirror_test_gate(Arc::clone(&gate));

        assert!(matches!(
            history
                .capture(&ClipboardObservation::new("alpha", None, 1_000))
                .unwrap(),
            CaptureResult::Added(_)
        ));
        assert!(
            gate.wait_until_entered(Duration::from_secs(5)),
            "后台镜像线程未开始处理首次提交"
        );

        for (index, text) in ["beta", "gamma", "delta", "epsilon"].iter().enumerate() {
            assert!(matches!(
                history
                    .capture(&ClipboardObservation::new(
                        *text,
                        None,
                        2_000 + index as i64
                    ))
                    .unwrap(),
                CaptureResult::Added(_)
            ));
        }
        history.toggle_pinned(1).unwrap();
        assert!(!history.delete(3).unwrap().is_empty());
        assert!(!gate.timed_out(), "权威提交不应等待被门控阻塞的镜像写盘");

        let authoritative = read_sqlite_state(&sqlite_history_path(&path))
            .map_err(|_| ())
            .unwrap()
            .expect("SQLite 主存储应已建立");
        assert_eq!(
            authoritative
                .records
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [1, 2, 4, 5]
        );
        assert!(authoritative.records[0].pinned);

        gate.release_all();
        history.wait_for_mirror_idle();
        let mirror_records = decode_records(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(mirror_records, history.records().to_vec());
        let representations = std::fs::read_to_string(representations_path(&path)).unwrap();
        assert!(representations.contains("1|"));
        assert!(representations.contains("5|"));
        drop(history);
        cleanup_test_history(&path);
    }

    /// 高频提交期间后台待处理工作保持有界，饱和后用完整快照合并仍保留最新状态
    #[test]
    fn async_mirror_bounds_pending_work_and_coalesces_to_latest_snapshot() {
        let path = test_path();
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        let gate = Arc::new(MirrorTestGate::default());
        history.set_mirror_test_gate(Arc::clone(&gate));
        history
            .capture(&ClipboardObservation::new("anchor", None, 1_000))
            .unwrap();
        assert!(gate.wait_until_entered(Duration::from_secs(5)));

        for index in 0..40 {
            history
                .capture(&ClipboardObservation::new(
                    format!("burst-{index}"),
                    None,
                    2_000 + index,
                ))
                .unwrap();
            assert!(
                history.mirror_pending_len() <= MAX_PENDING_MIRROR_COMMANDS,
                "镜像待处理队列应保持有界"
            );
        }
        assert!(!gate.timed_out());
        gate.release_all();
        history.wait_for_mirror_idle();

        let mirror_records = decode_records(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(mirror_records.len(), 41);
        assert_eq!(mirror_records, history.records().to_vec());
        drop(history);
        cleanup_test_history(&path);
    }

    /// 超过旧 8 MiB 预算的真实增量回归：单个大对象必须走增量队列而非完整快照
    ///
    /// 该用例只证明真实大对象捕获路径超过旧 8 MiB 预算后仍保持增量入队，不代表覆盖生产 64 MiB 预算旁路
    #[test]
    fn large_mirror_mutation_over_legacy_eight_mib_budget_uses_incremental_queue() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
        let gate = Arc::new(MirrorTestGate::default());
        history.set_mirror_test_gate(Arc::clone(&gate));
        history
            .capture(&ClipboardObservation::new("anchor", None, 1_000))
            .unwrap();
        assert!(gate.wait_until_entered(Duration::from_secs(5)));

        let large_bytes = 8 * 1024 * 1024 + 1024;
        let large_text = "a".repeat(large_bytes);
        let representations = ClipboardRepresentations::from_plain_text(large_text.clone());
        history.records.push(ClipRecord {
            id: 2,
            kind: ClipKind::Text,
            preview: "large".into(),
            plain_text: Some(large_text),
            source_app: None,
            created_at_ms: 2_000,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        });
        history.representations.insert(2, representations);
        history.next_id = 3;
        history.schedule_mirror_sync(&SqliteMutation {
            clip_mutations: vec![SqliteClipMutation::Replace(2)],
            ..SqliteMutation::default()
        });

        let writer = history
            .mirror_writer
            .as_ref()
            .expect("后台镜像写入器必须存在");
        let queue = writer
            .shared
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(queue.pending.len(), 1, "大对象增量应保留在待处理队列");
        assert!(queue.snapshot.is_none(), "大对象增量不得触发完整历史快照");
        assert!(
            queue.pending_bytes > 8 * 1024 * 1024,
            "回归对象的估算字节必须超过旧 8 MiB 预算，实际为 {}",
            queue.pending_bytes
        );
        drop(queue);

        gate.release_all();
        history.wait_for_mirror_idle();
        let records_mirror = std::fs::read_to_string(&path).unwrap();
        assert!(
            records_mirror
                .lines()
                .any(|line| line.starts_with("2|text|")),
            "大对象条目必须写入兼容历史镜像"
        );
        assert!(
            std::fs::metadata(&path).unwrap().len() > large_bytes as u64 * 2,
            "大对象正文应按旧格式完整写入镜像"
        );
        let representations_mirror = std::fs::read_to_string(representations_path(&path)).unwrap();
        assert!(
            representations_mirror
                .lines()
                .any(|line| line.starts_with("2|p,")),
            "大对象表示必须写入伴随镜像"
        );
        drop(history);
        cleanup_test_history(&path);
    }

    /// 可注入小预算下验证空队列单条超预算旁路与后续超预算合并完整快照
    #[test]
    fn small_budget_mirror_queue_allows_single_oversized_and_coalesces_follow_up() {
        const SMALL_BUDGET_BYTES: usize = 16;
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
        let gate = Arc::new(MirrorTestGate::default());
        history.set_mirror_test_gate(Arc::clone(&gate));
        history.set_mirror_test_byte_limit(SMALL_BUDGET_BYTES);
        history
            .capture(&ClipboardObservation::new("anchor", None, 1_000))
            .unwrap();
        assert!(
            gate.wait_until_entered(Duration::from_secs(5)),
            "后台镜像线程未开始处理首个写盘"
        );
        assert_eq!(
            history.mirror_pending_len(),
            0,
            "首个写盘被门控阻塞时待处理队列应为空"
        );

        // 队列为空时允许单条超预算增量入队，且不生成完整快照
        history
            .capture(&ClipboardObservation::new(
                "oversized-increment",
                None,
                2_000,
            ))
            .unwrap();
        {
            let writer = history
                .mirror_writer
                .as_ref()
                .expect("后台镜像写入器必须存在");
            let queue = writer
                .shared
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert_eq!(queue.pending.len(), 1, "超预算增量应保留在待处理队列");
            assert!(queue.snapshot.is_none(), "空队列超预算旁路不得生成完整快照");
            assert!(
                queue.pending_bytes > SMALL_BUDGET_BYTES,
                "测试增量估算字节必须超过注入的小预算，实际为 {}",
                queue.pending_bytes
            );
        }

        // 后续增量使累计估算超预算时返回 Full，并按既有策略合并完整快照
        history
            .capture(&ClipboardObservation::new("second-update", None, 3_000))
            .unwrap();
        {
            let writer = history
                .mirror_writer
                .as_ref()
                .expect("后台镜像写入器必须存在");
            let queue = writer
                .shared
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            assert!(queue.pending.is_empty(), "合并完整快照后应清空待处理增量");
            assert_eq!(queue.pending_bytes, 0);
            let snapshot = queue.snapshot.as_ref().expect("超预算后必须生成完整快照");
            assert_eq!(
                snapshot.records.len(),
                3,
                "完整快照必须包含锚点与后续两次更新，不得丢失更新"
            );
            assert!(snapshot
                .records
                .iter()
                .any(|record| record.record.preview == "oversized-increment"));
            assert!(snapshot
                .records
                .iter()
                .any(|record| record.record.preview == "second-update"));
        }
        assert!(!gate.timed_out());
        gate.release_all();
        history.wait_for_mirror_idle();
        let mirror_records = decode_records(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            mirror_records.len(),
            3,
            "合并快照后镜像必须包含全部三条记录"
        );
        assert_eq!(mirror_records, history.records().to_vec());
        drop(history);
        cleanup_test_history(&path);
    }

    /// 流式镜像写入必须与旧编码逐字节一致并复用共享正文
    #[test]
    fn streaming_mirror_output_matches_legacy_encoding() {
        let path = test_path();
        let plain_text = "plain 文本 😀\nsecond".to_owned();
        let grouped = ClipboardRepresentations::from_groups([
            vec![
                ClipboardRepresentation::PlainText(plain_text.clone()),
                ClipboardRepresentation::Html("<p>hello 世界</p>".into()),
            ],
            vec![
                ClipboardRepresentation::RichText {
                    mime_type: "text/rtf".into(),
                    data: vec![0, 1, 2, 255],
                },
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: vec![137, 80, 78, 71, 0, 10],
                },
            ],
        ]);
        let files = ClipboardRepresentations::new([
            ClipboardRepresentation::File {
                name: "报告.pdf".into(),
                mime_type: Some("application/pdf".into()),
                uri: "file:///tmp/报告.pdf".into(),
            },
            ClipboardRepresentation::File {
                name: "no-mime".into(),
                mime_type: None,
                uri: "file:///tmp/no-mime".into(),
            },
            ClipboardRepresentation::Uri {
                uri: "https://example.com/a?b=c".into(),
            },
        ]);
        let records = vec![
            ClipRecord {
                id: 1,
                kind: ClipKind::Html,
                preview: "preview\n世界".into(),
                plain_text: Some(plain_text.clone()),
                source_app: Some(SourceApp {
                    process_name: "Editor".into(),
                    display_name: Some("编辑器".into()),
                }),
                created_at_ms: 123,
                last_used_at_ms: Some(456),
                pinned: true,
                sensitive: SensitiveState::Normal,
            },
            ClipRecord {
                id: 2,
                kind: ClipKind::Text,
                preview: "legacy".into(),
                plain_text: Some("legacy body".into()),
                source_app: Some(SourceApp {
                    process_name: "Legacy".into(),
                    display_name: None,
                }),
                created_at_ms: -1,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Excluded,
            },
            ClipRecord {
                id: 3,
                kind: ClipKind::FileUri,
                preview: "files".into(),
                plain_text: None,
                source_app: None,
                created_at_ms: 789,
                last_used_at_ms: Some(0),
                pinned: false,
                sensitive: SensitiveState::PendingReview,
            },
            ClipRecord {
                id: 4,
                kind: ClipKind::Text,
                preview: String::new(),
                plain_text: None,
                source_app: None,
                created_at_ms: 0,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            },
        ];
        let mut representations = HashMap::new();
        representations.insert(1, grouped.clone());
        representations.insert(3, files.clone());
        representations.insert(4, ClipboardRepresentations::default());
        let ignored_source_apps = vec!["password manager".to_owned(), "编辑器 应用".to_owned()];
        let state = MirrorState {
            records: records
                .iter()
                .map(|record| MirrorRecord::from_parts(record, representations.get(&record.id)))
                .collect(),
            representations: representations.clone(),
            ignored_source_apps: ignored_source_apps.clone(),
        };
        assert!(state.records[0].record.plain_text.is_none());
        assert_eq!(
            state.records[0].plain_text(&state.representations),
            plain_text
        );
        assert!(state.representations[&1].shares_storage_with(&grouped));
        assert!(state.records[1].record.plain_text.is_some());
        assert_eq!(
            state.records[1].plain_text(&state.representations),
            "legacy body"
        );

        write_mirror_files(&path, &state, MirrorWriteContext::default()).unwrap();
        let expected_records = encode_records(&records);
        let expected_representations = records
            .iter()
            .filter_map(|record| {
                representations
                    .get(&record.id)
                    .map(|values| format!("{}|{}", record.id, encode_representations(values)))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let expected_ignored = ignored_source_apps
            .iter()
            .map(|name| hex_encode(name))
            .collect::<Vec<_>>()
            .join("\n");
        let actual_records = std::fs::read_to_string(&path).unwrap();
        let actual_representations = std::fs::read_to_string(representations_path(&path)).unwrap();
        let actual_ignored = std::fs::read_to_string(ignored_source_path(&path)).unwrap();
        assert_eq!(actual_records, expected_records);
        assert_eq!(actual_representations, expected_representations);
        assert_eq!(actual_ignored, expected_ignored);
        // 独立冻结字面量，避免编码实现与同源 oracle 同时漂移
        const FROZEN_RECORD_2_LINE: &str =
            "2|text|6c6567616379|6c656761637920626f6479|4c6567616379||-1||0|excluded";
        const FROZEN_IGNORED_SOURCE_LINES: &str =
            "70617373776f7264206d616e61676572\ne7bc96e8be91e599a820e5ba94e794a8";
        assert_eq!(
            actual_records.lines().nth(1),
            Some(FROZEN_RECORD_2_LINE),
            "流式记录编码必须保持冻结的旧格式字面量"
        );
        assert_eq!(
            actual_ignored, FROZEN_IGNORED_SOURCE_LINES,
            "流式忽略规则编码必须保持冻结的旧格式字面量"
        );
        cleanup_test_history(&path);
    }

    /// 流式镜像取消、写入失败或替换失败时必须保留已有目标并清理临时文件
    #[test]
    fn mirror_streaming_cancellation_and_failure_clean_temporary_files() {
        let dir = test_path();
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("history");
        let original_bytes = b"existing-history-bytes";
        std::fs::write(&target, original_bytes).unwrap();

        let abort = AtomicBool::new(false);
        let cancelled = atomic_write_stream(
            &target,
            "写入历史文件失败",
            MirrorWriteContext {
                abort: Some(&abort),
                ..MirrorWriteContext::default()
            },
            |writer| {
                writer.write_all(b"partial")?;
                abort.store(true, AtomicOrdering::SeqCst);
                writer.write_all(b"after-abort")
            },
        )
        .unwrap_err();
        assert_eq!(cancelled.code, MIRROR_ABORTED_ERROR_CODE);
        assert_eq!(
            std::fs::read(&target).unwrap(),
            original_bytes,
            "取消后已有目标字节必须保持不变"
        );
        assert!(mirror_temporary_entries(&dir).is_empty());

        let failed = atomic_write_stream(
            &target,
            "写入历史文件失败",
            MirrorWriteContext::default(),
            |writer| {
                writer.write_all(b"partial")?;
                Err(io::Error::other("injected mirror failure"))
            },
        )
        .unwrap_err();
        assert_eq!(failed.code, "history_write_failed");
        assert_eq!(
            std::fs::read(&target).unwrap(),
            original_bytes,
            "注入写失败后已有目标字节必须保持不变"
        );
        assert!(mirror_temporary_entries(&dir).is_empty());

        let blocked_target = ignored_source_path(&target);
        std::fs::create_dir_all(&blocked_target).unwrap();
        let marker = blocked_target.join("keep.txt");
        std::fs::write(&marker, b"keep").unwrap();
        let rename_failed = persist_ignored_source_apps_mirror(
            &target,
            &["example".to_owned()],
            MirrorWriteContext::default(),
        )
        .unwrap_err();
        assert_eq!(rename_failed.code, "history_write_failed");
        assert!(blocked_target.is_dir());
        assert_eq!(
            std::fs::read(&marker).unwrap(),
            b"keep",
            "替换失败后原目录内容必须保持不变"
        );
        assert!(mirror_temporary_entries(&dir).is_empty());

        let pre_aborted = AtomicBool::new(true);
        let skipped = persist_records_mirror(
            &target,
            &[],
            &HashMap::new(),
            MirrorWriteContext {
                abort: Some(&pre_aborted),
                ..MirrorWriteContext::default()
            },
        )
        .unwrap_err();
        assert_eq!(skipped.code, MIRROR_ABORTED_ERROR_CODE);
        assert!(mirror_temporary_entries(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 镜像写入器提前析构时必须丢弃缓冲，不得由 BufWriter 析构自动刷盘
    #[test]
    fn mirror_file_writer_drop_discards_buffered_bytes() {
        let dir = test_path();
        std::fs::create_dir_all(&dir).unwrap();
        let temporary = dir.join("writer-drop.tmp");
        let file = std::fs::File::create(&temporary).unwrap();
        {
            let mut writer = MirrorFileWriter::new(file, None);
            writer.write_all(b"buffered-without-finish").unwrap();
            // 不调用 finish，直接析构以验证 Drop 不会把缓冲刷入文件
        }
        assert_eq!(std::fs::read(&temporary).unwrap(), b"");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 同一路径的较新发布代次生效后，旧代次写入必须被跳过且不得覆盖新镜像
    #[test]
    fn mirror_publication_ignores_stale_generation_after_newer_publish() {
        let dir = test_path();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history");
        let publication = mirror_publication_lock(&path);
        let generation_1 = publication.allocate_generation();
        let generation_2 = publication.allocate_generation();
        assert!(generation_2 > generation_1, "发布代次必须单调递增");

        let state_for = |text: &str| -> MirrorState {
            let record = ClipRecord {
                id: 1,
                kind: ClipKind::Text,
                preview: text.to_owned(),
                plain_text: Some(text.to_owned()),
                source_app: None,
                created_at_ms: 1_000,
                last_used_at_ms: None,
                pinned: false,
                sensitive: SensitiveState::Normal,
            };
            let representations = ClipboardRepresentations::from_plain_text(text.to_owned());
            let mut map = HashMap::new();
            map.insert(1, representations);
            MirrorState {
                records: vec![MirrorRecord::from_parts(&record, map.get(&1))],
                representations: map,
                ignored_source_apps: vec![format!("ignored-{text}")],
            }
        };
        let older = state_for("older");
        let newer = state_for("newer");
        let stale_overwrite = state_for("stale-overwrite");

        write_mirror_files(
            &path,
            &older,
            MirrorWriteContext {
                publication: Some(&publication),
                generation: generation_1,
                ..MirrorWriteContext::default()
            },
        )
        .unwrap();
        write_mirror_files(
            &path,
            &newer,
            MirrorWriteContext {
                publication: Some(&publication),
                generation: generation_2,
                ..MirrorWriteContext::default()
            },
        )
        .unwrap();
        // 模拟旧写入器延迟到新代次发布之后才尝试替换
        write_mirror_files(
            &path,
            &stale_overwrite,
            MirrorWriteContext {
                publication: Some(&publication),
                generation: generation_1,
                ..MirrorWriteContext::default()
            },
        )
        .unwrap();

        let records = std::fs::read_to_string(&path).unwrap();
        assert!(
            records.contains(&hex_encode("newer")),
            "较新代次的记录镜像必须保留"
        );
        assert!(
            !records.contains(&hex_encode("stale-overwrite")),
            "旧代次不得覆盖较新记录镜像"
        );
        let decoded = decode_records(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].plain_text.as_deref(), Some("newer"));
        let representations = std::fs::read_to_string(representations_path(&path)).unwrap();
        assert!(representations.contains(&hex_encode("newer")));
        assert!(!representations.contains(&hex_encode("stale-overwrite")));
        let ignored = std::fs::read_to_string(ignored_source_path(&path)).unwrap();
        assert!(ignored.contains(&hex_encode("ignored-newer")));
        assert!(!ignored.contains(&hex_encode("ignored-stale-overwrite")));
        assert!(
            mirror_temporary_entries(&dir).is_empty(),
            "被跳过的旧代次必须清理临时文件"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 旧代次已写好临时文件但尚未发布时，新代次发布后旧任务必须跳过并清理临时文件
    #[test]
    fn mirror_publication_skips_stale_writer_after_newer_generation_published() {
        let dir = test_path();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history");
        let publication = mirror_publication_lock(&path);
        let stale_generation = publication.allocate_generation();
        let newer_generation = publication.allocate_generation();
        assert!(newer_generation > stale_generation);

        let record = ClipRecord {
            id: 1,
            kind: ClipKind::Text,
            preview: "newer".to_owned(),
            plain_text: Some("newer".to_owned()),
            source_app: None,
            created_at_ms: 1_000,
            last_used_at_ms: None,
            pinned: false,
            sensitive: SensitiveState::Normal,
        };
        let representations = ClipboardRepresentations::from_plain_text("newer".to_owned());
        let mut map = HashMap::new();
        map.insert(1, representations);
        let newer = MirrorState {
            records: vec![MirrorRecord::from_parts(&record, map.get(&1))],
            representations: map,
            ignored_source_apps: vec!["ignored-newer".to_owned()],
        };

        let (temp_ready_sender, temp_ready_receiver) = mpsc::channel();
        let (release_sender, release_receiver) = mpsc::channel::<()>();
        let worker_publication = Arc::clone(&publication);
        let worker_path = path.clone();
        let stale_writer = std::thread::spawn(move || {
            atomic_write_stream(
                &worker_path,
                "写入历史文件失败",
                MirrorWriteContext {
                    publication: Some(&worker_publication),
                    generation: stale_generation,
                    ..MirrorWriteContext::default()
                },
                |writer| {
                    writer.write_all(b"stale-temp")?;
                    temp_ready_sender
                        .send(())
                        .expect("通知旧任务临时文件就绪应成功");
                    release_receiver
                        .recv_timeout(Duration::from_secs(5))
                        .expect("等待放行旧任务应成功");
                    Ok(())
                },
            )
        });
        temp_ready_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("旧任务应在发布前停在临时文件阶段");
        write_mirror_files(
            &path,
            &newer,
            MirrorWriteContext {
                publication: Some(&publication),
                generation: newer_generation,
                ..MirrorWriteContext::default()
            },
        )
        .unwrap();
        release_sender.send(()).expect("放行旧任务应成功");
        stale_writer
            .join()
            .expect("旧任务线程应正常结束")
            .expect("旧代次被跳过的写盘应视为成功");

        let records = std::fs::read_to_string(&path).unwrap();
        assert!(records.contains(&hex_encode("newer")));
        assert!(!records.contains(&hex_encode("stale-temp")));
        assert!(std::fs::read_to_string(representations_path(&path))
            .unwrap()
            .contains(&hex_encode("newer")));
        assert!(std::fs::read_to_string(ignored_source_path(&path))
            .unwrap()
            .contains(&hex_encode("ignored-newer")));
        assert!(
            mirror_temporary_entries(&dir).is_empty(),
            "被跳过的旧任务必须清理临时文件"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 流式镜像写入后删除恢复、固定状态与重启恢复语义保持一致
    #[test]
    fn streaming_mirror_preserves_delete_restore_and_reopen_semantics() {
        let path = test_path();
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("alpha body".into()),
            ClipboardRepresentation::Html("<b>alpha</b>".into()),
            ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![1, 2, 3],
            },
        ]);
        let snapshot;
        {
            let mut history =
                PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
            history
                .capture_with_representations(&ClipboardObservation::with_representations(
                    representations.clone(),
                    Some(SourceApp {
                        process_name: "Editor".into(),
                        display_name: Some("Editor".into()),
                    }),
                    1_000,
                ))
                .unwrap();
            history
                .capture(&ClipboardObservation::new("beta body", None, 2_000))
                .unwrap();
            history.toggle_pinned(1).unwrap();
            history.mark_used_at(1, 9_000).unwrap();
            snapshot = history.delete(1).unwrap();
            assert_eq!(snapshot.len(), 1);
            assert_eq!(history.restore_deleted(&snapshot).unwrap(), vec![1]);
        }
        let mirror_records = decode_records(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(mirror_records.len(), 2);
        assert_eq!(mirror_records[0].id, 1);
        assert!(mirror_records[0].pinned);
        assert_eq!(mirror_records[0].last_used_at_ms, Some(9_000));
        let mirror_representations = read_representations(&path).unwrap();
        assert_eq!(mirror_representations.len(), 2);
        assert_eq!(mirror_representations[0].1, representations);

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(11_000)).unwrap();
        assert_eq!(reopened.records().len(), 2);
        assert_eq!(reopened.representations(1).unwrap(), Some(representations));
        assert!(reopened.records()[0].pinned);
        assert_eq!(reopened.records()[0].last_used_at_ms, Some(9_000));
        drop(reopened);
        cleanup_test_history(&path);
    }

    /// 派生镜像失败不能误报权威提交失败，后续提交应重新写入并修复全部镜像
    #[test]
    fn async_mirror_failure_degrades_and_subsequent_commit_repairs_mirror() {
        let path = test_path();
        let now = 10_000;
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(now)).unwrap();
        let blocked = block_representation_mirror(&path);

        assert!(matches!(
            history
                .capture(&ClipboardObservation::new("alpha", None, 1_000))
                .unwrap(),
            CaptureResult::Added(_)
        ));
        history.wait_for_mirror_idle();
        let mirror_records = decode_records(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(mirror_records.len(), 1);
        assert!(!representations_path(&path).is_file());
        let authoritative = read_sqlite_state(&sqlite_history_path(&path))
            .map_err(|_| ())
            .unwrap()
            .expect("SQLite 主存储应已建立");
        assert_eq!(authoritative.records.len(), 1);

        remove_path_if_present(&blocked);
        assert!(matches!(
            history
                .capture(&ClipboardObservation::new("beta", None, 2_000))
                .unwrap(),
            CaptureResult::Added(_)
        ));
        history.wait_for_mirror_idle();
        let repaired = std::fs::read_to_string(representations_path(&path)).unwrap();
        assert!(repaired.contains("1|"));
        assert!(repaired.contains("2|"));
        let mirror_records = decode_records(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(mirror_records.len(), 2);
        drop(history);
        cleanup_test_history(&path);
    }

    /// 正常关闭必须等待被门控阻塞的镜像写入完成并刷出最新状态
    #[test]
    fn dropping_history_flushes_pending_mirrors_without_losing_latest_commit() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
        let gate = Arc::new(MirrorTestGate::default());
        history.set_mirror_test_gate(Arc::clone(&gate));
        history
            .capture(&ClipboardObservation::new("alpha", None, 1_000))
            .unwrap();
        assert!(
            gate.wait_until_entered(Duration::from_secs(5)),
            "后台镜像线程未开始处理首个写盘"
        );
        history
            .capture(&ClipboardObservation::new("beta", None, 2_000))
            .unwrap();
        history.toggle_pinned(1).unwrap();
        let release_gate = Arc::clone(&gate);
        let releaser = std::thread::spawn(move || {
            // 在 drop 等待期间短延迟后放行门控，验证关闭路径确实等待最新写盘完成
            std::thread::sleep(Duration::from_millis(100));
            release_gate.release_all();
        });
        drop(history);
        releaser.join().expect("释放写盘门控的线程应正常结束");
        assert!(!gate.timed_out(), "正常关闭期间门控不应因等待超时自动放行");
        let mirror_records = decode_records(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(mirror_records.len(), 2);
        assert!(mirror_records[0].pinned);
        assert!(representations_path(&path).is_file());
        cleanup_test_history(&path);
    }

    /// 后台镜像写盘卡死时关闭必须有界返回，不能无限等待写入线程
    #[test]
    fn drop_bounds_wait_when_mirror_writer_is_stuck() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
        let gate = Arc::new(MirrorTestGate::default());
        history.set_mirror_test_gate(Arc::clone(&gate));
        history
            .capture(&ClipboardObservation::new("alpha", None, 1_000))
            .unwrap();
        assert!(gate.wait_until_entered(Duration::from_secs(5)));

        let started = Instant::now();
        drop(history);
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "关闭不应无限等待被阻塞的后台镜像写入"
        );
        gate.release_all();
        cleanup_test_history(&path);
    }

    /// 删除快照必须携带完整元数据与全部表示，并能原子恢复后跨重启保留
    #[test]
    fn deleted_snapshot_restores_full_metadata_representations_and_search_index() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("undo full representation".into()),
            ClipboardRepresentation::Html("<p>undo full representation</p>".into()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: b"{\\rtf1 undo}".to_vec(),
            },
            ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![137, 80, 78, 71, 1, 2, 3],
            },
            ClipboardRepresentation::File {
                name: "report.pdf".into(),
                mime_type: Some("application/pdf".into()),
                uri: "file:///tmp/report.pdf".into(),
            },
            ClipboardRepresentation::Uri {
                uri: "https://example.com/undo".into(),
            },
        ]);
        let source = SourceApp {
            process_name: "UndoEditor".into(),
            display_name: Some("Undo Editor".into()),
        };
        assert!(matches!(
            history
                .capture(&ClipboardObservation::with_representations(
                    representations.clone(),
                    Some(source),
                    1_234,
                ))
                .unwrap(),
            CaptureResult::Added(_)
        ));
        history.mark_used_at(1, 9_876).unwrap();
        history.toggle_pinned(1).unwrap();
        let expected = history.get(1).unwrap().unwrap();

        let snapshot = history.delete(1).unwrap();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot.entries[0].record, expected);
        assert_eq!(snapshot.entries[0].representations, representations);
        assert!(history.get(1).unwrap().is_none());

        assert_eq!(history.restore_deleted(&snapshot).unwrap(), vec![1]);
        assert_eq!(history.get(1).unwrap(), Some(expected.clone()));
        assert_eq!(history.representations(1).unwrap(), Some(representations));

        // 同一旧快照再次恢复不得覆盖已经变化或重新存在的条目
        history.toggle_pinned(1).unwrap();
        assert!(history.restore_deleted(&snapshot).unwrap().is_empty());
        assert!(!history.get(1).unwrap().unwrap().pinned);

        drop(history);
        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
        let reopened_record = reopened.get(1).unwrap().unwrap();
        assert_eq!(reopened_record.created_at_ms, 1_234);
        assert_eq!(reopened_record.last_used_at_ms, Some(9_876));
        assert_eq!(
            reopened_record
                .source_app
                .as_ref()
                .unwrap()
                .display_name
                .as_deref(),
            Some("Undo Editor")
        );
        assert!(!reopened_record.pinned);
        let page = reopened
            .search(&SearchQuery {
                text: "UndoEditor".into(),
                offset: 0,
                limit: 10,
                kind: None,
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(page.total, 1);
        assert_eq!(page.items[0].id, 1);
        cleanup_test_history(&path);
    }

    /// 批量快照恢复应在单个 SQLite 事务内提交，失败时内存也不得出现半恢复
    #[test]
    fn batch_snapshot_restore_is_atomic_and_rolls_back_on_sqlite_failure() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
        for (index, text) in ["atomic one", "atomic two"].iter().enumerate() {
            let representations = ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText((*text).into()),
                ClipboardRepresentation::Html(format!("<p>{text}</p>")),
            ]);
            history
                .capture(&ClipboardObservation::with_representations(
                    representations,
                    Some(SourceApp {
                        process_name: format!("Atomic{}", index + 1),
                        display_name: None,
                    }),
                    (index as i64 + 1) * 1_000,
                ))
                .unwrap();
        }
        history.mark_used_at(2, 7_500).unwrap();
        assert!(history.toggle_pinned(1).unwrap().pinned);
        let expected_records = history.records().to_vec();
        let expected_representations = [
            history.representations(1).unwrap().unwrap(),
            history.representations(2).unwrap().unwrap(),
        ];

        let snapshot = history.delete_many(&[1, 2]).unwrap();
        assert_eq!(
            snapshot
                .entries
                .iter()
                .map(|entry| entry.record.id)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(history.restore_deleted(&snapshot).unwrap(), vec![1, 2]);
        assert_eq!(history.records(), expected_records.as_slice());
        assert_eq!(
            history.representations(1).unwrap(),
            Some(expected_representations[0].clone())
        );
        assert_eq!(
            history.representations(2).unwrap(),
            Some(expected_representations[1].clone())
        );
        let persisted = read_sqlite_state(&sqlite_history_path(&path))
            .map_err(|_| ())
            .unwrap()
            .expect("SQLite 应在恢复后存在");
        assert_eq!(
            persisted
                .records
                .iter()
                .map(|record| record.id)
                .collect::<Vec<_>>(),
            [1, 2]
        );

        let second_snapshot = history.delete_many(&[1, 2]).unwrap();
        block_sqlite_storage(&path);
        assert!(history.restore_deleted(&second_snapshot).is_err());
        assert!(history.records().is_empty());
        assert!(history.representations(1).unwrap().is_none());
        assert!(history.representations(2).unwrap().is_none());
        cleanup_test_history(&path);
    }

    /// 历史端口恢复必须拒绝非普通隐私状态的快照条目
    #[test]
    fn history_port_restore_rejects_non_normal_sensitive_snapshot() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
        history
            .capture(&ClipboardObservation::new("private snapshot", None, 1_000))
            .unwrap();
        let mut snapshot = history.delete(1).unwrap();
        snapshot.entries[0].record.sensitive = SensitiveState::Excluded;

        assert!(history.restore_deleted(&snapshot).unwrap().is_empty());
        assert!(history.get(1).unwrap().is_none());
        cleanup_test_history(&path);
    }

    /// 历史端口恢复必须整体跳过预览、纯文本或表示含敏感标记的快照
    #[test]
    fn history_port_restore_skips_content_sensitive_snapshots() {
        let assert_skipped = |label: &str, mutate: &dyn Fn(&mut DeletedHistoryEntry)| {
            let path = test_path();
            let mut history =
                PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();
            assert!(matches!(
                history
                    .capture(&ClipboardObservation::new("ordinary snapshot", None, 1_000))
                    .unwrap(),
                CaptureResult::Added(_)
            ));
            let mut snapshot = history.delete(1).unwrap();
            mutate(&mut snapshot.entries[0]);

            assert!(
                history.restore_deleted(&snapshot).unwrap().is_empty(),
                "{label} 含敏感标记时不得恢复"
            );
            assert!(
                history.records().is_empty(),
                "{label} 含敏感标记时不得写入内存记录"
            );
            assert!(
                history.representations(1).unwrap().is_none(),
                "{label} 含敏感标记时不得写入内存表示"
            );
            let persisted = read_sqlite_state(&sqlite_history_path(&path))
                .map_err(|_| ())
                .unwrap()
                .expect("SQLite 主存储应已建立");
            assert!(
                persisted.records.is_empty(),
                "{label} 含敏感标记时不得写入 SQLite 记录"
            );
            assert!(
                persisted.representations.is_empty(),
                "{label} 含敏感标记时不得写入 SQLite 表示"
            );
            cleanup_test_history(&path);
        };

        assert_skipped("预览", &|entry| {
            entry.record.preview = "password=".into();
        });
        assert_skipped("纯文本", &|entry| {
            entry.record.plain_text = Some("token=".into());
        });
        for (label, representation) in [
            (
                "纯文本表示",
                ClipboardRepresentation::PlainText("secret=".into()),
            ),
            (
                "HTML 表示",
                ClipboardRepresentation::Html("<p>token=</p>".into()),
            ),
            (
                "富文本表示",
                ClipboardRepresentation::RichText {
                    mime_type: "text/rtf".into(),
                    data: br"{\rtf1 token=}".to_vec(),
                },
            ),
            (
                "文件表示",
                ClipboardRepresentation::File {
                    name: "password=.txt".into(),
                    mime_type: Some("text/plain".into()),
                    uri: "file:///tmp/ordinary.txt".into(),
                },
            ),
            (
                "URI 表示",
                ClipboardRepresentation::Uri {
                    uri: "https://example.com/?token=".into(),
                },
            ),
        ] {
            assert_skipped(label, &|entry| {
                entry.representations = ClipboardRepresentations::new([representation.clone()]);
            });
        }
    }

    /// 验证去重身份纳入分组语义，同时保持组内与组间顺序无关
    #[test]
    fn grouped_representation_identity_preserves_item_boundaries() {
        let plain = ClipboardRepresentation::PlainText("same".into());
        let html = ClipboardRepresentation::Html("<b>same</b>".into());
        let first_png = ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3],
        };
        let second_png = ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![4, 5, 6],
        };

        let together = ClipboardRepresentations::from_groups([vec![plain.clone(), html.clone()]]);
        let separate =
            ClipboardRepresentations::from_groups([vec![plain.clone()], vec![html.clone()]]);
        assert_ne!(
            representations_identity(&together),
            representations_identity(&separate),
            "同一 item 的组合与独立 item 必须具有不同去重身份"
        );

        let first = ClipboardRepresentations::from_groups([
            vec![plain.clone(), html.clone()],
            vec![first_png.clone()],
        ]);
        let second = ClipboardRepresentations::from_groups([
            vec![first_png.clone()],
            vec![html.clone(), plain.clone()],
        ]);
        assert_eq!(
            representations_identity(&first),
            representations_identity(&second),
            "分组顺序和组内表示顺序不应影响身份"
        );

        let two_items = ClipboardRepresentations::from_groups([
            vec![first_png.clone()],
            vec![second_png.clone()],
        ]);
        let one_item =
            ClipboardRepresentations::from_groups([vec![first_png.clone(), second_png.clone()]]);
        assert_ne!(
            representations_identity(&two_items),
            representations_identity(&one_item),
            "多个同 kind 值是否属于同一 item 必须影响身份"
        );

        let legacy_forward = ClipboardRepresentations::new([
            plain.clone(),
            first_png.clone(),
            second_png.clone(),
            html.clone(),
        ]);
        let legacy_reverse = ClipboardRepresentations::new([
            html.clone(),
            second_png.clone(),
            first_png.clone(),
            plain.clone(),
        ]);
        assert_eq!(
            representations_identity(&legacy_forward),
            representations_identity(&legacy_reverse),
            "旧构造方式产生的无序等价集合仍按无序身份去重"
        );
    }

    /// 验证分组表示可经伴随文件与 SQLite 往返恢复且不同分组不会合并去重
    #[test]
    fn grouped_representations_survive_sidecar_and_sqlite_roundtrip() {
        let path = test_path();
        let png = ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3],
        };
        let tiff = ClipboardRepresentation::Image {
            mime_type: "image/tiff".into(),
            data: vec![4, 5, 6],
        };
        let html = ClipboardRepresentation::Html("<p>grouped html</p>".into());
        let rtf = ClipboardRepresentation::RichText {
            mime_type: "text/rtf".into(),
            data: br"{\rtf1 grouped rtf}".to_vec(),
        };
        let grouped = ClipboardRepresentations::from_groups([
            vec![png.clone()],
            vec![tiff.clone()],
            vec![html.clone()],
            vec![rtf.clone()],
        ]);
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
            let capture = history
                .capture_with_representations(&ClipboardObservation::with_representations(
                    grouped.clone(),
                    None,
                    100,
                ))
                .unwrap();
            assert!(matches!(capture, CaptureResult::Added(_)));
        }

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        let restored = reopened.representations(1).unwrap().unwrap();
        assert_eq!(restored, grouped);
        assert_eq!(
            restored
                .groups()
                .iter()
                .map(|group| group.len())
                .collect::<Vec<_>>(),
            vec![1, 1, 1, 1],
            "四个独立 item 的分组边界必须在两次重启往返后保持"
        );

        let merged_png_and_tiff =
            ClipboardRepresentations::from_groups([vec![png, tiff], vec![html], vec![rtf]]);
        let capture = reopened
            .capture_with_representations(&ClipboardObservation::with_representations(
                merged_png_and_tiff,
                None,
                200,
            ))
            .unwrap();
        assert!(
            matches!(capture, CaptureResult::Added(_)),
            "展平值相同但 item 分组不同的观察必须作为新条目保留"
        );
        assert_eq!(reopened.records().len(), 2);
        cleanup_test_history(&path);
    }

    /// 验证旧伴随文件无分组元数据时使用可预测的兼容分组复原策略
    #[test]
    fn legacy_sidecar_without_group_metadata_uses_inferred_groups() {
        let path = test_path();
        let png = ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![1, 2],
        };
        let tiff = ClipboardRepresentation::Image {
            mime_type: "image/tiff".into(),
            data: vec![3, 4],
        };
        let legacy_encoded = format!(
            "i,{},{};i,{},{}",
            hex_encode("image/png"),
            hex_encode_bytes(&[1, 2]),
            hex_encode("image/tiff"),
            hex_encode_bytes(&[3, 4])
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(representations_path(&path), format!("1|{legacy_encoded}\n")).unwrap();

        let stored = read_representations(&path).unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(
            stored[0].1,
            ClipboardRepresentations::new([png.clone(), tiff.clone()])
        );
        assert_eq!(
            stored[0].1.groups().len(),
            1,
            "旧格式缺少分组信息时按旧写回启发式把同族不同图片格式归为同一 item"
        );

        let explicit =
            ClipboardRepresentations::from_groups([vec![png.clone()], vec![tiff.clone()]]);
        let encoded = encode_representations(&explicit);
        let decoded = decode_representations(&encoded).unwrap();
        assert_eq!(decoded, explicit);
        assert_eq!(decoded.groups().len(), 2);
        cleanup_test_history(&path);
    }

    /// 验证固定大小摘要与精确等价比较对分组和顺序语义保持一致
    #[test]
    fn representation_digest_matches_equivalence_semantics() {
        let plain = ClipboardRepresentation::PlainText("same".into());
        let html = ClipboardRepresentation::Html("<b>same</b>".into());
        let png = ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data: vec![1, 2, 3],
        };

        let together = ClipboardRepresentations::from_groups([vec![plain.clone(), html.clone()]]);
        let separate =
            ClipboardRepresentations::from_groups([vec![plain.clone()], vec![html.clone()]]);
        assert_ne!(
            representations_digest(&together),
            representations_digest(&separate)
        );
        assert!(!representations_equivalent(&together, &separate));

        let first = ClipboardRepresentations::from_groups([
            vec![plain.clone(), html.clone()],
            vec![png.clone()],
        ]);
        let second = ClipboardRepresentations::from_groups([
            vec![png.clone()],
            vec![html.clone(), plain.clone()],
        ]);
        assert_eq!(
            representations_digest(&first),
            representations_digest(&second)
        );
        assert!(representations_equivalent(&first, &second));

        let legacy_forward =
            ClipboardRepresentations::new([plain.clone(), png.clone(), html.clone()]);
        let legacy_reverse =
            ClipboardRepresentations::new([html.clone(), png.clone(), plain.clone()]);
        assert_eq!(
            representations_digest(&legacy_forward),
            representations_digest(&legacy_reverse)
        );
        assert!(representations_equivalent(&legacy_forward, &legacy_reverse));
    }

    /// 验证摘要索引在删除、恢复、清空、保留清理和重启后仍与记录一致
    #[test]
    fn digest_index_survives_mutations_and_reopen() {
        let path = test_path();
        {
            let mut history = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
            let alpha =
                |observed_at_ms| ClipboardObservation::new("alpha-content", None, observed_at_ms);
            let beta =
                |observed_at_ms| ClipboardObservation::new("beta-content", None, observed_at_ms);

            let first = history.capture_with_representations(&alpha(100)).unwrap();
            assert!(matches!(first, CaptureResult::Added(record) if record.id == 1));
            let updated = history.capture_with_representations(&alpha(200)).unwrap();
            assert!(matches!(updated, CaptureResult::Updated(record) if record.id == 1));

            let snapshot = history.delete(1).unwrap();
            let readded = history.capture_with_representations(&alpha(300)).unwrap();
            let readded_id = match readded {
                CaptureResult::Added(record) => record.id,
                other => panic!("删除后同内容再次采集应新增条目：{other:?}"),
            };
            assert_ne!(readded_id, 1, "删除后同内容应使用新的条目标识");

            history.restore_deleted(&snapshot).unwrap();
            let restored_update = history.capture_with_representations(&alpha(400)).unwrap();
            assert!(
                matches!(restored_update, CaptureResult::Updated(record) if record.id == 1),
                "恢复删除快照后摘要索引必须重新命中原条目"
            );

            let beta_added = history.capture_with_representations(&beta(500)).unwrap();
            assert!(matches!(beta_added, CaptureResult::Added(_)));
            history.clear_history().unwrap();
            let after_clear = history.capture_with_representations(&alpha(600)).unwrap();
            let after_clear_id = match after_clear {
                CaptureResult::Added(record) => record.id,
                other => panic!("清空后同内容再次采集应新增条目：{other:?}"),
            };
            assert!(after_clear_id > readded_id);
        }

        let mut reopened = PersistentHistory::open_with_clock(&path, FixedClock(5_000)).unwrap();
        let reopened_update = reopened
            .capture_with_representations(&ClipboardObservation::new("alpha-content", None, 700))
            .unwrap();
        assert!(
            matches!(reopened_update, CaptureResult::Updated(_)),
            "重启后打开历史必须重建摘要索引并继续去重"
        );
        assert_eq!(reopened.records().len(), 1);
        cleanup_test_history(&path);
    }

    /// 验证内容类型与固定状态筛选在空查询和 FTS 查询下均与参考实现一致，并保持排序与分页
    #[test]
    fn search_combines_kind_and_pinned_filters_with_fts_ranking_and_pagination() {
        let path = test_path();
        let mut history = PersistentHistory::open_with_clock(&path, FixedClock(10_000)).unwrap();

        let text_unpinned_old = history
            .capture_with_representations(&ClipboardObservation::new(
                "alpha note body",
                None,
                1_000,
            ))
            .unwrap();
        let text_pinned_exact = history
            .capture_with_representations(&ClipboardObservation::new("alpha", None, 2_000))
            .unwrap();
        let text_unpinned_new = history
            .capture_with_representations(&ClipboardObservation::new(
                "alpha later body",
                None,
                3_000,
            ))
            .unwrap();
        let html_pinned = history
            .capture_with_representations(&ClipboardObservation::with_representations(
                ClipboardRepresentations::new([ClipboardRepresentation::Html(
                    "<p>alpha rich</p>".into(),
                )]),
                None,
                4_000,
            ))
            .unwrap();
        let html_unpinned = history
            .capture_with_representations(&ClipboardObservation::with_representations(
                ClipboardRepresentations::new([ClipboardRepresentation::Html(
                    "<p>alpha second rich</p>".into(),
                )]),
                None,
                5_000,
            ))
            .unwrap();
        let image_pinned = history
            .capture_with_representations(&ClipboardObservation::with_representations(
                ClipboardRepresentations::new([ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: b"alpha-png".to_vec(),
                }]),
                None,
                6_000,
            ))
            .unwrap();
        let file_unpinned = history
            .capture_with_representations(&ClipboardObservation::with_representations(
                ClipboardRepresentations::new([ClipboardRepresentation::File {
                    name: "alpha-doc.txt".into(),
                    mime_type: Some("text/plain".into()),
                    uri: "file:///tmp/alpha-doc.txt".into(),
                }]),
                None,
                7_000,
            ))
            .unwrap();

        let id_of = |res| match res {
            CaptureResult::Added(record) => record.id,
            other => panic!("expected added record, got {other:?}"),
        };
        let text_unpinned_old_id = id_of(text_unpinned_old);
        let text_pinned_exact_id = id_of(text_pinned_exact);
        let text_unpinned_new_id = id_of(text_unpinned_new);
        let html_pinned_id = id_of(html_pinned);
        let html_unpinned_id = id_of(html_unpinned);
        let image_pinned_id = id_of(image_pinned);
        let file_unpinned_id = id_of(file_unpinned);

        history.toggle_pinned(text_pinned_exact_id).unwrap();
        history.toggle_pinned(html_pinned_id).unwrap();
        history.toggle_pinned(image_pinned_id).unwrap();

        let all_pinned = history
            .search(&SearchQuery {
                text: String::new(),
                offset: 0,
                limit: 20,
                kind: None,
                pinned_filter: PinnedFilter::PinnedOnly,
            })
            .unwrap();
        assert_eq!(
            all_pinned
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![image_pinned_id, html_pinned_id, text_pinned_exact_id]
        );
        assert_eq!(all_pinned.total, 3);
        assert_eq!(all_pinned.next_offset, None);

        let paged_text = history
            .search(&SearchQuery {
                text: "alpha".into(),
                offset: 0,
                limit: 2,
                kind: Some(ClipKind::Text),
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(
            paged_text
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![text_pinned_exact_id, text_unpinned_new_id]
        );
        assert_eq!(paged_text.total, 3);
        assert_eq!(paged_text.next_offset, Some(2));

        let paged_text_page2 = history
            .search(&SearchQuery {
                text: "alpha".into(),
                offset: 2,
                limit: 2,
                kind: Some(ClipKind::Text),
                pinned_filter: PinnedFilter::All,
            })
            .unwrap();
        assert_eq!(
            paged_text_page2
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![text_unpinned_old_id]
        );
        assert_eq!(paged_text_page2.total, 3);
        assert_eq!(paged_text_page2.next_offset, None);

        let unpinned_html = history
            .search(&SearchQuery {
                text: "alpha".into(),
                offset: 0,
                limit: 10,
                kind: Some(ClipKind::Html),
                pinned_filter: PinnedFilter::UnpinnedOnly,
            })
            .unwrap();
        assert_eq!(
            unpinned_html
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![html_unpinned_id]
        );

        let file_only = history
            .search(&SearchQuery {
                text: "alpha".into(),
                offset: 0,
                limit: 10,
                kind: Some(ClipKind::FileUri),
                pinned_filter: PinnedFilter::UnpinnedOnly,
            })
            .unwrap();
        assert_eq!(
            file_only
                .items
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![file_unpinned_id]
        );

        let mut matrix = Vec::new();
        for text in ["", "alpha", "rich"] {
            for kind in [
                None,
                Some(ClipKind::Text),
                Some(ClipKind::Html),
                Some(ClipKind::Image),
                Some(ClipKind::FileUri),
            ] {
                for pinned_filter in [
                    PinnedFilter::All,
                    PinnedFilter::PinnedOnly,
                    PinnedFilter::UnpinnedOnly,
                ] {
                    for offset in [0, 1] {
                        matrix.push(SearchQuery {
                            text: text.into(),
                            offset,
                            limit: 2,
                            kind,
                            pinned_filter,
                        });
                    }
                }
            }
        }
        assert_search_matches_reference(&mut history, &matrix);
        cleanup_test_history(&path);
    }
}
