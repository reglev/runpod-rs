//! Best-effort publisher for the shared OpenCode model-status file.
//!
//! The schema intentionally matches `set_model_status` in `runpod-llm/lib.sh`:
//! `{state,message,engine,model,pod_id,updated_at}`. Only known engine labels,
//! validated short model labels, and a validated pod id are written; arbitrary
//! configuration values, URLs, ports, paths, and raw errors never enter the file.
use chrono::{SecondsFormat, Utc};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const MAX_LABEL: usize = 64;

const ENGINES: [(&str, &str); 4] = [
    ("STRATA", "Strata"),
    ("LLAMACPP", "llama.cpp"),
    ("VLLM", "vLLM"),
    ("OLLAMA", "Ollama"),
];

fn message(state: &str) -> Option<&'static str> {
    match state {
        "loading" => Some("Modell wird geladen …"),
        "ready" => Some("Modell ist bereit"),
        "stopping" => Some("Modell wird beendet …"),
        "off" => Some("Kein Modell aktiv"),
        "error" => Some("Modellstart fehlgeschlagen"),
        _ => None,
    }
}

fn engine(values: &BTreeMap<String, String>) -> Option<&'static str> {
    ENGINES.into_iter().find_map(|(prefix, label)| {
        values
            .contains_key(&format!("{prefix}_PORT"))
            .then_some(label)
    })
}

/// Accept only short, safe display/model identifiers. Display names use spaces,
/// dots, dashes, underscores, commas, plus signs, and parentheses; slashes,
/// colons, quotes, control characters, and unbounded strings are rejected so
/// paths, URLs, ports, and accidental secrets cannot pass through.
fn safe_label(value: &str) -> Option<&str> {
    let value = value.trim();
    if value.is_empty()
        || ["rpa_", "rps_", "hf_", "sk-"]
            .iter()
            .any(|prefix| value.contains(prefix))
        || value.len() > MAX_LABEL
        || !value.bytes().any(|b| b.is_ascii_alphanumeric())
        || !value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b' ' | b'.' | b'-' | b'_' | b'+' | b'(' | b')' | b',')
        })
    {
        return None;
    }
    Some(value)
}

fn model<'a>(values: &'a BTreeMap<String, String>, engine: &str) -> Option<&'a str> {
    let keys: &[&str] = match engine {
        "Strata" => &["STRATA_OPENCODE_MODEL_NAME"],
        "llama.cpp" => &["LLAMACPP_OPENCODE_MODEL_NAME"],
        "vLLM" => &["VLLM_OPENCODE_MODEL_NAME", "VLLM_SERVED_MODEL"],
        "Ollama" => &[
            "OLLAMA_QWEN_MODEL",
            "OLLAMA_WARMUP_MODEL",
            "OLLAMA_PULL_MODELS",
        ],
        _ => &[],
    };
    keys.iter()
        .find_map(|key| values.get(*key).and_then(|value| safe_label(value)))
}

fn safe_pod_id(pod_id: &str) -> Option<&str> {
    let pod_id = pod_id.trim();
    (!pod_id.is_empty()
        && pod_id.len() <= MAX_LABEL
        && pod_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    .then_some(pod_id)
}

fn status_path_in(base: &Path) -> PathBuf {
    base.join("runpod-llm").join("model-status.json")
}

fn status_path() -> Option<PathBuf> {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .map(|base| status_path_in(&base))
}

fn timestamp() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn document(
    values: &BTreeMap<String, String>,
    pod_id: &str,
    state: &str,
    updated_at: &str,
) -> Option<serde_json::Value> {
    let message = message(state)?;
    let engine = engine(values).unwrap_or("");
    let model = if engine.is_empty() {
        None
    } else {
        model(values, engine)
    };
    Some(serde_json::json!({
        "state": state,
        "message": message,
        "engine": engine,
        "model": model.unwrap_or(""),
        "pod_id": safe_pod_id(pod_id).unwrap_or(""),
        "updated_at": updated_at,
    }))
}

pub(super) fn publish(values: &BTreeMap<String, String>, pod_id: &str, state: &str) {
    let Some(document) = document(values, pod_id, state, &timestamp()) else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec(&document) else {
        return;
    };
    let Some(path) = status_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = crate::write_state(&path, &bytes);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    const NOW: &str = "2026-12-27T15:00:00Z";

    #[test]
    fn emits_schema_and_known_messages_for_every_state() {
        let config = values(&[
            ("VLLM_PORT", "8080"),
            (
                "VLLM_OPENCODE_MODEL_NAME",
                "Qwen3.8-Flash-Next (vLLM, NVFP4)",
            ),
        ]);
        let cases = [
            ("loading", "Modell wird geladen …"),
            ("ready", "Modell ist bereit"),
            ("stopping", "Modell wird beendet …"),
            ("off", "Kein Modell aktiv"),
            ("error", "Modellstart fehlgeschlagen"),
        ];
        for (state, expected) in cases {
            let doc = document(&config, "pod-123", state, NOW).unwrap();
            let object = doc.as_object().unwrap();
            let mut keys: Vec<_> = object.keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                [
                    "engine",
                    "message",
                    "model",
                    "pod_id",
                    "state",
                    "updated_at"
                ]
            );
            assert_eq!(doc["state"], state);
            assert_eq!(doc["message"], expected);
            assert_eq!(doc["engine"], "vLLM");
            assert_eq!(doc["model"], "Qwen3.8-Flash-Next (vLLM, NVFP4)");
            assert_eq!(doc["pod_id"], "pod-123");
            assert_eq!(doc["updated_at"], NOW);
        }
        for state in ["", "bogus", "READY", "error: secret"] {
            assert!(document(&config, "pod-123", state, NOW).is_none());
        }
    }

    #[test]
    fn maps_only_known_engine_markers_to_known_labels() {
        let cases = [
            ("STRATA", "Strata", "STRATA_OPENCODE_MODEL_NAME"),
            ("LLAMACPP", "llama.cpp", "LLAMACPP_OPENCODE_MODEL_NAME"),
            ("VLLM", "vLLM", "VLLM_OPENCODE_MODEL_NAME"),
            ("OLLAMA", "Ollama", "OLLAMA_QWEN_MODEL"),
        ];
        for (prefix, label, model_key) in cases {
            let port_key = format!("{prefix}_PORT");
            let config = values(&[
                (&port_key, "8080"),
                (model_key, "Qwen3.8-Flash-Next"),
                ("API_KEY", "sk-secret-value-must-not-leak"),
            ]);
            let doc = document(&config, "abc123", "ready", NOW).unwrap();
            assert_eq!(doc["engine"], label);
            assert_eq!(doc["model"], "Qwen3.8-Flash-Next");
            assert!(!doc.to_string().contains("secret"));
            assert!(!doc.to_string().contains("8080"));
        }
        assert_eq!(
            document(&values(&[]), "abc", "off", NOW).unwrap()["engine"],
            ""
        );
        assert_eq!(
            document(&values(&[]), "abc", "off", NOW).unwrap()["model"],
            ""
        );
    }

    #[test]
    fn rejects_unsafe_model_labels_and_falls_back_to_safe_known_key() {
        let config = values(&[
            ("VLLM_PORT", "8080"),
            ("VLLM_OPENCODE_MODEL_NAME", "https://example.invalid/secret"),
            ("VLLM_SERVED_MODEL", "qwen-flash-next-vllm"),
        ]);
        let doc = document(&config, "pod", "ready", NOW).unwrap();
        assert_eq!(doc["model"], "qwen-flash-next-vllm");

        let long = "a".repeat(MAX_LABEL + 1);
        let bad = [
            "",
            "   ",
            "http://host:8080/v1",
            "/workspace/models/x.gguf",
            "C:\\models\\x.gguf",
            "127.0.0.1:8080",
            "model\nsecret",
            "sk-1234567890abcdef1234567890abcdef1234567890",
            long.as_str(),
        ];
        for value in bad {
            let config = values(&[
                ("STRATA_PORT", "8080"),
                ("STRATA_OPENCODE_MODEL_NAME", value),
            ]);
            assert_eq!(document(&config, "pod", "ready", NOW).unwrap()["model"], "");
        }
        assert_eq!(safe_label("qwen3.8:27b"), None);
        assert_eq!(
            safe_label("Qwen3.8-Flash-Next (IQ4_XS, llama.cpp)"),
            Some("Qwen3.8-Flash-Next (IQ4_XS, llama.cpp)")
        );
    }

    #[test]
    fn sanitizes_pod_id_and_never_includes_other_config() {
        let config = values(&[
            ("LLAMACPP_PORT", "8080"),
            (
                "LLAMACPP_OPENCODE_MODEL_NAME",
                "Qwen3.8-Flash-Next (llama.cpp)",
            ),
            ("TEMPLATE_ID", "runpod-torch-v280"),
            ("POD_PORTS", "8080/http,22/tcp"),
            (
                "OPENCODE_CONFIG_PATH",
                "/home/me/.config/opencode/opencode.jsonc",
            ),
        ]);
        let doc = document(&config, "../bad pod/id", "error", NOW).unwrap();
        assert_eq!(doc["pod_id"], "");
        assert_eq!(doc["message"], "Modellstart fehlgeschlagen");
        let text = doc.to_string();
        for forbidden in ["runpod-torch", "8080", "/home/", "opencode.jsonc"] {
            assert!(!text.contains(forbidden), "leaked {forbidden}: {text}");
        }
        let doc = document(&config, "abc_DEF-123", "loading", NOW).unwrap();
        assert_eq!(doc["pod_id"], "abc_DEF-123");
    }

    #[test]
    fn timestamp_is_utc_rfc3339_seconds() {
        let now = timestamp();
        assert!(now.ends_with('Z'));
        assert_eq!(now.len(), 20);
        assert_eq!(&now[4..5], "-");
        assert_eq!(&now[10..11], "T");
    }

    #[test]
    fn derives_portable_relative_status_path() {
        let path = status_path_in(Path::new("/state"));
        assert_eq!(path, Path::new("/state/runpod-llm/model-status.json"));
    }
}
