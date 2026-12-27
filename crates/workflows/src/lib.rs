//! Native controller shared by the GUI and both profile CLIs. Only remote
//! Linux containers receive setup scripts. No local shell or CLI credentials.
mod comfy;
mod config;
#[cfg(test)]
mod identity_tests;
mod llm;
mod model_state;
mod ssh;
use runpod_core::runpod::{
    Error, Pod, Runpod, Snapshot,
    catalog::{Cloud, Stock},
    operations::{Action as Operation, Change},
    start,
};
use runpod_plugin_api::{Kind, catalog};
pub use ssh::tunnel_helper;
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Start,
    Repair,
    Tunnel,
    Stop,
    Switch,
}

#[derive(Clone, Debug)]
pub struct Request {
    pub root: PathBuf,
    pub kind: Kind,
    pub profile: String,
    pub action: Action,
    /// The exact (id, name) pair shown at confirmation, never a fallback alias.
    pub source: Option<(String, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Failure {
    Config,
    Conflict,
    Capacity,
    Api(Error),
    Ssh,
    Setup,
    Service,
    Tunnel,
    Cancelled,
    Local,
    Busy,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for Failure {}
impl From<Error> for Failure {
    fn from(value: Error) -> Self {
        Self::Api(value)
    }
}
impl From<start::Failure> for Failure {
    fn from(value: start::Failure) -> Self {
        match value {
            start::Failure::Api(err) => Self::Api(err),
            start::Failure::Refused { capacity: true, .. } => Self::Capacity,
            _ => Self::Api(Error::Rejected),
        }
    }
}

type Values = BTreeMap<String, String>;
fn required<'a>(values: &'a Values, key: &str) -> Result<&'a str, Failure> {
    values
        .get(key)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
        .ok_or(Failure::Config)
}

fn directory(root: &Path, id: &str) -> PathBuf {
    if id == "@root" {
        root.to_owned()
    } else {
        root.join("conf").join(id)
    }
}

fn permitted(values: &Values, from: &str, to: &str) -> bool {
    values.get("INPLACE_SWITCH").is_some_and(|v| v == "1")
        && values.get("INPLACE_POD_NAMES").is_some_and(|names| {
            [from, to]
                .iter()
                .all(|name| names.split_whitespace().any(|s| s == *name))
        })
}

struct Plan {
    name: String,
    volume: String,
    site: String,
    config: Values,
    script: Option<String>,
    local: Option<u16>,
    remote: u16,
    health: &'static str,
    guard: Option<u32>,
}

pub fn guard_hours(root: &Path, kind: Kind, id: &str) -> Result<Option<u32>, Failure> {
    if !catalog(root, kind)
        .map_err(|_| Failure::Config)?
        .profiles
        .iter()
        .any(|p| p.id == id)
    {
        return Err(Failure::Config);
    }
    guard(&config::load(
        &directory(&root.canonicalize().map_err(|_| Failure::Config)?, id).join("config.env"),
    )?)
}
fn guard(config: &Values) -> Result<Option<u32>, Failure> {
    config
        .get("COST_GUARD_HOURS")
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<u32>()
                .ok()
                .filter(|v| (1..=8760).contains(v))
                .ok_or(Failure::Config)
        })
        .transpose()
}

fn prepare(req: &Request) -> Result<Plan, Failure> {
    let root = req.root.canonicalize().map_err(|_| Failure::Config)?;
    let catalog = catalog(&root, req.kind).map_err(|_| Failure::Config)?;
    let profile = catalog
        .profiles
        .iter()
        .find(|p| p.id == req.profile)
        .ok_or(Failure::Config)?;
    let dir = directory(&root, &req.profile);
    let config = config::load(&dir.join("config.env"))?;
    let name = required(&config, "POD_NAME")?.to_owned();
    let volume = required(&config, "VOLUME_NAME")?.to_owned();
    let site = required(&config, "DATA_CENTER_ID")?.to_owned();
    if profile.pod_name.as_ref() != Some(&name)
        || profile.volume_name.as_ref() != Some(&volume)
        || profile.location.as_ref() != Some(&site)
    {
        return Err(Failure::Config);
    }
    if let Some((id, from)) = &req.source {
        if id.is_empty()
            || !id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
            || from.is_empty()
        {
            return Err(Failure::Config);
        }
        if req.action == Action::Switch {
            if req.kind != Kind::Llm || from == &name || !permitted(&config, from, &name) {
                return Err(Failure::Conflict);
            }
            let other = catalog
                .profiles
                .iter()
                .find(|p| {
                    p.pod_name.as_ref() == Some(from)
                        && p.volume_name.as_ref() == Some(&volume)
                        && p.location.as_ref() == Some(&site)
                })
                .ok_or(Failure::Conflict)?;
            let old = config::load(&directory(&root, &other.id).join("config.env"))?;
            if !permitted(&old, from, &name)
                || old.get("GPU_ID") != config.get("GPU_ID")
                || old.get("TEMPLATE_ID") != config.get("TEMPLATE_ID")
            {
                return Err(Failure::Conflict);
            }
        } else if from != &name {
            return Err(Failure::Conflict);
        }
    } else if matches!(req.action, Action::Stop | Action::Switch) {
        return Err(Failure::Conflict);
    }
    if req.action == Action::Stop {
        return Ok(Plan {
            name,
            volume,
            site,
            config,
            script: None,
            local: None,
            remote: 0,
            health: "",
            guard: None,
        });
    }
    let engine = if req.kind == Kind::Comfyui {
        "COMFYUI"
    } else {
        ["STRATA", "LLAMACPP", "VLLM", "OLLAMA"]
            .into_iter()
            .find(|e| config.contains_key(&format!("{e}_PORT")))
            .ok_or(Failure::Config)?
    };
    let remote = required(&config, &format!("{engine}_PORT"))?
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or(Failure::Config)?;
    let health = match engine {
        "COMFYUI" => "/system_stats",
        "OLLAMA" => "/api/tags",
        "LLAMACPP" => "/health",
        _ => "/v1/models",
    };
    let local = config
        .get(&format!("{engine}_OPENCODE_BASEURL"))
        .and_then(|url| {
            let (host, port) = url.trim_end_matches('/').rsplit_once(':')?;
            matches!(
                host,
                "http://127.0.0.1" | "http://localhost" | "http://[::1]"
            )
            .then(|| port.parse::<u16>().ok().filter(|p| *p > 0))
            .flatten()
        });
    let script = if req.action == Action::Tunnel {
        if local.is_none() || req.kind != Kind::Llm {
            return Err(Failure::Config);
        }
        None
    } else {
        for key in ["GPU_ID", "TEMPLATE_ID", "POD_PORTS"] {
            required(&config, key)?;
        }
        if !(10..=4096).contains(&size(&config, "VOLUME_SIZE_GB")?) {
            return Err(Failure::Config);
        }
        size(&config, "CONTAINER_DISK_GB")?;
        let ports: Vec<_> = required(&config, "POD_PORTS")?
            .split(',')
            .map(str::trim)
            .collect();
        if !ports.contains(&"22/tcp")
            || !ports.contains(&format!("{remote}/http").as_str())
            || ports.iter().any(|p| {
                !p.split_once('/').is_some_and(|(number, transport)| {
                    number.parse::<u16>().is_ok_and(|n| n > 0)
                        && matches!(transport, "http" | "tcp" | "udp")
                })
            })
        {
            return Err(Failure::Config);
        }
        Some(match req.kind {
            Kind::Llm => llm::setup(&root, &dir, &config, req.action == Action::Switch)?,
            Kind::Comfyui => comfy::setup(&root, &dir, &config)?,
        })
    };
    let guard = guard(&config)?;
    Ok(Plan {
        name,
        volume,
        site,
        config,
        script,
        local,
        remote,
        health,
        guard,
    })
}
fn size(c: &Values, key: &str) -> Result<u32, Failure> {
    required(c, key)?
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or(Failure::Config)
}

pub fn validate(req: &Request) -> Result<(), Failure> {
    prepare(req).map(|_| ())
}
fn check(cancel: &AtomicBool) -> Result<(), Failure> {
    if cancel.load(Ordering::Relaxed) {
        Err(Failure::Cancelled)
    } else {
        Ok(())
    }
}

fn resolve<'a>(
    plan: &Plan,
    req: &Request,
    data: &'a Snapshot,
) -> Result<(Option<&'a Pod>, Option<String>), Failure> {
    let pods = data.pods.as_ref().map_err(|e| *e)?;
    let all_volumes = data.volumes.as_ref().map_err(|e| *e)?;
    let mut volumes = all_volumes
        .iter()
        .filter(|v| v.name == plan.volume && v.location == plan.site);
    let volume = volumes.next().map(|v| v.id.clone());
    if volumes.next().is_some()
        || (volume.is_none() && all_volumes.iter().any(|v| v.name == plan.volume))
    {
        return Err(Failure::Conflict);
    }
    let name = req.source.as_ref().map_or(&plan.name, |s| &s.1);
    let mut matches = pods.iter().filter(|p| p.name == *name);
    let pod = matches.next();
    if matches.next().is_some()
        || req
            .source
            .as_ref()
            .is_some_and(|(id, _)| pod.is_none_or(|p| p.id != *id))
        || (req.action == Action::Switch && pods.iter().any(|p| p.name == plan.name))
        || pod.is_some_and(|p| p.locked || volume.as_ref().is_none_or(|v| !p.uses_volume(v)))
        || (req.action != Action::Stop
            && volume.as_ref().is_some_and(|v| {
                pods.iter().any(|p| {
                    Some(p.id.as_str()) != pod.map(|p| p.id.as_str())
                        && p.uses_volume(v)
                        && !matches!(p.status.as_str(), "EXITED" | "TERMINATED")
                })
            }))
    {
        return Err(Failure::Conflict);
    }
    Ok((pod, volume))
}

async fn create(
    client: &Runpod,
    plan: &Plan,
    mut data: Snapshot,
    volume: Option<String>,
    cancel: &AtomicBool,
    log: &(impl Fn(&str) + Sync),
) -> Result<Pod, Failure> {
    let c = &plan.config;
    let cloud = match c.get("CLOUD_TYPE").map(String::as_str).unwrap_or("SECURE") {
        "SECURE" => Cloud::Secure,
        "COMMUNITY" => Cloud::Community,
        _ => return Err(Failure::Config),
    };
    let gpu = required(c, "GPU_ID")?;
    let offer = client
        .offers(cloud, 1)
        .await?
        .into_iter()
        .find(|o| {
            o.id == gpu && o.location.id == plan.site && o.location.availability != Stock::None
        })
        .ok_or(Failure::Capacity)?;
    let ports = required(c, "POD_PORTS")?
        .split(',')
        .map(|p| p.trim().to_owned())
        .collect::<Vec<_>>();
    let id = if let Some(id) = volume {
        id
    } else {
        check(cancel)?;
        log("Creating network volume");
        let change = Change::CreateVolume {
            name: plan.volume.clone(),
            location: plan.site.clone(),
            tier: "STANDARD".into(),
            size: size(c, "VOLUME_SIZE_GB")?.into(),
        };
        let id = client
            .apply(&change, &data)
            .await?
            .ok_or(Failure::Api(Error::UnknownOutcome))?;
        data = client.snapshot().await;
        if !data.volumes.as_ref().is_ok_and(|vs| {
            vs.iter()
                .any(|v| v.id == id && v.location == plan.site && v.name == plan.volume)
        }) || data.attached(&id)
            || !data
                .pods
                .as_ref()
                .is_ok_and(|ps| ps.iter().all(|p| p.name != plan.name))
        {
            return Err(Failure::Conflict);
        }
        id
    };
    check(cancel)?;
    log("Provisioning GPU pod");
    let change = Change::Deploy {
        offer,
        name: plan.name.clone(),
        image: required(c, "TEMPLATE_ID")?.to_owned(),
        template: true,
        disk: size(c, "CONTAINER_DISK_GB")?,
        volume: Some(id),
        ssh: true,
    };
    let pod = client
        .deploy_profile(&change, &data, &ports, plan.guard)
        .await?;
    if pod.name != plan.name
        || !matches!(&change,Change::Deploy{volume:Some(id),..} if pod.uses_volume(id))
    {
        return Err(Failure::Api(Error::UnknownOutcome));
    }
    Ok(pod)
}

fn write_state(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    use std::io::Write;
    let mut file = tempfile::NamedTempFile::new_in(path.parent().ok_or(Failure::Local)?)
        .map_err(|_| Failure::Local)?;
    file.write_all(bytes).map_err(|_| Failure::Local)?;
    file.persist(path).map_err(|_| Failure::Local)?;
    Ok(())
}

pub async fn run(
    client: &Runpod,
    req: Request,
    cancel: Arc<AtomicBool>,
    log: impl Fn(&str) + Send + Sync,
) -> Result<(), Failure> {
    check(&cancel)?;
    let mut plan = prepare(&req)?;
    let root = req.root.canonicalize().map_err(|_| Failure::Local)?;
    // A single project lock also serializes switches between two profiles
    // sharing one volume. Never lock configuration files read by other clients.
    let runtime = root.join(".tunnel");
    std::fs::create_dir_all(&runtime).map_err(|_| Failure::Local)?;
    if runtime.is_symlink() {
        return Err(Failure::Local);
    }
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(runtime.join("workflow.lock"))
        .map_err(|_| Failure::Local)?;
    fs2::FileExt::try_lock_exclusive(&lock).map_err(|_| Failure::Busy)?;
    log("Checking pod and volume identity");
    let data = client.snapshot().await;
    let (pod, volume) = resolve(&plan, &req, &data)?;
    check(&cancel)?;
    let script = plan.script.take();
    let publish = |id: &str, state: &str| {
        if req.kind == Kind::Llm {
            model_state::publish(&plan.config, id, state);
        }
    };
    if req.action == Action::Stop {
        let pod = pod.ok_or(Failure::Conflict)?;
        let current = client.pod(&pod.id).await?;
        if current.name != pod.name
            || current.started_at != pod.started_at
            || !current.permits(Operation::Terminate)
            || !current.uses_volume(&volume.ok_or(Failure::Conflict)?)
        {
            return Err(Failure::Conflict);
        }
        check(&cancel)?;
        log("Removing confirmed pod; retaining volume");
        publish(&pod.id, "stopping");
        if let Err(error) = client
            .apply(
                &Change::Pod {
                    id: pod.id.clone(),
                    action: Operation::Terminate,
                },
                &data,
            )
            .await
        {
            publish(&pod.id, "error");
            return Err(error.into());
        }
        ssh::release(&root, &pod.id);
        publish(&pod.id, "off");
        log("Pod stopped");
        return Ok(());
    }
    ssh::preflight().await?;
    check(&cancel)?;
    let pod = match pod {
        Some(p)
            if matches!(p.status.as_str(), "EXITED" | "ERROR") && req.action == Action::Start =>
        {
            log("Starting existing GPU pod");
            client.start_profile(&p.id, &data, plan.guard).await?
        }
        Some(p)
            if matches!(
                p.status.as_str(),
                "RUNNING" | "PROVISIONING" | "STARTING" | "RESTARTING"
            ) =>
        {
            p.clone()
        }
        None if req.action == Action::Start => {
            create(client, &plan, data.clone(), volume, &cancel, &log).await?
        }
        _ => return Err(Failure::Conflict),
    };
    publish(&pod.id, "loading");
    let result = async {
        let ready = ssh::wait(client, &pod, &cancel).await?;
        let endpoint = ready
            .ssh
            .as_ref()
            .and_then(|s| s.direct.as_ref())
            .ok_or(Failure::Ssh)?;
        if let Some(script) = script {
            let healthy = ssh::healthy(endpoint, plan.remote, plan.health, &cancel).await?;
            if !healthy || req.action == Action::Switch || req.kind == Kind::Comfyui {
                log("Starting remote engine setup and model download");
                ssh::setup(endpoint, script, &cancel, &log).await?;
            }
        }
        log("Waiting for service");
        let mut healthy = false;
        for _ in 0..if req.action == Action::Tunnel {
            1
        } else {
            1200
        } {
            if ssh::healthy(endpoint, plan.remote, plan.health, &cancel).await? {
                healthy = true;
                break;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        if !healthy {
            return Err(Failure::Service);
        }
        check(&cancel)?;
        if req.action == Action::Switch {
            let fresh = client.snapshot().await;
            let (current, _) = resolve(&plan, &req, &fresh)?;
            if current.is_none_or(|p| p.started_at != ready.started_at) {
                return Err(Failure::Conflict);
            }
            client
                .apply(
                    &Change::RenamePod {
                        id: ready.id.clone(),
                        name: plan.name.clone(),
                    },
                    &fresh,
                )
                .await?;
        }
        if let Some(local) = plan.local {
            log("Connecting SSH tunnel");
            ssh::tunnel(&root, &ready, local, plan.remote, &cancel).await?;
        }
        if req.action != Action::Tunnel {
            let selected = if req.profile == "@root" {
                "config.env\n".to_owned()
            } else {
                format!("conf/{}/config.env\n", req.profile)
            };
            write_state(&root.join(".active-conf"), selected.as_bytes())?;
        }
        log("Service ready");
        Ok(())
    }
    .await;
    publish(&pod.id, if result.is_ok() { "ready" } else { "error" });
    result
}
