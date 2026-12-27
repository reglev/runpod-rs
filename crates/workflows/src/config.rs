//! Parse project `config.env` files as data.
//!
//! This is deliberately not a shell: values are never sourced or executed, no
//! environment variables are read, and command substitution/backticks stay
//! literal text. Only simple assignments, quoting, comments, continued lines and
//! references to earlier variables are understood. Secret-looking keys are
//! removed from the returned map, and expansion is memory-bounded.

use crate::Failure;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};

const MAX_CONFIG_BYTES: usize = 1024 * 1024;
const MAX_VALUE_BYTES: usize = 1024 * 1024;
const MAX_TOTAL_VALUE_BYTES: usize = 4 * 1024 * 1024;

/// Load and parse a configuration file as plain data.
pub(super) fn load(path: &Path) -> Result<BTreeMap<String, String>, Failure> {
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(Failure::Config);
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|_| Failure::Config)?;
    if !metadata.file_type().is_file() || metadata.len() > MAX_CONFIG_BYTES as u64 {
        return Err(Failure::Config);
    }
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| {
            file.take((MAX_CONFIG_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
        })
        .map_err(|_| Failure::Config)?;
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(Failure::Config);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| Failure::Config)?;
    parse(text)
}

fn parse(input: &str) -> Result<BTreeMap<String, String>, Failure> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let chars: Vec<char> = normalized.chars().collect();
    let mut index = 0;
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    let mut secrets: BTreeSet<String> = BTreeSet::new();
    let mut total_value_bytes = 0usize;

    while index < chars.len() {
        while index < chars.len() && matches!(chars[index], ' ' | '\t') {
            index += 1;
        }
        if index >= chars.len() {
            break;
        }
        if chars[index] == '\n' {
            index += 1;
            continue;
        }
        if chars[index] == '#' {
            skip_line(&chars, &mut index);
            continue;
        }
        if keyword_at(&chars, index, "export")
            && index + 6 < chars.len()
            && matches!(chars[index + 6], ' ' | '\t')
        {
            index += 6;
            while index < chars.len() && matches!(chars[index], ' ' | '\t') {
                index += 1;
            }
        }
        if index >= chars.len() {
            break;
        }
        if !is_ident_start(chars[index]) {
            skip_line(&chars, &mut index);
            continue;
        }
        let key_start = index;
        index += 1;
        while index < chars.len() && is_ident_continue(chars[index]) {
            index += 1;
        }
        if index >= chars.len() || chars[index] != '=' {
            skip_line(&chars, &mut index);
            continue;
        }
        let key: String = chars[key_start..index].iter().collect();
        index += 1;
        let (value, next) = parse_value(&chars, index, &values, &secrets)?;
        index = next;
        if is_secret_key(&key) {
            secrets.insert(key.clone());
        } else {
            secrets.remove(&key);
        }
        if let Some(previous) = values.insert(key.clone(), value) {
            total_value_bytes = total_value_bytes.saturating_sub(previous.len());
        }
        let current = values.get(&key).map_or(0, String::len);
        total_value_bytes = total_value_bytes
            .checked_add(current)
            .ok_or(Failure::Config)?;
        if total_value_bytes > MAX_TOTAL_VALUE_BYTES {
            return Err(Failure::Config);
        }
    }

    values.retain(|key, _| !secrets.contains(key));
    Ok(values)
}

fn skip_line(chars: &[char], index: &mut usize) {
    while *index < chars.len() && chars[*index] != '\n' {
        *index += 1;
    }
    if *index < chars.len() {
        *index += 1;
    }
}

fn keyword_at(chars: &[char], index: usize, keyword: &str) -> bool {
    index + keyword.len() <= chars.len()
        && chars[index..index + keyword.len()]
            .iter()
            .copied()
            .eq(keyword.chars())
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn push_char(output: &mut String, ch: char) -> Result<(), Failure> {
    if output.len().saturating_add(ch.len_utf8()) > MAX_VALUE_BYTES {
        return Err(Failure::Config);
    }
    output.push(ch);
    Ok(())
}

fn push_text(output: &mut String, text: &str) -> Result<(), Failure> {
    if output.len().saturating_add(text.len()) > MAX_VALUE_BYTES {
        return Err(Failure::Config);
    }
    output.push_str(text);
    Ok(())
}

fn parse_value(
    chars: &[char],
    start: usize,
    values: &BTreeMap<String, String>,
    secrets: &BTreeSet<String>,
) -> Result<(String, usize), Failure> {
    let mut index = start;
    while index < chars.len() && matches!(chars[index], ' ' | '\t') {
        index += 1;
    }
    let mut output = String::new();
    let mut protected_len = 0usize;
    let mut whitespace_before = false;

    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '\n' => {
                index += 1;
                break;
            }
            ' ' | '\t' => {
                push_char(&mut output, ch)?;
                whitespace_before = true;
                index += 1;
            }
            '#' if whitespace_before => {
                skip_line(chars, &mut index);
                break;
            }
            '\'' => {
                index += 1;
                loop {
                    if index >= chars.len() {
                        return Err(Failure::Config);
                    }
                    if chars[index] == '\'' {
                        index += 1;
                        break;
                    }
                    push_char(&mut output, chars[index])?;
                    index += 1;
                }
                protected_len = output.len();
                whitespace_before = false;
            }
            '"' => {
                index += 1;
                loop {
                    if index >= chars.len() {
                        return Err(Failure::Config);
                    }
                    match chars[index] {
                        '"' => {
                            index += 1;
                            break;
                        }
                        '\\' => {
                            if index + 1 >= chars.len() {
                                push_char(&mut output, '\\')?;
                                index += 1;
                            } else {
                                let next = chars[index + 1];
                                match next {
                                    '\n' => {
                                        index += 2;
                                    }
                                    '"' | '\\' | '$' | '`' => {
                                        push_char(&mut output, next)?;
                                        index += 2;
                                    }
                                    _ => {
                                        push_char(&mut output, '\\')?;
                                        push_char(&mut output, next)?;
                                        index += 2;
                                    }
                                }
                            }
                        }
                        '$' => {
                            let remaining = MAX_VALUE_BYTES - output.len();
                            let (expanded, next) =
                                expand(chars, index, values, secrets, remaining)?;
                            if !expanded.is_empty() {
                                push_text(&mut output, &expanded)?;
                            }
                            index = next;
                        }
                        _ => {
                            push_char(&mut output, chars[index])?;
                            index += 1;
                        }
                    }
                }
                protected_len = output.len();
                whitespace_before = false;
            }
            '\\' => {
                if index + 1 < chars.len() {
                    if chars[index + 1] == '\n' {
                        index += 2;
                    } else {
                        push_char(&mut output, chars[index + 1])?;
                        index += 2;
                        protected_len = output.len();
                        whitespace_before = false;
                    }
                } else {
                    push_char(&mut output, '\\')?;
                    index += 1;
                    protected_len = output.len();
                    whitespace_before = false;
                }
            }
            '$' => {
                let remaining = MAX_VALUE_BYTES - output.len();
                let (expanded, next) = expand(chars, index, values, secrets, remaining)?;
                if !expanded.is_empty() {
                    push_text(&mut output, &expanded)?;
                    protected_len = output.len();
                    whitespace_before = false;
                }
                index = next;
            }
            _ => {
                push_char(&mut output, ch)?;
                index += 1;
                protected_len = output.len();
                whitespace_before = false;
            }
        }
    }
    output.truncate(protected_len);
    Ok((output, index))
}

fn expand(
    chars: &[char],
    index: usize,
    values: &BTreeMap<String, String>,
    secrets: &BTreeSet<String>,
    remaining: usize,
) -> Result<(String, usize), Failure> {
    debug_assert_eq!(chars[index], '$');
    let len = chars.len();
    if index + 1 < len && chars[index + 1] == '{' {
        let name_start = index + 2;
        if name_start < len && is_ident_start(chars[name_start]) {
            let mut end = name_start + 1;
            while end < len && is_ident_continue(chars[end]) {
                end += 1;
            }
            if end < len && chars[end] == '}' {
                let name: String = chars[name_start..end].iter().collect();
                if let Some(value) = values.get(&name) {
                    if secrets.contains(&name) {
                        return Ok((String::new(), end + 1));
                    }
                    if value.len() > remaining {
                        return Err(Failure::Config);
                    }
                    return Ok((value.clone(), end + 1));
                }
                let literal_len = end + 1 - index;
                if literal_len > remaining {
                    return Err(Failure::Config);
                }
                let literal: String = chars[index..=end].iter().collect();
                return Ok((literal, end + 1));
            }
        }
        if remaining < 1 {
            return Err(Failure::Config);
        }
        return Ok(("$".to_owned(), index + 1));
    }
    if index + 1 < len && is_ident_start(chars[index + 1]) {
        let name_start = index + 1;
        let mut end = name_start + 1;
        while end < len && is_ident_continue(chars[end]) {
            end += 1;
        }
        let name: String = chars[name_start..end].iter().collect();
        if let Some(value) = values.get(&name) {
            if secrets.contains(&name) {
                return Ok((String::new(), end));
            }
            if value.len() > remaining {
                return Err(Failure::Config);
            }
            return Ok((value.clone(), end));
        }
        let literal_len = end - index;
        if literal_len > remaining {
            return Err(Failure::Config);
        }
        let literal: String = chars[index..end].iter().collect();
        return Ok((literal, end));
    }
    if remaining < 1 {
        return Err(Failure::Config);
    }
    Ok(("$".to_owned(), index + 1))
}

fn is_secret_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.contains("PASSWD")
        || upper.contains("CREDENTIAL")
        || upper.contains("PRIVATE_KEY")
        || upper.contains("API_KEY")
        || upper.contains("ACCESS_KEY")
        || upper.contains("AUTH_TOKEN")
        || upper.contains("BEARER")
    {
        return true;
    }
    upper.split('_').any(|part| {
        matches!(
            part,
            "TOKEN"
                | "PASSWORD"
                | "PASSWD"
                | "SECRET"
                | "KEY"
                | "CREDENTIAL"
                | "CREDENTIALS"
                | "AUTH"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn write_temp(name: &str, body: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, body).unwrap();
        (dir, path)
    }

    fn parse_ok(text: &str) -> BTreeMap<String, String> {
        parse(text).unwrap()
    }

    #[test]
    fn parses_quotes_comments_export_crlf_and_multiline() {
        let values = parse_ok(concat!(
            "\u{feff}# comment\r\n",
            "PLAIN=value # trailing comment\r\n",
            "export EXPORTED='single # not comment'\r\n",
            "DOUBLE=\"double # not comment\" # comment\r\n",
            "HASH=unquoted#hash\r\n",
            "SPACED=\"  interior  \"\r\n",
            "TRIM=  trimmed value  \r\n",
            "ESCAPED=\"line\\nwith \\\"quotes\\\" and \\$literal\"\r\n",
            "SINGLE_MULTI='first line\nsecond line'\n",
            "DOUBLE_MULTI=\"first line\nsecond line\"\n",
            "CONTINUED=one\\\n two\n",
            "QUOTED_CONTINUED=\"one\\\ntwo\"\n",
            "EMPTY=\"\"\n",
            "UNQUOTED_ESCAPE=hello\\ world\n",
            "MALFORMED LINE\n",
            "9BAD=value\n",
            "NO_EQUALS\n",
        ));
        assert_eq!(values["PLAIN"], "value");
        assert_eq!(values["EXPORTED"], "single # not comment");
        assert_eq!(values["DOUBLE"], "double # not comment");
        assert_eq!(values["HASH"], "unquoted#hash");
        assert_eq!(values["SPACED"], "  interior  ");
        assert_eq!(values["TRIM"], "trimmed value");
        assert_eq!(values["ESCAPED"], "line\\nwith \"quotes\" and $literal");
        assert_eq!(values["SINGLE_MULTI"], "first line\nsecond line");
        assert_eq!(values["DOUBLE_MULTI"], "first line\nsecond line");
        assert_eq!(values["CONTINUED"], "one two");
        assert_eq!(values["QUOTED_CONTINUED"], "onetwo");
        assert_eq!(values["EMPTY"], "");
        assert_eq!(values["UNQUOTED_ESCAPE"], "hello world");
        assert!(!values.contains_key("MALFORMED"));
        assert!(!values.contains_key("9BAD"));
        assert!(!values.contains_key("NO_EQUALS"));
    }

    #[test]
    fn expands_only_earlier_config_variables_and_never_environment() {
        let values = parse_ok(concat!(
            "CACHE=/workspace/cache\n",
            "TARBALL=\"$CACHE/file.tar.zst\"\n",
            "NESTED=\"${TARBALL}.meta\"\n",
            "SINGLE='$CACHE/literal'\n",
            "UNKNOWN=\"$HOME/.config\"\n",
            "BRACE_UNKNOWN=\"${NOT_DEFINED}/x\"\n",
            "DOLLAR=\"$$ $1 $(command) `tick`\"\n",
            "LATER=\"$AFTER\"\n",
            "AFTER=late\n",
            "REMOVE=\"${CACHE}\"\n",
        ));
        assert_eq!(values["TARBALL"], "/workspace/cache/file.tar.zst");
        assert_eq!(values["NESTED"], "/workspace/cache/file.tar.zst.meta");
        assert_eq!(values["SINGLE"], "$CACHE/literal");
        assert_eq!(values["UNKNOWN"], "$HOME/.config");
        assert_eq!(values["BRACE_UNKNOWN"], "${NOT_DEFINED}/x");
        assert_eq!(values["DOLLAR"], "$$ $1 $(command) `tick`");
        assert_eq!(values["LATER"], "$AFTER");
        assert_eq!(values["AFTER"], "late");
        assert_eq!(values["REMOVE"], "/workspace/cache");
    }

    #[test]
    fn bounds_repeated_expansion_growth() {
        let mut body = String::from("A0=0123456789abcdef\n");
        for i in 1..=24 {
            body.push_str(&format!("A{i}=\"$A{}$A{}\"\n", i - 1, i - 1));
        }
        assert!(matches!(parse(&body), Err(Failure::Config)));
    }

    #[test]
    fn filters_secret_keys_and_never_leaks_them_through_references() {
        let values = parse_ok(concat!(
            "HF_TOKEN=hf_secret_value\n",
            "CIVITAI_TOKEN='civitai-secret'\n",
            "VLLM_API_KEY=api-secret\n",
            "CLIENT_SECRET=client-secret\n",
            "DB_PASSWORD=password-secret\n",
            "SSH_PRIVATE_KEY=private-key-secret\n",
            "SIGNING_KEY=signing-secret\n",
            "BASIC_AUTH=auth-secret\n",
            "PUBLIC_URL=\"https://example.test/$HF_TOKEN\"\n",
            "PUBLIC_VALUE=visible\n",
            "VLLM_EXTRA_ARGS=\"--flag visible\"\n",
            "AUTH_TOKEN=token-secret\n",
            "CREDENTIALS=credentials-secret\n",
            "BEARER_TOKEN=bearear-secret\n",
        ));
        for key in [
            "HF_TOKEN",
            "CIVITAI_TOKEN",
            "VLLM_API_KEY",
            "CLIENT_SECRET",
            "DB_PASSWORD",
            "SSH_PRIVATE_KEY",
            "SIGNING_KEY",
            "BASIC_AUTH",
            "AUTH_TOKEN",
            "CREDENTIALS",
            "BEARER_TOKEN",
        ] {
            assert!(!values.contains_key(key), "{key} must be filtered");
        }
        assert_eq!(values["PUBLIC_URL"], "https://example.test/");
        assert_eq!(values["PUBLIC_VALUE"], "visible");
        assert_eq!(values["VLLM_EXTRA_ARGS"], "--flag visible");
        let debug = format!("{values:?}");
        assert!(!debug.contains("secret"));
    }

    #[test]
    fn parses_inline_vllm_and_comfyui_style_fixture() {
        let values = parse_ok(concat!(
            "VLLM_MODEL_REPO=\"nvidia/Qwen3.8-Flash-Next-NVFP4\"\n",
            "VLLM_MODELS_DIR=\"/workspace/vllm/models\"\n",
            "VLLM_MODEL_DIR=\"$VLLM_MODELS_DIR/qwen38-flash-next-nvfp4\"\n",
            "VLLM_ENGRAM_JSON='{\"cpu_offload\":true}'\n",
            "VLLM_EXTRA_ARGS=\"--enable-prefix-caching --tool-call-parser qwen3_coder\"\n",
            "COMFYUI_PORT=8188\n",
            "COMFYUI_MODELS_DIR=\"/workspace/runpod-slim/ComfyUI/models\"\n",
            "COMFYUI_OUTPUT_TMP_DIR=\"/root/comfy-output\"\n",
            "CUSTOM_NODES=\"https://github.com/example/node.git\"\n",
            "OPENCODE_CONFIG_PATH=\"$HOME/.config/opencode/opencode.jsonc\"\n",
        ));
        assert_eq!(
            values["VLLM_MODEL_DIR"],
            "/workspace/vllm/models/qwen38-flash-next-nvfp4"
        );
        assert_eq!(values["VLLM_ENGRAM_JSON"], "{\"cpu_offload\":true}");
        assert!(values["VLLM_EXTRA_ARGS"].contains("--tool-call-parser qwen3_coder"));
        assert_eq!(values["COMFYUI_PORT"], "8188");
        assert_eq!(values["COMFYUI_OUTPUT_TMP_DIR"], "/root/comfy-output");
        assert_eq!(
            values["CUSTOM_NODES"],
            "https://github.com/example/node.git"
        );
        assert_eq!(
            values["OPENCODE_CONFIG_PATH"],
            "$HOME/.config/opencode/opencode.jsonc"
        );
    }

    #[test]
    fn loads_regular_files_and_rejects_errors() {
        let (_dir, path) = write_temp("config.env", b"export A='1'\nB=\"$A-2\"\r\n");
        let values = load(&path).unwrap();
        assert_eq!(values["A"], "1");
        assert_eq!(values["B"], "1-2");

        let missing = path.parent().unwrap().join("missing.env");
        assert!(matches!(load(&missing), Err(Failure::Config)));

        let (_dir2, bad) = write_temp("bad.env", b"OPEN='unterminated\n");
        assert!(matches!(load(&bad), Err(Failure::Config)));

        let (_dir3, invalid) = write_temp("invalid.env", b"A=\xff\n");
        assert!(matches!(load(&invalid), Err(Failure::Config)));

        let (_dir4, huge) = write_temp("huge.env", &vec![b'a'; MAX_CONFIG_BYTES + 1]);
        assert!(matches!(load(&huge), Err(Failure::Config)));

        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(load(dir.path()), Err(Failure::Config)));
    }

    #[test]
    fn rejects_parent_traversal_in_config_path() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("conf").join("demo");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("config.env"), b"A=1\n").unwrap();
        let traversal = nested.join("..").join("demo").join("config.env");
        assert!(matches!(load(&traversal), Err(Failure::Config)));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_config_file() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.env");
        std::fs::write(&target, b"A=1\n").unwrap();
        let link = dir.path().join("link.env");
        symlink(&target, &link).unwrap();
        assert!(matches!(load(&link), Err(Failure::Config)));
    }
}
