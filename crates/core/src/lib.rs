//! UI-independent services shared by the desktop application and native CLIs.
pub mod runpod;
pub mod runpodctl;
pub mod s3;
pub mod vault;

/// Resolve an explicit vault account without falling back to another connection.
pub async fn account_client(account: &str) -> Result<runpod::Runpod, &'static str> {
    let accounts = vault::accounts().map_err(|_| "ACCOUNT_INDEX_UNAVAILABLE")?;
    if !accounts.iter().any(|item| item.id == account) {
        return Err("ACCOUNT_NOT_FOUND");
    }
    let secret = vault::load(account.to_owned())
        .await
        .map_err(|_| "VAULT_UNAVAILABLE")?;
    let client = runpod::Runpod::new(secret).map_err(|_| "CLIENT_UNAVAILABLE")?;
    let identity = client
        .identity()
        .await
        .map_err(|_| "ACCOUNT_CHECK_FAILED")?;
    if identity.id != account {
        return Err("ACCOUNT_MISMATCH");
    }
    Ok(client)
}

pub async fn account_pod(account: &str, pod_id: &str) -> Result<runpod::Pod, &'static str> {
    account_client(account)
        .await?
        .pod(pod_id)
        .await
        .map_err(|_| "POD_LOOKUP_FAILED")
}
