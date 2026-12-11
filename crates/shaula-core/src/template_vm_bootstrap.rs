//! Opt-in VM launch script contract (`shaula.vm-launch-script/v1`): the
//! control plane renders a self-contained bash launcher snippet and passes it
//! through the protected `shaula` input envelope so each VM template owns only
//! its cloud-init / rolaunch / user-data carrier.

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{CoreError, CoreResult, ProfileManifest, ReasonCode, ShaulaInputEnvelope};
use crate::ports::{forgejo::ForgejoBootstrapMaterial, gitlab::GitlabBootstrapMaterial};
use crate::secret::SecretString;

#[path = "template_vm_bootstrap_scripts.rs"]
mod scripts;

/// Opt-in delivery of the control-plane generated VM launch script snippet.
pub const VM_LAUNCH_SCRIPT_CONTRACT: &str = "shaula.vm-launch-script/v1";

const MAX_LAUNCH_SCRIPT_BYTES: usize = 32 * 1024;

/// Protected VM bootstrap snippet delivered inside `var.shaula.vm_bootstrap`.
/// Debug always redacts the script because it embeds the ephemeral credential.
#[derive(Clone, PartialEq)]
pub struct VmBootstrapMaterial {
    launch_script: SecretString,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    launch_script: String,
}

impl VmBootstrapMaterial {
    pub fn for_github(jit_config: &str) -> CoreResult<Self> {
        Self::new(scripts::render_github(jit_config)?)
    }

    pub fn for_forgejo(material: &ForgejoBootstrapMaterial) -> CoreResult<Self> {
        Self::new(scripts::render_forgejo(material)?)
    }

    pub fn for_gitlab(material: &GitlabBootstrapMaterial) -> CoreResult<Self> {
        Self::new(scripts::render_gitlab(material)?)
    }

    fn new(script: String) -> CoreResult<Self> {
        validate_script(&script)?;
        Ok(Self {
            launch_script: SecretString::new(script),
        })
    }

    /// Returns the rendered bash launcher snippet.
    pub fn launch_script(&self) -> &str {
        self.launch_script.expose()
    }
}

fn validate_script(script: &str) -> CoreResult<()> {
    if script.is_empty()
        || script.len() > MAX_LAUNCH_SCRIPT_BYTES
        || !script.starts_with("#!/bin/bash\n")
        || script.contains('\0')
    {
        return Err(CoreError::new(
            ReasonCode::TemplateInvalid,
            "invalid VM launch script material",
        ));
    }
    Ok(())
}

impl std::fmt::Debug for VmBootstrapMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("VmBootstrapMaterial([REDACTED])")
    }
}

impl Serialize for VmBootstrapMaterial {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Wire {
            launch_script: self.launch_script.expose().to_owned(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for VmBootstrapMaterial {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = Wire::deserialize(deserializer)?;
        Self::new(wire.launch_script).map_err(serde::de::Error::custom)
    }
}

impl ProfileManifest {
    pub(super) fn validate_vm_launch_script(&self) -> CoreResult<()> {
        let Some(contract) = self.vm_launch_script_contract.as_deref() else {
            return Ok(());
        };
        if contract != VM_LAUNCH_SCRIPT_CONTRACT
            || !matches!(
                self.platform.as_str(),
                "proxmox" | "aws" | "tencentcloud" | "alicloud"
            )
            || self.vm_image_contract.is_none()
            || self.container_bootstrap_contract.is_some()
            || self.input_contract_version != 1
        {
            return Err(CoreError::new(
                ReasonCode::TemplateInvalid,
                "unsupported VM launch script contract",
            ));
        }
        Ok(())
    }
}

impl ShaulaInputEnvelope {
    pub(super) fn validate_vm_bootstrap(&self) -> CoreResult<()> {
        if self.vm_bootstrap.is_some() && (self.contract_version != 1 || self.setup_info.is_some())
        {
            return Err(CoreError::new(
                ReasonCode::TemplateInvalid,
                "VM launch script requires input contract v1 without setup_info",
            ));
        }
        Ok(())
    }
}
