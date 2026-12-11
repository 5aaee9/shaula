//! Self-contained Linux VM launch script snippets rendered by the control plane
//! for templates opting into `shaula.vm-launch-script/v1`.
//!
//! Each generated script is a short, idempotent `#!/bin/bash` launcher that
//! writes handoff files, installs `/usr/local/libexec/shaula-runner` and the
//! one-shot `shaula-runner.service`, and starts it with `--no-block` so both
//! cloud-init (`#cloud-config` / `scripts_user`) and `rolaunch` complete fast.

use base64::{engine::general_purpose::STANDARD, Engine};

use crate::error::{CoreError, CoreResult, ReasonCode};
use crate::gitlab::RUNNER_WAIT_TIMEOUT_SECS;
use crate::ports::{forgejo::ForgejoBootstrapMaterial, gitlab::GitlabBootstrapMaterial};

const GITHUB_RUNNER_BODY: &str = r#"#!/bin/bash
set -euo pipefail
umask 077

# Never enabled at boot; the durable marker fails closed on any restart.
chmod 0700 /var/lib/shaula
mkdir /var/lib/shaula/started

if [ -f /var/lib/shaula/pre-start ]; then
  /bin/bash -euo pipefail /var/lib/shaula/pre-start
  rm -f -- /var/lib/shaula/pre-start
fi

RUNNER_DIR=/opt/actions-runner
if [ -f /var/lib/shaula/runner-dir ]; then
  RUNNER_DIR=$(cat -- /var/lib/shaula/runner-dir)
  rm -f -- /var/lib/shaula/runner-dir
fi
case "$RUNNER_DIR" in
  /*) ;;
  *) echo "SHAULA_RUNNER_DIR must be an absolute path" >&2; exit 1 ;;
esac

id runner >/dev/null 2>&1 || useradd --system --create-home --shell /usr/sbin/nologin runner
test "$(id -u runner)" -ne 0

if [ ! -x "$RUNNER_DIR/bin/Runner.Listener" ]; then
  export DEBIAN_FRONTEND=noninteractive
  if ! command -v curl >/dev/null || ! command -v tar >/dev/null || ! command -v gzip >/dev/null; then
    apt-get update
    apt-get install -y --no-install-recommends ca-certificates curl tar gzip
  fi
  RUNNER_VERSION=2.337.0
  case "$(uname -m)" in
    x86_64)
      RUNNER_ARCH=x64
      RUNNER_SHA256=70920811a4f8ad4328818682bca5c6469c1c942fab52448868071d0063816613
      ;;
    aarch64)
      RUNNER_ARCH=arm64
      RUNNER_SHA256=9b1dc70626422526e3c94767cf024896beb15da5342a3f4819bf2feac13e0393
      ;;
    *) exit 1 ;;
  esac
  RUNNER_URL="https://github.com/actions/runner/releases/download/v${RUNNER_VERSION}/actions-runner-linux-${RUNNER_ARCH}-${RUNNER_VERSION}.tar.gz"
  install -d -m 0755 -o runner -g runner "$RUNNER_DIR"
  package=$(mktemp /var/lib/shaula/runner.XXXXXX.tar.gz)
  curl -fsSL --retry 3 --connect-timeout 15 --max-time 600 -o "$package" "$RUNNER_URL"
  printf '%s  %s\n' "$RUNNER_SHA256" "$package" | sha256sum --check --strict
  tar -xzf "$package" -C "$RUNNER_DIR"
  rm -f -- "$package"
  if [ -x "$RUNNER_DIR/bin/installdependencies.sh" ] && ! "$RUNNER_DIR/bin/Runner.Listener" --version >/dev/null 2>&1; then
    "$RUNNER_DIR/bin/installdependencies.sh"
  fi
  chown -R runner:runner "$RUNNER_DIR"
fi
test -x "$RUNNER_DIR/bin/Runner.Listener"

# The scale-set JIT config pins the ARC container-style absolute workFolder.
install -d -m 0755 -o runner -g runner /_work

for cache_dir in /var/lib/cloud /run/cloud-init /var/lib/rolaunch; do
  [ -e "$cache_dir" ] && chmod 0700 "$cache_dir"
done
if [ -f /var/lib/shaula/post-seed-cleanup ]; then
  /bin/bash -euo pipefail /var/lib/shaula/post-seed-cleanup
  rm -f -- /var/lib/shaula/post-seed-cleanup
fi

ACTIONS_RUNNER_INPUT_JITCONFIG=$(cat -- /var/lib/shaula/jit-config)
test -n "$ACTIONS_RUNNER_INPUT_JITCONFIG"
rm -f -- /var/lib/shaula/jit-config
export ACTIONS_RUNNER_INPUT_JITCONFIG
cd "$RUNNER_DIR"
exec runuser -u runner -- "$RUNNER_DIR/bin/Runner.Listener" run"#;

const GITHUB_UNIT: &str = r#"[Unit]
Description=Shaula ephemeral GitHub Actions Runner
Wants=network-online.target
After=network-online.target cloud-final.service
ConditionPathExists=!/var/lib/shaula/started

[Service]
Type=simple
User=root
Group=root
UMask=0077
ExecStart=/usr/local/libexec/shaula-runner
Restart=no
KillMode=control-group
TimeoutStopSec=120"#;

const FORGEJO_RUNNER_BODY: &str = r#"#!/bin/bash
set -euo pipefail
umask 077

# Claim this seed once, including failed/partial boots. Never restart a Runner.
chmod 0700 /var/lib/shaula
mkdir /var/lib/shaula/started

if [ -f /var/lib/shaula/pre-start ]; then
  /bin/bash -euo pipefail /var/lib/shaula/pre-start
  rm -f -- /var/lib/shaula/pre-start
fi

export DEBIAN_FRONTEND=noninteractive
if ! command -v curl >/dev/null || ! command -v python3 >/dev/null || ! command -v git >/dev/null; then
  apt-get update
  apt-get install -y --no-install-recommends ca-certificates curl python3 git
fi
case "$(uname -m)" in
  x86_64)
    RUNNER_ARCH=amd64
    RUNNER_SHA256=29dae21e93f0eab5cdf3564008d44603c74770b41a4f4f1aceed172c774bc376
    ;;
  aarch64)
    RUNNER_ARCH=arm64
    RUNNER_SHA256=4a18a9a2aad9619e61aca5d81d2c69cc624b26af8605118bfc4729ff994d12d3
    ;;
  *) exit 1 ;;
esac
id runner >/dev/null 2>&1 || useradd --create-home --user-group --shell /bin/bash runner
test "$(id -u runner)" -ne 0
install -d -m 0755 /opt/forgejo-runner
RUNNER_VERSION=13.1.0
if ! printf '%s  %s\n' "$RUNNER_SHA256" /opt/forgejo-runner/forgejo-runner | sha256sum --check --status 2>/dev/null; then
  curl --fail --location --retry 3 --connect-timeout 10 --max-time 300 \
    "https://code.forgejo.org/forgejo/runner/releases/download/v$RUNNER_VERSION/forgejo-runner-$RUNNER_VERSION-linux-$RUNNER_ARCH" \
    --output /opt/forgejo-runner/download
  printf '%s  %s\n' "$RUNNER_SHA256" /opt/forgejo-runner/download | sha256sum --check --status
  install -m 0755 /opt/forgejo-runner/download /opt/forgejo-runner/forgejo-runner
  rm -f -- /opt/forgejo-runner/download
fi
chown root:root /opt/forgejo-runner/forgejo-runner
chmod 0755 /opt/forgejo-runner/forgejo-runner

for cache_dir in /var/lib/cloud /run/cloud-init /var/lib/rolaunch; do
  [ -e "$cache_dir" ] && chmod 0700 "$cache_dir"
done
if [ -f /var/lib/shaula/post-seed-cleanup ]; then
  /bin/bash -euo pipefail /var/lib/shaula/post-seed-cleanup
  rm -f -- /var/lib/shaula/post-seed-cleanup
fi

install -d -o runner -g runner -m 0700 /run/shaula-forgejo /home/runner/forgejo-work
install -o runner -g runner -m 0600 /var/lib/shaula/forgejo-token /run/shaula-forgejo/token
install -o runner -g runner -m 0600 /var/lib/shaula/forgejo-identity /run/shaula-forgejo/identity
rm -f -- /var/lib/shaula/forgejo-token /var/lib/shaula/forgejo-identity
cd /home/runner/forgejo-work

# JSON is data, never shell syntax. The token itself is neither argv nor env.
exec runuser -u runner -- python3 - <<'PY'
import json, os
with open('/run/shaula-forgejo/identity') as stream:
    identity = json.load(stream)
binary = '/opt/forgejo-runner/forgejo-runner'
args = [binary, 'one-job', '--url', identity['instance_url'], '--uuid', identity['uuid'],
        '--token-url', 'file:///run/shaula-forgejo/token']
for label in identity['labels']:
    args.extend(['--label', label])
os.execv(binary, args + ['--wait'])
PY"#;

const FORGEJO_UNIT: &str = r#"[Unit]
Description=Shaula ephemeral Forgejo Actions Runner
Wants=network-online.target
After=network-online.target cloud-final.service
ConditionPathExists=!/var/lib/shaula/started

[Service]
Type=simple
User=root
Group=root
UMask=0077
ExecStart=/usr/local/libexec/shaula-runner
Restart=no
KillMode=control-group
NoNewPrivileges=true
TimeoutStopSec=120"#;

const GITLAB_UNIT: &str = r#"[Unit]
Description=Shaula single-job GitLab Runner
Wants=network-online.target
After=network-online.target cloud-final.service
ConditionPathExists=!/var/lib/shaula/started

[Service]
Type=simple
User=root
Group=root
UMask=0077
ExecStart=/usr/local/libexec/shaula-runner
Restart=no
KillMode=control-group
NoNewPrivileges=true
TimeoutStopSec=120"#;

fn gitlab_runner_body() -> String {
    format!(
        r#"#!/bin/bash
set -euo pipefail
umask 077

# Claim this seed once, including failed/partial boots. Never restart a Runner.
chmod 0700 /var/lib/shaula
mkdir /var/lib/shaula/started

if [ -f /var/lib/shaula/pre-start ]; then
  /bin/bash -euo pipefail /var/lib/shaula/pre-start
  rm -f -- /var/lib/shaula/pre-start
fi

export DEBIAN_FRONTEND=noninteractive
if ! command -v curl >/dev/null || ! command -v git >/dev/null; then
  apt-get update
  apt-get install -y --no-install-recommends ca-certificates curl git
fi
case "$(uname -m)" in
  x86_64)
    RUNNER_ARCH=amd64
    RUNNER_SHA256=5a159b36c5ff54fda9248e00bb0cdfb62c1112ab3741f5282c04a41e94da1306
    ;;
  aarch64)
    RUNNER_ARCH=arm64
    RUNNER_SHA256=9763a63f7bc2319119f80de41d1d414465b5268d072bcd55266020b989e93ee9
    ;;
  *) exit 1 ;;
esac
id runner >/dev/null 2>&1 || useradd --create-home --user-group --shell /bin/bash runner
test "$(id -u runner)" -ne 0
install -d -m 0755 /opt/gitlab-runner
RUNNER_VERSION=19.4.1
if ! printf '%s  %s\n' "$RUNNER_SHA256" /opt/gitlab-runner/gitlab-runner | sha256sum --check --status 2>/dev/null; then
  curl --fail --location --retry 3 --connect-timeout 10 --max-time 300 \
    "https://gitlab-runner-downloads.s3.amazonaws.com/v$RUNNER_VERSION/binaries/gitlab-runner-linux-$RUNNER_ARCH" \
    --output /opt/gitlab-runner/download
  printf '%s  %s\n' "$RUNNER_SHA256" /opt/gitlab-runner/download | sha256sum --check --status
  install -m 0755 /opt/gitlab-runner/download /opt/gitlab-runner/gitlab-runner
  rm -f -- /opt/gitlab-runner/download
fi
chown root:root /opt/gitlab-runner/gitlab-runner
chmod 0755 /opt/gitlab-runner/gitlab-runner

for cache_dir in /var/lib/cloud /run/cloud-init /var/lib/rolaunch; do
  [ -e "$cache_dir" ] && chmod 0700 "$cache_dir"
done
if [ -f /var/lib/shaula/post-seed-cleanup ]; then
  /bin/bash -euo pipefail /var/lib/shaula/post-seed-cleanup
  rm -f -- /var/lib/shaula/post-seed-cleanup
fi

install -d -o runner -g runner -m 0700 /run/shaula-gitlab /home/runner/gitlab-work
install -o runner -g runner -m 0600 /var/lib/shaula/gitlab-config.toml /run/shaula-gitlab/config.toml
runner_name=$(cat -- /var/lib/shaula/gitlab-runner-name)
test -n "$runner_name"
rm -f -- /var/lib/shaula/gitlab-config.toml /var/lib/shaula/gitlab-runner-name
cd /home/runner/gitlab-work

# Shaula already registered this Runner; never register again.
exec runuser -u runner -- /opt/gitlab-runner/gitlab-runner run-single \
  --config /run/shaula-gitlab/config.toml --runner "$runner_name" \
  --max-builds 1 --wait-timeout {RUNNER_WAIT_TIMEOUT_SECS}"#
    )
}

fn write_b64_file(path: &str, payload: &[u8]) -> String {
    let encoded = STANDARD.encode(payload);
    format!(
        "base64 -d <<'__SHAULA_B64_EOF__' > {path}\n{encoded}\n__SHAULA_B64_EOF__\nchmod 0600 {path}\n"
    )
}

fn wrap_launch_script(handoff: &str, runner_body: &str, unit_body: &str) -> String {
    format!(
        "#!/bin/bash\nset -euo pipefail\numask 077\n\n\
         if [ -e /var/lib/shaula/started ]; then\n  exit 0\nfi\n\
         install -d -m 0700 -o root -g root /var/lib/shaula\n\
         install -d -m 0755 -o root -g root /usr/local/libexec /etc/systemd/system\n\
         if [ -n \"${{SHAULA_RUNNER_DIR:-}}\" ]; then\n\
           case \"$SHAULA_RUNNER_DIR\" in\n\
             /*)\n\
               printf '%s\\n' \"$SHAULA_RUNNER_DIR\" > /var/lib/shaula/runner-dir\n\
               chmod 0600 /var/lib/shaula/runner-dir\n\
               ;;\n\
             *)\n\
               echo \"SHAULA_RUNNER_DIR must be an absolute path\" >&2\n\
               exit 1\n\
               ;;\n\
           esac\n\
         fi\n\
         {handoff}\
         cat <<'__SHAULA_RUNNER_EOF__' > /usr/local/libexec/shaula-runner\n\
         {runner_body}\n\
         __SHAULA_RUNNER_EOF__\n\
         chmod 0700 /usr/local/libexec/shaula-runner\n\
         cat <<'__SHAULA_UNIT_EOF__' > /etc/systemd/system/shaula-runner.service\n\
         {unit_body}\n\
         __SHAULA_UNIT_EOF__\n\
         chmod 0644 /etc/systemd/system/shaula-runner.service\n\
         systemctl daemon-reload\n\
         systemctl start --no-block shaula-runner.service\n"
    )
}

pub(super) fn render_github(jit_config: &str) -> CoreResult<String> {
    if jit_config.is_empty() {
        return Err(CoreError::new(
            ReasonCode::TemplateInvalid,
            "GitHub VM launch script requires a non-empty JIT config",
        ));
    }
    let handoff = write_b64_file("/var/lib/shaula/jit-config", jit_config.as_bytes());
    Ok(wrap_launch_script(
        &handoff,
        GITHUB_RUNNER_BODY,
        GITHUB_UNIT,
    ))
}

pub(super) fn render_forgejo(material: &ForgejoBootstrapMaterial) -> CoreResult<String> {
    let identity_json = serde_json::to_vec(&material.identity()).map_err(|e| {
        CoreError::new(
            ReasonCode::Internal,
            format!("serialize Forgejo identity: {e}"),
        )
    })?;
    let mut handoff = write_b64_file("/var/lib/shaula/forgejo-token", material.token().as_bytes());
    handoff.push_str(&write_b64_file(
        "/var/lib/shaula/forgejo-identity",
        &identity_json,
    ));
    Ok(wrap_launch_script(
        &handoff,
        FORGEJO_RUNNER_BODY,
        FORGEJO_UNIT,
    ))
}

pub(super) fn render_gitlab(material: &GitlabBootstrapMaterial) -> CoreResult<String> {
    let config_toml = material.config_toml();
    let runner_name = material.identity().runner_name;
    let mut handoff = write_b64_file("/var/lib/shaula/gitlab-config.toml", config_toml.as_bytes());
    handoff.push_str(&write_b64_file(
        "/var/lib/shaula/gitlab-runner-name",
        runner_name.as_bytes(),
    ));
    let body = gitlab_runner_body();
    Ok(wrap_launch_script(&handoff, &body, GITLAB_UNIT))
}
