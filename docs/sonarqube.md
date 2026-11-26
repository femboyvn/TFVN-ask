# Local SonarQube scan

The scan runs on your machine. GitHub Actions does not start it.

`scripts/sonar-scan.sh` needs three things on `PATH`: `python3`, `cargo` with Clippy, and `sonar-scanner`.

## SonarScanner CLI

SonarScanner CLI 8.3.1.16491 for Linux x64 is installed at `~/.local/share/sonar-scanner-cli`. The `sonar-scanner` command is `~/.local/bin/sonar-scanner`, which is already on `PATH` in this environment.

To install that version again:

```bash
version=8.3.1.16491
tmp="$(mktemp -d)"
curl -fsSL "https://binaries.sonarsource.com/Distribution/sonar-scanner-cli/sonar-scanner-cli-${version}-linux-x64.zip" -o "$tmp/scanner.zip"
unzip -q "$tmp/scanner.zip" -d "$tmp"
rm -rf "$HOME/.local/share/sonar-scanner-cli"
mv "$tmp"/sonar-scanner-* "$HOME/.local/share/sonar-scanner-cli"
ln -sfn "$HOME/.local/share/sonar-scanner-cli/bin/sonar-scanner" "$HOME/.local/bin/sonar-scanner"
rm -rf "$tmp"
sonar-scanner --version
```

The scanner provisions its own Java runtime. A separate JDK is not required.

## Run

Put `SONAR_HOST_URL` and `SONAR_TOKEN` in `.env.sonar`. That file is gitignored. Do not commit the token.

```bash
set -a && . ./.env.sonar && set +a
bash scripts/sonar-scan.sh
```

The script writes `target/sonar/clippy.json`, then runs `sonar-scanner` from the repository root. `sonar-project.properties` reads that report. The project key is `TFVN-ask`, which is the project this analysis token can access.

`bash scripts/sonar-scan.sh --report-only` writes the Clippy report and does not upload it. Optional coverage is `coverage/lcov.info`, from `cargo llvm-cov --locked --lcov --output-path coverage/lcov.info`.
