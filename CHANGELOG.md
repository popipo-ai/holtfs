# Changelog

All notable changes to this project will be documented in this file. See [conventional commits](https://www.conventionalcommits.org/) for commit guidelines.

## [Unreleased]

### Documentation

- Initial design spec: three-layer API, adapter architecture, schema contract layering, phased delivery plan (specs/feat/0001-holtfs-design.md)
- 重校准竞品格局与项目定位：S3 Files / @cloudflare/computer / Vercel Drives 进场后，差异化收敛为三条结构性能力（同事务域、行级多租户、库型形态）；新增定位陈述（排他接管 workspace 命名空间）、硬约束 6（表所有权边界）、业务集成契约（node_id 逻辑引用）、OpCtx 外部事务句柄与三层事务能力、DB 权限最小化
- 首批 ADR：0001 进程内库而非可挂载 FS、0002 直接使用而非同步、0003 表所有权边界（均 Accepted）；0004 shell 层复用策略（Proposed，待 spike）
- Research：survey-agent-workspace-landscape-2026-08（格局重校准与能力矩阵）、spike-external-transaction-handle（GO-with-amendments）
