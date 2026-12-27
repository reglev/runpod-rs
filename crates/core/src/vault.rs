//! Only non-secret account metadata goes into the local index. The operating
//! system stores each token under a separate service/account pair.
use serde::{Deserialize, Serialize};
use std::{fmt, fs, io, path::Path, sync::Arc};
use zeroize::Zeroizing;

#[derive(Clone, Default)]
pub struct Secret(Arc<Zeroizing<String>>);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(Arc::new(Zeroizing::new(value)))
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Account {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Error {
    Unavailable,
    Missing,
    Index,
}

impl From<keyring::Error> for Error {
    fn from(error: keyring::Error) -> Self {
        match error {
            keyring::Error::NoEntry => Self::Missing,
            _ => Self::Unavailable,
        }
    }
}

fn entry(id: &str) -> Result<keyring::Entry, Error> {
    if id.is_empty() {
        return Err(Error::Index);
    }
    Ok(keyring::Entry::new("runpod-cockpit.runpod", id)?)
}

fn index_path() -> Result<std::path::PathBuf, Error> {
    Ok(dirs::config_dir()
        .ok_or(Error::Index)?
        .join("runpod-cockpit/accounts.json"))
}

fn read_index(path: &Path) -> Result<Vec<Account>, Error> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(Error::Index),
    };
    serde_json::from_slice(&bytes).map_err(|_| Error::Index)
}

fn write_index(path: &Path, accounts: &[Account]) -> Result<(), Error> {
    let parent = path.parent().ok_or(Error::Index)?;
    fs::create_dir_all(parent).map_err(|_| Error::Index)?;
    let file = tempfile::NamedTempFile::new_in(parent).map_err(|_| Error::Index)?;
    serde_json::to_writer_pretty(&file, accounts).map_err(|_| Error::Index)?;
    file.as_file().sync_all().map_err(|_| Error::Index)?;
    file.persist(path).map_err(|_| Error::Index)?;
    Ok(())
}

pub fn accounts() -> Result<Vec<Account>, Error> {
    read_index(&index_path()?)
}

// Native credential stores can display an unlock prompt. Keep them off the UI thread.
pub async fn load(id: String) -> Result<Secret, Error> {
    tokio::task::spawn_blocking(move || Ok(Secret::new(entry(&id)?.get_password()?)))
        .await
        .map_err(|_| Error::Unavailable)?
}

pub async fn save(account: Account, secret: Secret) -> Result<Vec<Account>, Error> {
    tokio::task::spawn_blocking(move || {
        let credential = entry(&account.id)?;
        save_entry(&index_path()?, &credential, account, &secret)
    })
    .await
    .map_err(|_| Error::Unavailable)?
}

fn save_entry(
    path: &Path,
    credential: &keyring::Entry,
    account: Account,
    secret: &Secret,
) -> Result<Vec<Account>, Error> {
    let mut list = read_index(path)?;
    let existing = list.iter().position(|a| a.id == account.id);
    let previous = match credential.get_password() {
        Err(keyring::Error::NoEntry) => None,
        Ok(value) => Some(Secret::new(value)),
        Err(error) => return Err(error.into()),
    };
    if existing.is_none() && previous.is_some() {
        // Never overwrite an unindexed credential after a config reset.
        return Err(Error::Index);
    }
    credential.set_password(secret.expose())?;
    if let Some(i) = existing {
        list[i] = account;
    } else {
        list.push(account);
    }
    if let Err(error) = write_index(path, &list) {
        if let Some(previous) = previous {
            credential.set_password(previous.expose())?;
        } else {
            credential.delete_credential()?;
        }
        return Err(error);
    }
    Ok(list)
}

pub async fn remove(id: String) -> Result<Vec<Account>, Error> {
    tokio::task::spawn_blocking(move || remove_entry(&index_path()?, &entry(&id)?, &id))
        .await
        .map_err(|_| Error::Unavailable)?
}

fn remove_entry(path: &Path, credential: &keyring::Entry, id: &str) -> Result<Vec<Account>, Error> {
    let mut list = read_index(path)?;
    if !list.iter().any(|a| a.id == id) {
        return Err(Error::Missing);
    }
    match credential.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => (),
        Err(error) => return Err(error.into()),
    }
    list.retain(|a| a.id != id);
    write_index(path, &list)?;
    Ok(list)
}

// Additional credentials (for example Runpod S3 keys) live separately from
// the account index so they never appear in a config file.
pub async fn load_named(service: &'static str, id: String) -> Result<Secret, Error> {
    tokio::task::spawn_blocking(move || {
        if id.is_empty() {
            return Err(Error::Index);
        }
        Ok(Secret::new(
            keyring::Entry::new(service, &id)?.get_password()?,
        ))
    })
    .await
    .map_err(|_| Error::Unavailable)?
}

pub async fn save_named(service: &'static str, id: String, secret: Secret) -> Result<(), Error> {
    tokio::task::spawn_blocking(move || {
        if id.is_empty() {
            return Err(Error::Index);
        }
        keyring::Entry::new(service, &id)?.set_password(secret.expose())?;
        Ok(())
    })
    .await
    .map_err(|_| Error::Unavailable)?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_and_removal_are_scoped_to_one_account() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let mock = || {
            keyring::Entry::new_with_credential(Box::new(keyring::mock::MockCredential::default()))
        };
        let (first, second) = (mock(), mock());
        let account = |id: &str| Account {
            id: id.into(),
            name: id.into(),
        };
        let key = |value: &str| Secret::new(value.into());
        save_entry(&path, &first, account("a"), &key("test-one")).unwrap();
        save_entry(&path, &second, account("b"), &key("test-two")).unwrap();
        let index = save_entry(&path, &first, account("a"), &key("test-replacement")).unwrap();
        assert_eq!(index.len(), 2);
        assert_eq!(first.get_password().unwrap(), "test-replacement");
        assert!(!fs::read_to_string(&path).unwrap().contains("test-"));
        assert_eq!(remove_entry(&path, &first, "a").unwrap(), [account("b")]);
        assert!(matches!(first.get_password(), Err(keyring::Error::NoEntry)));
        assert_eq!(second.get_password().unwrap(), "test-two");
    }

    #[test]
    fn index_contains_only_metadata_and_rejects_broken_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let list = [Account {
            id: "one".into(),
            name: "Home".into(),
        }];
        write_index(&path, &list).unwrap();
        assert_eq!(read_index(&path).unwrap(), list);
        let value: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(value, serde_json::json!([{"id":"one","name":"Home"}]));
        fs::write(&path, b"[").unwrap();
        assert_eq!(read_index(&path), Err(Error::Index));
    }
}
