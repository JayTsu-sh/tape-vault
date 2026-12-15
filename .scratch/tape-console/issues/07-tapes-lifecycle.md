# 07: 磁带库存视图与全生命周期操作

**What to build:** 交付磁带管理页完整体验。运维人员可在当前**物理带库**下查看全部**磁带**或按**存储池**、**逻辑带库**、状态筛选与条码搜索，支持十进制（TB/GB）与二进制（TiB/GiB）容量单位切换，并在右侧详情抽屉查看槽位、池归属、上下线/黑名单属性、容量明细与策略。页面严格区分未分池与已分池介质的接口层级，提供完整的磁带生命周期操作：Move（`homeslot`/`ieslot`）、Assign（格式化需高危确认）、Unassign、Import、Online、Offline（固定 `patch.online=false`）、Set（黑名单/离线属性）、Validate 与 Reclaim（强高危二次确认门禁），所有写操作均接入活跃任务轮询与未知结果原 ID 恢复。

**Blocked by:** 02: 管理任务账本、活跃任务轮询与待核对意图恢复

**Status:** ready-for-agent

- [ ] 磁带列表支持按**存储池**、**逻辑带库**、状态筛选与条码搜索，支持十进制与二进制容量单位实时切换，并在右侧详情抽屉展示完整磁带信息与策略。
- [ ] 严格按介质是否已分池选择对应层级接口：未分池介质调用带库级 Move / Assign 入口，已分池介质调用池级 Move / Assign / Unassign / Import / Online / Offline / Set / Validate / Reclaim 入口。
- [ ] Move 操作支持选择目标位置（`homeslot` / `ieslot`）；Offline 固定提交 `patch.online=false`；Set 支持更新黑名单与离线属性；Import / Online / Validate / Unassign 均按规范 JSON 提交并追踪异步任务。
- [ ] Assign 启用格式化与 Reclaim 回收前强制弹出高危二次确认门禁，清晰展示目标条码、所属存储池及不可逆影响，未确认前无法发出写请求。
- [ ] 所有磁带生命周期写操作在接纳（`202`）后自动加入顶栏活跃任务轮询，超时或断网时保存为**待核对意图**，刷新后沿用原操作 UUID 查询或幂等重试。
- [ ] 纯软件自动化测试覆盖未分池/已分池路由分派、高危确认阻断与放行、规范 JSON 序列化及报错透传。
