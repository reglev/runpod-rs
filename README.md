# runpod-rs

**Gemeinsame Rust-Bibliotheken und native CLIs für Runpod Cockpit, Runpod LLM
und Runpod ComfyUI.**

[Deutsch](#runpod-rs) · [English](#english) · [Español](#español) ·
[Cockpit](https://github.com/reglev/runpod-cockpit) ·
[Runpod LLM](https://github.com/reglev/runpod-llm) ·
[Runpod ComfyUI](https://github.com/reglev/runpod-comfyui)

Dieses Repository enthält die UI-unabhängige Integration für Runpod: REST API
v2, Vault, S3-Transfer, Pod- und Volume-Aktionen, Profile und gemeinsame
Workflows. Die Desktop-App und die Profil-CLIs nutzen denselben Code. Für
allgemeine Infrastrukturaufgaben bleibt die offizielle
[`runpodctl`](https://github.com/runpod/runpodctl) die erste Wahl; dieses
Repository ist kein vollständiger Ersatz dafür.

| Crate | Aufgabe |
| --- | --- |
| `runpod-core` | Runpod REST API v2, Vault, S3-Transfer, Pod-, Volume- und Migrationslogik |
| `runpod-workflows` | Nativer Controller für `start`, `repair`, `tunnel`, `stop` und `switch`; von Desktop und Profil-CLIs gemeinsam genutzt |
| `runpod-plugin-api` | Versionierte, schlüsselfreie Profil-Metadaten und sichere Erkennung ohne Shell-Ausführung |
| `runpod-profile-cli` | Gemeinsame Implementierung der Profil-CLIs `runpod-llm` und `runpod-comfyui` |
| `rp` | Ergänzende CLI: lokale Konten und lesende Ressourcenabfragen |

## Voraussetzungen

- **Privates Repository:** Git mit SSH-Schlüssel und Zugriff auf
  `git@github.com:reglev/runpod-rs.git`.
- **Host:** Rust Stable (mindestens 1.88) mit Cargo für den Build; Linux, macOS
  und Windows werden unterstützt. Für gespeicherte Zugänge wird ein
  Betriebssystem-Schlüsselbund benötigt (Linux: entsperrter Secret Service,
  macOS: Keychain, Windows: Credential Manager).
- **Native Profil-Workflows:** OpenSSH (`ssh`) muss im `PATH` liegen; ein
  passender SSH-Schlüssel wird verwendet. Lokal sind **keine Bash-Skripte,
  `jq`, `curl` oder `runpodctl` nötig**. Einrichtungsbefehle laufen per Bash im
  entfernten Linux-Container. Tunnel laufen über einen lokalen OpenSSH-Forward.
- **S3-Migration:** Nur zwischen unterstützten Rechenzentren; ein separater
  Runpod-S3-Schlüssel wird im Vault gespeichert. Die experimentelle Kopie einer
  lokalen Volume-Disk benötigt zusätzlich die im Cockpit-Handbuch beschriebenen
  Werkzeuge und Berechtigungen.

## Schnellstart

```bash
git clone git@github.com:reglev/runpod-rs.git
cd runpod-rs
cargo build --locked --release -p rp
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Die eigenständigen Profile-Binaries liegen in den Projekt-Repositorys
[`runpod-llm`](https://github.com/reglev/runpod-llm) und
[`runpod-comfyui`](https://github.com/reglev/runpod-comfyui).

## Profile: `runpod-llm` und `runpod-comfyui`

Profile werden ausschließlich über ein ausdrücklich angegebenes
Projektverzeichnis geladen: `--root PATH` (Standard `.`). Die Konfiguration
wird als Daten gelesen; Shell-Code aus Profilen wird nie ausgeführt. Für
Dateien im Projekt gilt `conf/<id>/config.env`; die LLM-ID `@root` bezeichnet
die `config.env` direkt im Projektverzeichnis.

```bash
# Profile auflisten und lokal prüfen
runpod-llm --root ../runpod-llm profiles list
runpod-llm --root ../runpod-llm doctor

# Aktion ohne Runpod-Kontakt und ohne Änderungen validieren
runpod-llm --root ../runpod-llm start --profile qwen38-flash-next --dry-run

# Kostenpflichtig starten: ausdrückliches Konto und Bestätigung
runpod-llm --root ../runpod-llm start --profile qwen38-flash-next --account ACCOUNT_ID --confirm

# Pod entfernen: exakte ID und Name sind Pflicht, das Volume bleibt erhalten
runpod-comfyui --root ../runpod-comfyui stop --account ACCOUNT_ID --confirm \
  --profile 4090 --pod-id POD_ID --pod-name POD_NAME
```

Unterstützte Befehle sind `describe`, `doctor`, `profiles list` und `status`
(offline oder mit `--account ID --pod-id POD`, wobei der Pod-Name zum Profil
passen muss), außerdem `start`, `stop`, `repair-tunnel` (nur LLM-Tunnel) und
`switch-engine` (nur ausdrücklich für den In-place-Wechsel konfigurierte,
kompatible LLM-Profile). `status` ohne Konto und `--dry-run` kontaktieren kein Runpod;
letzteres prüft nur die lokale Konfiguration der Aktion. Jede schreibende
Aktion verlangt `--account` und `--confirm`; `stop` und `switch-engine`
verlangen zusätzlich `--pod-id` und `--pod-name`. `--json` liefert
maschinenlesbare Ergebnisse, Fortschritt und Fehler gehen auf `stderr`.
`Strg+C` bricht den lokalen Ablauf mit Code 130 ab; bereits erstellte
Cloud-Ressourcen können weiterlaufen.

### Kostenschutz und Stopp

- Ist `COST_GUARD_HOURS` in `config.env` gesetzt (ganze Zahl 1 bis 8760), sendet
  der Controller beim Neuerstellen eines Pods oder beim erneuten Starten eines
  gestoppten Pods ein serverseitiges `stopAt` an Runpod. Ein laufender Pod
  behält seine bisherige Frist. Das ist ein **Stopp, keine Beendigung oder
  Löschung**: Speicher und Volumes können weiter Kosten verursachen. Ohne
  `COST_GUARD_HOURS` wird kein automatischer Stopp geplant.
- `stop` prüft ID, Name, Volume und Status erneut und entfernt ausschließlich
  den Pod. Das Network Volume bleibt erhalten. Die Desktop-App verlangt
  zusätzlich die Eingabe des angezeigten Pod-Namens.
- Abbrechen beendet nur den lokalen Ablauf; Cloud-Ressourcen und Prozesse auf
  dem Pod können weiterlaufen. Es gibt keine automatische Löschung bei
  Abbruch, Fehler, Wechsel oder Migration.

## `rp`

`rp` speichert Konto-Metadaten lokal; API-Keys liegen im
Betriebssystem-Schlüsselbund. Es schreibt nie `~/.runpod/config.toml`, liest
keine beliebigen Konfigurationsdateien und gibt keine API-Keys aus. Konten
werden ausschließlich über explizite gespeicherte Konto-IDs verwendet.

```bash
printf '%s' "$RUNPOD_API_KEY" | ./target/release/rp accounts add --name Arbeit --key-stdin
./target/release/rp accounts list
./target/release/rp pods list --account ACCOUNT_ID
./target/release/rp volumes list --account ACCOUNT_ID
./target/release/rp pod status --account ACCOUNT_ID --pod-id POD_ID
./target/release/rp --json pods list --account ACCOUNT_ID
```

`accounts add` verifiziert die Kontokennung bei Runpod und akzeptiert den
Schlüssel nur über `--key-stdin` aus einer Pipe, nie direkt von einem Terminal.

## Plugin API und Sicherheit

`runpod-plugin-api` erkennt Profil-Metadaten aus `conf/*/config.env` und der
LLM-Wurzel `config.env` (`@root`). Nur ausdrücklich erlaubte Metadatenfelder
werden übernommen; Shell-Code wird nie ausgeführt. Das v1-JSON-Schema steht in
[`plugins/catalog-v1.schema.json`](plugins/catalog-v1.schema.json).

- Live-Anfragen gehen direkt an die Runpod REST API v2.
- Schreibvorgänge werden nach unklarem Ausgang nicht automatisch wiederholt.
- SSH und HTTPS werden nur bei positiv laufendem Container angeboten.
- Migration und Transfer löschen keine Quellressourcen automatisch.
- Die lokale Volume-Disk-Kopie ist experimentell; direkte Migration mit
  gewähltem Rechenzentrum nutzt vorhandene Volumes am selben Standort oder
  unterstützten S3-Transfer zwischen Standorten. Der Quell-Pod und seine
  Volumes bleiben immer erhalten. Details und Kostenhinweise stehen im
  [Cockpit-Handbuch](https://github.com/reglev/runpod-cockpit/blob/main/docs/HANDBUCH.md).
- Geplante Schritte und Grenzen: [Cockpit-Roadmap](https://github.com/reglev/runpod-cockpit/blob/main/ROADMAP.md).

## English

Quick start on Linux, macOS or Windows with SSH access to this private
repository:

```bash
git clone git@github.com:reglev/runpod-rs.git
cd runpod-rs
cargo build --locked --release -p rp
cargo test --locked --workspace
```

Shared Rust libraries and native profile CLIs for Runpod Cockpit, Runpod LLM
and Runpod ComfyUI. Native profile workflows need only an OpenSSH executable on
the host; setup scripts run with Bash inside the remote Linux container. No
local Bash scripts or `runpodctl` are required. Profiles are loaded only from an
explicit `--root` path. If `COST_GUARD_HOURS` is configured, new or resumed pods
receive a server-side `stopAt`; this stops rather than terminates a pod, and
storage continues to cost money. `stop` removes only the confirmed pod and
retains the network volume. Profile CLI language: `describe`, `doctor`,
`profiles list`, `status`, `start`, `stop`, `repair-tunnel`, `switch-engine`;
see the exact commands above and the `rp` examples for read-only resource
queries.

## Español

Inicio rápido en Linux, macOS o Windows con acceso SSH a este repositorio
privado:

```bash
git clone git@github.com:reglev/runpod-rs.git
cd runpod-rs
cargo build --locked --release -p rp
cargo test --locked --workspace
```

Bibliotecas Rust compartidas y CLIs nativas de perfiles para Runpod Cockpit,
Runpod LLM y Runpod ComfyUI. Los flujos nativos de perfiles solo requieren un
ejecutable OpenSSH en el host; los scripts de configuración se ejecutan con
Bash dentro del contenedor Linux remoto. No se necesitan scripts Bash locales
ni `runpodctl`. Los perfiles se cargan únicamente desde una ruta `--root`
explícita. Si `COST_GUARD_HOURS` está configurado, los pods nuevos o reanudados
reciben un `stopAt` del lado del servidor; es una parada, no una terminación, y
el almacenamiento puede seguir generando costes. `stop` elimina solo el pod
confirmado y conserva el volumen de red. Comandos de perfiles: `describe`,
`doctor`, `profiles list`, `status`, `start`, `stop`, `repair-tunnel`,
`switch-engine`; consulta los ejemplos anteriores y los de `rp` para consultas
de solo lectura.
