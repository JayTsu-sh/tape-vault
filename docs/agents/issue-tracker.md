# Issue tracker

规格和任务保存在 `JayTsu-sh/tape-vault` 的 GitHub Issues。写入前使用 `gh repo view --json nameWithOwner` 确认目标。

- 用 `gh issue view` 读取规格或任务，用 `gh issue list` 查找工作。
- 发布规格和任务时使用 `gh issue create --repo JayTsu-sh/tape-vault --title TITLE --body-file FILE`。按 [triage labels](triage-labels.md) 设置标签。
- 拆分现有 Issue 时，把任务设为其子 Issue。依赖使用 GitHub 的 Issue 依赖关系。无法登记依赖时，在任务正文中列出 `Blocked by` 和 Issue 编号。所有依赖关闭后，任务可开始。
- 协调工作时用 `gh issue edit` 调整标签和负责人。按项目流程关闭任务并关联可核验的交付结果。

**PRs as a request surface: no.**
