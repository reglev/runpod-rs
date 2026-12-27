//! Explicit, one-shot transfer of a host-local volume. Only public SSH keys
//! cross the control plane. Both private keys live in the pods' tmpfs.
use super::*;
use std::time::Duration;
use tokio::time::sleep;

#[derive(Clone, Copy)]
pub enum Phase {
    Prepare,
    Cpu,
    Copy(u8),
    Verify,
    Activate,
}

const HOLD: &str = r#"{"entrypoint":["/bin/sh","-c"],"cmd":["touch /dev/shm/.cockpit-stage && exec sleep infinity"]}"#;
const RESUME: &str = "mutation($id:String!){podResumeZeroGpu(input:{podId:$id}){id}}";

pub(super) fn stage(body: &mut Value) {
    body["args"] = json!(HOLD);
    body["ports"] = json!(["22/tcp"]);
}

fn supported_path(path: &str) -> bool {
    path.starts_with('/')
        && path[1..].split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        })
}

fn check(cancel: &AtomicBool) -> Result<(), &'static str> {
    if cancel.load(Ordering::Relaxed) {
        Err("Cancelled")
    } else {
        Ok(())
    }
}

// Restrict the one-use key to receiving rsync writes under the new disk.
// The destination runs only the holding command, never the user's service.
const DEST: &str = r#"
set -eu
test "$(id -u)" = 0
mountpoint -q "$1"
test -z "$(find "$1" -mindepth 1 -maxdepth 1 -print -quit)"
test -x /usr/bin/rrsync
command -v rsync >/dev/null
mkdir -p /run/sshd
umask 077
d=$(mktemp -d /dev/shm/rp.XXXXXXXX)
ssh-keygen -q -t ed25519 -N '' -f "$d/host"
auth=$(mktemp /run/sshd/rsync.XXXXXXXX)
printf 'restrict,command="/usr/bin/rrsync -wo -no-del %s" %s\n' "$1" "$2" > "$auth"
/usr/sbin/sshd -f /dev/null -h "$d/host" -o "AuthorizedKeysFile=$auth" -o "PidFile=$d/pid" -o PasswordAuthentication=no -o KbdInteractiveAuthentication=no -o AuthenticationMethods=publickey -o DisableForwarding=yes -o PermitRootLogin=forced-commands-only -o UsePAM=yes
cut -d' ' -f1,2 "$d/host.pub"
"#;
const ORIGIN: &str = r#"
set -eu
test "$(id -u)" = 0
mountpoint -q "$1"
command -v rsync >/dev/null
command -v ssh >/dev/null
command -v timeout >/dev/null
umask 077
d=$(mktemp -d /dev/shm/rp.XXXXXXXX)
ssh-keygen -q -t ed25519 -N '' -f "$d/key"
echo "$d"
cut -d' ' -f1,2 "$d/key.pub"
"#;
const SEND: &str = r#"
set -eu
cd "$1"
printf 'target %s\n' "$2" > hosts
export RSYNC_RSH="ssh -F /dev/null -i $1/key -p $3 -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=yes -o HostKeyAlias=target -o UserKnownHostsFile=$1/hosts -o GlobalKnownHostsFile=/dev/null -o ConnectTimeout=15 -o ConnectionAttempts=3"
nohup timeout 21600 bash -ec '
  set -o pipefail
  manifest() { find "$1" -xdev -printf "%y %s %T@ %C@ %p\0" | LC_ALL=C sort -z | sha256sum; }
  before=$(manifest "$1")
  LC_ALL=C rsync -aHx --numeric-ids --timeout=180 --info=progress2 --no-inc-recursive --outbuf=L "$1/" "root@$2:./" > progress
  touch verify
  rsync -aHxnic --numeric-ids --timeout=180 "$1/" "root@$2:./" > changes
  test ! -s changes
  after=$(manifest "$1")
  test "$before" = "$after"
  touch complete
' sh "$4" "$5" </dev/null >/dev/null 2>errors &
echo "$!" > job
"#;
const POLL: &str = r#"
cd "$1" || exit 1
if test -e complete; then echo done
elif grep -q 'Permission denied (publickey' errors; then echo auth
elif grep -q 'Host key verification failed' errors; then echo host
elif grep -Eq 'Connection refused|Connection timed out|No route to host' errors; then echo connection
elif grep -q 'rrsync error' errors; then echo restricted
elif test -s changes; then echo mismatch
elif ! kill -0 "$(cat job)" 2>/dev/null; then exit 1
elif test -e verify; then echo verifying
else tail -c 512 progress 2>/dev/null | tr '\r' '\n' | awk '$2 ~ /^[0-9]+%$/ {p=$2+0} END {print p+0}'; fi
"#;

fn public_key(key: &str) -> bool {
    key.strip_prefix("ssh-ed25519 ").is_some_and(|v| {
        v.len() == 68
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
    })
}

impl Runpod {
    async fn write_json(
        &self,
        method: reqwest::Method,
        url: String,
        body: Value,
    ) -> Result<Value, Error> {
        let response = self
            .http
            .request(method, url)
            .bearer_auth(self.key.expose())
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|_| Error::UnknownOutcome)?;
        super::super::check_status(response.status())?;
        serde_json::from_slice(&response.bytes().await.map_err(|_| Error::UnknownOutcome)?)
            .map_err(|_| Error::UnknownOutcome)
    }

    async fn exec_transfer(&self, id: &str, script: &str, args: &[&str]) -> Result<String, Error> {
        let mut command = vec!["sh", "-c", script, "sh"];
        command.extend(args);
        let result = self
            .write_json(
                reqwest::Method::POST,
                format!("{BASE}/pods/{id}/exec"),
                json!({"command":command,"timeoutSeconds":10}),
            )
            .await?;
        if result["exitCode"] != 0 || result["timedOut"] != false || result["truncated"] != false {
            return Err(Error::Rejected);
        }
        Ok(result["stdout"]
            .as_str()
            .ok_or(Error::InvalidResponse)?
            .trim()
            .to_owned())
    }

    async fn ready(&self, id: &str, cancel: &AtomicBool) -> Result<Pod, &'static str> {
        for _ in 0..120 {
            check(cancel)?;
            if let Ok(pod) = self.pod(id).await
                && pod.status == "RUNNING"
                && self.exec_transfer(id, "true", &[]).await.is_ok()
            {
                return Ok(pod);
            }
            sleep(Duration::from_secs(3)).await;
        }
        Err("Pod / exec timeout")
    }

    async fn stop_transfer(&self, id: &str) -> Result<(), &'static str> {
        let pod = self.pod(id).await.map_err(|_| "Check pod status")?;
        if pod.status == "EXITED" {
            return Ok(());
        }
        if !pod.permits(Action::Stop) {
            return Err("Check pod status");
        }
        let response = self
            .http
            .post(format!("{BASE}/pods/{id}/action"))
            .bearer_auth(self.key.expose())
            .header("Content-Type", "application/json")
            .body(r#"{"action":"stop"}"#)
            .send()
            .await
            .map_err(|_| "Check stop")?;
        if !response.status().is_success() {
            return Err("Check stop");
        }
        for _ in 0..30 {
            if self.pod(id).await.is_ok_and(|p| p.status == "EXITED") {
                return Ok(());
            }
            sleep(Duration::from_secs(2)).await;
        }
        Err("Check stop")
    }

    pub async fn copy_local(
        &self,
        plan: &Plan,
        offer: &Offer,
        cancel: &AtomicBool,
        mut report: impl FnMut(Phase, &str),
    ) -> Result<String, &'static str> {
        let disk = plan
            .disk
            .as_ref()
            .filter(|d| supported_path(&d.path))
            .ok_or("Invalid disk path")?;
        check(cancel)?;
        let src = self
            .checked_source(plan)
            .await
            .map_err(|_| "Source changed")?;
        if src.restarts["terminateOnExit"] == true {
            return Err("CPU start blocked: terminateOnExit");
        }
        let original = json!({"args":src.args,"ports":src.ports});
        let before = self
            .list::<Pod>("pods?includeClusterPods=true")
            .await
            .map_err(|_| "Pod list")?;
        let target = match self
            .provision(plan, offer, &[], cancel, true)
            .await
            .map_err(|err| match err {
                Failure::Api(Error::Conflict) => "Source conflict",
                Failure::Api(Error::Rejected) => "Target configuration rejected",
                Failure::Api(Error::InvalidResponse) => "Invalid response",
                Failure::Api(Error::Forbidden) => "Permission denied",
                _ => "Check replacement",
            })? {
            Outcome::Created(p) if !before.iter().any(|old| old.id == p.id) => p.id,
            Outcome::Created(_) => return Err("Existing replacement"),
            Outcome::AboveLimit(_) => return Err("Price changed"),
            Outcome::NoStock => return Err("No stock"),
        };
        report(Phase::Prepare, &target);
        let origin = &plan.source;
        let mut resumed = false;
        let transfer = async {
            let pod = self.ready(&target, cancel).await?;
            let direct = pod
                .ssh
                .and_then(|s| s.direct)
                .filter(|s| s.port > 0 && s.host.parse::<std::net::Ipv4Addr>().is_ok())
                .ok_or("Direct SSH unavailable")?;
            self.exec_transfer(
                &target,
                "test -e /dev/shm/.cockpit-stage && test -x /usr/sbin/sshd && command -v rrsync && command -v rsync",
                &[],
            )
            .await
            .map_err(|_| "sshd / rrsync / rsync")?;
            let current=self.checked_source(plan)
                .await
                .map_err(|_| "Source changed")?;
            if current.restarts["terminateOnExit"] == true || current.args !=src.args || current.ports!=src.ports || current.image!=src.image || current.env!=src.env {return Err("Source changed");}
            check(cancel)?;
            report(Phase::Cpu,&target);
            let result = self
                .write_json(
                    reqwest::Method::POST,
                    "https://api.runpod.io/graphql".into(),
                    json!({"query":RESUME,"variables":{"id":origin}}),
                )
                .await
                .map_err(|_| "Check CPU start")?;
            if result["data"]["podResumeZeroGpu"]["id"].as_str() != Some(origin) {
                return Err("CPU-only unavailable");
            }
            resumed = true;
            let cpu = self.ready(origin, cancel).await?;
            if !plan.matches_storage(&cpu, &[]) {
                return Err("Source mount changed");
            }
            let path = &disk.path;
            let identity = self
                .exec_transfer(origin, ORIGIN, &[path])
                .await
                .map_err(|_| "Source SSH / rsync / mount")?;
            let (dir, key) = identity.split_once('\n').ok_or("Transfer identity")?;
            if !dir
                .strip_prefix("/dev/shm/rp.")
                .is_some_and(|v| v.len() == 8 && v.bytes().all(|b| b.is_ascii_alphanumeric()))
                || !public_key(key)
            {
                return Err("Transfer identity");
            }
            let host = self
                .exec_transfer(&target, DEST, &[path, key])
                .await
                .map_err(|_| "Target disk / SSH")?;
            if !public_key(&host) {
                return Err("Transfer host");
            }
            check(cancel)?;
            report(Phase::Copy(0), &target);
            self.exec_transfer(
                origin,
                SEND,
                &[dir, &host, &direct.port.to_string(), path, &direct.host],
            )
            .await
            .map_err(|_| "rsync start")?;
            for _ in 0..7200 {
                check(cancel)?;
                sleep(Duration::from_secs(3)).await;
                match self.exec_transfer(origin, POLL, &[dir]).await.as_deref() {
                    Ok("done") => return Ok(()),
                    Ok("verifying") => report(Phase::Verify, &target),
                    Ok("auth") => return Err("Transfer SSH authentication"),
                    Ok("host") => return Err("Transfer SSH host key"),
                    Ok("connection") => return Err("Transfer SSH connection"),
                    Ok("restricted") => return Err("rrsync options"),
                    Ok("mismatch") => return Err("Disk contents changed"),
                    Ok(percent) => report(Phase::Copy(percent.parse::<u8>().map_err(|_|"rsync progress")?.min(100)),&target),
                    _ => return Err("rsync / checksum"),
                }
            }
            Err("rsync timeout")
        }
        .await;
        if resumed && self.stop_transfer(origin).await.is_err() {
            let _ = self.stop_transfer(&target).await;
            return Err("Check source stop");
        }
        if transfer.is_err() || cancel.load(Ordering::Relaxed) {
            self.stop_transfer(&target).await?;
            transfer?;
            return Err("Cancelled");
        }
        report(Phase::Activate, &target);
        self.write_json(
            reqwest::Method::PATCH,
            format!("{BASE}/pods/{target}"),
            original,
        )
        .await
        .map_err(|_| "Check target configuration")?;
        for _ in 0..60 {
            check(cancel)?;
            sleep(Duration::from_secs(3)).await;
            if self
                .exec_transfer(&target, "test ! -e /dev/shm/.cockpit-stage", &[])
                .await
                .is_ok()
            {
                return Ok(target);
            }
        }
        Err("Check target restart")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_copy_restricts_paths_and_holds_application() {
        assert!(supported_path("/workspace/my-data"));
        for path in ["/", "../data", "/data/..", "/x\"", "/x;rm", "/a b"] {
            assert!(!supported_path(path));
        }
        let mut body = json!({"args":"run","ports":["80/http"],"mounts":{"persistent":{"size":10,"path":"/workspace"}}});
        stage(&mut body);
        assert_eq!(body["args"], HOLD);
        assert_eq!(body["ports"], json!(["22/tcp"]));
        assert_eq!(body["mounts"]["persistent"]["size"], 10);
    }
}
