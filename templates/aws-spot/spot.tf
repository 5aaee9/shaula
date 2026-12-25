locals {
  types_by_size = {
    "4g" = {
      x64   = ["c6a.large", "c6i.large", "c7a.large", "c7i.large"]
      arm64 = ["c6g.large", "c7g.large", "c8g.large"]
    }
    "8g" = {
      x64   = ["m6a.large", "m6i.large", "m7a.large", "m7i.large", "c6a.xlarge", "c6i.xlarge", "c7a.xlarge", "c7i.xlarge"]
      arm64 = ["m6g.large", "m7g.large", "m8g.large", "c6g.xlarge", "c7g.xlarge", "c8g.xlarge"]
    }
    "16g" = {
      x64   = ["m6a.xlarge", "m6i.xlarge", "m7a.xlarge", "m7i.xlarge", "c6a.2xlarge", "c6i.2xlarge", "c7a.2xlarge", "c7i.2xlarge"]
      arm64 = ["m6g.xlarge", "m7g.xlarge", "m8g.xlarge", "c6g.2xlarge", "c7g.2xlarge", "c8g.2xlarge"]
    }
    "32g" = {
      x64   = ["m6a.2xlarge", "m6i.2xlarge", "m7a.2xlarge", "m7i.2xlarge"]
      arm64 = ["m6g.2xlarge", "m7g.2xlarge", "m8g.2xlarge"]
    }
  }
  eligible_architectures = nonsensitive(
    var.shaula.bindings.architecture == "any" ? local.architectures : toset([var.shaula.bindings.architecture])
  )
}

resource "aws_ec2_fleet" "runner" {
  type                = "instant"
  terminate_instances = true
  tags                = local.tags

  target_capacity_specification {
    total_target_capacity        = 1
    default_target_capacity_type = "spot"
  }

  # EC2 rejects any MinTargetCapacity, including the 0 the provider sends when
  # it is unset, unless the Fleet is single-type or single-AZ. One instance is
  # always a single type, so every override stays eligible.
  spot_options {
    allocation_strategy            = "price-capacity-optimized"
    instance_interruption_behavior = "terminate"
    min_target_capacity            = 1
    single_instance_type           = true
  }

  # "any" compares x64 and arm64 pools in one request; AWS launches from one.
  dynamic "launch_template_config" {
    for_each = local.eligible_architectures
    iterator = architecture
    content {
      launch_template_specification {
        launch_template_id = aws_launch_template.runner[architecture.key].id
        version            = tostring(aws_launch_template.runner[architecture.key].latest_version)
      }

      dynamic "override" {
        for_each = setproduct(
          local.types_by_size[var.shaula.bindings.instance_size][architecture.key],
          var.shaula.bindings.aws_subnet_ids,
        )
        content {
          instance_type = override.value[0]
          subnet_id     = override.value[1]
        }
      }
    }
  }
}
