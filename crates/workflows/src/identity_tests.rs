use super::*;
use runpod_core::runpod::{Mounts, NetworkMount, Volume};
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::tempdir;

const TARGET: &str = "target-pod";
const SOURCE: &str = "old-pod";
const VOLUME: &str = "shared-volume";
const SITE: &str = "EU-RO-1";

fn plan(name: &str, volume: &str, site: &str) -> Plan {
    Plan {
        name: name.to_owned(),
        volume: volume.to_owned(),
        site: site.to_owned(),
        config: BTreeMap::new(),
        script: None,
        local: None,
        remote: 0,
        health: "",
        guard: None,
    }
}

fn request(action: Action, source: Option<(&str, &str)>) -> Request {
    Request {
        root: PathBuf::new(),
        kind: Kind::Llm,
        profile: "target".to_owned(),
        action,
        source: source.map(|(id, name)| (id.to_owned(), name.to_owned())),
    }
}

fn volume(id: &str, name: &str, location: &str) -> Volume {
    Volume {
        tier: "STANDARD".to_owned(),
        name: name.to_owned(),
        id: id.to_owned(),
        size: 100,
        location: location.to_owned(),
    }
}

fn pod(id: &str, name: &str, status: &str, volumes: &[&str]) -> Pod {
    Pod {
        runtime: None,
        cuda_version: None,
        ports: Vec::new(),
        cloud: None,
        started_at: Some("2026-01-01T00:00:00Z".to_owned()),
        ssh: None,
        actions: Vec::new(),
        locked: false,
        mounts: Some(Mounts {
            network: volumes
                .iter()
                .map(|id| NetworkMount {
                    volume_id: (*id).to_owned(),
                    path: "/workspace".to_owned(),
                })
                .collect(),
            ..Mounts::default()
        }),
        name: name.to_owned(),
        id: id.to_owned(),
        status: status.to_owned(),
        gpu: None,
        cost: 0.0,
        location: Some(SITE.to_owned()),
    }
}

fn snapshot(pods: Vec<Pod>, volumes: Vec<Volume>) -> Snapshot {
    Snapshot {
        pods: Ok(pods),
        volumes: Ok(volumes),
        balance: Ok(0.0),
    }
}

fn assert_conflict(result: Result<(Option<&Pod>, Option<String>), Failure>) {
    assert_eq!(result.unwrap_err(), Failure::Conflict);
}

fn assert_prepare_error(result: Result<Plan, Failure>, expected: Failure, label: &str) {
    assert_eq!(result.err(), Some(expected), "{label}");
}

fn llm_config_full(
    pod: &str,
    volume: &str,
    site: &str,
    gpu: &str,
    template: &str,
    extra: &str,
) -> String {
    format!(
        concat!(
            "VOLUME_NAME=\"{volume}\"\n",
            "VOLUME_SIZE_GB=100\n",
            "DATA_CENTER_ID=\"{site}\"\n",
            "POD_NAME=\"{pod}\"\n",
            "GPU_ID=\"{gpu}\"\n",
            "CLOUD_TYPE=\"SECURE\"\n",
            "TEMPLATE_ID=\"{template}\"\n",
            "CONTAINER_DISK_GB=50\n",
            "POD_PORTS=\"8080/http,22/tcp\"\n",
            "VLLM_PORT=8080\n",
            "VLLM_MODEL_REPO=\"demo/model\"\n",
            "VLLM_MODELS_DIR=\"/workspace/models\"\n",
            "VLLM_MODEL_DIR=\"/workspace/models/demo\"\n",
            "VLLM_MODELS_MANIFEST=\"vllm-models.txt\"\n",
            "VLLM_SERVED_MODEL=\"demo\"\n",
            "VLLM_CONTEXT=8192\n",
            "VLLM_EXTRA_ARGS=\"\"\n",
            "{extra}",
        ),
        pod = pod,
        volume = volume,
        site = site,
        gpu = gpu,
        template = template,
        extra = extra,
    )
}

fn llm_config(pod: &str, volume: &str, site: &str, extra: &str) -> String {
    llm_config_full(
        pod,
        volume,
        site,
        "NVIDIA RTX 4090",
        "runpod-torch-v280",
        extra,
    )
}

fn write_profile(root: &Path, id: &str, body: &str) {
    let path = if id == "@root" {
        root.join("config.env")
    } else {
        root.join("conf").join(id).join("config.env")
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
        if body.contains("VLLM_MODELS_MANIFEST") {
            fs::write(parent.join("vllm-models.txt"), "").unwrap();
        }
    }
    fs::write(path, body).unwrap();
}

fn fixture_request(
    root: &Path,
    profile: &str,
    action: Action,
    source: Option<(&str, &str)>,
) -> Request {
    Request {
        root: root.to_path_buf(),
        kind: Kind::Llm,
        profile: profile.to_owned(),
        action,
        source: source.map(|(id, name)| (id.to_owned(), name.to_owned())),
    }
}

const SWITCH_EXTRA: &str = "INPLACE_SWITCH=1\nINPLACE_POD_NAMES=\"target-pod old-pod\"\n";

fn write_switch_fixture(root: &Path, target_extra: &str, old_body: &str) {
    write_profile(
        root,
        "target",
        &llm_config(TARGET, VOLUME, SITE, target_extra),
    );
    write_profile(root, "old", old_body);
}

#[test]
fn resolve_rejects_changed_pod_identity_volume_or_lock() {
    let plan = plan(TARGET, VOLUME, SITE);
    let shared = volume("vol-1", VOLUME, SITE);
    let old_volume = volume("vol-old", "previous-volume", SITE);
    let start = request(Action::Start, None);
    let stop = request(Action::Stop, Some(("pod-1", TARGET)));

    let data = snapshot(
        vec![pod("pod-1", TARGET, "RUNNING", &["vol-1"])],
        vec![shared.clone()],
    );
    let (found, found_volume) = resolve(&plan, &start, &data).unwrap();
    assert_eq!(found.map(|p| p.id.as_str()), Some("pod-1"));
    assert_eq!(found_volume.as_deref(), Some("vol-1"));

    let mut locked_pod = pod("pod-1", TARGET, "RUNNING", &["vol-1"]);
    locked_pod.locked = true;
    let locked = snapshot(vec![locked_pod], vec![shared.clone()]);
    assert_conflict(resolve(&plan, &start, &locked));
    assert_conflict(resolve(&plan, &stop, &locked));

    // The pod still mounts its previous volume while the configured one exists.
    let changed_volume = snapshot(
        vec![pod("pod-1", TARGET, "RUNNING", &["vol-old"])],
        vec![shared.clone(), old_volume],
    );
    assert_conflict(resolve(&plan, &start, &changed_volume));
    assert_conflict(resolve(&plan, &stop, &changed_volume));

    let changed_id = snapshot(
        vec![pod("pod-other", TARGET, "EXITED", &["vol-1"])],
        vec![shared.clone()],
    );
    assert_conflict(resolve(
        &plan,
        &request(Action::Start, Some(("pod-1", TARGET))),
        &changed_id,
    ));

    let changed_name = snapshot(
        vec![pod("pod-1", "renamed-pod", "EXITED", &["vol-1"])],
        vec![shared.clone()],
    );
    assert_conflict(resolve(&plan, &stop, &changed_name));

    // The configured pod name is gone, but an active pod holds the volume.
    let target_renamed = snapshot(
        vec![pod("pod-1", "renamed-pod", "RUNNING", &["vol-1"])],
        vec![shared],
    );
    assert_conflict(resolve(&plan, &start, &target_renamed));
}

#[test]
fn resolve_never_reuses_existing_pod_without_matching_volume() {
    let plan = plan(TARGET, VOLUME, SITE);
    let start = request(Action::Start, None);
    let stop = request(Action::Stop, Some(("pod-1", TARGET)));
    let existing = pod("pod-1", TARGET, "RUNNING", &["vol-1"]);

    let missing = snapshot(vec![existing.clone()], Vec::new());
    assert_conflict(resolve(&plan, &start, &missing));
    assert_conflict(resolve(&plan, &stop, &missing));

    // A same-name volume with a new id is not the volume mounted by the pod.
    let replacement = snapshot(vec![existing], vec![volume("vol-2", VOLUME, SITE)]);
    assert_conflict(resolve(&plan, &start, &replacement));

    // Fresh provisioning without a pod may create the missing volume.
    let empty = snapshot(Vec::new(), Vec::new());
    let (found, found_volume) = resolve(&plan, &start, &empty).unwrap();
    assert!(found.is_none());
    assert!(found_volume.is_none());
}

#[test]
fn resolve_conflicts_with_active_pod_sharing_the_volume() {
    let plan = plan(TARGET, VOLUME, SITE);
    let start = request(Action::Start, None);
    let shared = volume("vol-1", VOLUME, SITE);
    let active = snapshot(
        vec![pod("pod-other", "other-pod", "RUNNING", &["vol-1"])],
        vec![shared.clone()],
    );
    assert_conflict(resolve(&plan, &start, &active));
    assert_conflict(resolve(&plan, &request(Action::Repair, None), &active));

    let active_with_target = snapshot(
        vec![
            pod("pod-1", TARGET, "RUNNING", &["vol-1"]),
            pod("pod-other", "other-pod", "RUNNING", &["vol-1"]),
        ],
        vec![shared.clone()],
    );
    assert_conflict(resolve(&plan, &start, &active_with_target));

    for status in ["EXITED", "TERMINATED"] {
        let inactive = snapshot(
            vec![pod("pod-other", "other-pod", status, &["vol-1"])],
            vec![shared.clone()],
        );
        let (found, found_volume) = resolve(&plan, &start, &inactive).unwrap();
        assert!(found.is_none(), "inactive pod must not match target");
        assert_eq!(found_volume.as_deref(), Some("vol-1"));
    }

    let unrelated_volume = snapshot(
        vec![pod("pod-other", "other-pod", "RUNNING", &["vol-other"])],
        vec![shared, volume("vol-other", "other-volume", SITE)],
    );
    let (found, found_volume) = resolve(&plan, &start, &unrelated_volume).unwrap();
    assert!(found.is_none());
    assert_eq!(found_volume.as_deref(), Some("vol-1"));
}

#[test]
fn resolve_rejects_same_name_volume_at_wrong_location() {
    let plan = plan(TARGET, VOLUME, SITE);
    let start = request(Action::Start, None);
    let wrong = volume("vol-wrong", VOLUME, "FR-1");

    let wrong_only = snapshot(Vec::new(), vec![wrong.clone()]);
    assert_conflict(resolve(&plan, &start, &wrong_only));

    let existing = pod("pod-1", TARGET, "RUNNING", &["vol-wrong"]);
    let existing_wrong = snapshot(vec![existing], vec![wrong]);
    assert_conflict(resolve(&plan, &start, &existing_wrong));

    let right = volume("vol-right", VOLUME, SITE);
    let right_and_wrong = snapshot(
        Vec::new(),
        vec![volume("vol-other-wrong", VOLUME, "FR-1"), right],
    );
    let (found, found_volume) = resolve(&plan, &start, &right_and_wrong).unwrap();
    assert!(found.is_none());
    assert_eq!(found_volume.as_deref(), Some("vol-right"));
}

#[test]
fn resolve_rejects_duplicate_targets_and_ambiguous_volumes() {
    let plan = plan(TARGET, VOLUME, SITE);
    let shared = volume("vol-1", VOLUME, SITE);
    let duplicate_pods = snapshot(
        vec![
            pod("pod-1", TARGET, "EXITED", &["vol-1"]),
            pod("pod-2", TARGET, "EXITED", &["vol-1"]),
        ],
        vec![shared.clone()],
    );
    assert_conflict(resolve(
        &plan,
        &request(Action::Start, None),
        &duplicate_pods,
    ));
    assert_conflict(resolve(
        &plan,
        &request(Action::Stop, Some(("pod-1", TARGET))),
        &duplicate_pods,
    ));

    let duplicate_volumes = snapshot(Vec::new(), vec![shared, volume("vol-2", VOLUME, SITE)]);
    assert_conflict(resolve(
        &plan,
        &request(Action::Start, None),
        &duplicate_volumes,
    ));
}

#[test]
fn correctly_permitted_in_place_switch_resolves_the_confirmed_source() {
    let temp = tempdir().unwrap();
    let old_body = llm_config(SOURCE, VOLUME, SITE, SWITCH_EXTRA);
    write_switch_fixture(temp.path(), SWITCH_EXTRA, &old_body);

    let req = fixture_request(
        temp.path(),
        "target",
        Action::Switch,
        Some(("pod-old", SOURCE)),
    );
    let plan = prepare(&req).unwrap();
    assert_eq!(plan.name, TARGET);
    assert_eq!(plan.volume, VOLUME);
    assert_eq!(plan.site, SITE);

    let shared = volume("vol-1", VOLUME, SITE);
    let data = snapshot(
        vec![pod("pod-old", SOURCE, "RUNNING", &["vol-1"])],
        vec![shared.clone()],
    );
    let (found, found_volume) = resolve(&plan, &req, &data).unwrap();
    assert_eq!(found.map(|p| p.id.as_str()), Some("pod-old"));
    assert_eq!(found_volume.as_deref(), Some("vol-1"));

    let changed_source_id = snapshot(
        vec![pod("pod-new", SOURCE, "RUNNING", &["vol-1"])],
        vec![shared.clone()],
    );
    assert_conflict(resolve(&plan, &req, &changed_source_id));

    // An existing target name blocks the rename even if the pod is inactive.
    let target_exists = snapshot(
        vec![
            pod("pod-old", SOURCE, "RUNNING", &["vol-1"]),
            pod("pod-target", TARGET, "EXITED", &["vol-1"]),
        ],
        vec![shared],
    );
    assert_conflict(resolve(&plan, &req, &target_exists));
}

#[test]
fn prepare_rejects_changed_or_unpermitted_in_place_switch_sources() {
    let old_cases = [
        (
            "source without permission",
            llm_config(SOURCE, VOLUME, SITE, ""),
        ),
        (
            "source disabled permission",
            llm_config(
                SOURCE,
                VOLUME,
                SITE,
                "INPLACE_SWITCH=0\nINPLACE_POD_NAMES=\"target-pod old-pod\"\n",
            ),
        ),
        (
            "source does not list target name",
            llm_config(
                SOURCE,
                VOLUME,
                SITE,
                "INPLACE_SWITCH=1\nINPLACE_POD_NAMES=\"old-pod\"\n",
            ),
        ),
        (
            "source changed volume",
            llm_config(SOURCE, "other-volume", SITE, SWITCH_EXTRA),
        ),
        (
            "source changed name",
            llm_config("renamed-old-pod", VOLUME, SITE, SWITCH_EXTRA),
        ),
        (
            "source changed location",
            llm_config(SOURCE, VOLUME, "FR-1", SWITCH_EXTRA),
        ),
        (
            "source changed gpu",
            llm_config_full(
                SOURCE,
                VOLUME,
                SITE,
                "NVIDIA H100",
                "runpod-torch-v280",
                SWITCH_EXTRA,
            ),
        ),
        (
            "source changed template",
            llm_config_full(
                SOURCE,
                VOLUME,
                SITE,
                "NVIDIA RTX 4090",
                "other-template",
                SWITCH_EXTRA,
            ),
        ),
    ];

    for (label, old_body) in old_cases {
        let temp = tempdir().unwrap();
        write_switch_fixture(temp.path(), SWITCH_EXTRA, &old_body);
        let req = fixture_request(
            temp.path(),
            "target",
            Action::Switch,
            Some(("pod-old", SOURCE)),
        );
        assert_prepare_error(prepare(&req), Failure::Conflict, label);
    }

    let old_body = llm_config(SOURCE, VOLUME, SITE, SWITCH_EXTRA);
    let target_cases = [
        ("target without permission", ""),
        (
            "target disabled permission",
            "INPLACE_SWITCH=0\nINPLACE_POD_NAMES=\"target-pod old-pod\"\n",
        ),
        (
            "target does not list source name",
            "INPLACE_SWITCH=1\nINPLACE_POD_NAMES=\"target-pod\"\n",
        ),
    ];
    for (label, target_extra) in target_cases {
        let temp = tempdir().unwrap();
        write_switch_fixture(temp.path(), target_extra, &old_body);
        let req = fixture_request(
            temp.path(),
            "target",
            Action::Switch,
            Some(("pod-old", SOURCE)),
        );
        assert_prepare_error(prepare(&req), Failure::Conflict, label);
    }
}

#[test]
fn prepare_requires_confirmed_source_to_match_non_switch_target() {
    let temp = tempdir().unwrap();
    write_profile(temp.path(), "target", &llm_config(TARGET, VOLUME, SITE, ""));

    let req = fixture_request(temp.path(), "target", Action::Start, None);
    assert_eq!(prepare(&req).unwrap().name, TARGET);

    let req = fixture_request(
        temp.path(),
        "target",
        Action::Start,
        Some(("pod-1", SOURCE)),
    );
    assert_prepare_error(prepare(&req), Failure::Conflict, "changed source name");

    let req = fixture_request(temp.path(), "target", Action::Stop, None);
    assert_prepare_error(prepare(&req), Failure::Conflict, "missing stop source");

    let req = fixture_request(temp.path(), "target", Action::Stop, Some(("pod-1", SOURCE)));
    assert_prepare_error(prepare(&req), Failure::Conflict, "changed stop source name");

    let req = fixture_request(
        temp.path(),
        "target",
        Action::Start,
        Some(("../pod", TARGET)),
    );
    assert_prepare_error(prepare(&req), Failure::Config, "invalid source id");

    let req = fixture_request(temp.path(), "target", Action::Start, Some(("pod-1", "")));
    assert_prepare_error(prepare(&req), Failure::Config, "empty source name");
}

#[test]
fn stop_prepares_minimal_config_and_resolves_retaining_volume() {
    let temp = tempdir().unwrap();
    write_profile(
        temp.path(),
        "stop",
        concat!(
            "POD_NAME=\"stop-pod\"\n",
            "VOLUME_NAME=\"stop-volume\"\n",
            "DATA_CENTER_ID=\"EU-RO-1\"\n",
        ),
    );
    let req = fixture_request(
        temp.path(),
        "stop",
        Action::Stop,
        Some(("pod-1", "stop-pod")),
    );
    let plan = prepare(&req).unwrap();
    assert_eq!(plan.name, "stop-pod");
    assert_eq!(plan.volume, "stop-volume");
    assert_eq!(plan.site, SITE);
    assert!(plan.script.is_none());
    assert_eq!(plan.guard, None);

    let shared = volume("vol-1", "stop-volume", SITE);
    let data = snapshot(
        vec![pod("pod-1", "stop-pod", "RUNNING", &["vol-1"])],
        vec![shared.clone()],
    );
    let (found, found_volume) = resolve(&plan, &req, &data).unwrap();
    assert_eq!(found.map(|p| p.id.as_str()), Some("pod-1"));
    assert_eq!(
        found_volume.as_deref(),
        Some("vol-1"),
        "stop must resolve and retain the configured volume"
    );

    // Another active pod sharing the volume does not block stopping the pod.
    let shared_active = snapshot(
        vec![
            pod("pod-1", "stop-pod", "RUNNING", &["vol-1"]),
            pod("pod-2", "other-pod", "RUNNING", &["vol-1"]),
        ],
        vec![shared],
    );
    let (found, found_volume) = resolve(&plan, &req, &shared_active).unwrap();
    assert_eq!(found.map(|p| p.id.as_str()), Some("pod-1"));
    assert_eq!(found_volume.as_deref(), Some("vol-1"));
}
