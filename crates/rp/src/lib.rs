//! Runpod CLI: read-only API commands plus the profile workflows of
//! `runpod-profile-cli`. Every API command uses an explicit saved vault
//! account; arbitrary config files are never read.
use clap::{Parser, Subcommand};
use runpod_core::{
    account_client,
    runpod::{Error as ApiError, Pod, Runpod, Volume},
    vault::{self, Account, Secret},
};
pub use runpod_profile_cli::ProfileCommand;
use serde_json::{Value, json};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

const MAX_KEY_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "rp",
    version,
    about = "Runpod CLI for saved accounts, resource queries and profile workflows",
    long_about = "Runpod CLI for saved accounts, resource queries and profile workflows.\n\nAccounts come only from the local vault metadata index. API commands require an explicit saved account ID; configuration files and tokens are never imported or printed. Adding an account reads the API key only from piped standard input.\n\nProfile commands (describe, doctor, profiles, status, start, stop, repair-tunnel, switch-engine) read profiles below --root (default: the current directory) and detect whether it is an LLM or a ComfyUI project."
)]
pub struct Cli {
    /// Print one machine-readable JSON result
    #[arg(long, global = true)]
    pub json: bool,
    /// Project root of the profile commands (default: current directory)
    #[arg(long, global = true, value_name = "PATH", default_value = ".")]
    pub root: PathBuf,
    /// Validate a profile workflow without contacting Runpod or mutating files
    #[arg(long, global = true)]
    pub dry_run: bool,
    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    /// Options handed to the profile commands.
    pub fn profile_options(&self) -> runpod_profile_cli::Options {
        runpod_profile_cli::Options {
            json: self.json,
            dry_run: self.dry_run,
            root: self.root.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Command {
    /// Inspect saved account metadata
    Accounts {
        #[command(subcommand)]
        command: AccountsCommand,
    },
    /// Inspect pods
    Pods {
        #[command(subcommand)]
        command: PodsCommand,
    },
    /// Inspect network volumes
    Volumes {
        #[command(subcommand)]
        command: VolumesCommand,
    },
    /// Inspect one pod
    Pod {
        #[command(subcommand)]
        command: PodCommand,
    },
    #[command(flatten)]
    Profile(ProfileCommand),
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum AccountsCommand {
    /// List saved account IDs and names without reading tokens
    List,
    /// Verify a new API key and save it in the OS vault
    Add {
        /// Display name for the saved account
        #[arg(long)]
        name: String,
        /// Read the API key from piped standard input (terminal input is refused)
        #[arg(long, required = true)]
        key_stdin: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum PodsCommand {
    /// List pods for one saved account
    List {
        /// Saved vault account ID
        #[arg(long)]
        account: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum VolumesCommand {
    /// List network volumes for one saved account
    List {
        /// Saved vault account ID
        #[arg(long)]
        account: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum PodCommand {
    /// Show status for one pod
    Status {
        /// Saved vault account ID
        #[arg(long)]
        account: String,
        /// Pod ID
        #[arg(long)]
        pod_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpError {
    pub code: &'static str,
    pub message: &'static str,
}

impl RpError {
    fn new(code: &'static str, message: &'static str) -> Self {
        Self { code, message }
    }

    pub fn render(&self, json: bool) -> String {
        if json {
            serde_json::to_string(&json!({
                "error": {
                    "code": self.code,
                    "message": self.message,
                }
            }))
            .unwrap_or_else(|_| "{\"error\":{\"code\":\"INTERNAL_ERROR\"}}".into())
        } else {
            format!("rp: error [{}]: {}", self.code, self.message)
        }
    }
}

fn valid_resource_id(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn validate_account(account: &str) -> Result<(), RpError> {
    if valid_resource_id(account) {
        Ok(())
    } else {
        Err(RpError::new(
            "INVALID_ACCOUNT",
            "Account ID must be non-empty and contain only letters, digits, hyphens, or underscores.",
        ))
    }
}

fn validate_pod_id(pod_id: &str) -> Result<(), RpError> {
    if valid_resource_id(pod_id) {
        Ok(())
    } else {
        Err(RpError::new(
            "INVALID_POD_ID",
            "Pod ID must be non-empty and contain only letters, digits, hyphens, or underscores.",
        ))
    }
}

fn account_error(code: &str) -> RpError {
    match code {
        "ACCOUNT_NOT_FOUND" => RpError::new(
            "ACCOUNT_NOT_FOUND",
            "The selected account is not saved in the vault.",
        ),
        "VAULT_UNAVAILABLE" => RpError::new(
            "VAULT_UNAVAILABLE",
            "The selected account credential could not be read from the vault.",
        ),
        "CLIENT_UNAVAILABLE" => RpError::new(
            "CLIENT_UNAVAILABLE",
            "A Runpod client could not be created for the selected account.",
        ),
        "ACCOUNT_INDEX_UNAVAILABLE" => RpError::new(
            "ACCOUNT_INDEX_UNAVAILABLE",
            "The saved account index could not be read.",
        ),
        _ => RpError::new(
            "ACCOUNT_UNAVAILABLE",
            "The selected account is unavailable.",
        ),
    }
}

fn vault_error(error: vault::Error) -> RpError {
    match error {
        vault::Error::Unavailable => RpError::new(
            "VAULT_UNAVAILABLE",
            "The saved account metadata could not be read.",
        ),
        vault::Error::Missing => RpError::new(
            "ACCOUNT_NOT_FOUND",
            "The saved account metadata is missing.",
        ),
        vault::Error::Index => RpError::new(
            "ACCOUNT_INDEX_UNAVAILABLE",
            "The saved account index could not be read.",
        ),
    }
}

fn api_error(error: ApiError) -> RpError {
    match error {
        ApiError::Authentication => RpError::new(
            "AUTHENTICATION_FAILED",
            "Runpod rejected the account credentials.",
        ),
        ApiError::Forbidden => RpError::new(
            "FORBIDDEN",
            "The account is not allowed to read this resource.",
        ),
        ApiError::RateLimited => RpError::new(
            "RATE_LIMITED",
            "Runpod rate-limited the request. Try again later.",
        ),
        ApiError::Network => RpError::new("NETWORK_ERROR", "Could not reach the Runpod API."),
        ApiError::InvalidResponse => {
            RpError::new("INVALID_RESPONSE", "Runpod returned an invalid response.")
        }
        ApiError::Rejected => RpError::new("REJECTED", "Runpod rejected the request."),
        ApiError::Conflict => RpError::new(
            "NOT_FOUND_OR_CONFLICT",
            "The requested resource was not found or is unavailable.",
        ),
        ApiError::UnknownOutcome => {
            RpError::new("UNKNOWN_OUTCOME", "The Runpod API outcome is unknown.")
        }
    }
}

fn display_text(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            if let Some(width) = widths.get_mut(index) {
                *width = (*width).max(cell.chars().count());
            }
        }
    }

    let mut lines = Vec::with_capacity(rows.len() + 1);
    let header_cells: Vec<String> = headers.iter().map(|header| (*header).to_owned()).collect();
    lines.push(format_row(&header_cells, &widths));
    for row in rows {
        lines.push(format_row(row, &widths));
    }
    let mut output = lines.join("\n");
    output.push('\n');
    output
}

fn format_row(cells: &[String], widths: &[usize]) -> String {
    let mut line = String::new();
    for (index, cell) in cells.iter().enumerate() {
        if index > 0 {
            line.push_str("  ");
        }
        line.push_str(cell);
        if index + 1 < cells.len() {
            let padding = widths[index].saturating_sub(cell.chars().count());
            line.extend(std::iter::repeat_n(' ', padding));
        }
    }
    line.trim_end().to_owned()
}

fn pretty_json(value: &Value) -> String {
    let mut output = serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".to_owned());
    output.push('\n');
    output
}

fn pod_value(pod: &Pod) -> Value {
    json!({
        "id": pod.id,
        "name": pod.name,
        "status": pod.status,
        "container_running": pod.container_running(),
        "gpu": pod.gpu.as_ref().map(|gpu| json!({
            "id": gpu.id,
            "count": gpu.count,
        })),
        "cost": pod.cost,
        "location": pod.location,
    })
}

fn volume_value(volume: &Volume) -> Value {
    json!({
        "id": volume.id,
        "name": volume.name,
        "tier": volume.tier,
        "size": volume.size,
        "location": volume.location,
    })
}

pub fn render_accounts(accounts: &[Account], json_output: bool) -> String {
    if json_output {
        let value: Vec<Value> = accounts
            .iter()
            .map(|account| json!({ "id": account.id, "name": account.name }))
            .collect();
        return pretty_json(&Value::Array(value));
    }
    if accounts.is_empty() {
        return "No saved accounts.\n".to_owned();
    }
    let rows: Vec<Vec<String>> = accounts
        .iter()
        .map(|account| vec![display_text(&account.id), display_text(&account.name)])
        .collect();
    format_table(&["ID", "NAME"], &rows)
}

pub fn render_pods(pods: &[Pod], json_output: bool) -> String {
    if json_output {
        let value: Vec<Value> = pods.iter().map(pod_value).collect();
        return pretty_json(&Value::Array(value));
    }
    if pods.is_empty() {
        return "No pods found.\n".to_owned();
    }
    let rows: Vec<Vec<String>> = pods
        .iter()
        .map(|pod| {
            let gpu = pod
                .gpu
                .as_ref()
                .map(|gpu| format!("{} x{}", display_text(&gpu.id), gpu.count))
                .unwrap_or_else(|| "-".to_owned());
            vec![
                display_text(&pod.id),
                display_text(&pod.name),
                display_text(&pod.status),
                gpu,
                format!("${:.2}/h", pod.cost),
                display_text(pod.location.as_deref().unwrap_or("-")),
            ]
        })
        .collect();
    format_table(&["ID", "NAME", "STATUS", "GPU", "COST", "LOCATION"], &rows)
}

pub fn render_volumes(volumes: &[Volume], json_output: bool) -> String {
    if json_output {
        let value: Vec<Value> = volumes.iter().map(volume_value).collect();
        return pretty_json(&Value::Array(value));
    }
    if volumes.is_empty() {
        return "No volumes found.\n".to_owned();
    }
    let rows: Vec<Vec<String>> = volumes
        .iter()
        .map(|volume| {
            vec![
                display_text(&volume.id),
                display_text(&volume.name),
                display_text(&volume.tier),
                format!("{} GB", volume.size),
                display_text(&volume.location),
            ]
        })
        .collect();
    format_table(&["ID", "NAME", "TYPE", "SIZE", "LOCATION"], &rows)
}

pub fn render_pod_status(pod: &Pod, json_output: bool) -> String {
    if json_output {
        return pretty_json(&pod_value(pod));
    }
    let gpu = pod
        .gpu
        .as_ref()
        .map(|gpu| format!("{} x{}", display_text(&gpu.id), gpu.count))
        .unwrap_or_else(|| "none".to_owned());
    format!(
        "id: {}\nname: {}\nstatus: {}\ncontainer_running: {}\ngpu: {}\ncost: ${:.2}/h\nlocation: {}\n",
        display_text(&pod.id),
        display_text(&pod.name),
        display_text(&pod.status),
        pod.container_running(),
        gpu,
        pod.cost,
        display_text(pod.location.as_deref().unwrap_or("-")),
    )
}

async fn fetch_client(account: &str) -> Result<Runpod, RpError> {
    validate_account(account)?;
    account_client(account).await.map_err(account_error)
}

fn prepare_add_name(name: &str, key_stdin: bool) -> Result<&str, RpError> {
    if !key_stdin {
        return Err(RpError::new(
            "KEY_STDIN_REQUIRED",
            "Pass --key-stdin and pipe the API key through standard input.",
        ));
    }
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 48 || name.chars().any(char::is_control) {
        Err(RpError::new(
            "INVALID_NAME",
            "Account name must be 1 to 48 characters without control characters.",
        ))
    } else {
        Ok(name)
    }
}

fn read_piped_key<R: Read>(input: &mut R, is_terminal: bool) -> Result<Secret, RpError> {
    if is_terminal {
        return Err(RpError::new(
            "KEY_STDIN_REQUIRED",
            "Refusing to read the API key from a terminal. Pipe the key to --key-stdin.",
        ));
    }
    let mut buffer = Zeroizing::new(vec![0u8; MAX_KEY_BYTES + 1]);
    let mut len = 0;
    while len < buffer.len() {
        let read = input.read(&mut buffer[len..]).map_err(|_| {
            RpError::new(
                "STDIN_READ_FAILED",
                "Could not read the API key from standard input.",
            )
        })?;
        if read == 0 {
            break;
        }
        len += read;
    }
    if len > MAX_KEY_BYTES {
        return Err(RpError::new("INVALID_KEY", "API key input is too long."));
    }
    while len > 0 && matches!(buffer[len - 1], b'\r' | b'\n') {
        len -= 1;
    }
    let key = &buffer[..len];
    if key.is_empty() || !key.iter().all(|byte| byte.is_ascii_graphic()) {
        return Err(RpError::new(
            "INVALID_KEY",
            "API key input must be one non-empty line of printable ASCII characters.",
        ));
    }
    let key = std::str::from_utf8(key)
        .map_err(|_| RpError::new("INVALID_KEY", "API key input is not valid text."))?;
    Ok(Secret::new(key.to_owned()))
}

fn prepare_add<R: Read>(
    name: &str,
    key_stdin: bool,
    input: &mut R,
    is_terminal: bool,
) -> Result<(String, Secret), RpError> {
    let name = prepare_add_name(name, key_stdin)?.to_owned();
    let secret = read_piped_key(input, is_terminal)?;
    if name.contains(secret.expose()) {
        return Err(RpError::new(
            "INVALID_NAME",
            "Account name must not contain the API key.",
        ));
    }
    Ok((name, secret))
}

fn render_added(account: &Account, json_output: bool) -> String {
    if json_output {
        return pretty_json(&json!({ "id": account.id, "name": account.name }));
    }
    format!(
        "Added account {} ({}).\n",
        display_text(&account.id),
        display_text(&account.name)
    )
}

async fn add_account(name: &str, secret: Secret, json_output: bool) -> Result<String, RpError> {
    let client = Runpod::new(secret.clone()).map_err(api_error)?;
    let identity = client.identity().await.map_err(api_error)?;
    if !valid_resource_id(&identity.id) {
        return Err(RpError::new(
            "INVALID_RESPONSE",
            "Runpod returned an invalid account identity.",
        ));
    }
    let accounts = vault::accounts().map_err(vault_error)?;
    if accounts.iter().any(|account| account.id == identity.id) {
        return Err(RpError::new(
            "ACCOUNT_EXISTS",
            "An account with this Runpod ID is already saved in the vault.",
        ));
    }
    let account = Account {
        id: identity.id,
        name: name.to_owned(),
    };
    vault::save(account.clone(), secret)
        .await
        .map_err(vault_error)?;
    Ok(render_added(&account, json_output))
}

pub async fn execute(cli: Cli) -> Result<String, RpError> {
    if cli.dry_run || cli.root != Path::new(".") {
        return Err(RpError::new(
            "INVALID_ARGUMENTS",
            "--root and --dry-run apply to profile commands only.",
        ));
    }
    let json_output = cli.json;
    match cli.command {
        Command::Accounts {
            command: AccountsCommand::List,
        } => {
            let accounts = vault::accounts().map_err(vault_error)?;
            Ok(render_accounts(&accounts, json_output))
        }
        Command::Accounts {
            command: AccountsCommand::Add { name, key_stdin },
        } => {
            let (name, secret) = {
                let stdin = std::io::stdin();
                let is_terminal = stdin.is_terminal();
                let mut input = stdin.lock();
                prepare_add(&name, key_stdin, &mut input, is_terminal)?
            };
            add_account(&name, secret, json_output).await
        }
        Command::Pods {
            command: PodsCommand::List { account },
        } => {
            validate_account(&account)?;
            let client = account_client(&account).await.map_err(account_error)?;
            let snapshot = client.snapshot().await;
            let pods = snapshot.pods.map_err(api_error)?;
            Ok(render_pods(&pods, json_output))
        }
        Command::Volumes {
            command: VolumesCommand::List { account },
        } => {
            validate_account(&account)?;
            let client = account_client(&account).await.map_err(account_error)?;
            let snapshot = client.snapshot().await;
            let volumes = snapshot.volumes.map_err(api_error)?;
            Ok(render_volumes(&volumes, json_output))
        }
        Command::Pod {
            command: PodCommand::Status { account, pod_id },
        } => {
            validate_account(&account)?;
            validate_pod_id(&pod_id)?;
            let client = fetch_client(&account).await?;
            let pod = client.pod(&pod_id).await.map_err(api_error)?;
            Ok(render_pod_status(&pod, json_output))
        }
        // Profile commands run synchronously in `main` with their own runtime.
        Command::Profile(_) => Err(RpError::new(
            "INTERNAL_ERROR",
            "Profile commands are not executed by the API executor.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct UnreadableInput;

    impl Read for UnreadableInput {
        fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("reader must not be touched"))
        }
    }

    async fn execute_add_with_input<R: Read>(
        name: &str,
        key_stdin: bool,
        input: &mut R,
        is_terminal: bool,
        json_output: bool,
    ) -> Result<String, RpError> {
        let (name, secret) = prepare_add(name, key_stdin, input, is_terminal)?;
        add_account(&name, secret, json_output).await
    }

    fn test_pod() -> Pod {
        serde_json::from_value(json!({
            "id": "pod-1",
            "name": "training",
            "status": "RUNNING",
            "cost": 0.34,
            "dataCenterId": "US-TX-3",
            "runtime": { "uptime": 120 },
            "gpu": { "id": "NVIDIA GeForce RTX 4090", "count": 1 },
            "ports": ["22/tcp", "8888/http"],
            "env": { "RUNPOD_API_KEY": "rpa_private_test_value" }
        }))
        .unwrap()
    }

    fn test_volume() -> Volume {
        serde_json::from_value(json!({
            "type": "NETWORK",
            "name": "models",
            "id": "vol-1",
            "size": 100,
            "dataCenter": "US-TX-3"
        }))
        .unwrap()
    }

    #[test]
    fn clap_definition_and_help_are_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();

        let error = Cli::try_parse_from(["rp", "--help"]).unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
        let help = error.to_string();
        assert!(help.contains("accounts"));
        assert!(help.contains("pods"));
        assert!(help.contains("volumes"));
        assert!(help.contains("pod"));
        assert!(help.contains("profiles"));
        assert!(help.contains("start"));
        assert!(help.contains("--json"));
    }

    #[test]
    fn parses_profile_commands_with_global_root_and_dry_run() {
        use runpod_profile_cli::ProfilesCommand;
        let list = Cli::try_parse_from(["rp", "profiles", "list"]).unwrap();
        assert_eq!(list.root, PathBuf::from("."));
        assert!(!list.dry_run);
        assert_eq!(
            list.command,
            Command::Profile(ProfileCommand::Profiles {
                command: ProfilesCommand::List
            })
        );
        let start = Cli::try_parse_from([
            "rp",
            "--root",
            "ws",
            "start",
            "--profile",
            "4090",
            "--dry-run",
            "--json",
        ])
        .unwrap();
        assert!(start.json);
        assert!(start.dry_run);
        assert_eq!(start.root, PathBuf::from("ws"));
        match start.command {
            Command::Profile(ProfileCommand::Start(args)) => assert_eq!(args.profile, "4090"),
            other => panic!("unexpected command {other:?}"),
        }
        assert!(Cli::try_parse_from(["rp", "start"]).is_err());
    }

    #[tokio::test]
    async fn api_commands_reject_profile_only_options() {
        for args in [
            vec!["rp", "accounts", "list", "--dry-run"],
            vec!["rp", "--root", "ws", "accounts", "list"],
        ] {
            let cli = Cli::try_parse_from(args).unwrap();
            let error = execute(cli).await.unwrap_err();
            assert_eq!(error.code, "INVALID_ARGUMENTS");
        }
    }

    #[test]
    fn commands_require_explicit_arguments() {
        assert!(Cli::try_parse_from(["rp", "pods", "list"]).is_err());
        assert!(Cli::try_parse_from(["rp", "volumes", "list"]).is_err());
        assert!(Cli::try_parse_from(["rp", "pod", "status", "--account", "a"]).is_err());
        assert!(Cli::try_parse_from(["rp", "pod", "status", "--pod-id", "p"]).is_err());
        assert!(Cli::try_parse_from(["rp", "accounts", "add", "--name", "Work"]).is_err());
        assert!(
            Cli::try_parse_from([
                "rp",
                "accounts",
                "add",
                "--name",
                "Work",
                "--key-stdin",
                "--key",
                "rpa_secret"
            ])
            .is_err()
        );
    }

    #[test]
    fn add_help_documents_piped_key_input() {
        let error = Cli::try_parse_from(["rp", "accounts", "add", "--help"]).unwrap_err();
        let help = error.to_string();
        assert!(help.contains("--key-stdin"));
        assert!(help.contains("piped"));
    }

    #[test]
    fn piped_key_trims_crlf_and_rejects_invalid_bytes() {
        let mut input = Cursor::new(b"rpa_valid_test_key\r\n".to_vec());
        let secret = read_piped_key(&mut input, false).unwrap();
        assert_eq!(secret.expose(), "rpa_valid_test_key");

        let mut input = Cursor::new(b"rpa_valid_test_key\n".to_vec());
        assert_eq!(
            read_piped_key(&mut input, false).unwrap().expose(),
            "rpa_valid_test_key"
        );

        for bad in [
            b"".as_slice(),
            b"\r\n",
            b"rpa key",
            b" rpa_key",
            b"rpa_key ",
            b"rpa_key\nsecond",
            b"rpa_key\0",
            b"rpa_\xff",
            &vec![b'a'; MAX_KEY_BYTES + 1],
        ] {
            let mut input = Cursor::new(bad.to_vec());
            let error = read_piped_key(&mut input, false).unwrap_err();
            assert_eq!(error.code, "INVALID_KEY");
            assert!(!error.render(false).contains("rpa_"));
        }
    }

    #[test]
    fn add_name_validation_never_echoes_key() {
        assert_eq!(prepare_add_name("Work", true).unwrap(), "Work");
        assert_eq!(prepare_add_name("  Work  ", true).unwrap(), "Work");
        assert_eq!(
            prepare_add_name("Work", false).unwrap_err().code,
            "KEY_STDIN_REQUIRED"
        );
        for bad in ["", "   ", "line\nbreak", &"x".repeat(49)] {
            assert_eq!(
                prepare_add_name(bad, true).unwrap_err().code,
                "INVALID_NAME"
            );
        }
    }

    #[test]
    fn terminal_input_is_refused_without_reading() {
        let mut input = UnreadableInput;
        let error = prepare_add("Work", true, &mut input, true).unwrap_err();
        assert_eq!(error.code, "KEY_STDIN_REQUIRED");
        assert!(!error.render(false).contains("rpa_"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_add_inputs_fail_before_network_or_vault() {
        let cases: &[(&str, &[u8], &str)] = &[
            ("Work", b"", "INVALID_KEY"),
            ("Work", b"not a key\n", "INVALID_KEY"),
            ("Work", b"\xff\xfe\n", "INVALID_KEY"),
            ("", b"rpa_valid_test_key\n", "INVALID_NAME"),
            ("line\nbreak", b"rpa_valid_test_key\n", "INVALID_NAME"),
            (
                "contains rpa_private_test_key",
                b"rpa_private_test_key\n",
                "INVALID_NAME",
            ),
        ];
        for (name, input_bytes, expected_code) in cases {
            let mut input = Cursor::new(input_bytes.to_vec());
            let error = execute_add_with_input(name, true, &mut input, false, false)
                .await
                .unwrap_err();
            assert_eq!(error.code, *expected_code);
            let rendered = error.render(false);
            let rendered_json = error.render(true);
            assert!(!rendered.contains("rpa_private_test_key"));
            assert!(!rendered_json.contains("rpa_private_test_key"));
            assert!(!rendered.contains("not a key"));
        }

        let mut input = Cursor::new(b"rpa_valid_test_key\n".to_vec());
        let error = execute_add_with_input("Work", false, &mut input, false, false)
            .await
            .unwrap_err();
        assert_eq!(error.code, "KEY_STDIN_REQUIRED");

        let mut input = UnreadableInput;
        let error = execute_add_with_input("Work", true, &mut input, true, false)
            .await
            .unwrap_err();
        assert_eq!(error.code, "KEY_STDIN_REQUIRED");
    }

    #[test]
    fn added_account_rendering_never_includes_a_key() {
        let account = Account {
            id: "acct-1".into(),
            name: "Work".into(),
        };
        let human = render_added(&account, false);
        assert_eq!(human, "Added account acct-1 (Work).\n");
        assert!(!human.contains("rpa_"));
        let value: Value = serde_json::from_str(&render_added(&account, true)).unwrap();
        assert_eq!(value, json!({ "id": "acct-1", "name": "Work" }));
    }

    #[test]
    fn account_rendering_contains_only_metadata() {
        let accounts = vec![Account {
            id: "acct-1".into(),
            name: "Work".into(),
        }];
        let text = render_accounts(&accounts, false);
        assert!(text.contains("ID"));
        assert!(text.contains("acct-1"));
        assert!(text.contains("Work"));
        let value: Value = serde_json::from_str(&render_accounts(&accounts, true)).unwrap();
        assert_eq!(value, json!([{ "id": "acct-1", "name": "Work" }]));
        assert_eq!(render_accounts(&[], false), "No saved accounts.\n");
        assert_eq!(
            serde_json::from_str::<Value>(&render_accounts(&[], true)).unwrap(),
            json!([])
        );
    }

    #[test]
    fn pod_and_volume_output_never_contains_private_fields() {
        let pod = test_pod();
        let human = render_pods(std::slice::from_ref(&pod), false);
        let status_human = render_pod_status(&pod, false);
        let pods_json = render_pods(std::slice::from_ref(&pod), true);
        let status_json = render_pod_status(&pod, true);
        for text in [&human, &status_human, &pods_json, &status_json] {
            assert!(!text.contains("rpa_private_test_value"));
            assert!(!text.contains("RUNPOD_API_KEY"));
        }

        let volume = test_volume();
        let volume_human = render_volumes(std::slice::from_ref(&volume), false);
        let volume_json = render_volumes(std::slice::from_ref(&volume), true);
        assert!(volume_human.contains("models"));
        assert!(volume_human.contains("100 GB"));
        assert!(!volume_json.contains("rpa_"));
    }

    #[test]
    fn json_contracts_have_stable_fields() {
        let pod = test_pod();
        let pods: Value =
            serde_json::from_str(&render_pods(std::slice::from_ref(&pod), true)).unwrap();
        assert_eq!(
            pods,
            json!([{
                "id": "pod-1",
                "name": "training",
                "status": "RUNNING",
                "container_running": true,
                "gpu": { "id": "NVIDIA GeForce RTX 4090", "count": 1 },
                "cost": 0.34,
                "location": "US-TX-3"
            }])
        );

        let status: Value = serde_json::from_str(&render_pod_status(&pod, true)).unwrap();
        assert_eq!(status, pods[0]);

        let volume = test_volume();
        let volumes: Value =
            serde_json::from_str(&render_volumes(std::slice::from_ref(&volume), true)).unwrap();
        assert_eq!(
            volumes,
            json!([{
                "id": "vol-1",
                "name": "models",
                "tier": "NETWORK",
                "size": 100,
                "location": "US-TX-3"
            }])
        );
    }

    #[test]
    fn human_output_is_readable_and_handles_empty_lists() {
        let pod = test_pod();
        let human = render_pods(std::slice::from_ref(&pod), false);
        assert!(human.contains("ID"));
        assert!(human.contains("STATUS"));
        assert!(human.contains("pod-1"));
        assert!(human.contains("NVIDIA GeForce RTX 4090 x1"));
        assert!(human.contains("$0.34/h"));
        assert!(render_pods(&[], false).contains("No pods found."));
        assert!(render_volumes(&[], false).contains("No volumes found."));

        let status = render_pod_status(&pod, false);
        assert!(status.contains("container_running: true"));
        assert!(status.ends_with('\n'));
    }

    #[test]
    fn human_output_sanitizes_control_characters() {
        let mut pod = test_pod();
        pod.name = "evil\nname\x1b[31m".into();
        let human = render_pod_status(&pod, false);
        assert!(!human.contains('\x1b'));
        assert_eq!(human.lines().count(), 7);

        let json_output = render_pod_status(&pod, true);
        let value: Value = serde_json::from_str(&json_output).unwrap();
        assert_eq!(value["name"], "evil\nname\x1b[31m");
        assert!(!json_output.contains('\x1b'));
    }

    #[test]
    fn api_errors_use_safe_static_messages() {
        for error in [
            ApiError::Authentication,
            ApiError::Forbidden,
            ApiError::RateLimited,
            ApiError::Network,
            ApiError::InvalidResponse,
            ApiError::Rejected,
            ApiError::Conflict,
            ApiError::UnknownOutcome,
        ] {
            let mapped = api_error(error);
            assert!(!mapped.message.is_empty());
            assert!(!mapped.code.is_empty());
            assert!(!mapped.render(false).contains("rpa_"));
            let json = mapped.render(true);
            let value: Value = serde_json::from_str(&json).unwrap();
            assert_eq!(value["error"]["code"], mapped.code);
            assert_eq!(value["error"]["message"], mapped.message);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_inputs_fail_before_touching_vault_or_network() {
        let empty_account = Cli::try_parse_from(["rp", "pods", "list", "--account", ""]).unwrap();
        let error = execute(empty_account).await.unwrap_err();
        assert_eq!(error.code, "INVALID_ACCOUNT");

        let bad_pod = Cli::try_parse_from([
            "rp",
            "pod",
            "status",
            "--account",
            "acct-1",
            "--pod-id",
            "../pod",
        ])
        .unwrap();
        let error = execute(bad_pod).await.unwrap_err();
        assert_eq!(error.code, "INVALID_POD_ID");

        let bad_volume_account =
            Cli::try_parse_from(["rp", "volumes", "list", "--account", "bad id"]).unwrap();
        let error = execute(bad_volume_account).await.unwrap_err();
        assert_eq!(error.code, "INVALID_ACCOUNT");
    }
}
