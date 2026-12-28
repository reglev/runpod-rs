//! Profile commands of the `rp` CLI. The plugin kind (LLM or ComfyUI) is
//! detected from the profile configuration below `--root`, never compiled in.

use clap::{Args, Subcommand};
use runpod_plugin_api::{Kind, Profile, catalog, detect_kind};
pub use runpod_workflows::tunnel_helper;
use runpod_workflows::{
    Action, Failure as WorkflowFailure, Request, run as run_workflow, validate as validate_workflow,
};
use serde::Serialize;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const LLM_CAPABILITIES: &[&str] = &[
    "profiles.list",
    "status",
    "doctor",
    "start",
    "stop",
    "repair-tunnel",
    "switch-engine",
];
const COMFY_CAPABILITIES: &[&str] = &["profiles.list", "status", "doctor", "start", "stop"];

fn capabilities(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Llm => LLM_CAPABILITIES,
        Kind::Comfyui => COMFY_CAPABILITIES,
    }
}

fn supports_action(kind: Kind, action: Action) -> bool {
    match kind {
        Kind::Llm => matches!(
            action,
            Action::Start | Action::Stop | Action::Tunnel | Action::Switch
        ),
        Kind::Comfyui => matches!(action, Action::Start | Action::Stop),
    }
}

/// Global options of the host CLI that every profile command needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Print machine-readable JSON to stdout.
    pub json: bool,
    /// Validate a workflow request without contacting Runpod or mutating files.
    pub dry_run: bool,
    /// Project root containing the profile configuration.
    pub root: PathBuf,
}

/// Profile subcommands, flattened into the `rp` command line.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ProfileCommand {
    /// Describe the detected plugin and its capabilities.
    Describe,
    /// Check that the project root and profile configuration are usable.
    Doctor,
    /// Inspect configured profiles.
    Profiles {
        #[command(subcommand)]
        command: ProfilesCommand,
    },
    /// Show configuration status, optionally enriched with live pod status.
    Status {
        /// Profile ID from the catalog.
        #[arg(long, value_name = "ID")]
        profile: String,
        /// Account ID used with --pod-id to query live pod status.
        #[arg(long, value_name = "ID", requires = "pod_id")]
        account: Option<String>,
        /// Pod ID used with --account to query live pod status.
        #[arg(long, value_name = "ID", requires = "account")]
        pod_id: Option<String>,
    },
    /// Start the confirmed pod and engine for a profile.
    Start(ActionArgs),
    /// Remove the explicitly confirmed pod; keep its network volume.
    Stop(ActionArgs),
    /// Repair the local tunnel for an explicitly identified pod (LLM only).
    RepairTunnel(ActionArgs),
    /// Switch an explicitly identified pod to this profile's engine in place (LLM only).
    SwitchEngine(ActionArgs),
}

#[derive(Debug, Clone, PartialEq, Eq, Args)]
pub struct ActionArgs {
    /// Profile ID from the catalog.
    #[arg(long, value_name = "ID")]
    pub profile: String,
    /// Explicit saved vault account ID. Not required with --dry-run.
    #[arg(long, value_name = "ID")]
    pub account: Option<String>,
    /// Confirm the live mutation. Required unless --dry-run is used.
    #[arg(long)]
    pub confirm: bool,
    /// Exact pod ID shown at confirmation. Required for stop and switch-engine;
    /// optional for start and repair-tunnel, but then --pod-name is also required.
    #[arg(long, value_name = "ID")]
    pub pod_id: Option<String>,
    /// Exact pod name shown at confirmation. Required for stop and switch-engine;
    /// optional for start and repair-tunnel, but then --pod-id is also required.
    #[arg(long, value_name = "NAME")]
    pub pod_name: Option<String>,
    /// Retry start up to N more times after an explicit GPU capacity rejection
    /// (0 = no retry). Other failures are never retried.
    #[arg(long, value_name = "N", default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..=1000))]
    pub retry_loops: u32,
    /// Seconds to wait between retries.
    #[arg(long, value_name = "SECONDS", default_value_t = 15, value_parser = clap::value_parser!(u64).range(5..=3600))]
    pub retry_wait: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum ProfilesCommand {
    /// List all profiles discovered below the project root.
    List,
}

#[derive(Serialize)]
struct Describe<'a> {
    protocol: u32,
    plugin: &'a str,
    name: &'a str,
    capabilities: &'a [&'a str],
}

#[derive(Serialize)]
struct OfflineStatus<'a> {
    protocol: u32,
    plugin: &'a str,
    profile: &'a str,
    mode: &'static str,
    status: &'static str,
    engine: &'a str,
    pod_name: Option<&'a str>,
    volume_name: Option<&'a str>,
    gpu: Option<&'a str>,
    location: Option<&'a str>,
}

#[derive(Serialize)]
struct LiveStatus<'a> {
    protocol: u32,
    plugin: &'a str,
    profile: &'a str,
    mode: &'static str,
    status: &'a str,
    id: &'a str,
    container_running: bool,
}

#[derive(Serialize)]
struct DoctorReport<'a> {
    protocol: u32,
    plugin: &'a str,
    ok: bool,
    root: String,
    profiles: usize,
    active: Option<&'a str>,
    issues: Vec<String>,
}

#[derive(Serialize)]
struct Source<'a> {
    pod_id: &'a str,
    pod_name: &'a str,
}

#[derive(Serialize)]
struct WorkflowSuccess<'a> {
    protocol: u32,
    plugin: &'a str,
    profile: &'a str,
    action: &'a str,
    mode: &'a str,
    status: &'a str,
    ok: bool,
    dry_run: bool,
    account: Option<&'a str>,
    source: Option<Source<'a>>,
}

#[derive(Serialize)]
struct ErrorDetail<'a> {
    code: &'a str,
    message: &'a str,
}

#[derive(Serialize)]
struct WorkflowError<'a> {
    protocol: u32,
    plugin: &'a str,
    profile: &'a str,
    action: &'a str,
    ok: bool,
    dry_run: bool,
    error: ErrorDetail<'a>,
}

#[derive(Serialize)]
struct ProgressEvent<'a> {
    protocol: u32,
    plugin: &'a str,
    profile: &'a str,
    action: &'a str,
    #[serde(rename = "type")]
    event_type: &'static str,
    message: &'a str,
}

struct CliFailure {
    code: &'static str,
    message: String,
    exit_code: u8,
}

impl CliFailure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            exit_code: 1,
        }
    }

    fn cancelled() -> Self {
        Self {
            code: "CANCELLED",
            message: "cancelled".into(),
            exit_code: 130,
        }
    }
}

/// Run one profile command and return the process exit code.
///
/// The plugin kind is detected from the profiles below `options.root`; a root
/// without classifiable profiles is treated as an LLM project.
pub fn execute(command: &ProfileCommand, options: &Options) -> ExitCode {
    let cli = options;
    if cli.dry_run
        && matches!(
            command,
            ProfileCommand::Status {
                account: Some(_),
                ..
            }
        )
    {
        eprintln!("error: --dry-run is not available for a live status query");
        return ExitCode::FAILURE;
    }
    let kind = match detect_kind(&cli.root) {
        Ok(kind) => kind.unwrap_or(Kind::Llm),
        Err(error) => {
            eprintln!("error: cannot detect plugin kind: {error}");
            return ExitCode::FAILURE;
        }
    };
    match run_command(kind, cli, command) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run_command(kind: Kind, cli: &Options, command: &ProfileCommand) -> Result<ExitCode, String> {
    match command {
        ProfileCommand::Describe => {
            let describe = Describe {
                protocol: 1,
                plugin: kind.id(),
                name: kind.name(),
                capabilities: capabilities(kind),
            };
            if cli.json {
                print_json(&describe)?;
            } else {
                println!("{}: {}", kind.id(), kind.name());
                println!("Capabilities: {}", describe.capabilities.join(", "));
            }
            Ok(ExitCode::SUCCESS)
        }
        ProfileCommand::Doctor => Ok(if doctor(kind, cli)? {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }),
        ProfileCommand::Profiles {
            command: ProfilesCommand::List,
        } => {
            let catalog = catalog(&cli.root, kind).map_err(|error| {
                format!("cannot read profiles from {}: {error}", cli.root.display())
            })?;
            if cli.json {
                print_json(&catalog)?;
            } else {
                if let Some(active) = &catalog.active {
                    println!("Active profile: {active}");
                }
                if catalog.profiles.is_empty() {
                    println!("No profiles found in {}", cli.root.display());
                }
                for profile in &catalog.profiles {
                    let marker = if catalog.active.as_deref() == Some(profile.id.as_str()) {
                        "*"
                    } else {
                        " "
                    };
                    println!(
                        "{marker} {}\t{}\tpod={}\tvolume={}\tgpu={}\tlocation={}",
                        profile.id,
                        profile.engine,
                        optional(profile.pod_name.as_deref()),
                        optional(profile.volume_name.as_deref()),
                        optional(profile.gpu.as_deref()),
                        optional(profile.location.as_deref()),
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        ProfileCommand::Status {
            profile,
            account,
            pod_id,
        } => Ok(
            if status(kind, cli, profile, account.as_deref(), pod_id.as_deref())? {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            },
        ),
        ProfileCommand::Start(args) => Ok(workflow_command(kind, cli, Action::Start, args)),
        ProfileCommand::Stop(args) => Ok(workflow_command(kind, cli, Action::Stop, args)),
        ProfileCommand::RepairTunnel(args) => Ok(workflow_command(kind, cli, Action::Tunnel, args)),
        ProfileCommand::SwitchEngine(args) => Ok(workflow_command(kind, cli, Action::Switch, args)),
    }
}

fn action_name(action: Action) -> &'static str {
    match action {
        Action::Start => "start",
        Action::Stop => "stop",
        Action::Tunnel => "repair-tunnel",
        Action::Switch => "switch-engine",
        Action::Repair => "repair",
    }
}

fn workflow_command(kind: Kind, cli: &Options, action: Action, args: &ActionArgs) -> ExitCode {
    let action_label = action_name(action);
    if !supports_action(kind, action) {
        let failure = CliFailure::new(
            "UNSUPPORTED_ACTION",
            format!("{action_label} is not supported for {}", kind.id()),
        );
        return report_workflow_error(kind, cli, &args.profile, action_label, &failure);
    }
    let source = match source_from_args(action, action_label, args) {
        Ok(source) => source,
        Err(failure) => {
            return report_workflow_error(kind, cli, &args.profile, action_label, &failure);
        }
    };
    if args.retry_loops > 0 && action != Action::Start {
        let failure = CliFailure::new(
            "INVALID_ARGUMENTS",
            "--retry-loops is only available for start",
        );
        return report_workflow_error(kind, cli, &args.profile, action_label, &failure);
    }

    if !cli.dry_run {
        if !args.confirm {
            let failure = CliFailure::new(
                "CONFIRMATION_REQUIRED",
                "--confirm is required for live workflow execution",
            );
            return report_workflow_error(kind, cli, &args.profile, action_label, &failure);
        }
        if args
            .account
            .as_deref()
            .is_none_or(|account| account.trim().is_empty())
        {
            let failure = CliFailure::new(
                "ACCOUNT_REQUIRED",
                "--account is required for live workflow execution; use --dry-run for offline validation",
            );
            return report_workflow_error(kind, cli, &args.profile, action_label, &failure);
        }
        if args
            .account
            .as_deref()
            .is_some_and(|account| account.chars().any(char::is_control))
        {
            let failure = CliFailure::new(
                "INVALID_ARGUMENTS",
                "--account must not contain control characters",
            );
            return report_workflow_error(kind, cli, &args.profile, action_label, &failure);
        }
    }

    let request = Request {
        root: cli.root.clone(),
        kind,
        profile: args.profile.clone(),
        action,
        source,
    };

    if let Err(failure) = validate_workflow(&request) {
        let failure = CliFailure::new(
            "INVALID_REQUEST",
            sanitize_message(&format!("invalid request: {failure}")),
        );
        return report_workflow_error(kind, cli, &args.profile, action_label, &failure);
    }

    if cli.dry_run {
        return print_workflow_success(
            kind,
            cli,
            &request.profile,
            action_label,
            args.account.as_deref(),
            request.source.as_ref(),
            true,
        );
    }

    let account = args
        .account
        .as_deref()
        .expect("live account presence was checked above")
        .to_owned();
    let profile_out = request.profile.clone();
    let source_out = request.source.clone();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let failure = CliFailure::new(
                "INTERNAL_ERROR",
                sanitize_message(&format!("cannot start async runtime: {error}")),
            );
            return report_workflow_error(kind, cli, &args.profile, action_label, &failure);
        }
    };
    let log = progress_logger(kind, cli, profile_out.clone(), action_label);
    let retry = Retry {
        loops: args.retry_loops,
        wait: Duration::from_secs(args.retry_wait),
    };
    let outcome = runtime.block_on(execute_live(account, request, retry, log));
    match outcome {
        Ok(()) => print_workflow_success(
            kind,
            cli,
            &profile_out,
            action_label,
            args.account.as_deref(),
            source_out.as_ref(),
            false,
        ),
        Err(failure) => report_workflow_error(kind, cli, &profile_out, action_label, &failure),
    }
}

fn source_from_args(
    action: Action,
    action_label: &'static str,
    args: &ActionArgs,
) -> Result<Option<(String, String)>, CliFailure> {
    match (&args.pod_id, &args.pod_name) {
        (Some(pod_id), Some(pod_name)) => {
            if pod_id.is_empty() || pod_name.is_empty() {
                return Err(CliFailure::new(
                    "INVALID_ARGUMENTS",
                    "--pod-id and --pod-name must not be empty",
                ));
            }
            Ok(Some((pod_id.clone(), pod_name.clone())))
        }
        (None, None) => {
            if matches!(action, Action::Stop | Action::Switch) {
                Err(CliFailure::new(
                    "INVALID_ARGUMENTS",
                    format!("{action_label} requires --pod-id and --pod-name"),
                ))
            } else {
                Ok(None)
            }
        }
        _ => Err(CliFailure::new(
            "INVALID_ARGUMENTS",
            "--pod-id and --pod-name must be supplied together",
        )),
    }
}

fn progress_logger(
    kind: Kind,
    cli: &Options,
    profile: String,
    action: &'static str,
) -> impl Fn(&str) + Send + Sync {
    let json = cli.json;
    let plugin = kind.id();
    move |line: &str| {
        let safe = sanitize_message(line);
        if safe.is_empty() {
            return;
        }
        if json {
            let event = ProgressEvent {
                protocol: 1,
                plugin,
                profile: &profile,
                action,
                event_type: "progress",
                message: &safe,
            };
            if let Ok(text) = serde_json::to_string(&event) {
                eprintln!("{text}");
            }
        } else {
            eprintln!("{safe}");
        }
    }
}

/// Retry policy for an explicit GPU capacity rejection, as in Cockpit.
#[derive(Clone, Copy)]
struct Retry {
    loops: u32,
    wait: Duration,
}

async fn execute_live(
    account: String,
    request: Request,
    retry: Retry,
    log: impl Fn(&str) + Send + Sync,
) -> Result<(), CliFailure> {
    let cancel = Arc::new(AtomicBool::new(false));
    let client = {
        let account_future = runpod_core::account_client(&account);
        tokio::pin!(account_future);
        let mut signal_error = false;
        let result = loop {
            tokio::select! {
                result = &mut account_future => break result,
                signal = tokio::signal::ctrl_c(), if !signal_error => {
                    match signal {
                        Ok(()) => {
                            cancel.store(true, Ordering::SeqCst);
                            return Err(CliFailure::cancelled());
                        }
                        Err(_) => signal_error = true,
                    }
                }
            }
        };
        result.map_err(account_failure)?
    };

    let mut attempt = 1;
    loop {
        let result = run_attempt(&client, request.clone(), &cancel, &log).await;
        match result {
            Ok(()) => return Ok(()),
            Err(_) if cancel.load(Ordering::SeqCst) => return Err(CliFailure::cancelled()),
            Err(WorkflowFailure::Capacity) if attempt <= retry.loops => {
                log(&format!(
                    "GPU unavailable: attempt {attempt} of {} failed, next in {}s",
                    retry.loops + 1,
                    retry.wait.as_secs()
                ));
                tokio::select! {
                    () = tokio::time::sleep(retry.wait) => {}
                    _ = tokio::signal::ctrl_c() => {
                        cancel.store(true, Ordering::SeqCst);
                        return Err(CliFailure::cancelled());
                    }
                }
                attempt += 1;
            }
            Err(failure) => {
                return Err(CliFailure::new(
                    "WORKFLOW_FAILED",
                    sanitize_message(&format!("workflow failed: {failure}")),
                ));
            }
        }
    }
}

/// Run the workflow once; Ctrl+C sets `cancel` and the result is then a failure.
async fn run_attempt(
    client: &runpod_core::runpod::Runpod,
    request: Request,
    cancel: &Arc<AtomicBool>,
    log: &(impl Fn(&str) + Send + Sync),
) -> Result<(), WorkflowFailure> {
    let run_future = run_workflow(client, request, cancel.clone(), log);
    tokio::pin!(run_future);
    let mut interrupted = false;
    loop {
        tokio::select! {
            result = &mut run_future => return result,
            signal = tokio::signal::ctrl_c(), if !interrupted => {
                interrupted = true;
                if signal.is_ok() {
                    cancel.store(true, Ordering::SeqCst);
                }
            }
        }
    }
}

fn account_failure(code: &'static str) -> CliFailure {
    match code {
        "ACCOUNT_INDEX_UNAVAILABLE" => CliFailure::new(
            "ACCOUNT_INDEX_UNAVAILABLE",
            "The saved account index could not be read.",
        ),
        "ACCOUNT_NOT_FOUND" => CliFailure::new(
            "ACCOUNT_NOT_FOUND",
            "The selected account is not saved in the vault.",
        ),
        "VAULT_UNAVAILABLE" => CliFailure::new(
            "VAULT_UNAVAILABLE",
            "The selected account credential could not be read from the vault.",
        ),
        "CLIENT_UNAVAILABLE" => CliFailure::new(
            "CLIENT_UNAVAILABLE",
            "A Runpod client could not be created for the selected account.",
        ),
        "ACCOUNT_CHECK_FAILED" => CliFailure::new(
            "ACCOUNT_CHECK_FAILED",
            "The selected account identity could not be verified.",
        ),
        "ACCOUNT_MISMATCH" => CliFailure::new(
            "ACCOUNT_MISMATCH",
            "The selected account credential belongs to a different account.",
        ),
        _ => CliFailure::new(
            "ACCOUNT_UNAVAILABLE",
            "The selected account is unavailable.",
        ),
    }
}

fn print_workflow_success(
    kind: Kind,
    cli: &Options,
    profile: &str,
    action: &'static str,
    account: Option<&str>,
    source: Option<&(String, String)>,
    dry_run: bool,
) -> ExitCode {
    let mode = if dry_run { "dry-run" } else { "live" };
    let status = if dry_run { "validated" } else { "ok" };
    let source = source.map(|(pod_id, pod_name)| Source { pod_id, pod_name });
    let report = WorkflowSuccess {
        protocol: 1,
        plugin: kind.id(),
        profile,
        action,
        mode,
        status,
        ok: true,
        dry_run,
        account,
        source,
    };
    if cli.json {
        match print_json(&report) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::FAILURE
            }
        }
    } else {
        println!("profile: {profile}");
        println!("action: {action}");
        println!("mode: {mode}");
        println!("status: {status}");
        println!("account: {}", optional(report.account));
        if let Some(source) = &report.source {
            println!("pod_id: {}", source.pod_id);
            println!("pod_name: {}", source.pod_name);
        } else {
            println!("pod_id: -");
            println!("pod_name: -");
        }
        ExitCode::SUCCESS
    }
}

fn report_workflow_error(
    kind: Kind,
    cli: &Options,
    profile: &str,
    action: &'static str,
    failure: &CliFailure,
) -> ExitCode {
    let message = sanitize_message(&failure.message);
    if cli.json {
        let report = WorkflowError {
            protocol: 1,
            plugin: kind.id(),
            profile,
            action,
            ok: false,
            dry_run: cli.dry_run,
            error: ErrorDetail {
                code: failure.code,
                message: &message,
            },
        };
        match serde_json::to_string(&report) {
            Ok(line) => eprintln!("{line}"),
            Err(_) => eprintln!(
                "{{\"protocol\":1,\"plugin\":\"{}\",\"ok\":false,\"dry_run\":{},\"error\":{{\"code\":\"{}\",\"message\":\"{}\"}}}}",
                kind.id(),
                cli.dry_run,
                failure.code,
                message.replace('"', "'")
            ),
        }
    } else {
        eprintln!("error: {message}");
    }
    ExitCode::from(failure.exit_code)
}

fn sanitize_message(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let mut parts = Vec::new();
    for word in cleaned.split_whitespace() {
        parts.push(redact_word(word));
    }
    parts.join(" ")
}

fn redact_word(word: &str) -> String {
    let lower = word.to_ascii_lowercase();
    let sensitive = word.contains("rpa_")
        || word.contains("rps_")
        || word.contains("hf_")
        || lower.starts_with("sk-")
        || lower.contains("token=")
        || lower.contains("password=")
        || lower.contains("secret=")
        || lower.contains("api_key=")
        || lower.contains("apikey=")
        || (word.contains("://") && word.contains('@'));
    if sensitive {
        return "[redacted]".into();
    }
    if let Some((key, _)) = word.split_once('=') {
        let key = key.to_ascii_uppercase();
        if key.contains("TOKEN")
            || key.contains("SECRET")
            || key.contains("PASSWORD")
            || key.contains("API_KEY")
            || key.contains("PRIVATE_KEY")
        {
            return "[redacted]".into();
        }
    }
    word.to_owned()
}

fn status(
    kind: Kind,
    cli: &Options,
    profile_id: &str,
    account: Option<&str>,
    pod_id: Option<&str>,
) -> Result<bool, String> {
    let catalog = catalog(&cli.root, kind)
        .map_err(|error| format!("cannot read profiles from {}: {error}", cli.root.display()))?;
    let profile = catalog
        .profiles
        .iter()
        .find(|profile| profile.id == profile_id)
        .ok_or_else(|| format!("profile not found: {profile_id}"))?;

    match (account, pod_id) {
        (Some(account), Some(pod_id)) => {
            if account.is_empty() || pod_id.is_empty() {
                return Err("--account and --pod-id must not be empty".into());
            }
            let expected_name = profile
                .pod_name
                .as_deref()
                .ok_or_else(|| format!("profile {profile_id} has no pod_name configured"))?;
            let pod = fetch_pod(account, pod_id)?;
            if pod.name != expected_name {
                return Err(format!(
                    "pod {} is named {:?}, expected profile pod_name {:?}",
                    pod.id, pod.name, expected_name
                ));
            }
            let status = LiveStatus {
                protocol: 1,
                plugin: kind.id(),
                profile: &profile.id,
                mode: "live",
                status: &pod.status,
                id: &pod.id,
                container_running: pod.container_running(),
            };
            if cli.json {
                print_json(&status)?;
            } else {
                println!("profile: {}", status.profile);
                println!("status: {}", status.status);
                println!("id: {}", status.id);
                println!("container_running: {}", status.container_running);
            }
        }
        (None, None) => {
            let status = OfflineStatus {
                protocol: 1,
                plugin: kind.id(),
                profile: &profile.id,
                mode: "offline",
                status: "configured",
                engine: &profile.engine,
                pod_name: profile.pod_name.as_deref(),
                volume_name: profile.volume_name.as_deref(),
                gpu: profile.gpu.as_deref(),
                location: profile.location.as_deref(),
            };
            if cli.json {
                print_json(&status)?;
            } else {
                print_profile_status(&status);
            }
        }
        _ => {
            return Err("--account and --pod-id must be supplied together".into());
        }
    }
    Ok(true)
}

fn print_profile_status(status: &OfflineStatus<'_>) {
    println!("profile: {}", status.profile);
    println!("mode: {}", status.mode);
    println!("status: {}", status.status);
    println!("engine: {}", status.engine);
    println!("pod_name: {}", optional(status.pod_name));
    println!("volume_name: {}", optional(status.volume_name));
    println!("gpu: {}", optional(status.gpu));
    println!("location: {}", optional(status.location));
}

fn fetch_pod(account: &str, pod_id: &str) -> Result<runpod_core::runpod::Pod, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("cannot start async runtime: {error}"))?;
    runtime
        .block_on(runpod_core::account_pod(account, pod_id))
        .map_err(|error| format!("pod lookup failed: {error}"))
}

fn doctor(kind: Kind, cli: &Options) -> Result<bool, String> {
    let root = cli.root.display().to_string();
    let mut issues = Vec::new();
    let mut profiles = 0usize;
    let mut active: Option<String> = None;

    match std::fs::metadata(&cli.root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => issues.push(format!("root is not a directory: {root}")),
        Err(error) => issues.push(format!("root is unavailable: {root}: {error}")),
    }

    if issues.is_empty() {
        match catalog(&cli.root, kind) {
            Ok(catalog) => {
                profiles = catalog.profiles.len();
                active = catalog.active;
                if let Some(active_id) = active.as_deref()
                    && !catalog
                        .profiles
                        .iter()
                        .any(|profile| profile.id == active_id)
                {
                    issues.push(format!(
                        "active profile {active_id:?} is not present in profiles"
                    ));
                }
                check_profiles(&catalog.profiles, &mut issues);
            }
            Err(error) => {
                issues.push(format!("cannot read profile configuration: {error}"));
            }
        }
    }

    let ok = issues.is_empty();
    let report = DoctorReport {
        protocol: 1,
        plugin: kind.id(),
        ok,
        root,
        profiles,
        active: active.as_deref(),
        issues,
    };
    if cli.json {
        print_json(&report)?;
    } else if report.ok {
        println!("{}: ok", kind.id());
        println!("root: {}", report.root);
        println!("profiles: {}", report.profiles);
        if let Some(active) = &report.active {
            println!("active: {active}");
        }
    } else {
        println!("{}: problems found", kind.id());
        for issue in &report.issues {
            println!("- {issue}");
        }
    }
    Ok(ok)
}

fn check_profiles(profiles: &[Profile], issues: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    for profile in profiles {
        if profile.id.trim().is_empty() {
            issues.push("profile with empty id".into());
        } else if !seen.insert(profile.id.as_str()) {
            issues.push(format!("duplicate profile id: {}", profile.id));
        }
        if profile.engine.trim().is_empty() {
            issues.push(format!("profile {} has no engine", profile.id));
        }
    }
}

fn optional(value: Option<&str>) -> &str {
    value.unwrap_or("-")
}

fn print_json<T: Serialize>(value: &T) -> Result<(), String> {
    let line = serde_json::to_string(value)
        .map_err(|error| format!("cannot serialize JSON output: {error}"))?;
    println!("{line}");
    Ok(())
}
