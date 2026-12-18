use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rago_core::RagoError;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::audit::ChainedAuditEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SiemFormat {
    SyslogRfc5424,
    Cef,
    OtlpJson,
}

/// Formats a `ChainedAuditEntry` as an RFC 5424 Syslog message.
pub fn format_syslog_rfc5424(entry: &ChainedAuditEntry, app_name: &str) -> String {
    // Facility 16 (local0) * 8 + Severity 6 (informational) = 134
    let pri = if entry.record.outcome == "denied" || entry.record.outcome == "blocked" {
        132 // local0.warning
    } else {
        134 // local0.info
    };
    let ts = entry.record.timestamp.to_rfc3339();
    format!(
        "<{pri}>1 {ts} rago-host {app_name} - {event_id} [rago@55555 seq=\"{seq}\" tenant=\"{tenant}\" run=\"{run}\" hash=\"{hash}\"] actor={actor} action={action} outcome={outcome}",
        event_id = entry.record.event_id,
        seq = entry.seq_no,
        tenant = entry.record.tenant_id,
        run = entry.record.run_id,
        hash = entry.entry_hash,
        actor = entry.record.actor,
        action = entry.record.action,
        outcome = entry.record.outcome,
    )
}

/// Formats a `ChainedAuditEntry` in ArcSight / SIEM Common Event Format (CEF:0).
pub fn format_cef(entry: &ChainedAuditEntry) -> String {
    let severity = match entry.record.outcome.as_str() {
        "blocked" | "denied" => 7,
        "paused" => 5,
        _ => 3,
    };
    let esc = |s: &str| s.replace('\\', "\\\\").replace('|', "\\|");
    format!(
        "CEF:0|Rago|RagoSDK|0.1|{}|{}|{}|externalId={} suser={} cs1={} cs1Label=tenantId cs2={} cs2Label=runId cs3={} cs3Label=blake3Hash cn1={} cn1Label=seqNo outcome={}",
        esc(&entry.record.action),
        esc(&entry.record.action),
        severity,
        entry.record.event_id,
        entry.record.actor,
        entry.record.tenant_id,
        entry.record.run_id,
        entry.entry_hash,
        entry.seq_no,
        entry.record.outcome,
    )
}

/// Formats a `ChainedAuditEntry` as an OTLP-compatible structured JSON LogRecord envelope.
pub fn format_otlp_log_json(entry: &ChainedAuditEntry) -> serde_json::Value {
    let time_unix_nano = entry
        .record
        .timestamp
        .timestamp_nanos_opt()
        .unwrap_or_default()
        .to_string();
    json!({
        "resourceLogs": [{
            "resource": {
                "attributes": [
                    {"key": "service.name", "value": {"stringValue": "rago-sdk"}}
                ]
            },
            "scopeLogs": [{
                "logRecords": [{
                    "timeUnixNano": time_unix_nano,
                    "severityText": if entry.record.outcome == "blocked" || entry.record.outcome == "denied" { "WARN" } else { "INFO" },
                    "body": {"stringValue": format!("{}:{}", entry.record.action, entry.record.outcome)},
                    "attributes": [
                        {"key": "rago.seq_no", "value": {"intValue": entry.seq_no}},
                        {"key": "rago.event_id", "value": {"stringValue": entry.record.event_id}},
                        {"key": "rago.tenant_id", "value": {"stringValue": entry.record.tenant_id}},
                        {"key": "rago.run_id", "value": {"stringValue": entry.record.run_id}},
                        {"key": "rago.actor", "value": {"stringValue": entry.record.actor}},
                        {"key": "rago.prev_hash", "value": {"stringValue": entry.prev_hash}},
                        {"key": "rago.entry_hash", "value": {"stringValue": entry.entry_hash}}
                    ]
                }]
            }]
        }]
    })
}

/// Pluggable SIEM destination sink receiving hash-chained audit entries.
#[async_trait]
pub trait SiemSink: Send + Sync {
    async fn send(&self, entry: &ChainedAuditEntry) -> Result<(), RagoError>;
}

/// In-memory SIEM sink capturing formatted payloads for tests and local inspection.
#[derive(Debug, Clone)]
pub struct InMemorySiemSink {
    format: SiemFormat,
    payloads: Arc<Mutex<Vec<String>>>,
}

impl InMemorySiemSink {
    pub fn new(format: SiemFormat) -> Self {
        Self {
            format,
            payloads: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn payloads(&self) -> Result<Vec<String>, RagoError> {
        let guard = self
            .payloads
            .lock()
            .map_err(|_| RagoError::Internal("SIEM sink lock poisoned".to_string()))?;
        Ok(guard.clone())
    }
}

#[async_trait]
impl SiemSink for InMemorySiemSink {
    async fn send(&self, entry: &ChainedAuditEntry) -> Result<(), RagoError> {
        let body = render_payload(entry, self.format)?;
        let mut guard = self
            .payloads
            .lock()
            .map_err(|_| RagoError::Internal("SIEM sink lock poisoned".to_string()))?;
        guard.push(body);
        Ok(())
    }
}

/// HTTP SIEM / OTLP Collector sink (`reqwest`).
#[derive(Debug, Clone)]
pub struct HttpSiemSink {
    endpoint: String,
    format: SiemFormat,
    bearer_token: Option<String>,
    client: reqwest::Client,
}

impl HttpSiemSink {
    pub fn new(endpoint: impl Into<String>, format: SiemFormat) -> Self {
        Self {
            endpoint: endpoint.into(),
            format,
            bearer_token: None,
            client: reqwest::Client::new(),
        }
    }

    pub fn with_bearer_token(mut self, token: impl Into<String>) -> Self {
        self.bearer_token = Some(token.into());
        self
    }
}

#[async_trait]
impl SiemSink for HttpSiemSink {
    async fn send(&self, entry: &ChainedAuditEntry) -> Result<(), RagoError> {
        let payload = render_payload(entry, self.format)?;
        let content_type = match self.format {
            SiemFormat::OtlpJson => "application/json",
            SiemFormat::SyslogRfc5424 | SiemFormat::Cef => "text/plain; charset=utf-8",
        };
        let mut req = self
            .client
            .post(&self.endpoint)
            .header("content-type", content_type)
            .body(payload);
        if let Some(tok) = &self.bearer_token {
            req = req.bearer_auth(tok);
        }
        let resp = req
            .send()
            .await
            .map_err(|_| RagoError::Internal("SIEM HTTP delivery failed".to_string()))?;
        if !resp.status().is_success() {
            return Err(RagoError::Internal(format!(
                "SIEM HTTP collector returned status {}",
                resp.status().as_u16()
            )));
        }
        Ok(())
    }
}

fn render_payload(entry: &ChainedAuditEntry, format: SiemFormat) -> Result<String, RagoError> {
    match format {
        SiemFormat::SyslogRfc5424 => Ok(format_syslog_rfc5424(entry, "rago-server")),
        SiemFormat::Cef => Ok(format_cef(entry)),
        SiemFormat::OtlpJson => Ok(serde_json::to_string(&format_otlp_log_json(entry))?),
    }
}

#[cfg(test)]
mod tests {
    use rago_core::{AuditExporter, AuditRecord};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::audit::{TamperEvidentAuditConfig, TamperEvidentAuditExporter};

    #[tokio::test]
    async fn siem_formats_and_http_wiremock_export_work() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/logs"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let cef_sink = Arc::new(InMemorySiemSink::new(SiemFormat::Cef));
        let syslog_sink = Arc::new(InMemorySiemSink::new(SiemFormat::SyslogRfc5424));
        let otlp_sink = Arc::new(HttpSiemSink::new(
            format!("{}/v1/logs", server.uri()),
            SiemFormat::OtlpJson,
        ));

        let exporter = TamperEvidentAuditExporter::new(TamperEvidentAuditConfig::default())
            .with_siem_sink(cef_sink.clone())
            .with_siem_sink(syslog_sink.clone())
            .with_siem_sink(otlp_sink);

        let rec = AuditRecord::new("tenant-vn", "run-7", "agent-sec", "policy_deny", "blocked");
        exporter.export(&rec).await.unwrap();

        let cef_out = cef_sink.payloads().unwrap();
        assert!(cef_out[0].starts_with("CEF:0|Rago|RagoSDK|0.1|policy_deny|"));
        assert!(cef_out[0].contains("cs3Label=blake3Hash"));

        let syslog_out = syslog_sink.payloads().unwrap();
        assert!(syslog_out[0].starts_with("<132>1 "));
        assert!(syslog_out[0].contains("rago@55555"));
    }
}
