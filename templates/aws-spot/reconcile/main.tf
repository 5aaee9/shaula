# Read-only failed-Create discovery module (ARD-0044).
terraform {
  required_version = ">= 1.9, < 2.0"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "6.75.0"
    }
  }
}

provider "aws" {
  region                      = var.shaula.bindings.aws_region
  access_key                  = var.shaula.bindings.aws_access_key_id
  secret_key                  = var.shaula.bindings.aws_secret_access_key
  skip_credentials_validation = true
  skip_requesting_account_id  = true
}

data "aws_resourcegroupstaggingapi_resources" "owned" {
  resource_type_filters = ["ec2:launch-template"]
  tag_filter {
    key    = "shaula.generation"
    values = [var.shaula.generation.id]
  }
  tag_filter {
    key    = "shaula.fleet"
    values = [var.shaula.generation.fleet_key]
  }
  tag_filter {
    key    = "shaula.managed"
    values = ["true"]
  }
}

data "aws_instances" "runner" {
  instance_tags = {
    "shaula.generation" = var.shaula.generation.id
  }
  instance_state_names = ["pending", "running", "stopping", "stopped"]
}

locals {
  owned = data.aws_resourcegroupstaggingapi_resources.owned.resource_tag_mapping_list
  templates = [for item in local.owned : {
    address   = "aws_launch_template.runner[\"${item.tags["shaula.architecture"]}\"]"
    import_id = split("/", item.resource_arn)[1]
  } if strcontains(item.resource_arn, ":launch-template/")]
}

output "shaula_discover" {
  value = {
    contract_version = 1
    generation_id    = var.shaula.generation.id
    roles = [
      { role = "launch", resources = local.templates },
      {
        role = "runner"
        # The Fleet itself is never imported: import loses terminate_instances,
        # and EC2 then refuses every destroy of an instant Fleet. Without its
        # instance the Fleet is an inert record.
        resources = [for id in data.aws_instances.runner.ids : {
          address   = "aws_instance.adopted[0]"
          import_id = id
        }]
      }
    ]
  }
  sensitive = true
}

variable "shaula" {
  type      = any
  sensitive = true
}
