# 多实例资源形状与混合架构 Spot

**规则：** `managed_resource_shape` 的每个角色对应一种 Terraform 类型，同类型的多个实例用一个角色加 `exact_count` 表达。`shaula_result.resources` 为每个实例返回一条，总数等于各角色 `exact_count` 之和，上限 8。

清单在发布时拒绝重复的 `terraform_type`：创建计划和 state 都按类型计数，两个同类型角色无法同时满足。数量是固定的，不支持随绑定变化的形状。

## 混合架构为什么需要两份启动模板

一个 instant EC2 Fleet 可以在同一请求里比较 x64 和 arm64 的 Spot 池，但两种架构需要不同的 AMI。锁定的 hashicorp/aws 6.75.0 不在 `aws_ec2_fleet` 的 `override` 中暴露 `image_id`，因此 `templates/aws-spot` 为每种架构各建一份启动模板，由一个 Fleet 引用。

两份启动模板始终都会创建，`architecture` 绑定（`x64`、`arm64`、`any`）只决定 Fleet 引用哪几份。形状因此保持固定，一份制品覆盖三种取值；未引用的启动模板不产生费用。

## EC2 Fleet 的约束

- **`min_target_capacity` 必须配合 `single_instance_type = true`。** provider 在未设置时也会发送 `MinTargetCapacity=0`，AWS 对多机型、多可用区的 Fleet 一律拒绝这个字段。目标只有一台，限定单一机型不会减少候选池，对混合架构同样成立。
- **永远不导入 Fleet。** 导入会丢失 `terminate_instances`，之后的删除请求带 `TerminateInstances=false`，instant Fleet 不接受。已处于 `failed` 的 Fleet 即使删除请求成功，状态也不会变化，Generation 会一直占用名额。没有实例的 Fleet 只是一条无费用的记录。

## 漏记的实例如何终止

Create 在 AWS 启动实例之后、Terraform 写入 state 之前中断时，没有任何 state 能删除这台机器。两层机制互相独立：

- **实例自行终止。** user-data 在 runner 服务结束时关机，最迟在开机 `aws_max_instance_minutes` 分钟后关机；启动模板把关机行为设为 `terminate`。这一层不依赖 Shaula 在线。时限必须大于 `runner.max_lifetime_secs`，否则会中断正常任务。
- **清理时认领实例。** `reconcile.adopt` 为角色声明一种替身类型，`shaula_discover` 可以返回该类型的地址，Destroy 也允许删除它。模板用 `shaula_adopt` 变量控制替身资源：默认 `false`，Create 和 Destroy 中都不存在；Shaula 只在导入时设为 `true`，因为 Terraform 拒绝导入没有配置的地址。

user-data 没有执行，或者任务用 sudo 停掉定时器，都会让第一层失效；审计时按 `shaula.managed` 标签查找超龄实例。
