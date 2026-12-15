# 0007. 磁带库管理控制台采用独立 Umi + Webpack 静态应用与反向代理部署

磁带库管理控制台位于仓库根目录 `console/`，采用 Umi 4 + Webpack + React + TypeScript + Ant Design 5 构建为独立静态 SPA，生产环境通过 Nginx（`/console/` 托管静态资源，`/api/` 反向代理至 `ltfsd` VIP/节点）部署，开发环境使用 Umi proxy，不修改 `ltfsd` Rust HTTP 服务代码。

## Considered Options

- **React + Vite**：构建更轻快，但与参考控制台（`robinhood-tiering-console`，Umi + Webpack + Ant Design Pro 风格）技术栈不一致，后续复用样式规范或并入统一控制台生态成本更高。
- **内嵌静态资源至 `ltfsd` Axum 服务**：减少一层 Nginx，但会将前端构建产物耦合进 Rust 编译与发布流程，并扩大关键存储守护进程的变更面。
- **独立 BFF 代理层**：可在服务端实现类似 `ltfsctl -e` 的多节点探活切换，但在已有 VIP / Nginx upstream 的部署模型下引入额外有状态/运维组件，首期收益不足。

## Consequences

- `ltfsd` 保持零改动，管理控制台可独立构建、测试与发布。
- 浏览器直连统一反向代理入口，需在前端实现规范 JSON 序列化（键排序）、`x-tapers-catalog-namespace` / `x-tapers-logical-library` 头注入，以及基于 `localStorage` 的待核对意图持久化，以满足后端幂等与未知结果恢复约束。
