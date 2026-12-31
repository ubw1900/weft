# 原生协作验收记录

## 协同分析（Investigate）

在 Team 设置中选择「协同分析」。默认的「仅本轮输入」不挂载原项目，成员共用本轮协作记录目录下的 `scratch` 作为工作目录。也可选择受信任的本地项目目录，成员直接读写同一目录。两者都不需要文件隔离后端，不创建项目基线。工具写入立即生效，停止协作不会撤销修改。`/team <问题>` 仍可单次选择「协同分析 · 仅本轮输入」，不改变后续消息的模式。

工作目录不是访问边界。成员使用内置 Agent（`write`）的工具配置与原生权限规则，支持按权限访问目录外路径。`terminal`、`search_web`、`fetch` 和 MCP 默认启用，可在设置中关闭。成员复用主会话的 MCP 客户端，服务端工作目录不随成员切换。不开放 `create_plan`、`update_todos`、`spawn_agent` 和代码交付的预览服务、检查凭证工具。`low_cost_code_search` 仍只检索成员项目。

可明确添加文件、选区或目录。目录只传路径，不递归发送文件。输入、附件、工作目录上下文及工具结果可能发送至所选模型。成员不继承原始聊天历史。主会话生成或重试分析答复时，只使用本轮消息和报告，不带入旧对话或项目上下文；个人系统指令仍然生效。

私有草稿是保存在本机 `runs.db` 中的文本笔记。`delm_note` 只操作本人笔记，`delm_publish` 分享不可变副本，`delm_apply` 不覆盖同名的不同正文。成员应使用 `delm_lock` 协调共享文件、有状态工具或报告章节的使用。锁只在本轮团队内有效，不会锁住实际文件、外部进程或授予权限。

成员以 `branch_done` 结束自己的分支。出现新任务或反驳时可再次唤醒，全部分支收口后由一位成员汇总。点击「立即收敛汇总」会等待活跃轮次到达边界，再单独列出未完成事项。补充需求会撤销提前汇总。仅输入模式需显式选择「继续上轮」才会共享此前的分析简报。

在「详情与操作」选择「导出分析报告」可在项目与协作存储区以外的新目录得到 `report.json`，包含本版结论、线索、复核、公开笔记和汇总者明确选入的笔记，不包含其他私人草稿。导出的内容并非脱敏诊断信息。导出不包含 `scratch` 中的文件。分析结束时不自动合并代码，也不生成或复用交付检查凭证。

## 代码交付（Deliver）：对照 DeLM Pi 0.4.0，待实机验收

对照 Pi 的 `hosts/pi/extensions/delm.ts`、`hosts/pi/lib/protocol.ts`、`plugin/worker.md` 和共用的 `src/claude/controller.rs`、`src/board`。Weft 使用原生 Agent 会话、权限系统、工具调用和本地任务板，不依赖 Pi、RPC 子进程或额外 MCP 服务。

在可确定目标根时，`/team <任务>` 可启动单次协作，不会让此后的普通消息自动发给团队。也可通过协作设置启用持续模式。默认两名成员跟随主模型及推理设置，可选 2–4 人和不同模型。全员与主会话模型一致时默认继承本次请求之前的原生消息历史，不复制活动工具或授权。异构团队不自动继承；手动选择的历史正文只用于本次请求，选空即不共享历史。当前任务、附件和已批准计划另行传递。

所有成员会话先准备就绪，首轮只向成员 1 发送拆分请求。首个共享任务一经发布，其他成员就可加入，无需等待认领或全部拆分完成。用户补充需求、成员 1 提前结束首轮或等待达到 40 秒时也会放行。其他成员先查看看板；若仍为空，由成员 2 补充分工。首次拆分不指定主线负责人或集成人，后续成员自主发布和认领任务。

成员用 15 个 `delm_*` 工具协调工作。任务按未完成标题去重，认领后按版本修改、拆分、交接和完成；依赖指向已发布的贡献。集成是临时职责，同时只能有一个有效认领。成员应在实质工作前认领，尽早发布并导入兼容贡献，但不以认领作为普通工具的权限开关，也不强制登记引用、自动补建集成任务或要求二次签字。

`delm_complete` 声明整个请求的结果。`partial` 继续推进；`waiting` 按指定任务、成员的新发布或可用工作唤醒；`blocked` 不自动重启。漏交声明提醒一次。没有生产者时，每个等待成员每版有一次恢复机会，仍不能推进就停止并保留原因。异常结束释放未完成认领。运行中的普通文字和 `/team <补充>` 都会推进需求版本，撤回候选、旧声明及检查复用资格，不重开已完成任务。成员在原生轮次边界接收更新，收尾期间普通输入进入主会话队列。

首位提交当前版本 `complete`、正常结束且有最终文字回复的成员提供候选。只交付该成员工作区，必要的同伴贡献须先导入，不要求看板清空。未解决的授权或问题会暂缓冻结。主会话自动接收成员摘要、实际文件回写、检查和清理状态，按需读取缺页。仅完整交付且运行时标记 `verification_required=true` 时，主会话才可在原权限内针对合并或依赖差异核对原项目；验证终端逐次确认。汇总重试不重启成员或恢复项目访问权限。

协作不要求安装 Git，也不读取仓库管理数据。项目中生效的 `.gitignore` 只作为文本规则，叠加 Zed 私有文件和扫描排除设置；不识别索引中被强制跟踪的例外或未初始化的子模块。只捕获已落盘内容，创建一次私有基线，再从基线创建 2–4 个独立成员视图。不能用 Git worktree、共享可写硬链接或每成员全量复制兜底。

| 平台 | 按实际目录探测的后端 | 待验收 |
| --- | --- | --- |
| Windows | ReFS 块克隆、NTFS ProjFS | 跨卷选择、组件启用前后、占位读写和恢复、原生 ARM64、拒绝未知联接 |
| Linux | Btrfs 私有子卷、ZFS 私有数据集、FICLONE、内核或 FUSE OverlayFS | 无挂载权限、上层独立、删除与重命名、卸载和重接 |
| macOS | APFS clonefile、ZFS | 目录克隆、执行位、原子交换及卷不支持的路径 |

只在存在可用根时显示协作启动入口。只有 Windows 确认 `Client-ProjFS` 禁用且没有其他可用候选时才提示管理员在 PowerShell 执行 `Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS -NoRestart`；若返回 `RestartNeeded: True` 才需要重启电脑。Zed 不自动提权。

三端均通过原生 `terminal` 执行经授权的前台命令。`checks` 引用本成员当前需求版本的真实命令 ID，可如实记录失败；取消、超时、信号终止或缺少退出码不能作为完成证据。共享检查先用 `delm_check_begin` 捕获文件，再执行命令，用 `delm_check_finish` 结算在快照之后启动的命令。`shared_checks` 只能复用成功且声明输入未变的收据，冻结和交付时再核对。收据不证明未列入的输入或外部环境。

共享预览由宿主启动和停止。Windows 需要 PowerShell 7，使用 Job Object；macOS 和 Linux 使用独立进程组、`/bin/sh` 和系统安装的 `lsof`。缺少所需工具时不开启共享预览，不影响普通终端检查。就绪和共享检查要核对服务代次、输入、监听进程与唯一回环端口；Unix 还检查监听进程的工作目录。文件视图和进程生命周期管理都不是文件系统或网络沙箱，禁止自行脱离受管进程组。

项目锁、运行数据库、冻结候选、原件与归档保存在 Weft 数据目录的 `ai/collaboration` 下。基线和成员工作区在该目录下的 `.weft-isolation-<UUID>` 中。交付使用 `diffy` 三方文本合并和逐文件原子操作，不保证整批事务性。核对、导出不重放写入或命令。

`artifacts` 应列明请求的生成文件或目录，纯源码用 `[]`。可显式交付被忽略的新产物，但不能覆盖未捕获的原文件或绕过私有、敏感和扫描排除规则。若候选工作区有未纳入交付的非缓存忽略项，保留工作区供人工核对，不自动导出忽略项；若同时省略了 `artifacts`，即使源码已回写，也不报告完整交付。

取消或执行失败时，确认成员和受管进程停止后，先校验并归档成员差异，再回收基线和成员工作区。遇到未纳入归档的路径、未保存修改或归档失败时保留现场。异常中断的协作需先核对并结束，再从协作历史选择“回收临时工作区”；已归档但删除中断的记录也可重试。手动回收会丢弃忽略项、私有文件和依赖环境，不删除恢复记录、交付原件和差异归档。仅回收有归属记录的工作区，不扫描删除同名目录。

本次仅做静态核对。待授权后验证单次启动与持续模式、同模型历史和异构共享、更新与唤醒、声明及收据失效、忽略产物保留、主会话交接；在真实系统验证可用和不可用两条路径、成员互不串写、并发修改、恢复与清理，记录 2/4 成员耗时、复制字节及投影读取量。定向命令：`cargo test -p agent -p agent_ui --lib -- collaboration`、`./script/clippy -p workspace_isolation -p agent -p agent_ui -p project -p worktree -p tgrep`。涉及原生文件视图的用例需要测试目录所在卷具备相应后端。

## 历史验收（旧实现，不适用于本次迁移）

以下为移除独立审批前的验收记录，新交付流程尚未复验。此前 Windows 定向验收通过 18 项（`agent` 10 项，`agent_ui` 8 项）。模型请求使用模拟供应商；文件与 Git 操作使用临时目录和独立仓库。未连接真实模型、未启动预览服务，未运行全量测试或复验 Clippy。原版路径以 DeLM 0.4.0 仓库为根，原生路径以 `crates` 为根。

复验命令：`cargo test -p agent -p agent_ui --lib -- collaboration test_generic_tool_permissions_attach_to_existing_tool test_generic_subagent_permissions_are_visible_and_session_scoped test_compaction_uses_configured_compaction_model test_concurrent_subagent_loads_create_one_thread_view test_message_editing_regenerate`

此前已验证：

- 工作模型只使用自身压缩历史，关闭子代理后不再发起请求，目录附件不读取私有正文，项目规则加载等待支持停止和超时。
- 历史消息中的 `/team` 不回退对话，普通重发仍可用。工具卡片上的授权选项和子代理取消可点击；四次注册再释放临时会话后，子视图和线程的弱引用均失效。
- 两个成员竞争任务只有一次认领成功。模拟多文件导入中断、原件已移至备份、目标被另行修改及同键重试；模拟旧版准备记录缺少目录后重新启动。
- 基线跳过排除目录并保留 Git 跟踪文件。冻结后撤销主会话写权限或命中带项目名前缀的拒绝规则，目标正文保持不变。允许后验证差异回写。旧版干净分支的自动提交验收结果不适用于当前流程。

| 行为与对照 | 原生接点 | 静态核对与尚缺的运行证据 |
| --- | --- | --- |
| 普通两轮后通过 `/team` 切换 | `agent_ui/src/conversation_view/thread_view.rs` 的 `send`、`send_impl`、`interrupt_and_send` | 原生会话按完整命令词本地分流；还需覆盖多行、附件、忙碌、取消、恢复普通发送和外部同名命令。 |
| 协作期间补充需求；`hosts/claude/hooks/delm.js` | `agent_ui/src/conversation_view/thread_view.rs`、`agent_ui/src/collaboration_view.rs`、`agent/src/collaboration.rs` | 原主会话的普通文字走与面板相同的需求更新流程，不进入主模型队列。斜杠命令、历史重发、已有队列和交付报告不转发。附件和引用需改为纯文字，提交失败保留草稿；停止、冻结、交付和恢复期间正常对话。待复验并发收尾、等待唤醒和草稿保护。 |
| 主会话请求前缀 | `agent/src/thread.rs` 的 `build_completion_request`、`render_system_prompt`、`code_mode_catalog`、`context_breakdown`、`build_compaction_request`、`prompt_cache_key` | 普通线程没有协作绑定。主线程工具来自原有配置，缓存键取首条用户消息标识。尚未比较供应商实际序列化后的工具顺序、描述、参数、系统提示、历史前缀或读写用量。未返回的用量必须记为未知。 |
| 工作会话隔离；`tests/worker_policy.rs` | `agent/src/collaboration/sessions.rs`、`tools.rs`、`agent/src/agent.rs` | 独立项目、模型、活动会话和工具白名单；工作线程固定 15 项协作工具，只有工作成员接收显式共享的历史。检查模型声明的能力不代表账户可用；未验跨模型历史、授权撤销、关闭侧栏和多窗口。 |
| 基线、板、调度与传输；`src/workspace/prepare.rs`、`src/board/tests.rs`、`tests/runtime.rs` | `agent/src/collaboration.rs` 及 `collaboration/{workspace,board,scheduler,exchange}.rs` | 私有基线、暂存层、成员独立工作树、版本化认领、发布和按路径导入。基线、索引、传输、候选冻结和差异导出使用原项目私有路径及扫描排除规则。成员主动报告阻塞和执行失败时均释放未完成的任务。链接和重解析点保守拒绝。需实测 2–4 人交错更新、依赖等待、可重放导入、权限变化和磁盘漂移。准备预算尚不能强制中断单次阻塞的 Git 子进程。 |
| 检查和预览；`src/board/checks.rs`、`src/services.rs` | `agent/src/collaboration/{checks,managed_process}.rs` | `COMMAND_ISOLATION_VERIFIED` 默认为 `true`。检查与预览进程使用普通 `terminal` 的允许、确认和拒绝规则。命令从成员目录启动，过滤常见敏感环境变量并拦截显式指向原项目或其他成员工作树的路径。作业对象只管理进程生命周期，不能限制脚本实际访问的文件和网络。需验证命令授权、输入变化、真实退出、服务分配端口、监听归属、失效及转交。 |
| 结果选择与交接；`src/workspace/output.rs` | `agent/src/collaboration/candidate.rs`、`agent_ui/src/collaboration_view.rs` | 集成人声明完成后冻结候选，绑定需求版本、基线、文件清单和检查凭证，直接进入程序校验。交付结果自动发回原主会话，繁忙时排队；需复验交付失败、停止、模型切换和草稿保留。 |
| 仅回写文件差异；`src/workspace/delivery_tests.rs` | `agent/src/collaboration/{candidate,delivery}.rs` | `WINDOWS_DELIVERY_VERIFIED` 默认为 `true`。Windows 上，冻结版本、检查凭证和写入权限复核通过后逐文件回写，不在原仓库暂存、提交或快进分支。交付前后核对分支、HEAD 和暂存区。协作内部 Git 命令禁用钩子，基线快照仅在私有仓库创建。临时文件位于目标文件旁，冻结原件保存在恢复区。设置和代理技能拒绝自动交付。仍需复验干净仓库的未暂存变化、已有暂存内容保留、相关窗口未保存缓冲区、真实根和文件身份、覆盖冲突、文件占用、旧句柄晚写与分阶段重启。 |
| 交付后验证；`src/workspace/{output,delivery}.rs` | `agent/src/collaboration/{candidate,delivery}.rs` | 已交付的并发合并、依赖清单变化、集成人工作树中省略的 `node_modules` 或 Python 虚拟环境任一非空时，`verification_required` 为真。主会话收到验证判定、各类路径（每类前 32 项）及 `cleanup_complete`；仅在用户授权范围内验证。尚未实测混合依赖、忽略规则及并发文本合并。 |
| 停止、恢复和查看；`docs/product-reliability-verification.md`、`docs/support.md` | `agent/src/collaboration/recovery.rs`、`agent_ui/src/collaboration_view.rs` | 交付成功先持久化结果，确认停止、校验目录身份、保存可导出的成员差异后，依次清理本次工作树和基线副本。保留运行历史、基线清单、冻结文件及差异对象。交付失败、取消或恢复时不清理已执行的工作树；清理中断不自动重写原项目或继续删除。旧记录仍可从保留的工作树导出。尚未实测文件占用、差异归档与导出、分阶段崩溃恢复和磁盘占用。 |

获授权后在隔离的 Windows 样例项目检查服务和交付故障场景。真实模型请求及付费缓存对照需要单独授权。
