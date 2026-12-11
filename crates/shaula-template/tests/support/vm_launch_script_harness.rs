use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub const SPECIAL_JIT: &str = "jit-canary-'\"-$()-`echo nope`-line";
pub const PRE_START_CMD: &str = "printf '%s\\n' '${not_tf} $(echo pre-start-ok)' > \"$PRE_OUT\"";

pub fn render_with_terraform(template: &Path, vars: &Value) -> TestResult<String> {
    let dir = tempfile::tempdir()?;
    let tf = format!(
        "variable \"v\" {{ type = any }}\n\
         output \"rendered\" {{ value = templatefile({:?}, var.v) }}\n",
        template.to_string_lossy()
    );
    fs::write(dir.path().join("main.tf"), tf)?;
    fs::write(
        dir.path().join("terraform.tfvars.json"),
        serde_json::to_vec(&json!({ "v": vars }))?,
    )?;
    for args in [
        &["init", "-backend=false", "-no-color"][..],
        &["apply", "-auto-approve", "-no-color", "-input=false"][..],
    ] {
        let out = Command::new("terraform")
            .args(args)
            .env("CHECKPOINT_DISABLE", "1")
            .env("HOME", dir.path())
            .current_dir(dir.path())
            .output()?;
        if !out.status.success() {
            return Err(format!(
                "terraform {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            )
            .into());
        }
    }
    let out = Command::new("terraform")
        .args(["output", "-raw", "rendered"])
        .env("CHECKPOINT_DISABLE", "1")
        .env("HOME", dir.path())
        .current_dir(dir.path())
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "terraform output failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(out.stdout)?)
}

pub fn check_bash_syntax(script: &str, label: &str) -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("check.sh");
    fs::write(&path, script)?;
    let out = Command::new("bash").arg("-n").arg(&path).output()?;
    if !out.status.success() {
        return Err(format!(
            "bash -n failed for {label}: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(())
}

fn write_exec(path: &Path, body: &str) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

/// Executes rendered AWS `rolaunch`-compatible raw `#!/bin/bash` user-data in an
/// isolated temp root with shimmed `systemctl`/`runuser`/`chown`/`id`.
pub fn execute_aws_rolaunch_github_e2e(rendered_user_data: &str) -> TestResult<Value> {
    let root = tempfile::tempdir()?;
    let p = root.path();
    let bin = p.join("bin");
    let state = p.join("state");
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&state)?;
    fs::create_dir_all(p.join("var/lib/rolaunch"))?;
    fs::set_permissions(
        p.join("var/lib/rolaunch"),
        fs::Permissions::from_mode(0o755),
    )?;

    let real_bash = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v bash"])
            .output()?
            .stdout,
    )?
    .trim()
    .to_owned();

    let preinstalled = p.join("home/runner/bin/Runner.Listener");
    let listener_script = format!(
        "#!{real_bash}\n\
         set -euo pipefail\n\
         printf '%s' \"${{ACTIONS_RUNNER_INPUT_JITCONFIG:-}}\" > {0}/observed-jit\n\
         printf '%s' \"$*\" > {0}/observed-args\n\
         test ! -e {1}/var/lib/shaula/jit-config\n",
        state.display(),
        p.display(),
    );
    write_exec(&preinstalled, &listener_script)?;

    write_exec(
        &bin.join("systemctl"),
        &format!(
            "#!{real_bash}\nprintf '%s\\n' \"$*\" >> {}/systemctl.log\n",
            state.display()
        ),
    )?;
    write_exec(
        &bin.join("runuser"),
        &format!("#!{real_bash}\nwhile [ \"$1\" != \"--\" ]; do shift; done\nshift\nexec \"$@\"\n"),
    )?;
    let real_install = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v install"])
            .output()?
            .stdout,
    )?
    .trim()
    .to_owned();
    write_exec(
        &bin.join("install"),
        &format!(
            "#!{real_bash}\n\
             args=()\n\
             while [ $# -gt 0 ]; do\n\
               case \"$1\" in\n\
                 -o|-g) shift 2 ;;\n\
                 *) args+=(\"$1\"); shift ;;\n\
               esac\n\
             done\n\
             exec {real_install:?} \"${{args[@]}}\"\n"
        ),
    )?;
    write_exec(&bin.join("chown"), &format!("#!{real_bash}\nexit 0\n"))?;
    write_exec(
        &bin.join("id"),
        &format!("#!{real_bash}\nif [ \"$1\" = \"-u\" ]; then echo 1001; fi\nexit 0\n"),
    )?;

    let rewrite = |script: &str| -> String {
        let prefix = p.to_string_lossy();
        let mut s = script.replace("/bin/bash", &real_bash);
        for abs in [
            "/var/lib/shaula",
            "/usr/local/libexec",
            "/etc/systemd/system",
            "/var/lib/cloud",
            "/run/cloud-init",
            "/var/lib/rolaunch",
            "/_work",
            "/home/runner",
        ] {
            s = s.replace(abs, &format!("{prefix}{abs}"));
        }
        s
    };

    let userdata_path = p.join("user-data.sh");
    let rewritten_ud = rewrite(rendered_user_data);
    let ud_lines: Vec<&str> = rewritten_ud.lines().collect();
    let launch_marker = ud_lines
        .iter()
        .position(|line| line.contains("__SHAULA_LAUNCH_EOF__"))
        .ok_or("missing launch heredoc")?;
    let launch_b64 = ud_lines
        .get(launch_marker + 1)
        .ok_or("missing launch b64 line")?;
    let launch_raw = String::from_utf8(STANDARD.decode(launch_b64)?)?;
    let launch_rewritten = rewrite(&launch_raw);
    let mut final_ud = rewritten_ud.replace(launch_b64, &STANDARD.encode(&launch_rewritten));
    if let Some(dir_marker) = ud_lines
        .iter()
        .position(|line| line.contains("__SHAULA_DIR_EOF__"))
    {
        if let Some(dir_b64) = ud_lines.get(dir_marker + 1) {
            let dir_raw = String::from_utf8(STANDARD.decode(dir_b64)?)?;
            let dir_rewritten = rewrite(&dir_raw);
            final_ud = final_ud.replace(dir_b64, &STANDARD.encode(&dir_rewritten));
        }
    }
    write_exec(&userdata_path, &final_ud)?;

    let path_env = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let pre_out = state.join("pre-start.out");
    let out = Command::new("bash")
        .arg(&userdata_path)
        .env("PATH", &path_env)
        .env("PRE_OUT", &pre_out)
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "user-data execution failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }

    let systemctl_log = fs::read_to_string(state.join("systemctl.log"))?;
    assert_eq!(
        systemctl_log.lines().collect::<Vec<_>>(),
        vec!["daemon-reload", "start --no-block shaula-runner.service"]
    );
    let unit = fs::read_to_string(p.join("etc/systemd/system/shaula-runner.service"))?;
    assert!(unit.contains("Restart=no"));
    assert!(unit.contains("ConditionPathExists=!/"));
    assert!(!unit.contains("[Install]"));
    assert!(!unit.contains("WorkingDirectory="));

    let runner_exec = p.join("usr/local/libexec/shaula-runner");
    let out = Command::new("bash")
        .arg(&runner_exec)
        .env("PATH", &path_env)
        .env("PRE_OUT", &pre_out)
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "shaula-runner failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }

    assert_eq!(fs::read_to_string(state.join("observed-jit"))?, SPECIAL_JIT);
    assert_eq!(fs::read_to_string(state.join("observed-args"))?, "run");
    assert_eq!(
        fs::read_to_string(&pre_out)?.trim(),
        "${not_tf} $(echo pre-start-ok)"
    );
    assert!(!p.join("var/lib/shaula/jit-config").exists());
    assert!(!p.join("var/lib/shaula/pre-start").exists());
    let rolaunch_mode = fs::metadata(p.join("var/lib/rolaunch"))?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(rolaunch_mode, 0o700);

    let rerun_ud = Command::new("bash")
        .arg(&userdata_path)
        .env("PATH", &path_env)
        .env("PRE_OUT", &pre_out)
        .output()?;
    assert!(rerun_ud.status.success());
    assert_eq!(
        fs::read_to_string(state.join("systemctl.log"))?
            .lines()
            .count(),
        2
    );

    let rerun_runner = Command::new("bash")
        .arg(&runner_exec)
        .env("PATH", &path_env)
        .output()?;
    assert!(!rerun_runner.status.success());

    Ok(json!({
        "systemctl_calls": 2,
        "jit_preserved_exact": true,
        "jit_deleted_before_exec": true,
        "pre_start_literal_preserved": true,
        "missing_cloud_init_dir_safe": true,
        "rolaunch_dir_mode": format!("{rolaunch_mode:04o}"),
        "preinstalled_runner_reused": true,
        "rerun_userdata_idempotent": true,
        "rerun_runner_fails_closed": true,
    }))
}
