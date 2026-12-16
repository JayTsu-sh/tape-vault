# CLAUDE.md

本仓库统一使用 [AGENTS.md](AGENTS.md) 作为 Agent 工作约束与任务路由。Claude Code 应读取该文件并遵守同一合同，不维护第二套工程规则。

- 涉及 SCSI/SG_IO、LTFS 或设备错误处理：按任务读取 [低层参考](docs/reference/scsi-ltfs.md) 对应章节。
- 继续任务、询问进展、部署或现场操作：从目标工作树的 [最新交接](.scratch/ltfs-ha/handoff-to-codex.md) 核实当前状态；旧日期不代表现役部署。
- Issue 及分流技能：[issue tracker](docs/agents/issue-tracker.md)、[triage labels](docs/agents/triage-labels.md)、[domain docs](docs/agents/domain.md)。
