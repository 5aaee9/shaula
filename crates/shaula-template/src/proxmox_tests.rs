//! Exercise bundled VM material through the same manifest/variable admission as publication.

use std::path::PathBuf;

use sha2::{Digest, Sha256};
use shaula_core::template::{TemplatePlatform, PROXMOX_VM_IMAGE_CONTRACT};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn source() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../templates/proxmox")
}

#[test]
fn bundled_proxmox_manifest_admits_operator_image_and_two_owned_resources() -> TestResult {
    let root = source();
    crate::manifest::verify_artifact_shape(&root)?;
    let manifest =
        crate::manifest::parse_manifest(&std::fs::read_to_string(root.join("profile.yaml"))?)?;
    manifest.validate_new_container_profile()?;
    assert_eq!(manifest.platform(), TemplatePlatform::Proxmox);
    assert_eq!(
        manifest.vm_image_contract.as_deref(),
        Some(PROXMOX_VM_IMAGE_CONTRACT)
    );
    assert!(manifest.runner_image_digests.is_empty());
    let roles: Vec<_> = manifest
        .managed_resource_shape
        .iter()
        .map(|role| {
            (
                role.role.as_str(),
                role.terraform_type.as_str(),
                role.exact_count,
            )
        })
        .collect();
    assert_eq!(
        roles,
        vec![
            ("bootstrap", "proxmox_nocloud_iso", 1),
            ("runner", "proxmox_qemu_vm", 1)
        ]
    );
    let policy = std::fs::read(root.join("runtime-policy.md"))?;
    assert_eq!(
        manifest.runtime_policy_digest,
        format!("sha256:{}", hex::encode(Sha256::digest(policy)))
    );
    Ok(())
}

#[test]
fn bundled_proxmox_inputs_discover_fleet_hardware_options_and_binding_defaults() -> TestResult {
    let variables = crate::variables::discover_variables(&source(), "artifact")?;
    assert!(variables.available);
    assert_eq!(variables.parameters.len(), 2);
    for (key, expected, options) in [
        ("cpu_cores", "2", ["1", "2", "4", "8"].as_slice()),
        (
            "memory_mb",
            "4096",
            ["2048", "4096", "8192", "16384"].as_slice(),
        ),
    ] {
        let field = variables
            .parameters
            .iter()
            .find(|field| field.key == key)
            .ok_or("parameter missing")?;
        assert_eq!(field.default_value_json.as_deref(), Some(expected), "{key}");
        assert_eq!(
            field
                .options
                .iter()
                .map(|option| option.value_json.as_str())
                .collect::<Vec<_>>(),
            options,
            "{key} options"
        );
    }
    assert_eq!(variables.bindings.len(), 9);
    for (key, expected) in [
        ("proxmox_insecure", "true"),
        ("proxmox_template_name", "\"GitHub-Runner\""),
        ("proxmox_vmid_begin", "100"),
        ("proxmox_iso_storage", "\"local\""),
        ("proxmox_full_clone", "false"),
        ("proxmox_cloud_init_cmd", "\"\""),
    ] {
        let field = variables
            .bindings
            .iter()
            .find(|field| field.key == key)
            .ok_or("binding missing")?;
        assert_eq!(field.default_value_json.as_deref(), Some(expected), "{key}");
        assert!(!field.sensitive, "{key}");
    }
    let token = variables
        .bindings
        .iter()
        .find(|field| field.key == "proxmox_token")
        .ok_or("token missing")?;
    assert!(token.required && token.sensitive);
    assert!(token.default_value_json.is_none());
    let host = variables
        .bindings
        .iter()
        .find(|field| field.key == "proxmox_host")
        .ok_or("host missing")?;
    assert!(host.required);
    assert!(host.default_value_json.is_none());
    Ok(())
}

#[test]
fn real_proxmox_saved_plans_pass_the_runtime_admission_boundary() -> TestResult {
    use shaula_core::plan::{admit_create_plan, admit_destroy_plan_json, parse_plan};

    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proxmox");
    let manifest =
        crate::manifest::parse_manifest(&std::fs::read_to_string(source().join("profile.yaml"))?)?;
    let create = serde_json::from_str(&std::fs::read_to_string(fixtures.join("create.json"))?)?;
    let destroy = serde_json::from_str(&std::fs::read_to_string(fixtures.join("destroy.json"))?)?;
    let create = parse_plan(&create)?;
    admit_create_plan(&create, true, &manifest.managed_resource_shape)?;
    let owned = create
        .instances
        .iter()
        .filter(|resource| resource.mode == "managed")
        .map(|resource| resource.address.clone())
        .collect::<Vec<_>>();
    assert_eq!(owned.len(), 2);
    admit_destroy_plan_json(&destroy, &owned, &manifest.managed_resource_shape)?;

    // Terraform skips the owned ISO's precondition on Destroy. It must remain
    // unacceptable as a Create plan, rather than weakening general check policy.
    assert!(parse_plan(&destroy).is_err());
    Ok(())
}

// molecule, 2026-10-16: after a VMID was reused, a stale Generation's
// refresh adopted another Generation's VM and Destroy deleted it. Both plans
// come from the real provider (templates/proxmox/tests/conformance.py); only
// the refreshed VM name differs.
#[test]
fn real_proxmox_destroy_of_a_reused_vmid_is_refused_by_identity() -> TestResult {
    use shaula_core::plan::admit_destroy_identity;

    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proxmox");
    let read = |name: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        Ok(serde_json::from_str(&std::fs::read_to_string(
            fixtures.join(name),
        )?)?)
    };
    // The raw `state pull` document after the harness's Create apply: only
    // the managed VM records a name (the data source's is not a target).
    let state = crate::engine::engine_state::parse_raw_state_v4(&read("state-pull.json")?)?;
    let names = state.names;
    assert_eq!(
        names,
        [(
            "proxmox_qemu_vm.runner".to_string(),
            "shaula-test-generation".to_string()
        )]
    );
    admit_destroy_identity(&read("destroy.json")?, &names)?;
    assert!(admit_destroy_identity(&read("destroy-reused-0.5.1.json")?, &names).is_err());
    Ok(())
}

// The VM vanished before Destroy (or, from provider 0.7.1, its VMID was
// reused): the real refresh-enabled plan omits it, and its refreshed
// prior_state proves it gone, so the Destroy completes with the ISO alone.
// The same omission while refresh still holds the VM would orphan it.
#[test]
fn real_proxmox_destroy_of_a_vanished_vm_is_admitted() -> TestResult {
    use shaula_core::plan::admit_destroy_plan_json;

    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/proxmox");
    let read = |name: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        Ok(serde_json::from_str(&std::fs::read_to_string(
            fixtures.join(name),
        )?)?)
    };
    let manifest =
        crate::manifest::parse_manifest(&std::fs::read_to_string(source().join("profile.yaml"))?)?;
    let owned = [
        "proxmox_nocloud_iso.bootstrap".to_string(),
        "proxmox_qemu_vm.runner".to_string(),
    ];
    // From provider 0.7.1 a reused VMID is dropped exactly like a vanished VM.
    admit_destroy_plan_json(
        &read("destroy-reused.json")?,
        &owned,
        &manifest.managed_resource_shape,
    )?;
    let vanished = read("destroy-vanished.json")?;
    admit_destroy_plan_json(&vanished, &owned, &manifest.managed_resource_shape)?;

    let held = read("destroy.json")?["prior_state"].clone();
    let mut orphaning = vanished.clone();
    orphaning["prior_state"] = held;
    assert!(admit_destroy_plan_json(&orphaning, &owned, &manifest.managed_resource_shape).is_err());

    // molecule, 2026-12-01: when BOTH the VM and the NoCloud ISO vanished
    // before Destroy, refresh drops both from prior_state and emits an empty
    // resource_changes array while Terraform 1.9.8 still leaves the owned ISO's
    // precondition check `unknown`.
    let mut all_vanished = vanished;
    all_vanished["resource_changes"] = serde_json::json!([]);
    all_vanished["prior_state"]["values"]["root_module"]["resources"] = serde_json::json!([{
        "address": "data.proxmox_qemu_vms.template",
        "mode": "data",
        "type": "proxmox_qemu_vms",
        "name": "template",
        "provider_name": "registry.terraform.io/indexyz/proxmox",
        "schema_version": 0
    }]);
    admit_destroy_plan_json(&all_vanished, &owned, &manifest.managed_resource_shape)?;
    admit_destroy_plan_json(
        &all_vanished,
        &["proxmox_nocloud_iso.bootstrap".to_string()],
        &manifest.managed_resource_shape,
    )?;

    // Without refresh dropping the ISO, or with any forged check identity, the
    // `unknown` check must remain closed.
    assert!(shaula_core::plan::parse_plan(&all_vanished).is_err());
    assert!(admit_destroy_plan_json(&all_vanished, &[], &manifest.managed_resource_shape).is_err());
    for (member, bad) in [
        ("name", serde_json::json!("forged")),
        ("type", serde_json::json!("proxmox_qemu_vm")),
        ("module", serde_json::json!("module.evil")),
        ("to_display", serde_json::json!("proxmox_nocloud_iso.other")),
    ] {
        let mut forged = all_vanished.clone();
        forged["checks"][0]["address"][member] = bad;
        assert!(
            admit_destroy_plan_json(&forged, &owned, &manifest.managed_resource_shape).is_err(),
            "forged {member} must be rejected"
        );
    }
    Ok(())
}
