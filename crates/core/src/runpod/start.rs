//! Preserve start errors without exposing response bodies, credentials or pod environment.
use super::{
    Error, Pod, Runpod, Snapshot, check_status,
    operations::{Action, Change, RequestExtras, stop_at_for_guard, valid_id},
};
use serde::Deserialize;
use std::time::Duration;
pub mod progress;

#[derive(Debug, Clone)]
pub enum Failure {
    Api(Error),
    Refused { message: String, capacity: bool },
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Api(error)
    }
}

fn capacity_message(message: &str) -> bool {
    let text = message.to_ascii_lowercase();
    if [
        "limit",
        "quota",
        "concurrency",
        "balance",
        "credit",
        "payment",
        "permission",
        "unauthorized",
        "invalid",
        "billing",
        "spend",
        "account suspended",
    ]
    .iter()
    .any(|term| text.contains(term))
    {
        return false;
    }
    [
        "no longer any instances",
        "no available instances",
        "no instances available",
        "no available gpu",
        "no gpu available",
        "no gpus available",
        "not enough gpus",
        "not enough free gpus",
        "not enough available gpus",
        "no free gpus",
        "no longer enough gpus",
        "insufficient gpus",
        "insufficient available gpus",
        "insufficient gpu capacity",
        "insufficient capacity",
        "out of stock",
        "gpu unavailable",
        "gpu is unavailable",
        "gpu is not available",
        "gpu not available",
        "gpu capacity unavailable",
        "gpus are not available",
        "gpus are no longer available",
        "gpu is no longer available",
        "gpu(s) are no longer available",
        "gpu(s) unavailable",
        "gpus unavailable",
        "required resources are no longer available",
        "no longer available on this machine",
    ]
    .iter()
    .any(|term| text.contains(term))
}

fn safe_text(value: &str, key: &str) -> String {
    let value = value.replace(key, "[redacted]");
    value
        .split_whitespace()
        .map(|word| {
            if word.contains("rpa_")
                || word.contains("rps_")
                || word.to_ascii_lowercase().contains("token=")
                || word.contains("://")
            {
                "[redacted]"
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(400)
        .collect()
}

pub(super) fn refusal(status: reqwest::StatusCode, bytes: &[u8], key: &str) -> Failure {
    // Read only documented error strings. An unexpected field or null value
    // must not hide the useful detail in the rest of the response.
    let body = serde_json::from_slice::<serde_json::Value>(bytes).unwrap_or_default();
    let code = body["code"].as_str().unwrap_or_default();
    let mut fields = ["title", "detail", "message", "error"]
        .into_iter()
        .filter_map(|field| body[field].as_str())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    if let Some(errors) = body["errors"].as_array() {
        fields.extend(
            errors
                .iter()
                .filter_map(|e| e.as_str().or_else(|| e["message"].as_str())),
        );
    }
    fields.dedup();
    let detail = fields.join(" · ");
    // A conflict can also mean a tier limit or an invalid state. Never infer
    // capacity from HTTP 409 alone or retry an unfamiliar machine code.
    let capacity = matches!(status.as_u16(), 400 | 409 | 422 | 503)
        && match code {
            "" if body["code"].is_null() || body["code"].is_string() => capacity_message(&detail),
            "GPU_UNAVAILABLE"
            | "GPU_NOT_AVAILABLE"
            | "INSUFFICIENT_GPU_CAPACITY"
            | "GPU_OUT_OF_STOCK" => true,
            _ => false,
        };
    let message = safe_text(&format!("HTTP {status} {code} {detail}"), key);
    Failure::Refused { message, capacity }
}

impl Runpod {
    pub async fn pod(&self, id: &str) -> Result<Pod, Error> {
        if !valid_id(id) {
            return Err(Error::InvalidResponse);
        }
        let pod: Pod = self.get(&format!("pods/{id}"), None).await?;
        if pod.id != id {
            return Err(Error::InvalidResponse);
        }
        Ok(pod)
    }

    pub async fn start_pod(
        &self,
        id: &str,
        snapshot: &Snapshot,
        retry: bool,
    ) -> Result<Pod, Failure> {
        self.start_with(id, snapshot, retry, RequestExtras::default())
            .await
    }

    pub async fn start_profile(
        &self,
        id: &str,
        snapshot: &Snapshot,
        guard_hours: Option<u32>,
    ) -> Result<Pod, Failure> {
        let stop_at = stop_at_for_guard(guard_hours)?;
        self.start_with(
            id,
            snapshot,
            false,
            RequestExtras {
                ports: None,
                stop_at: stop_at.as_deref(),
            },
        )
        .await
    }

    async fn start_with(
        &self,
        id: &str,
        snapshot: &Snapshot,
        retry: bool,
        extras: RequestExtras<'_>,
    ) -> Result<Pod, Failure> {
        let original = snapshot
            .pods
            .as_ref()
            .ok()
            .and_then(|pods| pods.iter().find(|p| p.id == id))
            .ok_or(Error::Conflict)?;
        if retry {
            let current = self.pod(id).await?;
            if matches!(
                current.status.as_str(),
                "RUNNING" | "STARTING" | "PROVISIONING"
            ) {
                return Ok(current);
            }
            if !current.permits(Action::Start)
                || current.started_at != original.started_at
                || current.status != original.status
                || current.locked
                || current.gpu.is_none()
            {
                return Err(Error::Conflict.into());
            }
        }
        let change = Change::Pod {
            id: id.into(),
            action: Action::Start,
        };
        let response = self.send_change_with(&change, snapshot, &extras).await?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|_| Error::UnknownOutcome)?;
        if !status.is_success() {
            return Err(refusal(status, &bytes, self.key.expose()));
        }
        let pod: Pod = serde_json::from_slice(&bytes).map_err(|_| Error::UnknownOutcome)?;
        if pod.id != id {
            return Err(Error::UnknownOutcome.into());
        }
        Ok(pod)
    }

    /// A short, bounded snapshot of host lifecycle events, never container output.
    /// Historical messages are for display only, not evidence for another start.
    pub async fn system_events(&self, id: &str) -> Result<Vec<String>, Error> {
        self.host_events(id, 24).await
    }

    pub async fn startup_events(&self, id: &str, initial: bool) -> Result<Vec<String>, Error> {
        self.host_events(id, if initial { 500 } else { 100 }).await
    }

    async fn host_events(&self, id: &str, tail: usize) -> Result<Vec<String>, Error> {
        if !valid_id(id) {
            return Err(Error::InvalidResponse);
        }
        let mut response = self
            .http
            .get(format!(
                "{}/pods/{id}/logs?source=system&tail={tail}",
                super::BASE
            ))
            .bearer_auth(self.key.expose())
            .send()
            .await
            .map_err(|_| Error::Network)?;
        check_status(response.status())?;
        let mut buffer = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
        const LIMIT: usize = 512 * 1024;
        while buffer.len() < LIMIT {
            match tokio::time::timeout_at(deadline, response.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    buffer.extend_from_slice(&chunk[..chunk.len().min(LIMIT - buffer.len())])
                }
                Ok(Err(_)) => return Err(Error::Network),
                _ => break,
            }
        }
        Ok(parse_events(&buffer, self.key.expose()))
    }
}

fn parse_events(buffer: &[u8], key: &str) -> Vec<String> {
    #[derive(Deserialize)]
    struct Line {
        source: String,
        line: String,
        ts: String,
    }
    String::from_utf8_lossy(buffer)
        .lines()
        .filter_map(|line| {
            let event: Line = serde_json::from_str(line.strip_prefix("data:")?.trim()).ok()?;
            if event.source != "system" {
                return None;
            }
            // Docker often nests the actual cause after hundreds of characters of OCI context.
            let detail = event
                .line
                .split_once("nvidia-container-cli:")
                .map(|(_, cause)| format!("Container error: nvidia-container-cli: {cause}"))
                .unwrap_or(event.line);
            Some(safe_text(&format!("{}  {}", event.ts, detail), key))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    #[test]
    fn classify_only_capacity_refusals_and_keep_the_server_detail() {
        let stopped_pod =
            br#"{"title":"Bad Request","detail":"Your Pod's GPUs are no longer available."}"#;
        assert!(matches!(
            refusal(StatusCode::BAD_REQUEST, stopped_pod, "test-key"),
            Failure::Refused { capacity: true, .. }
        ));
        let error=refusal(StatusCode::BAD_REQUEST,br#"{"title":"Bad Request","detail":"Not enough free GPUs on the host machine", "code":null,"errors":null}"#,"test-key");
        let Failure::Refused { message, capacity } = error else {
            panic!("expected server refusal")
        };
        assert!(capacity);
        assert!(message.contains("400") && message.contains("host machine"));
        for body in [
            r#"{"detail":"Insufficient balance"}"#,
            r#"{"code":"GPU_CONCURRENCY_EXCEEDED","detail":"No GPUs available"}"#,
            r#"{"code":"UNKNOWN","detail":"No GPUs available"}"#,
            r#"{"detail":"Action not available for pod in current state"}"#,
            r#"{"detail":"Insufficient capacity due to account limit"}"#,
            "unexpected response",
        ] {
            assert!(matches!(
                refusal(StatusCode::CONFLICT, body.as_bytes(), "test-key"),
                Failure::Refused {
                    capacity: false,
                    ..
                }
            ));
        }
    }

    #[test]
    fn log_preview_excludes_container_events_and_redacts_credentials() {
        let data=b"data: {\"source\":\"container\",\"line\":\"private\",\"ts\":\"01\"}\n\ndata: {\"source\":\"system\",\"line\":\"Failed test-key\",\"ts\":\"02\"}\n\n";
        assert_eq!(parse_events(data, "test-key"), ["02 Failed [redacted]"]);
    }

    #[test]
    fn parses_long_host_oci_error_and_detects_required_cuda() {
        let detail = format!(
            "error starting container: {} nvidia-container-cli: requirement error: unsatisfied condition: cuda>=13.2, please update your driver",
            "x".repeat(420)
        );
        let event = serde_json::json!({
            "source": "system",
            "line": detail,
            "ts": "2026-01-01T00:00:00Z",
        });
        let data = format!("data: {event}\n\n");
        let events = parse_events(data.as_bytes(), "test-key");
        assert_eq!(events.len(), 1);
        assert!(events[0].contains("nvidia-container-cli: requirement error"));
        assert!(events[0].len() <= 400);
        let mut progress = progress::Progress::default();
        progress.observe(&events, None);
        assert_eq!(progress.required_cuda(), Some("13.2"));
        assert!(progress.last_error.is_some());
    }

    #[tokio::test]
    async fn start_profile_rejects_invalid_guard_hours_before_snapshot_lookup() {
        let runpod = Runpod::new(crate::vault::Secret::new("test-key".into())).unwrap();
        let snapshot = Snapshot {
            pods: Ok(vec![]),
            volumes: Ok(vec![]),
            balance: Ok(0.),
        };
        for hours in [0, 8761] {
            assert!(matches!(
                runpod.start_profile("pod1", &snapshot, Some(hours)).await,
                Err(Failure::Api(Error::Rejected))
            ));
        }
    }

    #[test]
    fn container_running_requires_running_status_and_positive_uptime() {
        let pod = |extra: serde_json::Value| -> Pod {
            let mut value = serde_json::json!({
                "name": "pod",
                "id": "pod-id",
                "status": "RUNNING",
                "cost": 0.0,
            });
            if let (Some(object), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
                object.extend(extra.clone());
            }
            serde_json::from_value(value).unwrap()
        };
        assert!(!pod(serde_json::json!({})).container_running());
        assert!(!pod(serde_json::json!({"runtime": null})).container_running());
        assert!(!pod(serde_json::json!({"runtime": {"uptime": 0}})).container_running());
        assert!(pod(serde_json::json!({"runtime": {"uptime": 1}})).container_running());
    }
}
