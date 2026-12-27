//! Runpod REST v2 client. Only deserialize fields the cockpit needs; in
//! particular, pod environment variables must never enter the UI or logs.
use crate::vault::Secret;
use reqwest::{Client, StatusCode, redirect::Policy};
use serde::{Deserialize, de::DeserializeOwned};
use std::time::Duration;

pub mod catalog;
pub mod images;
pub mod migration;
pub mod operations;
pub mod start;

const BASE: &str = "https://api.runpod.io/v2";

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Error {
    Authentication,
    Forbidden,
    RateLimited,
    Network,
    InvalidResponse,
    Rejected,
    Conflict,
    UnknownOutcome,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Identity {
    pub id: String,
    pub email: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Pod {
    pub runtime: Option<Runtime>,
    #[serde(rename = "cudaVersion")]
    pub cuda_version: Option<String>,
    #[serde(default)]
    pub ports: Vec<String>,
    pub cloud: Option<String>,
    #[serde(rename = "startedAt")]
    pub started_at: Option<String>,
    pub ssh: Option<Ssh>,
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(default)]
    pub locked: bool,
    pub mounts: Option<Mounts>,
    pub name: String,
    pub id: String,
    pub status: String,
    pub gpu: Option<Gpu>,
    pub cost: f64,
    #[serde(rename = "dataCenterId")]
    pub location: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Runtime {
    pub uptime: Option<u64>,
}

impl Pod {
    pub fn container_running(&self) -> bool {
        self.status == "RUNNING"
            && self
                .runtime
                .as_ref()
                .and_then(|r| r.uptime)
                .is_some_and(|seconds| seconds > 0)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Ssh {
    pub proxy: Option<SshEndpoint>,
    pub direct: Option<SshEndpoint>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SshEndpoint {
    pub host: String,
    pub username: String,
    pub port: u16,
}

pub fn valid_proxy_user(user: &str) -> bool {
    !user.is_empty()
        && !user.starts_with('-')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

impl Pod {
    /// Internal HTTP ports exposed through the Runpod HTTPS proxy.
    pub fn http_ports(&self) -> Vec<u16> {
        let mut ports = Vec::new();
        for entry in &self.ports {
            let Some((port, protocol)) = entry.split_once('/') else {
                continue;
            };
            if !protocol.eq_ignore_ascii_case("http") {
                continue;
            }
            let Ok(port) = port.parse::<u16>() else {
                continue;
            };
            if port > 0 && !ports.contains(&port) {
                ports.push(port);
            }
        }
        ports
    }

    pub fn proxy_user(&self) -> Option<&str> {
        let endpoint = self.ssh.as_ref()?.proxy.as_ref()?;
        (self.status == "RUNNING"
            && endpoint.host == "ssh.runpod.io"
            && endpoint.port == 22
            && valid_proxy_user(&endpoint.username))
        .then_some(&endpoint.username)
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Mounts {
    pub persistent: Option<LocalDisk>,
    #[serde(default)]
    pub global: Vec<GlobalMount>,
    #[serde(default)]
    pub external: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    pub network: Vec<NetworkMount>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, serde::Serialize)]
pub struct LocalDisk {
    pub size: u32,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, serde::Serialize)]
pub struct GlobalMount {
    #[serde(rename = "volumeId")]
    pub volume_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, serde::Serialize)]
pub struct NetworkMount {
    #[serde(rename = "volumeId")]
    pub volume_id: String,
    pub path: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Gpu {
    pub id: String,
    pub count: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Volume {
    #[serde(rename = "type")]
    pub tier: String,
    pub name: String,
    pub id: String,
    pub size: u64,
    #[serde(rename = "dataCenter")]
    pub location: String,
}

impl Snapshot {
    pub fn attached(&self, id: &str) -> bool {
        self.pods
            .as_ref()
            .is_ok_and(|pods| pods.iter().any(|pod| pod.uses_volume(id)))
    }
}

impl Pod {
    pub fn uses_volume(&self, id: &str) -> bool {
        self.mounts
            .as_ref()
            .is_some_and(|mounts| mounts.network.iter().any(|mount| mount.volume_id == id))
    }
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub pods: Result<Vec<Pod>, Error>,
    pub volumes: Result<Vec<Volume>, Error>,
    pub balance: Result<f64, Error>,
}

#[derive(Deserialize)]
struct Balance {
    #[serde(rename = "balanceAmount")]
    amount: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pagination {
    next_cursor: Option<String>,
    has_next_page: bool,
}

#[derive(Deserialize)]
struct Page<T> {
    #[serde(rename = "pods", alias = "networkVolumes", alias = "templates")]
    items: Vec<T>,
    pagination: Pagination,
}

#[derive(Clone)]
pub struct Runpod {
    http: Client,
    key: Secret,
}

impl Runpod {
    pub fn new(key: Secret) -> Result<Self, Error> {
        if key.expose().is_empty() || !key.expose().bytes().all(|b| b.is_ascii_graphic()) {
            return Err(Error::Authentication);
        }
        let http = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|_| Error::Network)?;
        Ok(Self { http, key })
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, cursor: Option<&str>) -> Result<T, Error> {
        let mut request = self
            .http
            .get(format!("{BASE}/{path}"))
            .bearer_auth(self.key.expose());
        if let Some(value) = cursor {
            request = request.query(&[("cursor", value)]);
        }
        let response = request.send().await.map_err(|_| Error::Network)?;
        check_status(response.status())?;
        let bytes = response.bytes().await.map_err(|_| Error::Network)?;
        serde_json::from_slice(&bytes).map_err(|_| Error::InvalidResponse)
    }

    pub async fn identity(&self) -> Result<Identity, Error> {
        let user: Identity = self.get("account", None).await?;
        if user.id.is_empty() {
            return Err(Error::InvalidResponse);
        }
        Ok(user)
    }

    async fn list<T: DeserializeOwned>(&self, path: &str) -> Result<Vec<T>, Error> {
        let mut items = Vec::new();
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            let page: Page<T> = self.get(path, cursor.as_deref()).await?;
            items.extend(page.items);
            if !page.pagination.has_next_page {
                return Ok(items);
            }
            let next = page
                .pagination
                .next_cursor
                .filter(|v| !v.is_empty())
                .ok_or(Error::InvalidResponse)?;
            if !seen.insert(next.clone()) {
                return Err(Error::InvalidResponse);
            }
            cursor = Some(next);
        }
    }

    pub async fn snapshot(&self) -> Snapshot {
        let (pods, volumes, balance) = tokio::join!(
            self.list("pods"),
            self.list("network-volumes"),
            self.get::<Balance>("billing/balance", None)
        );
        Snapshot {
            pods,
            volumes,
            balance: balance.map(|b| b.amount),
        }
    }
}

fn check_status(status: StatusCode) -> Result<(), Error> {
    match status {
        s if s.is_success() => Ok(()),
        StatusCode::UNAUTHORIZED => Err(Error::Authentication),
        StatusCode::FORBIDDEN => Err(Error::Forbidden),
        StatusCode::TOO_MANY_REQUESTS => Err(Error::RateLimited),
        StatusCode::CONFLICT | StatusCode::NOT_FOUND => Err(Error::Conflict),
        s if s.is_client_error() => Err(Error::Rejected),
        _ => Err(Error::Network),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pod_pages_discard_unrelated_private_fields() {
        let page:Page<Pod>=serde_json::from_str(r#"{"pods":[{"id":"1","name":"CPU","cost":0.2,"dataCenterId":null,"status":"EXITED","env":{"TOKEN":"private-test-value"}}],"pagination":{"hasNextPage":true,"nextCursor":"opaque"}}"#).unwrap();
        assert_eq!(page.pagination.next_cursor.as_deref(), Some("opaque"));
        assert!(!format!("{:?}", page.items).contains("private-test-value"));
    }
}

/// Build the documented Runpod HTTPS proxy URL for a validated pod ID and port.
pub fn proxy_endpoint(pod_id: &str, port: u16) -> Option<String> {
    let valid_id = !pod_id.is_empty()
        && pod_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    (valid_id && port > 0).then(|| format!("https://{pod_id}-{port}.proxy.runpod.net"))
}

#[cfg(test)]
mod endpoint_tests {
    use super::*;

    #[test]
    fn http_ports_ignore_non_http_and_malformed_entries() {
        let pod: Pod = serde_json::from_value(serde_json::json!({"id":"abc-1","name":"test","cost":0.0,"status":"RUNNING","ports":["11434/http","22/tcp","8080/HTTP","bad","0/http","11434/http"]})).unwrap();
        assert_eq!(pod.http_ports(), vec![11434, 8080]);
        assert_eq!(
            proxy_endpoint("abc-1", 11434).as_deref(),
            Some("https://abc-1-11434.proxy.runpod.net")
        );
        assert!(proxy_endpoint("../evil", 80).is_none());
        assert!(proxy_endpoint("abc", 0).is_none());
    }
}
