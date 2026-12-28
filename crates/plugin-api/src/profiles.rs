//! Offline, read-only profile discovery for the built-in LLM and ComfyUI projects.
//!
//! Configuration files are parsed as plain data. Values are never interpreted by a
//! shell, and only the small set of metadata fields needed for a [`Profile`] is kept.

use crate::{Kind, Profile};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

const ROOT_PROFILE_ID: &str = "@root";
const MAX_PROFILE_ID_LEN: usize = 64;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_ACTIVE_BYTES: u64 = 4096;

/// Discover profiles below a project root.
///
/// Both kinds read `conf/<id>/config.env` for safe directory names in sorted
/// order. LLM projects additionally include the root `config.env` as `@root`.
/// Symlinked directories and files are ignored.
pub fn discover(root: &Path, kind: Kind) -> io::Result<Vec<Profile>> {
    match fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }

    let mut profiles = discover_conf_profiles(root)?;
    if kind == Kind::Llm {
        let config = root.join("config.env");
        if let Some(text) = read_regular_text(&config, MAX_CONFIG_BYTES)? {
            let values = parse_config(&text);
            profiles.push(build_profile(ROOT_PROFILE_ID.to_owned(), &values));
        }
    }
    Ok(profiles)
}

/// Detect the plugin kind of a project root from its profile configuration.
///
/// Every `conf/<id>/config.env` and the root `config.env` is classified by its
/// engine: ComfyUI keys mean [`Kind::Comfyui`], any LLM engine means
/// [`Kind::Llm`]. Profiles without a known engine are skipped. Returns `None`
/// when nothing is classifiable and an `InvalidData` error when both kinds are
/// mixed in one root.
pub fn detect_kind(root: &Path) -> io::Result<Option<Kind>> {
    // `Kind::Llm` is the superset: it also reads the root `config.env`.
    let profiles = discover(root, Kind::Llm)?;
    let mut found = None;
    for profile in &profiles {
        let Some(kind) = kind_of_engine(&profile.engine) else {
            continue;
        };
        match found {
            None => found = Some(kind),
            Some(other) if other != kind => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("LLM and ComfyUI profiles are mixed in {}", root.display()),
                ));
            }
            Some(_) => {}
        }
    }
    Ok(found)
}

fn kind_of_engine(engine: &str) -> Option<Kind> {
    match engine {
        "ComfyUI" => Some(Kind::Comfyui),
        "unbekannt" => None,
        _ => Some(Kind::Llm),
    }
}

/// Return the profile ID selected by the project's `.active-conf`, if it matches
/// one of the discovered profiles.
pub fn active(root: &Path, profiles: &[Profile]) -> Option<String> {
    if profiles.is_empty() {
        return None;
    }
    let text = read_regular_text(&root.join(".active-conf"), MAX_ACTIVE_BYTES).ok()??;
    let active = text.trim().trim_start_matches('\u{feff}').trim();
    if active.is_empty() {
        return None;
    }
    match_active(root, active, profiles)
}

fn discover_conf_profiles(root: &Path) -> io::Result<Vec<Profile>> {
    let conf = root.join("conf");
    let metadata = match fs::symlink_metadata(&conf) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_dir() {
        return Ok(Vec::new());
    }

    let read_dir = match fs::read_dir(&conf) {
        Ok(read_dir) => read_dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };

    let mut directories: Vec<(String, PathBuf)> = Vec::new();
    for entry in read_dir {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !valid_profile_id(&name) {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !file_type.is_dir() {
            continue;
        }
        directories.push((name, entry.path()));
    }
    directories.sort_by(|left, right| left.0.cmp(&right.0));

    let mut profiles = Vec::with_capacity(directories.len());
    for (id, directory) in directories {
        let config = directory.join("config.env");
        if let Some(text) = read_regular_text(&config, MAX_CONFIG_BYTES)? {
            let values = parse_config(&text);
            profiles.push(build_profile(id, &values));
        }
    }
    Ok(profiles)
}

fn read_regular_text(path: &Path, limit: u64) -> io::Result<Option<String>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.file_type().is_file() {
        return Ok(None);
    }
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn valid_profile_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PROFILE_ID_LEN {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[derive(Default)]
struct ConfigValues {
    strata_port: Option<String>,
    llamacpp_port: Option<String>,
    vllm_port: Option<String>,
    ollama_pull_models: Option<String>,
    comfyui_port: Option<String>,
    has_vllm_key: bool,
    has_comfyui_key: bool,
    pod_name: Option<String>,
    gpu_id: Option<String>,
    volume_name: Option<String>,
    data_center_id: Option<String>,
}

fn parse_config(text: &str) -> ConfigValues {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut values = ConfigValues::default();
    for line in text.lines() {
        let Some((key, raw_value)) = split_assignment(line) else {
            continue;
        };
        if key.starts_with("VLLM_") {
            values.has_vllm_key = true;
        }
        if key.starts_with("COMFYUI_") {
            values.has_comfyui_key = true;
        }
        match key {
            "STRATA_PORT" => values.strata_port = Some(strip_config_value(raw_value)),
            "LLAMACPP_PORT" => values.llamacpp_port = Some(strip_config_value(raw_value)),
            "VLLM_PORT" => values.vllm_port = Some(strip_config_value(raw_value)),
            "OLLAMA_PULL_MODELS" => {
                values.ollama_pull_models = Some(strip_config_value(raw_value));
            }
            "COMFYUI_PORT" => values.comfyui_port = Some(strip_config_value(raw_value)),
            "POD_NAME" => values.pod_name = Some(strip_config_value(raw_value)),
            "GPU_ID" => values.gpu_id = Some(strip_config_value(raw_value)),
            "VOLUME_NAME" => values.volume_name = Some(strip_config_value(raw_value)),
            "DATA_CENTER_ID" => values.data_center_id = Some(strip_config_value(raw_value)),
            _ => {}
        }
    }
    values
}

fn split_assignment(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let assignment = match trimmed.strip_prefix("export") {
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => trimmed,
    };
    let (key, value) = assignment.split_once('=')?;
    if !valid_key(key) {
        return None;
    }
    Some((key, value))
}

fn valid_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn strip_config_value(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let Some(first) = raw.chars().next() else {
        return String::new();
    };
    if first == '"' || first == '\'' {
        let rest = &raw[first.len_utf8()..];
        return match rest.find(first) {
            Some(end) => rest[..end].to_owned(),
            None => rest.to_owned(),
        };
    }
    let mut characters = raw.char_indices().peekable();
    while let Some((index, character)) = characters.next() {
        if character.is_whitespace() && characters.peek().is_some_and(|(_, next)| *next == '#') {
            return raw[..index].trim().to_owned();
        }
    }
    raw.to_owned()
}

fn build_profile(id: String, values: &ConfigValues) -> Profile {
    Profile {
        id,
        engine: detect_engine(values).to_owned(),
        pod_name: non_empty(values.pod_name.as_deref()),
        volume_name: non_empty(values.volume_name.as_deref()),
        gpu: non_empty(values.gpu_id.as_deref()),
        location: non_empty(values.data_center_id.as_deref()),
    }
}

fn detect_engine(values: &ConfigValues) -> &'static str {
    if is_set(values.strata_port.as_deref()) {
        "Strata"
    } else if is_set(values.llamacpp_port.as_deref()) {
        "llama.cpp"
    } else if is_set(values.vllm_port.as_deref()) || values.has_vllm_key {
        "vLLM"
    } else if is_set(values.ollama_pull_models.as_deref()) {
        "Ollama"
    } else if is_set(values.comfyui_port.as_deref()) || values.has_comfyui_key {
        "ComfyUI"
    } else {
        "unbekannt"
    }
}

fn is_set(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.filter(|value| !value.is_empty()).map(str::to_owned)
}

fn match_active(root: &Path, active: &str, profiles: &[Profile]) -> Option<String> {
    let find = |id: &str| {
        profiles
            .iter()
            .find(|profile| profile.id == id)
            .map(|profile| profile.id.clone())
    };

    if let Some(id) = find(active) {
        return Some(id);
    }

    let normalized = active.replace('\\', "/");
    let relative = normalized.trim_start_matches("./");
    let active_path = Path::new(active);
    for profile in profiles {
        let relative_path = if profile.id == ROOT_PROFILE_ID {
            PathBuf::from("config.env")
        } else {
            Path::new("conf").join(&profile.id).join("config.env")
        };
        if active_path == relative_path || active_path == root.join(&relative_path) {
            return Some(profile.id.clone());
        }
    }

    let parts: Vec<&str> = relative
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.last() != Some(&"config.env") {
        return None;
    }
    if parts.len() == 1 {
        return find(ROOT_PROFILE_ID);
    }
    if parts.len() >= 3 && parts[parts.len() - 3] == "conf" {
        let id = parts[parts.len() - 2];
        return if valid_profile_id(id) { find(id) } else { None };
    }
    let parent = parts[parts.len() - 2];
    if root.file_name().and_then(|name| name.to_str()) == Some(parent)
        && let Some(found) = find(ROOT_PROFILE_ID)
    {
        return Some(found);
    }
    if valid_profile_id(parent) {
        find(parent)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn ids(profiles: &[Profile]) -> Vec<&str> {
        profiles.iter().map(|profile| profile.id.as_str()).collect()
    }

    fn by_id<'a>(profiles: &'a [Profile], id: &str) -> &'a Profile {
        profiles
            .iter()
            .find(|profile| profile.id == id)
            .unwrap_or_else(|| panic!("missing profile {id}"))
    }

    #[test]
    fn discovers_sorted_conf_profiles_and_llm_root() {
        let root = tempdir().unwrap();
        write(
            &root.path().join("conf/zeta/config.env"),
            concat!(
                "POD_NAME=\"zeta pod\"\r\n",
                "GPU_ID='NVIDIA GeForce RTX 4090'\r\n",
                "VOLUME_NAME=zeta-volume\r\n",
                "DATA_CENTER_ID=EU-RO-1\r\n",
                "COMFYUI_PORT=8188\r\n",
            ),
        );
        write(
            &root.path().join("conf/alpha/config.env"),
            "export VLLM_PORT=8000 # comment\r\nPOD_NAME=alpha-pod\n",
        );
        write(
            &root.path().join("conf/missing-dir/readme.txt"),
            "not a profile",
        );
        write(
            &root.path().join("conf/.hidden/config.env"),
            "VLLM_PORT=8000\n",
        );
        write(
            &root.path().join("conf/space name/config.env"),
            "VLLM_PORT=8000\n",
        );
        write(
            &root.path().join("conf/umlaut-ä/config.env"),
            "VLLM_PORT=8000\n",
        );
        write(
            &root.path().join("conf/-dash/config.env"),
            "VLLM_PORT=8000\n",
        );
        write(&root.path().join("conf/not-a-dir"), "VLLM_PORT=8000\n");
        write(
            &root.path().join("config.env"),
            concat!(
                "STRATA_PORT=9000\n",
                "POD_NAME=root-pod\n",
                "GPU_ID=RTX 5090\n",
                "VOLUME_NAME=root-volume\n",
                "DATA_CENTER_ID=US-KS-2\n",
            ),
        );

        let profiles = discover(root.path(), Kind::Llm).unwrap();
        assert_eq!(ids(&profiles), ["alpha", "zeta", "@root"]);

        let alpha = by_id(&profiles, "alpha");
        assert_eq!(alpha.engine, "vLLM");
        assert_eq!(alpha.pod_name.as_deref(), Some("alpha-pod"));
        assert_eq!(alpha.volume_name, None);
        assert_eq!(alpha.gpu, None);
        assert_eq!(alpha.location, None);

        let zeta = by_id(&profiles, "zeta");
        assert_eq!(zeta.engine, "ComfyUI");
        assert_eq!(zeta.pod_name.as_deref(), Some("zeta pod"));
        assert_eq!(zeta.gpu.as_deref(), Some("NVIDIA GeForce RTX 4090"));
        assert_eq!(zeta.volume_name.as_deref(), Some("zeta-volume"));
        assert_eq!(zeta.location.as_deref(), Some("EU-RO-1"));

        let root_profile = by_id(&profiles, "@root");
        assert_eq!(root_profile.engine, "Strata");
        assert_eq!(root_profile.pod_name.as_deref(), Some("root-pod"));
        assert_eq!(root_profile.gpu.as_deref(), Some("RTX 5090"));
        assert_eq!(root_profile.volume_name.as_deref(), Some("root-volume"));
        assert_eq!(root_profile.location.as_deref(), Some("US-KS-2"));

        let comfy = discover(root.path(), Kind::Comfyui).unwrap();
        assert_eq!(ids(&comfy), ["alpha", "zeta"]);
    }

    #[test]
    fn engine_detection_precedence_and_unknown_fallback() {
        let root = tempdir().unwrap();
        let cases = [
            (
                "strata",
                "STRATA_PORT=1\nLLAMACPP_PORT=1\nVLLM_PORT=1\n",
                "Strata",
            ),
            (
                "llama",
                "LLAMACPP_PORT=1\nVLLM_PORT=1\nOLLAMA_PULL_MODELS=x\n",
                "llama.cpp",
            ),
            ("vllm-port", "VLLM_PORT=8000\n", "vLLM"),
            ("vllm-prefix", "VLLM_API_KEY=secret-value\n", "vLLM"),
            (
                "vllm-empty-port-prefix",
                "VLLM_PORT=\nVLLM_SOMETHING=\n",
                "vLLM",
            ),
            (
                "ollama",
                "OLLAMA_PULL_MODELS=qwen\nCOMFYUI_PORT=1\n",
                "Ollama",
            ),
            ("comfy-port", "COMFYUI_PORT=8188\n", "ComfyUI"),
            ("comfy-prefix", "COMFYUI_BATCH=1\n", "ComfyUI"),
            (
                "unknown",
                "POD_NAME=only-meta\nNOT_AN_ENGINE=1\n",
                "unbekannt",
            ),
            ("empty", "", "unbekannt"),
        ];
        for (id, body, _) in cases {
            write(&root.path().join("conf").join(id).join("config.env"), body);
        }

        let profiles = discover(root.path(), Kind::Llm).unwrap();
        for (id, _, expected_engine) in cases {
            assert_eq!(by_id(&profiles, id).engine, expected_engine, "profile {id}");
        }
        for profile in &profiles {
            assert_eq!(
                profile.pod_name.as_deref().is_some(),
                profile.id == "unknown"
            );
        }
    }

    #[test]
    fn parses_values_without_shell_execution_and_only_keeps_safe_metadata() {
        let root = tempdir().unwrap();
        write(
            &root.path().join("conf/demo/config.env"),
            concat!(
                "# comment line\n",
                "  export  POD_NAME = ignored\n",
                "POD_NAME=\"quoted # not comment\" # trailing comment\n",
                "GPU_ID='single quoted' # comment\n",
                "VOLUME_NAME=unquoted#hash\n",
                "DATA_CENTER_ID=with space before # comment\n",
                "LLAMACPP_PORT=\"8000\"\n",
                "OPENAI_API_KEY=donotretain1\n",
                "VLLM_TOKEN=donotretain2\n",
                "WEIRD_KEY=value=with=equals\n",
                "MALFORMED LINE\n",
                "9INVALID=value\n",
            ),
        );

        let profiles = discover(root.path(), Kind::Llm).unwrap();
        assert_eq!(ids(&profiles), ["demo"]);
        let profile = by_id(&profiles, "demo");
        assert_eq!(profile.engine, "llama.cpp");
        assert_eq!(profile.pod_name.as_deref(), Some("quoted # not comment"));
        assert_eq!(profile.gpu.as_deref(), Some("single quoted"));
        assert_eq!(profile.volume_name.as_deref(), Some("unquoted#hash"));
        assert_eq!(profile.location.as_deref(), Some("with space before"));
        let debug = format!("{profile:?}");
        assert!(!debug.contains("donotretain1"));
        assert!(!debug.contains("donotretain2"));
    }

    #[test]
    fn value_parsing_edge_cases() {
        let root = tempdir().unwrap();
        write(
            &root.path().join("conf/edges/config.env"),
            concat!(
                "\u{feff}VLLM_PORT=\n",
                "VLLM_OTHER=1\r\n",
                "POD_NAME=\"unterminated\r\n",
                "GPU_ID=''\r\n",
                "VOLUME_NAME=  spaced value  \r\n",
                "DATA_CENTER_ID=\"  interior  \"\r\n",
                "COMFYUI_EXTRA=\r\n",
                "POD_NAME=same-line\n",
            ),
        );
        let profiles = discover(root.path(), Kind::Llm).unwrap();
        let profile = by_id(&profiles, "edges");
        assert_eq!(profile.engine, "vLLM");
        assert_eq!(profile.pod_name.as_deref(), Some("same-line"));
        assert_eq!(profile.gpu, None);
        assert_eq!(profile.volume_name.as_deref(), Some("spaced value"));
        assert_eq!(profile.location.as_deref(), Some("  interior  "));
    }

    #[test]
    fn later_value_overrides_earlier_value() {
        let root = tempdir().unwrap();
        write(
            &root.path().join("conf/override/config.env"),
            concat!(
                "STRATA_PORT=1\n",
                "STRATA_PORT=\n",
                "LLAMACPP_PORT=1\n",
                "POD_NAME=old\n",
                "POD_NAME=new\n",
            ),
        );
        let profiles = discover(root.path(), Kind::Llm).unwrap();
        let profile = by_id(&profiles, "override");
        assert_eq!(profile.engine, "llama.cpp");
        assert_eq!(profile.pod_name.as_deref(), Some("new"));
    }

    #[test]
    fn profile_ids_are_strict_and_never_paths() {
        let root = tempdir().unwrap();
        let max_len = "a".repeat(64);
        let too_long = "b".repeat(65);
        for name in [
            "A",
            "a.b_c-1",
            "9start",
            max_len.as_str(),
            too_long.as_str(),
            "a b",
            ".hidden",
            "_leading",
            "@root",
            "semi;colon",
        ] {
            write(
                &root.path().join("conf").join(name).join("config.env"),
                "VLLM_PORT=1\n",
            );
        }
        write(&root.path().join("config.env"), "VLLM_PORT=1\n");

        let profiles = discover(root.path(), Kind::Llm).unwrap();
        assert_eq!(
            ids(&profiles),
            ["9start", "A", "a.b_c-1", max_len.as_str(), "@root"]
        );
        assert!(profiles.iter().all(|profile| !profile.id.contains('/')));
        assert!(profiles.iter().all(|profile| !profile.id.contains('\\')));
    }

    #[test]
    fn root_profile_is_llm_only() {
        let root = tempdir().unwrap();
        write(&root.path().join("config.env"), "VLLM_PORT=1\n");
        assert_eq!(ids(&discover(root.path(), Kind::Llm).unwrap()), ["@root"]);
        assert!(discover(root.path(), Kind::Comfyui).unwrap().is_empty());
    }

    #[test]
    fn detects_kind_from_profile_engines() {
        let llm = tempdir().unwrap();
        write(&llm.path().join("conf/a/config.env"), "VLLM_PORT=1\n");
        write(&llm.path().join("conf/b/config.env"), "STRATA_PORT=1\n");
        write(&llm.path().join("config.env"), "LLAMACPP_PORT=1\n");
        assert_eq!(detect_kind(llm.path()).unwrap(), Some(Kind::Llm));

        let comfy = tempdir().unwrap();
        write(
            &comfy.path().join("conf/4090/config.env"),
            "COMFYUI_PORT=8188\n",
        );
        write(&comfy.path().join("conf/odd/config.env"), "POD_NAME=x\n");
        assert_eq!(detect_kind(comfy.path()).unwrap(), Some(Kind::Comfyui));

        let unknown = tempdir().unwrap();
        write(&unknown.path().join("conf/odd/config.env"), "POD_NAME=x\n");
        assert_eq!(detect_kind(unknown.path()).unwrap(), None);
        assert_eq!(detect_kind(&unknown.path().join("missing")).unwrap(), None);

        let mixed = tempdir().unwrap();
        write(&mixed.path().join("conf/a/config.env"), "VLLM_PORT=1\n");
        write(&mixed.path().join("conf/b/config.env"), "COMFYUI_PORT=1\n");
        let error = detect_kind(mixed.path()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn missing_or_non_directory_root_is_empty() {
        let temp = tempdir().unwrap();
        let missing = temp.path().join("does-not-exist");
        assert!(discover(&missing, Kind::Llm).unwrap().is_empty());
        assert!(discover(&missing, Kind::Comfyui).unwrap().is_empty());

        let file = temp.path().join("plain-file");
        fs::write(&file, "x").unwrap();
        assert!(discover(&file, Kind::Llm).unwrap().is_empty());
        assert!(discover(&file, Kind::Comfyui).unwrap().is_empty());
    }

    #[test]
    fn conf_file_and_non_file_configs_are_ignored() {
        let root = tempdir().unwrap();
        write(&root.path().join("conf"), "not a directory");
        assert!(discover(root.path(), Kind::Llm).unwrap().is_empty());

        let root2 = tempdir().unwrap();
        fs::create_dir_all(root2.path().join("conf/dir-config/config.env")).unwrap();
        write(
            &root2.path().join("conf/good/config.env"),
            "llama_cpp=1\nLLAMACPP_PORT=2\n",
        );
        let profiles = discover(root2.path(), Kind::Llm).unwrap();
        assert_eq!(ids(&profiles), ["good"]);
    }

    #[test]
    fn handles_invalid_utf8_lossily() {
        let root = tempdir().unwrap();
        let dir = root.path().join("conf/lossy");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.env"), b"POD_NAME=pod-\xff\nVLLM_PORT=1\n").unwrap();
        let profiles = discover(root.path(), Kind::Llm).unwrap();
        let profile = by_id(&profiles, "lossy");
        assert_eq!(profile.engine, "vLLM");
        assert_eq!(profile.pod_name.as_deref(), Some("pod-\u{fffd}"));
    }

    #[test]
    fn active_matches_direct_id_and_path_forms() {
        let root = tempdir().unwrap();
        write(&root.path().join("conf/alpha/config.env"), "VLLM_PORT=1\n");
        write(&root.path().join("conf/beta/config.env"), "VLLM_PORT=1\n");
        write(&root.path().join("config.env"), "VLLM_PORT=1\n");
        let profiles = discover(root.path(), Kind::Llm).unwrap();

        write(&root.path().join(".active-conf"), "alpha\n");
        assert_eq!(active(root.path(), &profiles).as_deref(), Some("alpha"));

        write(&root.path().join(".active-conf"), "beta\r\n");
        assert_eq!(active(root.path(), &profiles).as_deref(), Some("beta"));

        write(
            &root.path().join(".active-conf"),
            "conf/alpha/config.env\r\n",
        );
        assert_eq!(active(root.path(), &profiles).as_deref(), Some("alpha"));

        write(&root.path().join(".active-conf"), "./conf/beta/config.env");
        assert_eq!(active(root.path(), &profiles).as_deref(), Some("beta"));

        let absolute = root.path().join("conf/alpha/config.env");
        fs::write(
            root.path().join(".active-conf"),
            absolute.to_string_lossy().as_bytes(),
        )
        .unwrap();
        assert_eq!(active(root.path(), &profiles).as_deref(), Some("alpha"));

        write(&root.path().join(".active-conf"), "config.env\r\n");
        assert_eq!(active(root.path(), &profiles).as_deref(), Some("@root"));

        let absolute_root = root.path().join("config.env");
        fs::write(
            root.path().join(".active-conf"),
            absolute_root.to_string_lossy().as_bytes(),
        )
        .unwrap();
        assert_eq!(active(root.path(), &profiles).as_deref(), Some("@root"));

        write(&root.path().join(".active-conf"), "@root\n");
        assert_eq!(active(root.path(), &profiles).as_deref(), Some("@root"));
    }

    #[test]
    fn active_missing_empty_unknown_or_no_profiles_returns_none() {
        let root = tempdir().unwrap();
        write(&root.path().join("conf/alpha/config.env"), "VLLM_PORT=1\n");
        let profiles = discover(root.path(), Kind::Llm).unwrap();

        assert_eq!(active(root.path(), &profiles), None);
        assert_eq!(active(root.path(), &[]), None);

        write(&root.path().join(".active-conf"), "  \r\n\t");
        assert_eq!(active(root.path(), &profiles), None);

        write(&root.path().join(".active-conf"), "does-not-exist\n");
        assert_eq!(active(root.path(), &profiles), None);

        write(
            &root.path().join(".active-conf"),
            "../alpha/conf/other/config.env\n",
        );
        assert_eq!(active(root.path(), &profiles), None);

        write(&root.path().join(".active-conf"), "/outside/config.env\n");
        assert_eq!(active(root.path(), &profiles), None);

        fs::remove_file(root.path().join(".active-conf")).unwrap();
        fs::create_dir_all(root.path().join(".active-conf")).unwrap();
        assert_eq!(active(root.path(), &profiles), None);
    }

    #[test]
    fn active_ignores_symlink_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let root = tempdir().unwrap();
            write(&root.path().join("conf/alpha/config.env"), "VLLM_PORT=1\n");
            let profiles = discover(root.path(), Kind::Llm).unwrap();

            let outside = tempdir().unwrap();
            let target = outside.path().join("active");
            write(&target, "alpha\n");
            symlink(&target, root.path().join(".active-conf")).unwrap();
            assert_eq!(active(root.path(), &profiles), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directories_and_configs_are_ignored() {
        use std::os::unix::fs::symlink;

        let outside = tempdir().unwrap();
        write(
            &outside.path().join("secret.env"),
            "VLLM_PORT=1\nPOD_NAME=outside\n",
        );
        write(
            &outside.path().join("dir/config.env"),
            "VLLM_PORT=1\nPOD_NAME=linked-dir\n",
        );

        let root = tempdir().unwrap();
        write(
            &root.path().join("conf/good/config.env"),
            "VLLM_PORT=1\nPOD_NAME=good\n",
        );
        symlink(
            outside.path().join("dir"),
            root.path().join("conf/linked-dir"),
        )
        .unwrap();
        symlink(
            outside.path().join("secret.env"),
            root.path().join("conf/good/linked.env"),
        )
        .unwrap();

        let root2 = tempdir().unwrap();
        write(&root2.path().join("conf/real/config.env"), "VLLM_PORT=1\n");
        symlink(
            outside.path().join("secret.env"),
            root2.path().join("conf/real/config.env.linked"),
        )
        .unwrap();

        let root3 = tempdir().unwrap();
        write(&root3.path().join("conf/real/config.env"), "VLLM_PORT=1\n");
        fs::remove_file(root3.path().join("conf/real/config.env")).unwrap();
        symlink(
            outside.path().join("secret.env"),
            root3.path().join("conf/real/config.env"),
        )
        .unwrap();
        let profiles3 = discover(root3.path(), Kind::Llm).unwrap();
        assert!(profiles3.is_empty());

        let root4 = tempdir().unwrap();
        write(&root4.path().join("config.env"), "VLLM_PORT=1\n");
        fs::remove_file(root4.path().join("config.env")).unwrap();
        symlink(
            outside.path().join("secret.env"),
            root4.path().join("config.env"),
        )
        .unwrap();
        assert!(discover(root4.path(), Kind::Llm).unwrap().is_empty());

        let root5 = tempdir().unwrap();
        symlink(outside.path().join("dir"), root5.path().join("conf")).unwrap();
        assert!(discover(root5.path(), Kind::Llm).unwrap().is_empty());

        let profiles = discover(root.path(), Kind::Llm).unwrap();
        assert_eq!(ids(&profiles), ["good"]);
        assert_eq!(by_id(&profiles, "good").pod_name.as_deref(), Some("good"));

        let profiles2 = discover(root2.path(), Kind::Llm).unwrap();
        assert_eq!(ids(&profiles2), ["real"]);
    }
}
