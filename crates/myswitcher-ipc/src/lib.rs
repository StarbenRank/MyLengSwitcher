use std::path::Path;

use anyhow::{Context, Result};
use myswitcher_core::{Decision, DecisionContext, Layout};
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum DaemonResponse {
    Pong,
    Ack { message: String },
    Status(DaemonStatus),
    Stats(StatsSnapshot),
    Decision(Decision),
    SelectedTextConversion { text: String },
    Error { message: String },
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
