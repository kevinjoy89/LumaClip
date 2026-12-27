use super::{
    ApplicationService, ClipboardObservation, ClipboardObservationPort, ClipboardPort,
    ClipboardRepresentations, PortError,
};
use clipboard_domain::{ClipRecord, PasteMode, SensitiveState, SourceApp, UiEvent};

/// Windows 剪切板观察到的一次文本快照
///
/// `sequence` 对应 Windows 剪切板变化序号，平台适配层负责提供单调递增值
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsClipboardSnapshot {
    /// Windows 剪切板变化序号
    pub sequence: u64,
    /// 当前剪切板中的纯文本，没有文本表示时为 `None`
    pub plain_text: Option<String>,
    /// 产生此次变化的来源应用
    pub source_app: Option<SourceApp>,
    /// 同次观察中可用的全部内容表示
    pub representations: ClipboardRepresentations,
    /// 平台识别出的敏感状态
    pub sensitive: SensitiveState,
    /// 观察到变化时的时间戳
    pub observed_at_ms: i64,
}

impl WindowsClipboardSnapshot {
    /// 创建一次 Windows 纯文本快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param plain_text 纯文本内容
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 可交给 Windows 采集循环的快照
    pub fn text(
        sequence: u64,
        plain_text: impl Into<String>,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
    ) -> Self {
        let plain_text = plain_text.into();
        Self {
            sequence,
            plain_text: Some(plain_text.clone()),
            source_app,
            representations: ClipboardRepresentations::from_plain_text(plain_text),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建没有纯文本表示的剪切板快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @return 不会进入文本历史的快照
    pub fn without_text(sequence: u64, source_app: Option<SourceApp>, observed_at_ms: i64) -> Self {
        Self {
            sequence,
            plain_text: None,
            source_app,
            representations: ClipboardRepresentations::default(),
            sensitive: SensitiveState::Normal,
            observed_at_ms,
        }
    }

    /// 创建包含多表示和敏感状态的 Windows 快照
    ///
    /// @param sequence 剪切板变化序号
    /// @param representations 可用内容表示
    /// @param source_app 来源应用元数据
    /// @param observed_at_ms 观察时间戳
    /// @param sensitive 平台识别出的敏感状态
    /// @return 可交给 Windows 采集循环的快照
    pub fn with_representations(
        sequence: u64,
        representations: ClipboardRepresentations,
        source_app: Option<SourceApp>,
        observed_at_ms: i64,
        sensitive: SensitiveState,
    ) -> Self {
        Self {
            sequence,
            plain_text: representations.plain_text().map(str::to_owned),
            source_app,
            representations,
            sensitive,
            observed_at_ms,
        }
    }
}

/// Windows 读取协议允许携带的元数据原始字节预算
#[cfg(any(windows, test))]
const WINDOWS_PROTOCOL_METADATA_BUDGET_BYTES: usize = 64 * 1024;

/// Windows 读取协议为字段名、换行与逐字段补齐预留的固定字节开销
#[cfg(any(windows, test))]
const WINDOWS_PROTOCOL_FIELD_OVERHEAD_BYTES: usize = 1024;

/// Windows `HISTORY` 标记允许解码的最大原始字节数
#[cfg(any(windows, test))]
const WINDOWS_PROTOCOL_MAX_HISTORY_BYTES: usize = 64;

/// 计算 Windows PowerShell 字段协议的 stdout 硬上限
///
/// 内容字段共享原始对象预算，Base64 字段逐项补齐；元数据、字段名和换行使用独立固定预算，
/// 避免为了覆盖 Base64 膨胀而整体无界放宽读取器
///
/// @return Windows 读取命令允许返回的最大 stdout 字节数
#[cfg(any(windows, test))]
fn windows_protocol_read_limit() -> usize {
    crate::native_command::encoded_transport_len(crate::MAX_CLIPBOARD_OBJECT_BYTES)
        .saturating_add(crate::native_command::encoded_transport_len(
            WINDOWS_PROTOCOL_METADATA_BUDGET_BYTES,
        ))
        .saturating_add(WINDOWS_PROTOCOL_FIELD_OVERHEAD_BYTES)
}

/// Windows PowerShell 读取命令返回的固定协议字段
///
/// 仅保存协议声明字段，未知字段不建立映射，避免输出行数放大解析内存
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[cfg(any(windows, test))]
#[derive(Default)]
struct WindowsProtocolFields<'a> {
    /// 剪切板变化序号文本
    sequence: Option<&'a str>,
    /// 纯文本字段
    text: Option<&'a str>,
    /// HTML 字段
    html: Option<&'a str>,
    /// RTF 字段
    rtf: Option<&'a str>,
    /// 图片字段
    image: Option<&'a str>,
    /// 本地文件路径列表字段
    files: Option<&'a str>,
    /// 显式 URI 字段
    uri: Option<&'a str>,
    /// 来源应用字段
    source: Option<&'a str>,
    /// 剪切板历史标记字段
    history: Option<&'a str>,
    /// 敏感标记字段
    sensitive: Option<&'a str>,
}

#[cfg(any(windows, test))]
impl<'a> WindowsProtocolFields<'a> {
    /// 从行协议输出中解析固定字段
    ///
    /// @param output PowerShell 标准输出
    /// @return 固定字段集合，重复字段保留最后一次出现的值
    fn parse(output: &'a str) -> Self {
        let mut fields = Self::default();
        for line in output.lines() {
            let Some((name, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim();
            match name.trim() {
                "SEQUENCE" => fields.sequence = Some(value),
                "TEXT" => fields.text = Some(value),
                "HTML" => fields.html = Some(value),
                "RTF" => fields.rtf = Some(value),
                "IMAGE" => fields.image = Some(value),
                "FILES" => fields.files = Some(value),
                "URI" => fields.uri = Some(value),
                "SOURCE" => fields.source = Some(value),
                "HISTORY" => fields.history = Some(value),
                "SENSITIVE" => fields.sensitive = Some(value),
                _ => {}
            }
        }
        fields
    }
}

/// Windows 字段协议解码时的共享字节预算
///
/// 原始字段预算限制多个 Base64 字段解码后的合计大小，表示预算限制派生表示物化后的
/// 完整数据量并计入固定 MIME 开销，两个计数器均从对象原始字节上限开始扣减
///
/// @author LumaClip Contributors
/// @since 2026-12-25
#[cfg(any(windows, test))]
#[derive(Debug)]
struct WindowsProtocolBudget {
    /// 原始字段字节剩余预算
    raw_remaining: usize,
    /// 解码表示内容剩余预算
    representation_remaining: usize,
}

#[cfg(any(windows, test))]
impl WindowsProtocolBudget {
    /// 创建共享字节预算
    ///
    /// @param limit 单个剪切板对象的原始字节上限
    /// @return 尚未扣除任何字节的预算
    fn new(limit: usize) -> Self {
        Self {
            raw_remaining: limit,
            representation_remaining: limit,
        }
    }

    /// 在解码 Base64 字段前扣除原始字节预算
    ///
    /// @param bytes 字段解码后的原始字节数
    /// @return 预算足够时返回 `Ok(())`
    /// @throws PortError 超出共享原始字节预算时返回
    fn charge_raw(&mut self, bytes: usize) -> Result<(), PortError> {
        charge_windows_budget(&mut self.raw_remaining, bytes)
    }

    /// 在构造内容表示前扣除表示内容预算
    ///
    /// @param bytes 当前表示需要保留的完整字节数
    /// @return 预算足够时返回 `Ok(())`
    /// @throws PortError 超出共享表示预算时返回
    fn charge_representation(&mut self, bytes: usize) -> Result<(), PortError> {
        charge_windows_budget(&mut self.representation_remaining, bytes)
    }
}

/// 构造 Windows 剪切板对象超限错误
///
/// @return 稳定的大小限制错误
#[cfg(any(windows, test))]
fn windows_protocol_size_limit_error() -> PortError {
    PortError::new(
        crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
        "剪切板对象超过大小上限",
    )
}

/// 从共享预算中扣除指定字节数
///
/// @param remaining 当前剩余预算
/// @param bytes 本次需要扣除的字节数
/// @return 预算足够时返回 `Ok(())`
/// @throws PortError 预算不足时返回
#[cfg(any(windows, test))]
fn charge_windows_budget(remaining: &mut usize, bytes: usize) -> Result<(), PortError> {
    let next = remaining
        .checked_sub(bytes)
        .ok_or_else(windows_protocol_size_limit_error)?;
    *remaining = next;
    Ok(())
}

/// 在共享原始字节预算内解码一个 Base64 字段
///
/// @param value 协议字段值
/// @param budget 当前对象的共享字节预算
/// @return 字段存在时返回解码后的原始字节
/// @throws PortError 字段不是有效 Base64 或超出原始字节预算时返回
#[cfg(any(windows, test))]
fn decode_windows_raw_field(
    value: Option<&str>,
    budget: &mut WindowsProtocolBudget,
) -> Result<Option<Vec<u8>>, PortError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let decoded_len = crate::native_command::decoded_transport_len(value).ok_or_else(|| {
        PortError::new("clipboard_read_failed", "Windows 剪切板字段不是有效 Base64")
    })?;
    budget.charge_raw(decoded_len)?;
    crate::native_command::decode_transport_bytes(value)
        .map(Some)
        .ok_or_else(|| PortError::new("clipboard_read_failed", "Windows 剪切板字段不是有效 Base64"))
}

/// 在共享原始字节预算内解码一个 UTF-8 文本字段
///
/// @param value 协议字段值
/// @param budget 当前对象的共享字节预算
/// @return 字段存在时返回解码文本
/// @throws PortError 字段不是有效 Base64、不是 UTF-8 或超出原始字节预算时返回
#[cfg(any(windows, test))]
fn decode_windows_text_field(
    value: Option<&str>,
    budget: &mut WindowsProtocolBudget,
) -> Result<Option<String>, PortError> {
    let Some(bytes) = decode_windows_raw_field(value, budget)? else {
        return Ok(None);
    };
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| PortError::new("clipboard_read_failed", "Windows 剪切板字段不是有效 UTF-8"))
}

/// 在固定元数据预算内解码 Windows 来源应用字段
///
/// @param value 协议中的来源应用字段
/// @return 可识别时返回来源应用元数据
/// @throws PortError 字段不是有效 Base64、不是 UTF-8 或超出元数据预算时返回
#[cfg(any(windows, test))]
fn decode_windows_source(value: Option<&str>) -> Result<Option<SourceApp>, PortError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let decoded_len = crate::native_command::decoded_transport_len(value).ok_or_else(|| {
        PortError::new("clipboard_read_failed", "Windows 剪切板字段不是有效 Base64")
    })?;
    if decoded_len > WINDOWS_PROTOCOL_METADATA_BUDGET_BYTES {
        return Err(windows_protocol_size_limit_error());
    }
    let bytes = crate::native_command::decode_transport_bytes(value).ok_or_else(|| {
        PortError::new("clipboard_read_failed", "Windows 剪切板字段不是有效 Base64")
    })?;
    let name = String::from_utf8(bytes)
        .map_err(|_| PortError::new("clipboard_read_failed", "Windows 剪切板字段不是有效 UTF-8"))?;
    Ok(crate::native_command::source_app_from_name(&name))
}

/// 解码 Windows PowerShell 返回的字段协议
///
/// @param output 以换行分隔的 `NAME=BASE64` 字段
/// @param observed_at_ms 观察时间戳
/// @return 至少存在一个受支持表示时返回平台快照
/// @throws PortError 字段不是有效 Base64、UTF-8 或超出对象预算时返回
#[cfg(any(windows, test))]
fn decode_windows_snapshot(
    output: &str,
    observed_at_ms: i64,
) -> Result<WindowsClipboardSnapshot, PortError> {
    decode_windows_snapshot_with_budget(output, observed_at_ms, crate::MAX_CLIPBOARD_OBJECT_BYTES)
}

/// 在指定原始字节上限内解码 Windows PowerShell 字段协议
///
/// @param output 以换行分隔的 `NAME=BASE64` 字段
/// @param observed_at_ms 观察时间戳
/// @param limit 原始字段与解码表示各自允许使用的共享字节上限
/// @return 至少存在一个受支持表示时返回平台快照
/// @throws PortError 字段不是有效 Base64、UTF-8 或超出对象预算时返回
#[cfg(any(windows, test))]
fn decode_windows_snapshot_with_budget(
    output: &str,
    observed_at_ms: i64,
    limit: usize,
) -> Result<WindowsClipboardSnapshot, PortError> {
    if output.len() > windows_protocol_read_limit() {
        return Err(windows_protocol_size_limit_error());
    }
    let fields = WindowsProtocolFields::parse(output);
    let mut budget = WindowsProtocolBudget::new(limit);
    let mut values = Vec::new();

    let plain_text =
        decode_windows_text_field(fields.text, &mut budget)?.filter(|text| !text.is_empty());
    if let Some(text) = plain_text.as_ref() {
        budget.charge_representation(text.len())?;
        values.push(super::ClipboardRepresentation::PlainText(text.clone()));
    }
    let html = decode_windows_text_field(fields.html, &mut budget)?.filter(|html| !html.is_empty());
    if let Some(html) = html.as_ref() {
        budget.charge_representation(html.len())?;
        values.push(super::ClipboardRepresentation::Html(html.clone()));
    }
    if let Some(data) =
        decode_windows_raw_field(fields.rtf, &mut budget)?.filter(|data| !data.is_empty())
    {
        budget.charge_representation("text/rtf".len().saturating_add(data.len()))?;
        values.push(super::ClipboardRepresentation::RichText {
            mime_type: "text/rtf".into(),
            data,
        });
    }
    if let Some(data) =
        decode_windows_raw_field(fields.image, &mut budget)?.filter(|data| !data.is_empty())
    {
        budget.charge_representation("image/png".len().saturating_add(data.len()))?;
        values.push(super::ClipboardRepresentation::Image {
            mime_type: "image/png".into(),
            data,
        });
    }
    if let Some(paths) = decode_windows_text_field(fields.files, &mut budget)?
        .filter(|paths| !paths.trim().is_empty())
    {
        let parsed = crate::native_command::parse_path_list_with_budget(&paths, |bytes| {
            budget.charge_representation(bytes).is_ok()
        })
        .ok_or_else(windows_protocol_size_limit_error)?;
        values.extend(parsed);
    }

    let uri_value = decode_windows_text_field(fields.uri, &mut budget)?;
    let mut has_explicit_uri = false;
    if let Some(value) = uri_value.as_deref() {
        for uri in value.lines().map(str::trim).filter(|line| !line.is_empty()) {
            budget.charge_representation(uri.len())?;
            values.push(super::ClipboardRepresentation::Uri {
                uri: uri.to_owned(),
            });
            has_explicit_uri = true;
        }
    }
    if !has_explicit_uri {
        if let Some(uri) = html
            .as_deref()
            .and_then(extract_windows_uri_from_html)
            .or_else(|| plain_text.as_deref().and_then(normalize_windows_uri))
        {
            budget.charge_representation(uri.len())?;
            values.push(super::ClipboardRepresentation::Uri { uri });
        }
    }
    if values.is_empty() {
        return Err(PortError::new(
            "clipboard_read_failed",
            "当前 Windows 剪切板没有可支持的表示",
        ));
    }

    let sensitive = windows_protocol_is_sensitive(&fields);
    let sequence = fields
        .sequence
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value != 0)
        .unwrap_or_else(|| crate::native_command::sequence(output));
    let source_app = decode_windows_source(fields.source)?;
    Ok(WindowsClipboardSnapshot::with_representations(
        sequence,
        super::ClipboardRepresentations::new(values),
        source_app,
        observed_at_ms,
        if sensitive {
            SensitiveState::Excluded
        } else {
            SensitiveState::Normal
        },
    ))
}

/// 判断 Windows PowerShell 字段协议是否声明了敏感剪切板来源
///
/// `HISTORY` 携带 `CanIncludeInClipboardHistory` 原始字节，只有明确允许进入历史的值
/// 才视为普通内容；`SENSITIVE` 字段出现无法识别的取值时同样保守排除
///
/// @param fields PowerShell 返回的固定字段集合
/// @return 需要排除采集时返回 `true`
#[cfg(any(windows, test))]
fn windows_protocol_is_sensitive(fields: &WindowsProtocolFields<'_>) -> bool {
    if let Some(value) = fields.history {
        let allowed = crate::native_command::decoded_transport_len(value)
            .filter(|length| *length <= WINDOWS_PROTOCOL_MAX_HISTORY_BYTES)
            .and_then(|_| crate::native_command::decode_transport_bytes(value))
            .and_then(|bytes| crate::native_command::pasteboard_history_allowed(&bytes))
            .unwrap_or(false);
        if !allowed {
            return true;
        }
    }
    match fields.sensitive {
        None => false,
        Some(value) => {
            let value = value.trim();
            !["0", "false", "no", "off"]
                .iter()
                .any(|allowed| value.eq_ignore_ascii_case(allowed))
        }
    }
}

/// 从 HTML 片段中提取第一个可用的绝对 URI
///
/// 优先读取 `<a>` 标签的 `href` 属性，避免把正文中的普通链接文本误判为 URI
///
/// @param html 剪切板携带的 HTML 片段
/// @return 找到有效绝对 URI 时返回规范化 URI，否则返回 `None`
#[cfg(any(windows, test))]
fn extract_windows_uri_from_html(html: &str) -> Option<String> {
    let bytes = html.as_bytes();
    let mut index = 0;
    // 逐字符扫描标签起始位置，只关心以 '<' 开头的片段
    while let Some(relative_open) = bytes[index..].iter().position(|value| *value == b'<') {
        let tag_start = index + relative_open;
        let mut cursor = tag_start + 1;
        if cursor >= bytes.len() {
            break;
        }
        // 注释、声明与处理指令都不可能是链接标签，整段跳过去
        if bytes[cursor] == b'!' {
            if bytes[cursor..].starts_with(b"<!--") {
                if let Some(relative_close) = html[cursor + 4..].find("-->") {
                    index = cursor + 4 + relative_close + 3;
                    continue;
                }
                // 注释没有闭合时后续内容都不可信，直接放弃本次解析
                break;
            }
            index = cursor + 1;
            continue;
        }
        // 闭合标签与 XML 处理指令同样跳过
        if bytes[cursor] == b'/' || bytes[cursor] == b'?' {
            index = cursor + 1;
            continue;
        }
        // 读取标签名，只有 a 标签才可能携带目标链接
        let name_start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_alphabetic() {
            cursor += 1;
        }
        if cursor == name_start
            || !bytes[name_start..cursor].eq_ignore_ascii_case(b"a")
            || !bytes
                .get(cursor)
                .is_some_and(|value| value.is_ascii_whitespace() || *value == b'>')
        {
            // 非 a 标签或缺少属性分隔符，从当前游标继续找下一个 '<'
            index = cursor.max(tag_start + 1);
            continue;
        }
        // 跳到标签结束位置，引号内的 '>' 属于属性值不构成标签结尾
        let mut quote = None;
        while cursor < bytes.len() {
            let value = bytes[cursor];
            if let Some(active_quote) = quote {
                if value == active_quote {
                    quote = None;
                }
            } else if value == b'"' || value == b'\'' {
                quote = Some(value);
            } else if value == b'>' {
                break;
            }
            cursor += 1;
        }
        // 标签在输入结束前没有闭合，剩余内容无法构成完整链接
        if cursor >= bytes.len() {
            break;
        }
        if let Some(uri) = extract_windows_href_from_attributes(&html[name_start + 1..cursor]) {
            return Some(uri);
        }
        index = cursor + 1;
    }
    None
}

/// 从 `<a>` 标签属性中解析 `href` 指向的绝对 URI
///
/// @param attributes `<a>` 标签名之后的属性文本
/// @return 找到有效绝对 URI 时返回解码实体的 URI，否则返回 `None`
#[cfg(any(windows, test))]
fn extract_windows_href_from_attributes(attributes: &str) -> Option<String> {
    let bytes = attributes.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && bytes[index] != b'='
            && bytes[index] != b'/'
        {
            index += 1;
        }
        let name_end = index;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if bytes.get(index) != Some(&b'=') {
            continue;
        }
        let is_href = attributes[name_start..name_end].eq_ignore_ascii_case("href");
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            return None;
        }
        let (value_start, value_end, next_index) = if bytes[index] == b'"' || bytes[index] == b'\''
        {
            let quote = bytes[index];
            index += 1;
            let value_start = index;
            while index < bytes.len() && bytes[index] != quote {
                index += 1;
            }
            if index >= bytes.len() {
                return None;
            }
            (value_start, index, index + 1)
        } else {
            let value_start = index;
            while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            (value_start, index, index)
        };
        if is_href {
            let decoded = attributes[value_start..value_end].replace("&amp;", "&");
            if let Some(uri) = normalize_windows_uri(&decoded) {
                return Some(uri);
            }
        }
        index = next_index;
    }
    None
}

/// 校验并规范化可作为独立 URI 表示的文本
///
/// 仅接受带有效 scheme 且不含空白或控制字符的绝对 URI，避免把普通文本或 Windows 盘符路径误判为 URI
///
/// @param value 候选 URI 文本
/// @return 可安全作为 URI 表示时返回去除首尾空白后的 URI，否则返回 `None`
#[cfg(any(windows, test))]
fn normalize_windows_uri(value: &str) -> Option<String> {
    let uri = value.trim();
    if uri.is_empty()
        || uri
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return None;
    }
    let (scheme, remainder) = uri.split_once(':')?;
    let mut characters = scheme.chars();
    let first = characters.next()?;
    if scheme.len() < 2
        || remainder.is_empty()
        || !first.is_ascii_alphabetic()
        || !characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        })
    {
        return None;
    }
    Some(uri.to_owned())
}

/// 将多条表示编码为 Windows PowerShell 可一次写入的字段协议
///
/// @param representations 当前条目的全部表示
/// @return 以换行分隔的 `NAME=BASE64` 负载
#[cfg(any(windows, test))]
fn encode_windows_write_payload(representations: &super::ClipboardRepresentations) -> String {
    let mut lines = Vec::new();
    let mut uris = Vec::new();
    let mut files = Vec::new();
    let mut image_written = false;
    for value in representations.iter() {
        match value {
            super::ClipboardRepresentation::PlainText(text) => {
                lines.push(encoded_windows_text_field("TEXT", text));
            }
            super::ClipboardRepresentation::Html(html) => {
                lines.push(encoded_windows_text_field("HTML", html));
            }
            super::ClipboardRepresentation::RichText { mime_type, data }
                if mime_type.eq_ignore_ascii_case("text/rtf") =>
            {
                lines.push(encoded_windows_bytes_field("RTF", data));
            }
            super::ClipboardRepresentation::Image { mime_type, data }
                if !image_written
                    && (mime_type.eq_ignore_ascii_case("image/png")
                        || mime_type.eq_ignore_ascii_case("image/jpeg")
                        || mime_type.eq_ignore_ascii_case("image/tiff")
                        || mime_type.eq_ignore_ascii_case("image/bmp")) =>
            {
                image_written = true;
                lines.push(encoded_windows_bytes_field("IMAGE", data));
            }
            super::ClipboardRepresentation::File { uri, .. } => {
                if let Some(path) = crate::native_command::local_path_from_file_uri(uri) {
                    files.push(path);
                }
            }
            super::ClipboardRepresentation::Uri { uri } if !uri.trim().is_empty() => {
                uris.push(uri.as_str());
            }
            _ => {}
        }
    }
    if !files.is_empty() {
        lines.push(encoded_windows_text_field("FILES", &files.join("\n")));
    }
    if !uris.is_empty() {
        let uri_payload = uris.join("\n");
        lines.push(encoded_windows_text_field("URI", &uri_payload));
        if representations.plain_text().is_none() {
            lines.push(encoded_windows_text_field("TEXT", &uri_payload));
        }
    }
    lines.join("\n")
}

/// 编码一个文本字段
///
/// @param name 协议字段名
/// @param value 字段文本
/// @return 可发送给 PowerShell 的字段
#[cfg(any(windows, test))]
fn encoded_windows_text_field(name: &str, value: &str) -> String {
    encoded_windows_bytes_field(name, value.as_bytes())
}

/// 编码一个二进制字段
///
/// @param name 协议字段名
/// @param value 字段字节
/// @return 可发送给 PowerShell 的字段
#[cfg(any(windows, test))]
fn encoded_windows_bytes_field(name: &str, value: &[u8]) -> String {
    format!(
        "{name}={}",
        crate::native_command::encode_transport_bytes(value)
    )
}

/// 解析 PowerShell 返回的 Windows 前台窗口与进程标识
///
/// @param output PowerShell 脚本的标准输出，格式为 `<HWND> <PID>`
/// @return 前台窗口句柄和可确认的进程标识，无法确认 PID 时为 `None`
/// @throws PortError 未返回有效非零窗口句柄时返回
#[cfg(any(windows, test))]
fn parse_windows_foreground_output(output: &str) -> Result<(String, Option<u32>), PortError> {
    let mut parts = output.split_whitespace();
    let window = parts.next().ok_or_else(|| {
        PortError::new(
            "foreground_capture_failed",
            "PowerShell 未返回当前 Windows 前台窗口",
        )
    })?;
    if window == "0" || !window.chars().all(|value| value.is_ascii_digit()) {
        return Err(PortError::new(
            "foreground_capture_failed",
            "PowerShell 未返回当前 Windows 前台窗口",
        ));
    }
    let window_pid = parts
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|pid| *pid != 0);
    Ok((window.to_owned(), window_pid))
}

/// 决定是否保存捕获到的 Windows 前台窗口
///
/// 当前窗口属于 LumaClip 自身时保留已有外部目标；首次即自身或无法确认外部 PID 时
/// 失败关闭且不写入自身
///
/// @param existing 已保存的外部窗口句柄
/// @param own_pid 当前 LumaClip 进程标识
/// @param window 当前前台窗口句柄
/// @param window_pid 当前前台窗口的进程标识，无法确认时为 `None`
/// @return 更新后应保存的外部窗口句柄
/// @throws PortError 首次捕获到自身或无法确认外部 PID 时返回
#[cfg(any(windows, test))]
fn decide_windows_foreground_window(
    existing: Option<&str>,
    own_pid: u32,
    window: &str,
    window_pid: Option<u32>,
) -> Result<Option<String>, PortError> {
    match window_pid {
        Some(pid) if pid == own_pid => {
            if existing.is_some() {
                Ok(existing.map(str::to_owned))
            } else {
                Err(PortError::new(
                    "foreground_capture_failed",
                    "当前前台窗口是 LumaClip 自身，且没有可保留的外部目标",
                ))
            }
        }
        Some(_) => Ok(Some(window.to_owned())),
        None => Err(PortError::new(
            "foreground_capture_failed",
            "无法确认当前 Windows 前台窗口的进程标识",
        )),
    }
}

/// 应用一次 Windows 前台窗口捕获结果并保持失败关闭
///
/// 捕获失败、输出解析失败或无法确认 PID 时清空旧目标，避免后续自动粘贴恢复到过期窗口；
/// 仅在确认外部窗口或成功确认自身并保留既有外部目标时更新状态
///
/// @param current 已保存的外部窗口句柄
/// @param own_pid 当前 LumaClip 进程标识
/// @param captured 捕获并解析出的窗口句柄与可选进程标识，或捕获错误
/// @return 状态已更新时返回 `Ok(())`
/// @throws PortError 捕获失败、无法确认 PID 或首次捕获到自身时返回
#[cfg(any(windows, test))]
fn apply_windows_foreground_capture(
    current: &mut Option<String>,
    own_pid: u32,
    captured: Result<(String, Option<u32>), PortError>,
) -> Result<(), PortError> {
    let next = captured.and_then(|(window, window_pid)| {
        decide_windows_foreground_window(current.as_deref(), own_pid, &window, window_pid)
    });
    match next {
        Ok(window) => {
            *current = window;
            Ok(())
        }
        Err(error) => {
            *current = None;
            Err(error)
        }
    }
}

/// Windows 平台 API 的最小抽象
///
/// 真实 Windows 实现可以在 `cfg(windows)` 模块中接入原生 API，应用服务和测试只依赖此端口
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub trait WindowsClipboardApi: Send {
    /// 等待并读取下一次剪切板变化
    ///
    /// @return 剪切板快照
    /// @throws PortError 平台 API 读取失败时返回
    fn next_change(&mut self) -> Result<WindowsClipboardSnapshot, PortError>;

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
}

/// Windows 文本剪切板端口适配器
///
/// 该适配器只处理纯文本表示，原生平台句柄由 `WindowsClipboardApi` 注入
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct WindowsTextClipboardAdapter<A> {
    api: A,
}

impl<A> WindowsTextClipboardAdapter<A> {
    /// 使用平台 API 创建文本剪切板适配器
    ///
    /// @param api Windows 平台 API 抽象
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
    pub fn next_change(&mut self) -> Result<WindowsClipboardSnapshot, PortError>
    where
        A: WindowsClipboardApi,
    {
        self.api.next_change()
    }
}

impl<A> ClipboardPort for WindowsTextClipboardAdapter<A>
where
    A: WindowsClipboardApi,
{
    fn write(&mut self, record: &ClipRecord, mode: PasteMode) -> Result<(), PortError> {
        let text = record.plain_text.as_deref().ok_or_else(|| {
            PortError::new(
                "plain_text_unavailable",
                "当前 Windows 文本端口无法写回该条目的纯文本表示",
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

/// Windows 文本采集循环
///
/// 每个变化序号最多交给应用服务一次，暂停期间的变化会被消费且不会恢复后补录
///
/// @author LumaClip Contributors
/// @since 2026-12-23
pub struct WindowsTextCapture<A> {
    adapter: WindowsTextClipboardAdapter<A>,
    last_sequence: Option<u64>,
}

impl<A> WindowsTextCapture<A>
where
    A: WindowsClipboardApi,
{
    /// 创建 Windows 文本采集循环
    ///
    /// @param api Windows 平台 API 抽象
    /// @return 尚未消费任何变化的采集循环
    pub fn new(api: A) -> Self {
        Self {
            adapter: WindowsTextClipboardAdapter::new(api),
            last_sequence: None,
        }
    }

    /// 读取一次尚未消费的剪切板变化
    ///
    /// @return 尚未消费的剪切板观察结果
    /// @throws PortError 平台观察 API 失败时返回
    pub fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        let snapshot = self.adapter.next_change()?;
        if self.last_sequence == Some(snapshot.sequence) {
            return Ok(None);
        }
        self.last_sequence = Some(snapshot.sequence);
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

    /// 返回已消费的最后变化序号
    ///
    /// @return 最后变化序号，没有消费时为 `None`
    pub fn last_sequence(&self) -> Option<u64> {
        self.last_sequence
    }

    /// 返回文本剪切板写回端口
    ///
    /// @return 可用于应用服务构造函数的剪切板端口
    pub fn into_clipboard_port(self) -> WindowsTextClipboardAdapter<A> {
        self.adapter
    }
}

impl<A> ClipboardObservationPort for WindowsTextCapture<A>
where
    A: WindowsClipboardApi,
{
    fn next_observation(&mut self) -> Result<Option<ClipboardObservation>, PortError> {
        self.next_observation()
    }
}

/// Windows 平台真实适配器的编译边界
///
/// Windows 原生实现由上层产品集成注入，非 Windows 构建不会引用平台句柄或平台依赖
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(windows)]
pub mod native {
    use super::{WindowsClipboardApi, WindowsClipboardSnapshot};
    use crate::native_command::{
        capture, capture_with_limit, command_available, now_ms, run, write,
        write_with_plain_fallback,
    };
    use crate::{
        AutoPastePort, CapabilityStatus, ClipboardRepresentations, ForegroundWindowPort,
        GlobalHotkeyPort, PlatformCapabilities, PortError,
    };

    const READ_CLIPBOARD_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class LumaClipClipboardWindow {
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")] public static extern IntPtr GetClipboardOwner();
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr handle, out uint processId);
    [DllImport("user32.dll")] public static extern uint GetClipboardSequenceNumber();
}
'@
function Write-TextField([string]$name, [string]$value) {
    $bytes = [Text.Encoding]::UTF8.GetBytes($value)
    [Console]::Out.WriteLine($name + '=' + [Convert]::ToBase64String($bytes))
}
function Write-BytesField([string]$name, [byte[]]$bytes) {
    if ($null -eq $bytes) { $bytes = [byte[]]@() }
    [Console]::Out.WriteLine($name + '=' + [Convert]::ToBase64String($bytes))
}
function Read-ClipboardText($data, $format) {
    $value = $data.GetData($format)
    if ($null -eq $value) { return $null }
    if ($value -is [IO.Stream]) {
        $value.Position = 0
        $reader = New-Object IO.StreamReader($value, [Text.Encoding]::UTF8, $true, 1024, $true)
        try { return $reader.ReadToEnd() } finally { $reader.Dispose() }
    }
    return [string]$value
}
function ConvertFrom-UrlBytes([byte[]]$bytes, [bool]$unicode) {
    if ($null -eq $bytes -or $bytes.Length -eq 0) { return $null }
    if ($unicode) {
        if ($bytes.Length -ge 2 -and $bytes[0] -eq 0xFF -and $bytes[1] -eq 0xFE) {
            return [Text.Encoding]::Unicode.GetString($bytes, 2, $bytes.Length - 2)
        }
        if ($bytes.Length -ge 2 -and $bytes[0] -eq 0xFE -and $bytes[1] -eq 0xFF) {
            return [Text.Encoding]::BigEndianUnicode.GetString($bytes, 2, $bytes.Length - 2)
        }
        return [Text.Encoding]::Unicode.GetString($bytes)
    }
    if ($bytes.Length -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF) {
        return [Text.Encoding]::UTF8.GetString($bytes, 3, $bytes.Length - 3)
    }
    return [Text.Encoding]::Default.GetString($bytes)
}
function Read-ClipboardUri($data, [string]$format) {
    if (-not $data.GetDataPresent($format, $false)) { return $null }
    $value = $data.GetData($format, $false)
    if ($null -eq $value) { return $null }
    $unicode = ($format -eq 'UniformResourceLocatorW')
    if ($value -is [IO.Stream]) {
        if ($value.CanSeek) { $value.Position = 0 }
        $buffer = New-Object IO.MemoryStream
        try {
            $value.CopyTo($buffer)
            $bytes = $buffer.ToArray()
        } finally {
            $buffer.Dispose()
        }
        $text = ConvertFrom-UrlBytes $bytes $unicode
    } elseif ($value -is [byte[]]) {
        $text = ConvertFrom-UrlBytes $value $unicode
    } else {
        $text = [string]$value
    }
    if ($null -eq $text) { return $null }
    return $text.Replace("`0", '').Trim()
}
function Read-HtmlFragment([string]$value) {
    $startMarker = '<!--StartFragment-->'
    $endMarker = '<!--EndFragment-->'
    $start = $value.IndexOf($startMarker)
    $end = $value.IndexOf($endMarker)
    if ($start -ge 0 -and $end -gt $start) {
        $start += $startMarker.Length
        return $value.Substring($start, $end - $start)
    }
    return $value
}
function ConvertTo-HistoryMarkerBytes($value) {
    if ($null -eq $value) { return ,([byte[]]@()) }
    if ($value -is [bool]) {
        if ($value) { return ,([byte[]]@(1)) }
        return ,([byte[]]@(0))
    }
    if ($value -is [System.Byte]) { return ,([byte[]]@([byte]$value)) }
    if ($value -is [System.Char]) { return ,([Text.Encoding]::UTF8.GetBytes([string]$value)) }
    if ($value -is [string]) { return ,([Text.Encoding]::UTF8.GetBytes($value)) }
    if ($value -is [byte[]]) { return ,$value }
    if ($value -is [System.SByte] -or $value -is [System.Int16] -or $value -is [System.UInt16] -or $value -is [System.Int32] -or $value -is [System.UInt32] -or $value -is [System.Int64] -or $value -is [System.UInt64]) {
        return ,([System.BitConverter]::GetBytes([System.Int64]$value))
    }
    if ($value -is [IO.Stream]) {
        if ($value.CanSeek) { $value.Position = 0 }
        $buffer = New-Object byte[] 16
        $length = 0
        while ($length -lt $buffer.Length) {
            $read = $value.Read($buffer, $length, $buffer.Length - $length)
            if ($read -le 0) { break }
            $length += $read
        }
        $result = New-Object byte[] $length
        if ($length -gt 0) { [Array]::Copy($buffer, $result, $length) }
        return ,$result
    }
    throw 'unsupported CanIncludeInClipboardHistory value'
}
$data = [Windows.Forms.Clipboard]::GetDataObject()
$sequence = [LumaClipClipboardWindow]::GetClipboardSequenceNumber()
[Console]::Out.WriteLine('SEQUENCE=' + $sequence)
if ($null -eq $data) { exit 0 }
$formats = @($data.GetFormats())
$sensitive = $formats -contains 'ExcludeClipboardContentFromMonitorProcessing' `
    -or $formats -contains 'Clipboard Viewer Ignore'
if ($formats -contains 'CanIncludeInClipboardHistory') {
    try {
        $historyValue = $data.GetData('CanIncludeInClipboardHistory')
        $historyBytes = ConvertTo-HistoryMarkerBytes $historyValue
        Write-BytesField 'HISTORY' $historyBytes
    } catch {
        $sensitive = $true
    }
}
if ($sensitive) { [Console]::Out.WriteLine('SENSITIVE=1') }
try {
    if ($data.GetDataPresent([Windows.Forms.DataFormats]::UnicodeText)) {
        $text = Read-ClipboardText $data ([Windows.Forms.DataFormats]::UnicodeText)
        if (-not [string]::IsNullOrEmpty($text)) { Write-TextField 'TEXT' $text }
    }
} catch {}
try {
    if ($data.GetDataPresent([Windows.Forms.DataFormats]::Html)) {
        $html = Read-ClipboardText $data ([Windows.Forms.DataFormats]::Html)
        $html = Read-HtmlFragment $html
        if (-not [string]::IsNullOrEmpty($html)) { Write-TextField 'HTML' $html }
    }
} catch {}
try {
    if ($data.GetDataPresent([Windows.Forms.DataFormats]::Rtf)) {
        $rtf = Read-ClipboardText $data ([Windows.Forms.DataFormats]::Rtf)
        if (-not [string]::IsNullOrEmpty($rtf)) {
            Write-BytesField 'RTF' ([Text.Encoding]::UTF8.GetBytes($rtf))
        }
    }
} catch {}
try {
    if ($data.GetDataPresent([Windows.Forms.DataFormats]::Bitmap)) {
        $image = $data.GetData([Windows.Forms.DataFormats]::Bitmap)
        if ($image -is [Drawing.Image]) {
            $stream = New-Object IO.MemoryStream
            try {
                $image.Save($stream, [Drawing.Imaging.ImageFormat]::Png)
                Write-BytesField 'IMAGE' $stream.ToArray()
            } finally { $stream.Dispose() }
        }
    }
} catch {}
try {
    if ($data.GetDataPresent([Windows.Forms.DataFormats]::FileDrop)) {
        $files = [string[]]$data.GetData([Windows.Forms.DataFormats]::FileDrop)
        if ($files.Count -gt 0) { Write-TextField 'FILES' ($files -join "`n") }
    }
} catch {}
try {
    foreach ($format in @('UniformResourceLocatorW', 'UniformResourceLocator')) {
        try {
            $uri = Read-ClipboardUri $data $format
            if (-not [string]::IsNullOrWhiteSpace($uri)) {
                Write-TextField 'URI' $uri
                break
            }
        } catch {}
    }
} catch {}
try {
    $handle = [LumaClipClipboardWindow]::GetClipboardOwner()
    if ($handle -eq [IntPtr]::Zero) {
        $handle = [LumaClipClipboardWindow]::GetForegroundWindow()
    }
    [uint32]$processId = 0
    [void][LumaClipClipboardWindow]::GetWindowThreadProcessId($handle, [ref]$processId)
    if ($processId -gt 0) {
        $process = [Diagnostics.Process]::GetProcessById([int]$processId)
        Write-TextField 'SOURCE' $process.ProcessName
    }
} catch {}
"#;

    const WRITE_CLIPBOARD_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$fields = @{}
foreach ($line in ([Console]::In.ReadToEnd() -split "`r?`n")) {
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    $index = $line.IndexOf('=')
    if ($index -gt 0) {
        $fields[$line.Substring(0, $index)] = $line.Substring($index + 1)
    }
}
function Read-Utf8Field([string]$name) {
    if (-not $fields.ContainsKey($name)) { return $null }
    return [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($fields[$name]))
}
function Add-CfHtmlHeader([string]$fragment) {
    $prefix = '<html><body><!--StartFragment-->'
    $suffix = '<!--EndFragment--></body></html>'
    $headerTemplate = "Version:0.9`r`nStartHTML:{0:D10}`r`nEndHTML:{1:D10}`r`nStartFragment:{2:D10}`r`nEndFragment:{3:D10}`r`n"
    $placeholder = $headerTemplate -f 0, 0, 0, 0
    $startHtml = [Text.Encoding]::UTF8.GetByteCount($placeholder)
    $startFragment = $startHtml + [Text.Encoding]::UTF8.GetByteCount($prefix)
    $endFragment = $startFragment + [Text.Encoding]::UTF8.GetByteCount($fragment)
    $endHtml = $endFragment + [Text.Encoding]::UTF8.GetByteCount($suffix)
    $header = $headerTemplate -f $startHtml, $endHtml, $startFragment, $endFragment
    return $header + $prefix + $fragment + $suffix
}
$data = New-Object Windows.Forms.DataObject
$count = 0
$image = $null
$imageStream = $null
$text = Read-Utf8Field 'TEXT'
if ($null -ne $text) {
    $data.SetData([Windows.Forms.DataFormats]::UnicodeText, $text)
    $count++
}
$html = Read-Utf8Field 'HTML'
if ($null -ne $html) {
    $data.SetData([Windows.Forms.DataFormats]::Html, (Add-CfHtmlHeader $html))
    $count++
}
$rtf = Read-Utf8Field 'RTF'
if ($null -ne $rtf) {
    $data.SetData([Windows.Forms.DataFormats]::Rtf, $rtf)
    $count++
}
if ($fields.ContainsKey('IMAGE')) {
    $bytes = [Convert]::FromBase64String($fields['IMAGE'])
    $imageStream = New-Object IO.MemoryStream(,$bytes)
    $image = [Drawing.Image]::FromStream($imageStream)
    $data.SetImage($image)
    $count++
}
$files = Read-Utf8Field 'FILES'
if ($null -ne $files -and -not [string]::IsNullOrWhiteSpace($files)) {
    $collection = New-Object Collections.Specialized.StringCollection
    foreach ($path in ($files -split "`n")) {
        if (-not [string]::IsNullOrWhiteSpace($path)) {
            [void]$collection.Add($path.Trim())
        }
    }
    $data.SetFileDropList($collection)
    $count++
}
$uri = Read-Utf8Field 'URI'
if ($null -ne $uri) {
    $uriValues = @($uri -split "`r?`n" | ForEach-Object { $_.Trim() } | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    if ($uriValues.Count -gt 0) {
        if ([string]::IsNullOrEmpty($text)) {
            $data.SetData([Windows.Forms.DataFormats]::UnicodeText, ($uriValues -join "`n"))
            $count++
        }
        $uriBytes = [Text.Encoding]::Unicode.GetBytes($uriValues[0] + [char]0)
        $data.SetData('UniformResourceLocatorW', $false, $uriBytes)
        $count++
    }
}
try {
    if ($count -eq 0) { throw '没有可写入的剪切板表示' }
    [Windows.Forms.Clipboard]::SetDataObject($data, $true)
} finally {
    if ($null -ne $image) { $image.Dispose() }
    if ($null -ne $imageStream) { $imageStream.Dispose() }
}
"#;

    /// 通过 PowerShell 系统命令接入 Windows 剪切板
    ///
    /// 该实现使用系统自带的 PowerShell，不需要额外的 Rust 平台依赖；来源应用和丰富表示由上层原生集成继续扩展
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct WindowsCommandClipboard;

    impl WindowsClipboardApi for WindowsCommandClipboard {
        fn next_change(&mut self) -> Result<WindowsClipboardSnapshot, crate::PortError> {
            let output = capture_with_limit(
                "powershell.exe",
                &[
                    "-NoProfile",
                    "-STA",
                    "-NonInteractive",
                    "-Command",
                    READ_CLIPBOARD_SCRIPT,
                ],
                super::windows_protocol_read_limit(),
            )?;
            super::decode_windows_snapshot(&output, now_ms())
        }

        fn write_text(&mut self, text: &str) -> Result<(), crate::PortError> {
            // 使用 Base64 字段协议传递 UTF-8，避免 PowerShell 控制台编码改写非 ASCII 文本
            let payload = super::encoded_windows_text_field("TEXT", text);
            write(
                "powershell.exe",
                &[
                    "-NoProfile",
                    "-STA",
                    "-NonInteractive",
                    "-Command",
                    WRITE_CLIPBOARD_SCRIPT,
                ],
                &payload,
            )
        }

        fn write_representations(
            &mut self,
            representations: &ClipboardRepresentations,
            mode: clipboard_domain::PasteMode,
        ) -> Result<(), crate::PortError> {
            if matches!(mode, clipboard_domain::PasteMode::PlainText) {
                return super::native::write_plain_text(self, representations);
            }
            let payload = super::encode_windows_write_payload(representations);
            if payload.is_empty() {
                return write_plain_text(self, representations);
            }
            write_with_plain_fallback(
                self,
                representations,
                |_clipboard| {
                    write(
                        "powershell.exe",
                        &[
                            "-NoProfile",
                            "-STA",
                            "-NonInteractive",
                            "-Command",
                            WRITE_CLIPBOARD_SCRIPT,
                        ],
                        &payload,
                    )
                },
                |clipboard, text| clipboard.write_text(text),
            )
        }
    }

    /// 用表示集合中的纯文本写回 Windows 剪切板
    ///
    /// @param clipboard Windows 剪切板端口
    /// @param representations 全部可用表示
    /// @return 写回成功时返回 `Ok(())`
    /// @throws PortError 没有可写回纯文本或写回失败时返回
    fn write_plain_text(
        clipboard: &mut WindowsCommandClipboard,
        representations: &ClipboardRepresentations,
    ) -> Result<(), PortError> {
        crate::native_command::write_plain_fallback(representations, |text| {
            clipboard.write_text(text)
        })
    }

    /// 通过 PowerShell 调用 Win32 API 保存并恢复 Windows 前台窗口
    ///
    /// 捕获当前前台窗口句柄，并在自动粘贴前通过 `SetForegroundWindow` 恢复目标窗口
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Debug, Default)]
    pub struct WindowsCommandForeground {
        window_handle: Option<String>,
    }

    impl ForegroundWindowPort for WindowsCommandForeground {
        fn remember_current(&mut self) -> Result<(), PortError> {
            let script = r#"
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class LumaClipWindow {
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr handle, out uint processId);
}
'@
$handle = [LumaClipWindow]::GetForegroundWindow()
[uint32]$processId = 0
[void][LumaClipWindow]::GetWindowThreadProcessId($handle, [ref]$processId)
Write-Output ("{0} {1}" -f $handle.ToInt64(), $processId)
"#;
            let captured = capture(
                "powershell.exe",
                &["-NoProfile", "-NonInteractive", "-Command", script],
            )
            .map_err(|_| {
                PortError::new(
                    "foreground_capture_failed",
                    "PowerShell 未返回当前 Windows 前台窗口",
                )
            })
            .and_then(|output| super::parse_windows_foreground_output(&output));
            super::apply_windows_foreground_capture(
                &mut self.window_handle,
                std::process::id(),
                captured,
            )
        }

        fn restore_previous(&mut self) -> Result<(), PortError> {
            let window = self.window_handle.as_deref().ok_or_else(|| {
                PortError::new("foreground_restore_failed", "没有可恢复的 Windows 前台窗口")
            })?;
            let script = format!(
                r#"
Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class LumaClipWindow {{
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr handle);
}}
'@
if (-not [LumaClipWindow]::SetForegroundWindow([IntPtr]::new({window}))) {{ exit 1 }}
"#
            );
            run(
                "powershell.exe",
                &["-NoProfile", "-NonInteractive", "-Command", &script],
            )
            .map_err(|_| PortError::new("foreground_restore_failed", "无法恢复原前台窗口"))
        }
    }

    /// 通过 PowerShell SendKeys 向恢复的 Windows 窗口发送 Ctrl+V
    ///
    /// 使用系统 `SendKeys` 注入粘贴快捷键，失败时返回稳定的自动粘贴错误
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct WindowsCommandAutoPaste;

    impl AutoPastePort for WindowsCommandAutoPaste {
        fn paste(&mut self) -> Result<(), PortError> {
            run(
                "powershell.exe",
                &[
                    "-NoProfile",
                    "-STA",
                    "-NonInteractive",
                    "-Command",
                    "Add-Type -AssemblyName System.Windows.Forms; [System.Windows.Forms.SendKeys]::SendWait('^v')",
                ],
            )
            .map_err(|_| PortError::new("auto_paste_failed", "自动粘贴失败，请手动粘贴"))
        }
    }

    /// Windows 平台能力快照
    ///
    /// 快照根据 PowerShell 系统边界是否可启动生成，权限错误只影响对应能力
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct WindowsCapabilities {
        /// 系统剪切板状态
        pub clipboard: CapabilityStatus,
        /// 全局快捷键状态
        pub global_hotkey: CapabilityStatus,
        /// 自动粘贴状态
        pub auto_paste: CapabilityStatus,
        /// 原前台窗口恢复状态
        pub foreground_window: CapabilityStatus,
    }

    impl WindowsCapabilities {
        /// 探测当前 Windows 命令边界
        ///
        /// @return Windows 平台能力快照
        pub fn from_environment() -> Self {
            let powershell_available = command_available("powershell.exe");
            let command_status = if powershell_available {
                CapabilityStatus::Available
            } else {
                CapabilityStatus::Unavailable {
                    reason: crate::CapabilityUnavailableReason::WindowsPowerShellUnavailable,
                }
            };
            Self {
                clipboard: command_status,
                global_hotkey: CapabilityStatus::Unavailable {
                    reason: crate::CapabilityUnavailableReason::WindowsHotkeyLoopNotConnected,
                },
                auto_paste: command_status,
                foreground_window: command_status,
            }
        }

        /// 将 Windows 能力转换为应用服务通用快照
        ///
        /// @return 应用服务平台能力快照
        pub fn platform_capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                clipboard: self.clipboard,
                global_hotkey: self.global_hotkey,
                auto_paste: self.auto_paste,
                foreground_window: self.foreground_window,
            }
        }
    }

    /// Windows 原生全局快捷键边界
    ///
    /// 当前宿主没有系统消息循环时明确报告不可用
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    #[derive(Clone, Copy, Debug, Default)]
    pub struct WindowsCommandGlobalHotkey;

    impl GlobalHotkeyPort for WindowsCommandGlobalHotkey {
        fn register(&mut self, shortcut: &str) -> Result<(), PortError> {
            if shortcut.trim().is_empty() {
                return Err(PortError::new("hotkey_invalid", "全局快捷键不能为空"));
            }
            let _ = command_available("powershell.exe");
            let _ = shortcut;
            Err(PortError::new(
                "hotkey_unavailable",
                "Windows 原生热键端口等待宿主消息循环接入",
            ))
        }
    }

    /// Windows 原生剪切板边界的兼容别名
    pub type WindowsNativeBoundary = WindowsCommandClipboard;
}

/// 非 Windows 构建的适配器边界
///
/// 本机测试使用 fake API，不链接任何 Windows 平台库
///
/// @author LumaClip Contributors
/// @since 2026-12-23
#[cfg(not(windows))]
pub mod native {
    /// 非 Windows 平台边界标记
    ///
    /// @author LumaClip Contributors
    /// @since 2026-12-23
    pub struct WindowsNativeBoundary;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ClipboardRepresentation;
    use std::collections::HashMap;

    /// 模拟 Windows 命令协议应解码全部丰富表示、来源应用和敏感标记
    #[test]
    fn native_command_protocol_decodes_rich_clipboard_snapshot() {
        let output = [
            encoded_windows_text_field("TEXT", "plain"),
            encoded_windows_text_field("HTML", "<b>rich</b>"),
            encoded_windows_bytes_field("RTF", &[1, 2, 3]),
            encoded_windows_bytes_field("IMAGE", &[137, 80, 78, 71]),
            encoded_windows_text_field("FILES", "C:\\Users\\wei\\notes.txt"),
            encoded_windows_text_field("URI", "https://example.com/article"),
            encoded_windows_text_field("SOURCE", "Code"),
            "SENSITIVE=1".to_owned(),
        ]
        .join("\n");

        let snapshot = decode_windows_snapshot(&output, 42).unwrap();

        assert_eq!(snapshot.observed_at_ms, 42);
        assert_eq!(snapshot.sensitive, SensitiveState::Excluded);
        assert_eq!(
            snapshot.source_app,
            Some(SourceApp {
                process_name: "Code".into(),
                display_name: Some("Code".into()),
            })
        );
        assert!(matches!(
            snapshot.representations.as_slice(),
            [
                ClipboardRepresentation::PlainText(_),
                ClipboardRepresentation::Html(_),
                ClipboardRepresentation::RichText { .. },
                ClipboardRepresentation::Image { .. },
                ClipboardRepresentation::File { name, .. },
                ClipboardRepresentation::Uri { uri },
            ] if name == "notes.txt" && uri == "https://example.com/article"
        ));
    }

    /// 仅有标准 URI 字段时应保留纯 URI 表示
    #[test]
    fn native_command_protocol_decodes_uri_only_snapshot() {
        let output = encoded_windows_text_field("URI", "https://example.com/path?q=1");

        let snapshot = decode_windows_snapshot(&output, 3).unwrap();

        assert!(snapshot.plain_text.is_none());
        assert!(matches!(
            snapshot.representations.as_slice(),
            [ClipboardRepresentation::Uri { uri }] if uri == "https://example.com/path?q=1"
        ));
    }

    /// HTML 超链接应被提取为 URI，同时保留原始纯文本和 HTML 表示
    #[test]
    fn native_command_protocol_extracts_uri_from_html_without_losing_text() {
        let text = "查看 https://plain.example/docs 获取说明";
        let html = r#"<p>查看</p><a class="docs" href = 'https://example.com/release?a=1&amp;b=2'>说明</a>"#;
        let output = [
            encoded_windows_text_field("TEXT", text),
            encoded_windows_text_field("HTML", html),
        ]
        .join("\n");

        let snapshot = decode_windows_snapshot(&output, 4).unwrap();

        assert_eq!(snapshot.plain_text.as_deref(), Some(text));
        assert!(matches!(
            snapshot.representations.as_slice(),
            [
                ClipboardRepresentation::PlainText(actual_text),
                ClipboardRepresentation::Html(actual_html),
                ClipboardRepresentation::Uri { uri },
            ] if actual_text == text
                && actual_html == html
                && uri == "https://example.com/release?a=1&b=2"
        ));
    }

    /// 纯 URL 文本应补充 URI 表示且不改写原始纯文本
    #[test]
    fn native_command_protocol_extracts_uri_from_pure_url_text() {
        let text = "  https://example.com/path?q=1  ";
        let output = encoded_windows_text_field("TEXT", text);

        let snapshot = decode_windows_snapshot(&output, 5).unwrap();

        assert_eq!(snapshot.plain_text.as_deref(), Some(text));
        assert!(matches!(
            snapshot.representations.as_slice(),
            [ClipboardRepresentation::PlainText(actual_text), ClipboardRepresentation::Uri { uri }]
                if actual_text == text && uri == "https://example.com/path?q=1"
        ));
    }

    /// 普通文本、句子中的 URL 和 Windows 盘符路径不应被误判为独立 URI
    #[test]
    fn native_command_protocol_does_not_infer_uri_from_ordinary_text() {
        for text in [
            "说明 https://example.com/docs",
            "C:\\Users\\wei\\notes.txt",
            "notes.txt",
        ] {
            let output = encoded_windows_text_field("TEXT", text);

            let snapshot = decode_windows_snapshot(&output, 8).unwrap();

            assert!(matches!(
                snapshot.representations.as_slice(),
                [ClipboardRepresentation::PlainText(actual)] if actual == text
            ));
        }
    }

    /// 显式 URI 字段应优先于 HTML 链接，避免同一内容重复生成 URI 表示
    #[test]
    fn native_command_protocol_prefers_explicit_uri_over_html_fallback() {
        let output = [
            encoded_windows_text_field("TEXT", "plain"),
            encoded_windows_text_field("HTML", r#"<a href="https://html.example/link">link</a>"#),
            encoded_windows_text_field("URI", "https://explicit.example/link"),
        ]
        .join("\n");

        let snapshot = decode_windows_snapshot(&output, 6).unwrap();

        let uris = snapshot
            .representations
            .iter()
            .filter_map(|value| match value {
                ClipboardRepresentation::Uri { uri } => Some(uri.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(uris, vec!["https://explicit.example/link"]);
    }

    /// 纯图片且没有文本字段时应成功解码并保留平台敏感标记
    #[test]
    fn native_command_protocol_accepts_image_only_snapshot() {
        let output = [
            encoded_windows_bytes_field("IMAGE", &[137, 80, 78, 71]),
            encoded_windows_text_field("SOURCE", "msedge"),
            "SEQUENCE=11".to_owned(),
            "SENSITIVE=1".to_owned(),
        ]
        .join("\n");

        let snapshot = decode_windows_snapshot(&output, 7).unwrap();

        assert!(snapshot.plain_text.is_none());
        assert!(matches!(
            snapshot.representations.as_slice(),
            [ClipboardRepresentation::Image { mime_type, data }]
                if mime_type == "image/png" && data == &[137, 80, 78, 71]
        ));
        assert_eq!(snapshot.source_app.unwrap().process_name, "msedge");
        assert_eq!(snapshot.sensitive, SensitiveState::Excluded);
        assert_eq!(snapshot.sequence, 11);
    }

    /// 相同正文再次复制时应使用系统变化序号驱动最近复制时间更新
    #[test]
    fn native_command_protocol_prefers_windows_clipboard_sequence_number() {
        let first = format!(
            "{}\nSEQUENCE=21",
            encoded_windows_text_field("TEXT", "same")
        );
        let second = format!(
            "{}\nSEQUENCE=22",
            encoded_windows_text_field("TEXT", "same")
        );

        assert_eq!(decode_windows_snapshot(&first, 1).unwrap().sequence, 21);
        assert_eq!(decode_windows_snapshot(&second, 2).unwrap().sequence, 22);
    }

    /// 多个内容字段必须共享同一份原始字节预算且精确边界可通过
    #[test]
    fn native_command_protocol_enforces_shared_raw_budget_across_fields() {
        let output = [
            encoded_windows_text_field("TEXT", &"a".repeat(2048)),
            encoded_windows_text_field("HTML", &"b".repeat(2048)),
        ]
        .join("\n");

        let snapshot = decode_windows_snapshot_with_budget(&output, 1, 4096)
            .expect("字段原始字节合计恰好达到预算时应通过");
        assert_eq!(snapshot.plain_text.as_deref().map(str::len), Some(2048));
        assert!(matches!(
            snapshot.representations.as_slice(),
            [
                ClipboardRepresentation::PlainText(text),
                ClipboardRepresentation::Html(html)
            ] if text.len() == 2048 && html.len() == 2048
        ));

        let error = decode_windows_snapshot_with_budget(&output, 1, 4095)
            .expect_err("共享原始字节预算超出一字节时必须失败关闭");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
    }

    /// 单个解码表示超出原始字节预算时必须拒绝
    #[test]
    fn native_command_protocol_rejects_single_representation_over_budget() {
        let output = encoded_windows_text_field("TEXT", &"a".repeat(65));

        assert!(decode_windows_snapshot_with_budget(&output, 1, 65).is_ok());
        let error = decode_windows_snapshot_with_budget(&output, 1, 64)
            .expect_err("单个表示超出一字节时必须失败关闭");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
    }

    /// 文件路径派生出的名称、MIME 与 URI 必须计入整对象共享预算
    #[test]
    fn native_command_protocol_charges_derived_file_representation_budget() {
        let output = encoded_windows_text_field("FILES", "C:\\a.txt");

        let snapshot = decode_windows_snapshot_with_budget(&output, 1, 31)
            .expect("名称、MIME 与 URI 合计恰好达到预算时应通过");
        assert!(matches!(
            snapshot.representations.as_slice(),
            [ClipboardRepresentation::File { name, uri, .. }]
                if name == "a.txt" && uri == "file:///C:/a.txt"
        ));

        let error = decode_windows_snapshot_with_budget(&output, 1, 30)
            .expect_err("派生表示超出预算时必须失败关闭");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
    }

    /// 二进制表示必须把固定 MIME 开销计入共享表示预算
    #[test]
    fn native_command_protocol_charges_binary_mime_budget() {
        for (field, mime_len) in [("IMAGE", "image/png".len()), ("RTF", "text/rtf".len())] {
            let output = encoded_windows_bytes_field(field, &[1; 64]);
            assert!(
                decode_windows_snapshot_with_budget(&output, 1, 64 + mime_len).is_ok(),
                "field={field}"
            );
            let error = decode_windows_snapshot_with_budget(&output, 1, 63 + mime_len)
                .expect_err("固定 MIME 开销超出预算时必须失败关闭");
            assert_eq!(
                error.code,
                crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE,
                "field={field}"
            );
        }
    }

    /// 原始载荷达到 16 MiB 上限时 Base64 膨胀后的协议输出仍应完整通过
    #[test]
    fn native_command_protocol_accepts_full_raw_budget_through_base64_wire_limit() {
        let text = "a".repeat(crate::MAX_CLIPBOARD_OBJECT_BYTES);
        let output = [
            encoded_windows_text_field("TEXT", &text),
            encoded_windows_text_field("SOURCE", "powershell.exe"),
            "SEQUENCE=42".to_owned(),
        ]
        .join("\n");

        assert!(output.len() > crate::MAX_CLIPBOARD_OBJECT_BYTES);
        assert!(output.len() <= windows_protocol_read_limit());
        assert!(windows_protocol_read_limit() < crate::MAX_CLIPBOARD_OBJECT_BYTES * 2);

        let snapshot = decode_windows_snapshot(&output, 17)
            .expect("达到原始字节上限的 Base64 字段应可通过线协议读取预算");
        assert_eq!(
            snapshot.plain_text.as_ref().map(String::len),
            Some(crate::MAX_CLIPBOARD_OBJECT_BYTES)
        );
        assert_eq!(snapshot.sequence, 42);
        assert_eq!(
            snapshot.source_app.map(|source| source.process_name),
            Some("powershell.exe".to_owned())
        );
    }

    /// 解码器必须独立拒绝超过线协议硬上限的输出
    #[test]
    fn native_command_protocol_rejects_output_beyond_wire_hard_limit() {
        let output = "x".repeat(windows_protocol_read_limit() + 1);
        let error =
            decode_windows_snapshot(&output, 18).expect_err("超过 stdout 硬上限的输出必须失败关闭");
        assert_eq!(error.code, crate::CLIPBOARD_SIZE_LIMIT_ERROR_CODE);
    }

    /// 写回负载应一次包含全部表示，并能按协议往返解码
    #[test]
    fn write_payload_contains_every_supported_representation() {
        let uri = "https://example.com/article?q=1";
        let representations = ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText("plain".into()),
            ClipboardRepresentation::Html("<b>rich</b>".into()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: b"{\\rtf1 rich}".to_vec(),
            },
            ClipboardRepresentation::Image {
                mime_type: "image/png".into(),
                data: vec![137, 80, 78, 71],
            },
            ClipboardRepresentation::File {
                name: "notes.txt".into(),
                mime_type: Some("text/plain".into()),
                uri: "file:///tmp/notes.txt".into(),
            },
            ClipboardRepresentation::Uri { uri: uri.into() },
        ]);

        let payload = encode_windows_write_payload(&representations);
        let fields = payload
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect::<HashMap<_, _>>();

        assert_eq!(
            crate::native_command::decode_transport_bytes(fields["TEXT"]).as_deref(),
            Some(b"plain".as_slice())
        );
        assert_eq!(
            crate::native_command::decode_transport_bytes(fields["HTML"]).as_deref(),
            Some(b"<b>rich</b>".as_slice())
        );
        assert!(fields.contains_key("RTF"));
        assert!(fields.contains_key("IMAGE"));
        let expected_files: &[u8] = if cfg!(windows) {
            b"\\tmp\\notes.txt"
        } else {
            b"/tmp/notes.txt"
        };
        assert_eq!(
            crate::native_command::decode_transport_bytes(fields["FILES"]).as_deref(),
            Some(expected_files)
        );
        assert_eq!(
            crate::native_command::decode_transport_bytes(fields["URI"]).as_deref(),
            Some(uri.as_bytes())
        );
        assert_eq!(
            payload
                .lines()
                .filter(|line| line.starts_with("TEXT="))
                .count(),
            1
        );

        let snapshot = decode_windows_snapshot(&payload, 9).unwrap();
        assert_eq!(snapshot.plain_text.as_deref(), Some("plain"));
        assert_eq!(snapshot.representations, representations);
    }

    /// 仅 URI 写回时应同时生成 URI 和纯文本回退字段
    #[test]
    fn write_payload_keeps_text_fallback_for_uri_only_representation() {
        let uri_only = ClipboardRepresentations::new([ClipboardRepresentation::Uri {
            uri: "https://example.com".into(),
        }]);
        let payload = encode_windows_write_payload(&uri_only);
        assert!(payload.starts_with("URI="));
        let fields = payload
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect::<HashMap<_, _>>();
        assert_eq!(
            crate::native_command::decode_transport_bytes(fields["URI"]).as_deref(),
            Some(b"https://example.com".as_slice())
        );
        assert_eq!(
            crate::native_command::decode_transport_bytes(fields["TEXT"]).as_deref(),
            Some(b"https://example.com".as_slice())
        );

        let snapshot = decode_windows_snapshot(&payload, 10).unwrap();
        assert_eq!(snapshot.plain_text.as_deref(), Some("https://example.com"));
        assert!(matches!(
            snapshot.representations.as_slice(),
            [ClipboardRepresentation::PlainText(_), ClipboardRepresentation::Uri { uri }]
                if uri == "https://example.com"
        ));
    }

    /// HISTORY 字段只接受明确的允许值，false/no/off 与异常编码都必须排除
    #[test]
    fn native_command_protocol_history_marker_accepts_only_explicit_allow() {
        for value in [b"1".as_slice(), b"true", b"yes", b"on", b" TRUE "] {
            let output = [
                encoded_windows_text_field("TEXT", "plain"),
                encoded_windows_bytes_field("HISTORY", value),
            ]
            .join("\n");

            let snapshot = decode_windows_snapshot(&output, 11).unwrap();

            assert_eq!(
                snapshot.sensitive,
                SensitiveState::Normal,
                "value={value:?}"
            );
        }
        for value in [
            b"0".as_slice(),
            b"false",
            b"no",
            b"off",
            b"2",
            b"",
            b"unknown",
            &[2u8],
            &[0xffu8],
            &[2u8, 0, 0, 0],
            &[0xffu8, 0xff, 0xff, 0xff],
        ] {
            let output = [
                encoded_windows_text_field("TEXT", "plain"),
                encoded_windows_bytes_field("HISTORY", value),
            ]
            .join("\n");

            let snapshot = decode_windows_snapshot(&output, 12).unwrap();

            assert_eq!(
                snapshot.sensitive,
                SensitiveState::Excluded,
                "value={value:?}"
            );
        }
    }

    /// HISTORY 字段不是有效 Base64 时必须保守排除
    #[test]
    fn native_command_protocol_malformed_history_marker_is_excluded() {
        let output = [
            encoded_windows_text_field("TEXT", "plain"),
            "HISTORY=not valid base64!".to_owned(),
        ]
        .join("\n");

        let snapshot = decode_windows_snapshot(&output, 13).unwrap();

        assert_eq!(snapshot.sensitive, SensitiveState::Excluded);
    }

    /// SENSITIVE 字段出现异常取值时必须保守排除
    #[test]
    fn native_command_protocol_malformed_sensitive_field_is_excluded() {
        for value in ["1", "true", "yes", "maybe"] {
            let output = [
                encoded_windows_text_field("TEXT", "plain"),
                format!("SENSITIVE={value}"),
            ]
            .join("\n");

            let snapshot = decode_windows_snapshot(&output, 14).unwrap();

            assert_eq!(
                snapshot.sensitive,
                SensitiveState::Excluded,
                "value={value}"
            );
        }
        for value in ["0", "false", "no", "off"] {
            let output = [
                encoded_windows_text_field("TEXT", "plain"),
                format!("SENSITIVE={value}"),
            ]
            .join("\n");

            let snapshot = decode_windows_snapshot(&output, 15).unwrap();

            assert_eq!(snapshot.sensitive, SensitiveState::Normal, "value={value}");
        }
    }

    /// PowerShell 前台窗口输出应解析句柄与可选进程标识
    #[test]
    fn windows_foreground_parser_reads_handle_and_optional_pid() {
        assert_eq!(
            parse_windows_foreground_output(" 123456 4321 \r\n").unwrap(),
            ("123456".to_owned(), Some(4321))
        );
        assert_eq!(
            parse_windows_foreground_output("123456 0").unwrap(),
            ("123456".to_owned(), None)
        );
        assert_eq!(
            parse_windows_foreground_output("123456").unwrap(),
            ("123456".to_owned(), None)
        );
        assert_eq!(
            parse_windows_foreground_output("123456 unknown").unwrap(),
            ("123456".to_owned(), None)
        );
        for invalid in ["", "0 4321", "abc 4321"] {
            assert_eq!(
                parse_windows_foreground_output(invalid).unwrap_err().code,
                "foreground_capture_failed",
                "invalid={invalid}"
            );
        }
    }

    /// 重复捕获到 LumaClip 自身时应保留已有外部目标
    #[test]
    fn windows_foreground_keeps_existing_target_when_self_is_foreground() {
        let next = decide_windows_foreground_window(Some("999"), 1000, "42", Some(1000))
            .expect("重复自身应保留已有外部目标");
        assert_eq!(next.as_deref(), Some("999"));
    }

    /// 确认外部进程后应更新前台窗口目标
    #[test]
    fn windows_foreground_updates_external_target() {
        let next = decide_windows_foreground_window(Some("999"), 1000, "42", Some(2000))
            .expect("外部窗口应被保存");
        assert_eq!(next.as_deref(), Some("42"));
    }

    /// 首次捕获即自身时应失败且不写入自身
    #[test]
    fn windows_foreground_rejects_first_self_capture() {
        let error = decide_windows_foreground_window(None, 1000, "42", Some(1000))
            .expect_err("首次自身窗口必须失败");
        assert_eq!(error.code, "foreground_capture_failed");
    }

    /// 无法确认 PID 时应保守失败且不覆盖已有外部目标
    #[test]
    fn windows_foreground_rejects_unknown_pid_without_overwriting_target() {
        let error = decide_windows_foreground_window(Some("999"), 1000, "42", None)
            .expect_err("无 PID 必须保守失败");
        assert_eq!(error.code, "foreground_capture_failed");
        let error = decide_windows_foreground_window(None, 1000, "42", None)
            .expect_err("首次无 PID 必须失败");
        assert_eq!(error.code, "foreground_capture_failed");
    }

    /// 前台命令失败时必须清空旧窗口，避免之后恢复过期目标
    #[test]
    fn windows_foreground_capture_failure_clears_previous_target() {
        let mut target = Some("999".to_owned());
        let error = apply_windows_foreground_capture(
            &mut target,
            1000,
            Err(PortError::new(
                "foreground_capture_failed",
                "PowerShell 未返回当前 Windows 前台窗口",
            )),
        )
        .expect_err("捕获失败必须返回错误");

        assert_eq!(error.code, "foreground_capture_failed");
        assert_eq!(target, None);
    }

    /// 无法确认前台 PID 时必须清空旧窗口并失败关闭
    #[test]
    fn windows_foreground_unknown_pid_clears_previous_target() {
        let mut target = Some("999".to_owned());
        let error =
            apply_windows_foreground_capture(&mut target, 1000, Ok(("42".to_owned(), None)))
                .expect_err("无 PID 必须失败");

        assert_eq!(error.code, "foreground_capture_failed");
        assert_eq!(target, None);
    }

    /// 成功确认外部窗口时更新目标，确认自身时保留已有外部目标
    #[test]
    fn windows_foreground_confirmed_capture_updates_state() {
        let mut target = Some("999".to_owned());
        apply_windows_foreground_capture(&mut target, 1000, Ok(("42".to_owned(), Some(2000))))
            .expect("确认外部进程应成功");
        assert_eq!(target.as_deref(), Some("42"));

        apply_windows_foreground_capture(&mut target, 1000, Ok(("77".to_owned(), Some(1000))))
            .expect("确认自身且已有外部目标应成功");
        assert_eq!(target.as_deref(), Some("42"));
    }
}
