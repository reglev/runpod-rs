# runpod-rs

Shared, UI-independent Rust libraries and native CLIs for Runpod Cockpit,
Runpod LLM and Runpod ComfyUI.

| Crate | Purpose |
|---|---|
| `runpod-core` | Runpod REST API v2, vault, S3 transfer, pod and volume operations |
| `runpod-plugin-api` | Versioned, credential-free profile metadata and safe discovery |
| `runpod-profile-cli` | Shared implementation of the LLM and ComfyUI profile CLIs |
| `rp` | Supplemental Runpod CLI: local accounts and read-only resource queries |

The official [`runpodctl`](https://github.com/runpod/runpodctl) remains the
first choice for general Runpod infrastructure management. This repository
contains the shared integration code and the specialized workflow commands used
by the Cockpit plugins. It is not a replacement for `runpodctl`.

## Build and test

```sh
cargo build --locked --release -p rp
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

The standalone profile binaries live in their project repositories:
[`runpod-llm`](https://github.com/reglev/runpod-llm) and
[`runpod-comfyui`](https://github.com/reglev/runpod-comfyui).

## rp

`rp` stores account metadata locally; API keys stay in the operating system
keyring. It never writes `~/.runpod/config.toml` and never prints API keys.

```sh
rp accounts list
rp accounts add --name Arbeit --key-stdin
rp pods list --account ID
rp volumes list --account ID
rp pod status --account ID --pod-id POD
```

Pipe the key for `accounts add` from a password manager or standard input. The
command refuses to read a key directly from a terminal.

## Plugin API

`runpod-plugin-api` discovers profile metadata from `conf/*/config.env` and
the LLM root `config.env` (`@root`). Configuration values are parsed as plain
data and only explicitly allowlisted metadata fields are retained. Shell code
is never executed.

The v1 JSON catalog schema is in
[`plugins/catalog-v1.schema.json`](plugins/catalog-v1.schema.json). The CLI
commands `describe`, `doctor`, `profiles list` and `status` are implemented in
the shared `runpod-profile-cli` library; each project provides its own binary
and integration tests.

## Safety

- Live requests use Runpod REST API v2 directly.
- Writes are never retried automatically after ambiguous outcomes.
- SSH and HTTPS are only offered when the container is positively running.
- Migration and transfer routines never auto-delete source resources.
- See the Cockpit repository's `ROADMAP.md` for planned workflow stages.
