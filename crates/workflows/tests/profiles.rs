use runpod_plugin_api::Kind;
use runpod_workflows::{Action, Request, validate};
use std::{fs, path::Path};
use tempfile::tempdir;

const LLM_DEPLOYMENT: &str = concat!(
    "VOLUME_NAME=\"demo-volume\"\n",
    "VOLUME_SIZE_GB=100\n",
    "DATA_CENTER_ID=\"EU-RO-1\"\n",
    "POD_NAME=\"demo-pod\"\n",
    "GPU_ID=\"NVIDIA RTX 4090\"\n",
    "CLOUD_TYPE=\"SECURE\"\n",
    "TEMPLATE_ID=\"runpod-torch-v280\"\n",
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
);

const COMFY_DEPLOYMENT: &str = concat!(
    "VOLUME_NAME=\"comfy-volume\"\n",
    "VOLUME_SIZE_GB=100\n",
    "DATA_CENTER_ID=\"EU-RO-1\"\n",
    "POD_NAME=\"comfy-pod\"\n",
    "GPU_ID=\"NVIDIA GeForce RTX 4090\"\n",
    "CLOUD_TYPE=\"SECURE\"\n",
    "TEMPLATE_ID=\"cw3nka7d08\"\n",
    "CONTAINER_DISK_GB=150\n",
    "POD_PORTS=\"8188/http,22/tcp\"\n",
    "COMFYUI_PORT=8188\n",
    "MODELS_MANIFEST=\"models.txt\"\n",
    "COMFYUI_MODELS_DIR=\"/workspace/models\"\n",
    "COMFYUI_WORKFLOWS_DIR=\"/workspace/workflows\"\n",
    "COMFYUI_INPUT_DIR=\"/workspace/input\"\n",
    "COMFYUI_OUTPUT_DIR=\"/workspace/output\"\n",
    "COMFYUI_CUSTOM_NODES_DIR=\"/workspace/custom_nodes\"\n",
    "CUSTOM_NODES=\"\"\n",
);

fn write_profile(root: &Path, kind: Kind, id: &str, body: &str) {
    let path = if kind == Kind::Llm && id == "@root" {
        root.join("config.env")
    } else {
        root.join("conf").join(id).join("config.env")
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&path, body).unwrap();
    if let Some(parent) = path.parent() {
        if body.contains("VLLM_MODELS_MANIFEST=\"vllm-models.txt\"") {
            fs::write(parent.join("vllm-models.txt"), "").unwrap();
        }
        if body.contains("MODELS_MANIFEST=\"models.txt\"") {
            fs::write(parent.join("models.txt"), "").unwrap();
        }
    }
}

fn request(
    root: &Path,
    kind: Kind,
    profile: &str,
    action: Action,
    source: Option<(&str, &str)>,
) -> Request {
    Request {
        root: root.to_path_buf(),
        kind,
        profile: profile.to_owned(),
        action,
        source: source.map(|(id, name)| (id.to_owned(), name.to_owned())),
    }
}

fn check(
    root: &Path,
    kind: Kind,
    profile: &str,
    action: Action,
    source: Option<(&str, &str)>,
) -> bool {
    validate(&request(root, kind, profile, action, source)).is_ok()
}

fn deployment(extra: &str) -> String {
    format!("{LLM_DEPLOYMENT}{extra}")
}

#[test]
fn known_profiles_with_deployment_configuration_pass_start_and_repair() {
    let temp = tempdir().unwrap();
    write_profile(
        temp.path(),
        Kind::Llm,
        "demo",
        &deployment("VLLM_OPENCODE_BASEURL=\"http://127.0.0.1:8180\"\n"),
    );
    write_profile(temp.path(), Kind::Comfyui, "4090", COMFY_DEPLOYMENT);

    for action in [Action::Start, Action::Repair] {
        assert!(
            check(temp.path(), Kind::Llm, "demo", action, None),
            "valid LLM profile should allow {action:?}"
        );
        assert!(
            check(temp.path(), Kind::Comfyui, "4090", action, None),
            "valid ComfyUI profile should allow {action:?}"
        );
    }
}

#[test]
fn unknown_and_traversal_profiles_are_rejected() {
    let base = tempdir().unwrap();
    let project = base.path().join("project");
    let outside = base.path().join("outside");
    write_profile(&project, Kind::Llm, "demo", &deployment(""));
    write_profile(&outside, Kind::Llm, "outside", &deployment(""));
    // A valid path outside conf/ that naive path joining could accidentally read.
    let _ = fs::rename(
        outside.join("conf/outside/config.env"),
        outside.join("config.env"),
    );
    let absolute = outside.join("config.env");

    let bad_profiles = [
        "missing".to_owned(),
        "..".to_owned(),
        "../outside".to_owned(),
        "../../outside".to_owned(),
        "demo/../demo".to_owned(),
        "conf/demo/config.env".to_owned(),
        "demo/../../outside".to_owned(),
        "..\\..\\outside".to_owned(),
        absolute.to_string_lossy().into_owned(),
    ];

    for profile in bad_profiles {
        assert!(
            !check(&project, Kind::Llm, &profile, Action::Start, None),
            "profile {profile:?} must be rejected"
        );
    }
    assert!(check(&project, Kind::Llm, "demo", Action::Start, None));
}

#[cfg(unix)]
#[test]
fn symlinked_profile_configurations_are_rejected() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().unwrap();
    let outside = tempdir().unwrap();
    let target = outside.path().join("config.env");
    fs::write(&target, deployment("")).unwrap();

    let linked_file = temp.path().join("conf/linked/config.env");
    fs::create_dir_all(linked_file.parent().unwrap()).unwrap();
    symlink(&target, &linked_file).unwrap();

    let linked_dir_root = temp.path().join("conf").join("linked-dir");
    let outside_dir = outside.path().join("profile");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::write(outside_dir.join("config.env"), deployment("")).unwrap();
    symlink(&outside_dir, &linked_dir_root).unwrap();

    let root_config = temp.path().join("config.env");
    symlink(&target, &root_config).unwrap();

    assert!(!check(
        temp.path(),
        Kind::Llm,
        "linked",
        Action::Start,
        None
    ));
    assert!(!check(
        temp.path(),
        Kind::Llm,
        "linked-dir",
        Action::Start,
        None
    ));
    assert!(!check(temp.path(), Kind::Llm, "@root", Action::Start, None));
}

#[test]
fn stop_requires_explicit_source_and_matching_identity() {
    let temp = tempdir().unwrap();
    write_profile(
        temp.path(),
        Kind::Llm,
        "minimal",
        concat!(
            "POD_NAME=\"stop-pod\"\n",
            "VOLUME_NAME=\"stop-volume\"\n",
            "DATA_CENTER_ID=\"EU-RO-1\"\n",
        ),
    );

    assert!(!check(
        temp.path(),
        Kind::Llm,
        "minimal",
        Action::Stop,
        None
    ));
    assert!(!check(
        temp.path(),
        Kind::Llm,
        "minimal",
        Action::Stop,
        Some(("pod-123", "other-pod"))
    ));
    assert!(!check(
        temp.path(),
        Kind::Llm,
        "minimal",
        Action::Stop,
        Some(("", "stop-pod"))
    ));
    assert!(!check(
        temp.path(),
        Kind::Llm,
        "minimal",
        Action::Stop,
        Some(("pod-123", ""))
    ));
    assert!(check(
        temp.path(),
        Kind::Llm,
        "minimal",
        Action::Stop,
        Some(("pod-123", "stop-pod"))
    ));
}

#[test]
fn stop_does_not_require_deployment_configuration() {
    let temp = tempdir().unwrap();
    write_profile(
        temp.path(),
        Kind::Comfyui,
        "minimal-comfy",
        concat!(
            "POD_NAME=\"comfy-pod\"\n",
            "VOLUME_NAME=\"comfy-volume\"\n",
            "DATA_CENTER_ID=\"US-KS-2\"\n",
        ),
    );

    assert!(check(
        temp.path(),
        Kind::Comfyui,
        "minimal-comfy",
        Action::Stop,
        Some(("pod-1", "comfy-pod"))
    ));
}

#[test]
fn stop_requires_pod_name_volume_name_and_data_center_id() {
    let fields = [
        ("pod", "POD_NAME=\"stop-pod\"\n"),
        ("volume", "VOLUME_NAME=\"stop-volume\"\n"),
        ("dc", "DATA_CENTER_ID=\"EU-RO-1\"\n"),
    ];

    for (missing, _) in fields {
        let temp = tempdir().unwrap();
        let mut body = String::new();
        for (field, line) in fields {
            if field != missing {
                body.push_str(line);
            }
        }
        write_profile(temp.path(), Kind::Llm, "minimal", &body);
        assert!(
            !check(
                temp.path(),
                Kind::Llm,
                "minimal",
                Action::Stop,
                Some(("pod-1", "stop-pod"))
            ),
            "stop must reject a config without {missing}"
        );
    }
}

#[test]
fn switch_requires_explicit_identity() {
    let temp = tempdir().unwrap();
    let inplace = concat!(
        "INPLACE_SWITCH=1\n",
        "INPLACE_POD_NAMES=\"demo-pod previous-pod\"\n",
    );
    write_profile(temp.path(), Kind::Llm, "target", &deployment(inplace));
    write_profile(
        temp.path(),
        Kind::Llm,
        "old",
        &format!(
            "{}\n{}",
            LLM_DEPLOYMENT.replace("POD_NAME=\"demo-pod\"", "POD_NAME=\"previous-pod\""),
            inplace,
        ),
    );

    assert!(!check(
        temp.path(),
        Kind::Llm,
        "target",
        Action::Switch,
        None
    ));
    assert!(!check(
        temp.path(),
        Kind::Llm,
        "target",
        Action::Switch,
        Some(("", "previous-pod"))
    ));
    assert!(!check(
        temp.path(),
        Kind::Llm,
        "target",
        Action::Switch,
        Some(("pod-1", ""))
    ));
    assert!(!check(
        temp.path(),
        Kind::Llm,
        "target",
        Action::Switch,
        Some(("pod-1", "unrelated-pod"))
    ));
    assert!(check(
        temp.path(),
        Kind::Llm,
        "target",
        Action::Switch,
        Some(("pod-1", "previous-pod"))
    ));
}

#[test]
fn tunnel_requires_configured_loopback() {
    let temp = tempdir().unwrap();
    let cases = [
        ("missing", "", false),
        ("empty", "VLLM_OPENCODE_BASEURL=\"\"\n", false),
        (
            "proxy",
            "VLLM_OPENCODE_BASEURL=\"https://demo-8080.proxy.runpod.net\"\n",
            false,
        ),
        (
            "remote",
            "VLLM_OPENCODE_BASEURL=\"http://10.0.0.5:8180\"\n",
            false,
        ),
        (
            "loopback-v4",
            "VLLM_OPENCODE_BASEURL=\"http://127.0.0.1:8180\"\n",
            true,
        ),
        (
            "loopback-localhost",
            "VLLM_OPENCODE_BASEURL=\"http://localhost:8180\"\n",
            true,
        ),
        (
            "loopback-v6",
            "VLLM_OPENCODE_BASEURL=\"http://[::1]:8180\"\n",
            true,
        ),
    ];

    for (id, extra, expected) in cases {
        write_profile(temp.path(), Kind::Llm, id, &deployment(extra));
        assert_eq!(
            check(temp.path(), Kind::Llm, id, Action::Tunnel, None),
            expected,
            "tunnel validation for profile {id}"
        );
    }
}

#[test]
fn tunnel_accepts_other_configured_loopback_engine_bases() {
    let temp = tempdir().unwrap();
    write_profile(
        temp.path(),
        Kind::Llm,
        "llama",
        &format!(
            "{}{}",
            LLM_DEPLOYMENT.replace("VLLM_PORT=8080\n", "LLAMACPP_PORT=8080\n"),
            "LLAMACPP_OPENCODE_BASEURL=\"http://127.0.0.1:8181\"\n"
        ),
    );
    write_profile(
        temp.path(),
        Kind::Llm,
        "strata",
        &format!(
            "{}{}",
            LLM_DEPLOYMENT.replace("VLLM_PORT=8080\n", "STRATA_PORT=8080\n"),
            "STRATA_OPENCODE_BASEURL=\"http://localhost:8182\"\n"
        ),
    );

    assert!(check(temp.path(), Kind::Llm, "llama", Action::Tunnel, None));
    assert!(check(
        temp.path(),
        Kind::Llm,
        "strata",
        Action::Tunnel,
        None
    ));
}

#[test]
fn malicious_config_is_never_executed() {
    let temp = tempdir().unwrap();
    let marker_cmd = temp.path().join("executed");
    let marker_backtick = temp.path().join("executed-backtick");
    let marker_arg = temp.path().join("executed-arg");
    let marker_export = temp.path().join("executed-export");

    let body = deployment(&format!(
        concat!(
            "VLLM_OPENCODE_BASEURL=\"http://127.0.0.1:8180\"\n",
            "EVIL_CMD=\"$(touch {cmd})\"\n",
            "EVIL_BACKTICK=\"`touch {backtick}`\"\n",
            "VLLM_EXTRA_ARGS=\"--flag $(touch {arg})\"\n",
            "export EVIL_EXPORT='$(touch {export})'\n",
            "TOUCH; touch {export}\n",
        ),
        cmd = marker_cmd.display(),
        backtick = marker_backtick.display(),
        arg = marker_arg.display(),
        export = marker_export.display(),
    ));
    write_profile(temp.path(), Kind::Llm, "evil", &body);

    let _ = check(temp.path(), Kind::Llm, "evil", Action::Start, None);
    let _ = check(
        temp.path(),
        Kind::Llm,
        "evil",
        Action::Stop,
        Some(("pod-1", "demo-pod")),
    );
    let _ = check(temp.path(), Kind::Llm, "evil", Action::Tunnel, None);
    let _ = check(temp.path(), Kind::Llm, "evil", Action::Repair, None);
    let _ = check(
        temp.path(),
        Kind::Llm,
        "evil",
        Action::Switch,
        Some(("pod-1", "demo-pod")),
    );

    for marker in [marker_cmd, marker_backtick, marker_arg, marker_export] {
        assert!(
            !marker.exists(),
            "configuration shell syntax was executed: {}",
            marker.display()
        );
    }
}
