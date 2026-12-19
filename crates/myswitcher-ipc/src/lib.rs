use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use myswitcher_core::{Decision, DecisionContext, Layout, UserRule, UserRuleTarget};
use myswitcher_platform::PlatformDiagnostics;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

/// H8: версия проводного формата. Кадр = [u32 LE версия][u32 LE длина][payload].
/// Старые клиенты (CLI/GUI, собранные до framing) шлют голый JSON и полагаются
/// на закрытие write-стороны; сервер определяет режим по первому байту и
/// отвечает в том же режиме — совместимость сохранена явно.
pub const PROTOCOL_VERSION: u32 = 1;

/// H8: жёсткий лимит кадра в обе стороны — read_to_end без лимита позволял
/// локальному клиенту зажать произвольно много памяти демона (и наоборот).
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// H8: таймауты клиента — зависший демон замораживал GUI навсегда
/// (block_on на UI-потоке). Границы выбирают с запасом под хвосты
/// серверных операций (convert-selection читает clipboard до ~1 с).
const IPC_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const IPC_READ_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum ClientRequest {
    Ping,
    Status,
    Stats,
    ReloadConfig,
    Shutdown,
    ConvertToken {
        token: String,
        context: DecisionContext,
    },
    ConvertSelection,
    SetAutoSwitch {
        enabled: bool,
    },
    /// T2.3: добавить/обновить правило пользователя (upsert по слову
    /// без учёта регистра).
    UserRuleAdd {
        word: String,
        target: UserRuleTarget,
    },
    /// T2.3: удалить правило пользователя по слову (без учёта регистра).
    UserRuleRemove {
        word: String,
    },
    /// T2.3: получить список правил пользователя.
    UserRuleList,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum DaemonResponse {
    Pong,
    Ack {
        message: String,
    },
    Status(DaemonStatus),
    Stats(StatsSnapshot),
    Decision(Decision),
    SelectedTextConversion {
        text: String,
    },
    /// T2.3: правило добавлено/обновлено (`added=false` — слово отклонено).
    UserRuleAdded {
        added: bool,
        total: usize,
    },
    /// T2.3: правило удалено (`removed=false` — правила с таким словом не было).
    UserRuleRemoved {
        removed: bool,
        total: usize,
    },
    /// T2.3: текущий список правил пользователя.
    UserRules(Vec<UserRule>),
    Error {
        message: String,
    },
}

fn default_capture_mode() -> String {
    "passive".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub mode: String,
    pub auto_switch: bool,
    pub active_layout: Layout,
    pub backend_name: String,
    pub last_error: Option<String>,
    pub portable_mode: bool,
    pub platform: PlatformDiagnostics,
    /// Active evdev capture mode: `"passive"` or `"grab"`. Defaults to
    /// `"passive"` for status payloads from older daemons.
    #[serde(default = "default_capture_mode")]
    pub capture_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StatsSnapshot {
    pub corrected_words: u64,
    pub manual_conversions: u64,
    pub skipped_technical: u64,
    pub bypassed_contexts: u64,
    pub backend_failures: u64,
    pub selected_text_conversions: u64,
    /// Total number of corrections (alias for corrected_words).
    pub total_corrections: u64,
    /// Total number of keystrokes processed.
    pub total_keystrokes: u64,
    /// Number of false positive corrections.
    pub false_positives: u64,
    /// Total uptime in seconds.
    pub uptime_seconds: u64,
    /// Replacements suppressed by the suppress window (never injected).
    #[serde(default)]
    pub suppressed_replacements: u64,
    /// Replacements that lost the race against continued typing.
    #[serde(default)]
    pub raced_replacements: u64,
    /// Replacements whose injection failed terminally.
    #[serde(default)]
    pub failed_replacements: u64,
}

/// H8: клиентский запрос с таймаутами на каждой фазе и framed-протоколом.
/// Старый таймаут-меньший `request` позволял зависшему демону заморозить
/// GUI (block_on) навсегда.
pub async fn request(path: &Path, message: &ClientRequest) -> Result<DaemonResponse> {
    let connect = tokio::time::timeout(IPC_CONNECT_TIMEOUT, UnixStream::connect(path)).await;
    let mut stream = match connect {
        Err(_) => {
            return Err(anyhow!(
                "connect timed out after {IPC_CONNECT_TIMEOUT:?}: {}",
                path.display()
            ));
        }
        Ok(Err(error)) => {
            return Err(error).with_context(|| format!("failed to connect to {}", path.display()));
        }
        Ok(Ok(stream)) => stream,
    };

    let write = tokio::time::timeout(IPC_WRITE_TIMEOUT, write_message_framed(&mut stream, message))
        .await;
    match write {
        Err(_) => return Err(anyhow!("ipc write timed out after {IPC_WRITE_TIMEOUT:?}")),
        Ok(Err(error)) => return Err(error).context("failed to send ipc request"),
        Ok(Ok(())) => {}
    }

    let read = tokio::time::timeout(IPC_READ_TIMEOUT, read_message_framed::<DaemonResponse>(
        &mut stream,
    ))
    .await;
    match read {
        Err(_) => Err(anyhow!("ipc read timed out after {IPC_READ_TIMEOUT:?}")),
        Ok(Err(error)) => Err(error).context("failed to read ipc response"),
        Ok(Ok(response)) => Ok(response),
    }
}

/// Режим соединения: определён по первому байту запроса клиента; ответ
/// пишется в том же режиме (старые клиенты читают до EOF и парсят голый
/// JSON — префикс версии сломал бы их).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMode {
    /// [версия][длина][payload] — текущий протокол.
    Framed,
    /// Голый JSON до EOF (клиенты до H8).
    Legacy,
}

/// Записать кадр [версия][длина][payload]; переполнение лимита — ошибка ДО
/// записи (писатель не зальёт сокет неподъёмным сообщением).
pub async fn write_message_framed<T>(stream: &mut UnixStream, value: &T) -> Result<()>
where
    T: Serialize,
{
    let payload = serde_json::to_vec(value).context("failed to serialize ipc message")?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(anyhow!(
            "ipc frame too large: {} bytes (limit {MAX_FRAME_BYTES})",
            payload.len()
        ));
    }
    let mut frame = Vec::with_capacity(8 + payload.len());
    frame.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    stream
        .write_all(&frame)
        .await
        .context("failed to write ipc frame")
}

/// Прочитать кадр: заголовок, лимит длины до аллокации, точное чтение тела.
pub async fn read_message_framed<T>(stream: &mut UnixStream) -> Result<T>
where
    T: DeserializeOwned,
{
    let mut header = [0u8; 8];
    stream
        .read_exact(&mut header)
        .await
        .context("failed to read ipc frame header")?;
    let version = u32::from_le_bytes(header[0..4].try_into().expect("version slice"));
    let length = u32::from_le_bytes(header[4..8].try_into().expect("length slice"));
    if version != PROTOCOL_VERSION {
        return Err(anyhow!(
            "ipc protocol version mismatch: got {version}, expected {PROTOCOL_VERSION}"
        ));
    }
    let length = length as usize;
    if length > MAX_FRAME_BYTES {
        return Err(anyhow!(
            "ipc frame too large: {length} bytes (limit {MAX_FRAME_BYTES})"
        ));
    }
    let mut buffer = vec![0u8; length];
    stream
        .read_exact(&mut buffer)
        .await
        .context("failed to read ipc frame body")?;
    serde_json::from_slice(&buffer).context("failed to parse ipc payload")
}

/// Серверное чтение запроса с авто-определением режима: '{'/'[' — legacy
/// JSON до EOF (с тем же лимитом через take), иначе — framed.
pub async fn read_client_request(stream: &mut UnixStream) -> Result<(ClientRequest, FrameMode)> {
    let mut first = [0u8; 1];
    stream
        .read_exact(&mut first)
        .await
        .context("failed to read ipc request")?;
    if first[0] == b'{' || first[0] == b'[' {
        let mut rest = Vec::new();
        stream
            .take((MAX_FRAME_BYTES + 1) as u64)
            .read_to_end(&mut rest)
            .await
            .context("failed to read legacy ipc payload")?;
        let total_len = rest.len() + first.len();
        if total_len > MAX_FRAME_BYTES {
            return Err(anyhow!(
                "ipc frame too large: {total_len} bytes (limit {MAX_FRAME_BYTES})"
            ));
        }
        let mut buffer = rest;
        buffer.insert(0, first[0]);
        let request: ClientRequest = serde_json::from_slice(&buffer)
            .context("failed to parse legacy ipc payload")?;
        return Ok((request, FrameMode::Legacy));
    }

    // Framed: first байт — младший байт версии; дочитываем заголовок.
    let mut header_rest = [0u8; 7];
    stream
        .read_exact(&mut header_rest)
        .await
        .context("failed to read ipc frame header")?;
    let mut header = [0u8; 8];
    header[0] = first[0];
    header[1..].copy_from_slice(&header_rest);
    let version = u32::from_le_bytes(header[0..4].try_into().expect("version slice"));
    let length = u32::from_le_bytes(header[4..8].try_into().expect("length slice")) as usize;
    if version != PROTOCOL_VERSION {
        return Err(anyhow!(
            "ipc protocol version mismatch: got {version}, expected {PROTOCOL_VERSION}"
        ));
    }
    if length > MAX_FRAME_BYTES {
        return Err(anyhow!(
            "ipc frame too large: {length} bytes (limit {MAX_FRAME_BYTES})"
        ));
    }
    let mut buffer = vec![0u8; length];
    stream
        .read_exact(&mut buffer)
        .await
        .context("failed to read ipc frame body")?;
    let request: ClientRequest =
        serde_json::from_slice(&buffer).context("failed to parse ipc payload")?;
    Ok((request, FrameMode::Framed))
}

/// Ответ сервера в режиме соединения: framed — кадр; legacy — голый JSON +
/// закрытие write-стороны (старый клиент читает до EOF).
pub async fn write_daemon_response(
    stream: &mut UnixStream,
    mode: FrameMode,
    value: &DaemonResponse,
) -> Result<()> {
    match mode {
        FrameMode::Framed => write_message_framed(stream, value).await,
        FrameMode::Legacy => {
            let payload = serde_json::to_vec(value).context("failed to serialize ipc message")?;
            if payload.len() > MAX_FRAME_BYTES {
                return Err(anyhow!(
                    "ipc frame too large: {} bytes (limit {MAX_FRAME_BYTES})",
                    payload.len()
                ));
            }
            stream
                .write_all(&payload)
                .await
                .context("failed to write legacy ipc payload")?;
            stream
                .shutdown()
                .await
                .context("failed to close write side")
        }
    }
}

/// Клиентская запись для собранных вручную соединений (stdin-demo и т.п.):
/// framed JSON + закрытие write-стороны.
pub async fn write_message<T>(stream: &mut UnixStream, value: &T) -> Result<()>
where
    T: Serialize,
{
    write_message_framed(stream, value).await?;
    stream
        .shutdown()
        .await
        .context("failed to close write side")
}

#[cfg(test)]
mod tests {
    use super::{
        read_client_request, read_message_framed, write_daemon_response, write_message_framed,
        ClientRequest, DaemonResponse, FrameMode, MAX_FRAME_BYTES, PROTOCOL_VERSION,
    };
    use myswitcher_core::{UserRule, UserRuleTarget};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Пара связанных tokio UnixStream поверх std::pair — для тестов framing.
    /// tokio требует nonblocking-режим для from_std.
    fn stream_pair() -> (tokio::net::UnixStream, tokio::net::UnixStream) {
        let (client, server) = std::os::unix::net::UnixStream::pair()
            .expect("unix socket pair");
        client.set_nonblocking(true).expect("client nonblocking");
        server.set_nonblocking(true).expect("server nonblocking");
        (
            tokio::net::UnixStream::from_std(client).expect("client stream"),
            tokio::net::UnixStream::from_std(server).expect("server stream"),
        )
    }

    #[tokio::test]
    async fn framed_round_trip_over_unix_pair() {
        let (mut client, mut server) = stream_pair();
        write_message_framed(&mut client, &DaemonResponse::Pong)
            .await
            .expect("client writes framed pong");
        let response: DaemonResponse =
            read_message_framed(&mut server).await.expect("server reads frame");
        assert!(matches!(response, DaemonResponse::Pong));
    }

    #[tokio::test]
    async fn legacy_request_is_detected_and_answered_in_legacy_mode() {
        let (mut client, mut server) = stream_pair();
        // Старый клиент: голый JSON, EOF на write-стороне.
        let payload = serde_json::to_vec(&ClientRequest::Ping).expect("legacy payload");
        client.write_all(&payload).await.expect("legacy write");
        client.shutdown().await.expect("legacy eof");

        let (request, mode) = read_client_request(&mut server)
            .await
            .expect("server reads legacy request");
        assert_eq!(mode, FrameMode::Legacy);
        assert!(matches!(request, ClientRequest::Ping));

        write_daemon_response(&mut server, mode, &DaemonResponse::Ack {
            message: "ok".to_string(),
        })
        .await
        .expect("server writes legacy response");
        let mut buffer = Vec::new();
        client.read_to_end(&mut buffer).await.expect("client reads to eof");
        let response: DaemonResponse =
            serde_json::from_slice(&buffer).expect("legacy client parses raw json");
        assert!(matches!(response, DaemonResponse::Ack { .. }));
    }

    #[tokio::test]
    async fn legacy_payload_one_byte_over_limit_is_rejected_with_total_length() {
        let (mut client, mut server) = stream_pair();
        // Валидный JSON с ведущим '{' и хвостовыми пробелами: старый лимит
        // считал только rest и принимал MAX_FRAME_BYTES + 1 байт целиком.
        let mut payload = serde_json::to_vec(&ClientRequest::Ping).expect("legacy payload");
        payload.resize(MAX_FRAME_BYTES + 1, b' ');
        let writer = tokio::spawn(async move {
            client.write_all(&payload).await.expect("legacy write");
            client.shutdown().await.expect("legacy eof");
        });

        let error = read_client_request(&mut server)
            .await
            .expect_err("legacy payload over limit must be rejected");
        writer.await.expect("writer task");
        let message = format!("{error:#}");
        assert!(
            message.contains("too large"),
            "error must name the frame limit: {message}"
        );
        assert!(
            message.contains(&format!("{} bytes", MAX_FRAME_BYTES + 1)),
            "error must report the total payload length including the first byte: {message}"
        );
    }

    #[tokio::test]
    async fn legacy_payload_at_limit_is_accepted() {
        let (mut client, mut server) = stream_pair();
        let mut payload = serde_json::to_vec(&ClientRequest::Ping).expect("legacy payload");
        payload.resize(MAX_FRAME_BYTES, b' ');
        let writer = tokio::spawn(async move {
            client.write_all(&payload).await.expect("legacy write");
            client.shutdown().await.expect("legacy eof");
        });

        let (request, mode) = read_client_request(&mut server)
            .await
            .expect("legacy payload at exact limit must be accepted");
        writer.await.expect("writer task");
        assert_eq!(mode, FrameMode::Legacy);
        assert!(matches!(request, ClientRequest::Ping));
    }

    #[tokio::test]
    async fn oversized_frame_length_is_rejected_before_body() {
        let (mut client, mut server) = stream_pair();
        // Заголовок с длиной выше лимита: тела не пишем — ошибка обязана
        // случиться ДО аллокации тела.
        let mut header = Vec::new();
        header.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        header.extend_from_slice(&((MAX_FRAME_BYTES + 1) as u32).to_le_bytes());
        client.write_all(&header).await.expect("header write");
        let error = read_client_request(&mut server)
            .await
            .expect_err("oversized frame must be rejected");
        assert!(
            error.to_string().contains("too large"),
            "error must name the frame limit: {error:#}"
        );
    }

    #[tokio::test]
    async fn framed_request_gets_framed_response() {
        let (mut client, mut server) = stream_pair();
        write_message_framed(&mut client, &ClientRequest::Ping)
            .await
            .expect("client writes framed ping");
        let (request, mode) = read_client_request(&mut server)
            .await
            .expect("server reads framed request");
        assert_eq!(mode, FrameMode::Framed);
        assert!(matches!(request, ClientRequest::Ping));
        write_daemon_response(&mut server, mode, &DaemonResponse::Pong)
            .await
            .expect("server writes framed pong");
        let response: DaemonResponse =
            read_message_framed(&mut client).await.expect("client reads frame");
        assert!(matches!(response, DaemonResponse::Pong));
    }

    fn round_trip<T>(value: &T) -> T
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        let payload = serde_json::to_vec(value).expect("serialize ipc message");
        serde_json::from_slice(&payload).expect("deserialize ipc message")
    }

    #[test]
    fn user_rule_requests_round_trip_through_json() {
        let add = round_trip(&ClientRequest::UserRuleAdd {
            word: "vbh".to_string(),
            target: UserRuleTarget::Ru,
        });
        assert!(matches!(
            add,
            ClientRequest::UserRuleAdd { ref word, target: UserRuleTarget::Ru }
                if word == "vbh"
        ));

        let remove = round_trip(&ClientRequest::UserRuleRemove {
            word: "vbh".to_string(),
        });
        assert!(matches!(
            remove,
            ClientRequest::UserRuleRemove { ref word } if word == "vbh"
        ));

        let list = round_trip(&ClientRequest::UserRuleList);
        assert!(matches!(list, ClientRequest::UserRuleList));
    }

    #[test]
    fn user_rule_responses_round_trip_through_json() {
        let added = round_trip(&DaemonResponse::UserRuleAdded {
            added: true,
            total: 1,
        });
        assert!(matches!(
            added,
            DaemonResponse::UserRuleAdded {
                added: true,
                total: 1
            }
        ));

        let removed = round_trip(&DaemonResponse::UserRuleRemoved {
            removed: false,
            total: 0,
        });
        assert!(matches!(
            removed,
            DaemonResponse::UserRuleRemoved {
                removed: false,
                total: 0
            }
        ));

        let rules = vec![UserRule {
            word: "vbh".to_string(),
            target: UserRuleTarget::Ru,
            created_at_unix: 1_700_000_000,
        }];
        let listed = round_trip(&DaemonResponse::UserRules(rules.clone()));
        match listed {
            DaemonResponse::UserRules(parsed) => assert_eq!(parsed, rules),
            other => panic!("expected UserRules, got {other:?}"),
        }
    }

    #[test]
    fn daemon_status_capture_mode_defaults_to_passive_when_missing() {
        use super::DaemonStatus;
        use myswitcher_core::Layout;
        use myswitcher_platform::{
            BackendCapabilities, ClipboardCapability, PlatformDiagnostics, SessionType,
            SupportLevel,
        };

        let status = DaemonStatus {
            mode: "configured".to_string(),
            auto_switch: true,
            active_layout: Layout::EnUs,
            backend_name: "test-backend".to_string(),
            last_error: None,
            portable_mode: false,
            platform: PlatformDiagnostics {
                preferred_mode: "evdev".to_string(),
                session_type: SessionType::Headless,
                desktop_environment: None,
                compositor: None,
                backend: BackendCapabilities {
                    backend_name: "test-backend".to_string(),
                    support_level: SupportLevel::Full,
                    layout_query: true,
                    layout_switch: true,
                    raw_input_capture: true,
                    text_injection: true,
                    active_window_info: true,
                    clipboard_selection: true,
                    requires_input_devices: true,
                    notes: Vec::new(),
                },
                clipboard: ClipboardCapability {
                    available: false,
                    backend: None,
                    selected_text_supported: false,
                    details: String::new(),
                    missing_tools: Vec::new(),
                },
                evdev_access: false,
                uinput_access: false,
            },
            capture_mode: "grab".to_string(),
        };

        let mut value = serde_json::to_value(&status).expect("serialize status");
        let object = value.as_object_mut().expect("status is a JSON object");
        assert_eq!(
            object.get("capture_mode").and_then(|v| v.as_str()),
            Some("grab")
        );
        object.remove("capture_mode");

        let legacy: DaemonStatus =
            serde_json::from_value(value).expect("legacy status without capture_mode parses");
        assert_eq!(legacy.capture_mode, "passive");

        let round_tripped: DaemonStatus =
            serde_json::from_slice(&serde_json::to_vec(&status).expect("serialize")).expect("parse");
        assert_eq!(round_tripped.capture_mode, "grab");
    }

    #[test]
    fn user_rule_target_serializes_as_ru_or_en() {
        let payload = serde_json::to_string(&ClientRequest::UserRuleAdd {
            word: "vbh".to_string(),
            target: UserRuleTarget::Ru,
        })
        .unwrap();
        assert!(payload.contains("\"target\":\"ru\""), "payload: {payload}");

        let payload = serde_json::to_string(&ClientRequest::UserRuleAdd {
            word: "руддщ".to_string(),
            target: UserRuleTarget::En,
        })
        .unwrap();
        assert!(payload.contains("\"target\":\"en\""), "payload: {payload}");
    }
}
