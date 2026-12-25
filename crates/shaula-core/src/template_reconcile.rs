//! Optional read-only failed-Create reconciliation contract (ARD-0044).

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, CoreResult, ReasonCode};
use crate::template::ManagedResourceRole;

pub const DISCOVER_CONTRACT_VERSION: u32 = 1;
pub const MAX_RECONCILE_SETTLE_DELAY_SECS: u64 = 600;
/// Optional `bool` variable of the main module, default `false`; Shaula sets it
/// only while importing, to give stand-in resources a configuration.
pub const ADOPT_VARIABLE: &str = "shaula_adopt";
const MAX_IMPORT_ID_LEN: usize = 512;

/// Optional manifest declaration enabling read-only remote discovery and
/// targeted import for failed Creates whose bound state is incomplete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestReconcile {
    /// Relative directory inside the same artifact holding the read-only
    /// discovery module (e.g. `reconcile`).
    pub discover_module: String,
    /// Minimum seconds after entering `Destroying` before running `discover`,
    /// covering eventually-consistent provider views such as Proxmox RRD.
    #[serde(default)]
    pub settle_delay_secs: u64,
    /// Stand-in resource types cleanup may import and destroy for a role whose
    /// own type cannot be destroyed after import. Never part of a Create.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub adopt: Vec<AdoptedRole>,
}

/// One stand-in type: the instance an EC2 Fleet launched, for example.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdoptedRole {
    pub role: String,
    pub terraform_type: String,
}

impl ManifestReconcile {
    pub fn validate(&self, shape: &[ManagedResourceRole]) -> CoreResult<()> {
        for (index, adopted) in self.adopt.iter().enumerate() {
            let known_role = shape.iter().any(|r| r.role == adopted.role);
            // Destroy admission matches by type, so a stand-in must stay
            // distinguishable from every declared type.
            let distinct = !shape
                .iter()
                .any(|r| r.terraform_type == adopted.terraform_type)
                && !self.adopt[..index]
                    .iter()
                    .any(|other| other.role == adopted.role);
            if !known_role || !distinct || adopted.terraform_type.is_empty() {
                return Err(CoreError::new(
                    ReasonCode::TemplateInvalid,
                    "reconcile.adopt must name one undeclared terraform_type per declared role",
                ));
            }
        }
        let dir = self.discover_module.trim();
        if dir.is_empty()
            || dir != self.discover_module
            || dir.len() > 128
            || dir.starts_with('/')
            || dir.starts_with('\\')
            || dir.contains('\\')
        {
            return Err(CoreError::new(
                ReasonCode::TemplateInvalid,
                "reconcile.discover_module must be a clean relative path",
            ));
        }
        let segments: Vec<&str> = dir.split('/').collect();
        if segments.is_empty()
            || segments.iter().any(|segment| {
                segment.is_empty()
                    || *segment == "."
                    || *segment == ".."
                    || *segment == ".terraform"
                    || *segment == "schemas"
                    || !segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
        {
            return Err(CoreError::new(
                ReasonCode::TemplateInvalid,
                "reconcile.discover_module contains disallowed path segments",
            ));
        }
        if self.settle_delay_secs > MAX_RECONCILE_SETTLE_DELAY_SECS {
            return Err(CoreError::new(
                ReasonCode::TemplateInvalid,
                format!(
                    "reconcile.settle_delay_secs exceeds {MAX_RECONCILE_SETTLE_DELAY_SECS} seconds"
                ),
            ));
        }
        Ok(())
    }
}

/// Structured output emitted by `output "shaula_discover"` in the read-only
/// discovery module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverOutput {
    pub contract_version: u32,
    pub generation_id: String,
    pub roles: Vec<DiscoverRoleResult>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoverRoleResult {
    pub role: String,
    pub resources: Vec<DiscoveredResource>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveredResource {
    pub address: String,
    #[serde(default)]
    pub import_id: Option<String>,
}

impl DiscoverOutput {
    /// Enforces exact 1-to-1 coverage of `managed_resource_shape`, ownership
    /// binding to `expected_generation_id`, declared resource types, and safe
    /// CLI-inject-free `import_id` values.
    pub fn validate(
        &self,
        expected_generation_id: &str,
        shape: &[ManagedResourceRole],
        adopt: &[AdoptedRole],
    ) -> CoreResult<()> {
        if self.contract_version != DISCOVER_CONTRACT_VERSION {
            return Err(CoreError::new(
                ReasonCode::TemplatePlanFailed,
                "unsupported shaula_discover contract_version",
            ));
        }
        if self.generation_id != expected_generation_id {
            return Err(CoreError::new(
                ReasonCode::TemplatePlanFailed,
                "shaula_discover generation_id mismatch",
            ));
        }
        if self.roles.len() != shape.len() {
            return Err(CoreError::new(
                ReasonCode::TemplatePlanFailed,
                "shaula_discover roles must match managed_resource_shape exactly",
            ));
        }
        let mut seen_roles = Vec::with_capacity(self.roles.len());
        let mut seen_addresses = Vec::new();
        for entry in &self.roles {
            if seen_roles.contains(&entry.role.as_str()) {
                return Err(CoreError::new(
                    ReasonCode::TemplatePlanFailed,
                    "shaula_discover contains duplicate role",
                ));
            }
            seen_roles.push(entry.role.as_str());
            let Some(declared) = shape.iter().find(|r| r.role == entry.role) else {
                return Err(CoreError::new(
                    ReasonCode::TemplatePlanFailed,
                    format!("shaula_discover references undeclared role {}", entry.role),
                ));
            };
            if entry.resources.len() as u64 > declared.exact_count {
                return Err(CoreError::new(
                    ReasonCode::TemplatePlanFailed,
                    format!(
                        "shaula_discover found {} resources for role {}, exceeding exact_count {}",
                        entry.resources.len(),
                        entry.role,
                        declared.exact_count
                    ),
                ));
            }
            let adopted = adopt.iter().find(|a| a.role == entry.role);
            for resource in &entry.resources {
                let terraform_type = adopted
                    .map(|a| a.terraform_type.as_str())
                    .filter(|kind| has_type(&resource.address, kind))
                    .unwrap_or(&declared.terraform_type);
                validate_address(&resource.address, terraform_type)?;
                if seen_addresses.contains(&resource.address.as_str()) {
                    return Err(CoreError::new(
                        ReasonCode::TemplatePlanFailed,
                        "shaula_discover contains duplicate resource address",
                    ));
                }
                seen_addresses.push(resource.address.as_str());
                if let Some(import_id) = &resource.import_id {
                    validate_import_id(import_id)?;
                }
            }
        }
        Ok(())
    }

    pub fn all_resources(&self) -> Vec<&DiscoveredResource> {
        self.roles
            .iter()
            .flat_map(|role| role.resources.iter())
            .collect()
    }
}

fn has_type(address: &str, terraform_type: &str) -> bool {
    address
        .strip_prefix(terraform_type)
        .and_then(|rest| rest.strip_prefix('.'))
        .is_some_and(|name| !name.is_empty())
}

fn validate_address(address: &str, terraform_type: &str) -> CoreResult<()> {
    let valid = has_type(address, terraform_type)
        && address.len() <= 256
        && !address.starts_with('-')
        && !address.chars().any(|c| c.is_control() || c.is_whitespace());
    if !valid {
        return Err(CoreError::new(
            ReasonCode::TemplatePlanFailed,
            "shaula_discover resource address is invalid or does not match declared terraform_type",
        ));
    }
    Ok(())
}

fn validate_import_id(import_id: &str) -> CoreResult<()> {
    if import_id.is_empty()
        || import_id.len() > MAX_IMPORT_ID_LEN
        || import_id.starts_with('-')
        || import_id.chars().any(char::is_control)
    {
        return Err(CoreError::new(
            ReasonCode::TemplatePlanFailed,
            "shaula_discover import_id is invalid",
        ));
    }
    Ok(())
}
