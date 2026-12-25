//! Manifest-declared managed resource shape rules (spec 0004 §3), split to
//! keep the host file within 400 lines.

use crate::error::{CoreError, CoreResult, ReasonCode};
use crate::template::{ManagedResourceRole, ProfileManifest, MAX_RESULT_RESOURCES};

impl ProfileManifest {
    /// Types a Destroy may delete: the declared shape plus the stand-ins that
    /// failed-Create reconciliation may have imported.
    pub fn cleanup_shape(&self) -> Vec<ManagedResourceRole> {
        let mut shape = self.managed_resource_shape.clone();
        for adopted in self.reconcile.iter().flat_map(|r| &r.adopt) {
            let count = shape
                .iter()
                .find(|role| role.role == adopted.role)
                .map_or(0, |role| role.exact_count);
            shape.push(ManagedResourceRole {
                role: adopted.role.clone(),
                terraform_type: adopted.terraform_type.clone(),
                exact_count: count,
            });
        }
        shape
    }
}

/// Total managed instances `shape` declares, or `None` beyond
/// [`MAX_RESULT_RESOURCES`].
pub(crate) fn declared_resource_total(shape: &[ManagedResourceRole]) -> Option<usize> {
    shape
        .iter()
        .try_fold(0u64, |total, role| total.checked_add(role.exact_count))
        .and_then(|total| usize::try_from(total).ok())
        .filter(|total| *total <= MAX_RESULT_RESOURCES)
}

pub(crate) fn validate_managed_shape(shape: &[ManagedResourceRole]) -> CoreResult<()> {
    let invalid = |message: &str| Err(CoreError::new(ReasonCode::TemplateInvalid, message));
    if shape.is_empty() {
        return invalid("managed_resource_shape must declare at least one role");
    }
    if shape
        .iter()
        .any(|r| r.role.is_empty() || r.terraform_type.is_empty() || r.exact_count == 0)
    {
        return invalid("invalid managed resource shape entry");
    }
    if declared_resource_total(shape).is_none() {
        return invalid("managed_resource_shape declares too many resources");
    }
    if repeats(shape.iter().map(|r| r.role.as_str())) {
        return invalid("duplicate managed resource roles");
    }
    // Plans and state count instances per Terraform type, so two roles of one
    // type could never both match.
    if repeats(shape.iter().map(|r| r.terraform_type.as_str())) {
        return invalid("managed_resource_shape repeats a terraform_type; use exact_count");
    }
    Ok(())
}

fn repeats<'a>(values: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    values.into_iter().any(|value| !seen.insert(value))
}
