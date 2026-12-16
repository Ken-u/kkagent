# 未合并提交审核报告

- 范围：`main` 相对 `origin/main` 未推送的 **32 个 commit**（80 文件，+16364 / −5690）
- 方式：12 个只读代理按主题分层审查，高危项由主会话逐条代码复核
- 基线：`cargo check --workspace --all-targets` 通过，无 error / warning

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
