#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat <<'EOF'
Usage: bash scripts/sonar-scan.sh [--report-only] [SonarScanner arguments...]

Generate a complete Clippy JSON report, then run SonarScanner from the repo root.
Set SONAR_HOST_URL and SONAR_TOKEN to scan. --report-only needs neither.
Extra arguments are passed to sonar-scanner (for example, -Dsonar.projectKey=key).
EOF
}

report_only=false
case "${1:-}" in
    -h|--help) usage; exit 0 ;;
    --report-only) report_only=true; shift ;;
esac
if [[ "$report_only" == true && $# -ne 0 ]]; then
    usage >&2
    exit 2
fi

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd -- "$repo_root"

if ! command -v python3 >/dev/null 2>&1; then
    echo 'Install Python 3 to normalize Cargo workspace diagnostic paths.' >&2
    exit 127
fi

if [[ "$report_only" == false ]]; then
    : "${SONAR_HOST_URL:?Set SONAR_HOST_URL to your SonarQube URL}"
    : "${SONAR_TOKEN:?Set SONAR_TOKEN to a project analysis token}"
    if ! command -v sonar-scanner >/dev/null 2>&1; then
        echo 'Install SonarScanner CLI and add sonar-scanner to PATH; see docs/sonarqube.md.' >&2
        exit 127
    fi
fi

report_dir=target/sonar
mkdir -p -- "$report_dir"
# Never leave a stale successful report available after a failed build.
rm -f -- "$report_dir/clippy.json"
report_tmp="$(mktemp "$report_dir/clippy.XXXXXX")"
trap 'rm -f -- "$report_tmp"' EXIT

# Keep warnings as warnings so all workspace members can finish and report.
# Compiler errors and denied lints still fail the command and prevent upload.
# Cargo progress goes to stderr; only newline-delimited JSON goes to the file.
cargo clippy --locked --workspace --all-targets --all-features \
    --message-format=json |
    python3 scripts/sonar-clippy-paths.py "$repo_root" > "$report_tmp"
mv -- "$report_tmp" "$report_dir/clippy.json"
printf 'Clippy report: %s/%s/clippy.json\n' "$repo_root" "$report_dir"

if [[ "$report_only" == false ]]; then
    sonar-scanner "$@"
fi
