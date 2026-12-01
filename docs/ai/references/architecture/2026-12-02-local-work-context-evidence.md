# 本地工作上下文：验证记录

日期：2026-12-02。对应[业务设计](2026-12-02-local-work-context-design.md)。

状态：本地 native 验证通过；不作为全部平台支持声明。

## 环境与范围

- Apple silicon Mac，macOS arm64；daemon 使用普通用户运行。
- 基于 main `c7ced2a` 的实现提交 `a48f8955cb321caa1f81bc75fd4e4e0258d48c53`；验证后仅更新随附文档。
- 本次安装 vfkit 0.6.4，用仓库的 e2e harness 构建 Linux guest 和 VM 基础镜像。
- 使用临时用户配置文件和临时兄弟项目目录；未使用真实工具配置或登录状态作为测试数据。

## 执行命令

```sh
ulimit -n 4096
cargo test --locked --workspace
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo xtask e2e --only 'macos-vz/workspace/from=executor-native' --parallel 1 --output json
```

| 检查 | 结果 |
| --- | --- |
| 完整 workspace 测试 | 1,707 passed，0 failed，1 ignored，共 40 个 suite |
| 格式检查 | 通过；rustfmt 对仓库既有 width 设置给出非失败提示 |
| 全 workspace / all-targets Clippy | 通过，`-D warnings` |
| Linux guest | 通过项目 Dockerfile 构建；e2e harness 从本树重新准备 guest |
| 真实 VM e2e | `macos-vz/workspace/from=executor-native`：1 passed，0 failed，0 not covered；37 条检查全部通过 |

唯一 ignored 项为既有的 `image::store::oci::tests::docker_load_accepts_materialized_archive`，默认标记要求手动运行 Docker 验证。本轮未改变该默认忽略策略。

真实 VM 场景同时验证原有显式 workspace 和新增隐式本地上下文：真实 cwd、home 配置读取、配置写回来源、兄弟项目读取与写入，以及 routed 命令读取相同配置。退出与 daemon 清理检查也通过。这里没有用 root daemon 或降低功能要求来通过测试。

## 行为回归

- 隐式 native workspace 的真实 cwd、home 配置视图和路由路径。
- 显式 home path_map、copy-in 与工作目录策略优先。
- workspace 挂载不能绕过 host_fs 的只读策略。
- 派生的目录、home 和副本路径在控制重启后保持。
- 原状态目录建立每 run 副本，原路径别名和本地路由操作访问该副本，结束时合并并保留宿主期间新增的文件。
- 容器 bind 与 tmpfs 不能重复占用 home 或 `/tmp`。
- 系统目录子树不会被隐式 workspace 覆盖；Windows drive 来源继续使用原 actor workspace 命名空间。

这些新增回归均在旧实现或开发中的未修正实现上观察到失败，再修复；完整测试结果以上方最终记录为准。

## 支持边界

真实 actor 证据只覆盖本轮运行的 `macos-vz` + native 场景。Linux container 宿主挂载路径有配置/控制面测试与 Linux guest 构建证据，本轮没有在 Linux 宿主执行该 driver 的 e2e。

客户端/远端 executor 的原目录状态 sync，以及受限投射策略下的自动原目录 sync，仍使用既有 managed Feature store。代码保留了 deferral 标记；本轮验证不能被解释为这些来源已经接续了原有本地记忆。
