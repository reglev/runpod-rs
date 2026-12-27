//! Shared implementation of the native Runpod profile CLIs.

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use runpod_plugin_api::{Kind, Profile, catalog};
use serde::Serialize;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Inspect Runpod profile configuration and status",
    disable_help_subcommand = true
)]
struct Cli {
    /// Print machine-readable JSON to stdout.
    #[arg(long, global = true)]
    json: bool,
    /// Project root containing the profile configuration.
    #[arg(long, global = true, value_name = "PATH", default_value = ".")]
    root: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Describe this plugin and its capabilities.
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
}

#[derive(Debug, Subcommand)]
enum ProfilesCommand {
    /// List all profiles discovered for this plugin.
    List,
}

#[derive(Serialize)]
struct Describe<'a> {
    protocol: u32,
    plugin: &'a str,
    name: &'a str,
    capabilities: [&'a str; 3],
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

fn binary_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Llm => "runpod-llm",
        Kind::Comfyui => "runpod-comfyui",
    }
}

fn parse_cli(kind: Kind) -> Cli {
    let bin = binary_name(kind);
    let matches = match Cli::command()
        .name(bin)
        .bin_name(bin)
        .try_get_matches_from(std::env::args_os())
    {
        Ok(matches) => matches,
        Err(error) => error.exit(),
    };
    match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(error) => error.exit(),
    }
}

/// Run the CLI for the selected plugin kind and return the process exit code.
pub fn run(kind: Kind) -> ExitCode {
    let cli = parse_cli(kind);
    match execute(kind, &cli) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}

fn execute(kind: Kind, cli: &Cli) -> Result<bool, String> {
    match &cli.command {
        Command::Describe => {
            let describe = Describe {
                protocol: 1,
                plugin: kind.id(),
                name: kind.name(),
                capabilities: ["profiles.list", "status", "doctor"],
            };
            if cli.json {
                print_json(&describe)?;
            } else {
                println!("{}: {}", kind.id(), kind.name());
                println!("Capabilities: {}", describe.capabilities.join(", "));
            }
            Ok(true)
        }
        Command::Doctor => doctor(kind, cli),
        Command::Profiles {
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
            Ok(true)
        }
        Command::Status {
            profile,
            account,
            pod_id,
        } => status(kind, cli, profile, account.as_deref(), pod_id.as_deref()),
    }
}

fn status(
    kind: Kind,
    cli: &Cli,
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

fn doctor(kind: Kind, cli: &Cli) -> Result<bool, String> {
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
