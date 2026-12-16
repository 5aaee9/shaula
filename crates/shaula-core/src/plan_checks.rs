//! Check results need operation context: Terraform 1.9.8 leaves a deleted
//! resource's lifecycle conditions unknown because it does not evaluate them.

use std::collections::HashSet;

use serde_json::Value;

use crate::error::CoreResult;
use crate::template::ManagedResourceRole;

use super::{admit_destroy_plan, err, parse_plan_shape, PlanAdmission};

/// Parses and admits a Destroy plan against the exact remaining bound state.
/// Only after ordinary delete admission may an owned resource's skipped
/// lifecycle condition remain unknown. Create callers retain `parse_plan`'s
/// strict check policy and cannot obtain a lenient intermediate plan.
pub fn admit_destroy_plan_json(
    plan_json: &Value,
    state_addresses: &[String],
    manifest_shape: &[ManagedResourceRole],
) -> CoreResult<()> {
    let plan = parse_plan_shape(plan_json)?;
    admit_destroy_plan(&plan, state_addresses, manifest_shape)?;
    admit_checks(
        plan_json,
        Some(&DestroyCheckContext {
            plan: &plan,
            state_addresses,
            manifest_shape,
        }),
    )
}

pub(super) struct DestroyCheckContext<'a> {
    plan: &'a PlanAdmission,
    state_addresses: &'a [String],
    manifest_shape: &'a [ManagedResourceRole],
}

/// Outcome phase of a Destroy refused by [`admit_destroy_identity`].
pub const DESTROY_IDENTITY_PHASE: &str = "destroy.identity";

/// Destroy identity: a provider may address a resource by a reusable key (a
/// Proxmox VMID), so a refresh can adopt ANOTHER Generation's resource that
/// now holds the same key and plan its deletion (molecule, 2026-10-16). Every
/// planned delete whose bound state recorded a `name` must still carry that
/// exact name after refresh; `names` maps instance address to that name.
///
/// Terraform 1.17.3 omits `resource_changes` entirely when a refresh removes
/// every managed resource, so an absent field means no planned deletes. Plan
/// admission has already required refreshed-away prior-state evidence; a
/// present but non-array field is still rejected.
pub fn admit_destroy_identity(plan_json: &Value, names: &[(String, String)]) -> CoreResult<()> {
    let changes: &[Value] = match plan_json.get("resource_changes") {
        Some(value) => value
            .as_array()
            .map(|changes| changes.as_slice())
            .ok_or_else(|| err("plan resource_changes must be an array"))?,
        None if plan_json.is_object() => &[],
        None => return Err(err("plan resource_changes missing")),
    };
    for (address, expected) in names {
        let refreshed = changes
            .iter()
            .filter(|change| change.get("address").and_then(Value::as_str) == Some(address))
            .map(|change| {
                change
                    .pointer("/change/before/name")
                    .and_then(Value::as_str)
            });
        for name in refreshed {
            if name != Some(expected.as_str()) {
                return Err(err(format!(
                    "destroy plan targets a different resource at {address}: refreshed name differs from the bound state"
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn admit_checks(
    plan_json: &Value,
    destroy: Option<&DestroyCheckContext<'_>>,
) -> CoreResult<()> {
    let Some(checks) = plan_json.get("checks") else {
        return Ok(());
    };
    let checks = checks
        .as_array()
        .ok_or_else(|| err("plan checks must be an array"))?;
    let mut seen = HashSet::new();
    for check in checks {
        if let Some(address) = check.get("address").and_then(|a| a.get("to_display")) {
            let address = address
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| err("plan check address is malformed"))?;
            if !seen.insert(address) {
                return Err(err("plan contains duplicate check addresses"));
            }
        }
        if !empty_or_absent(check, "problems") {
            return Err(err("plan contains check problems"));
        }
        match check.get("status").and_then(Value::as_str) {
            Some("pass") => admit_passed_instances(check)?,
            Some("unknown")
                if destroy.is_some_and(|ctx| {
                    skipped_deleted_resource(
                        check,
                        plan_json,
                        ctx.plan,
                        ctx.state_addresses,
                        ctx.manifest_shape,
                    )
                }) => {}
            _ => return Err(err("plan contains failed, errored or unresolved checks")),
        }
    }
    Ok(())
}

fn empty_or_absent(value: &Value, member: &str) -> bool {
    value
        .get(member)
        .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
}

fn admit_passed_instances(check: &Value) -> CoreResult<()> {
    let Some(instances) = check.get("instances") else {
        return Ok(());
    };
    let instances = instances
        .as_array()
        .ok_or_else(|| err("plan check instances must be an array"))?;
    if instances.iter().any(|instance| {
        instance.get("status").and_then(Value::as_str) != Some("pass")
            || !empty_or_absent(instance, "problems")
    }) {
        return Err(err(
            "plan contains failed, errored or unresolved check instances",
        ));
    }
    Ok(())
}

fn skipped_deleted_resource(
    check: &Value,
    plan_json: &Value,
    plan: &PlanAdmission,
    state_addresses: &[String],
    manifest_shape: &[ManagedResourceRole],
) -> bool {
    // Admit only the observed aggregate with no instance results. Unknown
    // standalone checks, data sources, outputs, or future shapes stay closed.
    if !empty_or_absent(check, "instances") {
        return false;
    }
    let Some(address) = check.get("address") else {
        return false;
    };
    if address.get("kind").and_then(Value::as_str) != Some("resource")
        || address.get("mode").and_then(Value::as_str) != Some("managed")
    {
        return false;
    }
    let Some(display) = address.get("to_display").and_then(Value::as_str) else {
        return false;
    };
    let Some(resource_type) = address
        .get("type")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let Some(name) = address
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return false;
    };
    if let Some(resource) = plan.instances.iter().find(|instance| {
        instance.address == display && instance.mode == "managed" && instance.actions == ["delete"]
    }) {
        if resource_type != resource.resource_type {
            return false;
        }
        // Compare named identity with the actual resource_change as well as its
        // full address; a forged name/type cannot ride on another bound address.
        return plan_json
            .get("resource_changes")
            .and_then(Value::as_array)
            .is_some_and(|changes| {
                changes.iter().any(|change| {
                    change.get("address").and_then(Value::as_str) == Some(display)
                        && change.get("name").and_then(Value::as_str) == Some(name)
                })
            });
    }
    // When refresh proved a bound-state resource already gone, Terraform omits
    // its resource_change and prior_state entry while still leaving its skipped
    // condition `unknown`.
    state_addresses.iter().any(|bound| bound == display)
        && !plan
            .instances
            .iter()
            .any(|instance| instance.address == display)
        && plan
            .prior_state_managed
            .as_ref()
            .is_some_and(|managed| !managed.iter().any(|held| held == display))
        && manifest_shape
            .iter()
            .any(|role| role.terraform_type == resource_type)
        && config_display_matches(address, resource_type, name, display)
}

fn config_display_matches(address: &Value, resource_type: &str, name: &str, display: &str) -> bool {
    match address.get("module") {
        None => display == format!("{resource_type}.{name}"),
        Some(Value::String(module)) if !module.is_empty() => {
            display == format!("{module}.{resource_type}.{name}")
        }
        _ => false,
    }
}
