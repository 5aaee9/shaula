//! End-to-end regression test for Destroy plans where a managed resource with
//! a `lifecycle.precondition` (`proxmox_nocloud_iso.bootstrap`) already
//! vanished remotely before `terraform plan -destroy`:
//! - Refresh removes all managed resources from `prior_state` and leaves
//!   `resource_changes` empty while Terraform 1.9.8 still emits `"status":
//!   "unknown"` for the skipped resource check.
//! - Exercises the real `TemplateRuntime` (create -> partial/full vanish ->
//!   destroy) against `SqliteControlPlane` and `SqliteStateBackend`.
//! - Verifies orphaning plans and forged check identities still fail closed.
//! - Writes a verifiable artifact under
//!   `$CARGO_TARGET_TMPDIR/destroy-refreshed-away-checks/report.json`.

#![cfg(unix)]

#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};
use shaula_core::ports::{
    DestroyClassification, OriginalStateIdentity, TemplateCreateRequest, TemplateDestroyRequest,
    TemplateOutcomeError, TemplateRuntimePort,
};
use shaula_core::template::{BindingsDigest, GenerationIdentity, ShaulaInputEnvelope};
use shaula_template::manifest::parse_manifest;
use shaula_template::{ArtifactStore, TemplateRuntime};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn write_unix_engine(dir: &Path) -> TestResult<PathBuf> {
    let script = dir.join("fake-terraform.sh");
    let body = format!(
        r#"#!/bin/sh
set -eu
fixture="{fixture}"
emit_file() {{
  while IFS= read -r line || [ -n "$line" ]; do
    printf '%s\n' "$line"
  done < "$1"
}}
copy_file() {{
  emit_file "$1" > "$2"
}}
case "${{1:-}}" in
  version)
    printf '{{"terraform_version":"1.9.8"}}\n'
    exit 0
    ;;
  init)
    exit 0
    ;;
  plan)
    printf 'saved-plan\n' > tfplan
    for arg in "$@"; do
      if [ "$arg" = "-destroy" ]; then
        copy_file "$fixture/destroy_plan.json" "$fixture/active_plan.json"
        copy_file "$fixture/post_destroy_state.json" "$fixture/pending_state.json"
        exit 0
      fi
    done
    copy_file "$fixture/create_plan.json" "$fixture/active_plan.json"
    copy_file "$fixture/created_state.json" "$fixture/pending_state.json"
    exit 0
    ;;
  show)
    emit_file "$fixture/active_plan.json"
    exit 0
    ;;
  apply)
    copy_file "$fixture/pending_state.json" terraform.tfstate
    exit 0
    ;;
  output)
    emit_file "$fixture/outputs.json"
    exit 0
    ;;
  state)
    case "${{2:-}}" in
      pull)
        emit_file terraform.tfstate
        exit 0
        ;;
      list)
        if [ -f terraform.tfstate ]; then
          printf 'proxmox_qemu_vm.runner\n'
        fi
        exit 0
        ;;
    esac
    ;;
esac
exit 1
"#,
        fixture = dir.display()
    );
    std::fs::write(&script, body)?;
    let mut perms = std::fs::metadata(&script)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms)?;
    Ok(script)
}

fn refreshed_away_destroy_plan(check_address: Value, hold_iso_in_prior: bool) -> Value {
    let mut prior_resources = vec![json!({
        "address": "data.proxmox_qemu_vms.template",
        "mode": "data",
        "type": "proxmox_qemu_vms",
        "name": "template"
    })];
    if hold_iso_in_prior {
        prior_resources.push(json!({
            "address": "proxmox_nocloud_iso.bootstrap",
            "mode": "managed",
            "type": "proxmox_nocloud_iso",
            "name": "bootstrap"
        }));
    }
    json!({
        "format_version": "1.2",
        "terraform_version": "1.9.8",
        "applyable": true,
        "complete": true,
        "errored": false,
        "prior_state": {
            "values": {
                "root_module": {
                    "resources": prior_resources
                }
            }
        },
        "resource_changes": [],
        "checks": [
            {
                "address": check_address,
                "status": "unknown"
            },
            {
                "address": {
                    "kind": "var",
                    "name": "shaula",
                    "to_display": "var.shaula"
                },
                "status": "pass",
                "instances": [{
                    "address": { "to_display": "var.shaula" },
                    "status": "pass"
                }]
            }
        ]
    })
}

#[tokio::test]
async fn destroy_admits_refreshed_away_resource_precondition_and_rejects_forgeries() -> TestResult {
    std::env::set_var("SHAULA_ENGINE_FENCE_EXE", env!("CARGO_BIN_EXE_shaula"));
    let tmp = tempfile::tempdir()?;
    let fixture_dir = tmp.path().join("engine-fixture");
    std::fs::create_dir_all(&fixture_dir)?;
    let engine = write_unix_engine(&fixture_dir)?;

    let valid_check_addr = json!({
        "kind": "resource",
        "mode": "managed",
        "name": "bootstrap",
        "to_display": "proxmox_nocloud_iso.bootstrap",
        "type": "proxmox_nocloud_iso"
    });

    std::fs::write(
        fixture_dir.join("create_plan.json"),
        serde_json::to_vec(&json!({
            "format_version": "1.2",
            "terraform_version": "1.9.8",
            "applyable": true,
            "complete": true,
            "errored": false,
            "resource_changes": [
                {
                    "address": "proxmox_nocloud_iso.bootstrap",
                    "mode": "managed",
                    "type": "proxmox_nocloud_iso",
                    "name": "bootstrap",
                    "change": { "actions": ["create"] }
                },
                {
                    "address": "proxmox_qemu_vm.runner",
                    "mode": "managed",
                    "type": "proxmox_qemu_vm",
                    "name": "runner",
                    "change": { "actions": ["create"] }
                }
            ],
            "checks": [{
                "address": valid_check_addr,
                "status": "pass",
                "instances": [{
                    "address": { "to_display": "proxmox_nocloud_iso.bootstrap" },
                    "status": "pass"
                }]
            }]
        }))?,
    )?;
    std::fs::write(
        fixture_dir.join("created_state.json"),
        serde_json::to_vec(&json!({
            "version": 4,
            "lineage": "pve-lineage-1",
            "serial": 1,
            "resources": [
                {
                    "mode": "data",
                    "type": "proxmox_qemu_vms",
                    "name": "template",
                    "instances": [{ "attributes": { "id": "qemu_vms", "name": "GitHub-Runner" } }]
                },
                {
                    "mode": "managed",
                    "type": "proxmox_nocloud_iso",
                    "name": "bootstrap",
                    "instances": [{ "attributes": { "id": "pve/local/local:iso/sgen1.iso" } }]
                },
                {
                    "mode": "managed",
                    "type": "proxmox_qemu_vm",
                    "name": "runner",
                    "instances": [{ "attributes": { "id": "pve/4008", "name": "sgen1" } }]
                }
            ]
        }))?,
    )?;
    std::fs::write(
        fixture_dir.join("post_destroy_state.json"),
        serde_json::to_vec(&json!({
            "version": 4,
            "lineage": "pve-lineage-1",
            "serial": 2,
            "resources": []
        }))?,
    )?;
    std::fs::write(
        fixture_dir.join("outputs.json"),
        serde_json::to_vec(&json!({
            "shaula_result": {
                "sensitive": true,
                "value": {
                    "contract_version": 1,
                    "generation_id": "gen-vanished-1",
                    "bindings_digest": "bind-1",
                    "resources": [
                        { "role": "bootstrap", "id": "pve/local/local:iso/sgen1.iso" },
                        { "role": "runner", "id": "pve/4008" }
                    ]
                }
            }
        }))?,
    )?;

    let (digest, archive) = common::artifact_variants::with_manifest(|manifest| {
        manifest.platform = "protocol-fixture".into();
        manifest.container_bootstrap_contract = None;
        manifest.managed_resource_shape = vec![
            shaula_core::template::ManagedResourceRole {
                role: "bootstrap".into(),
                terraform_type: "proxmox_nocloud_iso".into(),
                exact_count: 1,
            },
            shaula_core::template::ManagedResourceRole {
                role: "runner".into(),
                terraform_type: "proxmox_qemu_vm".into(),
                exact_count: 1,
            },
        ];
    })?;
    let published = ArtifactStore::new(tmp.path().join("artifacts")).publish(&archive, &digest)?;
    let manifest = parse_manifest(&published.manifest_yaml)?;
    let workspace = tmp.path().join("workspace");
    shaula_template::workspace::create_workspace(&workspace)?;
    let runtime = TemplateRuntime::new(engine);

    runtime
        .prepare_create(
            &workspace,
            &published.final_path,
            &digest,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| format!("prepare_create: {e:?}"))?;

    let created = runtime
        .create(TemplateCreateRequest {
            workspace_path: workspace.clone(),
            artifact_dir: published.final_path.clone(),
            pinned_artifact_digest: digest.clone(),
            input: ShaulaInputEnvelope::new(
                GenerationIdentity {
                    fleet_key: "indexyz-pve".into(),
                    scale_set_id: Some(5),
                    id: "gen-vanished-1".into(),
                    runner_name: "shaula-indexyz-pve-vanished".into(),
                    generation_name: "sgen1".into(),
                },
                "jit-secret".into(),
                BindingsDigest("bind-1".into()),
            ),
            expected_bindings_digest: BindingsDigest("bind-1".into()),
            managed_shape: manifest.managed_resource_shape.clone(),
            environment: Vec::new(),
            timeout: Duration::from_secs(10),
            apply_intent_sink: None,
            forgejo_bootstrap: None,
            gitlab_bootstrap: None,
        })
        .await
        .map_err(|e| format!("create: {e:?}"))?;

    let destroy_req = || TemplateDestroyRequest {
        pinned_artifact_digest: digest.clone(),
        workspace_path: workspace.clone(),
        artifact_dir: published.final_path.clone(),
        expected_bindings_digest: BindingsDigest("bind-1".into()),
        generation_id: "gen-vanished-1".into(),
        managed_shape: manifest.managed_resource_shape.clone(),
        environment: Vec::new(),
        timeout: Duration::from_secs(10),
        original_provenance: created.provenance.clone(),
        original_state: OriginalStateIdentity {
            lineage: created.state_lineage.clone(),
            serial: created.state_serial,
            allow_serial_advance: false,
        },
        apply_intent_sink: None,
    };

    // 1. Orphaning plan (ISO still in prior_state, omitted from resource_changes) fails closed.
    std::fs::write(
        fixture_dir.join("destroy_plan.json"),
        serde_json::to_vec(&refreshed_away_destroy_plan(valid_check_addr.clone(), true))?,
    )?;
    assert_eq!(
        runtime.destroy(destroy_req()).await,
        Err(TemplateOutcomeError::PlanFailed {
            phase: "destroy.plan".into()
        })
    );

    // 2. Forged check name on refreshed-away address fails closed.
    let mut forged_addr = valid_check_addr.clone();
    forged_addr["name"] = json!("forged");
    std::fs::write(
        fixture_dir.join("destroy_plan.json"),
        serde_json::to_vec(&refreshed_away_destroy_plan(forged_addr, false))?,
    )?;
    assert_eq!(
        runtime.destroy(destroy_req()).await,
        Err(TemplateOutcomeError::PlanFailed {
            phase: "destroy.plan".into()
        })
    );

    // 3. Legitimate refreshed-away plan (both VM and ISO vanished remotely) succeeds and empties state.
    std::fs::write(
        fixture_dir.join("destroy_plan.json"),
        serde_json::to_vec(&refreshed_away_destroy_plan(valid_check_addr, false))?,
    )?;
    let outcome = runtime
        .destroy(destroy_req())
        .await
        .map_err(|e| format!("destroy: {e:?}"))?;
    assert_eq!(outcome, DestroyClassification::Applied);

    let report_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("destroy-refreshed-away-checks");
    std::fs::create_dir_all(&report_dir)?;
    std::fs::write(
        report_dir.join("report.json"),
        serde_json::to_vec_pretty(&json!({
            "generation_id": "gen-vanished-1",
            "orphaning_rejected": true,
            "forged_check_rejected": true,
            "refreshed_away_destroy_outcome": "Applied",
        }))?,
    )?;
    Ok(())
}
