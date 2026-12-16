# 未合并提交审核报告

- 范围：`main` 相对 `origin/main` 未推送的 **32 个 commit**（80 文件，+16364 / −5690）
- 方式：12 个只读代理按主题分层审查，高危项由主会话逐条代码复核
- 基线：`cargo check --workspace --all-targets` 通过，无 error / warning

> **当前状态**（第十六节后）：清单已清空，未推送 **43 个 commit**
> （89 文件，+26706 / −8392），全 workspace `fmt` / `clippy -D warnings` / `test` 全绿
> （2074 passed / 0 failed）。本文件是整个过程的工作记录，前三节表格里的"已修"
> 指向第六至十六节的修复记录；各节末尾的"尚未处理"是**当时**的进度快照，不是现状。

总体判断：TUI/server 边界改造方向正确，但“验证一次就恒定成立”的假设普遍存在 ——
权限、状态与重试只在正常路径上正确，异常路径与远程路径多有漏。

统计：约 50 处问题，高危 15、中危 25、低危 10 余。

---

## 一、高危（第一批：安全 / 沙箱）

| # | 位置 | 问题 | 状态 |
|---|------|------|------|
| H1 | `crates/kkagent-tools/src/builtin/bash.rs:1601` | `run_oneshot_shell` 的 ssh 分支 `kaos.exec(...).await` 无任何超时，`timeout_ms` 被忽略，且回报 `duration_ms: 0, timed_out: false`。远程 `!cmd` 卡住即永久 pending RPC。同文件 `run_via_kaos` 已有 `select!` 三路竞态可复用。 | 已修 |
| H2 | `crates/kkagent/src/main.rs:11424` | `files.complete` 直接 `PathBuf::from(&workspace)`：不 canonicalize、不校验 `is_dir()`、不走 workspace trust / sandbox 判定（对比 `sessions.create:11570`）。任意目录可被枚举；`merge_project_overrides` + `load_persisted_extra_dirs` 还在 async worker 上做阻塞 IO，`session_id` 不校验归属。 | 已修 |
| H3 | `crates/kkagent-tools/src/sandbox.rs:465` | `/add-dir` 的授权目录（`additional_dirs`）从未进入 Bash 沙箱判定，`resolve_workspace_paths` 只看 `extra_write_paths`。`/add-dir /data` 后 `Bash {"cwd":"/data"}` 仍报 "escapes the sandbox writable root"。授权只对 Read/Write 生效。 | 已修 |
| H4 | `crates/kkagent/src/main.rs:6225` | host 侧 subagent launch 闭包从不写 `sub_config.extra_dirs`（`task.rs:163` 传空 Vec），"subagents inherit it (whole subtree)" 对所有根级委派都不成立。 | 已修 |
| H5 | `crates/kkagent/src/remote.rs:1107` | `SESSION_SCOPED_METHODS` 仍列 `session.set_prompt_queue`（handler 已在 2d5129b 删除），新的 `session.prompt_queue` 不在白名单 → `--connect`/SSH 下队列操作全落本地 server，返回 "Session not found"。附带死代码 `kkagent-client/src/facade.rs:530 set_prompt_queue_json`（零调用）。 | 已修 |
| H6 | `crates/kkagent-tui/src/app.rs:3304` | `apply_runtime_status` 被 `if self.remote_connection { return; }` 挡住，但 `--connect`/SSH 也设该标志（`main.rs:1313`）。应按 `remote_workspace.is_some()` 判定 → 否则 `/reload` 降低 `[sandbox] mode` 后底栏徽章永不更新。 | 已修 |
| H7 | `crates/kkagent-tui/src/app.rs:3370` | `apply_rpc_job_ok` 缺 `SessionPreview`/`SessionResume`/`SessionHistory` 分支，仅 `_ => {}`。对失败的 preview/resume/history 按 `r` 重试，RPC 发出但回包被静默丢弃。 | 已修 |
| H8 | `crates/kkagent/src/main.rs:7278` | `absorb_idle_delegated_usage` 一次性且 `if turn_locks.is_busy(...) { return; }`。子代理在回合尾声结束 → 钩子见 busy 返回 → 无人再 drain，委派消耗永久滞留 hub，`/usage` 长期少算。 | 已修 |
| H9 | `crates/kkagent/src/main.rs:7829` | `push_prompt_queue_item` 是 read-modify-write，锁在读写间释放。并发入队双方都读 `[A]`，各写回 `[A, 自己]` → 一条 prompt 静默丢失。另：无条数/字节上限，每次 `PromptQueueUpdated` 全量重发（含 base64 图）。 | 已修 |
| H10 | `crates/kkagent/src/main.rs:12151` | `sessions.discard` 在 `store.delete()` 之后探测 `marker_cleared`，而 `delete` 内部已清 marker → 永远回报 `false`。`sessions.delete` 正确（探测在前），对应测试未断言该字段故未发现。 | 已修 |
| H11 | `crates/kkagent-protocol/src/goal.rs:279` | `GoalVerdict` 严格 serde enum，无 `#[serde(other)]`。wire 路径走 derive `Deserialize`，未知变体报错 → `app.rs:14266` 的 `if let Ok(evt)` 丢掉整个 GoalJudge 事件（含 message/gaps/summary），与 fail-closed 意图相反。 | 已修 |
| H12 | `crates/kkagent-protocol/src/subagent.rs:34` | `from_wire` 把一切未知值折进 `Failed`（终态），而 TUI 字段缺失时传 `"unknown"` → 服务端省略/改名 `status` 就把运行中的 agent 标成 Failed：`finished_at` 被设、8 秒后消失、`needs_attention` 误报红。 | 已修 |
| H13 | `crates/kkagent-tui/src/app.rs:1626` | `input_history: load(&working_dir)` 在 `AppState::new` 执行，而 `set_config_path` 在 `main.rs:1315` 才改 state dir → `--config /other/kk.toml` 载入 `~/.kkagent` 的历史，首次保存又写回新目录。 | 已修 |
| H14 | `crates/kkagent-tui/src/pi/keybindings.rs:455` | `Resolution::Emulate` 发出未归一化的 `parse_chord(default_chord)`。`previous_session` 改到 `alt-[` 后 emulate 出 `Tab+CONTROL\|SHIFT` 命中 `app.rs:5397` 的 Ctrl-Tab 分支（反向）；`plan_toggle` 的 `Tab+SHIFT` 既非 `BackTab` 也非 Tab → 动作静默失效。 | 已修 |
| H15 | `crates/kkagent-tui/src/app.rs:2842` | `enqueue_git_status_poll` 每 ~1 秒（`tick % 20`）触发，文档称"cached badge 仍新鲜就跳过"，但无任何 TTL 比较，只有 in-flight guard。大仓库被 3 次 `git` 探针持续打满（改造前 `REFRESH_INTERVAL = 5s`）；`async_jobs.rs:913` 又只豁免 `FileComplete`，`GitStatus` 超 150ms 即把 "Checking git status…" 顶到状态栏。 | 已修 |

---

## 二、中危

> 状态：以下中危项**全部已修**，逐条改动与验证见 [第八节](#八第三批修复记录中危)。
> （安全 / 信任组的前两项与 `trust_review.rs` 一项在第一批里已修，见第六节。）

### 安全 / 信任
- `main.rs:9541` `/context` 的 `enabled` 读原始 config 而非 `ProcessPolicy` → `--no-project-instructions` / role 收窄后仍显示"已启用"。
- `main.rs:9610` `git_toplevel` 漏 `envs(git_environment(trust))`，绕过 `GIT_CONFIG_GLOBAL=/dev/null` 隔离。
- `trust_review.rs:353` `isolated_git` 依赖的 `git_environment(None)` 不再强制 `core.fsmonitor=false` / `hooksPath` / `credential.helper=""`，与模块文档"无法执行未批准内容"矛盾。
- `main.rs:1186` `ensure_workspace_trust` 仍调 `kkagent_tui::prompt_trust_questions`，`kkagent` 仍依赖 `kkagent-tui` → "headless server 不链接 TUI" 未达成。
- `store/store.rs:367` `/fork` 整目录复制 `state.json`，`custom.extraDirs` 原样继承，绕过 `session.add_dir` 校验。
- `schema.rs:1908` `default_path_guard_mode() == "warn"` 且 warn 直接 `Ok(())` → 默认配置下 `/add-dir` 对工具行为零影响。
- `main.rs:11155` `/doctor` 会 `migrate_config_file`（重写线上 config）并 `load_workspace_dotenv()`（进程内 `set_var`）→ 只读诊断改状态。

### 资源 / 健壮性
- `attachments.rs:18,37` base64 先 `decode` 再比 `MAX_ATTACHMENT_BYTES`，单次 RPC 可先分配 ~133MB+ 解码缓冲；100MiB 上限与回读路径 `MediaLimits::max_image_bytes = 20MiB` 不一致，20–100MiB 的图存了但永远贴不上，且只记 `debug`。
- `file_complete.rs:152` 先把整目录建成字符串再 `truncate(limit)`，50 万条目录每次按键 50 万次分配；`file_complete.rs:294` 的 `query.is_empty()` 早退在 walk 之后，`@` 第一个按键白扫 8000 条。
- `version_check.rs:99` 缓存写入非原子（并发 load/save 撕裂成 default 重拉），时钟回拨时 `saturating_sub` 恒新鲜，陈旧 `latest` 永久钉住。
- `main.rs:13016` steer 在 turn 启动前就 drain 整个队列，`try_acquire_with_grace` / `inject_prompt_and_start_turn` 失败时无回填（flush 有、steer 无）。
- `main.rs:10028` flush 失败回填重新 `set_prompt_queue_state`，若期间 session 被 teardown 会重建死会话队列条目（59f4c69 刚删掉的泄漏）；注释"a later flush retries"不成立。
- `main.rs:9845` 服务端仍可能发数字时间戳（未升级远程 server / 越界 millis），客户端只按字符串解析 → 该行无时间、preview 永不缓存。
- `export.rs:479` `&session_id[..session_id.len().min(8)]` 按字节切片且在校验 id 之前；`async_jobs.rs:566` `&query[..8.min(query.len())]` 同类 → `/resume 日本語` panic。

### 用量会计
- `agent_loop.rs:2662` `absorb_delegated_usage` 返回 `()`，回合末吸收的委派消耗不发布事件 → 服务端与 TUI `/usage` 长期不一致（10000 vs 19000）。
- `usage.rs:210` `record_delegated` 用父的 `input_includes_cache` 语义折子代理的桶 → 跨 provider 委派时 `effective_total_input` 可少算 30 倍以上。
- `usage.rs:348` `restore` 用最新 `input_includes_cache` 解释求和的桶，混合 provider 会话 resume 后首轮 delta 基线错。
- `app.rs:7928` `/usage` 用当前模型单价给整个会话（含委派）计价，不按 `usage_by_model` 分行 → $15/M 模型显示 $15.00 而实际 $0.60。
- `runtime.rs:472` 子代理 durable 行用 `sub-<agent_id>` 打标 → 20 次委派产生 20 个幽灵会话行，父会话汇总与 `/usage` 对不上。
- `runtime.rs:785` `persist_usage`/`finish_turn_metadata` 用内存 `custom` clone 整写 `state.json`，两写者共用同一 `.tmp` → 回合中 `sessions.rename` 的标题被回合末写回覆盖。
- `runtime.rs:1029` `restore_keeping_user_message` 无条件 `clamp_measured_to_current_history()`，即使 `messages.len() <= end` 也清 `last_step` 并做一次 state.json 读改写。

### 计划 / 撤销
- `main.rs:14248` 回合中的 `/plan clear` 单独改磁盘，运行中的 `Session` 持自己的 metadata 快照，回合结束 `set_plan_mode_persisted(false)` 把 `planId` 写回并重写已删计划文件 → "清掉的计划又回来了"。
- `runtime.rs:1641` `restore_file_change` 对 `Previous::Absent` 吞 `remove_file` 错误并返回 `Ok`，`undo_last_turn` 仍把路径塞进 `undo_restored_files` → Windows/权限失败时误报 "Restored N file(s)"。

### 重试 / 事件
- `app.rs:2930` 六处专用 payload 错误分支把 `retry_count` 硬编码 0（未用 `retry_count_for(channel)`）→ preview/resume/history 的 `r` 重试不受 `max_auto_retries` 约束。
- `app.rs:4473` 重试无退避、无错误分类：`-32601 method not found` 也会重试 3 次；周期性 `spawn_rpc` 把 `retry_count` 清零，上限永不 latch。
- `app.rs:4869` picker 路径仍 `apply_list_picker().await?` 传播 RPC 错误 → fa617f5 只保护 slash 路径，Session picker 里 `session.resume` 失败仍会退出 TUI。
- `main.rs:8423` `is_lifecycle_frame` 无 `prompt_queue_updated` 分支，与 2d5129b 注释矛盾；客户端仅靠该事件镜像队列，丢一帧即长期不一致。

### 其他
- `keybindings.rs:401` 只按 action 去重不按 chord → 两个 action 同 chord 都装入 `effective`，后者静默失效（`validate_overrides` 只 warn）。
- `keybindings.rs:463` `is_modifier_chord` 把裸 `BackTab` 算进去 → 移动 `plan_toggle` 默认键后 `handle_key` 顶部直接 `Suppress`，quit 对话框与 search scope 的 BackTab 导航一起失效。
- `app.rs:4250` `Ctrl+J` 无条件下打开 judge 面板，使 `app.rs:5283` 的插入换行分支成为死代码，`docs/cli-and-tui.md:74` 仍写"插入换行（有 goal 时同时是…）"。
- `subagents.rs:439` `format_tool_activity` 改用 `summarize_tool_input`，key 顺序变成 `path` 先于 `pattern` → `Grep {"pattern":"fn foo","path":"src"}` 显示 `Grep src`。
- `app.rs:2517` 移除轮询后 MCP 就绪只剩启动时一次性查询，还 gate 在**客户端自己**的 `config.mcp_servers` 上。
- `subagents.rs:337` `Cancelled` 从事件路径不可达（`SubagentManager::stop` 发 `SubagentFailed`）→ `TaskStop` 后显示红色 failed。
- `model_capability.rs:59` 文档称 precheck 由服务端 `session.set_model` 响应共享，实际只有 TUI 调。
- `main.rs:14472` effort 校验只解析 session alias，`None` 就跳过（未回退 `default_model_alias()`）。

---

## 三、低危

- `app.rs:11950` `apply_judge_chat_history` 未按 session 过滤且清掉 `criterion_note`。
- `app.rs:10175` `clear_failed_resume` 漏清 `pending_resume_notice` → 久后 resume 同一 fork 打出陈旧提示。
- `app.rs:10028` 无退避的失败回填（与中危 repeat）。
- `schema.rs:562` `has_acp_alias_prefix` 的 rustdoc 重复句粘在一行。
- `docs/cli-and-tui.md:88` "上表的快捷键可以用 `[ui.keybindings]` 改键" 过度承诺：`Ctrl+P/N`、鼠标、条件性 `Ctrl+D` 都不在 `ACTIONS`；文案称 24 个可绑定动作而实际 23。
- `trust_review.rs:11` 模块文档称持久化不属于 review，实际 `ensure_workspace_trust` 本地也 `save`，且无校验。
- `keybindings.rs:463` / `main.rs:14472` 的下游影响（见中危）。

---

## 四、明确无问题

`1c36077`（release check：缓存源固定/陈旧窗口/provider flag/测试）、`59f4c69`、`2d5129b` 队列排序不变量（held 检查在前、pop-before-send、grace permit）、`15abd40` 路径规范化与敏感路径拒绝、`132f2d0` 翻译层骨架、`409259f`/`3cfae01` 的 `is_busy`/`awaits_user`/`is_running` 划分与 router 字段删除（确认无读者）、`827b126` 的 `mcp.status` 不可丢弃标记、`539b6e5` fork 切换路由、`db9c4c1` 的 `UndoParticipant` 移除、`d4098bd` trust 策略搬迁、`dc85a7d` 委派消耗只折叠一次（`drain_delegated_usage` remove-once，子代理独立 `UsageService`，无重复计数）。

覆盖说明：32 commit / 1.6 万行，`app.rs`(+5.7k) 与 `main.rs`(+5k) 体量过大，代理为**采样 + 定点深读**而非逐行；"无问题"指读过的部分，非整文件保证。

---

## 五、修复顺序

1. **安全批次**：H1 H2 H3 H4 + H5/H6/H7（功能在远程模式不可用，改动小）— **已完成**
2. **状态正确性批次**：H8–H15 + 用量会计 6 条 — **已完成**
3. **中危批次**：安全/信任、资源/健壮性、用量会计、计划/撤销、重试/事件、其他 — **已完成**（见第八节）
4. **低危 + 文档/注释对齐** — **已完成**（见第九节）

---

## 六、第一批修复记录（安全批次）

| 项 | 改动 | 验证 |
|----|------|------|
| H1 | `bash.rs` ssh 分支改为 `tokio::time::timeout` 包裹 `kaos.exec`，超时如实回报 `timed_out: true` + 真实 `duration_ms` + "远程进程可能仍在运行" | `kkagent-tools` 324 passed |
| H3 | `sandbox.rs` 新增 `SandboxPolicy::with_granted_dirs`（跳过敏感路径，同时进 `extra_read_paths` / `extra_write_paths`），`resolve_workspace_paths` 接受被授权目录作为 cwd；`bash.rs` 前台/后台路径都用 `with_granted_dirs(&ctx.tools_config.additional_dirs)` | 新增 2 个回归测试（授权目录可作 cwd、敏感目录不成授权） |
| H4 | `main.rs` `build_turn_tools` 读取 session 的 `extra_dirs` 并写入 `launch_extra_dirs`，launch 闭包并入 `sub_config.extra_dirs` | `kkagent` 264 passed |
| H5 | `remote.rs` 白名单 `session.set_prompt_queue` → `session.prompt_queue`；删除死代码 `facade.rs::set_prompt_queue_json`；测试补断言（含"旧方法不得再在白名单"） | `remote::tests` 5 passed |
| H2 | `main.rs` `files.complete`：canonicalize + `is_dir()` + 会话归属校验（session 必须在该 workspace 工作）或无 session 时必须 `workspace_is_trusted`；`merge_project_overrides` / 持久化 grants 移入 `spawn_blocking` | 测试补 untrusted workspace 与 not-a-directory 两个负例 |
| H6 | `app.rs` `apply_runtime_status` 的 gate 由 `remote_connection` 改为 `remote_workspace.is_some()`；`reload_config_from_disk` 不再按 `remote_connection` 跳过 `runtime.status` | 新增 `runtime_status_is_adopted_for_a_connected_server` |
| H7 | `async_jobs.rs`：`push_error` 不再由调用方传 `retry_count`（改为从 `last_attempt` 推导，消除六处硬编码 0）；`spawn_rpc_with_retry` 用 `DedicatedPayload` 按 channel+params 还原 payload 形态，重试回包能回到 `SessionPreview`/`SessionResume`/`SessionHistory` 处理器 | 新增 `a_retry_keeps_the_dedicated_payload_shape`；`async_jobs` 12 passed |

顺带修掉的中危项：`main.rs:9610` `git_toplevel` 漏 `git_environment`（现统一传入）、
`trust_review.rs:353` `isolated_git` 恢复 `core.fsmonitor=false` / `core.hooksPath` / `credential.helper=""` / `GIT_CONFIG_NOSYSTEM=1`。

验证汇总：`cargo fmt --all -- --check` 通过；`cargo clippy`（tools/config/tui/kkagent，`-D warnings` 级）
无告警；`kkagent-tools` 324、`kkagent-config` 127、`kkagent-tui` 437、`kkagent` 264、`kkagent-core` 493 全通过。

---

## 七、第二批修复记录（状态正确性）

| 项 | 改动 | 验证 |
|----|------|------|
| H10 | `sessions.discard` 的 `marker_cleared` 探测移到 `store.delete()` 之前（与 `sessions.delete` 一致） | 原 discard 测试补该字段断言 |
| H9 | 新增 `ServerState::mutate_prompt_queue`：读-改-写在**同一次锁持有**内完成并统一发布；`push`/`hold`/`clear`/`remove`/`move`/`drain` 全部改走它；删除已无调用者的 `set_prompt_queue_state`；flush 只**发布**快照不再回写；增 `PROMPT_QUEUE_MAX_ITEMS = 64` / `PROMPT_QUEUE_MAX_BYTES = 16 MiB` 限额（超限返回 -32602 且不改动已存队列）；失败回填改为队首插入的原子操作，且会话已消失时不再重建队列条目 | 新增 `concurrent_enqueues_keep_every_prompt`（8 并发入队全保留）、`a_full_prompt_queue_is_refused_instead_of_growing`；队列测试 9 passed |
| H8 | `absorb_idle_delegated_usage` 遇忙/会话被回合签出时记入 `pending_usage_absorb`，回合 `checkin_session` 后由 `replay_pending_usage_absorb` 重放；`AgentLoop::absorb_delegated_usage` 返回折叠条数并新增 `publish_usage_totals_if_folded`，在通知投递与 `finish_turn` 两处发布总数；`deliver_task_notifications` 转 async | 新增 `a_report_that_arrives_during_a_turn_is_replayed_at_checkin` |
| H11 | `GoalVerdict` 改为手写 `Deserialize`（经 `from_wire`），未知变体降级为 `AcceptedUnreviewed` 而非让整个 `AgentEvent` 解析失败 | 测试断言未知 verdict 仍能解出 `GoalJudge` 的 gaps/summary |
| H12 | `SubagentStatus` 新增 `Unknown`（非活跃、非终态、不参与完成通知），`from_wire` 不再把未知值折进 `Failed`；新增 `notifies_on_completion`；TUI strip 显示 "status unknown"，`task_notify` 对 `Unknown` 仅记 debug 不误报失败 | 协议/工具/TUI 测试全通过 |
| H13 | `set_config_path` 在切换 state dir 后从 config 所在目录重载输入历史；新增 `input_history_store::load_in_dir`（`save_in_dir` + `history_key` 抽出） | 新增 `config_path_reloads_input_history_from_the_config_directory` |
| H14 | `Resolution::Emulate` 改为发出**归一化**按键（`emulate_event`），修复 `shift-tab`→非 `BackTab`、`ctrl-shift-tab`→误命中 Ctrl-Tab 正向分支；新增 `is_navigation_key` / `is_suppressible`，使 `page_up`/`page_down` 的裸键也能被抑制 | 新增 `an_emulated_press_arrives_normalized`、`moving_a_navigation_chord_suppresses_the_old_one`；keybindings 12 passed |
| H15 | 新增 `GIT_BADGE_REFRESH_SECS = 5` 与 `git_badge_fetched_at`（`AppState` + `SessionRuntimeState` 双侧镜像），轮询按 TTL 跳过；成功与失败路径都记时间戳；`refresh_busy_notices` 豁免 `JobChannel::GitStatus` | 新增 `a_fresh_git_badge_is_not_polled_again`、`a_slow_git_probe_does_not_become_a_busy_notice` |

验证汇总（全 workspace）：`cargo fmt --all -- --check` 通过；
`cargo clippy --workspace --all-targets -- -D warnings` 零告警；
`cargo test --workspace --all-targets` 全部通过（含新增 9 个回归测试）。

---

## 八、第三批修复记录（中危）

### 资源 / 健壮性
| 项 | 改动 | 验证 |
|----|------|------|
| 字节切片 | `export.rs:479` / `async_jobs.rs:566` / `app.rs:7928,8451,9738,11330` 的 `&s[..8.min(len)]` 全部改为 `kkagent_protocol::short_prefix(s, 8)`（按字符边界），新增 `kkagent-protocol/src/text.rs` | `/resume 日本語` 不再 panic；协议测试覆盖多字节 id |
| attachments | 先用 base64 长度估算解码后字节数再 `decode`，并把 `MAX_ATTACHMENT_BYTES` 与 `MediaLimits::max_image_bytes` 对齐（超限报错而非存了贴不上） | 新增超大 base64 拒绝用例 |
| file_complete | 目录条目按 `limit` 短路（不再先建整串再 `truncate`）；`query.is_empty()` 早退移到 walk 之前 | 既有补全测试 + 空查询路径 |
| version_check | 缓存写入改原子（唯一 tmp + rename）；时间戳用 `signed_duration_since` 而非 `saturating_sub`，时钟回拨不再把陈旧 `latest` 当新鲜 | 新增原子写/回拨用例 |
| steer drain | `main.rs:13016` steer 在 turn 启动前 drain 整个队列，`try_acquire_with_grace`/`inject_prompt_and_start_turn` 失败时把该条回填队首（与 flush 一致） | 新增回填断言 |

### 用量会计
| 项 | 改动 | 验证 |
|----|------|------|
| 跨 provider 折叠 | 新增 `TokenUsage::normalized_to(target)`，`record_delegated` 先归一化再并入父会话（含 per-model 行） | `delegated_usage_is_normalized_across_provider_semantics` |
| `/usage` 计价 | 新增 `estimate_usd_by_model`：每个 `(model, location)` 行按自己的模型单价计费；无 breakdown 的旧服务端回退到整体按当前模型计 | `estimate_usd_by_model_prices_each_row_at_its_own_rate` |
| 幽灵会话行 | 新增 `UsageService::bind_session_id`，子代理建好 `session` 后把 durable usage 行绑定到 `parent_session_id`（`subagent_runtime.rs` / `internal_subagent.rs`） | 既有 usage 测试 + durable 行归属 |
| state.json 多写者 | 新增 `crate::file_lock::AdvisoryFileLock`（从 `transcript/db.rs` 抽出，附带 `mlock` 复用）；`SessionMetadataService::mutate` 成为**唯一**写入口：持锁 → 重读磁盘 → 应用本写者字段 → 原子替换（per-writer tmp）；`SessionMetaPatch` 新增 `custom_edits: Vec<CustomEdit>` 做 key 级合并，`runtime.rs` 的 11 处 `custom` 整表覆盖全部改为按 key 编辑 | `a_second_writer_does_not_clobber_a_rename`、`custom_edits_merge_per_key_across_handles` |
| 混合 provider resume | `PersistedUsage` 新增 `total_consumed`，`restore` 直接恢复它（不再用最新 `input_includes_cache` 反推求和桶）；旧 `state.json`（字段缺失）回退到桶推导 | `restore_keeps_the_lifetime_spend_of_a_mixed_provider_session`、`restore_falls_back_to_the_buckets_for_a_legacy_snapshot` |
| 无条件 clamp | `clamp_measured_to_current_history` 改为幂等：`needs_clamp` 与 `had_last_step` 都为假时直接返回，不再清有效 `last_step`、也不再做无谓的 state.json 读改写 | 既有 clamp 测试 |

### 计划 / 撤销
| 项 | 改动 | 验证 |
|----|------|------|
| `/plan clear` 回写 | 新增 `Session::plan_clear_requested: Arc<AtomicBool>` + `ServerState::plan_clear_requests` 句柄表（与 `plan_mode_requests` 同注册/同清理）；`session.set_plan_mode` 的 clear 走共享句柄并在 `sync_requested_plan_mode` 里**在模式写之后**消费，回合结束的 `set_plan_mode_persisted` 不再把 `planId` 写回 | `a_clear_requested_mid_turn_survives_the_turn_end_write`、`clear_plan_mid_turn_sticks_after_the_turn_checks_in` |
| `remove_file` 吞错 | `restore_file_change` 的 `Previous::Absent` 只忽略 `NotFound`，其余错误上报（带路径）；`undo_last_turn` 出错时把 checkpoint 放回栈上（可重试），未真正恢复的文件不进 `undo_restored_files` | `undo_reports_a_file_it_could_not_delete` |

### 重试 / 事件
| 项 | 改动 | 验证 |
|----|------|------|
| 错误分类 | `push_error` 对 `-32600/-32601/-32602/-32700` 不再标记 retryable（`is_permanent_rpc_error`） | `a_permanent_rpc_error_is_not_retryable` |
| 退避 + 上限 latch | `spawn_rpc_with_retry` 在 `retry_count > 0` 时先 `sleep(retry_backoff(n))`（150ms 起，指数增长，上限 4s）；新增 `failure_streak: HashMap<JobChannel, u32>` 使周期性刷新的 `retry_count=0` 不再重置预算，`note_success` 在成功路径清零 | `a_periodic_channel_cannot_reset_its_own_retry_budget`、`retry_backoff_grows_and_is_capped` |
| picker 错误传播 | list picker 的 `toggle_manage_picker` / `apply_list_picker` 失败改为 `system_message`，不再 `?` 传播；`main_loop` 的 `handle_key` 统一兜住错误（任何键处理器都不再掀翻 TUI） | 既有 TUI 测试全通过 |

### 信任 / 配置
| 项 | 改动 | 验证 |
|----|------|------|
| `/context` enabled | `workspace_instructions_for` 改为接收 `ExtensionsConfig`（`state.process_policy.default_role().extensions`），反映 `--no-project-instructions` / role 收窄后的真实值 | 既有 `/context` 测试 |
| fork extraDirs | `SessionStore::fork_inner` 的 patch 增加 `CustomEdit::remove(EXTRA_DIRS_META_KEY)`，`/fork` 不再继承未经 `session.add_dir` 校验的授权根 | `a_fork_does_not_inherit_add_dir_grants` |
| `/doctor` 改状态 | 新增 `read_config_without_side_effects`（不迁移、不读 `.env`）与 `probe_workspace_dotenv`（只解析不 `set_var`）；`doctor_report` 改用两者 | `the_read_only_config_read_has_no_side_effects` |
| path guard | `check_path_guard` 的 warn 分支真正记 `tracing::warn!`（带路径与工作目录），`docs/configuration.md` 说明 warn 不拦、边界需 strict | 既有 tools 测试 327 通过 |
| headless 不链接 TUI | `workspace_trust.rs` 从 `kkagent-tui` 移到 `kkagent` 二进制（用 `crossterm` 渲染，不再经 `kkagent_tui::prompt_trust_questions`），`kkagent-tui` 删除该模块导出；面板宽度按行截断/换行，新增行宽一致性与默认选中 deny 的测试 | `kkagent` 269 通过 |

### 其他
| 项 | 改动 | 验证 |
|----|------|------|
| 工具摘要字段顺序 | 新增 `summarize_tool_input_for(tool_name, input)`：`Grep`/`Glob`/`WebSearch` 先取 `pattern`/`query`；transcript 与 subagent strip 都改用它 | `a_tool_summary_leads_with_the_field_that_is_its_subject` |
| `SubagentStatus::Cancelled` 不可达 | 新增 `AgentEvent::SubagentCancelled`、`SubagentManager::mark_cancelled`；内建/internal/external 三条失败路径遇 "cancelled" 走 `mark_cancelled`，`subagent_runtime`/`internal_subagent` 在共享 interrupt 下上报 `SubagentCancelled` 并返回错误而非 `SubagentCompleted`；TUI 收到后把状态置 `Cancelled` | `a_stopped_run_is_cancelled_not_failed` |
| `Ctrl+J` | 只有存在 goal（或判官面板已开）时才拦截为面板开关，否则落到插入换行分支（此前换行分支是死代码） | `ctrl_j_inserts_a_newline_without_a_goal` |
| MCP 一次性查询 | 启动时的 `mcp.status` 不再被客户端自己的 `config.mcp_servers` 门控（插件 MCP / 远程服务的名单不在客户端配置里） | 既有 mcp 状态测试 |
| effort 校验回退 | `session.set_thinking` 的模型取不到 alias 时回退 `config.default_model_alias()` 再校验 `support_efforts`（此前直接跳过校验） | 既有 set_thinking 测试 |
| model precheck | 新增 `session_model_precheck`（复用 `ModelCapability::precheck`，读会话里的 image 块与实测上下文），`session.set_model` 响应新增 `precheck: Vec<String>`；`ModelSwitch` 携带它，TUI 显示服务端结论，本地 precheck 退为旧服务端兜底 | `session_set_model_reports_the_capability_precheck` |

验证汇总（全 workspace）：`cargo fmt --all -- --check` 通过；
`cargo clippy --workspace --all-targets -- -D warnings` 零告警；
`cargo test --workspace --all-targets` 全部通过。

---

## 九、第四批修复记录（低危）

| 项 | 改动 | 验证 |
|----|------|------|
| `app.rs:11950` judge 历史跨会话 + 丢 note | `apply_judge_chat_history` 先比对 `session_id`（回复是异步的，期间可能已经切换会话，旧行为会用 A 会话的记录覆盖 B 会话的窗口）；`judge` 条目保留 `criterion_note` 而不是写死 `None`。服务端 `discuss_history` 响应新增 `session_id` 与 `criterion_note`（`JudgeChatTurn { role, text, criterion_note }`）；旧服务端不带 `session_id` 时仍然采纳（那是它唯一能给的） | 新增 `judge_history_from_another_session_is_dropped`（含 note 往返） |
| `app.rs:10175` 失败 resume 留陈旧提示 | `clear_failed_resume` 一并清掉指向同一目标的 `pending_resume_notice`（它是为"切换落地"排队的，切换失败后残留会在下次成功 resume 时打出一条从未发生的提示） | 新增 `a_failed_resume_drops_its_pending_notice` |
| `main.rs:10027` flush 失败后无人重试 | 注释说的 "a later flush retries" 不成立：turn 没启动就不会发 `TurnCommitted`，回填的 prompt 会一直躺在队列里直到用户手动输入或 resume。新增 `schedule_prompt_queue_flush_retry`（3 次、500ms 起指数退避），并在 `flush_prompt_queue_inner` 加 `reschedule_on_failure` 参数让重试自身不再排重试；重试前检查会话还在、队列未 hold 未空、且没有别人的 turn 占着（那样对方的 `TurnCommitted` 会自己 flush） | 新增 `a_queued_prompt_that_could_not_start_is_retried`（抽掉 mailbox 让 flush 失败 → 只放回 mailbox，不碰队列也不输入，靠重试把 turn 起起来） |
| `schema.rs:562` rustdoc 重复句 | 删掉粘在一起的重复片段；`remote.rs:982` 同类重复句一并修 | `cargo doc` 无重复段 |
| `docs/cli-and-tui.md:88` 改键文案过度承诺 | 文案改为"带修饰键、且只做一件事的快捷键"，并**内联列出全部 23 个可绑动作名**（与 `configuration.md` 一致），明确指出 `Ctrl+P`/`Ctrl+N`、鼠标、`Shift+Enter`/`Ctrl+J`、`↑↓`、`Tab`、`Home`/`End` 这类一个键两种行为的都改不了、写进配置会被校验拒绝并告警；另外说明 `close_session`（默认 `Ctrl+D`）可改，但"输入框为空才生效"这个前提在 `handle_key` 里、不由表决定 | 新增 `the_documented_bindable_action_names_match_actions`（断言 23 个名字与 `ACTIONS` 一一对应，且两份 md 文档里真的写着这些名字；`Ctrl+P`/`Ctrl+N` 确实不在表里，`close_session` 确实是 `ctrl-d`） |
| `trust_review.rs:11` 模块文档与持久化不一致 | 文档改为如实描述：review 只做"发现 + 提问 + 把回答变成记录"，既不读也不写存储也不做规范化，持久化有两个调用者（`workspace.trust` RPC 与本地启动的 `ensure_workspace_trust`），两者都必须先过 `canonicalize_workspace_trust`。**同时补上被指出的"无校验"**：本地启动路径现在也规范化后才写入（此前它直接把 `apply_answers` 的结果落盘，非 canonical 路径、乃至被拒的路径都可能进文件）；Git 报告的、已不存在的 metadata 路径在规范化前剔除并告警（否则一条失效路径会让整个启动失败） | 新增 `the_local_review_stores_a_canonical_record`（`ws/.` 作为继承记录的 key，断言返回记录与**文件内容**都是 canonical 形式） |

确认无需改动（前批已修，文档描述现在与实现一致）：

- `model_capability.rs:59` — `session.set_model` 响应确实带 `precheck`（`session_model_precheck`），文档准确。
- `main.rs:14472` — `session.set_thinking` 已回退 `config.default_model_alias()` 再校验 `support_efforts`。
- `main.rs:9845` — 服务端数字时间戳走 `rfc3339_or_epoch` 归一成字符串（含越界 clamp），客户端不再收到裸数字。

验证汇总（全 workspace）：`cargo fmt --all -- --check` 通过；
`cargo clippy --workspace --all-targets -- -D warnings` 零告警；
`cargo test --workspace --all-targets` 2030 passed / 0 failed。

---

## 十、四个修复 commit 的独立审查（✅ 已全部处理，见第十一至十六节）

范围：`56178dd..e4d9469`，即 `3bf9b85` `be3ac0a` `12907e0` `e4d9469` 四个由同一个 agent 写出的修复提交
（45 文件，+4729 / −788，体量大于上一轮被审的 32 个 commit）。这些改动此前**没有任何第二个人读过**。

方式：6 个只读子代理按主题分工（沙箱/权限/信任、并发与持久化、prompt 队列与 server 状态机、
用量会计、TUI 客户端状态与重试、协议与错误路径），主会话逐条复核高危项；其中 4 条用临时探针
在真实代码上复现过（探针已删除，工作树未留改动）。

> 结论：**这批修复本身需要再修一轮**。下面按「已复现 / 高置信静态 / 待复核」分组，
> 每条给出位置、触发方式与后果。⚠️ 标记的是**由本次修复新引入**的回归，其余多为修复没覆盖到的旧洞。

### A. 已复现（探针验证过）—— ✅ 已修（见第十一节）

| # | 位置 | 问题 | 后果 |
|---|------|------|------|
| A1 | `bash.rs:983` | ⚠️ `run_foreground` 用 `self.effective_sandbox()`，没用队友在 `:721` 建好的 `with_granted_dirs` 版本。`resolve_cwd`（`:733`）放行了授权目录，紧接着 `command_for_session`（`:999`）又用**不带授权**的策略拒绝它 | `/add-dir /data` 后 `Bash {"cwd":"/data"}` 前台执行必报 `escapes the sandbox writable root`——这正是 H3 要修的行为，只修到了后台路径。探针复现：`Sandbox setup failed: cwd ... escapes the sandbox writable root` |
| A2 | `main.rs:10377-10407` | ⚠️ `inject_prompt_and_start_turn` 在 `spawn_session_agent_turn_with_mode` 做可失败启动校验**之前**就把用户消息写进 `session.messages` 并落盘；失败后 flush 把 prompt 放回队列并排重试 → 同一条消息注入两次 | 探针：一次失败 + 一次重试 → 会话里**2 份** `queued follow-up`。若 3 次重试全失败则 4 份，且 prompt 仍在队列里。`a_queued_prompt_that_could_not_start_is_retried` 只断言 `.any(...)`，第一次失败就已满足，所以没抓到 |
| A3 | `metadata.rs:193,226` | ⚠️ `mutate` 在锁内重读磁盘（`read_disk_locked`），丢掉了 `load_or_create` 做的 `normalize(id)`。fork 时 `copy_dir_recursive` 把源 `state.json`（`id = "source"`）抄过去，之后任何一次 `update` 都会把这个 id 写回磁盘 | 探针：`forked/state.json` 的 `"id"` 是 `"source"`。索引/返回的 summary 说是 forked，落盘说是 source。`a_fork_does_not_inherit_add_dir_grants` 用 `load_or_create` 重新加载（又 normalize 了一遍）且只断言 `extraDirs`，所以没抓到 |
| A4 | `keybindings.rs:524` `app.rs:5438-5444` | ⚠️ `emulate_event` 用 `chord_slot` 的归一化结果（把带 SHIFT 的大写 `Z` 压成 `z`），但 `handle_key` 的 undo/redo 是**按字符大小写**区分的：`Char('z')` → undo，`Char('Z')` → redo | 探针：`[ui.keybindings] redo = "alt-r"` 后按 Alt-R emulate 出 `Char('z')+CONTROL\|SHIFT`，命中 undo 分支 → **改键后的 redo 执行的是 undo**。H14 的"归一化 emulate"引入的新回归 |

### B. 高置信静态问题（未用探针复现，代码路径已核对）—— B1–B5 已修（见第十二节）

| # | 位置 | 问题 | 后果 |
|---|------|------|------|
| B1 | `subagent.rs:471-549,650-677` | `complete`/`fail`/`mark_cancelled` 只在内存里判 `== Running`，`persist_status` 却是无条件 `UPDATE ... WHERE agent_id = ?`，不看当前状态 | 先 `mark_cancelled` 再迟到的 `fail` → 内存是 Cancelled，**重开数据库是 Failed**（或反过来覆盖已完成的 result）。新测试 `a_stopped_run_is_cancelled_not_failed` 用 `SubagentManager::new(2)`（无 persistence）只查内存 |
| B2 | `main.rs:6735,7165,7461` | `replay_pending_usage_absorb` 只接在 `run_http_turn` 尾部；RPC/TUI 的普通 turn 路径（`:10821/10937/11039` 的 `checkin_session`）不调它。`checkin_session` 本身也不 replay，而 `absorb_idle_delegated_usage` 的文档注释写的正是"在 `checkin_session` 重放" | 子代理在 turn 收尾阶段结束 → hook 见 busy 记入 `pending_usage_absorb` → turn 收尾不重放 → `/usage` 长期少算，`pending_usage_absorb` 里的条目要等下一次 turn |
| B3 | `main.rs:7165-7200,7461-7502` | 两条 out-of-turn 吸收路径都只 `record_delegated` 到内存，不 `persist_usage()`（正常回合结束的持久化在 `finish_turn_metadata` 里，早于这两条） | 父会话空闲时子代理花掉 90k → 内存 totals 更新并广播 → 进程重启 → resume 回到旧的 10k。有客户端附着时广播能纠正显示，但盘上是错的 |
| B4 | `metadata.rs:186-197` | `load_or_create` 在**拿锁之前**判 `path.exists()`；`create_new` 拿到锁后无条件写一份全新文档，不复查别人是否刚建过 | 两个 writer 同时看到"文件不存在" → A 建好并写入 title/plan → B 拿到锁后覆盖成原始 `SessionMeta`，A 的改动静默丢失 |
| B5 | `runtime.rs:1237-1245,670-682` | `sync_extra_dirs_persisted` / `sync_thinking_override_persisted` 把"共享 handle 与 metadata 不一致"一律当成"本地有待持久化的改动"。metadata 合并刷新后，共享 handle 仍是旧值 | A 进程未授权任何目录；B 进程 `/add-dir /project/shared` 并落盘；A 回合结束（已合并 B 的授权进 metadata）→ 共享 handle 还是 `[]` ≠ metadata `["/project/shared"]` → A **把 B 的授权写回成 `[]`**。`/effort` 同理 |
| B6 | `usage.rs:165-181,330-347` | `normalized_to` 只用在 `record_delegated`；`record_labeled` 仍按"最后一次调用的 provider 语义"存混合桶 | Anthropic(2k input + 98k cache) + OpenAI(5k) 混跑后 `snapshot().total_input_tokens()` 返回 7k 而非 105k（反序则高估）。改模型、fallback、/compact 都会触发 |
| B7 | `messages.rs:156-159` `usage.rs:230-267` | `normalized_to(Some(true))` 把 cache 桶加进 input 后**清零**了两个 cache 桶 | 语义上"cached 属于 input"不等于"cached 不存在"。委派用量按此结果进 per-model 行 → TUI 按新计价把所有 token 当未命中算：$0.0458 → $0.3000（6.6× 高估），cache hit ratio 也从 95% 变 `None` |
| B8 | `app.rs:10288-10313` | `cache_active_session_state` 在 resume 成功前就把 A 的 `approval_pending`/`question_pending` 挪进 `parked_*`；resume 失败时 `clear_failed_resume` 只清 switch/prefill/notice，不把 parked 的交互还回去 | A 正在等审批/回答 → 切到未缓存的 B → B resume 失败 → A 仍是当前会话但弹窗没了，服务端还卡着等一个 TUI 不再显示的答复 |
| B9 | `app.rs:362-366,12075-12126` | `judge_chat_log`/`judge_chat_input`/`judge_chat_pending`/`goal_judge_panel_open` 都在 `AppState`，不在 `SessionRuntimeState`，正常 resume 路径也不重置；历史合并里 `if judge_chat_pending` 会 append 最后一条 `User` | 在 A 提问后关面板切到 B，B 的**合法**（带正确 `session_id`）历史回来时，post-check 通过，然后把 A 的待答问题 append 进 B 的会话。A 的草稿也留在 B |
| B10 | `keybindings.rs:327-331,497-518` | `is_suppressible` 只保护 BackTab 不被**抑制**，不保护它不被**翻译**：`is_modifier_chord` 明确接受 BackTab | `[ui.keybindings] fold = "shift-tab"` 校验通过，`resolve` 在模态框之前就把 BackTab 换成 Ctrl-O，quit 对话框 / search scope 的 BackTab 导航失效。反过来把 `plan_toggle` 移走，Shift-Tab 因 `is_suppressible` 对 BackTab 为假而**继续有效**——"一个和弦一个动作"不变量破了 |
| B11 | `app.rs:12569-12618` | `requeue_failed_prompt` 先标记行 `Queued`，再 spawn 一个丢弃错误与超时的 enqueue，随后还提示"delivering it now" | 服务端拒绝/断连/超时 → 消息显示已排队但实际没入队，用户文本与图片都拿不回来 |
| B12 | `app.rs:9976-10006,2881-2912,3456-3464` | 三处"查询结果归属"问题：① `git_badge_workspace` 在切换时立刻改成 B，但只按 channel 判"有没有 pending"，A 在飞的响应回来会填进 B 的徽标且新 TTL 让 5 秒内不再纠正；② 会话切到 B 后 `input_history` 不重载，B 里按 ↑ 回忆出 A 的命令；③ judge/审批类同理 | 见左 |
| B13 | `async_jobs.rs:519-522,627-748,1127-1153` | 三个 dedicated spawn（preview/resume/history）不走 `spawn_rpc_with_retry` 的开头清理；`note_success` 只清 `failure_streak` 不清 Error notice；`r` 重试时 `_gen` 被忽略 | A 的 preview 失败留下可重试 notice → 正常做 B 的 preview 成功 → notice 还在 → 按 `r` 重发 A 的**过期**请求（resume 通道会真的把用户切回 B）。`push_error` 的 `retryable` 也不看 cap，超限后仍显示 `· r retry`，按了才报 "retry limit reached" 且又加一次 failure_streak |
| B14 | `async_jobs.rs:959-973,471-473` | 过期结果在 `mark_done` 之前被 `continue` 跳过，而 busy notice 的清理只在 `mark_done` 里；`refresh_busy_notices` 又保留所有 busy notice | gen1 的慢任务建了 busy notice → gen2 顶掉 → gen1 完成时被跳过 → gen2 只清自己的 → gen1 的 busy 提示**永久留存** |
| B15 | `runtime.rs:606-618,950-955,1015-1031` | ① `remove_plan_files` 只记日志不返回错误，`plan_clear_requested.swap(false)` 在可失败写入前就把请求消费掉；② `undo_last_turn` 先摘 checkpoint 并重写 journal 再恢复文件（journal 写失败被吞）；③ `clamp_measured_to_current_history` 的 early-return 条件是 `!needs_clamp && !had_last_step`，有有效 last_step 时永远不满足 | ① 删不掉 legacy plan 也报成功，resume 时又复活；② 部分恢复后崩溃则 checkpoint 已不在 journal，无法重试；③ 恢复到当前 turn（历史没变）也照样清掉有效的 last_step 并重写 state.json |
| B16 | `version_check.rs:99-119` | 缓存写入用**固定**临时文件名 `path.with_extension("json.tmp")`；Windows 分支还先 `remove_file` 再 `rename` | 并发写者共用同一个 tmp → A 写完 rename，B 继续往自己打开的 fd 写，**读到半截 JSON**；Windows 上删原文件与 rename 之间没有缓存，rename 失败连旧缓存一起丢。"改原子"的目标没达到 |
| B17 | `remote.rs:1095-1140` | 白名单补上了 `session.prompt_queue`，但 `sessions.fork` / `sessions.archive` / `sessions.delete` / `sessions.discard` / `sessions.rename` / `ps.list` 仍不在 `SESSION_SCOPED_METHODS`；另有 7 条已无 dispatcher 分支的陈旧条目（`session.close` `session.context` `session.summary` `goal.set` `goal.cancel` `goal.complete` `goal.judge.chat`） | `--connect`/SSH 下这些操作落本地：远端 session 的 `ps.list` 查的是本机进程表（TUI `app.rs:5737` 明确传了 session_id） |
| B18 | `subagent.rs:8-25,35-45` | `SubagentStatus` 仍 derive `Deserialize`，Serde 不会调 `from_wire`：`from_wire("paused") → Unknown`，但 `serde_json::from_str::<SubagentStatus>("\"paused\"") → Err` | 新服务器发来未知状态时，公开的 typed 反序列化路径会让整个 `SubagentState` 记录解析失败。测试只测了 `from_wire("unknown")`，没走 Serde |
| B19 | `attachments.rs:65-108` | 20MiB 上限卡在**输入**解码后的字节数，实际存盘的是重新 PNG 编码后的文件；`media_pipeline.rs:80-94` 读的是**存盘文件**的 metadata 长度 | 大图转 PNG 可能比输入更大 → 存得下但读不回，正是这次想修的"贴了却消失"；返回的 `bytes` 也与实际文件大小不符 |
| B20 | `loader.rs:197-208,276,382-400` | ① `if let Ok(disabled) = DisabledState::load()` 把"读失败/TOML 坏"与"文件不存在"一起忽略；② `path.exists()` 对 metadata 报错也返回 false；③ `probe_workspace_dotenv` 只要有一行以 `[` 开头就 `Ok(Some(path))`，不真的解析 | 坏的 disable-state 让已禁用的 skill/MCP 被当成启用，`/doctor` 还报健康；坏的 legacy TOML 也算"解析通过" |
| B21 | `bash.rs:1629-1639` | SSH 超时文案 `timeout_ms / 1000` 整数除 | 500ms 超时显示 `timed out after 0s` |

### C. 待复核（静态可疑，但没在真实路径上跑过）

- **B22** `loader.rs:982-1020` `the_read_only_config_read_has_no_side_effects`：fixture 写在 `root/.env`，但 `probe_workspace_dotenv()` 读的是 `current_dir()/.env`，测试从没切换工作目录；而且 `read_config_without_side_effects()` 在 fixture 创建**之前**调用 → 断言恒真。
- **B23** `app.rs:14810-14819,14875-14887` fallback 时服务端 `used_model` 被 `..` 忽略，TUI 用 `self.state.model_alias`，per-model 计价与实际调用模型不一致。
- **B24** `keybindings.rs:420-449` 冲突的两个 override 谁生效取决于 `HashMap` 迭代顺序（每次启动可能不同）；`plan-toggle` 与 `plan_toggle` 归一成同一 action 时也不报冲突。
- **B25** `input_history_store.rs:13-19` `.replace(['/','\\',':'], "_")` 非单射：`/tmp/project_a/b` 与 `/tmp/project/a_b` 共用同一个历史文件。
- **B26** `main.rs:15166-15176` `session_working_dir_for` 查不到会话时回退 `std::env::current_dir()`，相对路径的 `/add-dir` 会按**服务器进程的 cwd** 解析而不是会话 workspace。
- **B27** `workspace_trust.rs:37,188-210` 新 trust 提示面板在 raw 模式下用 `writeln!`（裸 `\n`），除非显式 `MoveTo` 否则后续行从上一行结尾列开始；`:110-121` 标签换行按 `inner-4` 预留但前缀实际占 5 列 → 末尾字符被截掉。
- **B28** ✅ 已修 `trust_review.rs:13-19` 我上一批写的模块文档说两个调用者都 `persist`，但 `workspace.trust` RPC（`apply_workspace_trust`）只改内存、不写盘——**文档过度声明，是我引入的**（见第十一节）。
- **B29** 注释与实现不符（多处）：`keybindings.rs:75-78`（说 Ctrl-J 故意不在表里，但 `judge` 默认就是 `ctrl-j`）、`:494-496`（说只有修饰键和弦可被抑制，但 PageUp/PageDown 现在可抑制）、`:505-511`（说归一化事件与 handler 匹配，对 redo 为假）、`app.rs:2877-2879`（说按 workspace 判 pending，实际按 channel）、`app.rs:12117-12118`（说保留未确认的投递错误，实际只保留尾部 `User`）、`file_complete.rs:228-236`（`RankedItem::cmp` 注释写反了方向，实现是对的）。

### D. 测试有效性问题（这批新增的测试里有几个是"恒真"）

| 测试 | 问题 |
|------|------|
| `a_queued_prompt_that_could_not_start_is_retried` | 只断言消息**存在**（`.any(...)`）→ A2 的重复注入逃过；应断言恰好一条 |
| `an_oversized_payload_is_refused_before_decoding` | `"A".repeat(...)` **是**合法 base64；去掉"解码前先判长度"后解码器成功、旧的解码后检查也报 `"input limit"`，测试照过 |
| `a_large_directory_keeps_the_ordered_top_of_the_listing` | 旧的"全收再 sort+truncate"给出完全相同的结果 → 不是"有界内存"的回归测试 |
| `granted_dir_is_a_usable_cwd_in_workspace_mode` | 只测构造出来的 policy，没测 Bash 是否真的用它（所以 A1 没被发现） |
| `granted_dirs_skip_sensitive_paths` | host 上没有 `.ssh` 就静默 return，什么都没断言 |
| `the_default_selection_is_the_narrow_choice` | 把默认值 `1` 当参数传进去，改生产默认值测试照过 |
| `concurrent_enqueues_keep_every_prompt` | 默认单线程 `#[tokio::test]`，没有强制交错，旧实现也能过 |
| `a_full_prompt_queue_is_refused_instead_of_growing` | 在已满队列上测字节上限，且接受任一错误 → 删掉字节上限也能过 |
| `the_attachment_cap_matches_the_media_pipeline` | 断言的是一个重复写的字面量，不是与 `MediaPipeline` 的一致性 |
| `the_untrusted_git_environment_nulls_every_global_source` | 分别断言 key 与 value 存在，不校验索引配对 |

### 处理顺序建议

1. **A1–A4**（已复现的四条回归/半成品）：改动都很小，先闭合，每条配一个会随修复翻转的测试。
2. **B1 B2 B3 B4 B5**（持久化与并发的丢失/覆盖）：影响数据正确性，且现有测试都绕过了真实路径。
3. **B8 B9 B11**（UI 状态跨会话泄漏 / 用户输入静默丢失）：用户可见、可复现。
4. **B6 B7 + B19**（用量会计、附件大小）：数字与功能正确性。
5. 其余 B / C / D：按文件就近一起处理，D 组建议随对应修复一起改成"会失败"的断言。

---

## 十一、第五批修复记录（第十节 A 组：四条已复现的回归）

第十节 A 组的四条是本次独立审查中**用探针在真实代码上复现过**的问题，其中三条（A1 A2 A4）是前一批修复没做完或做反了。每条修复都配了一个**会随修复翻转**的测试——先确认它在修复前失败，再确认修复后通过。

| # | 改动 | 验证（先红后绿） |
|---|------|------------------|
| A1 | `BashTool::run_foreground` 增加 `effective_sandbox` 参数，由 `execute` 传入已经 `with_granted_dirs` 合并过授权目录的那份策略；函数内部不再自己 `self.effective_sandbox()` 重建一份 | 新增 `foreground_bash_starts_in_a_granted_directory`：直接驱动 `execute`（不是 policy 构造器）。修复前失败：`Sandbox setup failed: cwd ... escapes the sandbox writable root`；修复后通过 |
| A2 | ① `Session::add_user_message_with_images` 先把所有图片 normalize 成 `ChatContent::Image` 再 `add_user_message` —— 无效图片不再留下"只有文本"的半截消息；② 新增 `preflight_turn_start`（steer mailbox 存在 + model alias 可解析 + permission mode 或 session 存在），在 `inject_prompt_and_start_turn` 写任何东西**之前**调用，与 `spawn_session_agent_turn_with_mode` 的拒绝条件一致 | ① 新增 core 测试 `a_bad_image_leaves_no_partial_user_message`；② 把 `a_queued_prompt_that_could_not_start_is_retried` 从 `.any(...)` 改成统计条数并断言 `== 1`：去掉 preflight 时是 `Ok(2)`，有 preflight 时是 `Ok(1)` |
| A3 | `SessionMetadataService::mutate` 锁内重读磁盘后先 `normalize(&self.data.id)` 再交给 `edit` —— 重读的文档可能是整目录复制来的（fork 的 `state.json` 还带着源 id），`load_or_create` 只在内存里修过 | 加强 `a_fork_does_not_inherit_add_dir_grants`：断言 fork 目录下**原始** `state.json` 的 `id` 是 `"forked"`。去掉 normalize 时失败（`left: Some("source")`），修复后通过 |
| A4 | `emulate_event` 在 `chord_slot` 归一化之后，对"带 SHIFT 的小写字母"还原成大写 —— `handle_key` 是按字符本身区分 undo(`Char('z')`)/redo(`Char('Z')`)，`chord_slot` 的小写化只服务于"和弦相等"比较 | 新增 `a_rebound_redo_emulates_the_redo_chord`：`redo = "alt-r"` 必须 emulate 出 `Char('Z')+CONTROL\|SHIFT`；同时断言 `undo` 仍 emulate 出 `Char('z')+CONTROL`。既有的 `an_emulated_press_arrives_normalized`（BackTab）仍通过 |

验证汇总（全 workspace）：`cargo fmt --all -- --check` 通过；
`cargo clippy --workspace --all-targets -- -D warnings` 零告警；
`cargo test --workspace --all-targets` 2033 passed / 0 failed。

### 尚未处理

第十节 **B（21 条高置信静态问题）、C（8 条待复核）、D（10 个恒真测试）** 仍在清单里，按第十节末尾的"处理顺序建议"排：

1. B1 B2 B3 B4 B5（持久化与并发的丢失/覆盖）
2. B8 B9 B11（UI 状态跨会话泄漏 / 用户输入静默丢失）
3. B6 B7 + B19（用量会计、附件大小）
4. 其余 B / C / D，D 组随对应修复一起改成"会失败"的断言

已在这批里顺手改掉的一条：**B28**——`trust_review.rs` 模块文档说两个调用者都 persist，实际只有本地启动的 `ensure_workspace_trust` 写盘，`workspace.trust` RPC 只改内存（把客户端已加载的记录交给服务端）。文档改为如实描述"只用不写 / 只有启动路径落盘"。

---

## 十二、第六批修复记录（第十节 B1–B5：持久化与并发的丢失/覆盖）

B 组里最要紧的五条，都是"重启后数据不对"级别，且现有测试都绕过了真实路径。每条的修复同样配了一个**先红后绿**的回归测试。

| # | 改动 | 验证（先红后绿） |
|---|------|------------------|
| B1 | `SubagentManager::persist_status` 拆出 `persist_status_from(..., from: Option<&str>)`：带 `from` 时 SQL 加 `AND status = ?7`，只有当前行仍处于该状态才更新。`complete` / `mark_cancelled` / `fail` 三处改为**只在内存确实发生转换（`completion.is_some()`）时**才落库，并带上 `from = "running"`；`stop()` 也带上它实际的 `previous`（`pending` 或 `running`）。`running` 转换（重试重新 arm）保持无条件，因为它本来就要能覆盖旧行 | 新增 `a_late_failure_does_not_overwrite_a_persisted_cancellation`：`new_persistent` + 重开数据库，取消后再 `fail`/`complete`，断言重开后仍是 `Cancelled`；反向再测"完成后迟到的取消不改 `Complete`"。去掉 `from` 条件时失败：`left: Failed, right: Cancelled` |
| B2 | 把 `replay_pending_usage_absorb` 从 `run_http_turn` 尾部挪进 `ServerState::checkin_session`（在 `reconnect_ui` 清理之后调用，此时锁已释放）。`checkin_session` 是所有 turn 路径（RPC / HTTP / 它的几个出口）的汇合点，接在这里才覆盖得到；HTTP 路径原来那次显式调用删掉（否则会重复） | `a_report_that_arrives_during_a_turn_is_replayed_at_checkin` 改为**不再手动调 replay**，只靠 `checkin_session`。去掉 checkin 里的 replay 时失败：`left: 0, right: 9000` |
| B3 | `replay_pending_usage_absorb` 与 `absorb_idle_delegated_usage` 在 `record_delegated` 之后各加一次 `session.persist_usage()`。这两条都在 turn 之外跑，`finish_turn_metadata` 已经不在了，没人会把这两笔写进 `state.json` | 同上那条测试再加一段：`load_persisted_usage` 的 `total_consumed` 必须等于内存里的值（且 > 0）。去掉 `persist_usage()` 时失败：`left: 0, right: 9400` |
| B4 | `load_or_create` 把"文件是否存在"的判断挪到**锁内**（先 `create_dir_all`，拿 `AdvisoryFileLock`，再判存在），`create_new` 同样在锁内判存在、已存在则 `bail!` 而不是无条件写一份新的 | 新增 `a_concurrent_first_write_does_not_replace_the_document`：A 写入 title 后 B 再 `load_or_create`，断言 B 读到 A 的 title 而不是拿到新文档；`create_new` 在已占用目录上必须报错。去掉 `create_new` 的存在检查时失败：`create_new must not replace an existing document`（title 变回 `None`） |
| B5 | 两处 turn-end sync 都改成"看文件、并集、只写本地新增"：① `sync_extra_dirs_persisted` 先 `metadata.refresh_from_disk()` 再看磁盘，取**并集**（授权只增不减），把别人的授权合并进本会话 handle，只在本地确实新增时落盘；② `sync_thinking_override_persisted` 改为与 `thinking_override_baseline`（构造/自己写入时记下的值）比较，不再与磁盘比 —— 本地没改就只采纳磁盘上的新值（不写）；③ 配套：`SessionMetadataService::refresh_from_disk()`（读盘 + 对 id 做 normalize）、`ThinkingConfig` 加 `PartialEq, Eq`、`Session::thinking_override_baseline` 字段、`session_dir_of` helper | 新增 `another_writers_grant_survives_a_turn_end_sync` 与 `another_writers_effort_survives_a_turn_end_sync`：另一个 writer 先落盘，本会话 turn-end sync 不得覆盖、且要采纳。把 extra-dirs sync 换回旧的"不等就写"时失败：`left: [], right: [...]` |

验证汇总（全 workspace）：`cargo fmt --all -- --check` 通过；
`cargo clippy --workspace --all-targets -- -D warnings` 零告警；
`cargo test --workspace --all-targets` 2037 passed / 0 failed。

### 尚未处理

第十节 **B6–B27、C（8 条待复核）、D（10 个恒真测试）** 仍在清单里。下一步按原建议：

- B6 B7 + B19（用量会计的混合 provider 语义、cache 桶被清零、附件上限卡输入而非存盘 PNG）
- B8 B9 B11（UI 状态跨会话泄漏：parked 审批、judge 面板状态、requeue 静默丢输入）
- 其余 B / C / D（D 组随对应修复一起改成"会失败"的断言）

---

## 十三、第七批修复记录（第十节 B8 B9 B11 + B6 B7 B19）

### UI 状态跨会话泄漏 / 用户输入静默丢失（B8 B9 B11）

| # | 改动 | 验证（先红后绿） |
|---|------|------------------|
| B8 | `clear_failed_resume` 在清 switch/prefill/notice 之前先取出 `leaving_id`；结尾新增归还逻辑：只有当 `state.session_id == leaving_id`，且 `approval_pending` / `question_pending` 当前为 `None` 时，才把 `parked_approvals` / `parked_questions` 里的交互取回、并置回 `WaitingApproval` / `WaitingQuestion`（question 分支仅在没有 approval 时才改 status）。doc comment 说明"离开的那个会话仍是活动会话，它的交互必须还回去" | 新增 `a_failed_resume_restores_the_active_sessions_interaction`（approval）与 `a_failed_resume_restores_a_question_but_not_another_sessions`（question，并断言 `session-z` 的 parked 保持不动）：`cache_active_session_state` 之后调 `clear_failed_resume`，断言弹窗回来且 status 正确。去掉归还逻辑时失败：`approval_pending` 为 `None` |
| B9 | judge 面板的四个字段（`goal_judge_records` / `judge_chat_log` / `judge_chat_input` / `judge_chat_pending` / `goal_judge_panel_open`）同时纳入 `SessionRuntimeState`（`capture` / `restore`），并在 `apply_session_resume_data` 的"换会话"分支（`!refreshing_current`）里清空。刷新同一个会话仍保留窗口与日志 | 新增 `a_session_switch_does_not_leak_the_judge_discussion`：在 A 上设置 panel open + pending + 草稿 + log + verdicts，resume 到 B，断言全部清空；再喂入 B 的**带正确 session_id** 的历史，断言不混入 A 的待答问题。去掉清空逻辑时失败：`A's log must not follow` |
| B11 | 删掉 `requeue_failed_prompt`（先标 `Queued` 再 `tokio::spawn` 一个丢弃错误与超时、还提示"delivering it now"）。改为：`mark_prompt_requeued`（只标行）+ `AsyncJobHub::spawn_prompt_queue_enqueue`（**受跟踪 job**，新 `JobChannel::PromptQueue` 与 `JobPayload::PromptQueueEnqueue`，payload 带回 text/images/idempotency_key）+ `apply_prompt_requeue_result`（成功才提示 "delivering it now as a new turn"；失败把行改回 `Failed`、把文本送回 composer/该会话 draft、push error 并给用户一条 system 说明）。顺带给 `PromptQueue` 通道补 label | 新增 `a_refused_requeue_hands_the_text_back`（stub 服务器拒绝 `session.prompt_queue`：断言 composer 拿回文本、行变 `Failed`、有 system 说明）与 `an_accepted_requeue_stays_queued`（接受：行仍 `Queued`、composer 保持空）。把 `apply_prompt_requeue_result` 的失败分支短路掉时失败：`left: "", right: "change course"` |

### 用量会计与附件上限（B6 B7 B19）

| # | 改动 | 验证（先红后绿） |
|---|------|------------------|
| B6 | `UsageService::record_labeled` 现在把所有桶归到**一套**语义：`semantics = self.input_includes_cache.or(usage.input_includes_cache)`（第一个声明语义的调用定调），累计前先 `usage.normalized_to(semantics)`；`last_step` 仍保留该次调用自己的原生桶与 flag；per-model 行同样写入归一化后的桶和该行 flag；`usage_events` 落盘行保持 provider 原生桶（store 是按 model 聚合、读取端用同样的启发式）。配合 B7 后 `total_consumed` 也一致 | 新增 `mixed_provider_sessions_keep_every_token`（Anthropic 2k input + 98k cache read，然后 OpenAI 5k；两种顺序都断言 `total_input_tokens() == 105_000`，并断言 flag 由第一次调用固定、`last_step` 仍是单次调用）与 `a_model_row_holds_one_provider_semantics`（同一 model 行的 fallback 调用折算进去）。去掉归一化时失败：`left: 7000, right: 105000` |
| B7 | `TokenUsage::normalized_to` 在 Anthropic→OpenAI 方向不再清零 `cache_creation` / `cache_read`：折进 `input_tokens` 后它们继续作为"已缓存的子集"存在。doc comment 写明"cached 属于 input 不等于 cached 不存在" | `delegated_usage_is_normalized_across_provider_semantics` 翻转断言：原来断言 `cache_creation == 0` / `cache_read == 0`，现在断言保留（3000 / 95400）且 `cache_hit_ratio(Some(true)) == 95400/101000`。把清零逻辑加回去时失败：`left: 0, right: 3000` |
| B19 | `save_workspace_attachment` 改为**先编码再落盘**：新增 `encode_attachment_png(image, max_bytes)`（PNG 编码进 `Vec<u8>` 并按**编码后**长度卡上限），落盘写这份字节，返回的 `bytes` 是**存盘文件**的长度。所以"存得下但 media_pipeline 读不回"不再可能 | 新增 `the_size_cap_applies_to_the_stored_encoding`（JPEG 输入：断言返回的 `bytes` == 磁盘文件大小，且与输入长度不同）与 `an_encoding_over_the_ceiling_is_refused`（把上限压到编码长度-1，断言报错文案含 "after PNG encoding"）。去掉编码后上限与 `bytes: encoded.len()` 时失败：`left: 741, right: 325` 以及上限断言不报错 |

验证汇总（全 workspace）：`cargo fmt --all -- --check` 通过；
`cargo clippy --workspace --all-targets -- -D warnings` 零告警；
`cargo test --workspace --all-targets` 2046 passed / 0 failed。

### 尚未处理

第十节 **B10、B12–B27、C（8 条待复核）、D（10 个恒真测试）** 仍在清单里。下一步建议：

- B10 B13 B14（keybindings 的 BackTab 翻译、async_jobs 的 dedicated spawn/重试与 busy notice 残留）
- B15 B16 B17 B18（runtime 的失败顺序、version_check 的固定 tmp 名、remote 的方法白名单与陈旧条目、SubagentStatus 的 Serde 路径）
- 其余 B / C / D（D 组随对应修复一起改成"会失败"的断言）

---

## 十四、第八批修复记录（第十节 B10 B13 B14）

### keybindings：弹窗自己的 BackTab（B10）

| # | 改动 | 验证（先红后绿） |
|---|------|------------------|
| B10 | ① `is_modifier_chord` 不再把 `code == BackTab` 算作可绑定和弦（`ctrl-shift-tab` 仍有 CONTROL，照旧可绑）；② `is_navigation_key` 加入 `BackTab`，`is_suppressible` 不再对裸 BackTab 特判返回 false —— 这样"移走 `plan_toggle` 就释放 shift-tab"真正成立；③ `resolve` 拆出 `resolve_in(key, modal)`：`modal` 为真时裸 BackTab 直接 `Pass`（翻译与抑制都跳过），`handle_key` 用 quit 对话框 / 删除确认 / 搜索面板 / judge 窗口 / plugin prompt 是否打开来算这个标志；④ 校验与安装同时放开"写回自己默认和弦"（`plan_toggle = "shift-tab"` 合法），但**别的动作**占用 `shift-tab` 会被拒绝并给出 "needs a modifier" 告警；⑤ 文档（`configuration.md` / `cli-and-tui.md`）同步：`shift-tab` 只属于 `plan_toggle` | 新增 `a_dialog_keeps_backtab_when_another_action_wants_it`（`fold = "shift-tab"` 必须被拒绝 + 弹窗始终拿到 BackTab，即使表里被硬塞了该绑定）与 `a_dialog_keeps_its_backtab_under_keybinding_overrides`（真跑 `handle_key`：quit 对话框的 BackTab 选中项移动、移走 `plan_toggle` 后弹窗仍能导航但会话里不再切 plan）。`moving_plan_toggle_leaves_backtab_to_the_dialogs` / `the_reserved_trio_cannot_move` 按新语义翻转断言。去掉修改后 3 个测试失败（`left: Suppress, right: Pass`、`the line is reported, not installed: []`） |

### async_jobs：陈旧通知与重试预算（B13 B14）

| # | 改动 | 验证（先红后绿） |
|---|------|------------------|
| B13 | ① `note_success` 除了清 `failure_streak` 也清该通道的 Error notice（成功的请求作废了它前一次的失败）；② 三个 dedicated spawn（`spawn_session_preview` / `spawn_session_resume` / `spawn_session_history`）补上与 `spawn_rpc_with_retry` 相同的"开头清理 Error notice"；③ `take_retryable_error` 增加代际守卫：`notice.generation < gens[channel]` 的陈旧通知先被剔除，任何漏了清理的路径也不会把用户带回旧请求；④ `push_error` 的 `retryable` 增加 `&& self.can_auto_retry(retry_count)`，超限后不再显示 `· r retry`（也就不会按下后报 "retry limit reached" 并再加一次 failure_streak） | 新增 `a_success_retires_the_previous_failure_notice`（A 的 resume 失败 → B 的 resume 成功 → 不得再提供重试）、`a_notice_from_a_superseded_generation_is_not_retryable`（代际守卫）、`a_dedicated_spawn_clears_the_previous_error_notice`；`a_failed_rpc_retries_with_its_own_method_until_the_cap` 与 `a_periodic_channel_cannot_reset_its_own_retry_budget` 按新语义翻转断言（超限后 `take_retryable_error()` 为 `None`、footer 不含 `r retry`，而不是"提供了再报错"） |
| B14 | `drain_job_results` 丢弃过期 outcome 之前先 `mark_done`（Busy notice 的唯一清理点在它里面）；`refresh_busy_notices` 保留逻辑改为"Busy notice 只有在对应 pending job 仍在且代际相同才保留"，成为兜底：任何漏了 `mark_done` 的路径，下一 tick 也会把过期的 "…" 提示扫掉 | 新增 `a_busy_notice_retires_when_its_job_is_gone`（gen1 建 busy notice → gen2 顶掉 → gen1 `mark_done` 后该 notice 必须消失；再手工塞一个无 pending job 的 busy notice，`refresh_busy_notices()` 后必须被扫掉） |

验证汇总（全 workspace）：`cargo fmt --all -- --check` 通过；
`cargo clippy --workspace --all-targets -- -D warnings` 零告警；
`cargo test --workspace --all-targets` 2052 passed / 0 failed。

### 尚未处理

第十节 **B12、B15–B27、C（8 条待复核）、D（10 个恒真测试）** 仍在清单里。下一步建议：

- B15 B16（runtime 的失败顺序与 `clamp_measured_to_current_history` 的 early-return、version_check 的固定 tmp 文件名）
- B17 B18 B20 B21（remote 方法白名单与陈旧条目、SubagentStatus 的 Serde 路径、loader 的静默忽略、bash 超时文案整数除）
- 其余 B / C / D（D 组随对应修复一起改成"会失败"的断言）

---

## 十五、第九批修复记录（第十节 B15 B16 B17 B18 B20 B21）

### 失败顺序与临时文件（B15 B16）

| # | 改动 | 验证（先红后绿） |
|---|------|------------------|
| B15 | ① `remove_plan_files` 返回 `anyhow::Result<()>`：`remove_file` 的 `NotFound` 是 no-op，其他错误带路径上报（`clear_plan_persisted` / `clear_persisted_plan` 两处 `?` 传播）；`sync_requested_plan_mode` 改成先 `load` 再 `clear` 再 `store(false)`，失败的清除不再消费 `plan_clear_requested`。② `undo_last_turn` 把 `persist_undo_journal()` 挪到**恢复文件之后**，且返回 `Result`（`trim_undo_stack` / `invalidate_undo_message_indices` 显式 `if let Err` 记日志）；写 journal 失败时把 checkpoint 推回 `undo_stack` 并上报，undo 可重试。③ `clamp_measured_to_current_history(history_shrank: bool)` 换成显式参数：`undo_last_turn` 与 `restore_keeping_user_message` 各自比较 truncate 前后的 `messages.len()` 传入。只有真的截断了才 `clear_last_step()` + `persist_usage()`；早退条件从 `!needs_clamp && !had_last_step`（有测量时永不成立）改成 `!needs_clamp && !history_shrank` | 新增三个测试：`a_plan_file_that_cannot_be_deleted_is_an_error_and_stays_pending`（目录占位使删除失败 → `clear_plan_persisted` 报错、`sync_requested_plan_mode` 报错且 `plan_clear_requested` 仍为 true、清除障碍后重试成功并消费请求）、`undo_reports_a_journal_that_cannot_be_rewritten`（目录占住 `undo.jsonl` → `undo_last_turn` 报错且 checkpoint 留在栈上）、`a_restore_that_rewinds_nothing_keeps_the_measurement`（`clamp(false)` 保留 700，`clamp(true)` 清零并落盘）。撤掉修复后三个都失败 |
| B16 | `save_cache` 抽出 `write_atomic(path, body)` + `unique_tmp_path(path)`：临时文件名改为 `<stem>.<pid>-<nanos>-<seq>.tmp`（进程内 `AtomicU64` 计数器保证同纳秒也不撞），写失败/rename 失败都清理 tmp；删掉 `#[cfg(windows)] remove_file(&path)` 分支（`std::fs::rename` 在 Windows 上就是 `MoveFileEx` 带 `MOVEFILE_REPLACE_EXISTING`，先删反而开了无缓存窗口且 rename 失败会连旧文件一起丢） | 新增 `the_atomic_replace_uses_a_unique_temporary_name`：两次 `unique_tmp_path` 必须不同、与目标同目录、扩展名 `tmp`、名字不是 `version_check.json.tmp`；两次 `write_atomic` 后目标仍是完整 JSON 且目录里没有残留 `.tmp`。把名字改回固定值时失败：`two writers must not share a temporary file` |

### 白名单、Serde 路径、静默忽略与文案（B17 B18 B20 B21）

| # | 改动 | 验证（先红后绿） |
|---|------|------------------|
| B17 | `SESSION_SCOPED_METHODS` 补入 `sessions.fork` / `sessions.archive` / `sessions.delete` / `sessions.discard` / `sessions.rename` / `ps.list`（都带 `session_id`，必须在拥有该会话的服务器上执行），删掉 7 条已无 dispatcher 分支的陈旧条目（`session.close` `session.context` `session.summary` `goal.set` `goal.cancel` `goal.complete` `goal.judge.chat`），doc 注释写明双向约束 | 新增 `every_allowlisted_method_is_answered_by_the_dispatcher`：读 `include_str!("main.rs")`，对白名单每一项要求在 dispatcher 里有一行同时含 `"<method>"` 与 `=>`；再断言 6 个新方法与 7 个陈旧条目的状态。把白名单改回原样时失败（陈旧条目找不到 dispatcher 分支） |
| B18 | `SubagentStatus` 去掉 derive 的 `Deserialize`，手写 `impl Deserialize` 调 `from_wire`：未知字符串落到 `Unknown` 而不是整个记录解析失败 | 新增 `the_typed_path_reads_an_unknown_status_as_unknown`：`"paused"` 解析为 `Unknown`、完整 `SubagentState`（`status: "paused"`）仍能解析、序列化仍是 `"unknown"`、六个变体 serde 往返一致。恢复 derive 时失败：`an unknown status must not fail` |
| B20 | ① `DisabledState::load` 与 `PersistedApprovals::load` 不再用 `path.exists()` 判存在：改成匹配 `read_to_string` 的 `ErrorKind::NotFound`（唯一"空"答案），其余错误带路径上报；`DisabledState::load_from` 新增以便测试。② `load_config_inner` 的配置存在性改用 `fs::metadata`，`NotFound` 才是"没配置文件用默认值"，其他 metadata 错误直接返回。③ `load_config_inner` 里 `if let Ok(disabled) = DisabledState::load()` 改成 `?` 并附上"修好或删掉该文件"的上下文——坏掉的 disable sidecar 以前被当成"什么都没禁用"。④ `probe_workspace_dotenv` 抽出 `probe_workspace_dotenv_content`：TOML 形状的旧 `.env` 现在真的 `toml::from_str` 解析，不再只看有没有一行以 `[` 开头 | 新增四个测试：`a_broken_disable_sidecar_is_an_error_not_an_empty_list`（缺文件为空、坏 TOML 报错含文件名、目录报错、"文件当目录"的 ENOTDIR 路径也报错，并且 `read_config_without_side_effects` 也失败）、`a_broken_approval_sidecar_is_an_error_not_an_empty_list`（同规则的 approval sidecar + ENOTDIR 路径）、`a_config_path_that_cannot_be_inspected_is_an_error`（`<file>/config.toml` 先断言 `exists()` 为 false，再断言 `read_config_without_side_effects` 报错且消息含 "inspect config"）、`a_broken_toml_shaped_dotenv_is_reported`（含 `[` 的坏文件报 "does not parse"，正常 dotenv 仍通过、坏 dotenv 也报错）。四处修复各自撤掉后对应测试都会失败 |
| B21 | 新增 `format_timeout(timeout_ms)`：<1000ms 显示 `250ms`，整秒显示 `30s`，其余 `1.5s`；两处超时文案（远程/SSH 停止等待、本地 kill）都改用它，不再 `timeout_ms / 1000` | 新增 `a_sub_second_timeout_is_not_reported_as_zero_seconds`：直接断言各种取值的输出、断言没有以 `0` 开头的输出、并断言源码里 `format_timeout(timeout_ms)` 恰好出现 2 次（needle 运行时拼装，避免自匹配）。改回整数除法时失败：`left: 0, right: 2` |

验证汇总（全 workspace）：`cargo fmt --all -- --check` 通过；
`cargo clippy --workspace --all-targets -- -D warnings` 零告警；
`cargo test --workspace --all-targets` 2063 passed / 0 failed。

### 尚未处理

第十节还剩 **B12、B22–B27、C（8 条待复核）、D（10 个恒真测试）**。下一步建议：

- B12（三处"查询结果归属"：git 徽标按 workspace、input_history 按会话、judge/审批类）
- B22–B27（C 组待复核 8 条，需要先在真实路径上验证是否成立）
- D 组 10 个恒真测试（随对应修复一起改成会失败的断言）

---

## 十六、第十批修复记录（第十节 B12 B22–B27 B29 + D 组 10 个恒真测试）

第十节的收尾批次。B 组是本轮最后八条待复核项，D 组是十个"改掉生产代码也照过"的测试。
每条修复都做了翻转验证：先临时撤掉修复确认测试变红，恢复后确认变绿。

### B12 查询结果归属（git 徽标 / input_history）

| 改动 | 验证（先红后绿） |
|------|------------------|
| ① `JobPayload::GitStatus { workspace, result }` + `DedicatedPayload::GitStatus` + `AsyncJobHub::spawn_git_status(requester, workspace)`：`workspace.git_status` 的回复现在**带着它查询的 workspace** 回来，不再是通用 `Rpc` 载荷（通用载荷只有 channel，说不出是哪个仓库）。重试路径（`DedicatedPayload::from_request`）也补了 `GitStatus` 分支，否则 `r` 重试会把回复降级成 `Rpc`，没有 arm 认领。② `apply_git_status` 拆成 `apply_git_status_for(workspace, data)`：workspace 不等于当前 `effective_workspace()` 时**丢弃**，既不写 badge 也不写 `git_badge_fetched_at`（写 TTL 才是真正的伤害——5 秒内不再纠正）；采纳时同时写 `git_badge_workspace`。③ 新增 `AppState::reload_input_history()`，`apply_session_resume_data` 在采纳 `working_dir` 之后调用。 | 新增 `a_late_git_badge_for_another_workspace_is_dropped`（A 的探针在飞 → 切到 B → A 的回复落地：badge 仍为 `None`、TTL 仍为 `None`；随后 B 的回复被采纳且记录了它描述的 workspace）、`switching_sessions_reloads_the_input_history_of_the_new_workspace`（在两个 workspace 各写一条历史 → resume 到另一个 → `input_history` 换成新 workspace 的）。撤掉 workspace 比对后第一个失败；撤掉 `reload_input_history()` 调用后第二个失败 |

> 注：`enqueue_git_status_poll` 的 pending 判断仍按 channel，注释已如实写明（见 B29）。
> 审查里的 ③（"judge/审批类同理"）已在此前的 B8 / B9（第十三节）修掉：`approval_pending` /
> `question_pending` 纳入 `SessionRuntimeState` 并在 resume 失败时归还，judge 面板的五个字段
> 在换会话时清空，这里不再重复。

### B22–B27 C 组六条待复核 → 复核后确认成立并修复

| # | 改动 | 验证（先红后绿） |
|---|------|------------------|
| B22 | `probe_workspace_dotenv` 抽出 `probe_workspace_dotenv_at(path)`，让解析能对着 fixture 测而不用改进程工作目录。测试改为：断言 fixture 的 `.env` 被解析返回、断言没有注入进程环境变量、断言坏 dotenv 报错；并补了迁移证据——正常 `load_config` 会在旧 schema fixture 旁留 `.bak`，只读路径不留，所以"没留 `.bak`"是跳过了迁移的**正面**证据 | `the_read_only_config_read_has_no_side_effects` 改完后把 `read_config_without_side_effects` 的 `allow_side_effects` 翻成 `true` → `a diagnosis must not rewrite the config file`（文件被迁移成 `balance_model` + `config_schema_version = 2`） |
| B23 | `AgentEvent::UsageUpdate` 的 `model` 不再被 `..` 忽略：`TurnUsageSample.model = model.or_else(\|\| self.state.model_alias.clone())`——fallback 接管时按实际调用的模型计价，老服务端不传时回落到会话别名 | 新增 `a_turn_sample_records_the_model_that_actually_ran`：`model: Some("fallback/model")` 时样本必须是它，`model: None` 时才是别名。改回 `self.state.model_alias.clone()` 后失败 |
| B24 | `Keybindings::from_overrides` 按 `ACTIONS` 顺序遍历 override 而不是按 `HashMap` 迭代顺序，冲突的胜者确定是表里靠前的 action；`validate_overrides` 也按 action 名排序后再报错（第一个错误不再随进程变）。补齐了缺失的检查：`plan-toggle` 与 `plan_toggle` 归一成同一 action 时现在报 "bound twice" | 新增 `a_contested_chord_resolves_the_same_way_every_time`（`search`/`fold` 争同一 chord，两种插入顺序都得到 `SearchOpen`，且败者不占任何 chord；换回遍历 `overrides` 时失败：`right: Some(SearchOpen)`）、`the_same_action_bound_twice_is_reported`（两种拼写同时出现报错含 `plan_toggle`，单一拼写通过；去掉重复检查时 `unwrap_err()` 拿到 `Ok`） |
| B25 | `history_key` 改成单射转义：`_`→`__`、`/`→`_s`、`\`→`_b`、`:`→`_c`。旧 `.replace(['/','\\',':'], "_")` 让 `/tmp/project_a/b` 与 `/tmp/project/a_b` 共用一个历史文件。**兼容**：`load_in_dir` 读不到新键文件时回落到 `legacy_history_key` 的旧文件，所以升级不丢已有历史，下次 `save` 写新键 | 新增 `two_workspaces_never_share_a_history_key`（六对路径必须两两不同键 + 同路径同键 + 键里不含分隔符；换回 `.replace([...], "_")` 时失败：`right: "_tmp_project_a_b"`）、`an_older_history_file_is_still_read`（旧键文件里的一条历史能被读到，`push` 后写入新键且两条都在） |
| B26 | `session_working_dir_for` 返回 `Result<PathBuf, (i32, String)>`：会话既不在 live map 也不在 store 时返回 `-32602 Session not found: <id>`，不再回落 `std::env::current_dir()`（那是**服务器进程**的 cwd，相对 `/add-dir ../sibling` 会按用户从没指定的目录解析）。两个调用者（`session.shell`、`session.add_dir`）都 `?` 传播 | 新增 `an_unknown_sessions_working_dir_is_not_the_server_cwd`：未知会话返回 `-32602`、消息含会话 id、且**不等于**进程 cwd。改回 `current_dir()` 后失败：`an unknown session has no workspace to guess: "<进程 cwd>"` |
| B27 | ① 新 trust 面板在 raw 模式下每行用 `write_row` 发 `\r\n`（裸 `\n` 不回到第 0 列，行会从上一行结尾列开始，整块面板斜着糊）。② 标签换行宽度从 `inner - 4` 改成 `inner - LABEL_PREFIX_COLS`（前缀 `"> 1  "` 与续行 `"     "` 都占 5 列），末尾字符不再被面板硬截断 | 新增 `a_raw_mode_row_returns_to_column_zero`（两行输出必须逐字节是 `…\r\n…\r\n`，且没有任何裸 `\n`）、`a_wrapped_choice_label_keeps_every_character`（20 列面板让两个标签都换行 → 剥掉边框、按五列前缀把续行拼回标签，与原文逐字符比对 allow/deny 两个标签）。把 `\r\n` 改回 `\n` → `left: "│ hello │\n│ world │\n"`；把 `LABEL_PREFIX_COLS` 改回 `4` → `the wrapped allow label must survive whole (got "Trust this  ")` |

### B29 注释与实现不符（七处）

| 位置 | 改成 |
|------|------|
| `keybindings.rs:75-78` | 原文说 `Ctrl-J` 故意不在表里，但 `judge` 默认就是 `ctrl-j`。改为如实描述：`Ctrl+J` 在没有 goal 时插入换行、有 goal 时是 judge 开关，`handle_key` 决定用哪个；列进表是为了让 judge 窗口能改键，换行行为不受影响。同时把"shared by two behaviours (…, Ctrl-J)"从排除名单里去掉 |
| `keybindings.rs:494-496` | 原文说"只有修饰键和弦可被抑制"，但 `PageUp`/`PageDown` 现在也可抑制。改为引用 `is_suppressible`：修饰键和弦或导航键可抑制，普通字符与裸 `Enter`/`Esc` 永不被抑制 |
| `keybindings.rs:505-511` | 原文说归一化事件与 handler 匹配；实际 `emulate_event` 会把被 shift 的字母大小写**还原**（`handle_key` 靠 `z`/`Z` 区分 undo/redo）。补注：所以 emulated redo 不是 `chord_slot` 的像，且这是有意的 |
| `app.rs:2877-2879` | 原文说按 workspace 判 pending，实际按 channel。改为如实描述这个近似：in-flight 的 `git_status` 会连带压掉新 workspace 的一次 tick，但因为回复带着 workspace 且不再当前时被丢弃，下一个 tick 就会为新 workspace 发起查询 |
| `app.rs:12117-12118` | 原文说"保留未确认的投递错误"，实际只保留尾部 `User`。改为：只保留仍在等待回复的尾部用户消息，服务端列表对其余一切有权威，本地 `JudgeChatEntry::Error` 不搬过来 |
| `file_complete.rs:228-236` | `RankedItem::cmp` 的注释方向写反（"Greater = worse"）。改为 "Greater = *better*"，并写明堆是 `Reverse<RankedItem>` 的 max-heap，`pop` 弹出的是最小的 `RankedItem`（最差候选） |

### D 组 10 个恒真测试

| 测试 | 改成 | 翻转验证 |
|------|------|----------|
| `a_queued_prompt_that_could_not_start_is_retried` | 已在 A 组批次（`c757b91`）改成统计份数并 `assert_eq!(copies, Ok(1))` | A 组已验 |
| `an_oversized_payload_is_refused_before_decoding` | fixture 从 `"A".repeat(...)`（**是**合法 base64）换成 `"!".repeat(...)`（非 base64）：现在两条路径（解码前长度检查 vs 解码器报错）给出不同错误，天真的实现会报 `not valid base64`。断言含 `input limit` 且**不含** `not valid base64` | 删掉 `trimmed.len() > MAX_ATTACHMENT_BASE64_LEN` 那段 → `left: "attachment is not valid base64: Invalid symbol 33, offset 0."` |
| `a_large_directory_keeps_the_ordered_top_of_the_listing` | 原测试保留（它测的是顺序稳定），注释注明它看不见"有界堆"；新增 `the_bounded_heap_ranks_the_same_way_as_a_full_sort`：2000 项混合目录/文件，对 `limit ∈ {1,5,17,64}` 直接把 `BinaryHeap<Reverse<RankedItem>>` 的淘汰结果与全量排序比对 | 把 `RankedItem::cmp` 的 label 比较方向反过来 → `limit 1: left: ["pre0995/"] right: ["pre0003/"]` |
| `granted_dir_is_a_usable_cwd_in_workspace_mode` | 补一段：不止断言 resolver，还断言 `command_for_session(...)` 建出的 `Command` 的 `get_current_dir()` 就是授权目录（unix 下）——A1 就是"只有 resolver 用授权策略、真正执行的那份没用" | A 组批次已验（前台 Bash 路径） |
| `granted_dirs_skip_sensitive_paths` | fixture 自建 `<tmp>/.ssh`（原来读 `~/.ssh`，不存在就静默 return，CI 上什么都没断言）；并断言同一批里的普通目录**确实**被授权（前提校验），再逐个验 `.aws`/`.gnupg`/`.docker`/`.kube` | 删掉 `with_granted_dirs` 里的 `sandbox_path_problem` 判断 → `a credential directory must not become a sandbox grant: [.../.ssh, .../ordinary]` |
| `the_default_selection_is_the_narrow_choice` | 生产默认值从循环里的字面量 `let mut selected = 1usize;` 提成 `fn default_selection() -> usize`，测试断言这个**生产函数**返回 1，再用它布局并断言 deny 行带 `>`、allow 行不带 | 把 `default_selection()` 改成 `0` → `right: 1` failure |
| `concurrent_enqueues_keep_every_prompt` | `#[tokio::test(flavor = "multi_thread", worker_threads = 8)]` + `Barrier(16)`：16 个任务同一瞬间入队；断言长度 16 **且** 文本去重后仍 16（不许重复或替换） | 多线程 + barrier 后才真正交错 |
| `a_full_prompt_queue_is_refused_instead_of_growing` | 字节上限改到**新会话**（`queue-bytes`）上测：满队列上先命中条数检查，接受任一错误就放过了缺字节上限的实现。现在只接受 `payload limit`，并断言被拒后队列长度 0（无半成品） | 满队列分支先断言条数 == `PROMPT_QUEUE_MAX_ITEMS`（前提），再在空队列上验字节上限 |
| `the_attachment_cap_matches_the_media_pipeline` | 不再把常量与再写一遍的字面量比：`include_str!("../../kkagent-core/src/media_pipeline.rs")`，断言该文件同时含 `max_image_bytes` 与由 `MAX_ATTACHMENT_BYTES` 算出的 `N * 1024 * 1024` 表达式 | 把 `MediaLimits::default().max_image_bytes` 改成 `10 * 1024 * 1024` → `the media pipeline's image cap must agree with MAX_ATTACHMENT_BYTES (20971520 bytes)` |
| `the_untrusted_git_environment_nulls_every_global_source` | 不再分别断言"某个 `KEY_*` 是 core.fsmonitor"和"某个 `VALUE_*` 是 false"：按 Git 的读法解析——读 `GIT_CONFIG_COUNT`，对 `0..count` 每个索引要求 `KEY_i` 与 `VALUE_i` 都存在并配对成 `(key, value)`，再断言没有任何 `KEY_{count}` 落在计数之外。之后才在配对表上验 `core.excludesFile`/`core.attributesFile`/`core.fsmonitor`/`core.hooksPath`/`credential.helper`，以及 `GIT_CONFIG_SYSTEM`/`GIT_CONFIG_GLOBAL`/`GIT_CONFIG_NOSYSTEM` | 把 `GIT_CONFIG_COUNT` 从 `count + 3` 改成 `count + 2` → `an entry beyond GIT_CONFIG_COUNT=4 is ignored by Git: [...]` |

验证汇总（全 workspace）：`cargo fmt --all -- --check` 通过；
`cargo clippy --workspace --all-targets -- -D warnings` 零告警（修掉一处 `map_identity`）；
`cargo test --workspace --all-targets` **2074 passed / 0 failed**。

### 第十节至此全部处理完毕

- **A 组** 4 条（已复现回归）：第十一节
- **B 组** 21 条：第十二节（B1–B5）、第十三节（B6 B7 B8 B9 B11 B19）、第十四节（B10 B13 B14）、第十五节（B15 B16 B17 B18 B20 B21）、本节（B12）
- **C 组** 8 条（待复核）：B28 第十一节，B22–B27 B29 本节
- **D 组** 10 个恒真测试：本节

第四节记录的"四次修复 commit 的独立审查"清单到此清空：本文档记录的所有条目
（一至三节 + 第十节 A/B/C/D）都已修复并带翻转验证的回归测试，没有遗留项。
