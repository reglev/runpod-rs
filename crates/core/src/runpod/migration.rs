//! Re-provision a stopped GPU pod without deleting the original resources.
mod local;
use super::{
    BASE, Error, Gpu, NetworkMount, Pod, Runpod, Snapshot,
    catalog::{Cloud, Offer, Stock},
    operations::{Action, valid_id},
    start::{self, Failure},
};
pub use local::Phase;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};

/// The non-secret resource identity the user reviewed. Keep it fixed across retries.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub source: String,
    pub location: String,
    pub gpu: Gpu,
    pub cloud: Cloud,
    pub mounts: Vec<NetworkMount>,
    pub global: Vec<super::GlobalMount>,
    pub disk: Option<super::LocalDisk>,
    pub storage_known: bool,
    pub max_hourly: f64,
    name: String,
    started_at: Option<String>,
}

impl Plan {
    pub fn from_pod(pod: &Pod) -> Option<Self> {
        let empty = super::Mounts::default();
        let mounts = pod.mounts.as_ref().unwrap_or(&empty);
        if !matches!(pod.status.as_str(), "EXITED" | "ERROR")
            || !pod.permits(Action::Start)
            || pod.locked
            || !valid_id(&pod.id)
            || (mounts.persistent.is_some()
                && (!mounts.network.is_empty() || !mounts.global.is_empty()))
            || !mounts.external.is_empty()
            || mounts.global.len() > 1
            || !pod.cost.is_finite()
            || pod.cost < 0.
        {
            return None;
        }
        let cloud = match pod.cloud.as_deref()? {
            "SECURE" => Cloud::Secure,
            "COMMUNITY" => Cloud::Community,
            _ => return None,
        };
        // A stopped pod may omit its data center. Explicit migration to a
        // chosen offer does not need it when no network volume is attached;
        // same-site automatic migration still requires a known location.
        let location = pod
            .location
            .clone()
            .filter(|v| !v.is_empty())
            .or_else(|| mounts.network.is_empty().then(String::new))?;
        Some(Self {
            source: pod.id.clone(),
            name: pod.name.clone(),
            location,
            gpu: pod.gpu.clone()?,
            cloud,
            mounts: mounts.network.clone(),
            disk: mounts.persistent.clone(),
            global: mounts.global.clone(),
            storage_known: pod.mounts.is_some(),
            max_hourly: pod.cost,
            started_at: pod.started_at.clone(),
        })
    }

    pub fn available(pod: &Pod, data: &Snapshot) -> Option<Self> {
        let plan = Self::from_pod(pod)?;
        let pods = data.pods.as_ref().ok()?;
        let safe = plan.mounts.iter().all(|m| {
            data.volumes.as_ref().is_ok_and(|volumes| {
                volumes
                    .iter()
                    .any(|v| v.id == m.volume_id && v.location == plan.location)
            })
        }) && plan.exclusive(pods);
        safe.then_some(plan)
    }

    fn exclusive(&self, pods: &[Pod]) -> bool {
        !pods.iter().any(|pod| {
            pod.id != self.source
                && !matches!(pod.status.as_str(), "EXITED" | "TERMINATED")
                && (self.mounts.iter().any(|m| pod.uses_volume(&m.volume_id))
                    || pod.mounts.as_ref().is_some_and(|m| {
                        m.global
                            .iter()
                            .any(|g| self.global.iter().any(|v| v.volume_id == g.volume_id))
                    }))
        })
    }

    fn matches(&self, offer: &Offer) -> bool {
        offer.id == self.gpu.id
            && offer.count == self.gpu.count
            && offer.cloud == self.cloud
            && offer.location.id == self.location
            && offer.location.availability != Stock::None
    }

    fn destination(&self, offers: &[Offer]) -> Option<Outcome> {
        match offers.iter().find(|offer| self.matches(offer)) {
            None => Some(Outcome::NoStock),
            Some(offer) if offer.hourly > self.max_hourly + 0.00001 => {
                Some(Outcome::AboveLimit(offer.hourly))
            }
            Some(_) => None,
        }
    }

    pub fn automatic(&self) -> bool {
        // A stopped pod can have zero current compute cost. Explicit moves
        // use the reviewed offer price; automatic moves need a real ceiling.
        self.max_hourly > 0.
            && !self.location.is_empty()
            && self.storage_known
            && self.disk.is_none()
    }

    pub fn needs_s3(&self, offer: &Offer) -> bool {
        !self.mounts.is_empty() && offer.location.id != self.location
    }

    fn idempotency_key(&self, offer: &Offer, mounts: &[NetworkMount]) -> String {
        let mut hash: u64 = 0xcbf29ce484222325;
        for byte in self
            .started_at
            .as_deref()
            .unwrap_or("initial")
            .bytes()
            .chain(offer.id.bytes())
            .chain(offer.location.id.bytes())
            .chain(mounts.iter().flat_map(|m| m.volume_id.bytes()))
        {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
        }
        format!("cockpit-move-{}-{hash:016x}", self.source)
    }
}

// Fetch container settings only in the API layer, immediately before POST.
// In particular, never derive Debug or put `env` in a message or a log.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Source {
    #[serde(flatten)]
    pod: Pod,
    image: String,
    args: String,
    disk: u32,
    ports: Vec<String>,
    env: Value,
    registry: Option<String>,
    global_networking: Value,
    restarts: Value,
    cluster: Option<serde::de::IgnoredAny>,
    stop_at: Option<String>,
}

impl Source {
    fn request(self, plan: &Plan, offer: &Offer, mounts: &[NetworkMount]) -> Result<Value, Error> {
        if Plan::from_pod(&self.pod).as_ref() != Some(plan)
            || self.cluster.is_some()
            || self.stop_at.is_some()
            || mounts.len() != plan.mounts.len()
            || mounts.iter().zip(&plan.mounts).any(|(dst, src)| {
                dst.path != src.path
                    || !valid_id(&dst.volume_id)
                    || (offer.location.id == plan.location) != (dst.volume_id == src.volume_id)
            })
            || mounts
                .iter()
                .enumerate()
                .any(|(i, m)| mounts[..i].iter().any(|prev| prev.volume_id == m.volume_id))
            || (offer.location.id.is_empty() && !mounts.is_empty())
            || offer.location.availability == Stock::None
        {
            return Err(Error::Conflict);
        }
        let mut body = json!({
            "name":format!("{}-migrated",plan.name),
            "image":self.image, "args":self.args,"disk":self.disk,"ports":self.ports,
            "gpu":{"id":offer.id,"count":offer.count},
            "cloud":offer.cloud.code(),
            "mounts":{},
            "globalNetworking":self.global_networking["enabled"].as_bool().unwrap_or(false),
        });
        if !offer.location.id.is_empty() {
            body["dataCenterIds"] = json!([offer.location.id]);
        }
        if !mounts.is_empty() {
            body["mounts"]["network"] = json!(mounts);
        }
        if !plan.global.is_empty() {
            body["mounts"]["global"] = json!(plan.global);
        }
        if let Some(disk) = &plan.disk {
            body["mounts"]["persistent"] = json!(disk);
        }
        if let Some(registry) = self.registry {
            body["registry"] = Value::String(registry);
        }
        if let Some(version) = self.pod.cuda_version.filter(|s| !s.is_empty()) {
            body["gpu"]["minCudaVersion"] = Value::String(version);
        }
        if let Some(settings) = self.restarts.as_object() {
            for key in ["policy", "max", "terminateOnExit"] {
                if let Some(value) = settings.get(key).filter(|v| !v.is_null()) {
                    body["restarts"][key] = value.clone();
                }
            }
        }
        body["env"] = self.env;
        Ok(body)
    }
}

pub enum Outcome {
    NoStock,
    AboveLimit(f64),
    Created(Box<Pod>),
}

impl Runpod {
    pub async fn check_source(&self, plan: &Plan) -> Result<(), Error> {
        self.checked_source(plan).await.map(|_| ())
    }

    async fn checked_source(&self, plan: &Plan) -> Result<Source, Error> {
        if !valid_id(&plan.source) {
            return Err(Error::Conflict);
        }
        let pods = self.list::<Pod>("pods?includeClusterPods=true").await?;
        let source: Source = self.get(&format!("pods/{}", plan.source), None).await?;
        if !plan.exclusive(&pods)
            || Plan::from_pod(&source.pod).as_ref() != Some(plan)
            || source.cluster.is_some()
            || source.stop_at.is_some()
        {
            return Err(Error::Conflict);
        }
        Ok(source)
    }
    pub async fn migrate(&self, plan: &Plan) -> Result<Outcome, Failure> {
        if !valid_id(&plan.source) || !plan.automatic() {
            return Err(Error::InvalidResponse.into());
        }
        let offers = self.offers(plan.cloud, plan.gpu.count).await?;
        if let Some(reason) = plan.destination(&offers) {
            return Ok(reason);
        }
        let offer = offers
            .iter()
            .find(|offer| plan.matches(offer))
            .ok_or(Error::InvalidResponse)?;
        self.create_replacement(plan, offer, &plan.mounts, None, false)
            .await
    }

    /// Provision a replacement at a user-chosen GPU/site. `mounts` point at the
    /// destination network volume(s) at the same paths as the source mounts.
    pub async fn migrate_to(
        &self,
        plan: &Plan,
        chosen: &Offer,
        mounts: &[NetworkMount],
        cancel: &AtomicBool,
    ) -> Result<Outcome, Failure> {
        self.provision(plan, chosen, mounts, cancel, false).await
    }

    async fn provision(
        &self,
        plan: &Plan,
        chosen: &Offer,
        mounts: &[NetworkMount],
        cancel: &AtomicBool,
        staging: bool,
    ) -> Result<Outcome, Failure> {
        if let Some(outcome) = self.check_offer(plan, chosen).await? {
            return Ok(outcome);
        }
        self.create_replacement(plan, chosen, mounts, Some(cancel), staging)
            .await
    }

    pub async fn check_offer(&self, plan: &Plan, chosen: &Offer) -> Result<Option<Outcome>, Error> {
        if (chosen.location.id.is_empty() && !plan.mounts.is_empty())
            || chosen.hourly <= 0.
            || !chosen.hourly.is_finite()
        {
            return Err(Error::Conflict);
        }
        let offers = self.offers(plan.cloud, plan.gpu.count).await?;
        let Some(offer) = offers.iter().find(|o| {
            o.id == chosen.id
                && o.cloud == chosen.cloud
                && o.count == chosen.count
                && o.location.id == chosen.location.id
        }) else {
            return Ok(Some(Outcome::NoStock));
        };
        if offer.location.availability == Stock::None || offer.hourly <= 0. {
            return Ok(Some(Outcome::NoStock));
        }
        if offer.hourly > chosen.hourly + 0.00001 {
            return Ok(Some(Outcome::AboveLimit(offer.hourly)));
        }
        Ok(None)
    }

    async fn create_replacement(
        &self,
        plan: &Plan,
        offer: &Offer,
        mounts: &[NetworkMount],
        cancel: Option<&AtomicBool>,
        staging: bool,
    ) -> Result<Outcome, Failure> {
        if !valid_id(&plan.source) {
            return Err(Error::Conflict.into());
        }
        let source = self.checked_source(plan).await?;
        let mut body = source.request(plan, offer, mounts)?;
        if staging {
            local::stage(&mut body);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(Error::Conflict.into());
        }
        let response = self
            .http
            .post(format!("{BASE}/pods"))
            .bearer_auth(self.key.expose())
            .header(
                "Idempotency-Key",
                format!(
                    "{}-{}",
                    plan.idempotency_key(offer, mounts),
                    u8::from(staging)
                ),
            )
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|_| Error::UnknownOutcome)?;
        let status = response.status();
        if status.is_server_error() {
            return Err(Error::UnknownOutcome.into());
        }
        let bytes = response.bytes().await.map_err(|_| Error::UnknownOutcome)?;
        if !status.is_success() {
            // Validation errors for a create may echo container settings. Only
            // use their classification; never send their contents to the UI.
            if matches!(
                start::refusal(status, &bytes, self.key.expose()),
                Failure::Refused { capacity: true, .. }
            ) {
                return Ok(Outcome::NoStock);
            }
            super::check_status(status)?;
        }
        let replacement: Pod = serde_json::from_slice(&bytes).map_err(|_| Error::UnknownOutcome)?;
        if replacement.id == plan.source
            || !valid_id(&replacement.id)
            || replacement.gpu.as_ref()
                != Some(&Gpu {
                    id: offer.id.clone(),
                    count: offer.count,
                })
            || (!offer.location.id.is_empty()
                && replacement
                    .location
                    .as_ref()
                    .is_some_and(|location| location != &offer.location.id))
            || !plan.matches_storage(&replacement, mounts)
        {
            return Err(Error::UnknownOutcome.into());
        }
        Ok(Outcome::Created(Box::new(replacement)))
    }
}

impl Plan {
    fn matches_storage(&self, pod: &Pod, network: &[NetworkMount]) -> bool {
        let empty = super::Mounts::default();
        let mounts = pod.mounts.as_ref().unwrap_or(&empty);
        mounts.persistent == self.disk
            && mounts.external.is_empty()
            && mounts.global == self.global
            && mounts.network.len() == network.len()
            && network.iter().all(|v| mounts.network.contains(v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runpod::catalog::Location;

    fn sample_offer(plan: &Plan) -> Offer {
        Offer {
            id: plan.gpu.id.clone(),
            name: plan.gpu.id.clone(),
            memory: 80,
            count: plan.gpu.count,
            cloud: plan.cloud,
            hourly: plan.max_hourly,
            location: Location {
                id: plan.location.clone(),
                name: plan.location.clone(),
                availability: Stock::High,
            },
        }
    }

    fn source() -> Source {
        source_with(|_| {})
    }

    fn source_with(update: impl FnOnce(&mut Value)) -> Source {
        let mut value = json!({
            "id":"source-1", "name":"training", "startedAt":"2026-12-25T11:00:00Z",
            "status":"EXITED", "actions":["start","terminate"], "cloud":"SECURE",
            "gpu":{"id":"A100","count":2}, "dataCenterId":"EU-RO-1", "cost":2.5,
            "mounts":{"network":[{"volumeId":"vol1","path":"/workspace"},{"volumeId":"vol2","path":"/models"}]},
            "image":"example/app:1", "args":"--port 8080", "ports":["8080/http"], "disk":30,
            "env":{"TEST":"fixture-value"}, "registry":null, "cudaVersion":"12.8",
            "globalNetworking":{"enabled":false},"restarts":{"policy":"ALWAYS","count":3,"lastExitCode":0,"terminateOnExit":false}
        });
        update(&mut value);
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn exited_pod_without_location_or_network_volume_can_be_moved_explicitly() {
        for mounts in [
            json!({}),
            json!({"persistent":{"size":20,"path":"/workspace"}}),
        ] {
            let mut src = source_with(|v| v["dataCenterId"] = Value::Null);
            assert_eq!(src.pod.status, "EXITED");
            assert!(!src.pod.locked);
            src.pod.mounts = Some(serde_json::from_value(mounts.clone()).unwrap());
            let snapshot = Snapshot {
                pods: Ok(vec![src.pod.clone()]),
                volumes: Err(Error::Forbidden),
                balance: Ok(1.),
            };
            let plan = Plan::available(&src.pod, &snapshot).unwrap();
            assert!(plan.location.is_empty());
            assert!(!plan.automatic());
            for location in ["EU-RO-1", "US-KS-2"] {
                let mut request = source_with(|v| v["dataCenterId"] = Value::Null);
                request.pod.mounts = Some(serde_json::from_value(mounts.clone()).unwrap());
                let mut offer = sample_offer(&plan);
                offer.location.id = location.into();
                offer.location.name = location.into();
                let body = request.request(&plan, &offer, &[]).unwrap();
                assert_eq!(body["dataCenterIds"], json!([location]));
                assert_eq!(body["mounts"], mounts);
            }
        }
    }

    #[test]
    fn explicit_empty_location_offer_without_network_volume_omits_data_center() {
        for mounts in [
            json!({}),
            json!({"persistent":{"size":20,"path":"/workspace"}}),
            json!({"global":[{"volumeId":"gsb_test","path":"/models"}]}),
        ] {
            let mut src = source_with(|v| v["dataCenterId"] = Value::Null);
            src.pod.mounts = Some(serde_json::from_value(mounts.clone()).unwrap());
            let snapshot = Snapshot {
                pods: Ok(vec![src.pod.clone()]),
                volumes: Err(Error::Forbidden),
                balance: Ok(1.),
            };
            let plan = Plan::available(&src.pod, &snapshot).unwrap();
            assert!(plan.location.is_empty());
            assert!(!plan.automatic());
            let mut offer = sample_offer(&plan);
            offer.location.id.clear();
            offer.location.name.clear();
            offer.location.availability = Stock::Low;
            let body = src.request(&plan, &offer, &[]).unwrap();
            assert!(body.get("dataCenterIds").is_none());
            assert_eq!(body["mounts"], mounts);
        }
    }

    #[test]
    fn network_volume_rejects_empty_destination_location() {
        let src = source();
        let plan = Plan::from_pod(&src.pod).unwrap();
        assert!(!plan.mounts.is_empty());
        let mut offer = sample_offer(&plan);
        offer.location.id.clear();
        offer.location.name.clear();
        offer.location.availability = Stock::Low;
        assert_eq!(
            src.request(&plan, &offer, &plan.mounts),
            Err(Error::Conflict)
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let runpod = Runpod::new(crate::vault::Secret::new("test-key".into())).unwrap();
        assert_eq!(
            runtime.block_on(runpod.check_offer(&plan, &offer)).err(),
            Some(Error::Conflict)
        );
    }

    #[test]
    fn missing_location_with_network_volume_is_rejected() {
        let src = source_with(|v| v["dataCenterId"] = Value::Null);
        assert_eq!(src.pod.mounts.as_ref().unwrap().network.len(), 2);
        let snapshot = Snapshot {
            pods: Ok(vec![src.pod.clone()]),
            volumes: Err(Error::Forbidden),
            balance: Ok(1.),
        };
        assert!(Plan::from_pod(&src.pod).is_none());
        assert!(Plan::available(&src.pod, &snapshot).is_none());
    }

    #[test]
    fn global_or_empty_storage_can_move_without_s3() {
        for mounts in [
            json!({}),
            json!({"global":[{"volumeId":"gsb_test","path":"/models"}]}),
        ] {
            let mut src = source();
            src.pod.mounts = Some(serde_json::from_value(mounts.clone()).unwrap());
            let snapshot = Snapshot {
                pods: Ok(vec![src.pod.clone()]),
                volumes: Err(Error::Forbidden),
                balance: Ok(1.),
            };
            let plan = Plan::available(&src.pod, &snapshot).unwrap();
            assert!(plan.automatic());
            let mut offer = sample_offer(&plan);
            offer.location.id = "EU-CZ-1".into();
            assert!(!plan.needs_s3(&offer));
            assert_eq!(src.request(&plan, &offer, &[]).unwrap()["mounts"], mounts);
        }
    }

    #[test]
    fn shared_global_and_external_storage_block_migration() {
        let mut pod = source().pod;
        pod.mounts =
            Some(serde_json::from_value(json!({"global":[{"volumeId":"gsb_test"}]})).unwrap());
        let mut other = pod.clone();
        other.id = "other".into();
        other.status = "RUNNING".into();
        assert!(!Plan::from_pod(&pod).unwrap().exclusive(&[other]));
        pod.mounts =
            Some(serde_json::from_value(json!({"external":[{"volumeId":"ext"}]})).unwrap());
        assert!(Plan::from_pod(&pod).is_none());
        pod.mounts = None;
        assert!(!Plan::from_pod(&pod).unwrap().automatic());
    }

    #[test]
    fn request_reuses_all_mounts_and_only_writable_configuration() {
        let source = source();
        let plan = Plan::from_pod(&source.pod).unwrap();
        let offer = sample_offer(&plan);
        assert!(!format!("{plan:?}").contains("fixture-value"));
        let body = source.request(&plan, &offer, &plan.mounts).unwrap();
        assert_eq!(
            body["mounts"]["network"][1],
            json!({"volumeId":"vol2","path":"/models"})
        );
        assert_eq!(body["dataCenterIds"], json!(["EU-RO-1"]));
        assert_eq!(body["env"]["TEST"], "fixture-value");
        assert_eq!(body["gpu"]["count"], 2);
        assert!(body.get("id").is_none());
        assert!(body["restarts"].get("count").is_none());
    }

    #[test]
    fn cross_site_request_uses_new_gpu_and_replacement_volume_at_same_path() {
        let src = source();
        let plan = Plan::from_pod(&src.pod).unwrap();
        let mut offer = sample_offer(&plan);
        offer.id = "RTX 5090".into();
        offer.location.id = "US-KS-2".into();
        let mut mounts = plan.mounts.clone();
        mounts[0].volume_id = "new-a".into();
        mounts[1].volume_id = "new-b".into();
        let body = src.request(&plan, &offer, &mounts).unwrap();
        assert_eq!(body["gpu"]["id"], "RTX 5090");
        assert_eq!(body["dataCenterIds"], json!(["US-KS-2"]));
        assert_eq!(
            body["mounts"]["network"][0],
            json!({"volumeId":"new-a","path":"/workspace"})
        );
        assert_eq!(
            body["mounts"]["network"][1],
            json!({"volumeId":"new-b","path":"/models"})
        );
        let mut bad = mounts.clone();
        bad[0].path = "/other".into();
        assert_eq!(source().request(&plan, &offer, &bad), Err(Error::Conflict));
    }

    #[test]
    fn origin_must_still_be_stopped_and_local_storage_requires_manual_choice() {
        let mut current = source();
        let plan = Plan::from_pod(&current.pod).unwrap();
        let offer = sample_offer(&plan);
        let mut other = current.pod.clone();
        other.id = "other".into();
        other.status = "RUNNING".into();
        assert!(!plan.exclusive(&[other]));
        current.pod.status = "RUNNING".into();
        assert_eq!(
            current.request(&plan, &offer, &plan.mounts),
            Err(Error::Conflict)
        );
        let mut local = source();
        local.pod.mounts = Some(
            serde_json::from_value(json!({"persistent":{"size":20,"path":"/workspace"}})).unwrap(),
        );
        let plan = Plan::from_pod(&local.pod).unwrap();
        assert!(!plan.automatic());
        let body = local.request(&plan, &offer, &[]).unwrap();
        assert_eq!(
            body["mounts"],
            json!({"persistent":{"size":20,"path":"/workspace"}})
        );
    }

    #[test]
    fn zero_cost_stopped_pod_is_explicit_only_and_rejects_invalid_prices() {
        let src = source_with(|v| v["cost"] = json!(0.0));
        let snapshot = Snapshot {
            pods: Ok(vec![src.pod.clone()]),
            volumes: Ok(serde_json::from_value(json!([
                {"id":"vol1","name":"a","size":100,"type":"STANDARD","dataCenter":"EU-RO-1"},
                {"id":"vol2","name":"b","size":100,"type":"STANDARD","dataCenter":"EU-RO-1"}
            ]))
            .unwrap()),
            balance: Ok(1.),
        };
        let plan = Plan::available(&src.pod, &snapshot).unwrap();
        assert_eq!(plan.max_hourly, 0.);
        assert!(!plan.automatic());
        let mut offer = sample_offer(&plan);
        offer.hourly = 1.5;
        assert!(src.request(&plan, &offer, &plan.mounts).is_ok());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let runpod = Runpod::new(crate::vault::Secret::new("test-key".into())).unwrap();
        for invalid in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut bad = source();
            bad.pod.cost = invalid;
            assert!(Plan::from_pod(&bad.pod).is_none());
        }
        for invalid in [-1.0, 0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut bad_offer = sample_offer(&plan);
            bad_offer.hourly = invalid;
            assert_eq!(
                runtime
                    .block_on(runpod.check_offer(&plan, &bad_offer))
                    .err(),
                Some(Error::Conflict)
            );
        }
    }

    #[test]
    fn capacity_on_a_different_site_or_a_more_expensive_machine_is_not_selected() {
        let plan = Plan::from_pod(&source().pod).unwrap();
        let mut offer = Offer {
            id: "A100".into(),
            name: "A100".into(),
            count: 2,
            cloud: Cloud::Secure,
            memory: 80,
            hourly: 2.5,
            location: Location {
                id: "EU-CZ-1".into(),
                name: "test".into(),
                availability: Stock::High,
            },
        };
        assert!(matches!(
            plan.destination(&[offer.clone()]),
            Some(Outcome::NoStock)
        ));
        offer.location.id = plan.location.clone();
        assert!(plan.destination(&[offer.clone()]).is_none());
        offer.hourly = 3.;
        assert!(matches!(
            plan.destination(&[offer]),
            Some(Outcome::AboveLimit(_))
        ));
    }
}
