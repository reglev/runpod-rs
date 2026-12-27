//! Explicit REST mutations. Do not retry writes after ambiguous network failures.
use super::{
    BASE, Error, Pod, Runpod, Snapshot,
    catalog::{Offer, Stock},
    check_status,
};
use chrono::{Duration, SecondsFormat, Utc};
use reqwest::Method;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Start,
    Stop,
    Restart,
    Terminate,
}

impl Action {
    pub fn code(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
            Self::Terminate => "terminate",
        }
    }
}

impl Pod {
    pub fn permits(&self, action: Action) -> bool {
        (!self.locked || action == Action::Start) && self.actions.iter().any(|a| a == action.code())
    }
}

#[derive(Clone, Debug)]
pub enum Change {
    Pod {
        id: String,
        action: Action,
    },
    RenamePod {
        id: String,
        name: String,
    },
    Deploy {
        offer: Offer,
        name: String,
        image: String,
        template: bool,
        disk: u32,
        volume: Option<String>,
        ssh: bool,
    },
    CreateVolume {
        name: String,
        location: String,
        tier: String,
        size: u64,
    },
    UpdateVolume {
        id: String,
        name: String,
        size: u64,
    },
    DeleteVolume {
        id: String,
    },
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.chars().any(char::is_control)
}

#[derive(Default)]
pub(super) struct RequestExtras<'a> {
    pub ports: Option<&'a [String]>,
    pub stop_at: Option<&'a str>,
}

pub(super) fn stop_at_for_guard(
    guard_hours: Option<u32>,
) -> Result<Option<String>, super::start::Failure> {
    match guard_hours {
        None => Ok(None),
        Some(hours) if (1..=8760).contains(&hours) => {
            let stop = Utc::now() + Duration::hours(i64::from(hours));
            Ok(Some(stop.to_rfc3339_opts(SecondsFormat::Secs, true)))
        }
        Some(_) => Err(Error::Rejected.into()),
    }
}

impl Change {
    pub fn deletion_id(&self) -> Option<&str> {
        match self {
            Self::DeleteVolume { id }
            | Self::Pod {
                id,
                action: Action::Terminate,
            } => Some(id),
            _ => None,
        }
    }

    pub fn valid_for(&self, snapshot: &Snapshot) -> bool {
        let pod = |id: &str| snapshot.pods.as_ref().ok()?.iter().find(|p| p.id == id);
        let volume = |id: &str| snapshot.volumes.as_ref().ok()?.iter().find(|v| v.id == id);
        match self {
            Self::Pod { id, action } => valid_id(id) && pod(id).is_some_and(|p| p.permits(*action)),
            Self::RenamePod { id, name } => {
                valid_id(id) && valid_name(name) && pod(id).is_some_and(|p| p.name != *name)
            }
            Self::Deploy {
                offer,
                name,
                image,
                disk,
                volume: mount,
                ..
            } => {
                valid_name(name)
                    && !image.is_empty()
                    && !image.chars().any(char::is_whitespace)
                    && *disk > 0
                    && offer.count > 0
                    && offer.location.availability != Stock::None
                    && mount.as_ref().is_none_or(|id| {
                        volume(id).is_some_and(|v| v.location == offer.location.id)
                    })
            }
            Self::CreateVolume {
                name,
                location,
                tier,
                size,
            } => {
                valid_name(name)
                    && !location.is_empty()
                    && !tier.is_empty()
                    && (10..=4096).contains(size)
            }
            Self::UpdateVolume { id, name, size } => {
                valid_id(id)
                    && valid_name(name)
                    && volume(id).is_some_and(|v| {
                        *size >= v.size && *size <= 4096 && (*name != v.name || *size != v.size)
                    })
            }
            Self::DeleteVolume { id } => {
                valid_id(id)
                    && volume(id).is_some()
                    && snapshot.pods.is_ok()
                    && !snapshot.attached(id)
            }
        }
    }

    #[cfg(test)]
    fn request(&self) -> (Method, String, Option<Value>) {
        self.request_with(&RequestExtras::default())
    }

    fn request_with(&self, extras: &RequestExtras<'_>) -> (Method, String, Option<Value>) {
        match self {
            Self::Pod {
                id,
                action: Action::Terminate,
            } => (Method::DELETE, format!("pods/{id}"), None),
            Self::Pod { id, action } => {
                let mut body = json!({"action":action.code()});
                if *action == Action::Start
                    && let Some(stop_at) = extras.stop_at
                {
                    body["stopAt"] = json!(stop_at);
                }
                (Method::POST, format!("pods/{id}/action"), Some(body))
            }
            Self::RenamePod { id, name } => (
                Method::PATCH,
                format!("pods/{id}"),
                Some(json!({"name":name})),
            ),
            Self::Deploy {
                offer,
                name,
                image,
                template,
                disk,
                volume,
                ssh,
            } => {
                let mut body = json!({"name":name,"gpu":{"id":offer.id,"count":offer.count},"cloud":offer.cloud.code(),"disk":disk});
                if !offer.location.id.is_empty() {
                    body["dataCenterIds"] = json!([offer.location.id]);
                }
                if *ssh {
                    body["startSsh"] = json!(true);
                }
                body[if *template { "templateId" } else { "image" }] = json!(image);
                if let Some(ports) = extras.ports {
                    body["ports"] = json!(ports);
                }
                if let Some(stop_at) = extras.stop_at {
                    body["stopAt"] = json!(stop_at);
                }
                if let Some(id) = volume {
                    body["mounts"] = json!({"network":[{"volumeId":id,"path":"/workspace"}]});
                }
                (Method::POST, "pods".into(), Some(body))
            }
            Self::CreateVolume {
                name,
                location,
                tier,
                size,
            } => (
                Method::POST,
                "network-volumes".into(),
                Some(json!({"name":name,"size":size,"dataCenter":location,"type":tier})),
            ),
            Self::UpdateVolume { id, name, size } => (
                Method::PATCH,
                format!("network-volumes/{id}"),
                Some(json!({"name":name,"size":size})),
            ),
            Self::DeleteVolume { id } => (Method::DELETE, format!("network-volumes/{id}"), None),
        }
    }
}

impl Runpod {
    /// A successful unqueued create returns the full pod. Use it immediately:
    /// the list endpoint can lag behind a newly allocated pod.
    pub async fn deploy(
        &self,
        change: &Change,
        snapshot: &Snapshot,
    ) -> Result<Pod, super::start::Failure> {
        self.deploy_with(change, snapshot, RequestExtras::default())
            .await
    }

    pub async fn deploy_profile(
        &self,
        change: &Change,
        snapshot: &Snapshot,
        ports: &[String],
        guard_hours: Option<u32>,
    ) -> Result<Pod, super::start::Failure> {
        let stop_at = stop_at_for_guard(guard_hours)?;
        self.deploy_with(
            change,
            snapshot,
            RequestExtras {
                ports: Some(ports),
                stop_at: stop_at.as_deref(),
            },
        )
        .await
    }

    async fn deploy_with(
        &self,
        change: &Change,
        snapshot: &Snapshot,
        extras: RequestExtras<'_>,
    ) -> Result<Pod, super::start::Failure> {
        if !matches!(change, Change::Deploy { .. }) {
            return Err(Error::Conflict.into());
        }
        let response = self.send_change_with(change, snapshot, &extras).await?;
        let status = response.status();
        if status.is_server_error()
            || status == reqwest::StatusCode::ACCEPTED
            || status == reqwest::StatusCode::REQUEST_TIMEOUT
        {
            return Err(Error::UnknownOutcome.into());
        }
        let bytes = response.bytes().await.map_err(|_| Error::UnknownOutcome)?;
        if matches!(status.as_u16(), 400 | 409 | 422) {
            return Err(super::start::refusal(status, &bytes, self.key.expose()));
        }
        check_status(status)?;
        let pod: Pod = serde_json::from_slice(&bytes).map_err(|_| Error::UnknownOutcome)?;
        if !valid_id(&pod.id) {
            return Err(Error::UnknownOutcome.into());
        }
        Ok(pod)
    }

    pub(super) async fn send_change(
        &self,
        change: &Change,
        snapshot: &Snapshot,
    ) -> Result<reqwest::Response, Error> {
        self.send_change_with(change, snapshot, &RequestExtras::default())
            .await
    }

    pub(super) async fn send_change_with(
        &self,
        change: &Change,
        snapshot: &Snapshot,
        extras: &RequestExtras<'_>,
    ) -> Result<reqwest::Response, Error> {
        if !change.valid_for(snapshot) {
            return Err(Error::Conflict);
        }
        // A mount may have been added while the confirmation dialog was open.
        if let Change::DeleteVolume { id } = change {
            let pods = self.list::<Pod>("pods?includeClusterPods=true").await?;
            if pods.iter().any(|p| p.uses_volume(id)) {
                return Err(Error::Conflict);
            }
        }
        let (method, path, body) = change.request_with(extras);
        let mut request = self
            .http
            .request(method, format!("{BASE}/{path}"))
            .bearer_auth(self.key.expose());
        if let Some(body) = body {
            request = request
                .header("Content-Type", "application/json")
                .body(body.to_string());
        }
        request.send().await.map_err(|_| Error::UnknownOutcome)
    }

    pub async fn apply(
        &self,
        change: &Change,
        snapshot: &Snapshot,
    ) -> Result<Option<String>, Error> {
        let response = self.send_change(change, snapshot).await?;
        if response.status().is_server_error() {
            return Err(Error::UnknownOutcome);
        }
        check_status(response.status())?;
        if matches!(change, Change::Deploy { .. } | Change::CreateVolume { .. }) {
            #[derive(serde::Deserialize)]
            struct Created {
                id: String,
            }
            let bytes = response.bytes().await.map_err(|_| Error::UnknownOutcome)?;
            let created: Created =
                serde_json::from_slice(&bytes).map_err(|_| Error::UnknownOutcome)?;
            return Ok(Some(created.id));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runpod::catalog::{Cloud, Location};

    fn snapshot() -> Snapshot {
        Snapshot {
            pods:Ok(serde_json::from_str(r#"[{"name":"training","id":"pod1","actions":["stop","terminate"],"status":"RUNNING","cost":0.4,"mounts":{"network":[{"volumeId":"vol1","path":"/workspace"}]},"ssh":{"proxy":{"host":"ssh.runpod.io","username":"pod1-user","port":22}}}]"#).unwrap()),
            volumes:Ok(serde_json::from_str(r#"[{"id":"vol1","name":"models","size":100,"type":"STANDARD","dataCenter":"DC-1"}]"#).unwrap()),balance:Ok(0.),
        }
    }

    #[test]
    fn respects_server_actions_locks_and_mounts() {
        let mut data = snapshot();
        let pod = |action| Change::Pod {
            id: "pod1".into(),
            action,
        };
        assert!(!pod(Action::Start).valid_for(&data));
        assert!(pod(Action::Stop).valid_for(&data));
        assert_eq!(pod(Action::Stop).request().1, "pods/pod1/action");
        data.pods.as_mut().unwrap()[0].locked = true;
        assert!(!pod(Action::Terminate).valid_for(&data));
        let delete = Change::DeleteVolume { id: "vol1".into() };
        assert!(!delete.valid_for(&data));
        data.pods = Err(Error::Forbidden);
        assert!(!delete.valid_for(&data));
        data.pods = Ok(vec![]);
        assert!(delete.valid_for(&data));
        assert!(
            !Change::UpdateVolume {
                id: "vol1".into(),
                name: "models".into(),
                size: 99
            }
            .valid_for(&data)
        );
    }

    #[test]
    fn deployment_only_mounts_volumes_in_the_target_datacenter() {
        let data = snapshot();
        let deploy = |site: &str| Change::Deploy {
            offer: Offer {
                id: "GPU-ID".into(),
                name: "GPU".into(),
                memory: 24,
                location: Location {
                    id: site.into(),
                    name: site.into(),
                    availability: Stock::High,
                },
                hourly: 1.,
                cloud: Cloud::Secure,
                count: 2,
            },
            name: "test".into(),
            image: "template-1".into(),
            template: true,
            disk: 20,
            volume: Some("vol1".into()),
            ssh: true,
        };
        assert!(!deploy("DC-2").valid_for(&data));
        let change = deploy("DC-1");
        assert!(change.valid_for(&data));
        let body = change.request().2.unwrap();
        assert_eq!(body["gpu"]["count"], 2);
        assert_eq!(body["mounts"]["network"][0]["volumeId"], "vol1");
        assert_eq!(body["templateId"], "template-1");
        assert!(body.get("image").is_none());
    }

    #[test]
    fn profile_bodies_add_ports_and_absolute_stop_at() {
        let data = snapshot();
        let change = Change::Deploy {
            offer: Offer {
                id: "GPU-ID".into(),
                name: "GPU".into(),
                memory: 24,
                location: Location {
                    id: "DC-1".into(),
                    name: "DC-1".into(),
                    availability: Stock::High,
                },
                hourly: 1.,
                cloud: Cloud::Secure,
                count: 2,
            },
            name: "test".into(),
            image: "template-1".into(),
            template: true,
            disk: 20,
            volume: Some("vol1".into()),
            ssh: true,
        };
        assert!(change.valid_for(&data));
        let stop_at = stop_at_for_guard(Some(2)).unwrap().unwrap();
        let parsed = chrono::DateTime::parse_from_rfc3339(&stop_at).unwrap();
        assert_eq!(parsed.offset().local_minus_utc(), 0);
        assert!(stop_at.ends_with('Z'));
        assert!(parsed.with_timezone(&Utc) > Utc::now());
        let ports = vec!["8080/http".to_string(), "22/tcp".to_string()];
        let extras = RequestExtras {
            ports: Some(&ports),
            stop_at: Some(&stop_at),
        };
        let body = change.request_with(&extras).2.unwrap();
        assert_eq!(body["ports"], json!(["8080/http", "22/tcp"]));
        assert_eq!(body["stopAt"], stop_at.as_str());
        let body = change.request().2.unwrap();
        assert!(body.get("ports").is_none());
        assert!(body.get("stopAt").is_none());
        let start = Change::Pod {
            id: "pod1".into(),
            action: Action::Start,
        };
        assert_eq!(
            start.request_with(&extras).2.unwrap(),
            json!({"action": "start", "stopAt": stop_at.as_str()})
        );
        let stop = Change::Pod {
            id: "pod1".into(),
            action: Action::Stop,
        };
        assert_eq!(
            stop.request_with(&extras).2.unwrap(),
            json!({"action": "stop"})
        );
        assert_eq!(stop_at_for_guard(None).unwrap(), None);
        for hours in [1, 8760] {
            assert!(stop_at_for_guard(Some(hours)).unwrap().is_some());
        }
        for hours in [0, 8761] {
            assert!(matches!(
                stop_at_for_guard(Some(hours)),
                Err(crate::runpod::start::Failure::Api(Error::Rejected))
            ));
        }
    }

    #[tokio::test]
    async fn deploy_profile_rejects_invalid_guard_hours_before_network() {
        let runpod = Runpod::new(crate::vault::Secret::new("test-key".into())).unwrap();
        let data = snapshot();
        let change = Change::Deploy {
            offer: Offer {
                id: "GPU-ID".into(),
                name: "GPU".into(),
                memory: 24,
                location: Location {
                    id: "DC-1".into(),
                    name: "DC-1".into(),
                    availability: Stock::High,
                },
                hourly: 1.,
                cloud: Cloud::Secure,
                count: 2,
            },
            name: "test".into(),
            image: "template-1".into(),
            template: true,
            disk: 20,
            volume: Some("vol1".into()),
            ssh: true,
        };
        for hours in [0, 8761] {
            assert!(matches!(
                runpod
                    .deploy_profile(&change, &data, &[], Some(hours))
                    .await,
                Err(crate::runpod::start::Failure::Api(Error::Rejected))
            ));
        }
    }

    #[test]
    fn only_running_pods_with_a_valid_proxy_endpoint_can_launch_ssh() {
        let mut pod = snapshot().pods.unwrap().remove(0);
        assert_eq!(pod.proxy_user(), Some("pod1-user"));
        pod.status = "EXITED".into();
        assert_eq!(pod.proxy_user(), None);
        pod.status = "RUNNING".into();
        pod.ssh.as_mut().unwrap().proxy.as_mut().unwrap().host = "unrelated.example".into();
        assert_eq!(pod.proxy_user(), None);
    }
}
