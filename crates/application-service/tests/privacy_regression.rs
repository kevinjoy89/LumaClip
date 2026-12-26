//! 敏感剪切板内容与隐私默认值的回归测试
//!
//! 该文件验证排除状态的内容不会进入历史、缩略图、诊断、通知与界面事件
//!
//! @author LumaClip Contributors
//! @since 2026-12-24

use clipboard_domain::UiEvent;
use lumaclip_application::fakes::{
    FakeAutoPaste, FakeCapabilities, FakeClipboard, FakeDiagnostics, FakeForeground,
    FakeNotifications, FakeThumbnail,
};
use lumaclip_application::history::PersistentHistory;
use lumaclip_application::{
    ApplicationService, ClipboardObservation, ClipboardRepresentation, ClipboardRepresentations,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_DIR_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// 创建本次回归测试独占的数据目录
///
/// @return 临时数据目录
fn temporary_data_dir() -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    loop {
        let sequence = TEMP_DIR_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "lumaclip-privacy-regression-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        match fs::create_dir(&path) {
            Ok(()) => return path,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("无法创建隐私回归临时目录 {}: {error}", path.display()),
        }
    }
}

/// 递归读取目录内全部文件内容
///
/// @param directory 待检查的数据目录
/// @return 目录内已有文件的原始字节
fn read_all_file_bytes(directory: &Path) -> Vec<Vec<u8>> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .flat_map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                read_all_file_bytes(&path)
            } else {
                fs::read(path).ok().into_iter().collect()
            }
        })
        .collect()
}

/// 判断字节序列中是否包含目标片段
///
/// @param haystack 待搜索字节
/// @param needle 目标片段
/// @return 找到目标片段时返回 `true`
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack.len() >= needle.len()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// 将字节编码为表示伴随文件使用的十六进制文本
///
/// @param value 原始字节
/// @return 小写十六进制文本
fn hex_encode_bytes(value: &[u8]) -> String {
    value.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 生成不依赖真实凭据的高置信令牌测试样本
///
/// @return 覆盖常见独立令牌格式的合成样本
fn synthetic_sensitive_tokens() -> Vec<String> {
    let sk_body = format!("{}{}{}", "Alpha".repeat(5), "beta".repeat(5), "12345678");
    vec![
        format!("sk-{sk_body}"),
        format!("sk-proj-{sk_body}"),
        format!("ghp_{}", "B".repeat(32)),
        format!("github_pat_{}", "C".repeat(32)),
        format!(
            "eyJ{}.{}.{}",
            "D".repeat(16),
            "E".repeat(16),
            "F".repeat(16)
        ),
        format!("AKIA{}", "G".repeat(16)),
        format!("-----BEGIN PRIVATE KEY-----{}", "H".repeat(32)),
    ]
}

/// 验证独立高置信令牌不会进入历史、SQLite、表示、缩略图、通知或诊断记录
#[test]
fn standalone_high_confidence_tokens_never_reach_persistent_or_derived_storage() {
    let data_dir = temporary_data_dir();
    fs::create_dir_all(&data_dir).unwrap();
    let history_path = data_dir.join("history");
    let control = "privacy-regression-control-content";
    let token_cases = synthetic_sensitive_tokens();
    let history = PersistentHistory::open(&history_path).unwrap();
    let diagnostics = FakeDiagnostics::default();
    let diagnostic_events = diagnostics.events.clone();
    let notifications = FakeNotifications::default();
    let notification_events = notifications.notifications.clone();
    let thumbnail = FakeThumbnail::default();
    let thumbnail_observations = thumbnail.observations.clone();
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

    let control_events = service.capture(ClipboardObservation::with_representations(
        ClipboardRepresentations::from_plain_text(control),
        None,
        1,
    ));
    assert!(matches!(
        control_events.as_slice(),
        [UiEvent::ClipboardAdded(_)]
    ));
    assert_eq!(thumbnail_observations.lock().unwrap().len(), 1);

    for (index, secret) in token_cases.iter().enumerate() {
        let events = service.capture(ClipboardObservation::with_representations(
            ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText(secret.clone()),
                ClipboardRepresentation::Html(format!("<p>{secret}</p>")),
                ClipboardRepresentation::RichText {
                    mime_type: "text/rtf".into(),
                    data: format!("{{\\rtf1\\ansi {secret}}}").into_bytes(),
                },
                ClipboardRepresentation::Image {
                    mime_type: "image/png".into(),
                    data: secret.as_bytes().to_vec(),
                },
            ]),
            None,
            2 + index as i64,
        ));

        assert!(events.is_empty(), "独立高置信令牌不应产生界面事件");
    }
    assert_eq!(thumbnail_observations.lock().unwrap().len(), 1);
    assert!(diagnostic_events.lock().unwrap().is_empty());
    assert!(notification_events.lock().unwrap().is_empty());
    drop(service);

    let persisted = read_all_file_bytes(&data_dir);
    let mut sqlite_path = history_path.as_os_str().to_os_string();
    sqlite_path.push(".sqlite");
    let sqlite_bytes = fs::read(PathBuf::from(sqlite_path)).unwrap();
    assert!(
        contains_bytes(&sqlite_bytes, control.as_bytes()),
        "普通对照内容没有进入 SQLite，隐私回归可能空跑"
    );
    let mut representations_path = history_path.as_os_str().to_os_string();
    representations_path.push(".representations");
    let representation_bytes = fs::read(PathBuf::from(representations_path)).unwrap();
    assert!(
        contains_bytes(
            &representation_bytes,
            hex_encode_bytes(control.as_bytes()).as_bytes()
        ),
        "普通对照内容没有进入表示伴随文件，隐私回归可能空跑"
    );
    for bytes in persisted {
        for secret in &token_cases {
            assert!(
                !contains_bytes(&bytes, secret.as_bytes())
                    && !contains_bytes(&bytes, hex_encode_bytes(secret.as_bytes()).as_bytes()),
                "独立高置信令牌进入了持久化数据目录"
            );
        }
    }
    fs::remove_dir_all(data_dir).unwrap();
}

/// 验证隐藏在 HTML 脚本和 RTF 隐藏目标中的令牌不会绕过敏感判定落盘
#[test]
fn hidden_html_and_rtf_tokens_do_not_reach_persistent_storage() {
    let data_dir = temporary_data_dir();
    fs::create_dir_all(&data_dir).unwrap();
    let history_path = data_dir.join("history");
    let control = "privacy-hidden-control-content";
    let html_secret = format!("ghp_{}", "K".repeat(32));
    let rtf_info_secret = format!("github_pat_{}", "L".repeat(32));
    let rtf_field_secret = format!("ghp_{}", "M".repeat(32));
    let rtf_object_secret = format!("ghp_{}", "N".repeat(32));
    let malicious_visible = "malicious-visible-body-must-not-persist";
    let history = PersistentHistory::open(&history_path).unwrap();
    let mut service = ApplicationService::new(
        history,
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    );

    let control_events = service.capture(ClipboardObservation::with_representations(
        ClipboardRepresentations::from_plain_text(control),
        None,
        1,
    ));
    assert!(matches!(
        control_events.as_slice(),
        [UiEvent::ClipboardAdded(_)]
    ));

    let html_events = service.capture(ClipboardObservation::with_representations(
        ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText(malicious_visible.into()),
            ClipboardRepresentation::Html(format!(
                "<p>{malicious_visible}</p><script>const token = \"{html_secret}\";</script>"
            )),
        ]),
        None,
        2,
    ));
    assert!(html_events.is_empty(), "HTML 脚本中的令牌必须被排除");

    let rtf_data = format!(
        "{{\\rtf1\\ansi {malicious_visible}{{\\info{{\\title {rtf_info_secret}}}}}{{\\fldinst {rtf_field_secret}}}{{\\objdata {rtf_object_secret}}}}}"
    );
    let rtf_events = service.capture(ClipboardObservation::with_representations(
        ClipboardRepresentations::new([
            ClipboardRepresentation::PlainText(malicious_visible.into()),
            ClipboardRepresentation::RichText {
                mime_type: "text/rtf".into(),
                data: rtf_data.into_bytes(),
            },
        ]),
        None,
        3,
    ));
    assert!(rtf_events.is_empty(), "RTF 隐藏目标中的令牌必须被排除");
    drop(service);

    let persisted = read_all_file_bytes(&data_dir);
    let mut sqlite_path = history_path.as_os_str().to_os_string();
    sqlite_path.push(".sqlite");
    let sqlite_bytes = fs::read(PathBuf::from(sqlite_path)).unwrap();
    assert!(
        contains_bytes(&sqlite_bytes, control.as_bytes()),
        "普通对照内容没有进入 SQLite，隐藏令牌回归可能空跑"
    );
    let mut representations_path = history_path.as_os_str().to_os_string();
    representations_path.push(".representations");
    let representation_bytes = fs::read(PathBuf::from(representations_path)).unwrap();
    assert!(
        contains_bytes(
            &representation_bytes,
            hex_encode_bytes(control.as_bytes()).as_bytes()
        ),
        "普通对照内容没有进入表示伴随文件，隐藏令牌回归可能空跑"
    );
    for secret in [
        &html_secret,
        &rtf_info_secret,
        &rtf_field_secret,
        &rtf_object_secret,
    ] {
        for bytes in &persisted {
            assert!(
                !contains_bytes(bytes, secret.as_bytes())
                    && !contains_bytes(bytes, hex_encode_bytes(secret.as_bytes()).as_bytes()),
                "隐藏富文本令牌进入了持久化数据目录"
            );
        }
    }
    for bytes in &persisted {
        assert!(
            !contains_bytes(bytes, malicious_visible.as_bytes())
                && !contains_bytes(
                    bytes,
                    hex_encode_bytes(malicious_visible.as_bytes()).as_bytes()
                ),
            "被排除的隐藏令牌观察内容进入了持久化数据目录"
        );
    }
    fs::remove_dir_all(data_dir).unwrap();
}

/// 验证超过 RTF 预览上限后的隐藏编码令牌不会进入持久化数据目录
#[test]
fn rtf_hidden_encoded_tokens_after_preview_limit_do_not_reach_persistent_storage() {
    let data_dir = temporary_data_dir();
    fs::create_dir_all(&data_dir).unwrap();
    let history_path = data_dir.join("history");
    let control = "privacy-large-rtf-control-content";
    let prefix_marker = "large-rtf-prefix-marker";
    let hex_token: String = b"ghp_"
        .iter()
        .copied()
        .chain(std::iter::repeat_n(b'K', 32))
        .map(|byte| format!("\\'{byte:02x}"))
        .collect();
    let unicode_token: String = b"ghp_"
        .iter()
        .copied()
        .chain(std::iter::repeat_n(b'L', 32))
        .map(|byte| format!("\\u{}?", u16::from(byte)))
        .collect();
    let build_rtf = |hidden_token: &str| {
        let mut data = format!("{{\\rtf1\\ansi {prefix_marker}").into_bytes();
        data.extend(std::iter::repeat_n(b'a', 1024 * 1024 + 4096));
        data.extend_from_slice(b"{\\info{\\title ");
        data.extend_from_slice(hidden_token.as_bytes());
        data.extend_from_slice(b"}}}");
        data
    };
    let hex_rtf = build_rtf(&hex_token);
    let unicode_rtf = build_rtf(&unicode_token);
    let history = PersistentHistory::open(&history_path).unwrap();
    let mut service = ApplicationService::new(
        history,
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    );

    assert!(matches!(
        service
            .capture(ClipboardObservation::with_representations(
                ClipboardRepresentations::from_plain_text(control),
                None,
                0,
            ))
            .as_slice(),
        [UiEvent::ClipboardAdded(_)]
    ));
    for (index, rtf) in [hex_rtf, unicode_rtf].into_iter().enumerate() {
        let events = service.capture(ClipboardObservation::with_representations(
            ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("safe-visible-rtf".into()),
                ClipboardRepresentation::RichText {
                    mime_type: "text/rtf".into(),
                    data: rtf,
                },
            ]),
            None,
            index as i64 + 1,
        ));
        assert!(
            events.is_empty(),
            "超过 1 MiB 预览上限的 RTF 隐藏编码令牌必须在敏感阶段被排除"
        );
    }
    drop(service);

    let persisted = read_all_file_bytes(&data_dir);
    let mut sqlite_path = history_path.as_os_str().to_os_string();
    sqlite_path.push(".sqlite");
    let sqlite_bytes = fs::read(PathBuf::from(sqlite_path)).unwrap();
    assert!(contains_bytes(&sqlite_bytes, control.as_bytes()));
    for needle in [
        prefix_marker.as_bytes(),
        hex_token.as_bytes(),
        unicode_token.as_bytes(),
    ] {
        let encoded = hex_encode_bytes(needle);
        for bytes in &persisted {
            assert!(
                !contains_bytes(bytes, needle) && !contains_bytes(bytes, encoded.as_bytes()),
                "超限预览后的 RTF 隐藏令牌或原始表示进入了持久化数据目录"
            );
        }
    }
    fs::remove_dir_all(data_dir).unwrap();
}

/// 验证 RTF 嵌套深度上界之后的隐藏编码令牌不会进入持久化数据目录
#[test]
fn deeply_nested_rtf_hidden_tokens_do_not_reach_persistent_storage() {
    let data_dir = temporary_data_dir();
    fs::create_dir_all(&data_dir).unwrap();
    let history_path = data_dir.join("history");
    let control = "privacy-deep-rtf-control-content";
    let hex_token: String = b"ghp_"
        .iter()
        .copied()
        .chain(std::iter::repeat_n(b'K', 32))
        .map(|byte| format!("\\'{byte:02x}"))
        .collect();
    let unicode_token: String = b"ghp_"
        .iter()
        .copied()
        .chain(std::iter::repeat_n(b'L', 32))
        .map(|byte| format!("\\u{}?", u16::from(byte)))
        .collect();
    let build_rtf = |hidden_token: &str| {
        let mut data = b"{\\rtf1\\ansi ".to_vec();
        data.extend(std::iter::repeat_n(b'{', 256));
        data.extend_from_slice(b"{\\info{\\title ");
        data.extend_from_slice(hidden_token.as_bytes());
        data.extend_from_slice(b"}}");
        data.extend(std::iter::repeat_n(b'}', 256));
        data.push(b'}');
        data
    };
    let hex_rtf = build_rtf(&hex_token);
    let unicode_rtf = build_rtf(&unicode_token);
    let history = PersistentHistory::open(&history_path).unwrap();
    let mut service = ApplicationService::new(
        history,
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    );

    assert!(matches!(
        service
            .capture(ClipboardObservation::with_representations(
                ClipboardRepresentations::from_plain_text(control),
                None,
                0,
            ))
            .as_slice(),
        [UiEvent::ClipboardAdded(_)]
    ));
    for (index, rtf) in [hex_rtf, unicode_rtf].into_iter().enumerate() {
        let events = service.capture(ClipboardObservation::with_representations(
            ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("safe-visible-deep-rtf".into()),
                ClipboardRepresentation::RichText {
                    mime_type: "text/rtf".into(),
                    data: rtf,
                },
            ]),
            None,
            index as i64 + 1,
        ));
        assert!(
            events.is_empty(),
            "超过嵌套深度上界的 RTF 隐藏编码令牌必须在敏感阶段被排除"
        );
    }
    drop(service);

    let persisted = read_all_file_bytes(&data_dir);
    let mut sqlite_path = history_path.as_os_str().to_os_string();
    sqlite_path.push(".sqlite");
    let sqlite_bytes = fs::read(PathBuf::from(sqlite_path)).unwrap();
    assert!(contains_bytes(&sqlite_bytes, control.as_bytes()));
    for needle in [hex_token.as_bytes(), unicode_token.as_bytes()] {
        let encoded = hex_encode_bytes(needle);
        for bytes in &persisted {
            assert!(
                !contains_bytes(bytes, needle) && !contains_bytes(bytes, encoded.as_bytes()),
                "超深嵌套 RTF 的隐藏令牌或原始表示进入了持久化数据目录"
            );
        }
    }
    fs::remove_dir_all(data_dir).unwrap();
}

/// 验证 HTML 命名实体编码的令牌不会绕过敏感扫描进入持久化数据目录
#[test]
fn entity_encoded_html_tokens_do_not_reach_persistent_storage() {
    let data_dir = temporary_data_dir();
    fs::create_dir_all(&data_dir).unwrap();
    let history_path = data_dir.join("history");
    let control = "privacy-html-entity-control-content";
    let lowbar_html = format!("<p>ghp&lowbar;{}</p>", "K".repeat(32));
    let mixed_html = format!(
        "<p>&#103;&#x68;&#x70;&lowbar;{}{}</p>",
        "A".repeat(16),
        "&#75;".repeat(16)
    );
    let semicolonless_html = format!("<p>ghp&#95{}</p>", "M".repeat(32));
    let padded_numeric_html = format!("<p>ghp&#{}95{}</p>", "0".repeat(40), "N".repeat(32));
    let tokens = [
        format!("ghp_{}", "K".repeat(32)),
        format!("ghp_{}{}", "A".repeat(16), "K".repeat(16)),
        format!("ghp_{}", "M".repeat(32)),
        format!("ghp_{}", "N".repeat(32)),
    ];
    let history = PersistentHistory::open(&history_path).unwrap();
    let mut service = ApplicationService::new(
        history,
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    );

    assert!(matches!(
        service
            .capture(ClipboardObservation::with_representations(
                ClipboardRepresentations::from_plain_text(control),
                None,
                0,
            ))
            .as_slice(),
        [UiEvent::ClipboardAdded(_)]
    ));
    for (index, html) in [
        lowbar_html,
        mixed_html,
        semicolonless_html.clone(),
        padded_numeric_html.clone(),
    ]
    .into_iter()
    .enumerate()
    {
        let events = service.capture(ClipboardObservation::with_representations(
            ClipboardRepresentations::new([
                ClipboardRepresentation::PlainText("safe-visible-html".into()),
                ClipboardRepresentation::Html(html),
            ]),
            None,
            index as i64 + 1,
        ));
        assert!(
            events.is_empty(),
            "HTML 命名字符引用编码的令牌必须在敏感阶段被排除"
        );
    }
    drop(service);

    let persisted = read_all_file_bytes(&data_dir);
    let mut sqlite_path = history_path.as_os_str().to_os_string();
    sqlite_path.push(".sqlite");
    let sqlite_bytes = fs::read(PathBuf::from(sqlite_path)).unwrap();
    assert!(contains_bytes(&sqlite_bytes, control.as_bytes()));
    let encoded_lowbar = format!("<p>ghp&lowbar;{}</p>", "K".repeat(32));
    let encoded_mixed = format!(
        "<p>&#103;&#x68;&#x70;&lowbar;{}{}</p>",
        "A".repeat(16),
        "&#75;".repeat(16)
    );
    for needle in [
        encoded_lowbar.as_bytes(),
        encoded_mixed.as_bytes(),
        semicolonless_html.as_bytes(),
        padded_numeric_html.as_bytes(),
        tokens[0].as_bytes(),
        tokens[1].as_bytes(),
        tokens[2].as_bytes(),
        tokens[3].as_bytes(),
    ] {
        let encoded = hex_encode_bytes(needle);
        for bytes in &persisted {
            assert!(
                !contains_bytes(bytes, needle) && !contains_bytes(bytes, encoded.as_bytes()),
                "HTML 实体编码令牌或原始表示进入了持久化数据目录"
            );
        }
    }
    fs::remove_dir_all(data_dir).unwrap();
}

/// 验证普通长 sk- 设计标识符正常进入历史，而 OpenAI 风格随机密钥不会落盘
#[test]
fn sk_prefix_design_identifiers_remain_history_but_random_keys_are_excluded() {
    let data_dir = temporary_data_dir();
    fs::create_dir_all(&data_dir).unwrap();
    let history_path = data_dir.join("history");
    let history = PersistentHistory::open(&history_path).unwrap();
    let mut service = ApplicationService::new(
        history,
        FakeClipboard::default(),
        FakeForeground::default(),
        FakeAutoPaste::default(),
        FakeCapabilities::available(),
    );

    for (index, text) in [
        "sk-button-primary-large-disabled",
        "sk-design-system-color-surface-primary",
        "sk-proj-button-primary-large-disabled",
    ]
    .iter()
    .enumerate()
    {
        let events = service.capture(ClipboardObservation::new(*text, None, index as i64 + 1));
        assert!(
            matches!(events.as_slice(), [UiEvent::ClipboardAdded(_)]),
            "普通长 sk- 设计标识符被误判为敏感内容：{text}"
        );
    }

    let sk_body = format!("{}{}{}", "Alpha".repeat(5), "beta".repeat(5), "12345678");
    let token = format!("sk-proj-{sk_body}");
    let events = service.capture(ClipboardObservation::new(token.clone(), None, 10));
    assert!(events.is_empty(), "OpenAI 风格 sk- 随机密钥必须被排除");
    drop(service);

    for bytes in read_all_file_bytes(&data_dir) {
        assert!(
            !contains_bytes(&bytes, token.as_bytes())
                && !contains_bytes(&bytes, hex_encode_bytes(token.as_bytes()).as_bytes()),
            "OpenAI 风格 sk- 随机密钥进入了持久化数据目录"
        );
    }
    fs::remove_dir_all(data_dir).unwrap();
}
