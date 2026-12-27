use super::*;

fn endpoint(host: &str, username: &str, port: u16) -> SshEndpoint {
    SshEndpoint {
        host: host.to_owned(),
        username: username.to_owned(),
        port,
    }
}

#[test]
fn ssh_builds_expected_command_arguments() {
    let port = 2222;
    let command = ssh(&endpoint("203.0.113.10", "root", port)).expect("valid endpoint");

    assert_eq!(command.get_program(), "ssh");
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let port = port.to_string();
    let expected_prefix = vec![
        "-T".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        "ConnectTimeout=8".to_owned(),
        "-o".to_owned(),
        "StrictHostKeyChecking=accept-new".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "ForwardAgent=no".to_owned(),
        "-o".to_owned(),
        "ExitOnForwardFailure=yes".to_owned(),
        "-p".to_owned(),
        port,
    ];
    assert!(args.len() >= expected_prefix.len());
    assert_eq!(&args[..expected_prefix.len()], expected_prefix.as_slice());

    let optional = &args[expected_prefix.len()..];
    assert_eq!(optional.len() % 2, 0);
    for pair in optional.as_chunks::<2>().0 {
        assert_eq!(pair[0].as_str(), "-i");
        let path = std::path::Path::new(&pair[1]);
        assert!(path.is_file());
        assert_eq!(
            path.parent()
                .and_then(|parent| parent.parent())
                .map(|parent| parent.ends_with(".runpod")),
            Some(true)
        );
        assert!(matches!(
            path.file_name().and_then(|name| name.to_str()),
            Some("runpodctl-ssh-key" | "RunPod-Key-Go")
        ));
    }
}

#[test]
fn ssh_accepts_ipv6_without_connecting() {
    let command = ssh(&endpoint("2001:db8::10", "root", 22)).expect("valid IPv6 endpoint");
    assert_eq!(command.get_program(), "ssh");
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "-p" && pair[1] == "22")
    );
}

#[test]
fn ssh_rejects_invalid_hosts() {
    for host in [
        "",
        "localhost",
        "example.com",
        "127.0.0.1",
        "127.0.0.2",
        "::1",
        "0.0.0.0",
        "::",
        "203.0.113.10; rm -rf /",
        "203.0.113.10 -o ProxyCommand=sh",
        "010.0.0.1",
        "203.0.113.10:22",
    ] {
        let result = ssh(&endpoint(host, "root", 22));
        assert!(
            matches!(result, Err(Failure::Ssh)),
            "host {host:?} should be rejected"
        );
    }
}

#[test]
fn ssh_rejects_non_root_users() {
    for username in ["ubuntu", "Root", "root ", " root", "root@host", ""] {
        let result = ssh(&endpoint("203.0.113.10", username, 22));
        assert!(
            matches!(result, Err(Failure::Ssh)),
            "username {username:?} should be rejected"
        );
    }
}

#[test]
fn ssh_rejects_zero_port() {
    let result = ssh(&endpoint("203.0.113.10", "root", 0));
    assert!(matches!(result, Err(Failure::Ssh)));
}

fn write_state_file(root: &Path, contents: &str) {
    let path = state(root);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

#[test]
fn release_removes_owned_native_lease_only() {
    let root = tempfile::tempdir().unwrap();
    write_state_file(
        root.path(),
        "POD_ID=pod-owned\nLOCAL_PORT=19001\nREMOTE_PORT=8000\nNATIVE_LEASE=123-456\n",
    );
    std::fs::write(root.path().join(".tunnel/unrelated"), "keep me").unwrap();

    release(root.path(), "pod-owned");

    assert!(!state(root.path()).exists());
    assert_eq!(
        std::fs::read_to_string(root.path().join(".tunnel/unrelated")).unwrap(),
        "keep me"
    );
}

#[test]
fn release_keeps_owned_pod_without_native_lease() {
    let root = tempfile::tempdir().unwrap();
    let contents = "POD_ID=pod-owned\nLOCAL_PORT=19001\nREMOTE_PORT=8000\n";
    write_state_file(root.path(), contents);

    release(root.path(), "pod-owned");

    assert_eq!(
        std::fs::read_to_string(state(root.path())).unwrap(),
        contents
    );
}

#[test]
fn release_keeps_foreign_pod_with_native_lease() {
    let root = tempfile::tempdir().unwrap();
    let contents = "POD_ID=pod-foreign\nLOCAL_PORT=19001\nREMOTE_PORT=8000\nNATIVE_LEASE=123-456\n";
    write_state_file(root.path(), contents);

    release(root.path(), "pod-owned");

    assert_eq!(
        std::fs::read_to_string(state(root.path())).unwrap(),
        contents
    );
}

#[test]
fn release_requires_exact_pod_id_match() {
    let root = tempfile::tempdir().unwrap();
    let contents =
        "POD_ID=pod-owned-extra\nLOCAL_PORT=19001\nREMOTE_PORT=8000\nNATIVE_LEASE=123-456\n";
    write_state_file(root.path(), contents);

    release(root.path(), "pod-owned");

    assert_eq!(
        std::fs::read_to_string(state(root.path())).unwrap(),
        contents
    );
}

#[test]
fn release_keeps_malformed_or_unrelated_state() {
    let root = tempfile::tempdir().unwrap();
    for contents in [
        "POD_ID=pod-owned\n",
        "NATIVE_LEASE=123-456\n",
        "POD_ID=other\nNATIVE_LEASE=123-456\n",
        "POD_ID=pod-owned\nLOCAL_PORT=19001\nNATIVE_LEASE_X=123-456\n",
    ] {
        write_state_file(root.path(), contents);
        release(root.path(), "pod-owned");
        assert_eq!(
            std::fs::read_to_string(state(root.path())).unwrap(),
            contents,
            "state should be preserved: {contents:?}"
        );
    }
}

#[test]
fn release_without_state_is_a_noop() {
    let root = tempfile::tempdir().unwrap();
    release(root.path(), "pod-owned");
    assert!(!state(root.path()).exists());
    assert!(!root.path().join(".tunnel").exists());
}

#[test]
fn progress_label_never_returns_raw_output_or_secrets() {
    for raw in [
        &b"api_key=sk-secret-value"[..],
        b"aws_secret_access_key=secret",
        b"hf_supersecrettoken",
        b"Downloading model without marker",
        b"==> unknown progress sk-secret",
        b"==> api_key=sk-secret",
        b"==> hf_supersecrettoken",
        b"==> ",
        b"==>",
        b" ==> Downloading model",
        b"==> \xffDownloading model",
        b"==> Pulling model \xffsk-secret",
        b"Downloading \xff",
    ] {
        assert_eq!(progress_label(raw), None, "raw line {raw:?}");
    }
}

#[test]
fn progress_label_maps_only_controlled_prefixes_to_static_messages() {
    let cases: &[(&[u8], &str)] = &[
        (
            b"==> Downloading runtime sk-secret",
            "Downloading runtime or model",
        ),
        (b"==> Pulling model hf-secret", "Downloading model"),
        (
            b"==> Synchronizing custom nodes secret",
            "Synchronizing custom nodes",
        ),
        (b"==> Synchronizing models secret", "Synchronizing models"),
        (b"==> model downloaded secret", "Model downloaded"),
        (
            b"==> Synchronizing workflows secret",
            "Synchronizing workflows",
        ),
        (b"==> Explicit engine switch secret", "Switching engine"),
        (b"==> Installing Strata secret", "Installing Strata"),
        (b"==> Starting secret", "Starting engine"),
        (b"==> Launching secret", "Starting engine"),
        (b"==> Still waiting for secret", "Waiting for service"),
        (b"==> Warmup ok secret", "Warmup complete"),
        (b"==> Warmup failed secret", "Warmup failed"),
    ];
    for &(line, expected) in cases {
        let label = progress_label(line).expect("controlled progress line");
        assert_eq!(label, expected);
        assert!(!label.contains("secret"));
        assert!(!label.contains("sk-"));
        assert!(!label.contains("hf-"));
    }
}
