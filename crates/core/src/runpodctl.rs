//! Read the runpodctl API key on demand. Never write to the CLI configuration.
use crate::vault::Secret;
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Debug)]
pub enum Error {
    Unreadable,
    Invalid,
}

#[derive(Deserialize)]
struct Config {
    #[serde(rename = "apikey", alias = "apiKey", alias = "api_key")]
    api_key: String,
}

fn path() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".runpod").join("config.toml"))
}

pub fn available() -> bool {
    path().is_some_and(|file| file.is_file())
}

fn read_key(file: &Path) -> Result<Secret, Error> {
    if !file.is_file() {
        return Err(Error::Unreadable);
    }
    let source = Zeroizing::new(fs::read_to_string(file).map_err(|_| Error::Unreadable)?);
    // Parser diagnostics can contain the entire input line, including the token.
    let config: Config = toml::from_str(&source).map_err(|_| Error::Invalid)?;
    let key = Secret::new(config.api_key);
    if key.expose().is_empty() || key.expose().chars().any(char::is_whitespace) {
        return Err(Error::Invalid);
    }
    Ok(key)
}

pub async fn load() -> Result<Secret, Error> {
    tokio::task::spawn_blocking(|| read_key(&path().ok_or(Error::Unreadable)?))
        .await
        .map_err(|_| Error::Unreadable)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reloads_cli_keys_without_modifying_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        for field in ["apikey", "apiKey", "api_key"] {
            let data =
                format!("{field} = 'test-{field}' # local\napiurl = 'https://example.invalid'\n");
            fs::write(&file, &data).unwrap();
            assert_eq!(read_key(&file).unwrap().expose(), format!("test-{field}"));
            assert_eq!(fs::read_to_string(&file).unwrap(), data);
        }
    }

    #[test]
    fn missing_empty_and_malformed_keys_do_not_expose_file_contents() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        assert!(matches!(read_key(&file), Err(Error::Unreadable)));
        for data in [
            "apikey = ''",
            "apikey = 'test-sensitive",
            "[other]\napikey = 'test-sensitive'",
        ] {
            fs::write(&file, data).unwrap();
            let error = read_key(&file).unwrap_err();
            assert!(matches!(error, Error::Invalid));
            assert!(!format!("{error:?}").contains("test-sensitive"));
        }
    }
}
