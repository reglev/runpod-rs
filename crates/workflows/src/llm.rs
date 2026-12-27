//! Native generation of the remote Linux provisioning script for LLM engines.
//!
//! Every value taken from the parsed profile is treated as data: it is validated
//! structurally and shell-quoted before it is embedded into a static command.
//! No local script is read or executed, and no secret or credential is required.

use crate::Failure;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

type Config = BTreeMap<String, String>;
type Result<T> = std::result::Result<T, Failure>;

const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const MAX_DATA_FILE_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    Ollama,
    LlamaCpp,
    Strata,
    Vllm,
}

#[derive(Clone, Debug)]
struct ManifestEntry {
    file: String,
    url: String,
}

pub(super) fn setup(
    root: &Path,
    profile_dir: &Path,
    config: &Config,
    switching: bool,
) -> Result<String> {
    if switching && config.get("INPLACE_SWITCH").map(String::as_str) != Some("1") {
        return Err(Failure::Config);
    }
    let engine = detect_engine(config)?;
    let body = match engine {
        Engine::Ollama => ollama_script(root, profile_dir, config, switching)?,
        Engine::LlamaCpp => llamacpp_script(root, profile_dir, config, switching)?,
        Engine::Strata => strata_script(root, profile_dir, config, switching)?,
        Engine::Vllm => vllm_script(root, profile_dir, config, switching)?,
    };
    Ok(render_script(engine, switching, &body))
}

fn detect_engine(config: &Config) -> Result<Engine> {
    let present = |key: &str| {
        config
            .get(key)
            .is_some_and(|value| !value.trim().is_empty() && !value.chars().any(char::is_control))
    };
    if present("STRATA_PORT") {
        Ok(Engine::Strata)
    } else if present("LLAMACPP_PORT") {
        Ok(Engine::LlamaCpp)
    } else if present("VLLM_PORT") {
        Ok(Engine::Vllm)
    } else if present("OLLAMA_PULL_MODELS") && present("OLLAMA_PORT") {
        Ok(Engine::Ollama)
    } else {
        Err(Failure::Config)
    }
}

// ---------------------------------------------------------------------------
// Data validation and quoting
// ---------------------------------------------------------------------------

fn valid_control(value: &str) -> Result<()> {
    if value.chars().any(char::is_control) {
        Err(Failure::Config)
    } else {
        Ok(())
    }
}

fn raw<'a>(config: &'a Config, key: &str) -> Result<&'a str> {
    let value = config.get(key).map(String::as_str).unwrap_or("");
    valid_control(value)?;
    Ok(value)
}

fn trimmed<'a>(config: &'a Config, key: &str) -> Result<&'a str> {
    Ok(raw(config, key)?.trim())
}

fn required<'a>(config: &'a Config, key: &str) -> Result<&'a str> {
    let value = trimmed(config, key)?;
    if value.is_empty() {
        Err(Failure::Config)
    } else {
        Ok(value)
    }
}

fn defaulted(config: &Config, key: &str, default: &str) -> Result<String> {
    let value = trimmed(config, key)?;
    Ok(if value.is_empty() {
        default.to_owned()
    } else {
        value.to_owned()
    })
}

fn number(config: &Config, key: &str, default: Option<&str>, min: u64, max: u64) -> Result<String> {
    let value = trimmed(config, key)?;
    let value = if value.is_empty() {
        default.ok_or(Failure::Config)?
    } else {
        value
    };
    let parsed: u64 = value.parse().map_err(|_| Failure::Config)?;
    if parsed < min || parsed > max {
        return Err(Failure::Config);
    }
    Ok(parsed.to_string())
}

fn token(config: &Config, key: &str, default: Option<&str>) -> Result<String> {
    let value = trimmed(config, key)?;
    let value = if value.is_empty() {
        default.ok_or(Failure::Config)?
    } else {
        value
    };
    if value.starts_with('-') || value.chars().any(char::is_whitespace) {
        return Err(Failure::Config);
    }
    Ok(value.to_owned())
}

fn bool_flag(config: &Config, key: &str, default: bool) -> Result<bool> {
    let value = trimmed(config, key)?;
    match value {
        "" => Ok(default),
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        _ => Err(Failure::Config),
    }
}

fn port(config: &Config, key: &str) -> Result<u16> {
    let value = required(config, key)?;
    value
        .parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or(Failure::Config)
}

fn shell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for character in value.chars() {
        if character == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(character);
        }
    }
    out.push('\'');
    out
}

fn parse_words(value: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '\u{feff}' if words.is_empty() && !started => {}
            c if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            '\'' => {
                started = true;
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(c);
                }
                if !closed {
                    return Err(Failure::Config);
                }
            }
            '"' => {
                started = true;
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        closed = true;
                        break;
                    }
                    if c == '\\' {
                        if let Some(next) = chars.next() {
                            current.push(next);
                        } else {
                            return Err(Failure::Config);
                        }
                    } else {
                        current.push(c);
                    }
                }
                if !closed {
                    return Err(Failure::Config);
                }
            }
            '\\' => {
                started = true;
                let Some(next) = chars.next() else {
                    return Err(Failure::Config);
                };
                current.push(next);
            }
            c => {
                started = true;
                current.push(c);
            }
        }
    }
    if started {
        words.push(current);
    }
    Ok(words)
}

fn parse_token_list(value: &str, allow_equals: bool) -> Result<Vec<String>> {
    let words = parse_words(value)?;
    for word in &words {
        if word.is_empty()
            || word.starts_with('-')
            || word.chars().any(char::is_whitespace)
            || (!allow_equals && word.contains('='))
        {
            return Err(Failure::Config);
        }
    }
    Ok(words)
}

fn validate_remote_path(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty()
        || !value.starts_with('/')
        || value.contains('\\')
        || value.chars().any(char::is_control)
    {
        return Err(Failure::Config);
    }
    let value = value.trim_end_matches('/');
    if value.is_empty() {
        return Err(Failure::Config);
    }
    for part in value.split('/').skip(1) {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part
                .chars()
                .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
        {
            return Err(Failure::Config);
        }
    }
    Ok(value.to_owned())
}

fn remote_path(config: &Config, key: &str, default: &str) -> Result<String> {
    let value = defaulted(config, key, default)?;
    validate_remote_path(&value)
}

fn required_remote_path(config: &Config, key: &str) -> Result<String> {
    validate_remote_path(required(config, key)?)
}

fn optional_remote_path(config: &Config, key: &str) -> Result<Option<String>> {
    let value = trimmed(config, key)?;
    if value.is_empty() {
        Ok(None)
    } else {
        Ok(Some(validate_remote_path(value)?))
    }
}

fn validate_relative_path(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty()
        || value.starts_with('/')
        || value.contains('\\')
        || value.chars().any(char::is_control)
    {
        return Err(Failure::Config);
    }
    let mut parts = Vec::new();
    for part in value.split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part
                .chars()
                .any(|c| matches!(c, '*' | '?' | '[' | ']' | '{' | '}'))
        {
            return Err(Failure::Config);
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return Err(Failure::Config);
    }
    Ok(parts.join("/"))
}

fn validate_relative_file(value: &str) -> Result<String> {
    let value = validate_relative_path(value)?;
    if value.contains('/') {
        Err(Failure::Config)
    } else {
        Ok(value)
    }
}

fn relative_file(config: &Config, key: &str, default: Option<&str>) -> Result<Option<String>> {
    let raw_value = trimmed(config, key)?;
    let value = if raw_value.is_empty() {
        match default {
            Some(default) => default.to_owned(),
            None => return Ok(None),
        }
    } else {
        raw_value.to_owned()
    };
    Ok(Some(validate_relative_file(&value)?))
}

fn required_relative_file(config: &Config, key: &str) -> Result<String> {
    validate_relative_file(required(config, key)?)
}

fn join_remote(dir: &str, relative: &str) -> Result<String> {
    let dir = validate_remote_path(dir)?;
    let relative = validate_relative_path(relative)?;
    validate_remote_path(&format!("{dir}/{relative}"))
}

fn parent_remote(path: &str) -> Option<String> {
    let path = validate_remote_path(path).ok()?;
    let (parent, _) = path.rsplit_once('/')?;
    if parent.is_empty() {
        None
    } else {
        Some(parent.to_owned())
    }
}

fn validate_url(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 4096
        || value.chars().any(char::is_control)
        || value.chars().any(char::is_whitespace)
        || !(value.starts_with("https://") || value.starts_with("http://"))
    {
        return Err(Failure::Config);
    }
    Ok(value.to_owned())
}

fn join_url(base: &str, asset: &str) -> Result<String> {
    let base = validate_url(base)?;
    let asset = validate_relative_file(asset)?;
    validate_url(&format!("{}/{}", base.trim_end_matches('/'), asset))
}

fn strip_simple_value(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let Some(first) = raw.chars().next() else {
        return String::new();
    };
    if first == '\'' || first == '"' {
        let rest = &raw[first.len_utf8()..];
        return match rest.find(first) {
            Some(end) => rest[..end].to_owned(),
            None => rest.to_owned(),
        };
    }
    for (index, character) in raw.char_indices() {
        if character.is_whitespace() && raw[index..].trim_start().starts_with('#') {
            return raw[..index].trim().to_owned();
        }
    }
    raw.to_owned()
}

fn validate_share(value: &str) -> Result<String> {
    let value = value.trim();
    let parsed: f64 = value.parse().map_err(|_| Failure::Config)?;
    if !parsed.is_finite() || !(0.0..=1.0).contains(&parsed) {
        return Err(Failure::Config);
    }
    Ok(value.to_owned())
}

// ---------------------------------------------------------------------------
// Profile data files
// ---------------------------------------------------------------------------

fn local_file_text(
    root: &Path,
    profile_dir: &Path,
    relative: &str,
    max_bytes: u64,
) -> Result<Option<String>> {
    let relative = validate_relative_path(relative)?;
    let mut candidates = vec![profile_dir.join(&relative)];
    let root_candidate = root.join(&relative);
    if root_candidate != candidates[0] {
        candidates.push(root_candidate);
    }
    for candidate in candidates {
        let metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(Failure::Config),
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        if metadata.len() > max_bytes {
            return Err(Failure::Config);
        }
        let canonical = candidate.canonicalize().map_err(|_| Failure::Config)?;
        let mut inside = false;
        if let Ok(base) = profile_dir.canonicalize() {
            inside |= canonical.starts_with(base);
        }
        if !inside && let Ok(base) = root.canonicalize() {
            inside |= canonical.starts_with(base);
        }
        if !inside {
            return Err(Failure::Config);
        }
        let bytes = fs::read(&candidate).map_err(|_| Failure::Config)?;
        let text = String::from_utf8(bytes).map_err(|_| Failure::Config)?;
        return Ok(Some(text));
    }
    Ok(None)
}

fn load_manifest(root: &Path, profile_dir: &Path, name: &str) -> Result<Vec<ManifestEntry>> {
    let text =
        local_file_text(root, profile_dir, name, MAX_MANIFEST_BYTES)?.ok_or(Failure::Config)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let file = fields.next().ok_or(Failure::Config)?;
        let url = fields.next().ok_or(Failure::Config)?;
        if fields.next().is_some() {
            return Err(Failure::Config);
        }
        let file = validate_relative_file(file)?;
        let url = validate_url(url)?;
        if !seen.insert(file.clone()) {
            return Err(Failure::Config);
        }
        entries.push(ManifestEntry { file, url });
    }
    Ok(entries)
}

fn load_moe_cache(root: &Path, profile_dir: &Path) -> Result<Option<(String, String)>> {
    let Some(text) = local_file_text(root, profile_dir, "moe-cache.env", MAX_DATA_FILE_BYTES)?
    else {
        return Ok(None);
    };
    let mut mib: Option<u64> = None;
    let mut share = "0".to_owned();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = strip_simple_value(value);
        match key {
            "MOE_CACHE_MIB" => {
                let parsed: u64 = value.parse().map_err(|_| Failure::Config)?;
                mib = Some(parsed);
            }
            "MOE_CACHE_CPU_SHARE" => {
                share = validate_share(&value)?;
            }
            _ => {}
        }
    }
    Ok(mib
        .filter(|value| *value > 0)
        .map(|value| (value.to_string(), share)))
}

// ---------------------------------------------------------------------------
// Static remote shell helpers
// ---------------------------------------------------------------------------

const COMMON_PRELUDE: &str = r##"
proc_cmdline() {
  [ -r "/proc/$1/cmdline" ] || return 0
  tr '\0' ' ' < "/proc/$1/cmdline" 2>/dev/null || true
}
listener_pids() {
  local port="$1"
  ss -ltnp 2>/dev/null | grep -E "[:.]${port}[[:space:]]" | grep -oE 'pid=[0-9]+' | cut -d= -f2 | sort -u || true
}
pid_alive() {
  [ -r "/proc/$1/stat" ] || return 1
  local state
  state=$(awk '{print $3}' "/proc/$1/stat" 2>/dev/null || true)
  [ -n "$state" ] && [ "$state" != "Z" ]
}
stop_pid_tree() {
  local pid="$1" pgid i self_pgid
  case "$pid" in ''|*[!0-9]*) return 0 ;; esac
  pid_alive "$pid" || return 0
  self_pgid=$(ps -o pgid= -p "$$" 2>/dev/null | tr -d ' ' || true)
  pgid=$(ps -o pgid= -p "$pid" 2>/dev/null | tr -d ' ' || true)
  if [ -n "$pgid" ] && [ "$pgid" = "$pid" ] && [ -n "$self_pgid" ] && [ "$pgid" != "$self_pgid" ] && [ "$pgid" != "1" ]; then
    kill -TERM -- "-$pid" 2>/dev/null || true
  else
    kill -TERM "$pid" 2>/dev/null || true
  fi
  i=0
  while pid_alive "$pid" && [ "$i" -lt 20 ]; do
    sleep 1
    i=$((i + 1))
  done
  if pid_alive "$pid"; then
    if [ -n "$pgid" ] && [ "$pgid" = "$pid" ] && [ -n "$self_pgid" ] && [ "$pgid" != "$self_pgid" ] && [ "$pgid" != "1" ]; then
      kill -KILL -- "-$pid" 2>/dev/null || true
    else
      kill -KILL "$pid" 2>/dev/null || true
    fi
  fi
}
stop_engine_processes() {
  local checker="$1" pid cmd self="$$" parent="${PPID:-0}"
  command -v ss >/dev/null || die "Missing ss; cannot verify service ownership"
  for pid in $(listener_pids "$PORT"); do
    [ "$pid" -gt 1 ] || continue
    [ "$pid" = "$self" ] && continue
    [ "$pid" = "$parent" ] && continue
    cmd=$(proc_cmdline "$pid")
    [ -n "$cmd" ] || continue
    if "$checker" "$cmd"; then
      log "Stopping managed process $pid"
      stop_pid_tree "$pid"
    fi
  done
}
stop_target_engine_processes() {
  stop_engine_processes is_target_proc
}
wait_http() {
  local url="$1" timeout="$2" label="$3" waited=0
  while ! curl -fsS --max-time 10 "$url" >/dev/null 2>&1; do
    if [ "$waited" -ge "$timeout" ]; then
      echo "Timed out waiting for $label after ${timeout}s" >&2
      return 1
    fi
    if [ "$waited" -gt 0 ] && [ $((waited % 60)) -eq 0 ]; then
      log "Still waiting for $label (${waited}s)"
    fi
    sleep 10
    waited=$((waited + 10))
  done
}
server_model_id() {
  local url="$1"
  curl -fsS --max-time 10 "$url" 2>/dev/null | python3 -c 'import json,sys
try:
    print(json.load(sys.stdin)["data"][0]["id"])
except Exception:
    pass' 2>/dev/null || true
}
wait_model_api() {
  local port="$1" timeout="$2" label="$3" waited=0 pid model pids
  while :; do
    pids=$(listener_pids "$port" || true)
    for pid in $pids; do
      if is_target_proc "$(proc_cmdline "$pid")"; then
        model=$(server_model_id "http://127.0.0.1:${port}/v1/models" || true)
        if [ -n "$model" ]; then
          log "$label ready (model: $model)"
          return 0
        fi
      fi
    done
    if [ "$waited" -ge "$timeout" ]; then
      echo "Timed out waiting for $label after ${timeout}s" >&2
      return 1
    fi
    if [ "$waited" -gt 0 ] && [ $((waited % 60)) -eq 0 ]; then
      log "Still waiting for $label (${waited}s)"
    fi
    sleep 10
    waited=$((waited + 10))
  done
}
warmup_chat() {
  local port="$1" fallback="$2" timeout="$3" model payload
  model=$(server_model_id "http://127.0.0.1:${port}/v1/models" || true)
  [ -n "$model" ] || model="$fallback"
  if ! payload=$(MODEL="$model" python3 -c 'import json,os
print(json.dumps({"model":os.environ["MODEL"],"messages":[{"role":"user","content":"ping"}],"max_tokens":1}))' 2>/dev/null); then
    log "Warmup skipped (python3 unavailable)"
    return 0
  fi
  if curl -fsS --max-time "$timeout" "http://127.0.0.1:${port}/v1/chat/completions" -H 'Content-Type: application/json' -d "$payload" >/dev/null; then
    log "Warmup ok"
  else
    log "Warmup failed (continuing)"
  fi
}
"##;

fn target_checker(engine: Engine) -> &'static str {
    match engine {
        Engine::Ollama => {
            r##"is_target_proc() {
  local first="${1%% *}"
  [ "${first##*/}" = "ollama" ] && return 0
  case "$1" in *"/ollama serve"*) return 0 ;; esac
  return 1
}
"##
        }
        Engine::LlamaCpp => {
            r##"is_target_proc() {
  case "$1" in *llama-server*) return 0 ;; esac
  return 1
}
"##
        }
        Engine::Strata => {
            r##"is_target_proc() {
  case "$1" in *serve.server*"--engine strata"*) return 0 ;; esac
  case "$1" in *"/components/engine/"*strata*|*strata-split*|*strata-vision*) return 0 ;; esac
  return 1
}
"##
        }
        Engine::Vllm => {
            r##"is_target_proc() {
  case "$1" in *vllm*|*VLLM::EngineCore*) return 0 ;; esac
  return 1
}
"##
        }
    }
}

const MANAGED_ENGINE_CHECKER: &str = r##"
is_managed_engine_cmd() {
  local cmd="$1" first="${1%% *}"
  [ "${first##*/}" = "ollama" ] && return 0
  case "$cmd" in
    *"/ollama serve"*) return 0 ;;
    *llama-server*|*vllm*|*VLLM::EngineCore*) return 0 ;;
    *serve.server*"--engine strata"*|*"/components/engine/"*strata*|*strata-split*|*strata-vision*) return 0 ;;
  esac
  return 1
}
stop_all_managed_engines() {
  log "Explicit engine switch: stopping managed engine processes"
  local sbin pid cmd
  for pid in $(listener_pids "$PORT"); do
    cmd=$(proc_cmdline "$pid")
    case "$cmd" in
      *serve.server*"--engine strata"*|*"/components/engine/"*strata*|*strata-split*|*strata-vision*)
        for sbin in /opt/strata-bin/strata /opt/strata-data/terminal/*/bin/strata; do
          if [ -x "$sbin" ]; then
            "$sbin" launch --stop >/dev/null 2>&1 || true
            break
          fi
        done ;;
    esac
  done
  stop_engine_processes is_managed_engine_cmd
}
"##;

fn wait_port_free_fn(switching: bool) -> &'static str {
    if switching {
        r##"
wait_port_free() {
  local port="$1" pid cmd pids i=0
  while :; do
    pids=$(listener_pids "$port" || true)
    [ -z "$pids" ] && return 0
    for pid in $pids; do
      cmd=$(proc_cmdline "$pid")
      if is_target_proc "$cmd"; then
        :
      elif is_managed_engine_cmd "$cmd"; then
        :
      else
        die "Port $port is in use by an unrelated process (pid $pid)"
      fi
    done
    if [ "$i" -ge 60 ]; then
      die "Port $port did not become free after stopping managed processes"
    fi
    sleep 1
    i=$((i + 1))
  done
}
"##
    } else {
        r##"
wait_port_free() {
  local port="$1" pid cmd pids i=0
  while :; do
    pids=$(listener_pids "$port" || true)
    [ -z "$pids" ] && return 0
    for pid in $pids; do
      cmd=$(proc_cmdline "$pid")
      if ! is_target_proc "$cmd"; then
        die "Port $port is in use by an unrelated process (pid $pid)"
      fi
    done
    if [ "$i" -ge 60 ]; then
      die "Port $port did not become free after stopping the managed process"
    fi
    sleep 1
    i=$((i + 1))
  done
}
"##
    }
}

fn render_script(engine: Engine, switching: bool, body: &str) -> String {
    let mut out = String::new();
    out.push_str("set -euo pipefail\n");
    out.push_str("log() { printf '==> %s\\n' \"$*\"; }\n");
    out.push_str("die() { printf 'ERROR: %s\\n' \"$*\" >&2; exit 1; }\n");
    out.push_str(COMMON_PRELUDE);
    out.push_str(target_checker(engine));
    if switching {
        out.push_str(MANAGED_ENGINE_CHECKER);
    }
    out.push_str(wait_port_free_fn(switching));
    out.push_str(body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn append_stop_for_start(out: &mut String, switching: bool, port: u16) -> Result<()> {
    writeln!(out, "PORT={port}").map_err(|_| Failure::Config)?;
    if switching {
        out.push_str("stop_all_managed_engines\n");
    } else {
        out.push_str("stop_target_engine_processes\n");
    }
    writeln!(out, "wait_port_free {}", shell_quote(&port.to_string()))
        .map_err(|_| Failure::Config)?;
    Ok(())
}

fn append_array_assignment(out: &mut String, name: &str, values: &[String]) -> Result<()> {
    write!(out, "{name}=(").map_err(|_| Failure::Config)?;
    for value in values {
        write!(out, "{} ", shell_quote(value)).map_err(|_| Failure::Config)?;
    }
    out.push_str(")\n");
    Ok(())
}

fn append_dir_setup<T: AsRef<str>>(out: &mut String, paths: &[T]) -> Result<()> {
    let mut unique = BTreeSet::new();
    for path in paths {
        let path = path.as_ref();
        if unique.insert(path) {
            writeln!(out, "mkdir -p -- {}", shell_quote(path)).map_err(|_| Failure::Config)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Ollama
// ---------------------------------------------------------------------------

fn ollama_script(
    _root: &Path,
    _profile_dir: &Path,
    config: &Config,
    switching: bool,
) -> Result<String> {
    let port = port(config, "OLLAMA_PORT")?;
    let pull_models = parse_token_list(required(config, "OLLAMA_PULL_MODELS")?, false)?;
    if pull_models.is_empty() {
        return Err(Failure::Config);
    }
    let cache_dir = remote_path(config, "OLLAMA_CACHE_DIR", "/workspace/ollama-cache")?;
    let tarball = if trimmed(config, "OLLAMA_TARBALL")?.is_empty() {
        join_remote(&cache_dir, "ollama-linux-amd64.tar.zst")?
    } else {
        required_remote_path(config, "OLLAMA_TARBALL")?
    };
    let models_dir = remote_path(config, "OLLAMA_MODELS_DIR", "/workspace/ollama-models")?;
    let context = number(
        config,
        "OLLAMA_CONTEXT_LENGTH",
        Some("65536"),
        1,
        100_000_000,
    )?;
    let keep_alive = token(config, "OLLAMA_KEEP_ALIVE", Some("30m"))?;
    let max_loaded = token(config, "OLLAMA_MAX_LOADED_MODELS", Some("1"))?;
    let num_parallel = token(config, "OLLAMA_NUM_PARALLEL", Some("1"))?;
    let flash_attention = token(config, "OLLAMA_FLASH_ATTENTION", Some("1"))?;
    let kv_cache = token(config, "OLLAMA_KV_CACHE_TYPE", Some("q8_0"))?;
    let warmup = token(config, "OLLAMA_WARMUP_MODEL", Some("qwen"))?;

    let qwen_base = trimmed(config, "OLLAMA_QWEN_BASE")?;
    let qwen_model = trimmed(config, "OLLAMA_QWEN_MODEL")?;
    if qwen_base.is_empty() != qwen_model.is_empty() {
        return Err(Failure::Config);
    }
    let qwen_pair = if qwen_base.is_empty() {
        None
    } else {
        for value in [qwen_base, qwen_model] {
            if value.starts_with('-') || value.chars().any(char::is_whitespace) {
                return Err(Failure::Config);
            }
        }
        Some((qwen_model.to_owned(), qwen_base.to_owned()))
    };

    let mut aliases = Vec::new();
    for pair in parse_words(raw(config, "OLLAMA_ALIASES")?)? {
        let Some((alias, source)) = pair.split_once('=') else {
            return Err(Failure::Config);
        };
        if alias.is_empty()
            || source.is_empty()
            || alias.starts_with('-')
            || source.starts_with('-')
            || alias.chars().any(char::is_whitespace)
            || source.chars().any(char::is_whitespace)
        {
            return Err(Failure::Config);
        }
        aliases.push((alias.to_owned(), source.to_owned()));
    }

    let mut out = String::new();
    writeln!(
        out,
        "log {}",
        shell_quote(&format!("Setting up Ollama on port {port}"))
    )
    .map_err(|_| Failure::Config)?;
    writeln!(out, "OLLAMA_BIN='/usr/local/bin/ollama'").map_err(|_| Failure::Config)?;
    writeln!(out, "CACHE_DIR={}", shell_quote(&cache_dir)).map_err(|_| Failure::Config)?;
    writeln!(out, "TARBALL={}", shell_quote(&tarball)).map_err(|_| Failure::Config)?;
    writeln!(out, "MODELS_DIR={}", shell_quote(&models_dir)).map_err(|_| Failure::Config)?;
    out.push_str("export PATH=\"/usr/local/bin:${PATH:-/usr/sbin:/usr/bin:/sbin:/bin}\"\n");

    let mut directories = vec![cache_dir.clone(), models_dir.clone()];
    if let Some(parent) = parent_remote(&tarball) {
        directories.push(parent);
    }
    append_dir_setup(&mut out, &directories)?;

    out.push_str(r##"
if [ ! -x "$OLLAMA_BIN" ]; then
  if ! command -v zstd >/dev/null 2>&1; then
    export DEBIAN_FRONTEND=noninteractive
    apt-get update -y
    apt-get install -y zstd
  fi
  mkdir -p /usr/local/bin /usr/local/lib
  if [ ! -f "$TARBALL" ]; then
    log "Downloading Ollama runtime"
    curl -fL --retry 3 -C - -o "$TARBALL.part" https://ollama.com/download/ollama-linux-amd64.tar.zst
    mv -- "$TARBALL.part" "$TARBALL"
  fi
  log "Extracting Ollama runtime"
  zstd -d -c "$TARBALL" | tar -xf - -C /usr/local
  "$OLLAMA_BIN" --version
fi
"##);

    append_stop_for_start(&mut out, switching, port)?;

    writeln!(
        out,
        "if ! command -v curl >/dev/null 2>&1; then die 'curl is required'; fi"
    )
    .map_err(|_| Failure::Config)?;
    out.push_str("setsid env \\\n");
    for (key, value) in [
        ("OLLAMA_HOST", format!("0.0.0.0:{port}")),
        ("OLLAMA_MODELS", models_dir.clone()),
        ("OLLAMA_KEEP_ALIVE", keep_alive.clone()),
        ("OLLAMA_MAX_LOADED_MODELS", max_loaded.clone()),
        ("OLLAMA_NUM_PARALLEL", num_parallel.clone()),
        ("OLLAMA_CONTEXT_LENGTH", context.clone()),
        ("OLLAMA_FLASH_ATTENTION", flash_attention.clone()),
        ("OLLAMA_KV_CACHE_TYPE", kv_cache.clone()),
    ] {
        writeln!(out, "  {} \\", shell_quote(&format!("{key}={value}")))
            .map_err(|_| Failure::Config)?;
    }
    out.push_str("  \"$OLLAMA_BIN\" serve > /workspace/ollama-server.log 2>&1 < /dev/null &\n");
    out.push_str("OLLAMA_PID=$!\n");
    writeln!(
        out,
        "export OLLAMA_HOST={}",
        shell_quote(&format!("127.0.0.1:{port}"))
    )
    .map_err(|_| Failure::Config)?;
    out.push_str(
        r##"
sleep 2
if ! kill -0 "$OLLAMA_PID" 2>/dev/null && ! pgrep -x ollama >/dev/null 2>&1; then
  echo "ERROR: Ollama exited during startup; log tail:" >&2
  tail -n 40 /workspace/ollama-server.log >&2 2>/dev/null || true
  exit 1
fi
"##,
    );
    writeln!(
        out,
        "if ! wait_http {} 180 'Ollama API'; then",
        shell_quote(&format!("http://127.0.0.1:{port}/api/tags"))
    )
    .map_err(|_| Failure::Config)?;
    out.push_str(
        "  tail -n 40 /workspace/ollama-server.log >&2 2>/dev/null || true\n  exit 1\nfi\n",
    );

    out.push_str("for model in");
    for model in &pull_models {
        write!(out, " {}", shell_quote(model)).map_err(|_| Failure::Config)?;
    }
    out.push_str("; do\n");
    out.push_str("  if \"$OLLAMA_BIN\" show \"$model\" >/dev/null 2>&1; then\n");
    out.push_str("    log \"Model present: $model\"\n");
    out.push_str("  else\n");
    out.push_str("    log \"Pulling model: $model\"\n");
    out.push_str("    \"$OLLAMA_BIN\" pull \"$model\"\n");
    out.push_str("  fi\ndone\n");

    if let Some((model, base)) = &qwen_pair {
        out.push_str("TMP_MF=$(mktemp)\n");
        out.push_str("trap 'rm -f -- \"$TMP_MF\"' EXIT\n");
        writeln!(
            out,
            "printf '%s\\n' {} {} > \"$TMP_MF\"",
            shell_quote(&format!("FROM {base}")),
            shell_quote(&format!("PARAMETER num_ctx {context}"))
        )
        .map_err(|_| Failure::Config)?;
        writeln!(
            out,
            "\"$OLLAMA_BIN\" create {} -f \"$TMP_MF\"",
            shell_quote(model)
        )
        .map_err(|_| Failure::Config)?;
        out.push_str("rm -f -- \"$TMP_MF\"\ntrap - EXIT\n");
    }

    for (alias, source) in &aliases {
        writeln!(
            out,
            "\"$OLLAMA_BIN\" cp {} {} >/dev/null",
            shell_quote(source),
            shell_quote(alias)
        )
        .map_err(|_| Failure::Config)?;
    }

    out.push_str("log \"Installed models:\"\n");
    out.push_str("\"$OLLAMA_BIN\" list\n");

    let mut warmup_json = serde_json::Map::new();
    warmup_json.insert("model".into(), json!(warmup));
    if !keep_alive.is_empty() {
        warmup_json.insert("keep_alive".into(), json!(keep_alive));
    }
    let payload = serde_json::to_string(&serde_json::Value::Object(warmup_json))
        .map_err(|_| Failure::Config)?;
    let warmup_url = format!("http://127.0.0.1:{port}/api/generate");
    writeln!(
        out,
        "if curl -fsS --max-time 300 {} -H 'Content-Type: application/json' -d {} >/dev/null; then",
        shell_quote(&warmup_url),
        shell_quote(&payload)
    )
    .map_err(|_| Failure::Config)?;
    out.push_str("  log \"Warmup ok\"\n");
    out.push_str("  \"$OLLAMA_BIN\" ps || true\n");
    out.push_str("else\n  log \"Warmup failed (continuing)\"\nfi\n");
    Ok(out)
}

// ---------------------------------------------------------------------------
// llama.cpp
// ---------------------------------------------------------------------------

fn manifest_fetch_functions(out: &mut String) -> Result<()> {
    out.push_str(
        r##"
fetch_file() {
  local file="$1" url="$2"
  if [ -f "$MODELS_DIR/$file" ]; then
    log "Present: $file"
    return 0
  fi
  log "Downloading $file"
  curl -fL --retry 5 --retry-delay 5 -C - -o "$MODELS_DIR/$file.part" "$url"
  mv -- "$MODELS_DIR/$file.part" "$MODELS_DIR/$file"
}
download_once() {
  local dest="$1" url="$2"
  if [ -f "$dest" ]; then
    log "Using cached $dest"
    return 0
  fi
  log "Downloading $dest"
  curl -fL --retry 3 --retry-delay 5 -C - -o "$dest.part" "$url"
  mv -- "$dest.part" "$dest"
}
"##,
    );
    Ok(())
}

fn llamacpp_script(
    root: &Path,
    profile_dir: &Path,
    config: &Config,
    switching: bool,
) -> Result<String> {
    let port = port(config, "LLAMACPP_PORT")?;
    let base_dir = remote_path(config, "LLAMACPP_DIR", "/workspace/llamacpp")?;
    let build = trimmed(config, "LLAMACPP_BUILD")?;
    let bin_dir = if trimmed(config, "LLAMACPP_BIN_DIR")?.is_empty() {
        let build = required(config, "LLAMACPP_BUILD")?;
        join_remote(&base_dir, &format!("bin/{build}"))?
    } else {
        required_remote_path(config, "LLAMACPP_BIN_DIR")?
    };
    let models_dir = if trimmed(config, "LLAMACPP_MODELS_DIR")?.is_empty() {
        join_remote(&base_dir, "models")?
    } else {
        required_remote_path(config, "LLAMACPP_MODELS_DIR")?
    };
    let log_file = remote_path(config, "LLAMACPP_LOG", "/workspace/llamacpp-server.log")?;
    let manifest_name = required(config, "LLAMACPP_MODELS_MANIFEST")?;
    let manifest = load_manifest(root, profile_dir, manifest_name)?;
    let model_name = required_relative_file(config, "LLAMACPP_MODEL")?;
    let model_path = join_remote(&models_dir, &model_name)?;
    let mmproj = relative_file(config, "LLAMACPP_MMPROJ", None)?;
    let ple = relative_file(config, "LLAMACPP_PLE", None)?;
    let draft = relative_file(config, "LLAMACPP_DRAFT", None)?;

    let release_url = if trimmed(config, "LLAMACPP_RELEASE_URL")?.is_empty() {
        let build = required(config, "LLAMACPP_BUILD")?;
        validate_url(&format!(
            "https://github.com/ggml-org/llama.cpp/releases/download/{build}"
        ))?
    } else {
        validate_url(required(config, "LLAMACPP_RELEASE_URL")?)?
    };
    let default_bin_tarball = if build.is_empty() {
        None
    } else {
        Some(format!("llama-{build}-bin-ubuntu-cuda-12.8-x64.tar.gz"))
    };
    let default_cudart_tarball = if build.is_empty() {
        None
    } else {
        Some(format!(
            "cudart-llama-{build}-bin-ubuntu-cuda-12.8-x64.tar.gz"
        ))
    };
    let bin_tarball = relative_file(
        config,
        "LLAMACPP_BIN_TARBALL",
        default_bin_tarball.as_deref(),
    )?
    .ok_or(Failure::Config)?;
    let fetch_cudart = bool_flag(config, "LLAMACPP_FETCH_CUDART", true)?;
    let cudart_tarball = if fetch_cudart {
        Some(
            relative_file(
                config,
                "LLAMACPP_CUDART_TARBALL",
                default_cudart_tarball.as_deref(),
            )?
            .ok_or(Failure::Config)?,
        )
    } else {
        None
    };
    let bin_url = join_url(&release_url, &bin_tarball)?;
    let cudart_url = match &cudart_tarball {
        Some(asset) => Some(join_url(&release_url, asset)?),
        None => None,
    };

    let builds_dir = join_remote(&base_dir, "builds")?;
    let run_dir = join_remote(&base_dir, "run")?;
    let scripts_dir = join_remote(&base_dir, "scripts")?;
    let models_txt = join_remote(&base_dir, "models.txt")?;
    let bin_tarball_path = join_remote(&builds_dir, &bin_tarball)?;
    let cudart_tarball_path = match &cudart_tarball {
        Some(asset) => Some(join_remote(&builds_dir, asset)?),
        None => None,
    };

    let gpu_layers = {
        let value = required(config, "LLAMACPP_GPU_LAYERS")?;
        if value == "auto" {
            value.to_owned()
        } else {
            let parsed: u64 = value.parse().map_err(|_| Failure::Config)?;
            if parsed > 1_000_000 {
                return Err(Failure::Config);
            }
            parsed.to_string()
        }
    };
    let ctx = number(config, "LLAMACPP_CTX", None, 1, 100_000_000)?;
    let threads = number(config, "LLAMACPP_THREADS", None, 1, 100_000)?;
    let parallel = number(config, "LLAMACPP_PARALLEL", None, 1, 100_000)?;
    let fit_target = number(config, "LLAMACPP_FIT_TARGET", None, 0, 1_000_000)?;
    let kv_type = token(config, "LLAMACPP_KV_TYPE", None)?;
    let load_mode = token(config, "LLAMACPP_LOAD_MODE", Some("auto"))?;
    let cpu_moe = bool_flag(config, "LLAMACPP_CPU_MOE", false)?;
    let n_cpu_moe = {
        let value = trimmed(config, "LLAMACPP_N_CPU_MOE")?;
        if value.is_empty() {
            None
        } else {
            let parsed: u64 = value.parse().map_err(|_| Failure::Config)?;
            if parsed > 1_000_000 {
                return Err(Failure::Config);
            }
            Some(parsed.to_string())
        }
    };
    let draft_type = token(config, "LLAMACPP_DRAFT_TYPE", Some("draft-dflash"))?;
    let draft_n_max = if draft.is_some() {
        Some(number(
            config,
            "LLAMACPP_DRAFT_N_MAX",
            Some("6"),
            1,
            100_000,
        )?)
    } else {
        None
    };
    let extra_args = parse_words(raw(config, "LLAMACPP_EXTRA_ARGS")?)?;
    for arg in &extra_args {
        valid_control(arg)?;
    }
    let mut expected_alias = String::new();
    let mut index = 0;
    while index < extra_args.len() {
        let arg = &extra_args[index];
        if arg == "--alias" {
            if index + 1 < extra_args.len() {
                expected_alias = extra_args[index + 1].clone();
            }
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--alias=") {
            expected_alias = value.to_owned();
        }
        index += 1;
    }
    let reasoning_effort = {
        let value = trimmed(config, "LLAMACPP_REASONING_EFFORT")?;
        if value.is_empty() {
            None
        } else {
            if value.starts_with('-') || value.chars().any(char::is_whitespace) {
                return Err(Failure::Config);
            }
            Some(value.to_owned())
        }
    };

    let model_glob = if let Some((prefix, suffix)) = model_name.split_once("-00001-of-") {
        format!("{prefix}-*-of-{suffix}")
    } else {
        model_name.clone()
    };
    let ple_dir = "/root/llamacpp-ple";
    let ple_dest = match &ple {
        Some(file) => Some(join_remote(ple_dir, file)?),
        None => None,
    };
    let local_moe_cache = load_moe_cache(root, profile_dir)?;

    let mut server_args: Vec<String> = Vec::new();
    let push = |args: &mut Vec<String>, value: &str| args.push(value.to_owned());
    push(&mut server_args, "-m");
    server_args.push(model_path.clone());
    push(&mut server_args, "-ngl");
    server_args.push(gpu_layers.clone());
    push(&mut server_args, "-c");
    server_args.push(ctx.clone());
    push(&mut server_args, "-t");
    server_args.push(threads);
    push(&mut server_args, "-np");
    server_args.push(parallel);
    push(&mut server_args, "-fitt");
    server_args.push(fit_target);
    push(&mut server_args, "--cache-type-k");
    server_args.push(kv_type.clone());
    push(&mut server_args, "--cache-type-v");
    server_args.push(kv_type);
    push(&mut server_args, "--host");
    push(&mut server_args, "0.0.0.0");
    push(&mut server_args, "--port");
    server_args.push(port.to_string());
    if let Some(mmproj) = &mmproj {
        push(&mut server_args, "--mmproj");
        server_args.push(join_remote(&models_dir, mmproj)?);
    }
    if let Some(dest) = &ple_dest {
        push(&mut server_args, "--ple");
        server_args.push(dest.clone());
    }
    if cpu_moe {
        push(&mut server_args, "-cmoe");
    }
    if let Some(n) = &n_cpu_moe {
        push(&mut server_args, "-ncmoe");
        server_args.push(n.clone());
    }
    if let Some(draft) = &draft {
        push(&mut server_args, "--spec-type");
        server_args.push(draft_type);
        push(&mut server_args, "--spec-draft-model");
        server_args.push(join_remote(&models_dir, draft)?);
        push(&mut server_args, "--spec-draft-ngl");
        server_args.push(gpu_layers.clone());
        push(&mut server_args, "--spec-draft-n-max");
        server_args.push(draft_n_max.clone().ok_or(Failure::Config)?);
    }
    server_args.extend(extra_args);
    if let Some(effort) = &reasoning_effort {
        push(&mut server_args, "--chat-template-kwargs");
        server_args.push(
            serde_json::to_string(&json!({"reasoning_effort": effort}))
                .map_err(|_| Failure::Config)?,
        );
    }
    if let Some((mib, share)) = &local_moe_cache {
        push(&mut server_args, "--moe-cache-mib");
        server_args.push(mib.clone());
        push(&mut server_args, "--moe-cache-cpu-share");
        server_args.push(share.clone());
    }

    let mut out = String::new();
    writeln!(
        out,
        "log {}",
        shell_quote(&format!("Setting up llama.cpp on port {port}"))
    )
    .map_err(|_| Failure::Config)?;
    writeln!(out, "BIN_DIR={}", shell_quote(&bin_dir)).map_err(|_| Failure::Config)?;
    writeln!(out, "MODELS_DIR={}", shell_quote(&models_dir)).map_err(|_| Failure::Config)?;
    writeln!(out, "BUILDS_DIR={}", shell_quote(&builds_dir)).map_err(|_| Failure::Config)?;
    writeln!(out, "LOG_FILE={}", shell_quote(&log_file)).map_err(|_| Failure::Config)?;
    writeln!(out, "PORT={}", shell_quote(&port.to_string())).map_err(|_| Failure::Config)?;

    if !switching {
        out.push_str("NEED_START=1\n");
        out.push_str(
            r##"
for pid in $(listener_pids "$PORT" || true); do
  if is_target_proc "$(proc_cmdline "$pid")"; then
    SERVED=$(server_model_id "http://127.0.0.1:${PORT}/v1/models" || true)
"##,
        );
        writeln!(
            out,
            "    if [ -n \"$SERVED\" ] && {{ [ -z {} ] || [ \"$SERVED\" = {} ]; }}; then",
            shell_quote(&expected_alias),
            shell_quote(&expected_alias)
        )
        .map_err(|_| Failure::Config)?;
        out.push_str("      log \"llama.cpp already serving model $SERVED — skipping setup\"\n");
        out.push_str("      NEED_START=0\n      break\n    fi\n  fi\ndone\n");
    } else {
        out.push_str("NEED_START=1\n");
    }

    out.push_str("if [ \"$NEED_START\" = \"1\" ]; then\n");
    out.push_str(
        "  export PATH=\"$BIN_DIR:/usr/local/bin:${PATH:-/usr/sbin:/usr/bin:/sbin:/bin}\"\n",
    );
    append_dir_setup(
        &mut out,
        &[
            bin_dir.clone(),
            models_dir.clone(),
            builds_dir.clone(),
            run_dir.clone(),
            scripts_dir.clone(),
        ],
    )?;
    manifest_fetch_functions(&mut out)?;
    if let Some(parent) = parent_remote(&log_file) {
        writeln!(out, "  mkdir -p -- {}", shell_quote(&parent)).map_err(|_| Failure::Config)?;
    }

    out.push_str(
        r##"
  if [ ! -x "$BIN_DIR/llama-server" ]; then
"##,
    );
    writeln!(
        out,
        "    download_once {} {}",
        shell_quote(&bin_tarball_path),
        shell_quote(&bin_url)
    )
    .map_err(|_| Failure::Config)?;
    writeln!(
        out,
        "    TMP_DIR=$(mktemp -d)\n    tar -xzf {} -C \"$TMP_DIR\"\n    SERVER_FILE=$(find \"$TMP_DIR\" -type f -name llama-server | head -n 1 || true)\n    if [ -z \"$SERVER_FILE\" ]; then\n      echo \"ERROR: llama-server not found in archive\" >&2\n      rm -rf -- \"$TMP_DIR\"\n      exit 1\n    fi\n    SRC_DIR=$(dirname \"$SERVER_FILE\")\n    cp -a \"$SRC_DIR\"/. \"$BIN_DIR\"/\n    rm -rf -- \"$TMP_DIR\"\n  fi",
        shell_quote(&bin_tarball_path)
    )
    .map_err(|_| Failure::Config)?;

    if fetch_cudart {
        let cudart_tarball_path = cudart_tarball_path.as_deref().ok_or(Failure::Config)?;
        let cudart_url = cudart_url.as_deref().ok_or(Failure::Config)?;
        out.push_str(r##"  if [ ! -s "$BIN_DIR/libcudart.so.12" ] || [ ! -s "$BIN_DIR/libcublas.so.12" ] || [ ! -s "$BIN_DIR/libcublasLt.so.12" ]; then
"##);
        writeln!(
            out,
            "    download_once {} {}",
            shell_quote(cudart_tarball_path),
            shell_quote(cudart_url)
        )
        .map_err(|_| Failure::Config)?;
        writeln!(
            out,
            "    TMP_DIR=$(mktemp -d)\n    tar -xzf {} -C \"$TMP_DIR\"\n    find \"$TMP_DIR\" -name '*.so*' -exec cp -a {{}} \"$BIN_DIR\"/ \\;\n    rm -rf -- \"$TMP_DIR\"\n  fi",
            shell_quote(cudart_tarball_path)
        )
        .map_err(|_| Failure::Config)?;
    }

    writeln!(out, "  : > {}", shell_quote(&models_txt)).map_err(|_| Failure::Config)?;
    for entry in &manifest {
        writeln!(
            out,
            "  printf '%s\\n' {} >> {}",
            shell_quote(&format!("{}  {}", entry.file, entry.url)),
            shell_quote(&models_txt)
        )
        .map_err(|_| Failure::Config)?;
        writeln!(
            out,
            "  fetch_file {} {}",
            shell_quote(&entry.file),
            shell_quote(&entry.url)
        )
        .map_err(|_| Failure::Config)?;
    }
    writeln!(
        out,
        "  if [ ! -f {} ]; then die {}; fi",
        shell_quote(&model_path),
        shell_quote(&format!("Model file is missing: {model_path}"))
    )
    .map_err(|_| Failure::Config)?;

    if let (Some(ple_file), Some(ple_dest)) = (&ple, &ple_dest) {
        let ple_src = join_remote(&models_dir, ple_file)?;
        writeln!(
            out,
            "  PLE_SRC={}\n  PLE_DST={}",
            shell_quote(&ple_src),
            shell_quote(ple_dest)
        )
        .map_err(|_| Failure::Config)?;
        out.push_str(
            r##"  if [ ! -f "$PLE_SRC" ]; then die "PLE table is missing: $PLE_SRC"; fi
  mkdir -p -- /root/llamacpp-ple
  if [ -f "$PLE_DST" ] && [ "$(stat -c %s "$PLE_DST")" = "$(stat -c %s "$PLE_SRC")" ]; then
    log "PLE table already on container disk"
  else
    log "Copying PLE table to container disk"
    cp -f -- "$PLE_SRC" "$PLE_DST.part"
    mv -- "$PLE_DST.part" "$PLE_DST"
  fi
"##,
        );
    }

    out.push_str("  free_mib=$(awk '/MemAvailable/ {print int($2/1024)}' /proc/meminfo)\n");
    writeln!(
        out,
        "  need_mib=$(find \"$MODELS_DIR\" -maxdepth 1 -type f -name {} -print0 2>/dev/null | xargs -0 -r du -cb 2>/dev/null | tail -n 1 | awk '{{print int($1/1048576)+2048}}' || true)",
        shell_quote(&model_glob)
    )
    .map_err(|_| Failure::Config)?;
    out.push_str("  [ -n \"$need_mib\" ] || need_mib=0\n");
    writeln!(out, "  load_mode={}", shell_quote(&load_mode)).map_err(|_| Failure::Config)?;
    out.push_str(
        r##"  if [ "$load_mode" = "none" ] && [ "$free_mib" -lt "$need_mib" ]; then
    log "Only ${free_mib} MB RAM free, model needs ~${need_mib} MB; using -lm auto"
    load_mode=auto
  fi
  log "RAM free: ${free_mib} MB | model: ${need_mib} MB | load mode: ${load_mode}"
"##,
    );

    if switching {
        out.push_str("  stop_all_managed_engines\n");
    } else {
        out.push_str("  stop_target_engine_processes\n");
    }
    writeln!(out, "  wait_port_free {}", shell_quote(&port.to_string()))
        .map_err(|_| Failure::Config)?;

    append_array_assignment(&mut out, "SERVER_ARGS", &server_args)?;
    if local_moe_cache.is_none() {
        let moe_cache_path = join_remote(&base_dir, "moe-cache.env")?;
        writeln!(
            out,
            "  MOE_ARGS=()\n  if [ -f {} ]; then",
            shell_quote(&moe_cache_path)
        )
        .map_err(|_| Failure::Config)?;
        writeln!(
            out,
            "    MOE_MIB=$(sed -n 's/^[[:space:]]*MOE_CACHE_MIB[[:space:]]*=[[:space:]]*\"\\?\\([0-9][0-9]*\\)\"\\?[[:space:]]*$/\\1/p' {} | tail -n 1 || true)",
            shell_quote(&moe_cache_path)
        )
        .map_err(|_| Failure::Config)?;
        writeln!(
            out,
            "    MOE_SHARE=$(sed -n 's/^[[:space:]]*MOE_CACHE_CPU_SHARE[[:space:]]*=[[:space:]]*\"\\?\\([0-9][0-9.]*\\)\"\\?[[:space:]]*$/\\1/p' {} | tail -n 1 || true)",
            shell_quote(&moe_cache_path)
        )
        .map_err(|_| Failure::Config)?;
        out.push_str(
            r##"    [ -n "$MOE_SHARE" ] || MOE_SHARE=0
    if [ -n "$MOE_MIB" ] && [ "$MOE_MIB" -gt 0 ] 2>/dev/null; then
      MOE_ARGS=(--moe-cache-mib "$MOE_MIB" --moe-cache-cpu-share "$MOE_SHARE")
      log "MoE cache: $MOE_MIB MiB / share $MOE_SHARE"
    fi
  fi
"##,
        );
    }

    out.push_str("  SERVER_ARGS+=(-lm \"$load_mode\")\n");
    if local_moe_cache.is_none() {
        out.push_str(
            "  if [ ${#MOE_ARGS[@]} -gt 0 ]; then SERVER_ARGS+=(\"${MOE_ARGS[@]}\"); fi\n",
        );
    }
    out.push_str("  log \"Starting llama-server on port $PORT\"\n");
    out.push_str("  setsid env \"LD_LIBRARY_PATH=$BIN_DIR\" \"$BIN_DIR/llama-server\" \"${SERVER_ARGS[@]}\" > \"$LOG_FILE\" 2>&1 < /dev/null &\n");
    out.push_str("  SERVER_PID=$!\n");
    out.push_str(
        r##"  sleep 5
  if ! pid_alive "$SERVER_PID"; then
    echo "ERROR: llama-server exited during startup; log tail:" >&2
    tail -n 40 "$LOG_FILE" >&2 2>/dev/null || true
    exit 1
  fi
  log "llama-server started"
fi
"##,
    );

    writeln!(
        out,
        "if ! wait_http {} 1800 'llama-server'; then",
        shell_quote(&format!("http://127.0.0.1:{port}/health"))
    )
    .map_err(|_| Failure::Config)?;
    out.push_str("  tail -n 40 \"$LOG_FILE\" >&2 2>/dev/null || true\n  exit 1\nfi\n");
    out.push_str("WARMUP_PAYLOAD='{\"prompt\":\"ping\",\"n_predict\":1}'\n");
    writeln!(
        out,
        "if curl -fsS --max-time 900 {} -H 'Content-Type: application/json' -d \"$WARMUP_PAYLOAD\" >/dev/null; then",
        shell_quote(&format!("http://127.0.0.1:{port}/completion"))
    )
    .map_err(|_| Failure::Config)?;
    out.push_str("  log \"Warmup ok\"\nelse\n  log \"Warmup failed (continuing)\"\nfi\n");
    Ok(out)
}

// ---------------------------------------------------------------------------
// Strata
// ---------------------------------------------------------------------------

fn strata_script(
    _root: &Path,
    _profile_dir: &Path,
    config: &Config,
    switching: bool,
) -> Result<String> {
    let port = port(config, "STRATA_PORT")?;
    let data_dir = remote_path(config, "STRATA_DATA_DIR", "/opt/strata-data")?;
    let components_dir = if trimmed(config, "STRATA_COMPONENTS_DIR")?.is_empty() {
        join_remote(&data_dir, "components")?
    } else {
        required_remote_path(config, "STRATA_COMPONENTS_DIR")?
    };
    let bin_dir = remote_path(config, "STRATA_BIN_DIR", "/opt/strata-bin")?;
    let setup_log = remote_path(config, "STRATA_SETUP_LOG", "/workspace/setup-strata.log")?;
    let cache = optional_remote_path(config, "STRATA_CACHE")?;
    let _models_dir = optional_remote_path(config, "STRATA_MODELS_DIR")?;
    let warmup_fallback = token(config, "STRATA_WARMUP_MODEL", Some("qwen3.8-125b-q4"))?;

    let launch_raw = required(config, "STRATA_LAUNCH_ARGS")?;
    let mut launch_args = parse_words(launch_raw)?;
    if launch_args.is_empty() {
        return Err(Failure::Config);
    }
    for arg in &launch_args {
        valid_control(arg)?;
    }
    let mut has_port = false;
    let mut has_data_dir = false;
    let mut index = 0;
    while index < launch_args.len() {
        let arg = launch_args[index].clone();
        if arg == "--port" {
            has_port = true;
            let value = launch_args.get(index + 1).ok_or(Failure::Config)?;
            if value.parse::<u16>().ok() != Some(port) {
                return Err(Failure::Config);
            }
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--port=") {
            has_port = true;
            if value.parse::<u16>().ok() != Some(port) {
                return Err(Failure::Config);
            }
        }
        if arg == "--data-dir" {
            has_data_dir = true;
            let value = launch_args.get(index + 1).ok_or(Failure::Config)?;
            validate_remote_path(value)?;
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--data-dir=") {
            has_data_dir = true;
            validate_remote_path(value)?;
        }
        if arg == "--model-path" {
            let value = launch_args.get(index + 1).ok_or(Failure::Config)?;
            validate_remote_path(value)?;
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--model-path=") {
            validate_remote_path(value)?;
        }
        index += 1;
    }
    if !has_port {
        launch_args.push("--port".into());
        launch_args.push(port.to_string());
    }
    if !has_data_dir {
        launch_args.push("--data-dir".into());
        launch_args.push(data_dir.clone());
    }

    let allowed_hosts = {
        let value = trimmed(config, "STRATA_ALLOWED_HOSTS")?;
        if value.is_empty() {
            None
        } else {
            if value.chars().any(char::is_whitespace) {
                return Err(Failure::Config);
            }
            Some(value.to_owned())
        }
    };

    let mut out = String::new();
    writeln!(
        out,
        "log {}",
        shell_quote(&format!("Setting up Strata on port {port}"))
    )
    .map_err(|_| Failure::Config)?;
    writeln!(out, "DATA_DIR={}", shell_quote(&data_dir)).map_err(|_| Failure::Config)?;
    writeln!(out, "COMPONENTS_DIR={}", shell_quote(&components_dir))
        .map_err(|_| Failure::Config)?;
    writeln!(out, "BIN_DIR={}", shell_quote(&bin_dir)).map_err(|_| Failure::Config)?;
    writeln!(out, "SETUP_LOG={}", shell_quote(&setup_log)).map_err(|_| Failure::Config)?;
    if let Some(cache) = &cache {
        writeln!(out, "CACHE_FILE={}", shell_quote(cache)).map_err(|_| Failure::Config)?;
    }
    out.push_str("export STRATA_DATA_DIR=\"$DATA_DIR\"\n");
    out.push_str("export STRATA_COMPONENTS_DIR=\"$COMPONENTS_DIR\"\n");
    out.push_str("export STRATA_BIN_DIR=\"$BIN_DIR\"\n");
    match &allowed_hosts {
        Some(hosts) => {
            writeln!(out, "export STRATA_ALLOWED_HOSTS={}", shell_quote(hosts))
                .map_err(|_| Failure::Config)?;
        }
        None => {
            writeln!(
                out,
                "if [ -z \"${{STRATA_ALLOWED_HOSTS:-}}\" ] && [ -n \"${{RUNPOD_POD_ID:-}}\" ]; then\n  export STRATA_ALLOWED_HOSTS=\"${{RUNPOD_POD_ID}}-{port}.proxy.runpod.net\"\nfi"
            )
            .map_err(|_| Failure::Config)?;
        }
    }
    out.push_str(
        "export PATH=\"$BIN_DIR:/usr/local/bin:${PATH:-/usr/sbin:/usr/bin:/sbin:/bin}\"\n",
    );

    let mut directories = vec![data_dir.clone(), components_dir.clone(), bin_dir.clone()];
    if let Some(parent) = parent_remote(&setup_log) {
        directories.push(parent);
    }
    if let Some(cache) = &cache
        && let Some(parent) = parent_remote(cache)
    {
        directories.push(parent);
    }
    append_dir_setup(&mut out, &directories)?;

    if cache.is_some() {
        out.push_str(r##"if [ -n "${CACHE_FILE:-}" ] && [ -f "$CACHE_FILE" ] && [ ! -x "$BIN_DIR/strata" ]; then
  log "Restoring Strata cache"
  if tar -tf "$CACHE_FILE" >/dev/null 2>&1 && ! tar -tf "$CACHE_FILE" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
    tar -xf "$CACHE_FILE" -C /
  else
    log "Strata cache is unreadable or unsafe; ignoring"
  fi
fi
"##);
    }

    out.push_str(
        r##"DEFAULT_DATA="${HOME:-/root}/.local/share/strata"
mkdir -p "$(dirname "$DEFAULT_DATA")"
if [ -L "$DEFAULT_DATA" ]; then
  ln -sfn "$DATA_DIR" "$DEFAULT_DATA"
elif [ -d "$DEFAULT_DATA" ]; then
  if [ -z "$(ls -A "$DATA_DIR" 2>/dev/null)" ]; then
    cp -a "$DEFAULT_DATA"/. "$DATA_DIR"/
  fi
  mv -- "$DEFAULT_DATA" "$DEFAULT_DATA.before-native.$$"
  ln -s "$DATA_DIR" "$DEFAULT_DATA"
elif [ -e "$DEFAULT_DATA" ]; then
  die "$DEFAULT_DATA exists and is not a directory"
else
  ln -s "$DATA_DIR" "$DEFAULT_DATA"
fi

if [ ! -x "$BIN_DIR/strata" ]; then
  log "Installing Strata Terminal"
  INSTALLER=$(mktemp)
  curl -fsSL --connect-timeout 15 --max-time 120 \
    https://github.com/Niko1221/Strata/releases/latest/download/install.sh \
    -o "$INSTALLER"
  sh "$INSTALLER"
  rm -f -- "$INSTALLER"
fi
"$BIN_DIR/strata" --version || true
"##,
    );

    append_stop_for_start(&mut out, switching, port)?;
    append_array_assignment(&mut out, "STRATA_ARGS", &launch_args)?;
    out.push_str("log \"Launching Strata\"\n");
    out.push_str("\"$BIN_DIR/strata\" launch \"${STRATA_ARGS[@]}\"\n");
    writeln!(
        out,
        "if ! wait_model_api {} 3600 'Strata'; then",
        shell_quote(&port.to_string())
    )
    .map_err(|_| Failure::Config)?;
    out.push_str("  tail -n 40 \"$SETUP_LOG\" >&2 2>/dev/null || true\n  exit 1\nfi\n");
    writeln!(
        out,
        "warmup_chat {} {} 900",
        shell_quote(&port.to_string()),
        shell_quote(&warmup_fallback)
    )
    .map_err(|_| Failure::Config)?;

    if cache.is_some() {
        let data_rel = data_dir.trim_start_matches('/');
        let bin_rel = bin_dir.trim_start_matches('/');
        let data_rel = validate_relative_path(data_rel)?;
        let bin_rel = validate_relative_path(bin_rel)?;
        writeln!(
            out,
            "if [ -f \"$CACHE_FILE\" ]; then\n  log \"Strata cache already present\"\nelif [ -x \"$BIN_DIR/strata\" ]; then\n  CACHE_TMP=\"$CACHE_FILE.tmp\"\n  log \"Saving Strata runtime cache\"\n  if tar -cf \"$CACHE_TMP\" -C / {} {}; then\n    mv -- \"$CACHE_TMP\" \"$CACHE_FILE\"\n    log \"Strata cache saved\"\n  else\n    log \"Strata cache save failed (continuing)\"\n    rm -f -- \"$CACHE_TMP\"\n  fi\nfi",
            shell_quote(&data_rel),
            shell_quote(&bin_rel)
        )
        .map_err(|_| Failure::Config)?;
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// vLLM
// ---------------------------------------------------------------------------

fn vllm_script(
    root: &Path,
    profile_dir: &Path,
    config: &Config,
    switching: bool,
) -> Result<String> {
    let port = port(config, "VLLM_PORT")?;
    let model_dir = required_remote_path(config, "VLLM_MODEL_DIR")?;
    let models_dir = required_remote_path(config, "VLLM_MODELS_DIR")?;
    let log_file = remote_path(config, "VLLM_LOG", "/workspace/vllm-server.log")?;
    let setup_log = remote_path(config, "VLLM_SETUP_LOG", "/workspace/setup-vllm.log")?;
    let venv_dir = remote_path(config, "VLLM_VENV_DIR", "/opt/vllm-venv")?;
    let pip_cache = remote_path(config, "VLLM_PIP_CACHE", "/workspace/vllm/pip-cache")?;
    let manifest_name = required(config, "VLLM_MODELS_MANIFEST")?;
    let manifest = load_manifest(root, profile_dir, manifest_name)?;
    let served_model = token(config, "VLLM_SERVED_MODEL", None)?;
    let context = number(config, "VLLM_CONTEXT", None, 1, 100_000_000)?;
    let max_seqs = number(config, "VLLM_MAX_NUM_SEQS", Some("16"), 1, 1_000_000)?;
    let max_batched = number(
        config,
        "VLLM_MAX_BATCHED_TOKENS",
        Some("8192"),
        1,
        100_000_000,
    )?;
    let kv_dtype = {
        let value = trimmed(config, "VLLM_KV_CACHE_DTYPE")?;
        if value.is_empty() {
            None
        } else {
            Some(token(config, "VLLM_KV_CACHE_DTYPE", None)?)
        }
    };
    let moe_backend = {
        let value = trimmed(config, "VLLM_MOE_BACKEND")?;
        if value.is_empty() {
            None
        } else {
            Some(token(config, "VLLM_MOE_BACKEND", None)?)
        }
    };
    let pip_spec = {
        let value = defaulted(config, "VLLM_PIP_SPEC", "vllm")?;
        if value.starts_with('-') {
            return Err(Failure::Config);
        }
        value
    };
    let engram_json = {
        let value = trimmed(config, "VLLM_ENGRAM_JSON")?;
        if value.is_empty() {
            None
        } else {
            serde_json::from_str::<serde_json::Value>(value).map_err(|_| Failure::Config)?;
            Some(value.to_owned())
        }
    };
    let extra_args = parse_words(raw(config, "VLLM_EXTRA_ARGS")?)?;
    for arg in &extra_args {
        valid_control(arg)?;
    }

    let mut server_args: Vec<String> = vec![
        "serve".into(),
        model_dir.clone(),
        "--host".into(),
        "0.0.0.0".into(),
        "--port".into(),
        port.to_string(),
        "--served-model-name".into(),
        served_model.clone(),
        "--max-model-len".into(),
        context,
        "--max-num-seqs".into(),
        max_seqs,
        "--max-num-batched-tokens".into(),
        max_batched,
    ];
    if let Some(kv) = &kv_dtype {
        server_args.push("--kv-cache-dtype".into());
        server_args.push(kv.clone());
    }
    if let Some(backend) = &moe_backend {
        server_args.push("--moe-backend".into());
        server_args.push(backend.clone());
    }
    if let Some(engram) = &engram_json {
        server_args.push("--engram-config".into());
        server_args.push(engram.clone());
    }
    server_args.extend(extra_args);

    let models_txt = join_remote(&models_dir, "models.txt")?;
    let index_file = join_remote(&model_dir, "model.safetensors.index.json")?;

    let mut out = String::new();
    writeln!(
        out,
        "log {}",
        shell_quote(&format!("Setting up vLLM on port {port}"))
    )
    .map_err(|_| Failure::Config)?;
    writeln!(out, "MODEL_DIR={}", shell_quote(&model_dir)).map_err(|_| Failure::Config)?;
    writeln!(out, "MODELS_DIR={}", shell_quote(&models_dir)).map_err(|_| Failure::Config)?;
    writeln!(out, "LOG_FILE={}", shell_quote(&log_file)).map_err(|_| Failure::Config)?;
    writeln!(out, "SETUP_LOG={}", shell_quote(&setup_log)).map_err(|_| Failure::Config)?;
    writeln!(out, "VENV={}", shell_quote(&venv_dir)).map_err(|_| Failure::Config)?;
    writeln!(out, "PIP_CACHE={}", shell_quote(&pip_cache)).map_err(|_| Failure::Config)?;
    writeln!(out, "PORT={}", shell_quote(&port.to_string())).map_err(|_| Failure::Config)?;

    if !switching {
        out.push_str("NEED_START=1\n");
        out.push_str(
            r##"
for pid in $(listener_pids "$PORT" || true); do
  if is_target_proc "$(proc_cmdline "$pid")"; then
    SERVED=$(server_model_id "http://127.0.0.1:${PORT}/v1/models" || true)
"##,
        );
        writeln!(
            out,
            "    if [ -n \"$SERVED\" ] && [ \"$SERVED\" = {} ]; then",
            shell_quote(&served_model)
        )
        .map_err(|_| Failure::Config)?;
        out.push_str("      log \"vLLM already serving model $SERVED — skipping setup\"\n");
        out.push_str("      NEED_START=0\n      break\n    fi\n  fi\ndone\n");
    } else {
        out.push_str("NEED_START=1\n");
    }

    out.push_str("if [ \"$NEED_START\" = \"1\" ]; then\n");
    out.push_str(
        "  export PATH=\"$VENV/bin:/usr/local/bin:${PATH:-/usr/sbin:/usr/bin:/sbin:/bin}\"\n",
    );
    let mut directories = vec![
        model_dir.clone(),
        models_dir.clone(),
        pip_cache.clone(),
        venv_dir.clone(),
    ];
    if let Some(parent) = parent_remote(&log_file) {
        directories.push(parent);
    }
    if let Some(parent) = parent_remote(&setup_log) {
        directories.push(parent);
    }
    append_dir_setup(&mut out, &directories)?;
    manifest_fetch_functions(&mut out)?;
    writeln!(out, "  : > {}", shell_quote(&models_txt)).map_err(|_| Failure::Config)?;
    for entry in &manifest {
        writeln!(
            out,
            "  printf '%s\\n' {} >> {}",
            shell_quote(&format!("{}  {}", entry.file, entry.url)),
            shell_quote(&models_txt)
        )
        .map_err(|_| Failure::Config)?;
        writeln!(
            out,
            "  fetch_file {} {}",
            shell_quote(&entry.file),
            shell_quote(&entry.url)
        )
        .map_err(|_| Failure::Config)?;
    }
    writeln!(
        out,
        "  if [ ! -f {} ]; then die {}; fi",
        shell_quote(&index_file),
        shell_quote(&format!("Model index is missing: {index_file}"))
    )
    .map_err(|_| Failure::Config)?;

    out.push_str(
        r##"  if [ ! -x "$VENV/bin/vllm" ]; then
    log "Installing vLLM in $VENV"
    python3 -m venv "$VENV"
    "$VENV/bin/python" -m pip install --upgrade pip
"##,
    );
    writeln!(
        out,
        "    \"$VENV/bin/python\" -m pip install --cache-dir \"$PIP_CACHE\" {}",
        shell_quote(&pip_spec)
    )
    .map_err(|_| Failure::Config)?;
    out.push_str("  fi\n");
    out.push_str("  VLLM_VERSION_LINE=$(\"$VENV/bin/vllm\" --version 2>&1 | head -n 1 || true)\n");
    out.push_str("  log \"vLLM version: ${VLLM_VERSION_LINE:-unknown}\"\n");

    if switching {
        out.push_str("  stop_all_managed_engines\n");
    } else {
        out.push_str("  stop_target_engine_processes\n");
    }
    writeln!(out, "  wait_port_free {}", shell_quote(&port.to_string()))
        .map_err(|_| Failure::Config)?;

    append_array_assignment(&mut out, "VLLM_ARGS", &server_args)?;
    out.push_str("  log \"Starting vLLM server on port $PORT\"\n");
    out.push_str("  setsid env VLLM_LOGGING_LEVEL=INFO \"$VENV/bin/vllm\" \"${VLLM_ARGS[@]}\" > \"$LOG_FILE\" 2>&1 < /dev/null &\n");
    out.push_str("  SERVER_PID=$!\n");
    out.push_str(
        r##"  sleep 5
  if ! pid_alive "$SERVER_PID"; then
    echo "ERROR: vLLM exited during startup; log tail:" >&2
    tail -n 40 "$LOG_FILE" >&2 2>/dev/null || true
    exit 1
  fi
  log "vLLM server started"
fi
"##,
    );

    writeln!(
        out,
        "if ! wait_model_api {} 3600 'vLLM'; then",
        shell_quote(&port.to_string())
    )
    .map_err(|_| Failure::Config)?;
    out.push_str("  tail -n 40 \"$SETUP_LOG\" >&2 2>/dev/null || true\n");
    out.push_str("  tail -n 40 \"$LOG_FILE\" >&2 2>/dev/null || true\n  exit 1\nfi\n");
    writeln!(
        out,
        "warmup_chat {} {} 1800",
        shell_quote(&port.to_string()),
        shell_quote(&served_model)
    )
    .map_err(|_| Failure::Config)?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn config(pairs: &[(&str, &str)]) -> Config {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    fn vllm_profile(dir: &Path) -> Config {
        fs::write(
            dir.join("vllm-models.txt"),
            "config.json  https://example.com/config.json\n",
        )
        .unwrap();
        config(&[
            ("POD_NAME", "demo"),
            ("VOLUME_NAME", "volume"),
            ("DATA_CENTER_ID", "EU-RO-1"),
            ("GPU_ID", "NVIDIA RTX 4090"),
            ("TEMPLATE_ID", "template"),
            ("VOLUME_SIZE_GB", "100"),
            ("CONTAINER_DISK_GB", "50"),
            ("POD_PORTS", "8080/http,22/tcp"),
            ("VLLM_PORT", "8080"),
            ("VLLM_MODEL_DIR", "/workspace/models/demo"),
            ("VLLM_MODELS_DIR", "/workspace/models"),
            ("VLLM_MODELS_MANIFEST", "vllm-models.txt"),
            ("VLLM_SERVED_MODEL", "demo"),
            ("VLLM_CONTEXT", "8192"),
        ])
    }

    #[test]
    fn shell_quote_handles_single_quotes() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("$(touch x)"), "'$(touch x)'");
    }

    #[test]
    fn word_parser_does_not_expand_shell_syntax() {
        let words = parse_words("--alias demo --flag $(touch /tmp/x) '{\"a\":true}'").unwrap();
        assert_eq!(
            words,
            vec![
                "--alias",
                "demo",
                "--flag",
                "$(touch",
                "/tmp/x)",
                "{\"a\":true}"
            ]
        );
        assert!(parse_words("'unterminated").is_err());
    }

    #[test]
    fn path_validation_rejects_traversal_and_relative_paths() {
        assert!(validate_remote_path("/workspace/models").is_ok());
        assert!(validate_remote_path("workspace/models").is_err());
        assert!(validate_remote_path("/workspace/../etc").is_err());
        assert!(validate_remote_path("/").is_err());
        assert!(validate_remote_path("/workspace//x").is_err());
        assert!(validate_remote_path("/workspace/ok with space").is_ok());
    }

    #[test]
    fn ollama_never_deletes_legacy_or_removed_models() {
        let root = tempdir().unwrap();
        let profile = root.path().join("conf/demo");
        fs::create_dir_all(&profile).unwrap();
        let cfg = config(&[
            ("OLLAMA_PORT", "8080"),
            ("OLLAMA_PULL_MODELS", "keep-model"),
            ("OLLAMA_REMOVE_MODELS", "old-model"),
            ("CLEANUP_LEGACY", "1"),
            (
                "LEGACY_CLEANUP",
                "/workspace/models/old.gguf /workspace/llama.cpp",
            ),
        ]);
        let script = setup(root.path(), &profile, &cfg, false).unwrap();
        assert!(!script.contains("old-model"));
        assert!(!script.contains("old.gguf"));
        assert!(!script.contains("/workspace/llama.cpp"));
        assert!(!script.contains("Removing"));
        assert!(!script.contains("OLLAMA_BIN\" rm"));
        assert!(script.contains("pull"));
        assert!(script.contains("keep-model"));
    }

    #[test]
    fn missing_or_unsupported_config_is_rejected() {
        let dir = tempdir().unwrap();
        assert!(setup(dir.path(), dir.path(), &Config::new(), false).is_err());
        assert_eq!(
            setup(dir.path(), dir.path(), &Config::new(), false).unwrap_err(),
            Failure::Config
        );
        let mut cfg = vllm_profile(dir.path());
        cfg.remove("VLLM_MODEL_DIR");
        assert_eq!(
            setup(dir.path(), dir.path(), &cfg, false).unwrap_err(),
            Failure::Config
        );
    }

    #[test]
    fn switching_requires_explicit_inplace_configuration() {
        let dir = tempdir().unwrap();
        let cfg = vllm_profile(dir.path());
        assert_eq!(
            setup(dir.path(), dir.path(), &cfg, true).unwrap_err(),
            Failure::Config
        );
        let mut cfg = cfg;
        cfg.insert("INPLACE_SWITCH".into(), "1".into());
        let script = setup(dir.path(), dir.path(), &cfg, true).unwrap();
        assert!(script.contains("stop_all_managed_engines"));
        let plain = setup(dir.path(), dir.path(), &cfg, false).unwrap();
        assert!(!plain.contains("stop_all_managed_engines"));
        assert!(!plain.contains("is_managed_engine_cmd"));
    }

    #[test]
    fn vllm_script_quotes_malicious_arguments() {
        let dir = tempdir().unwrap();
        let mut cfg = vllm_profile(dir.path());
        cfg.insert(
            "VLLM_EXTRA_ARGS".into(),
            "--flag $(touch /tmp/pwned) `id`".into(),
        );
        cfg.insert("VLLM_ENGRAM_JSON".into(), "{\"cpu_offload\":true}".into());
        let script = setup(dir.path(), dir.path(), &cfg, false).unwrap();
        assert!(script.contains("'$(touch'"));
        assert!(script.contains("'/tmp/pwned)'"));
        assert!(script.contains("'`id`'"));
        assert!(script.contains("--engram-config"));
        assert!(script.contains("model.safetensors.index.json"));
        assert!(script.contains("warmup_chat"));
        assert!(!script.contains("pkill"));
        assert!(!script.contains("systemd"));
    }

    #[test]
    fn manifest_traversal_is_rejected() {
        let root = tempdir().unwrap();
        let profile = root.path().join("conf/demo");
        fs::create_dir_all(&profile).unwrap();
        fs::write(
            profile.join("vllm-models.txt"),
            "../outside  https://example.com/file\n",
        )
        .unwrap();
        let cfg = config(&[
            ("VLLM_PORT", "8080"),
            ("VLLM_MODEL_DIR", "/workspace/models/demo"),
            ("VLLM_MODELS_DIR", "/workspace/models"),
            ("VLLM_MODELS_MANIFEST", "vllm-models.txt"),
            ("VLLM_SERVED_MODEL", "demo"),
            ("VLLM_CONTEXT", "8192"),
        ]);
        assert_eq!(
            setup(root.path(), &profile, &cfg, false).unwrap_err(),
            Failure::Config
        );
    }

    #[test]
    fn manifest_can_fall_back_to_project_root() {
        let root = tempdir().unwrap();
        let profile = root.path().join("conf/demo");
        fs::create_dir_all(&profile).unwrap();
        fs::write(
            root.path().join("vllm-models.txt"),
            "config.json  https://example.com/config.json\n",
        )
        .unwrap();
        let cfg = config(&[
            ("VLLM_PORT", "8080"),
            ("VLLM_MODEL_DIR", "/workspace/models/demo"),
            ("VLLM_MODELS_DIR", "/workspace/models"),
            ("VLLM_MODELS_MANIFEST", "vllm-models.txt"),
            ("VLLM_SERVED_MODEL", "demo"),
            ("VLLM_CONTEXT", "8192"),
        ]);
        let script = setup(root.path(), &profile, &cfg, false).unwrap();
        assert!(script.contains("https://example.com/config.json"));
    }

    #[test]
    fn all_bundled_engines_generate_scripts() {
        let root = tempdir().unwrap();
        let profile = root.path().join("conf/demo");
        fs::create_dir_all(&profile).unwrap();
        fs::write(
            profile.join("llamacpp-models.txt"),
            "model.gguf  https://example.com/model.gguf\n",
        )
        .unwrap();
        fs::write(
            profile.join("vllm-models.txt"),
            "config.json  https://example.com/config.json\n",
        )
        .unwrap();
        fs::write(
            profile.join("moe-cache.env"),
            "MOE_CACHE_MIB=5568\nMOE_CACHE_CPU_SHARE=0\n",
        )
        .unwrap();

        let ollama = config(&[
            ("OLLAMA_PORT", "8080"),
            ("OLLAMA_PULL_MODELS", "qwen3.8:27b"),
            ("OLLAMA_QWEN_BASE", "qwen3.8:27b"),
            ("OLLAMA_QWEN_MODEL", "qwen3.8"),
            ("OLLAMA_ALIASES", "qwen=qwen3.8"),
        ]);
        let script = setup(root.path(), &profile, &ollama, false).unwrap();
        assert!(script.contains("ollama-linux-amd64.tar.zst"));
        assert!(script.contains("ollama"));
        assert!(script.contains("api/generate"));
        assert!(!script.contains("systemd"));

        let llama = config(&[
            ("LLAMACPP_PORT", "8080"),
            ("LLAMACPP_DIR", "/workspace/llamacpp"),
            ("LLAMACPP_BUILD", "b12532"),
            ("LLAMACPP_BIN_DIR", "/workspace/llamacpp/bin/b12532"),
            ("LLAMACPP_MODELS_DIR", "/workspace/llamacpp/models"),
            ("LLAMACPP_LOG", "/workspace/llamacpp-server.log"),
            ("LLAMACPP_MODELS_MANIFEST", "llamacpp-models.txt"),
            ("LLAMACPP_MODEL", "model.gguf"),
            ("LLAMACPP_CTX", "131072"),
            ("LLAMACPP_GPU_LAYERS", "999"),
            ("LLAMACPP_THREADS", "8"),
            ("LLAMACPP_PARALLEL", "1"),
            ("LLAMACPP_FIT_TARGET", "512"),
            ("LLAMACPP_KV_TYPE", "q8_0"),
            ("LLAMACPP_LOAD_MODE", "auto"),
            ("LLAMACPP_CPU_MOE", "1"),
            ("LLAMACPP_EXTRA_ARGS", "--jinja -fa on --alias demo"),
            (
                "LLAMACPP_RELEASE_URL",
                "https://github.com/ggml-org/llama.cpp/releases/download/b12532",
            ),
            (
                "LLAMACPP_BIN_TARBALL",
                "llama-b12532-bin-ubuntu-cuda-12.8-x64.tar.gz",
            ),
            ("LLAMACPP_FETCH_CUDART", "0"),
        ]);
        let script = setup(root.path(), &profile, &llama, false).unwrap();
        assert!(script.contains("llama-server"));
        assert!(script.contains("--moe-cache-mib"));
        assert!(script.contains("--alias"));
        assert!(script.contains("/completion"));
        assert!(!script.contains("pkill"));

        let strata = config(&[
            ("STRATA_PORT", "8080"),
            ("STRATA_DATA_DIR", "/opt/strata-data"),
            ("STRATA_COMPONENTS_DIR", "/opt/strata-data/components"),
            ("STRATA_BIN_DIR", "/opt/strata-bin"),
            ("STRATA_SETUP_LOG", "/workspace/setup-strata.log"),
            ("STRATA_CACHE", "/workspace/strata-cache.tar"),
            ("STRATA_MODELS_DIR", "/workspace/llamacpp/models"),
            (
                "STRATA_LAUNCH_ARGS",
                "--model-path /workspace/llamacpp/models --port 8080 --data-dir /opt/strata-data --yes",
            ),
        ]);
        let script = setup(root.path(), &profile, &strata, false).unwrap();
        assert!(script.contains("strata"));
        assert!(script.contains("launch"));
        assert!(script.contains("warmup_chat"));
        assert!(script.contains("STRATA_ALLOWED_HOSTS"));

        let vllm = vllm_profile(&profile);
        let script = setup(root.path(), &profile, &vllm, false).unwrap();
        assert!(script.contains("vllm"));
        assert!(script.contains("/opt/vllm-venv"));
        assert!(script.contains("pip install"));
        assert!(script.contains("warmup_chat"));
    }
}
