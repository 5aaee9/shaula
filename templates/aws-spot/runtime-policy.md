# GitHub runners on EC2 Spot

Each generation owns one launch template per architecture and one instant
Fleet. Request one Spot unit using price-capacity-optimized across the entire
instance-type and subnet product, never on-demand capacity or a replacement.
AWS chooses a low-priced pool among those with strong capacity. Each profile
binds one memory tier and x64, arm64 or any; any compares the pools of both
architectures in the same request. Its subnets must share a VPC with the
security groups and allow public IPv4 egress. Only RunsOn Ubuntu 26 full images from
135269210855 are eligible. Encrypted gp3 storage is deleted on termination.

Use only for trusted jobs: the preinstalled runner has passwordless sudo and
Docker access. Rolaunch executes raw Bash; Shaula owns the one-shot service
and JIT handoff. The launch template, EC2 user-data, Terraform plans, state
and logs are credential-grade. IMDSv2 with hop limit one is not job isolation.
Do not grant workflows an instance profile or put credentials in the hook.

The publisher needs regional EC2 image/instance and launch template/Fleet
reads, CreateLaunchTemplate, CreateFleet, RunInstances, launch-time tagging,
DeleteFleets and DeleteLaunchTemplate plus tag:GetResources for failed-create
discovery. Restrict writes by resource, owner, network, and generation tags.
The instant Fleet owns termination; DeleteFleets returns before EC2 finishes
shutting down. Verify final instance state separately when auditing cleanup.

Every instance terminates itself: the guest powers off when the runner service
ends, and at the latest aws_max_instance_minutes after boot. This bounds the
cost of an instance whose Create was interrupted before Terraform recorded the
Fleet; cleanup also finds and terminates such an instance by its tags. A guest
that never runs its user-data, or a job that uses sudo to stop the timer, is
not covered; audit instances tagged shaula.managed for those.
