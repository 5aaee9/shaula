# Each generation owns one immutable launch template per architecture and one
# instant EC2 Fleet.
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
  region     = var.shaula.bindings.aws_region
  access_key = var.shaula.bindings.aws_access_key_id
  secret_key = var.shaula.bindings.aws_secret_access_key
  # Synthetic bindings must still produce a valid plan for validation and
  # admission review; credential checks belong to the real apply, not plan.
  skip_credentials_validation = true
  skip_requesting_account_id  = true
}

locals {
  architectures = toset(["x64", "arm64"])
  tags = {
    Name                = var.shaula.generation.generation_name
    "shaula.managed"    = "true"
    "shaula.fleet"      = var.shaula.generation.fleet_key
    "shaula.generation" = var.shaula.generation.id
  }
  user_data = templatefile("${path.module}/user-data.tftpl", {
    pre_start     = var.shaula.bindings.aws_cloud_init_cmd
    launch_script = var.shaula.vm_bootstrap.launch_script
    max_minutes   = var.shaula.bindings.aws_max_instance_minutes
  })
}

data "aws_ami" "ubuntu" {
  for_each    = local.architectures
  owners      = ["135269210855"]
  most_recent = true

  filter {
    name   = "name"
    values = ["runs-on-v2.2-ubuntu26-full-${each.key}-*"]
  }
  filter {
    name   = "architecture"
    values = [each.key == "arm64" ? "arm64" : "x86_64"]
  }
  filter {
    name   = "virtualization-type"
    values = ["hvm"]
  }
  filter {
    name   = "root-device-type"
    values = ["ebs"]
  }
  filter {
    name   = "state"
    values = ["available"]
  }
}

# An AMI fits one architecture and the provider has no per-override image, so
# each architecture needs its own template. Both always exist: the manifest
# declares a fixed shape, and an unused template costs nothing.
resource "aws_launch_template" "runner" {
  for_each  = local.architectures
  name      = "${var.shaula.generation.generation_name}-${each.key}"
  image_id  = data.aws_ami.ubuntu[each.key].id
  user_data = base64encode(local.user_data)
  tags      = merge(local.tags, { "shaula.architecture" = each.key })

  # The guest powers itself off (user-data.tftpl). Terminate, because a stopped
  # instance keeps billing its volume.
  instance_initiated_shutdown_behavior = "terminate"

  network_interfaces {
    device_index                = 0
    associate_public_ip_address = true
    security_groups             = var.shaula.bindings.aws_security_group_ids
  }

  metadata_options {
    http_endpoint               = "enabled"
    http_tokens                 = "required"
    http_put_response_hop_limit = 1
    instance_metadata_tags      = "disabled"
  }

  block_device_mappings {
    device_name = data.aws_ami.ubuntu[each.key].root_device_name
    ebs {
      volume_type           = "gp3"
      volume_size           = var.shaula.bindings.aws_root_volume_gb
      iops                  = 3000
      throughput            = 250
      encrypted             = true
      delete_on_termination = true
    }
  }

  tag_specifications {
    resource_type = "instance"
    tags          = local.tags
  }
}

locals {
  instance_ids = flatten(aws_ec2_fleet.runner.fleet_instance_set[*].instance_ids)
}

output "shaula_result" {
  value = {
    contract_version = 1
    generation_id    = var.shaula.generation.id
    bindings_digest  = var.shaula.bindings_digest
    resources = concat(
      [for template in aws_launch_template.runner : { role = "launch", id = template.id }],
      # An instant Fleet can report "fulfilled" even with zero instances.
      # Shaula requires a nonempty ID, and one() rejects more than one result.
      [{ role = "runner", id = one(local.instance_ids), incarnation = aws_ec2_fleet.runner.id }]
    )
  }
  sensitive = true
}

variable "shaula" {
  description = "Fixed Shaula system input envelope; the whole variable is sensitive and the Profile cannot rename or extend it."
  type = object({
    contract_version = number
    generation       = any
    jit_config       = string
    vm_bootstrap     = any
    bindings_digest  = string
    bindings = object({
      architecture             = string
      instance_size            = optional(string, "8g")
      aws_region               = string
      aws_access_key_id        = string
      aws_secret_access_key    = string
      aws_security_group_ids   = list(string)
      aws_subnet_ids           = list(string)
      aws_root_volume_gb       = optional(number, 100)
      aws_max_instance_minutes = optional(number, 150)
      aws_cloud_init_cmd       = optional(string, "")
    })
    parameters = object({})
  })
  sensitive = true
}

variable "shaula_adopt" {
  description = "Set by Shaula only while importing resources of a failed Create."
  type        = bool
  default     = false
}

# Never created. Cleanup imports the instance of a Fleet that Terraform did not
# record here, because an imported instant Fleet cannot be destroyed.
resource "aws_instance" "adopted" {
  count         = var.shaula_adopt ? 1 : 0
  ami           = "adopted"
  instance_type = "adopted"
}
