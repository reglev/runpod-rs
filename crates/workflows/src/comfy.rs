//! Generate the remote provisioning script for a ComfyUI pod.
//!
//! The generated script is sent to OpenSSH and executed by the remote Bash. This
//! module never starts a local process or shell. Configuration values and
//! workflow files are embedded as quoted/base64 data, secrets are ignored and no
//! cleanup or pruning step is generated.

use crate::Failure;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

const DEFAULT_MODELS_DIR: &str = "/workspace/runpod-slim/ComfyUI/models";
const DEFAULT_WORKFLOWS_DIR: &str = "/workspace/runpod-slim/ComfyUI/user/default/workflows";
const DEFAULT_OUTPUT_DIR: &str = "/workspace/runpod-slim/ComfyUI/output";
const DEFAULT_COMFYUI_DIR: &str = "/workspace/runpod-slim/ComfyUI";
const DEFAULT_PORT: &str = "8188";
const DEFAULT_WAIT_SECONDS: &str = "600";
const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_WORKFLOW_BYTES: u64 = 16 * 1024 * 1024;
const MAX_WORKFLOWS_TOTAL: u64 = 96 * 1024 * 1024;

#[derive(Debug)]
struct Model {
    relative: String,
    url: String,
}

#[derive(Debug)]
struct CustomNode {
    repo: String,
    name: String,
}

#[derive(Debug)]
struct Workflow {
    name: String,
    bytes: Vec<u8>,
}

/// Build a self-contained provisioning script for a remote Linux GPU pod.
///
/// The script is intentionally data-only: all values from `config` and local
/// manifests/workflows are strictly quoted or base64-encoded, and only known
/// non-secret keys are read. Nothing is deleted or pruned automatically.
pub(super) fn setup(
    root: &Path,
    profile_dir: &Path,
    config: &BTreeMap<String, String>,
) -> Result<String, Failure> {
    let root_canonical = fs::canonicalize(root).map_err(|_| Failure::Config)?;
    if !root_canonical.is_dir() {
        return Err(Failure::Config);
    }
    let profile_canonical = fs::canonicalize(profile_dir).map_err(|_| Failure::Config)?;
    if !profile_canonical.is_dir() || !profile_canonical.starts_with(&root_canonical) {
        return Err(Failure::Config);
    }
    let models_dir = path_config(config, "COMFYUI_MODELS_DIR", Some(DEFAULT_MODELS_DIR))?;
    let workflows_dir = path_config(config, "COMFYUI_WORKFLOWS_DIR", Some(DEFAULT_WORKFLOWS_DIR))?;
    let output_dir = path_config(config, "COMFYUI_OUTPUT_DIR", Some(DEFAULT_OUTPUT_DIR))?;
    let output_tmp_dir = match config.get("COMFYUI_OUTPUT_TMP_DIR") {
        Some(value) if !value.is_empty() => {
            validate_data(value)?;
            Some(value.clone())
        }
        _ => None,
    };
    let custom_nodes_dir = match config.get("COMFYUI_CUSTOM_NODES_DIR") {
        Some(value) if !value.is_empty() => {
            validate_data(value)?;
            value.clone()
        }
        _ => match parent_dir(&models_dir) {
            Some(parent) if parent == "/" => "/custom_nodes".to_owned(),
            Some(parent) => format!("{parent}/custom_nodes"),
            None => format!("{}/custom_nodes", models_dir.trim_end_matches('/')),
        },
    };
    let comfyui_dir = match config.get("COMFYUI_DIR") {
        Some(value) if !value.is_empty() => {
            validate_data(value)?;
            value.clone()
        }
        _ => parent_dir(&models_dir).unwrap_or_else(|| DEFAULT_COMFYUI_DIR.to_owned()),
    };

    let port = parse_port(config)?;
    let wait_seconds = parse_wait_seconds(config)?;
    let models = load_models(&root_canonical, &profile_canonical, config)?;
    let workflows = load_workflows(&root_canonical, &profile_canonical)?;
    let custom_nodes = match config.get("CUSTOM_NODES") {
        Some(value) => parse_custom_nodes(value)?,
        None => Vec::new(),
    };

    let mut script = String::new();
    script.push_str(
        "# Generated remote ComfyUI provisioning script.\n\
         # All configuration and file data are embedded as quoted/base64 data.\n\
         set -euo pipefail\n\n",
    );
    push_assignment(&mut script, "COMFYUI_MODELS_DIR", &models_dir)?;
    push_assignment(&mut script, "COMFYUI_WORKFLOWS_DIR", &workflows_dir)?;
    push_assignment(&mut script, "COMFYUI_CUSTOM_NODES_DIR", &custom_nodes_dir)?;
    push_assignment(&mut script, "COMFYUI_OUTPUT_DIR", &output_dir)?;
    push_assignment(
        &mut script,
        "COMFYUI_OUTPUT_TMP_DIR",
        output_tmp_dir.as_deref().unwrap_or(""),
    )?;
    push_assignment(&mut script, "COMFYUI_DIR", &comfyui_dir)?;
    push_assignment(&mut script, "COMFYUI_PORT", &port.to_string())?;
    push_assignment(
        &mut script,
        "COMFYUI_WAIT_TIMEOUT_S",
        &wait_seconds.to_string(),
    )?;
    script.push_str(
        "NODES_CHANGED=0\n\
         NODE_FAILURES=0\n\
         MODEL_FAILURES=0\n\n\
         printf '==> Preparing ComfyUI directories\\n'\n\
         mkdir -p -- \"$COMFYUI_MODELS_DIR\" \"$COMFYUI_WORKFLOWS_DIR\" \"$COMFYUI_CUSTOM_NODES_DIR\"\n\n",
    );

    if custom_nodes.is_empty() {
        script.push_str("# No custom nodes configured.\n\n");
    } else {
        script.push_str(
            "install_node() {\n\
             \x20 local repo=\"$1\" name=\"$2\"\n\
             \x20 local remote=\"$COMFYUI_CUSTOM_NODES_DIR/$name\"\n\
             \x20 if [ -d \"$remote/.git\" ]; then\n\
             \x20   local before after\n\
             \x20   before=\"$(git -C \"$remote\" rev-parse HEAD 2>/dev/null || true)\"\n\
             \x20   if git -C \"$remote\" pull --ff-only --quiet; then\n\
             \x20     after=\"$(git -C \"$remote\" rev-parse HEAD 2>/dev/null || true)\"\n\
             \x20     if [ -n \"$before\" ] && [ -n \"$after\" ] && [ \"$before\" != \"$after\" ]; then\n\
             \x20       NODES_CHANGED=1\n\
             \x20       printf '==> custom node updated: %s\\n' \"$name\"\n\
             \x20     else\n\
             \x20       printf '==> custom node unchanged: %s\\n' \"$name\"\n\
             \x20     fi\n\
             \x20   else\n\
             \x20     NODE_FAILURES=$((NODE_FAILURES + 1))\n\
             \x20     printf '!! custom node update failed: %s\\n' \"$name\" >&2\n\
             \x20   fi\n\
             \x20 elif [ -e \"$remote\" ] || [ -L \"$remote\" ]; then\n\
             \x20   NODE_FAILURES=$((NODE_FAILURES + 1))\n\
             \x20   printf '!! custom node path exists but is not a git checkout: %s\\n' \"$name\" >&2\n\
             \x20 else\n\
             \x20   mkdir -p -- \"$COMFYUI_CUSTOM_NODES_DIR\"\n\
             \x20   if git clone --depth 1 --quiet -- \"$repo\" \"$remote\"; then\n\
             \x20     NODES_CHANGED=1\n\
             \x20     printf '==> custom node installed: %s\\n' \"$name\"\n\
             \x20   else\n\
             \x20     NODE_FAILURES=$((NODE_FAILURES + 1))\n\
             \x20     printf '!! custom node clone failed: %s\\n' \"$name\" >&2\n\
             \x20   fi\n\
             \x20 fi\n\
             }\n\n\
             printf '==> Synchronizing custom nodes\\n'\n",
        );
        for node in &custom_nodes {
            let repo = shell_quote(&node.repo)?;
            let name = shell_quote(&node.name)?;
            script.push_str(&format!("install_node {repo} {name}\n"));
        }
        script.push('\n');
    }

    if models.is_empty() {
        script.push_str("# No models manifest entries.\n\n");
    } else {
        script.push_str(
            "download_model() {\n\
             \x20 local rel=\"$1\" url=\"$2\"\n\
             \x20 local dest=\"$COMFYUI_MODELS_DIR/$rel\"\n\
             \x20 local part=\"$dest.part\"\n\
             \x20 if [ -f \"$dest\" ]; then\n\
             \x20   printf '==> model present: %s\\n' \"$rel\"\n\
             \x20   return 0\n\
             \x20 fi\n\
             \x20 local dir=\"${dest%/*}\"\n\
             \x20 if ! mkdir -p -- \"$dir\"; then\n\
             \x20   MODEL_FAILURES=$((MODEL_FAILURES + 1))\n\
             \x20   printf '!! model directory failed: %s\\n' \"$rel\" >&2\n\
             \x20   return 0\n\
             \x20 fi\n\
             \x20 if [ ! -e \"$part\" ]; then\n\
             \x20   if ! : > \"$part\"; then\n\
             \x20     MODEL_FAILURES=$((MODEL_FAILURES + 1))\n\
             \x20     printf '!! model part file failed: %s\\n' \"$rel\" >&2\n\
             \x20     return 0\n\
             \x20   fi\n\
             \x20 fi\n\
             \x20 local ok=0 attempt=1\n\
             \x20 while [ \"$attempt\" -le 3 ]; do\n\
             \x20   if curl -fsSL -C - -o \"$part\" \"$url\"; then\n\
             \x20     ok=1\n\
             \x20     break\n\
             \x20   fi\n\
             \x20   attempt=$((attempt + 1))\n\
             \x20   if [ \"$attempt\" -le 3 ]; then\n\
             \x20     sleep 5 || true\n\
             \x20   fi\n\
             \x20 done\n\
             \x20 if [ \"$ok\" -eq 1 ] && mv -- \"$part\" \"$dest\"; then\n\
             \x20   printf '==> model downloaded: %s\\n' \"$rel\"\n\
             \x20 else\n\
             \x20   MODEL_FAILURES=$((MODEL_FAILURES + 1))\n\
             \x20   printf '!! model download failed: %s\\n' \"$rel\" >&2\n\
             \x20 fi\n\
             }\n\n\
             printf '==> Synchronizing models\\n'\n",
        );
        for model in &models {
            let relative = shell_quote(&model.relative)?;
            let url = shell_quote(&model.url)?;
            script.push_str(&format!("download_model {relative} {url}\n"));
        }
        script.push_str(
            "printf '==> Model sync complete (%s failed)\\n' \"$MODEL_FAILURES\" >&2\n\n",
        );
    }

    if workflows.is_empty() {
        script.push_str("# No workflows configured.\n\n");
    } else {
        script.push_str(
            "printf '==> Synchronizing workflows\\n'\n\
             mkdir -p -- \"$COMFYUI_WORKFLOWS_DIR\"\n",
        );
        for (index, workflow) in workflows.iter().enumerate() {
            let target = join_remote(&workflows_dir, &workflow.name);
            let target = shell_quote(&target)?;
            let name = shell_quote(&workflow.name)?;
            let encoded = STANDARD.encode(&workflow.bytes);
            let delimiter = format!("__RUNPOD_WORKFLOW_{index}__");
            script.push_str(&format!(
                "target={target}\n\
                 if [ -e \"$target\" ] || [ -L \"$target\" ]; then\n\
                 \x20 printf '==> workflow kept (existing file not overwritten): %s\\n' {name}\n\
                 else\n\
                 \x20 tmp=\"${{target}}.part.$$\"\n\
                 \x20 base64 -d > \"$tmp\" <<'{delimiter}'\n"
            ));
            for line in encoded.as_bytes().chunks(76) {
                script.push_str(std::str::from_utf8(line).map_err(|_| Failure::Config)?);
                script.push('\n');
            }
            script.push_str(&format!(
                "{delimiter}\n\
                 \x20 mv -- \"$tmp\" \"$target\"\n\
                 \x20 printf '==> workflow synced: %s\\n' {name}\n\
                 fi\n"
            ));
        }
        script.push('\n');
    }

    script.push_str(
        "if [ -n \"$COMFYUI_OUTPUT_TMP_DIR\" ]; then\n\
         \x20 printf '==> Configuring ephemeral output directory\\n'\n\
         \x20 mkdir -p -- \"$COMFYUI_OUTPUT_TMP_DIR\"\n\
         \x20 if [ -L \"$COMFYUI_OUTPUT_DIR\" ]; then\n\
         \x20   ln -sfn -- \"$COMFYUI_OUTPUT_TMP_DIR\" \"$COMFYUI_OUTPUT_DIR\"\n\
         \x20 elif [ -d \"$COMFYUI_OUTPUT_DIR\" ]; then\n\
         \x20   if [ -z \"$(ls -A -- \"$COMFYUI_OUTPUT_DIR\" 2>/dev/null)\" ]; then\n\
         \x20     mv -- \"$COMFYUI_OUTPUT_DIR\" \"${COMFYUI_OUTPUT_DIR}.pre-ephemeral.$$\"\n\
         \x20     ln -sfn -- \"$COMFYUI_OUTPUT_TMP_DIR\" \"$COMFYUI_OUTPUT_DIR\"\n\
         \x20   else\n\
         \x20     printf '!! output directory is not empty; leaving it unchanged\\n' >&2\n\
         \x20   fi\n\
         \x20 elif [ -e \"$COMFYUI_OUTPUT_DIR\" ]; then\n\
         \x20   printf '!! output path exists and is not a directory; leaving it unchanged\\n' >&2\n\
         \x20 else\n\
         \x20   ln -sfn -- \"$COMFYUI_OUTPUT_TMP_DIR\" \"$COMFYUI_OUTPUT_DIR\"\n\
         \x20 fi\n\
         fi\n\n\
         printf '==> Checking ComfyUI startup\\n'\n\
         comfyui_ready() {\n\
         \x20 curl -fsS --max-time 3 \"http://127.0.0.1:${COMFYUI_PORT}/system_stats\" >/dev/null 2>&1\n\
         }\n\
         comfyui_pids() {\n\
         \x20 if ! command -v pgrep >/dev/null 2>&1; then\n\
         \x20   return 0\n\
         \x20 fi\n\
         \x20 pgrep -f \"main[.]py.*--port[ = ]${COMFYUI_PORT}([^0-9]|$)\" 2>/dev/null || true\n\
         }\n\
         comfyui_running() {\n\
         \x20 [ -n \"$(comfyui_pids)\" ]\n\
         }\n\
         stop_comfyui() {\n\
         \x20 local pids waited=0\n\
         \x20 pids=\"$(comfyui_pids)\"\n\
         \x20 if [ -z \"$pids\" ]; then\n\
         \x20   return 0\n\
         \x20 fi\n\
         \x20 kill $pids 2>/dev/null || true\n\
         \x20 while [ \"$waited\" -lt 30 ]; do\n\
         \x20   if ! comfyui_running; then\n\
         \x20     return 0\n\
         \x20   fi\n\
         \x20   sleep 1\n\
         \x20   waited=$((waited + 1))\n\
         \x20 done\n\
         \x20 pids=\"$(comfyui_pids)\"\n\
         \x20 if [ -n \"$pids\" ]; then\n\
         \x20   kill -9 $pids 2>/dev/null || true\n\
         \x20 fi\n\
         \x20 sleep 1\n\
         \x20 ! comfyui_running\n\
         }\n\
         start_comfyui() {\n\
         \x20 local python=\"$COMFYUI_DIR/.venv-cu128/bin/python\"\n\
         \x20 if [ ! -x \"$python\" ]; then\n\
         \x20   python=\"$COMFYUI_DIR/.venv/bin/python\"\n\
         \x20 fi\n\
         \x20 if [ ! -x \"$python\" ]; then\n\
         \x20   python=\"$(command -v python3 || true)\"\n\
         \x20 fi\n\
         \x20 if [ -z \"$python\" ]; then\n\
         \x20   printf '!! no Python interpreter found for ComfyUI\\n' >&2\n\
         \x20   return 1\n\
         \x20 fi\n\
         \x20 if [ ! -f \"$COMFYUI_DIR/main.py\" ]; then\n\
         \x20   printf '!! ComfyUI main.py not found: %s\\n' \"$COMFYUI_DIR/main.py\" >&2\n\
         \x20   return 1\n\
         \x20 fi\n\
         \x20 (\n\
         \x20   cd -- \"$COMFYUI_DIR\"\n\
         \x20   setsid nohup \"$python\" main.py --listen 0.0.0.0 --port \"$COMFYUI_PORT\" --enable-cors-header > /comfyui.log 2>&1 < /dev/null &\n\
         \x20 )\n\
         \x20 printf '==> ComfyUI started\\n'\n\
         }\n\
         wait_comfyui() {\n\
         \x20 local waited=0\n\
         \x20 while ! comfyui_ready; do\n\
         \x20   if [ \"$waited\" -ge \"$COMFYUI_WAIT_TIMEOUT_S\" ]; then\n\
         \x20     printf '!! ComfyUI did not become ready within %ss\\n' \"$COMFYUI_WAIT_TIMEOUT_S\" >&2\n\
         \x20     return 1\n\
         \x20   fi\n\
         \x20   sleep 2\n\
         \x20   waited=$((waited + 2))\n\
         \x20 done\n\
         }\n\
         if [ \"$NODES_CHANGED\" = \"1\" ] && comfyui_running; then\n\
         \x20 printf '==> Restarting ComfyUI for updated custom nodes\\n'\n\
         \x20 if ! stop_comfyui; then\n\
         \x20   printf '!! could not stop existing ComfyUI process cleanly\\n' >&2\n\
         \x20 fi\n\
         fi\n\
         if comfyui_ready; then\n\
         \x20 printf '==> ComfyUI is ready\\n'\n\
         elif comfyui_running; then\n\
         \x20 printf '==> ComfyUI process is running; waiting for readiness\\n'\n\
         \x20 wait_comfyui\n\
         else\n\
         \x20 start_comfyui\n\
         \x20 wait_comfyui\n\
         fi\n\
         printf '==> Summary: %s model failure(s), %s custom-node failure(s)\\n' \"$MODEL_FAILURES\" \"$NODE_FAILURES\" >&2\n\
         if [ \"$MODEL_FAILURES\" -ne 0 ] || [ \"$NODE_FAILURES\" -ne 0 ]; then\n\
         \x20 printf '!! setup incomplete: model or custom-node provisioning failed\\n' >&2\n\
         \x20 exit 1\n\
         fi\n",
    );

    Ok(script)
}

fn path_config(
    config: &BTreeMap<String, String>,
    key: &str,
    default: Option<&str>,
) -> Result<String, Failure> {
    let value = match config.get(key) {
        Some(value) => value.as_str(),
        None => default.ok_or(Failure::Config)?,
    };
    validate_data(value)?;
    Ok(value.to_owned())
}

fn validate_data(value: &str) -> Result<(), Failure> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(Failure::Config);
    }
    Ok(())
}

fn parent_dir(path: &str) -> Option<String> {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.rfind('/') {
        Some(0) => Some("/".to_owned()),
        Some(index) => Some(trimmed[..index].to_owned()),
        None => None,
    }
}

fn join_remote(directory: &str, name: &str) -> String {
    if directory.ends_with('/') {
        format!("{directory}{name}")
    } else {
        format!("{directory}/{name}")
    }
}

fn parse_port(config: &BTreeMap<String, String>) -> Result<u16, Failure> {
    let raw = config
        .get("COMFYUI_PORT")
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_PORT);
    raw.parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or(Failure::Config)
}

fn parse_wait_seconds(config: &BTreeMap<String, String>) -> Result<u64, Failure> {
    let raw = config
        .get("COMFYUI_WAIT_TIMEOUT_S")
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_WAIT_SECONDS);
    raw.parse::<u64>()
        .ok()
        .filter(|seconds| (1..=86_400).contains(seconds))
        .ok_or(Failure::Config)
}

fn contained_regular_file(root: &Path, candidate: &Path) -> Result<PathBuf, Failure> {
    let metadata = fs::symlink_metadata(candidate).map_err(|_| Failure::Config)?;
    if !metadata.file_type().is_file() {
        return Err(Failure::Config);
    }
    let canonical = fs::canonicalize(candidate).map_err(|_| Failure::Config)?;
    if !canonical.is_file() || !canonical.starts_with(root) {
        return Err(Failure::Config);
    }
    Ok(canonical)
}

fn resolve_manifest(
    root: &Path,
    profile_dir: &Path,
    config: &BTreeMap<String, String>,
) -> Result<Option<PathBuf>, Failure> {
    let configured = config
        .get("MODELS_MANIFEST")
        .map(String::as_str)
        .unwrap_or("");
    if configured.is_empty() {
        let fallback = profile_dir.join("models.txt");
        return match fs::symlink_metadata(&fallback) {
            Ok(_) => Ok(Some(contained_regular_file(root, &fallback)?)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(Failure::Config),
        };
    }
    let path = Path::new(configured);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        let in_profile = profile_dir.join(path);
        if fs::symlink_metadata(&in_profile).is_ok() {
            in_profile
        } else {
            root.join(path)
        }
    };
    Ok(Some(contained_regular_file(root, &candidate)?))
}

fn load_models(
    root: &Path,
    profile_dir: &Path,
    config: &BTreeMap<String, String>,
) -> Result<Vec<Model>, Failure> {
    let Some(path) = resolve_manifest(root, profile_dir, config)? else {
        return Ok(Vec::new());
    };
    let metadata = fs::symlink_metadata(&path).map_err(|_| Failure::Config)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_MANIFEST_BYTES {
        return Err(Failure::Config);
    }
    let mut bytes = Vec::new();
    fs::File::open(&path)
        .and_then(|file| file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes))
        .map_err(|_| Failure::Config)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(Failure::Config);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| Failure::Config)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut models = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let relative = parts.next().ok_or(Failure::Config)?;
        let url = parts.next().ok_or(Failure::Config)?;
        if parts.next().is_some() {
            return Err(Failure::Config);
        }
        validate_relative_path(relative)?;
        validate_url(url)?;
        models.push(Model {
            relative: relative.to_owned(),
            url: url.to_owned(),
        });
    }
    Ok(models)
}

fn validate_relative_path(path: &str) -> Result<(), Failure> {
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        return Err(Failure::Config);
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(Failure::Config);
        }
    }
    Ok(())
}

fn validate_url(url: &str) -> Result<(), Failure> {
    let rest = url.strip_prefix("https://").ok_or(Failure::Config)?;
    if rest.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(Failure::Config);
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return Err(Failure::Config);
    }
    Ok(())
}

fn parse_custom_nodes(raw: &str) -> Result<Vec<CustomNode>, Failure> {
    let mut nodes: Vec<CustomNode> = Vec::new();
    for repo in raw.split_whitespace() {
        validate_url(repo)?;
        let trimmed = repo.strip_suffix(".git").unwrap_or(repo);
        let name = trimmed
            .rsplit('/')
            .next()
            .filter(|name| {
                !name.is_empty()
                    && *name != "."
                    && *name != ".."
                    && !name.contains('\\')
                    && !name.chars().any(char::is_control)
            })
            .ok_or(Failure::Config)?;
        if nodes.iter().any(|node| node.name == name) {
            return Err(Failure::Config);
        }
        nodes.push(CustomNode {
            repo: repo.to_owned(),
            name: name.to_owned(),
        });
    }
    Ok(nodes)
}

fn load_workflows(root: &Path, profile_dir: &Path) -> Result<Vec<Workflow>, Failure> {
    let profile_workflows = profile_dir.join("workflows");
    let directory = match fs::symlink_metadata(&profile_workflows) {
        Ok(metadata) => {
            if !metadata.file_type().is_dir() {
                return Err(Failure::Config);
            }
            profile_workflows
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let fallback = root.join("workflows");
            match fs::symlink_metadata(&fallback) {
                Ok(metadata) if metadata.file_type().is_dir() => fallback,
                Ok(_) => return Err(Failure::Config),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Vec::new());
                }
                Err(_) => return Err(Failure::Config),
            }
        }
        Err(_) => return Err(Failure::Config),
    };
    let directory = fs::canonicalize(&directory).map_err(|_| Failure::Config)?;
    if !directory.is_dir() || !directory.starts_with(root) {
        return Err(Failure::Config);
    }
    let mut workflows = Vec::new();
    let mut total = 0u64;
    let mut entries: Vec<_> = fs::read_dir(&directory)
        .map_err(|_| Failure::Config)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| Failure::Config)?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            return Err(Failure::Config);
        };
        if !name.ends_with(".json") {
            continue;
        }
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.chars().any(char::is_control)
        {
            return Err(Failure::Config);
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|_| Failure::Config)?;
        if !metadata.file_type().is_file() {
            continue;
        }
        let canonical = fs::canonicalize(&path).map_err(|_| Failure::Config)?;
        if !canonical.starts_with(&directory) || !canonical.starts_with(root) {
            return Err(Failure::Config);
        }
        if metadata.len() > MAX_WORKFLOW_BYTES {
            return Err(Failure::Config);
        }
        total = total.checked_add(metadata.len()).ok_or(Failure::Config)?;
        if total > MAX_WORKFLOWS_TOTAL {
            return Err(Failure::Config);
        }
        let bytes = fs::read(&canonical).map_err(|_| Failure::Config)?;
        workflows.push(Workflow {
            name: name.to_owned(),
            bytes,
        });
    }
    Ok(workflows)
}

fn shell_quote(value: &str) -> Result<String, Failure> {
    if value.chars().any(char::is_control) {
        return Err(Failure::Config);
    }
    Ok(format!("'{}'", value.replace('\'', "'\\''")))
}

fn push_assignment(script: &mut String, name: &str, value: &str) -> Result<(), Failure> {
    let quoted = shell_quote(value)?;
    script.push_str(&format!("{name}={quoted}\n"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Failure;

    fn base_config(models: &str, workflows: &str, nodes: &str) -> BTreeMap<String, String> {
        BTreeMap::from([
            ("COMFYUI_PORT".to_owned(), "8188".to_owned()),
            ("COMFYUI_WAIT_TIMEOUT_S".to_owned(), "30".to_owned()),
            ("COMFYUI_MODELS_DIR".to_owned(), models.to_owned()),
            ("COMFYUI_WORKFLOWS_DIR".to_owned(), workflows.to_owned()),
            (
                "COMFYUI_OUTPUT_DIR".to_owned(),
                "/workspace/ComfyUI/output".to_owned(),
            ),
            (
                "COMFYUI_OUTPUT_TMP_DIR".to_owned(),
                "/root/comfy-output".to_owned(),
            ),
            (
                "COMFYUI_CUSTOM_NODES_DIR".to_owned(),
                "/workspace/ComfyUI/custom_nodes".to_owned(),
            ),
            ("CUSTOM_NODES".to_owned(), nodes.to_owned()),
            ("MODELS_MANIFEST".to_owned(), "models.txt".to_owned()),
            (
                "MODELS_CLEANUP".to_owned(),
                "legacy/should-not-delete.safetensors".to_owned(),
            ),
            ("HF_TOKEN".to_owned(), "hf_do_not_embed".to_owned()),
            (
                "CIVITAI_TOKEN".to_owned(),
                "civitai_do_not_embed".to_owned(),
            ),
            ("VLLM_API_KEY".to_owned(), "api_do_not_embed".to_owned()),
        ])
    }

    fn write_profile(root: &Path, models: &str, workflows: &[(&str, &str)]) -> PathBuf {
        let profile = root.join("conf/demo");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("models.txt"), models).unwrap();
        if !workflows.is_empty() {
            let dir = profile.join("workflows");
            fs::create_dir_all(&dir).unwrap();
            for (name, body) in workflows {
                fs::write(dir.join(name), body).unwrap();
            }
        }
        profile
    }

    #[test]
    fn generates_quoted_provisioning_script_with_models_nodes_workflows_and_startup() {
        let temp = tempfile::tempdir().unwrap();
        let workflow = "{\"nodes\":[1],\"value\":\"$(touch /tmp/should-not-run)\"}\n";
        let profile = write_profile(
            temp.path(),
            concat!(
                "# comment\r\n",
                "\r\n",
                "diffusion_models/model.safetensors  https://example.test/model.safetensors?x=1&y=2\r\n",
                "vae/vae.safetensors  https://example.test/vae.safetensors\r\n",
            ),
            &[("alpha.json", workflow)],
        );
        let config = base_config(
            "/workspace/ComfyUI/models",
            "/workspace/ComfyUI/user/default/workflows",
            "https://github.com/example/Node.git https://github.com/example/Other",
        );
        let script = setup(temp.path(), &profile, &config).unwrap();

        assert!(script.contains("set -euo pipefail"));
        assert!(script.contains("COMFYUI_MODELS_DIR='/workspace/ComfyUI/models'"));
        assert!(script.contains("COMFYUI_PORT='8188'"));
        assert!(script.contains("COMFYUI_WAIT_TIMEOUT_S='30'"));
        assert!(script.contains(
            "download_model 'diffusion_models/model.safetensors' 'https://example.test/model.safetensors?x=1&y=2'"
        ));
        assert!(script.contains("install_node 'https://github.com/example/Node.git' 'Node'"));
        assert!(script.contains("install_node 'https://github.com/example/Other' 'Other'"));
        assert!(script.contains("git clone --depth 1 --quiet --"));
        assert!(script.contains("git -C \"$remote\" pull --ff-only --quiet"));
        assert!(script.contains("if [ -e \"$target\" ] || [ -L \"$target\" ]; then"));
        assert!(script.contains("existing file not overwritten"));
        assert!(script.contains("base64 -d > \"$tmp\" <<'__RUNPOD_WORKFLOW_0__'"));
        assert!(script.contains(&STANDARD.encode(workflow.as_bytes())));
        assert!(script.contains(
            "setsid nohup \"$python\" main.py --listen 0.0.0.0 --port \"$COMFYUI_PORT\""
        ));
        assert!(script.contains("comfyui_ready"));
        assert!(script.contains("wait_comfyui"));
        assert!(script.contains("ln -sfn -- \"$COMFYUI_OUTPUT_TMP_DIR\" \"$COMFYUI_OUTPUT_DIR\""));
        assert!(
            script
                .contains("if [ \"$MODEL_FAILURES\" -ne 0 ] || [ \"$NODE_FAILURES\" -ne 0 ]; then")
        );
        assert!(script.contains("exit 1"));

        // No secrets and no automatic data deletion are embedded.
        assert!(!script.contains("hf_do_not_embed"));
        assert!(!script.contains("civitai_do_not_embed"));
        assert!(!script.contains("api_do_not_embed"));
        assert!(!script.contains("legacy/should-not-delete.safetensors"));
        assert!(!script.contains("MODELS_CLEANUP"));
        assert!(!script.contains("rm -rf"));
        assert!(!script.contains("rm -f"));
        assert!(!script.contains("rmdir"));
        // Workflow content is base64-encoded, never raw shell text.
        assert!(!script.contains("touch /tmp/should-not-run"));
        assert!(script.ends_with('\n'));
    }

    #[test]
    fn strictly_quotes_config_data_and_never_executes_it() {
        let temp = tempfile::tempdir().unwrap();
        let profile = write_profile(temp.path(), "", &[]);
        let tricky_dir = "/workspace/Comfy's $(touch /tmp/nope); models";
        let mut config = base_config(tricky_dir, "/workspace/workflows", "");
        config.remove("MODELS_MANIFEST");
        config.insert(
            "CUSTOM_NODES".to_owned(),
            "https://example.test/repo.git;touch?x=1".to_owned(),
        );
        let script = setup(temp.path(), &profile, &config).unwrap();
        assert!(
            script
                .contains("COMFYUI_MODELS_DIR='/workspace/Comfy'\\''s $(touch /tmp/nope); models'")
        );
        assert!(script.contains(
            "install_node 'https://example.test/repo.git;touch?x=1' 'repo.git;touch?x=1'"
        ));
        assert!(!temp.path().join("nope").exists());
    }

    #[test]
    fn fallback_workflows_and_empty_configuration_are_supported() {
        let temp = tempfile::tempdir().unwrap();
        let profile = write_profile(temp.path(), "", &[]);
        let fallback = temp.path().join("workflows");
        fs::create_dir_all(&fallback).unwrap();
        fs::write(fallback.join("fallback.json"), "{\"fallback\":true}").unwrap();
        fs::write(fallback.join("ignore.txt"), "ignored").unwrap();
        let mut config = base_config(
            "/workspace/ComfyUI/models",
            "/workspace/ComfyUI/workflows",
            "",
        );
        config.remove("MODELS_MANIFEST");
        config.remove("COMFYUI_OUTPUT_TMP_DIR");
        let script = setup(temp.path(), &profile, &config).unwrap();
        assert!(script.contains(&STANDARD.encode(b"{\"fallback\":true}")));
        assert!(script.contains("# No models manifest entries."));
        assert!(script.contains("# No custom nodes configured."));
        assert!(!script.contains("fallback.txt"));
        assert!(!script.contains("ignored"));
        assert!(script.contains("COMFYUI_OUTPUT_TMP_DIR=''"));
        assert!(script.contains("if [ -n \"$COMFYUI_OUTPUT_TMP_DIR\" ]; then"));
    }

    #[test]
    fn rejects_malformed_configuration_and_manifests() {
        let temp = tempfile::tempdir().unwrap();
        let profile = write_profile(
            temp.path(),
            "model.safetensors  https://example.test/model.safetensors\n",
            &[],
        );
        let good = base_config("/workspace/models", "/workspace/workflows", "");

        let mut invalid_port = good.clone();
        invalid_port.insert("COMFYUI_PORT".to_owned(), "0".to_owned());
        assert!(matches!(
            setup(temp.path(), &profile, &invalid_port),
            Err(Failure::Config)
        ));

        let mut invalid_port_text = good.clone();
        invalid_port_text.insert("COMFYUI_PORT".to_owned(), "abc".to_owned());
        assert!(matches!(
            setup(temp.path(), &profile, &invalid_port_text),
            Err(Failure::Config)
        ));

        let mut invalid_wait = good.clone();
        invalid_wait.insert("COMFYUI_WAIT_TIMEOUT_S".to_owned(), "0".to_owned());
        assert!(matches!(
            setup(temp.path(), &profile, &invalid_wait),
            Err(Failure::Config)
        ));

        let mut newline_path = good.clone();
        newline_path.insert(
            "COMFYUI_MODELS_DIR".to_owned(),
            "/workspace/models\nrm -rf /".to_owned(),
        );
        assert!(matches!(
            setup(temp.path(), &profile, &newline_path),
            Err(Failure::Config)
        ));

        for bad_node in [
            "ssh://example.test/repo.git",
            "http://example.test/repo.git",
        ] {
            let mut bad_node_config = good.clone();
            bad_node_config.insert("CUSTOM_NODES".to_owned(), bad_node.to_owned());
            assert!(matches!(
                setup(temp.path(), &profile, &bad_node_config),
                Err(Failure::Config)
            ));
        }

        let mut credentials = good.clone();
        credentials.insert("MODELS_MANIFEST".to_owned(), "missing.txt".to_owned());
        assert!(matches!(
            setup(temp.path(), &profile, &credentials),
            Err(Failure::Config)
        ));

        for bad_manifest in [
            "model.safetensors\n",
            "model.safetensors https://example.test/m extra\n",
            "../escape.safetensors https://example.test/m\n",
            "/absolute.safetensors https://example.test/m\n",
            "model.safetensors file:///etc/passwd\n",
            "model.safetensors http://example.test/m\n",
            "model.safetensors https://user:pass@example.test/m\n",
        ] {
            fs::write(profile.join("models.txt"), bad_manifest).unwrap();
            assert!(
                matches!(setup(temp.path(), &profile, &good), Err(Failure::Config)),
                "manifest should be rejected: {bad_manifest:?}"
            );
        }

        fs::write(profile.join("models.txt"), "").unwrap();
        let mut bad_timeout = good.clone();
        bad_timeout.insert("COMFYUI_WAIT_TIMEOUT_S".to_owned(), "999999".to_owned());
        assert!(matches!(
            setup(temp.path(), &profile, &bad_timeout),
            Err(Failure::Config)
        ));

        let outside = tempfile::tempdir().unwrap();
        let outside_manifest = outside.path().join("models.txt");
        fs::write(
            &outside_manifest,
            "model.safetensors https://example.test/m\n",
        )
        .unwrap();
        let mut outside_manifest_config = good.clone();
        outside_manifest_config.insert(
            "MODELS_MANIFEST".to_owned(),
            outside_manifest.to_string_lossy().into_owned(),
        );
        assert!(matches!(
            setup(temp.path(), &profile, &outside_manifest_config),
            Err(Failure::Config)
        ));

        let outside_profile = outside.path().join("profile");
        fs::create_dir_all(&outside_profile).unwrap();
        fs::write(outside_profile.join("models.txt"), "").unwrap();
        assert!(matches!(
            setup(temp.path(), &outside_profile, &good),
            Err(Failure::Config)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_workflow_directories_symlinked_outside_root() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("leak.json"), "{\"outside\":true}").unwrap();
        let profile = write_profile_temp_only(temp.path());
        symlink(outside.path(), profile.join("workflows")).unwrap();
        let config = base_config("/workspace/models", "/workspace/workflows", "");
        assert!(matches!(
            setup(temp.path(), &profile, &config),
            Err(Failure::Config)
        ));
    }

    fn write_profile_temp_only(root: &Path) -> PathBuf {
        let profile = root.join("conf/demo");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("models.txt"), "").unwrap();
        profile
    }

    #[test]
    fn generates_script_from_inline_profile_fixture() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("conf/demo");
        fs::create_dir_all(profile.join("workflows")).unwrap();
        fs::write(
            profile.join("config.env"),
            concat!(
                "COMFYUI_PORT=8188\n",
                "COMFYUI_WAIT_TIMEOUT_S=120\n",
                "COMFYUI_MODELS_DIR=\"/workspace/runpod-slim/ComfyUI/models\"\n",
                "COMFYUI_WORKFLOWS_DIR=\"/workspace/runpod-slim/ComfyUI/user/default/workflows\"\n",
                "COMFYUI_OUTPUT_DIR=\"/workspace/runpod-slim/ComfyUI/output\"\n",
                "COMFYUI_OUTPUT_TMP_DIR=\"/root/comfy-output\"\n",
                "COMFYUI_CUSTOM_NODES_DIR=\"/workspace/runpod-slim/ComfyUI/custom_nodes\"\n",
                "MODELS_MANIFEST=\"models.txt\"\n",
                "CUSTOM_NODES=\"https://github.com/example/node.git\"\n",
                "HF_TOKEN=not-for-script\n",
            ),
        )
        .unwrap();
        fs::write(
            profile.join("models.txt"),
            "vae/vae.safetensors https://example.test/vae.safetensors\n",
        )
        .unwrap();
        fs::write(profile.join("workflows/example.json"), "{\"example\":true}").unwrap();
        let config = crate::config::load(&profile.join("config.env")).unwrap();
        let script = setup(temp.path(), &profile, &config).unwrap();
        assert!(script.contains("COMFYUI_WAIT_TIMEOUT_S='120'"));
        assert!(script.contains("COMFYUI_OUTPUT_TMP_DIR='/root/comfy-output'"));
        assert!(script.contains(
            "download_model 'vae/vae.safetensors' 'https://example.test/vae.safetensors'"
        ));
        assert!(script.contains(&STANDARD.encode(b"{\"example\":true}")));
        assert!(script.contains("example.json"));
        assert!(script.contains("install_node 'https://github.com/example/node.git' 'node'"));
        assert!(!script.contains("not-for-script"));
    }
}
