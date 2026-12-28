# runpod-rs

**Shared Rust libraries and the native `rp` CLI for Runpod Cockpit and the
Runpod LLM and ComfyUI plugins.**

[Cockpit](https://github.com/reglev/runpod-cockpit) ·
[Plugins (LLM and ComfyUI)](https://github.com/reglev/runpod-plugins)

This repository contains the UI-independent Runpod integration: REST API v2,
vault, S3 transfer, pod and volume actions, profiles and shared workflows. The
desktop app and the CLI use the same code. For general infrastructure tasks the
official [`runpodctl`](https://github.com/runpod/runpodctl) remains the first
choice; this repository is not a full replacement for it.

| Crate | Purpose |
| --- | --- |
| `runpod-core` | Runpod REST API v2, vault, S3 transfer, pod, volume and migration logic |
| `runpod-workflows` | Native controller for `start`, `repair`, `tunnel`, `stop` and `switch`; shared by the desktop app and the CLI |
| `runpod-plugin-api` | Versioned, credential-free profile metadata, safe discovery without shell execution, plugin kind detection |
| `runpod-profile-cli` | Profile commands of `rp` (`profiles list`, `status`, `start`, `stop`, …) |
| `rp` | The CLI: saved accounts, read-only resource queries and profile workflows |

## Requirements

- **Private repository:** Git with HTTPS access to
  `https://github.com/reglev/runpod-rs` (for example via `gh auth login`).
- **Host:** Rust stable (1.95 or newer) with Cargo for the build; Linux, macOS
  and Windows are supported. Saved accounts need an OS keychain (Linux:
  unlocked Secret Service, macOS: Keychain, Windows: Credential Manager).
- **Native profile workflows:** OpenSSH (`ssh`) must be in `PATH`; a matching
  SSH key is used. Locally **no Bash scripts, `jq`, `curl` or `runpodctl`**
  are needed. Setup commands run with Bash inside the remote Linux container.
  Tunnels use a local OpenSSH forward.
- **S3 migration:** Only between supported data centers; a separate Runpod S3
  key is stored in the vault. The experimental copy of a local volume disk
  additionally needs the tools and permissions described in the Cockpit
  handbook.

## Quick start

```bash
git clone https://github.com/reglev/runpod-rs.git
cd runpod-rs
cargo build --locked --release -p rp
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

`cargo install --locked --path crates/rp` puts `rp` into `~/.cargo/bin`.

## Profiles: `rp` in an LLM or ComfyUI workspace

There is one binary for both plugin families. `rp` reads the profiles below
`--root PATH` (default `.`) and detects from their `config.env` keys whether
the workspace is an LLM project (`STRATA_PORT`, `LLAMACPP_PORT`, `VLLM_PORT`,
`OLLAMA_PULL_MODELS`) or a ComfyUI project (`COMFYUI_*`). A root with both
kinds is rejected; a root without classifiable profiles is treated as an LLM
project. Configuration is read as data; shell code from profiles is never
executed. Profiles live in `conf/<id>/config.env`; the LLM ID `@root` names a
`config.env` directly in the project root.

```bash
cd ~/Projects/runpod/llm            # or any workspace, or pass --root PATH

# List profiles and check the workspace locally
rp profiles list
rp doctor
rp describe                         # detected plugin and its capabilities

# Validate an action without contacting Runpod and without changes
rp start --profile qwen38-vllm --dry-run

# Start with costs: explicit account and confirmation
rp start --profile qwen38-vllm --account ACCOUNT_ID --confirm

# Same, but retry up to 60 times (every 15 s) while the GPU is sold out
rp start --profile qwen38-vllm --account ACCOUNT_ID --confirm --retry-loops 60

# Remove a pod: exact ID and name are required, the volume stays
rp stop --root ~/Projects/runpod/comfyui --account ACCOUNT_ID --confirm \
  --profile 4090 --pod-id POD_ID --pod-name POD_NAME
```

Supported commands are `describe`, `doctor`, `profiles list` and `status`
(offline, or with `--account ID --pod-id POD`, where the pod name must match
the profile), plus `start`, `stop`, `repair-tunnel` (LLM tunnels only) and
`switch-engine` (only compatible LLM profiles explicitly configured for the
in-place switch). On a ComfyUI workspace `repair-tunnel` and `switch-engine`
fail with `UNSUPPORTED_ACTION`. `status` without an account and `--dry-run`
never contact Runpod; the latter only checks the local configuration of the
action. Every mutating action requires `--account` and `--confirm`; `stop` and
`switch-engine` additionally require `--pod-id` and `--pod-name`.
`--json` prints machine-readable results; progress and errors go to `stderr`. `Ctrl+C`
aborts the local workflow with exit code 130; cloud resources already created
may keep running.

### Retrying when no GPU is available

On Runpod the chosen GPU is very often not available in the selected region
at the moment you start. This is usually a short, temporary state, and a few
attempts in a row typically succeed. `start` therefore has a retry mode,
the same loop the Cockpit offers:

```bash
# Up to 60 further attempts, 15 s apart (about 15 minutes)
rp start --profile qwen38-vllm --account ACCOUNT_ID --confirm --retry-loops 60

# Longer pause between attempts
rp start --profile 4090 --account ACCOUNT_ID --confirm \
  --retry-loops 120 --retry-wait 30
```

`--retry-loops N` (0–1000, default 0 = no retry) repeats the start only after
an explicit GPU capacity rejection; `--retry-wait SECONDS` (5–3600, default
15) is the pause in between. Every other failure ends the command at once,
and `Ctrl+C` also cancels the wait. Each attempt is reported on `stderr`. The
automatic migration to another machine remains a Cockpit feature; `rp`
retries the same profile.

### Cost guard and stop

- If `COST_GUARD_HOURS` is set in `config.env` (integer 1 to 8760), the
  controller sends a server-side `stopAt` to Runpod when it creates a pod or
  resumes a stopped one. A running pod keeps its existing deadline. This is a
  **stop, not a termination or deletion**: storage and volumes may keep costing
  money. Without `COST_GUARD_HOURS` no automatic stop is scheduled.
- `stop` re-checks ID, name, volume and status and removes only the pod. The
  network volume is kept. The desktop app additionally asks you to type the
  displayed pod name.
- Cancelling ends only the local workflow; cloud resources and processes on the
  pod may keep running. Nothing is deleted automatically on cancel, error,
  switch or migration.

## Accounts and resources

`rp` stores account metadata locally; API keys live in the OS keychain. It
never writes `~/.runpod/config.toml`, never reads arbitrary configuration files
and never prints API keys. Accounts are used only through explicit saved
account IDs.

```bash
printf '%s' "$RUNPOD_API_KEY" | rp accounts add --name Work --key-stdin
rp accounts list
rp pods list --account ACCOUNT_ID
rp volumes list --account ACCOUNT_ID
rp pod status --account ACCOUNT_ID --pod-id POD_ID
rp --json pods list --account ACCOUNT_ID
```

`accounts add` verifies the account identity with Runpod and accepts the key
only through `--key-stdin` from a pipe, never directly from a terminal.

## Plugin API and safety

`runpod-plugin-api` detects profile metadata from `conf/*/config.env` and the
LLM root `config.env` (`@root`). Only explicitly allowed metadata fields are
kept; shell code is never executed. The v1 JSON schema of `profiles list
--json` is in [`plugins/catalog-v1.schema.json`](plugins/catalog-v1.schema.json).

- Live requests go directly to the Runpod REST API v2.
- Writes are not retried automatically after an unclear outcome.
- SSH and HTTPS are offered only while the container is actually running.
- Migration and transfer never delete source resources automatically.
- The local volume disk copy is experimental; direct migration with a chosen
  data center uses existing volumes at the same location or supported S3
  transfer between locations. The source pod and its volumes are always kept.
  Details and cost notes are in the
  [Cockpit handbook](https://github.com/reglev/runpod-cockpit/blob/main/docs/HANDBOOK.md).
- Planned steps and limits: [Cockpit roadmap](https://github.com/reglev/runpod-cockpit/blob/main/ROADMAP.md).

## Contributing: local checks and secret scanning

Credentials must never reach the repository. The CI scans the worktree and
the whole history with gitleaks, but a leak found there is already published.
Activate the versioned Git hooks once per clone, so the same scan blocks a
commit before it exists:

```bash
tools/install-git-hooks.sh   # sets core.hooksPath=.githooks
```

`pre-commit` rejects secret-like files (`.env`, private keys, local state),
runs `gitleaks` over the staged changes (required; install it from the
[gitleaks releases](https://github.com/gitleaks/gitleaks/releases)) and
checks formatting. `pre-push` scans the pushed commits and runs the slow CI
checks. Both can be bypassed deliberately with `--no-verify`.
