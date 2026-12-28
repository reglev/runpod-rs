#!/usr/bin/env bash
# Activates the versioned Git hooks from .githooks/ (idempotent).
set -euo pipefail

ROOT="$(git rev-parse --show-toplevel)"
cd "$ROOT"

chmod +x .githooks/pre-commit .githooks/pre-push
git config --local core.hooksPath .githooks

echo "Git hooks active: core.hooksPath=$(git config --local core.hooksPath)"
echo "pre-commit: secret-like files, gitleaks on the staged changes, cheap format checks."
echo "pre-push:   gitleaks over the pushed commits plus the slow CI checks."
if ! command -v gitleaks >/dev/null 2>&1; then
  echo "gitleaks is missing: https://github.com/gitleaks/gitleaks/releases (required by pre-commit)." >&2
fi
