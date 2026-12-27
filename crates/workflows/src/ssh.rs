//! Invoke the platform OpenSSH client directly. A detached copy of the host
//! binary supervises only its own child: a PID in a project is never trusted.
use super::{Failure, check, write_state};
use runpod_core::runpod::{Pod, Runpod, SshEndpoint};
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, TcpStream},
    path::Path,
    process::{Command, Stdio},
    sync::atomic::AtomicBool,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::{sleep, timeout},
};

const HELPER: &str = "--runpod-managed-forward";

#[cfg(test)]
#[path = "ssh_tests.rs"]
mod tests;

fn silent(exe: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(exe);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    command
}

pub(super) async fn preflight() -> Result<(), Failure> {
    let mut command = tokio::process::Command::from(silent("ssh"));
    if command
        .arg("-V")
        .kill_on_drop(true)
        .status()
        .await
        .is_ok_and(|s| s.success())
    {
        Ok(())
    } else {
        Err(Failure::Ssh)
    }
}

fn ssh(endpoint: &SshEndpoint) -> Result<Command, Failure> {
    let ip = endpoint.host.parse::<IpAddr>().map_err(|_| Failure::Ssh)?;
    if endpoint.port == 0 || endpoint.username != "root" || ip.is_loopback() || ip.is_unspecified()
    {
        return Err(Failure::Ssh);
    }
    let mut command = silent("ssh");
    command.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ExitOnForwardFailure=yes",
        "-p",
        &endpoint.port.to_string(),
    ]);
    if let Some(home) = dirs::home_dir() {
        for key in ["runpodctl-ssh-key", "RunPod-Key-Go"] {
            let path = home.join(".runpod/ssh").join(key);
            if path.is_file() {
                command.arg("-i").arg(path);
            }
        }
    }
    Ok(command)
}

async fn execute(
    endpoint: &SshEndpoint,
    command: &str,
    input: Option<String>,
    cancel: &AtomicBool,
    progress: Option<&(dyn Fn(&str) + Sync)>,
) -> Result<bool, Failure> {
    check(cancel)?;
    let mut cmd = ssh(endpoint)?;
    cmd.arg(format!("root@{}", endpoint.host)).arg(command);
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    if progress.is_some() {
        cmd.stdout(Stdio::piped());
    }
    let mut child = tokio::process::Command::from(cmd)
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| Failure::Ssh)?;
    if let Some(body) = input {
        let mut stdin = child.stdin.take().ok_or(Failure::Ssh)?;
        timeout(Duration::from_secs(45), stdin.write_all(body.as_bytes()))
            .await
            .map_err(|_| Failure::Ssh)?
            .map_err(|_| Failure::Ssh)?;
    }
    let stdout = child.stdout.take();
    let output = async move {
        if let (Some(mut stdout), Some(log)) = (stdout, progress) {
            let mut buf = [0u8; 4096];
            let mut line = Vec::new();
            while let Ok(n) = stdout.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                for &byte in &buf[..n] {
                    if matches!(byte, b'\n' | b'\r') {
                        if let Some(message) = progress_label(&line) {
                            log(message)
                        }
                        line.clear();
                    } else if line.len() < 128 {
                        line.push(byte)
                    }
                }
            }
        }
        std::future::pending::<()>().await;
    };
    tokio::pin!(output);
    loop {
        check(cancel)?;
        tokio::select! {
            _=&mut output=>unreachable!(),
            status=child.wait()=>return status.map(|s|s.success()).map_err(|_|Failure::Ssh),
            _=sleep(Duration::from_millis(250))=>{}
        }
    }
}

// Never forward arbitrary container output: it can contain credentials.
fn progress_label(line: &[u8]) -> Option<&'static str> {
    let text = std::str::from_utf8(line).ok()?.strip_prefix("==> ")?;
    [
        ("Downloading ", "Downloading runtime or model"),
        ("Pulling model", "Downloading model"),
        ("Synchronizing custom nodes", "Synchronizing custom nodes"),
        ("Synchronizing models", "Synchronizing models"),
        ("model downloaded", "Model downloaded"),
        ("Synchronizing workflows", "Synchronizing workflows"),
        ("Explicit engine switch", "Switching engine"),
        ("Installing Strata", "Installing Strata"),
        ("Starting ", "Starting engine"),
        ("Launching ", "Starting engine"),
        ("Still waiting for ", "Waiting for service"),
        ("Warmup ok", "Warmup complete"),
        ("Warmup failed", "Warmup failed"),
    ]
    .into_iter()
    .find_map(|(prefix, label)| text.starts_with(prefix).then_some(label))
}

pub(super) async fn wait(
    client: &Runpod,
    expected: &Pod,
    cancel: &AtomicBool,
) -> Result<Pod, Failure> {
    for _ in 0..120 {
        check(cancel)?;
        let current = client.pod(&expected.id).await?;
        if current.name != expected.name
            || current.locked
            || expected
                .mounts
                .as_ref()
                .is_some_and(|m| m.network.iter().any(|v| !current.uses_volume(&v.volume_id)))
        {
            return Err(Failure::Conflict);
        }
        if current.status == "RUNNING"
            && let Some(direct) = current.ssh.as_ref().and_then(|s| s.direct.as_ref())
            && execute(direct, "true", None, cancel, None).await?
        {
            return Ok(current);
        }
        sleep(Duration::from_secs(4)).await;
    }
    Err(Failure::Ssh)
}

pub(super) async fn setup(
    endpoint: &SshEndpoint,
    body: String,
    cancel: &AtomicBool,
    log: &(impl Fn(&str) + Sync),
) -> Result<(), Failure> {
    // The remote shell reads a complete script file so installers cannot consume its stdin.
    let command = format!(
        r#"umask 077; f=$(mktemp) || exit 1; trap 'rm -f "$f"' EXIT; cat >"$f" && test "$(wc -c <"$f")" -eq {} && bash -e "$f" </dev/null"#,
        body.len()
    );
    if timeout(
        Duration::from_secs(7200),
        execute(endpoint, &command, Some(body), cancel, Some(log)),
    )
    .await
    .map_err(|_| Failure::Setup)??
    {
        Ok(())
    } else {
        Err(Failure::Setup)
    }
}

pub(super) async fn healthy(
    endpoint: &SshEndpoint,
    port: u16,
    path: &str,
    cancel: &AtomicBool,
) -> Result<bool, Failure> {
    execute(
        endpoint,
        &format!("curl -fsS --max-time 5 http://127.0.0.1:{port}{path} >/dev/null"),
        None,
        cancel,
        None,
    )
    .await
}

fn state(root: &Path) -> std::path::PathBuf {
    root.join(".tunnel/tunnel.info")
}
fn belongs(info: &str, id: &str) -> bool {
    info.lines()
        .any(|line| line.strip_prefix("POD_ID=") == Some(id))
}

pub(super) fn release(root: &Path, id: &str) {
    if let Ok(info) = std::fs::read_to_string(state(root))
        && belongs(&info, id)
        && info.contains("\nNATIVE_LEASE=")
    {
        let _ = std::fs::remove_file(state(root));
    }
}

async fn responds(port: u16) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    client
        .get(format!("http://127.0.0.1:{port}/v1/models"))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

fn occupied(local: u16) -> bool {
    TcpStream::connect_timeout(
        &(Ipv4Addr::LOCALHOST, local).into(),
        Duration::from_millis(200),
    )
    .is_ok()
}

pub(super) async fn tunnel(
    root: &Path,
    pod: &Pod,
    local: u16,
    remote: u16,
    cancel: &AtomicBool,
) -> Result<(), Failure> {
    let endpoint = pod
        .ssh
        .as_ref()
        .and_then(|s| s.direct.as_ref())
        .ok_or(Failure::Ssh)?;
    let dir = root.join(".tunnel");
    std::fs::create_dir_all(&dir).map_err(|_| Failure::Local)?;
    if dir.is_symlink() {
        return Err(Failure::Local);
    }
    let path = state(root);
    if let Ok(info) = std::fs::read_to_string(&path) {
        if !belongs(&info, &pod.id) && occupied(local) {
            return Err(Failure::Tunnel);
        }
        if belongs(&info, &pod.id)
            && info.lines().any(|v| v == format!("LOCAL_PORT={local}"))
            && info.lines().any(|v| v == format!("REMOTE_PORT={remote}"))
            && responds(local).await
        {
            return Ok(());
        }
        release(root, &pod.id);
    }
    for _ in 0..12 {
        if !occupied(local) {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    if occupied(local) {
        return Err(Failure::Tunnel);
    }
    check(cancel)?;
    let lease = format!(
        "POD_ID={}\nLOCAL_PORT={local}\nREMOTE_PORT={remote}\nNATIVE_LEASE={}-{}\n",
        pod.id,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Failure::Local)?
            .as_nanos()
    );
    let pending = tempfile::NamedTempFile::new_in(&dir).map_err(|_| Failure::Local)?;
    let pending_name = pending
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(Failure::Local)?;
    let mut helper = silent(std::env::current_exe().map_err(|_| Failure::Local)?);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        helper.process_group(0);
    }
    let mut child = helper
        .current_dir(root)
        .arg(HELPER)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| Failure::Tunnel)?;
    let payload = serde_json::to_vec(&(
        &endpoint.host,
        endpoint.port,
        local,
        remote,
        &lease,
        pending_name,
    ))
    .map_err(|_| Failure::Local)?;
    child
        .stdin
        .take()
        .ok_or(Failure::Tunnel)?
        .write_all(&payload)
        .map_err(|_| Failure::Tunnel)?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    for _ in 0..60 {
        if check(cancel).is_err() {
            break;
        }
        if std::fs::read_to_string(&path).as_deref().ok() == Some(&lease) && responds(local).await {
            return Ok(());
        }
        sleep(Duration::from_millis(250)).await;
    }
    release(root, &pod.id);
    check(cancel)?;
    Err(Failure::Tunnel)
}

/// Called before parsing CLI or GUI options. The helper holds the actual child
/// handle, including on Windows; replacing its lease closes only that forward.
pub fn tunnel_helper() -> bool {
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new(HELPER)) {
        return false;
    }
    let _ = supervise();
    true
}
fn supervise() -> Result<(), Failure> {
    let (host, port, local, remote, lease, pending): (String, u16, u16, u16, String, String) =
        serde_json::from_reader(std::io::stdin().take(4096)).map_err(|_| Failure::Tunnel)?;
    let path = state(Path::new("."));
    if Path::new(".tunnel").is_symlink()
        || occupied(local)
        || !lease.starts_with("POD_ID=")
        || Path::new(&pending).file_name() != Some(std::ffi::OsStr::new(&pending))
    {
        return Err(Failure::Tunnel);
    }
    let mut cmd = ssh(&SshEndpoint {
        host: host.clone(),
        username: "root".into(),
        port,
    })?;
    let mut child = cmd
        .args([
            "-N",
            "-L",
            &format!("127.0.0.1:{local}:127.0.0.1:{remote}"),
            &format!("root@{host}"),
        ])
        .spawn()
        .map_err(|_| Failure::Tunnel)?;
    let mut published = false;
    for _ in 0..100 {
        if !Path::new(".tunnel").join(&pending).is_file() {
            break;
        }
        if child.try_wait().ok().flatten().is_some() {
            return Err(Failure::Tunnel);
        }
        if occupied(local) {
            published = write_state(&path, lease.as_bytes()).is_ok();
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    while published && std::fs::read_to_string(&path).as_deref().ok() == Some(&lease) {
        if child.try_wait().ok().flatten().is_some() {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    let _ = child.kill();
    let _ = child.wait();
    Ok(())
}
