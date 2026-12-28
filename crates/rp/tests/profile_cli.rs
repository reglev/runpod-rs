use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rp-profile-cli-{label}-{}-{id}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp root");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, relative: &str, content: impl AsRef<[u8]>) {
        let path = self.path.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(path, content).expect("write fixture file");
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn run_cli(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rp"))
        .arg("--root")
        .arg(root)
        .args(args)
        .output()
        .expect("run rp")
}

fn run_ok_json(root: &Path, args: &[&str]) -> Value {
    let output = run_cli(root, args);
    assert!(
        output.status.success(),
        "args {args:?} failed: stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty(), "unexpected stderr for {args:?}");
    serde_json::from_slice(&output.stdout).expect("valid JSON output")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn profile<'a>(catalog: &'a Value, id: &str) -> &'a Value {
    catalog["profiles"]
        .as_array()
        .expect("profiles array")
        .iter()
        .find(|entry| entry["id"] == id)
        .unwrap_or_else(|| panic!("missing profile {id}"))
}

fn write_standard_fixture() -> TempDir {
    let temp = TempDir::new("standard");
    temp.write(
        "config.env",
        concat!(
            "OLLAMA_PULL_MODELS=\"qwen3.8:27b\"\n",
            "POD_NAME=\"root-pod\"\n",
            "GPU_ID=\"NVIDIA RTX 5090\"\n",
            "VOLUME_NAME=\"root-volume\"\n",
            "DATA_CENTER_ID=\"US-KS-2\"\n",
        ),
    );
    temp.write(
        "conf/alpha/config.env",
        concat!(
            "VLLM_PORT=8000\n",
            "POD_NAME=\"alpha-pod\"\n",
            "GPU_ID=\"NVIDIA RTX 4090\"\n",
            "VOLUME_NAME=\"alpha-volume\"\n",
            "DATA_CENTER_ID=\"EU-RO-1\"\n",
            "VOLUME_SIZE_GB=100\n",
            "CLOUD_TYPE=\"SECURE\"\n",
            "TEMPLATE_ID=\"runpod-torch-v280\"\n",
            "CONTAINER_DISK_GB=50\n",
            "POD_PORTS=\"8000/http,22/tcp\"\n",
            "VLLM_MODEL_DIR=\"/workspace/models\"\n",
            "VLLM_MODELS_DIR=\"/workspace/vllm/models\"\n",
            "VLLM_MODELS_MANIFEST=\"vllm-models.txt\"\n",
            "VLLM_SERVED_MODEL=\"alpha\"\n",
            "VLLM_CONTEXT=32768\n",
            "VLLM_OPENCODE_BASEURL=\"http://127.0.0.1:8180\"\n",
            "RUNPOD_API_KEY=\"rpa_workflow_secret_value\"\n",
            "HF_TOKEN=\"hf_workflow_secret_value\"\n",
        ),
    );
    temp.write(
        "conf/zeta/config.env",
        concat!("LLAMACPP_PORT=8080\n", "POD_NAME=\"zeta-pod\"\n",),
    );
    temp.write("conf/alpha/vllm-models.txt", "# test manifest\n");
    temp.write(".active-conf", "alpha\r\n");
    temp
}

#[test]
fn describe_reports_plugin_identity_and_capabilities() {
    let temp = TempDir::new("describe");

    let json = run_ok_json(temp.path(), &["--json", "describe"]);
    assert_eq!(json["protocol"], 1);
    assert_eq!(json["plugin"], "runpod.llm");
    assert_eq!(json["name"], "LLM Profile");
    assert_eq!(
        json["capabilities"],
        serde_json::json!([
            "profiles.list",
            "status",
            "doctor",
            "start",
            "stop",
            "repair-tunnel",
            "switch-engine"
        ])
    );

    let output = run_cli(temp.path(), &["describe"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("runpod.llm: LLM Profile"));
    assert!(text.contains(
        "Capabilities: profiles.list, status, doctor, start, stop, repair-tunnel, switch-engine"
    ));
}

fn write_comfy_fixture() -> TempDir {
    let temp = TempDir::new("comfy");
    temp.write(
        "conf/4090/config.env",
        concat!(
            "COMFYUI_PORT=8188\n",
            "POD_NAME=\"comfy-pod\"\n",
            "GPU_ID=\"NVIDIA GeForce RTX 4090\"\n",
            "VOLUME_NAME=\"comfy-volume\"\n",
            "DATA_CENTER_ID=\"EU-RO-1\"\n",
            "VOLUME_SIZE_GB=100\n",
            "CLOUD_TYPE=\"SECURE\"\n",
            "TEMPLATE_ID=\"cw3nka7d08\"\n",
            "CONTAINER_DISK_GB=50\n",
            "POD_PORTS=\"8188/http,22/tcp\"\n",
            "HF_TOKEN=\"hf_comfy_secret_value\"\n",
        ),
    );
    temp
}

#[test]
fn comfyui_workspace_is_detected_from_profile_keys() {
    let temp = write_comfy_fixture();

    let describe = run_ok_json(temp.path(), &["--json", "describe"]);
    assert_eq!(describe["plugin"], "runpod.comfyui");
    assert_eq!(describe["name"], "ComfyUI Profile");
    assert_eq!(
        describe["capabilities"],
        serde_json::json!(["profiles.list", "status", "doctor", "start", "stop"])
    );

    let catalog = run_ok_json(temp.path(), &["--json", "profiles", "list"]);
    assert_eq!(catalog["plugin"], "runpod.comfyui");
    assert_eq!(profile(&catalog, "4090")["engine"], "ComfyUI");

    let start = run_ok_json(
        temp.path(),
        &["--json", "start", "--profile", "4090", "--dry-run"],
    );
    assert_eq!(start["plugin"], "runpod.comfyui");
    assert_eq!(start["status"], "validated");
    assert!(!start.to_string().contains("hf_comfy_secret_value"));

    for action in ["repair-tunnel", "switch-engine"] {
        let error = run_json_failure(
            temp.path(),
            &[
                "--json",
                action,
                "--profile",
                "4090",
                "--dry-run",
                "--pod-id",
                "pod-123",
                "--pod-name",
                "comfy-pod",
            ],
        );
        assert_eq!(error["plugin"], "runpod.comfyui");
        assert_eq!(error["error"]["code"], "UNSUPPORTED_ACTION");
    }
}

#[test]
fn mixed_profile_kinds_are_rejected_and_empty_root_defaults_to_llm() {
    let mixed = write_comfy_fixture();
    mixed.write("conf/alpha/config.env", "VLLM_PORT=8000\nPOD_NAME=alpha\n");
    let output = run_cli(mixed.path(), &["--json", "profiles", "list"]);
    assert!(!output.status.success());
    assert!(stdout(&output).is_empty());
    assert!(stderr(&output).contains("cannot detect plugin kind"));

    let empty = TempDir::new("empty");
    let describe = run_ok_json(empty.path(), &["--json", "describe"]);
    assert_eq!(describe["plugin"], "runpod.llm");
}

#[test]
fn doctor_reports_ok_root_active_and_profiles() {
    let temp = write_standard_fixture();

    let json = run_ok_json(temp.path(), &["--json", "doctor"]);
    assert_eq!(json["protocol"], 1);
    assert_eq!(json["plugin"], "runpod.llm");
    assert_eq!(json["ok"], true);
    assert_eq!(json["root"], temp.path().display().to_string());
    assert_eq!(json["profiles"], 3);
    assert_eq!(json["active"], "alpha");
    assert_eq!(json["issues"], serde_json::json!([]));

    let output = run_cli(temp.path(), &["doctor"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("runpod.llm: ok"));
    assert!(text.contains(&format!("root: {}", temp.path().display())));
    assert!(text.contains("profiles: 3"));
    assert!(text.contains("active: alpha"));
}

#[test]
fn doctor_fails_for_missing_root() {
    let temp = TempDir::new("doctor-missing");
    let missing = temp.path().join("does-not-exist");

    let output = run_cli(&missing, &["--json", "doctor"]);
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(1));
    let json: Value = serde_json::from_slice(&output.stdout).expect("doctor JSON report");
    assert_eq!(json["ok"], false);
    assert_eq!(json["profiles"], 0);
    let issues = json["issues"].as_array().expect("issues array");
    assert_eq!(issues.len(), 1);
    assert!(
        issues[0]
            .as_str()
            .expect("issue string")
            .contains("root is unavailable")
    );

    let text_output = run_cli(&missing, &["doctor"]);
    assert!(!text_output.status.success());
    assert!(stdout(&text_output).contains("runpod.llm: problems found"));
}

#[test]
fn profiles_list_reports_sorted_profiles_and_active_marker() {
    let temp = write_standard_fixture();

    let json = run_ok_json(temp.path(), &["--json", "profiles", "list"]);
    assert_eq!(json["protocol"], 1);
    assert_eq!(json["plugin"], "runpod.llm");
    assert_eq!(json["active"], "alpha");
    let ids: Vec<&str> = json["profiles"]
        .as_array()
        .expect("profiles array")
        .iter()
        .map(|entry| entry["id"].as_str().expect("profile id"))
        .collect();
    assert_eq!(ids, ["alpha", "zeta", "@root"]);

    let alpha = profile(&json, "alpha");
    assert_eq!(alpha["engine"], "vLLM");
    assert_eq!(alpha["pod_name"], "alpha-pod");
    assert_eq!(alpha["volume_name"], "alpha-volume");
    assert_eq!(alpha["gpu"], "NVIDIA RTX 4090");
    assert_eq!(alpha["location"], "EU-RO-1");

    let zeta = profile(&json, "zeta");
    assert_eq!(zeta["engine"], "llama.cpp");
    assert_eq!(zeta["pod_name"], "zeta-pod");
    assert!(zeta["volume_name"].is_null());
    assert!(zeta["gpu"].is_null());
    assert!(zeta["location"].is_null());

    let root = profile(&json, "@root");
    assert_eq!(root["engine"], "Ollama");
    assert_eq!(root["pod_name"], "root-pod");
    assert_eq!(root["volume_name"], "root-volume");
    assert_eq!(root["gpu"], "NVIDIA RTX 5090");
    assert_eq!(root["location"], "US-KS-2");

    let output = run_cli(temp.path(), &["profiles", "list"]);
    assert!(output.status.success());
    let text = stdout(&output);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "Active profile: alpha");
    assert!(lines[1].starts_with("* alpha\tvLLM\tpod=alpha-pod\tvolume=alpha-volume"));
    assert!(lines[2].starts_with("  zeta\tllama.cpp\tpod=zeta-pod\tvolume=-\tgpu=-"));
    assert!(lines[3].starts_with("  @root\tOllama\tpod=root-pod\tvolume=root-volume"));
}

#[test]
fn status_offline_json_and_text() {
    let temp = write_standard_fixture();

    let json = run_ok_json(temp.path(), &["--json", "status", "--profile", "alpha"]);
    assert_eq!(json["protocol"], 1);
    assert_eq!(json["plugin"], "runpod.llm");
    assert_eq!(json["profile"], "alpha");
    assert_eq!(json["mode"], "offline");
    assert_eq!(json["status"], "configured");
    assert_eq!(json["engine"], "vLLM");
    assert_eq!(json["pod_name"], "alpha-pod");
    assert_eq!(json["volume_name"], "alpha-volume");
    assert_eq!(json["gpu"], "NVIDIA RTX 4090");
    assert_eq!(json["location"], "EU-RO-1");

    let output = run_cli(temp.path(), &["status", "--profile", "zeta"]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("profile: zeta"));
    assert!(text.contains("mode: offline"));
    assert!(text.contains("status: configured"));
    assert!(text.contains("engine: llama.cpp"));
    assert!(text.contains("pod_name: zeta-pod"));
    assert!(text.contains("volume_name: -"));
    assert!(text.contains("gpu: -"));
    assert!(text.contains("location: -"));
}

#[test]
fn root_config_env_is_exposed_as_at_root_profile() {
    let temp = TempDir::new("at-root");
    temp.write(
        "config.env",
        concat!(
            "STRATA_PORT=9000\n",
            "POD_NAME=root-pod\n",
            "VOLUME_NAME=root-volume\n",
            "GPU_ID=RTX 5090\n",
            "DATA_CENTER_ID=US-KS-2\n",
        ),
    );
    temp.write(".active-conf", "config.env\r\n");

    let catalog = run_ok_json(temp.path(), &["--json", "profiles", "list"]);
    assert_eq!(catalog["active"], "@root");
    let profiles = catalog["profiles"].as_array().expect("profiles array");
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0]["id"], "@root");
    assert_eq!(profiles[0]["engine"], "Strata");

    let status = run_ok_json(temp.path(), &["--json", "status", "--profile", "@root"]);
    assert_eq!(status["profile"], "@root");
    assert_eq!(status["engine"], "Strata");
    assert_eq!(status["pod_name"], "root-pod");
    assert_eq!(status["location"], "US-KS-2");

    temp.write(".active-conf", "@root\n");
    let catalog = run_ok_json(temp.path(), &["--json", "profiles", "list"]);
    assert_eq!(catalog["active"], "@root");
}

#[test]
fn crlf_configs_and_active_conf_are_parsed_without_carriage_returns() {
    let temp = TempDir::new("crlf");
    temp.write(
        "conf/crlf/config.env",
        concat!(
            "VLLM_PORT=8000\r\n",
            "POD_NAME=\"crlf pod\" # comment\r\n",
            "GPU_ID='RTX 4090'\r\n",
            "VOLUME_NAME=crlf-volume\r\n",
            "DATA_CENTER_ID=EU-RO-1\r\n",
        ),
    );
    temp.write(".active-conf", "crlf\r\n");

    let catalog = run_ok_json(temp.path(), &["--json", "profiles", "list"]);
    assert_eq!(catalog["active"], "crlf");
    let crlf = profile(&catalog, "crlf");
    assert_eq!(crlf["engine"], "vLLM");
    assert_eq!(crlf["pod_name"], "crlf pod");
    assert_eq!(crlf["gpu"], "RTX 4090");
    assert_eq!(crlf["volume_name"], "crlf-volume");
    assert_eq!(crlf["location"], "EU-RO-1");

    let status = run_ok_json(temp.path(), &["--json", "status", "--profile", "crlf"]);
    assert_eq!(status["pod_name"], "crlf pod");
    for field in ["pod_name", "volume_name", "gpu", "location"] {
        let value = status[field].as_str().expect("metadata string");
        assert!(!value.contains('\r'), "{field} contains CR: {value:?}");
    }
}

#[test]
fn root_path_with_spaces_and_unicode_works() {
    let temp = TempDir::new("unicode");
    let root = temp.path().join("root with spaces/ünïcode-プロファイル");
    fs::create_dir_all(root.join("conf/alpha")).expect("create unicode root");

    fs::write(
        root.join("config.env"),
        "OLLAMA_PULL_MODELS=qwen3.8\nPOD_NAME=root-pod\n",
    )
    .expect("write root config");
    fs::write(
        root.join("conf/alpha/config.env"),
        "VLLM_PORT=8000\nPOD_NAME=alpha-pod\n",
    )
    .expect("write alpha config");
    fs::write(root.join(".active-conf"), "alpha\n").expect("write active");

    let doctor = run_ok_json(&root, &["--json", "doctor"]);
    assert_eq!(doctor["ok"], true);
    assert_eq!(doctor["root"], root.display().to_string());
    assert_eq!(doctor["profiles"], 2);
    assert_eq!(doctor["active"], "alpha");

    let catalog = run_ok_json(&root, &["--json", "profiles", "list"]);
    let ids: Vec<&str> = catalog["profiles"]
        .as_array()
        .expect("profiles array")
        .iter()
        .map(|entry| entry["id"].as_str().expect("profile id"))
        .collect();
    assert_eq!(ids, ["alpha", "@root"]);

    let status = run_ok_json(&root, &["--json", "status", "--profile", "@root"]);
    assert_eq!(status["pod_name"], "root-pod");
}

#[test]
fn shell_syntax_in_config_values_is_not_executed_or_expanded() {
    let temp = TempDir::new("no-shell");
    let marker1 = temp.path().join("marker-subst");
    let marker2 = temp.path().join("marker-backtick");
    let marker3 = temp.path().join("marker-semicolon");
    let marker4 = temp.path().join("marker-bare-subst");
    let marker5 = temp.path().join("marker-line-subst");
    let marker6 = temp.path().join("marker-line-backtick");
    let marker7 = temp.path().join("marker-line-semicolon");

    temp.write(
        "config.env",
        format!(
            concat!(
                "OLLAMA_PULL_MODELS=qwen3.8\n",
                "POD_NAME=\"$(touch {m1})\"\n",
                "GPU_ID=`touch {m2}`\n",
                "VOLUME_NAME='literal; touch {m3}'\n",
                "DATA_CENTER_ID=$(touch {m4})\n",
                "$(touch {m5})\n",
                "`touch {m6}`\n",
                "; touch {m7}\n",
            ),
            m1 = marker1.display(),
            m2 = marker2.display(),
            m3 = marker3.display(),
            m4 = marker4.display(),
            m5 = marker5.display(),
            m6 = marker6.display(),
            m7 = marker7.display(),
        ),
    );

    let doctor = run_ok_json(temp.path(), &["--json", "doctor"]);
    assert_eq!(doctor["ok"], true);
    let catalog = run_ok_json(temp.path(), &["--json", "profiles", "list"]);
    let root = profile(&catalog, "@root");
    assert_eq!(root["pod_name"], format!("$(touch {})", marker1.display()));
    assert_eq!(root["gpu"], format!("`touch {}`", marker2.display()));
    assert_eq!(
        root["volume_name"],
        format!("literal; touch {}", marker3.display())
    );
    assert_eq!(root["location"], format!("$(touch {})", marker4.display()));

    let status = run_cli(temp.path(), &["--json", "status", "--profile", "@root"]);
    assert!(status.status.success());
    let text = run_cli(temp.path(), &["profiles", "list"]);
    assert!(text.status.success());
    let plain_status = run_cli(temp.path(), &["status", "--profile", "@root"]);
    assert!(plain_status.status.success());

    for marker in [
        &marker1, &marker2, &marker3, &marker4, &marker5, &marker6, &marker7,
    ] {
        assert!(
            !marker.exists(),
            "shell syntax executed: {}",
            marker.display()
        );
    }
}

#[test]
fn secrets_are_not_exposed_in_any_output() {
    let temp = TempDir::new("secrets");
    temp.write(
        "config.env",
        concat!(
            "OLLAMA_PULL_MODELS=qwen3.8\n",
            "POD_NAME=root-pod\n",
            "RUNPOD_API_KEY=sentinel-secret-runpod\n",
            "HF_TOKEN=sentinel-secret-hf\n",
            "CIVITAI_TOKEN=sentinel-secret-civitai\n",
        ),
    );
    temp.write(
        "conf/secret/config.env",
        concat!(
            "VLLM_PORT=8000\n",
            "POD_NAME=secret-pod\n",
            "VLLM_API_KEY=sentinel-secret-vllm-key\n",
            "VLLM_TOKEN=sentinel-secret-vllm-token\n",
            "OPENAI_API_KEY=sentinel-secret-openai\n",
            "RUNPOD_API_KEY=sentinel-secret-runpod\n",
            "HF_TOKEN=sentinel-secret-hf\n",
        ),
    );
    temp.write(".active-conf", "secret\r\n");

    let commands: &[&[&str]] = &[
        &["--json", "describe"],
        &["describe"],
        &["--json", "doctor"],
        &["doctor"],
        &["--json", "profiles", "list"],
        &["profiles", "list"],
        &["--json", "status", "--profile", "secret"],
        &["status", "--profile", "secret"],
        &["--json", "status", "--profile", "@root"],
        &["status", "--profile", "@root"],
    ];

    let secrets = [
        "sentinel-secret-runpod",
        "sentinel-secret-hf",
        "sentinel-secret-civitai",
        "sentinel-secret-vllm-key",
        "sentinel-secret-vllm-token",
        "sentinel-secret-openai",
    ];

    for args in commands {
        let output = run_cli(temp.path(), args);
        assert!(
            output.status.success(),
            "args {args:?} failed: {}",
            stderr(&output)
        );
        let combined = format!("{}{}", stdout(&output), stderr(&output));
        for secret in secrets {
            assert!(
                !combined.contains(secret),
                "args {args:?} leaked {secret:?}: {combined}"
            );
        }
        assert!(!combined.contains("sentinel-secret"));
    }
}

#[test]
fn status_fails_for_missing_profile() {
    let temp = write_standard_fixture();

    let output = run_cli(
        temp.path(),
        &["--json", "status", "--profile", "missing-profile"],
    );
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(1));
    assert!(stdout(&output).is_empty());
    assert!(
        stderr(&output).contains("error: profile not found: missing-profile"),
        "unexpected stderr: {:?}",
        stderr(&output)
    );

    let text_output = run_cli(temp.path(), &["status", "--profile", "missing-profile"]);
    assert!(!text_output.status.success());
    assert_eq!(text_output.status.code(), Some(1));
    assert!(stdout(&text_output).is_empty());
    assert!(
        stderr(&text_output).contains("error: profile not found: missing-profile"),
        "unexpected stderr: {:?}",
        stderr(&text_output)
    );
}

fn run_json_failure(root: &Path, args: &[&str]) -> Value {
    let output = run_cli(root, args);
    assert!(
        !output.status.success(),
        "args {args:?} unexpectedly succeeded: stdout={:?}",
        stdout(&output)
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "unexpected exit status for {args:?}"
    );
    assert!(
        output.stdout.is_empty(),
        "failure wrote to stdout for {args:?}: {:?}",
        stdout(&output)
    );
    let err = stderr(&output);
    serde_json::from_str(err.trim())
        .unwrap_or_else(|error| panic!("stderr is not JSON for {args:?} ({error}): {err:?}"))
}

fn write_switch_fixture() -> TempDir {
    let temp = TempDir::new("switch");
    let common = |pod_name: &str, served_model: &str, local_port: u16| {
        format!(
            concat!(
                "VLLM_PORT=8000\n",
                "POD_NAME=\"{pod_name}\"\n",
                "GPU_ID=\"NVIDIA RTX 4090\"\n",
                "VOLUME_NAME=\"shared-volume\"\n",
                "DATA_CENTER_ID=\"EU-RO-1\"\n",
                "VOLUME_SIZE_GB=100\n",
                "CLOUD_TYPE=\"SECURE\"\n",
                "TEMPLATE_ID=\"runpod-torch-v280\"\n",
                "CONTAINER_DISK_GB=50\n",
                "POD_PORTS=\"8000/http,22/tcp\"\n",
                "VLLM_MODEL_DIR=\"/workspace/models\"\n",
                "VLLM_MODELS_DIR=\"/workspace/vllm/models\"\n",
                "VLLM_MODELS_MANIFEST=\"vllm-models.txt\"\n",
                "VLLM_SERVED_MODEL=\"{served_model}\"\n",
                "VLLM_CONTEXT=32768\n",
                "VLLM_OPENCODE_BASEURL=\"http://127.0.0.1:{local_port}\"\n",
                "INPLACE_SWITCH=1\n",
                "INPLACE_POD_NAMES=\"old-pod new-pod\"\n",
                "RUNPOD_API_KEY=\"rpa_switch_secret_value\"\n",
                "HF_TOKEN=\"hf_switch_secret_value\"\n",
            ),
            pod_name = pod_name,
            served_model = served_model,
            local_port = local_port,
        )
    };
    temp.write("conf/old/config.env", common("old-pod", "old-model", 8180));
    temp.write("conf/new/config.env", common("new-pod", "new-model", 8181));
    temp.write("conf/old/vllm-models.txt", "# test manifest\n");
    temp.write("conf/new/vllm-models.txt", "# test manifest\n");
    temp
}

#[test]
fn workflow_dry_run_validates_offline_without_account() {
    let temp = write_standard_fixture();
    let secrets = ["rpa_workflow_secret_value", "hf_workflow_secret_value"];

    for action in ["start", "repair-tunnel"] {
        let json = run_ok_json(
            temp.path(),
            &["--json", action, "--profile", "alpha", "--dry-run"],
        );
        assert_eq!(json["protocol"], 1);
        assert_eq!(json["plugin"], "runpod.llm");
        assert_eq!(json["profile"], "alpha");
        assert_eq!(json["action"], action);
        assert_eq!(json["mode"], "dry-run");
        assert_eq!(json["status"], "validated");
        assert_eq!(json["ok"], true);
        assert_eq!(json["dry_run"], true);
        assert!(json["account"].is_null());
        assert!(json["source"].is_null());

        let output = run_cli(temp.path(), &[action, "--profile", "alpha", "--dry-run"]);
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(output.stderr.is_empty());
        let text = stdout(&output);
        assert!(text.contains("profile: alpha"));
        assert!(text.contains(&format!("action: {action}")));
        assert!(text.contains("mode: dry-run"));
        assert!(text.contains("status: validated"));
        assert!(text.contains("pod_id: -"));

        let combined = format!("{}{}", stdout(&output), stderr(&output));
        for secret in secrets {
            assert!(!combined.contains(secret));
            assert!(!json.to_string().contains(secret));
        }
    }

    // The global flag also works before the subcommand, and --account is not
    // consulted in dry-run mode even when it names a missing vault account.
    let with_source = run_ok_json(
        temp.path(),
        &[
            "--json",
            "--dry-run",
            "start",
            "--profile",
            "alpha",
            "--account",
            "missing-account",
            "--pod-id",
            "pod-123",
            "--pod-name",
            "alpha-pod",
        ],
    );
    assert_eq!(with_source["account"], "missing-account");
    assert_eq!(with_source["source"]["pod_id"], "pod-123");
    assert_eq!(with_source["source"]["pod_name"], "alpha-pod");

    let repair_with_source = run_ok_json(
        temp.path(),
        &[
            "--json",
            "repair-tunnel",
            "--profile",
            "alpha",
            "--dry-run",
            "--pod-id",
            "pod-123",
            "--pod-name",
            "alpha-pod",
        ],
    );
    assert_eq!(repair_with_source["action"], "repair-tunnel");
    assert_eq!(repair_with_source["source"]["pod_name"], "alpha-pod");
}

#[test]
fn workflow_dry_run_validates_stop_and_switch_with_explicit_source() {
    let temp = write_standard_fixture();

    let stop = run_ok_json(
        temp.path(),
        &[
            "--json",
            "stop",
            "--profile",
            "alpha",
            "--dry-run",
            "--pod-id",
            "pod-123",
            "--pod-name",
            "alpha-pod",
        ],
    );
    assert_eq!(stop["action"], "stop");
    assert_eq!(stop["mode"], "dry-run");
    assert_eq!(stop["source"]["pod_id"], "pod-123");
    assert_eq!(stop["source"]["pod_name"], "alpha-pod");

    let stop_text = run_cli(
        temp.path(),
        &[
            "stop",
            "--profile",
            "alpha",
            "--dry-run",
            "--pod-id",
            "pod-123",
            "--pod-name",
            "alpha-pod",
        ],
    );
    assert!(stop_text.status.success());
    assert!(stdout(&stop_text).contains("pod_id: pod-123"));
    assert!(stdout(&stop_text).contains("pod_name: alpha-pod"));

    for args in [
        vec!["--json", "stop", "--profile", "alpha", "--dry-run"],
        vec![
            "--json",
            "stop",
            "--profile",
            "alpha",
            "--dry-run",
            "--pod-id",
            "pod-123",
        ],
        vec![
            "--json",
            "start",
            "--profile",
            "alpha",
            "--dry-run",
            "--pod-name",
            "alpha-pod",
        ],
    ] {
        let error = run_json_failure(temp.path(), &args);
        assert_eq!(error["ok"], false);
        assert_eq!(error["dry_run"], true);
        assert_eq!(error["error"]["code"], "INVALID_ARGUMENTS");
        assert!(
            error["error"]["message"]
                .as_str()
                .expect("error message")
                .contains("--pod-id")
        );
    }

    let mismatch = run_json_failure(
        temp.path(),
        &[
            "--json",
            "stop",
            "--profile",
            "alpha",
            "--dry-run",
            "--pod-id",
            "pod-123",
            "--pod-name",
            "other-pod",
        ],
    );
    assert_eq!(mismatch["error"]["code"], "INVALID_REQUEST");
    assert!(!mismatch.to_string().contains("rpa_workflow_secret_value"));

    let switch = write_switch_fixture();
    let switched = run_ok_json(
        switch.path(),
        &[
            "--json",
            "switch-engine",
            "--profile",
            "new",
            "--dry-run",
            "--pod-id",
            "pod-123",
            "--pod-name",
            "old-pod",
        ],
    );
    assert_eq!(switched["action"], "switch-engine");
    assert_eq!(switched["profile"], "new");
    assert_eq!(switched["source"]["pod_id"], "pod-123");
    assert_eq!(switched["source"]["pod_name"], "old-pod");

    let missing_switch_source = run_json_failure(
        switch.path(),
        &["--json", "switch-engine", "--profile", "new", "--dry-run"],
    );
    assert_eq!(missing_switch_source["error"]["code"], "INVALID_ARGUMENTS");

    let wrong_switch_source = run_json_failure(
        switch.path(),
        &[
            "--json",
            "switch-engine",
            "--profile",
            "new",
            "--dry-run",
            "--pod-id",
            "pod-123",
            "--pod-name",
            "new-pod",
        ],
    );
    assert_eq!(wrong_switch_source["error"]["code"], "INVALID_REQUEST");
    for secret in ["rpa_switch_secret_value", "hf_switch_secret_value"] {
        assert!(!switched.to_string().contains(secret));
        assert!(!wrong_switch_source.to_string().contains(secret));
    }
}

#[test]
fn workflow_live_requires_confirm_account_and_source_offline() {
    let temp = write_standard_fixture();

    let no_confirm = run_json_failure(
        temp.path(),
        &[
            "--json",
            "start",
            "--profile",
            "alpha",
            "--account",
            "acct-1",
        ],
    );
    assert_eq!(no_confirm["error"]["code"], "CONFIRMATION_REQUIRED");
    assert_eq!(no_confirm["dry_run"], false);

    let no_account = run_json_failure(
        temp.path(),
        &["--json", "start", "--profile", "alpha", "--confirm"],
    );
    assert_eq!(no_account["error"]["code"], "ACCOUNT_REQUIRED");

    let empty_account = run_json_failure(
        temp.path(),
        &[
            "--json",
            "start",
            "--profile",
            "alpha",
            "--confirm",
            "--account",
            "",
        ],
    );
    assert_eq!(empty_account["error"]["code"], "ACCOUNT_REQUIRED");

    let stop_without_source = run_json_failure(
        temp.path(),
        &[
            "--json",
            "stop",
            "--profile",
            "alpha",
            "--account",
            "acct-1",
            "--confirm",
        ],
    );
    assert_eq!(stop_without_source["error"]["code"], "INVALID_ARGUMENTS");

    let text = run_cli(temp.path(), &["start", "--profile", "alpha"]);
    assert!(!text.status.success());
    assert_eq!(text.status.code(), Some(1));
    assert!(stdout(&text).is_empty());
    assert!(
        stderr(&text).contains("error: --confirm is required for live workflow execution"),
        "unexpected stderr: {:?}",
        stderr(&text)
    );
}

#[test]
fn retry_options_are_validated_offline() {
    let temp = write_standard_fixture();

    let json = run_ok_json(
        temp.path(),
        &[
            "--json",
            "start",
            "--profile",
            "alpha",
            "--dry-run",
            "--retry-loops",
            "60",
            "--retry-wait",
            "15",
        ],
    );
    assert_eq!(json["status"], "validated");

    let not_start = run_json_failure(
        temp.path(),
        &[
            "--json",
            "repair-tunnel",
            "--profile",
            "alpha",
            "--dry-run",
            "--retry-loops",
            "1",
        ],
    );
    assert_eq!(not_start["error"]["code"], "INVALID_ARGUMENTS");
    assert!(
        not_start["error"]["message"]
            .as_str()
            .expect("message")
            .contains("--retry-loops")
    );

    for args in [
        [
            "start",
            "--profile",
            "alpha",
            "--dry-run",
            "--retry-wait",
            "1",
        ],
        [
            "start",
            "--profile",
            "alpha",
            "--dry-run",
            "--retry-loops",
            "1001",
        ],
    ] {
        let output = run_cli(temp.path(), &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}");
    }

    let help = run_cli(temp.path(), &["start", "--help"]);
    let text = stdout(&help);
    assert!(text.contains("--retry-loops"));
    assert!(text.contains("--retry-wait"));
}

#[test]
fn help_lists_workflow_commands_and_options() {
    let temp = write_standard_fixture();
    let help = run_cli(temp.path(), &["--help"]);
    assert!(help.status.success());
    let help_text = stdout(&help);
    for command in ["start", "stop", "repair-tunnel", "switch-engine"] {
        assert!(
            help_text.contains(command),
            "--help missing {command}:\n{help_text}"
        );
    }
    assert!(help_text.contains("--dry-run"));
    assert!(help_text.contains("--json"));

    for command in ["start", "stop", "repair-tunnel", "switch-engine"] {
        let sub_help = run_cli(temp.path(), &[command, "--help"]);
        assert!(sub_help.status.success());
        let text = stdout(&sub_help);
        for option in [
            "--profile",
            "--account",
            "--confirm",
            "--dry-run",
            "--json",
            "--pod-id",
            "--pod-name",
        ] {
            assert!(
                text.contains(option),
                "{command} --help missing {option}:\n{text}"
            );
        }
    }
}
