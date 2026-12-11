//! End-to-end verification of `shaula.vm-launch-script/v1` across all four VM
//! templates (`aws`, `proxmox`, `alicloud`, `tencentcloud`), real Terraform
//! template rendering, `rolaunch`-compatible raw shell user-data execution,
//! one-shot idempotency, and repeatable SHA-256 verification artifacts.

#[path = "support/vm_launch_script_harness.rs"]
mod harness;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};
use harness::{
    check_bash_syntax, execute_aws_rolaunch_github_e2e, render_with_terraform, TestResult,
    PRE_START_CMD, SPECIAL_JIT,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use shaula_core::ports::{forgejo::ForgejoBootstrapMaterial, gitlab::GitlabBootstrapMaterial};
use shaula_core::secret::SecretString;
use shaula_core::template::{
    BindingsDigest, ForgejoVmBootstrap, GenerationIdentity, GitlabVmBootstrap, ShaulaInputEnvelope,
    VmBootstrapMaterial, VM_LAUNCH_SCRIPT_CONTRACT,
};

const FORGEJO_TOKEN: &str = "forgejo-vm-secret-canary";
const GITLAB_TOKEN: &str = "glrt-gitlab-vm-secret-canary";

fn repo_templates() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../templates")
}

fn run_e2e_once() -> TestResult<Value> {
    let templates = repo_templates();
    let mut platform_reports = BTreeMap::new();
    for platform in ["aws", "proxmox", "alicloud", "tencentcloud"] {
        let dir = templates.join(platform);
        let manifest_yaml = fs::read_to_string(dir.join("profile.yaml"))?;
        let manifest = shaula_template::manifest::parse_manifest(&manifest_yaml)?;
        assert_eq!(
            manifest.vm_launch_script_contract.as_deref(),
            Some(VM_LAUNCH_SCRIPT_CONTRACT)
        );
        for removed in [
            "bootstrap.tftpl",
            "bootstrap-forgejo.tftpl",
            "bootstrap-gitlab.tftpl",
            "runner-service.tftpl",
            "runner-service-forgejo.tftpl",
            "runner-service-gitlab.tftpl",
            "user-data-forgejo.tftpl",
            "user-data-gitlab.tftpl",
        ] {
            assert!(
                !dir.join(removed).exists(),
                "{platform}/{removed} still exists"
            );
        }
        let vars = shaula_template::variables::discover_variables(&dir, "e2e")?;
        assert!(vars.available, "{platform}: {:?}", vars.reason);
        platform_reports.insert(
            platform.to_owned(),
            json!({
                "vm_launch_script_contract": manifest.vm_launch_script_contract,
                "binding_count": vars.bindings.len(),
            }),
        );
    }

    let gh = VmBootstrapMaterial::for_github(SPECIAL_JIT)?;
    let forgejo_mat = ForgejoBootstrapMaterial::new(
        "https://forgejo.test",
        "uuid-e2e",
        SecretString::new(FORGEJO_TOKEN),
        vec!["linux:host".into()],
    )?;
    let fj = VmBootstrapMaterial::for_forgejo(&forgejo_mat)?;
    let gitlab_mat = GitlabBootstrapMaterial::new(
        "https://gitlab.test",
        7,
        "runner-$(e2e)",
        SecretString::new(GITLAB_TOKEN),
    )?;
    let gl = VmBootstrapMaterial::for_gitlab(&gitlab_mat)?;

    let mut sizes = BTreeMap::new();
    for (backend, mat) in [("github", &gh), ("forgejo", &fj), ("gitlab", &gl)] {
        let script = mat.launch_script();
        assert!(script.starts_with("#!/bin/bash\n"));
        check_bash_syntax(script, backend)?;

        let aws_ud = render_with_terraform(
            &templates.join("aws/user-data.tftpl"),
            &json!({
                "pre_start": PRE_START_CMD,
                "launch_script": script,
                "runner_dir": "/home/runner",
            }),
        )?;
        assert!(aws_ud.starts_with("#!/bin/bash\n"));
        assert!(!aws_ud.contains("#cloud-config"));
        assert!(
            aws_ud.len() < 16384,
            "aws {backend} user_data too large: {}",
            aws_ud.len()
        );
        check_bash_syntax(&aws_ud, &format!("aws-{backend}"))?;

        for cloud in ["alicloud", "tencentcloud"] {
            let ud = render_with_terraform(
                &templates.join(cloud).join("user-data.tftpl"),
                &json!({ "pre_start": "", "launch_script": script }),
            )?;
            assert!(ud.starts_with("#cloud-config\n"));
            let parsed: Value = serde_yaml::from_str(&ud)?;
            assert!(parsed["write_files"].is_array());
            let b64_len = STANDARD.encode(&ud).len();
            assert!(
                b64_len <= 16384,
                "{cloud} {backend} base64 user_data > 16 KiB: {b64_len}"
            );
            sizes.insert(format!("{cloud}_{backend}_b64_bytes"), b64_len);
        }

        let pve_ud = render_with_terraform(
            &templates.join("proxmox/user-data.tftpl"),
            &json!({
                "pre_start": "",
                "post_seed_cleanup": fs::read_to_string(
                    templates.join("proxmox/post-seed-cleanup.tftpl")
                )?,
                "launch_script": script,
            }),
        )?;
        assert!(pve_ud.starts_with("#cloud-config\n"));
        let pve_yaml: Value = serde_yaml::from_str(&pve_ud)?;
        let paths: Vec<&str> = pve_yaml["write_files"]
            .as_array()
            .ok_or("missing write_files")?
            .iter()
            .filter_map(|item| item["path"].as_str())
            .collect();
        assert!(paths.contains(&"/var/lib/shaula/post-seed-cleanup"));
        assert!(paths.contains(&"/etc/udev/rules.d/99-shaula-seed.rules"));
        assert!(paths.contains(&"/var/lib/shaula/launch"));

        sizes.insert(format!("aws_{backend}_raw_bytes"), aws_ud.len());
    }

    let mut env_input = ShaulaInputEnvelope::new(
        GenerationIdentity {
            fleet_key: "f".into(),
            scale_set_id: None,
            id: "g".into(),
            runner_name: "r".into(),
            generation_name: "gen".into(),
        },
        String::new(),
        BindingsDigest("bd".into()),
    );
    env_input.forgejo = Some(forgejo_mat.identity());
    env_input.forgejo_vm = Some(ForgejoVmBootstrap::from_registration(&forgejo_mat));
    env_input.vm_bootstrap = Some(fj);
    assert!(!format!("{env_input:?}").contains(FORGEJO_TOKEN));

    let mut gl_input = ShaulaInputEnvelope::new(
        env_input.generation.clone(),
        String::new(),
        BindingsDigest("bd".into()),
    );
    gl_input.gitlab = Some(gitlab_mat.identity());
    gl_input.gitlab_vm = Some(GitlabVmBootstrap::from_registration(&gitlab_mat));
    gl_input.vm_bootstrap = Some(gl);
    assert!(!format!("{gl_input:?}").contains(GITLAB_TOKEN));

    let aws_gh_ud = render_with_terraform(
        &templates.join("aws/user-data.tftpl"),
        &json!({
            "pre_start": PRE_START_CMD,
            "launch_script": gh.launch_script(),
            "runner_dir": "/home/runner",
        }),
    )?;
    let rolaunch_exec = execute_aws_rolaunch_github_e2e(&aws_gh_ud)?;

    Ok(json!({
        "contract": VM_LAUNCH_SCRIPT_CONTRACT,
        "platforms": platform_reports,
        "rendered_sizes": sizes,
        "aws_rolaunch_execution": rolaunch_exec,
    }))
}

#[test]
fn e2e_vm_launch_script_contract_across_all_vm_templates_and_rolaunch() -> TestResult {
    let first = run_e2e_once()?;
    let second = run_e2e_once()?;
    assert_eq!(
        first, second,
        "E2E report must be deterministic and repeatable"
    );
    let canonical = serde_json::to_string_pretty(&first)?;
    let digest = format!(
        "sha256:{}",
        hex::encode(Sha256::digest(canonical.as_bytes()))
    );
    let artifact = json!({
        "sha256": digest,
        "report": first,
    });
    if let Ok(path) = std::env::var("SHAULA_E2E_ARTIFACT") {
        fs::write(path, serde_json::to_string_pretty(&artifact)?)?;
    }
    Ok(())
}
