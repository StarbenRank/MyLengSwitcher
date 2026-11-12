use std::path::Path;

use anyhow::{Context, Result};
use myswitcher_core::{Decision, DecisionContext, Layout, UserRule, UserRuleTarget};
use myswitcher_platform::PlatformDiagnostics;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub mode: String,
    pub auto_switch: bool,
    pub active_layout: Layout,
    pub backend_name: String,
    pub last_error: Option<String>,
    pub portable_mode: bool,
    pub platform: PlatformDiagnostics,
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
}

pub async fn request(path: &Path, message: &ClientRequest) -> Result<DaemonResponse> {
    let mut stream = UnixStream::connect(path)
        .await
        .with_context(|| format!("failed to connect to {}", path.display()))?;
    write_message(&mut stream, message).await?;
    stream
        .shutdown()
        .await
        .context("failed to close write side")?;
    read_message(&mut stream).await
}

pub async fn write_message<T>(stream: &mut UnixStream, value: &T) -> Result<()>
where
    T: Serialize,
{
    let payload = serde_json::to_vec(value).context("failed to serialize ipc message")?;
    stream
        .write_all(&payload)
        .await
        .context("failed to write ipc payload")
}

pub async fn read_message<T>(stream: &mut UnixStream) -> Result<T>
where
    T: DeserializeOwned,
{
    let mut buffer = Vec::new();
    stream
        .read_to_end(&mut buffer)
        .await
        .context("failed to read ipc payload")?;

    serde_json::from_slice(&buffer).context("failed to parse ipc payload")
}

#[cfg(test)]
mod tests {
    use super::{ClientRequest, DaemonResponse};
    use myswitcher_core::{UserRule, UserRuleTarget};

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
