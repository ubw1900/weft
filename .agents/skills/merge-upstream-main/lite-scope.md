# zed-lite 精简范围清单

合并上游时判断“要不要”的固定依据。每次合并后更新本文件（新拒绝的 crate/功能、因依赖而合入的 crate、新的合并基点）。

最近一次核对的正式版：`v1.32.0`（`53049128656d3c46bf910399794d78b2ae83c10e`，2026-12-16 核对），合并前本地提交 `7f88e2dac9`，共同基点 `a36d4850f3c087bfef8a3552e2e15d72d97efdf4`，上游 73 个提交。仅跟踪到正式版标签，不以 `origin/main` 为本次目标。

此前核对的上游基点：`a36d4850f3c087bfef8a3552e2e15d72d97efdf4`（2026-11-30）；本地合并提交 `f07ac8b6f5`。
本轮完成第六段提交 `7fec8f314a`（`b0e921dadc`），以及其后的 57 个上游提交：第七段 `b407683e66`（`77228009dd`，10 个）、第八段 `44d4358cb7`（`cd848a6671`，20 个）、第九段 `f07ac8b6f5`（`a36d4850f3`，27 个）。
前五段提交为 `3916e078b1`（`4e2c957a6d`）、`ce75e73f5f`（`f126950f9d`）、`e9ca1c15d0`（`10113795df`）、`f64b4a2d05`（`990491f0ea`）和 `d1ff100257`（`2b248e6072`）。

用户已确认：本地后续明确新增或重新实现的功能需要保留，旧清单中的删除记录不能覆盖这些本地改动；仍已删除的功能保持删除。

## 已删除的 crate

相对共同基点，本分支删除了以下 crate；已确认的删除保持删除。仅比较目标正式版与 `HEAD` 的目录差集会混入上游新增模块，不能直接当作精简删除清单。

重新生成候选列表（PowerShell，仍须结合历史和调用链核实）：

```powershell
$base = git merge-base HEAD <release-sha>  # 替换为 SKILL.md 第 1 步锁定的正式版提交哈希
$before = git ls-tree -d --name-only $base crates/
$head = git ls-tree -d --name-only HEAD crates/
$before | Where-Object { $_ -notin $head }
```

- AI 与模型提供商：`ai_onboarding`、`bedrock`、`aws_http_client`、`cloud_api_client`、`cloud_llm_client`、`codestral`、`copilot_chat`、`language_models_cloud`、`web_search`、`web_search_providers`
- 编辑预测：`edit_prediction_cli`、`edit_prediction_context`、`edit_prediction_metrics`、`zeta_prompt`
- 协作与通话：`call`、`channel`、`collab`、`collab_ui`、`livekit_api`、`livekit_client`
- 遥测与更新：`telemetry`、`telemetry_events`、`hang_telemetry`、`auto_update`、`auto_update_helper`、`auto_update_ui`、`feedback`
- 安全隔离：`sandbox`、`http_proxy`（本地提交 `114a6eb53c` 已删除，本次补记）
- 平台：`gpui_ios`、`gpui_web`、`dev_container`
- 开发与评测工具：`agent_ui_benchmarks`、`benchmarks`、`editor_benchmarks`、`fs_benchmarks`、`project_benchmarks`、`worktree_benchmarks`、`eval_cli`、`component_preview`、`inspector_ui`、`input_latency_ui`、`theme_importer`、`schema_generator`、`docs_preprocessor`
- 调试器：`dap`、`dap_adapters`、`debug_adapter_extension`、`debugger_tools`、`debugger_ui`（本地提交 `b4091e7427`、`dece825115`，此前漏记，本次补记）
- 手动编辑与运行：`vim`、`vim_mode_setting`（含 Helix 模式）、`repl`（含 Notebook）、`journal`、`outline_panel`
- 首次使用引导：`onboarding`、`language_onboarding`
- 已无使用方的提供商协议库：`lmstudio`、`mistral`、`open_router`、`x_ai`、`x_ai_subscribed`、`proxy_handshake`。`deepseek`、`opencode`、`google_ai` 已由本地恢复。
- 音频：`audio`（本地提交 `336fd88055`）。

## AI 部分（已核对代码）

用户已确认已砍功能不再需要。本节以本分支 `3b41c8a16a` 为初始核对快照，并在本次合并前结合 `747999228f` 的历史补记 `114a6eb53c` 的沙箱删除。当时结合 `git diff origin/main...HEAD`、现有模块声明、初始化/注册入口和调用链确认；这是静态核对，不代表运行验证。以后合并时用 `git diff <release-sha>...HEAD` 和现有调用链重新核实，不能凭文件名、diff 行数或旧清单推断功能状态。清单记录已确认的精简边界，不是全部变更的白名单；每次合并仍须逐项审查本次全部变更文件，清单未覆盖的行为要沿入口和调用链分析。

### 已移除的功能与入口

- **Agent 沙箱与 HTTP 代理**：本地提交 `114a6eb53c` 已删除 `agent/src/sandboxing.rs`、沙箱提示词、沙箱状态与提权界面、`settings_ui/src/pages/sandbox_settings.rs`、`sandbox` / `http_proxy` crate 及相关测试脚本；`agent.sandbox_permissions` 和相应设置类型/动作也已删除。终端和文件工具保留精简版现有执行路径，不恢复操作系统级隔离、网络代理或 WSL 沙箱安装。工具权限与项目受限模式仍保留，不能随沙箱一起移除。

- **内置模型提供商**：`language_models/src/provider/` 下的 `anthropic`、`bedrock`、`cloud`（Zed 账号）、`copilot_chat`、`google`、`lmstudio`、`mistral`、`open_router`、`vercel_ai_gateway`、`x_ai`、`x_ai_subscribed` 实现已删除；`provider.rs` 不再声明它们，`language_models.rs` 不再注册它们。这不等于禁止通过兼容 API 或扩展访问同名服务，也不等于相应协议库全部被删除。
- **旧网页搜索实现**：旧 `web_search` / `web_search_providers` crate 仍已删除，不恢复其上游修改。当前本地已重新实现并注册 `agent/src/tools/web_search_tool.rs`，见下节；不能再按旧清单删除现有工具。
- **旧编辑预测后端**：Zed、Codestral、Ollama、Mercury 及训练/评测相关后端仍已移除，不恢复其选项、模块或旧配置界面。OpenAI-compatible 补全已由本地提交 `2a1d2cf028` 重新实现；当前 `EditPredictionProvider` 为 `None` / `Copilot` / `OpenAiCompatibleApi`，不能再把 `edit_prediction/src/open_ai_compatible.rs` 当作已删文件。聊天用 Ollama / OpenAI 兼容提供商也保留。
- **编辑预测训练数据与评测界面**：`data_collection`、`license_detection`、`metrics`、`example_spec`、`onboarding_modal`、`edit_prediction_context_view`、`rate_prediction_modal` 已删除；`edit_prediction_ui.rs` 不再初始化相应界面，原 `license_examples/`、`license_patterns/` 和相关基准文件也已删除。
- **Copilot 下一处编辑建议**：`copilot/src/request.rs` 的 `NextEditSuggestions`（`textDocument/copilotInlineEdit`）、`DidFocus`、`DidShowInlineEdit` 已删除，`Copilot::completions` 只请求 `InlineCompletions`。`enable_next_edit_suggestions` 配置也已移除；普通 Copilot 行内补全保留。
- **Zed 云端试用、付费引导**：`ui/end_trial_upsell.rs`、Agent Panel 中的试用提示和试用结束渲染、`ResetTrialUpsell` / `ResetTrialEndUpsell` 动作、Zed 专属付费错误升级界面已移除；首次使用引导改为 API key 配置提示，见下节。
- **会话及内联助手反馈**：`conversation_view/thread_view.rs` 的 `ThreadFeedbackState`、评分按钮、评论编辑器和反馈提交调用已移除；本地 `/helpful` / `/not-helpful` 反馈命令及 `PromptLocalCommand` 机制也已移除。`inline_prompt_editor.rs` 的 `ThumbsUpResult` / `ThumbsDownResult` 动作、处理函数、结果评分状态和遥测提交均已移除，不只是删了快捷键。会话自身的 `/compact` 等命令仍保留。
- **跟随 Agent 编辑位置**：`ChatWithFollow` / `Follow` 动作、Agent Panel 的注册和 ThreadView 的跟随状态、按钮及 `workspace.follow(CollaboratorId::Agent, ...)` 调用已移除。这与聊天列表自动滚动到底部是不同功能，后者保留。
- **Agent 文件检查点恢复（上游移除）**：合入 `eee7501970`，删除发送消息时的 Git 检查点采集、`Restore Checkpoint` 按钮及其恢复/比较/差异接口。消息编辑和会话回退仍保留，但不再恢复项目文件；工作树归档使用的 `create_archive_checkpoint` / `restore_archive_checkpoint` 保留，不能随旧检查点接口一起删除。
- **AI 遥测与项目快照采集链路**：原生/外部 Agent 连接的遥测接口、会话/工具活动和压缩结果遥测调用、内联助手遥测、`Thread` 的 `initial_project_snapshot` 采集与 `DbThread` 对应字段已移除。模型 token 用量、缓存用量和会话历史仍保留，不能当作遥测删除。

### 保留且有实质修改或本分支新增

这里列的是需要保留的具体差异，不是整个文件一律选本分支。精简无关的修复优先吸收上游实现。

- **OpenAI 兼容代码补全**：保留本地 `edit_prediction/src/open_ai_compatible.rs`、管理器、应用注册、设置与模型选择全链路；复用 `language_models.openai_compatible` 中的提供商/模型，并保留补全延迟与推理参数行为，不用上游旧后端覆盖本地实现。
- **网页搜索与网页读取**：保留本地 `WebSearchTool` 的多源搜索和 Tavily 配置、`FetchTool` 的内容提取/分页及 Tavily Extract；工具声明、清单和 `Thread::add_default_tools` 注册必须一起保留，不恢复旧搜索 crate。
- **项目外文件操作**：保留本地绝对路径、`~` 路径和 Git Bash Windows 路径处理，以及项目外读取、编辑、写入、删除和临时工作树生命周期。删除操作仍保护磁盘根目录、主目录及主目录/项目上级。全局技能接入远程接口不能覆盖这些本地能力；`copy_path_tool` / `create_directory_tool` / `move_path_tool` 仍已删除。
- **本地后续交互**：保留活动栏与项目搜索面板、多选提问、对话派生的计划状态、grep 结果排序及现有聊天布局、缓存和滚动行为。
- **模型注册与共享配置**：固定注册 `Ollama`、`llama.cpp`、`OpenAI Subscribed`；从配置动态注册 `OpenAI-compatible`、`Gemini-compatible`、`Anthropic-compatible`。本地还恢复了 `OpenAI`、`DeepSeek`、`OpenCode`，同名兼容提供商优先。`OpenCode` 使用 `google_ai` 协议库，不等于恢复原 Google 内置提供商。`provider/api_compatible.rs` 是共享凭据/配置实现，不是独立提供商。该共享实现增加了配置中 API key 的读取与转存处理，`language_model/src/api_key.rs` 的写入/删除失败改为向上传递。
- **活动线程模型刷新**：提供商状态变化或移除时，NativeAgent 必须通知活动线程刷新模型；暂时未注册的已保存模型保持 unresolved，提供商恢复后自动解析，不得用默认模型覆盖用户选择。核对链路：`language_models/src/language_models.rs` 的兼容提供商注册/注销 → `language_model/src/registry.rs` 的提供商事件 → `agent/src/agent.rs` 的 `handle_models_updated_event` → `agent/src/thread.rs` 的 `refresh_model` / `ensure_model`。模型消失时保留原始 `SelectedModel`，清除失效的摘要模型和能力状态；只有 `ThreadModel::Unset` 才取默认模型，`Unresolved` 继续尝试原选择。
- **独立 AI 设置窗口**：AI 设置已拆为独立 SettingsWindowKind::Ai 窗口；ai_settings_data 提供独立导航，普通 settings_data 不再承载 AI 页面。合并 settings_ui/page_data.rs、settings_ui.rs 时必须保留窗口路由和两套页面初始化。入口包含按页面打开、`OpenSettingsAt` 的配置路径路由和窗口间跳转；独立窗口包含模型、外部 Agent、技能、MCP、工具权限等页面，不能被上游旧的单一 AI 页面覆盖；沙箱页已在 `114a6eb53c` 删除，不恢复。
- **模型设置页与测速**：主要实现在 `settings_ui/src/pages/llm_providers_page.rs`，不是 `agent_ui/src/agent_configuration.rs`。保留兼容提供商的添加/编辑表单、模型列表拉取、API key/自定义请求头编辑、模型能力配置，以及 `ModelSpeedTest` / `run_model_speed_test` 的首 token 延迟、总耗时和生成速度展示；状态在 `settings_ui.rs` 的 `SettingsWindow` 中。
- **聊天列表与输入交互**：`agent_ui/src/conversation_view.rs`、`conversation_view/thread_view.rs` 中的逐帧批量更新、Markdown 同步、列表重测和滚动处理；`message_editor.rs`、`mention_set.rs`、`ui/mention_crease.rs` 中的输入区和图片附件处理。图片通过 `MentionSet::with_image_attachments` 独立展示，不能按旧版纯文本提及方式覆盖。
- **项目面板添加文件上下文（新增）**：另保留 agent::AddFilesToThread：项目面板文件/目录右键菜单可将上下文插入当前线程，或创建预填充但不自动提交的新线程；合并时连同 zed_actions、project_panel、agent_panel 的注册和调用方一起核对。动作在 `zed_actions/src/lib.rs` 定义，`project_panel/src/project_panel.rs` 提供菜单入口，`agent_ui/src/agent_panel.rs` 解析路径并执行插入/新建；同时保留 `disable_ai` 对菜单的控制。
- **模型选项与思考强度**：`model_selector.rs`、`model_selector_popover.rs` 及 ThreadView 的 `render_model_options` 改为在模型选项中显示思考强度/Fast 选项。独立 `ToggleThinkingMode` 动作、`enable_thinking` 配置、会话 `thinking_enabled` 状态与持久化字段已删除；原生请求设置 `thinking_allowed: true` 并传递 `thinking_effort`。`language_model.rs` 将展示的强度限定为 `low` / `medium` / `high` / `xhigh`；不是删除整个思考或 Fast 功能。
- **上下文用量分类面板（新增）**：`agent/src/context_breakdown.rs` → `Thread::context_breakdown` → ThreadView 的 `compute_context_usage` → `conversation_view/context_usage_panel.rs`。保留系统提示词、工具、规则、技能、MCP、对话的用量分类和缓存统计；分类量是字符估算，已用 token 总数来自模型用量，不应描述为每项精确计量。原来的独立输入/输出 token 展示能力 `supports_split_token_display` 已移除。
- **压缩提示词（改写）**：实际文件为 `agent_settings/src/prompts/compaction_prompt.txt`，经 `AgentSettings` 所在模块的 `COMPACTION_PROMPT` 常量提供；不是 `agent` crate 内的提示词文件。
- **API key 引导（新增）**：`ui/api_keys_onboarding.rs` 在 `ui.rs` 导出，由 Agent Panel 的 `render_api_keys_onboarding` 渲染；是否显示取决于本机原生会话历史和已认证提供商，不恢复原 Zed 试用引导。
- **Agent 提醒改为任务栏角标**：删掉的是 `ui/agent_notification.rs` 的弹出窗口，不是整个提醒功能。`conversation_view.rs` 和 `agent_panel.rs` 对会话/终端调用 `AgentBadge::add/remove`，`agent_badge.rs` 汇总未读数量并调用 `window.set_badge_count`；本地已删除音频模块及 `play_sound_when_agent_done`，也已在 `b163ec8df0` 删除 `notify_when_agent_waiting` 设置；不恢复声音、设置项或系统弹窗。

合并审查还要覆盖关联的 `settings_ui/src/settings_ui.rs`、`settings_ui/src/page_data.rs` 及 AI 设置子页、`settings_content/src/agent.rs`、`settings_content/src/language.rs`、`settings_content/src/language_model.rs`、`agent_settings`、`copilot*`、`acp_thread`、`agent_servers`、`agent/src/db.rs`、`agent_ui/src/thread_metadata_store.rs`、`zed_actions/src/lib.rs`、`project_panel/src/project_panel.rs` 和应用初始化，不能只检查 `agent_ui` 或模型提供商文件。

### 保留，但不能标为“大量改写”

- `agent_ui/src/agent_configuration.rs` 只是现有子模块入口；`agent_model_selector.rs`、`model_search.rs`、`favorite_models.rs` 在本次比较范围内未改动。它们仍被使用，但不能据此要求整份文件优先使用本分支。
- `language_model/src/request.rs` 的差异是错误/断言文案汉化；`registry.rs` 主要移除 Zed 云端优先排序和已删提供商的特殊分支，不是整个请求或注册架构重写。`entry_view_state.rs` 也只有文案改动。
- 编辑器/终端内联助手仍由 `agent_ui::init` 初始化；`assistant::InlineAssist` 和内联模型选择仍在。只拒绝已删的评分/遥测，不拒绝内联助手本身的修复。
- MCP、技能、外部 Agent 的 ACP（Agent Client Protocol）连接、子会话和模型提供商扩展入口保留；`language_models/src/extension.rs` 仍支持扩展注册提供商。删除内置实现不等于删除扩展能力。
- 界面汉化确有大量文案差异，但不是所有字符串都已翻译；不能把等量增删的翻译 diff 当成业务逻辑重写。

### 仍有残留，不能宣称彻底删除

- `settings_content/src/language_model.rs` 仍声明 Anthropic、DeepSeek、Google、LM Studio、Mistral、OpenCode、OpenRouter、OpenAI、Vercel AI Gateway、xAI 等设置类型；删除的是内置提供商实现和注册，不是所有旧配置类型。`language_models/src/extension.rs` 也仍有 Anthropic/OpenAI/Google/OpenRouter 的内置与扩展 ID 映射。
- 通用 `LanguageModel` 仍有数据保留相关属性；ThreadView 仍有 `render_data_retention_consent_error` 及切换备用模型处理。已移除的是云端同意开关/提交及升级入口，不能把通用错误类型和提示也写成已经删除。
- 以上残留本次只记录，不清理代码，也不把它们当作需要恢复已删功能的理由。

## 品牌改名（Weft）

本分支对外品牌已从 Zed 改为 Weft。只改用户可见及落到用户磁盘、系统注册表的标识；crate 名与目录（`crates/zed`、`zed_actions` 等）、Rust 类型/函数名、`ZED_*` 环境变量、`zed::` 动作命名空间、扩展 API（`zed_extension_api`、WIT `zed:extension`、`zed:api-version`）、`extension_cli`（`zed-extension`）、zed.dev 服务与文档地址、`docs/` 保持不变。不兼容旧 `.zed/` 目录和 Zed 配置目录。合并上游时，下列位置保持 Weft；上游新增的 `.zed`、`zed://`、指本应用的 “Zed” 用户文案要随合并改掉。

- **目录**：`paths::APP_NAME = "Weft"`（决定配置/数据/日志目录与 `Weft.log`）；项目目录 `.weft/`（`local_settings_folder_name` 及所有写死的 `.weft/` 路径和测试数据，仓库根目录 `.weft/`）；远程目录 `.weft_server`、`.weft_wsl_server`；单实例套接字 `weft-{channel}.sock`（`cli` 与 `open_listener` 两端）。
- **身份**：`release_channel` 的 `display_name` 为 `Weft*`，`app_id` 在 Windows 上与安装快捷方式一致（`jy.Weft`、`.Preview`、`.Nightly`、`.Dev`），其他平台为 `io.github.jy.Weft*`，Windows `app_identifier` 为 `Weft-Editor-*`；二进制 `[[bin]] name = "weft"`（`main.rs` 有编译期断言要求与 `APP_NAME` 一致，包名仍为 `zed`）；CLI 的 clap 名为 `weft`，自定义主程序路径参数为 `--weft`。
- **URL 协议**：`client::ZED_URL_SCHEME = "weft"`，所有 `weft://` 字面量、`mention.rs` 的 `"weft"` 分派、`agent_skills` 的 `SKILL_SHARE_LINK_SCHEME`。内部 IPC 用的 `zed-cli://`、`zed-dock-action://` 未改。
- **凭据与单实例**：Windows 凭据目标名 `weft:url=`（`gpui_windows/src/util.rs`）；macOS 单实例基础端口 47737（与 Zed 的 43737 错开）。
- **打包**：Windows 安装器 AppId、右键菜单 CLSID 均为新 GUID；Appx 身份 `jy.Weft*`、Publisher `CN=jy`（哈希 `vcrfzx873ze78`）；注册表 `WeftContextMenu`、`Software\Classes\weft`；可执行文件 `Weft.exe`、`bin\weft.exe`；Linux `weft-editor`、`bin/weft`、`weft-linux-*.tar.gz`；macOS `Contents/MacOS/weft`；Flatpak/Snap/desktop 文件中的 ID 与命令名。
- **文案**：界面字符串、错误与日志、设置说明（`settings_content` 文档注释、`page_data.rs`、`default.json` 注释）、CLI 帮助、系统提示词、OAuth 回调页和 MCP `clientInfo`/OAuth `client_name`、默认图标主题名 `Weft (Default)`、回退主题名、`ZED_AGENT_ID = "Weft Agent"`、快捷键 `app_menu::OpenApplicationMenu` 的菜单名参数。
- **有意保留**：`base_keymap` 取值 `"Zed"`、字体别名 `Zed Mono`/`Zed Plex*`、`Zed 键位绑定上下文` 语言名、HTTP User-Agent、`openai_subscribed` 的 `originator` 头、Windows 窗口类名、ETW 追踪名、`zed.dev` 服务相关文案、测试数据和组件预览示例、checkpoint 提交邮箱 `hi@zed.dev`、macOS `embedded.provisionprofile`（Zed 团队签名，需自行替换）、应用图标图片（需自行替换）。

## 设置界面的额外精简

- **功能开关图形化设置页已移除**：`settings_ui/src/pages/feature_flags.rs`、`pages.rs` 中的模块声明/导出，以及 `page_data.rs` 的开发者设置入口已删除。`feature_flags` crate 的底层机制、配置读取与 schema 仍保留；合并时不恢复旧设置页面，也不能把底层功能开关系统误删。

## 编辑器功能的额外精简

原则是删掉手动编辑、手动运行的功能，保留审查 AI 改动和给 AI 提供上下文的功能。合并时拒绝上游对下列已删功能的修改。

- **Vim 和 Helix 模式**：`crates/vim`、`vim_mode_setting`、`assets/keymaps/vim.json`、`zed_actions::vim`、`KeybindSource::Vim`、状态栏模式指示器、快捷操作栏和设置窗口的开关、扩展页的 Vim 横幅均已删除。保留主题里的 Vim/Helix 颜色键、`ui::KeyBinding` 的 Vim 显示样式、`language/src/modeline.rs`（解析文件内嵌的 `vim:` 设置，和 Vim 模式无关）、`migrator` 的历史迁移，以及已无效果的 `HighlightKey::VimExchange`、`edit_predictions_hidden_for_vim_mode`、`EditPredictionRequestTrigger::VimModeChanged`，以减少和上游的差异。
- **REPL 和 Notebook**：`crates/repl`、`quick_action_bar/repl_menu.rs`、`zed_actions::notebook`、`NotebookFeatureFlag`、`EditorSettings::jupyter`、`Editor && jupyter` 和 `NotebookEditor` 快捷键块、`ReplNeutral` 图标，以及只被它使用的 `runtimelib`、`jupyter-protocol`、`jupyter-websocket-client`、`nbformat`、`async-dispatcher` 依赖均已删除。保留 `InlayId::ReplResult`、`kernel_language_names` 和 `.ipynb` 文件图标。
- **首次使用引导**：首次启动不再打开引导页，走普通新窗口流程；`FIRST_OPEN`、`OpenOnboarding`、`MultibufferHint`、`BasedPyrightBanner`、“返回新手引导”按钮已删除。VS Code/Cursor 设置导入动作和 `ToggleBaseKeymapSelector` 随 crate 一起删除，`settings/src/vscode_import.rs` 的解析代码保留，基础键位仍可在设置窗口修改。**欢迎页保留**：`ShowWelcome` 处理和 `WelcomePage` 的序列化注册已迁到 `workspace::welcome::init`，合并时不能丢失；`welcome::OpenRecentProject` 也保留。
- **日记**：`crates/journal` 和 `journal` 设置已删除。
- **大纲面板**：`crates/outline_panel`、`outline_panel` 设置、`OutlinePanelSettingsContent`、`IndentGuidesSettingsContent`、`PanelLayout::outline_panel_dock`、设置窗口的大纲面板分区和“展开大纲深度”项、应用菜单项、`OutlinePanel` 快捷键上下文和 VS Code 设置导入中的对应映射均已删除。保留 `outline` 跳转弹窗、`migrator` 的历史迁移，以及 `zed_actions` 中 `outline_panel::CopyPath`、`outline_panel::CopyRelativePath` 弃用别名；别名会进入 `all_action_names`，所以 `test_action_namespaces` 的期望列表仍保留 `outline_panel`。
- **文档**：`docs/src` 的 `vim.md`、`helix.md`、`repl.md`、`debugger.md`、`outline-panel.md` 和 `SUMMARY.md` 条目暂时保留，因为文档规则禁止删除文档文件。

## 已删除的设置与已改变的默认值

以设置类型和读取入口为准；默认 JSON 删掉某个值，不等于整个设置功能删除。

已删除：

- 顶层：`calls`、`collaboration_panel`、`telemetry`（含 `anthropic_retention`）、`auto_update`、`show_call_status_icon`、`vim_mode`、`helix_mode`、`vim`、`repl`、`journal`、`outline_panel`
- 编辑器：`jupyter`
- 标题栏：`show_onboarding_banner`、`show_user_picture`、`show_user_menu`、`show_sign_in`
- agent：`enable_feedback`、模型选择中的 `enable_thinking`、`sandbox_permissions`、`notify_when_agent_waiting`、`play_sound_when_agent_done`
- 语言模型：`bedrock`、`zed.dev` 的配置入口；其他已删内置提供商的设置类型仍有残留，见 AI 部分
- 编辑预测：`codestral`、`ollama`、`zed`、`mercury`、`allow_data_collection`、`copilot.enable_next_edit_suggestions`；`open_ai_compatible_api` 已随本地兼容补全重新加入，不属于当前删除项

保留但默认值/行为改变，合并时保持本分支行为：

- `agent.default_model`：从 Zed 云端默认模型改为 `null`；用户选择默认模型的设置和读取逻辑仍保留。
- `edit_predictions.provider`：发行默认配置为 `none`，可选 `copilot` / `open_ai_compatible_api`；设置枚举自身的 Rust 默认值是 `Copilot`，两者不能混淆。

## 已删除的快捷键动作

整个命名空间已从 `assets/keymaps/` 移除：`collab_panel::`、`channel_modal::`、`zeta::`、`inline_assistant::`（只含点赞/点踩反馈；内联助手本身用 `assistant::InlineAssist` 和 `agent::*InlineAssist`，仍保留）、`vim::`、`repl::`、`notebook::`、`onboarding::`、`outline_panel::`（`zed_actions` 中的弃用别名保留）。`Onboarding`、`NotebookEditor`、`OutlinePanel` 上下文的绑定块也已移除，`assets/keymaps/vim.json` 已删除。

`agent::`、`edit_prediction::`、`dev::` 只删除了部分绑定，逐条对照本分支现状判断。

## 非 crate 部分

本分支已删除：nix 打包（`flake.nix`、`nix/`、`shell.nix`、`default.nix`）、collab 部署（`Dockerfile-collab*`、`compose.yml`、`Procfile*`、`script/deploy-collab`、`script/seed-db` 等）、发布与 Sentry 脚本（`script/upload-nightly*`、`script/trigger-release`、`script/sentry-fetch` 等）、`.cloudflare/`、`tooling/xtask` 的发布工作流生成部分（其余工具仍保留）、`tooling/compliance`、`tooling/corgi`、`extensions/test-extension`，以及部分 `.github/workflows`、`assets/icons`、`assets/sounds`。

## 上游新增、尚未合入的模块

- `sandbox_linux`：`3dcdee6d2b` 新增的 Linux 沙箱实现。精简版已移除沙箱与 HTTP 代理，不恢复隐藏启动入口、工作区依赖或配套测试。

## 因被依赖而合入的上游新 crate

- `language_model_selector`：`1043f4a86a` 将现有模型选择器和收藏逻辑从 `agent_ui` 拆出，供内联助手和 `git_ui` 的提交信息模型选择共用。保留本地模型列表布局、编辑入口和按下鼠标即打开选择器的行为，不恢复已删的配置档案管理弹窗。
- `github_releases`：上次合并的上游提交 `02d47bf64f`（`http_client: Unify asset downloading logic`）从 `http_client` 拆出的共享下载逻辑，被保留的 `languages`、`extension_host`、`project` 依赖（当时的依赖方 `dap` 已随调试器删除）。该次合入并保留重命名文件中的本地修改，旧 `http_client::github` / `github_download` 入口按上游移除；该 crate 不意味着恢复自动更新功能。

## 正式版 v1.32.0 的关联适配（`a36d4850f3..5304912865`）

- 本轮没有新增工作区 crate。保持删除 53 个上游修改的文件，不恢复 GPUI 自动发布工作流与 xtask 发布模块、Linux 沙箱测试、Web 平台专属依赖更新、协作、调试器、容器、音频、云订阅和 OpenRouter 专属改动。根 `AGENTS.md` 保留本地符号链接。
- 保留任务栏角标与独立 AI 设置窗口，拒绝 `60de3892e8` 的会话系统通知及 `always` 默认值；只取应用标识初始化，配合 `cd0a04c80b` 对齐 Windows 快捷方式。数据库被较新版本迁移时使用临时状态并提示升级，不恢复自动更新或反馈动作。正式版将默认发布通道从 `dev` 改为 `stable`。
- 保留项目外单文件补全、长命令权限按钮可见性、非 ASCII 命令前缀及 OpenCode 使用的 Google 响应缺省角色修复。保留本地模型刷新、项目面板添加文件、计划上下文和代码检索实现。`paths::GLOBAL_AGENTS_FILE_DISPLAY` 仍被全局规则页引用，不能随上游清理。
- 合入单文件差异基准切换、多选与标签复用、Git 错误分类与信任后刷新、设置配置确认、主题对比、语言服务器与编辑器修复。GPUI 分页边界树保留本地严格绘制顺序、显式顺序插入和最大相交查询；图片纹理跟踪接入本地保留列表的绘制范围重定位，保留 Windows 合成线程。未运行测试、基准或跨平台构建。

## 第七至九段的关联适配（`b0e921dadc..a36d4850f3`）

- 第七段：合入 Wayland/X11 帧信号时序、Windows DWM cloak 可见性处理和限帧采样修正；保留 Windows 独立合成线程和本地调试浮层，不将主线程移交记为呈现。未为合成线程新增延迟埋点，不恢复 input_latency_ui。BoundsTree 改用上游精确角点存储，保留本地绘制顺序、显式顺序插入及最大相交查询，回归覆盖适配本地 API。Markdown 保留本地缓存修订与列表通知，仅为读而未绘的消费者保留全窗口刷新回退。另合入固定标签恢复、SumTree 空树构建、终端鼠标模式超链接、Agent 模糊定位及 GPUI 借用优化；不恢复协作或沙箱，保留 `default-run = "weft"`。Windows 默认 `cargo check` 通过。
- 第八段：Bedrock 动态发现及其专用共享缓存、AWS 依赖、Opencode/Google AI 变更、Vim 行模式专属搜索、容器挂载和协作测试均未恢复。合入 SVG 渲染依赖 0.49、版本 1.32.0、Windows 工作区信任路径大小写修正、文件与 Git FIFO 防阻塞、文件监听、LSP 释放、搜索替换焦点路由与对齐、文件查找及终端制表符绘制。Markdown 代码块三击选择用本地 LineText，不替换本地文本缓存。上游托管模型文档保持 Zed 品牌，不代表恢复云提供商。Windows 默认 `cargo check` 通过。
- 第九段：合入 macOS 14+ CADisplayLink、旧系统 CVDisplayLink 回退、输入后绘制；保留原生视图的布局、透明开孔、鼠标检查及本地 Metal PathBuffers。合入共享快照、多光标和多缓冲区优化，保留本地 Agent 光标、自动高度滚动条和 Git diff 标记行为，不恢复协作光标或断点。合入子会话重试结果持久化和卡片状态修复、X11 文件拖放缩放、语法高亮缓存循环引用修复与设置 JSON 首项删除修复；JetBrains Shift+Escape 保留关闭 Git 等现有 dock 的修复，不恢复调试器。Dev Container、DAP TCP 代理、LiveKit、Vim、大纲面板及配套接线保持删除。Windows 默认 `cargo check` 最后一次通过（6.54s）。
- 未运行测试、lint、性能基准或跨平台构建，macOS/Linux 的平台改动未运行验证。README 人工审阅提示保留，精简清单仅在本地更新。

## 第六段的关联适配（`2b248e6072..b0e921dadc`，已提交 `7fec8f314a`）

- 第六段取 8 个提交，先处理工作树切换、Ollama 与多缓冲区修复，将后续跨平台帧/输入时序与本地合成器的适配单独留到下一段。没有新增 crate；保持删除 9 个 modify/delete 文件：run_tests 工作流及两个生成器、agent 沙箱、两项 collab 数据库查询、remote_editing_tests、两项 sandbox 源码。
- `36acbc678f`、`6673bb0138`、`e7d5336158` 只涉及已删沙箱及其 CI，不恢复 macOS 沙箱保护路径/系统网络服务开关或 Windows ARM 沙箱测试；ACP terminal 冲突整块仅是沙箱请求类型和执行接线，按本地删除状态处理，最终该文件与本段前一致。工具权限、项目受限模式及本地终端 shell 选择不变。
- 合入 `3b6227877b`：工作树选择器增加同源仓库关闭的 Delta checkout、源仓库及 linked worktree；侧栏项目菜单打开所属组的选择器，确认切换/打开已有工作区，secondary 打开新窗口。保留本地列表测量/滚动条和中文日志，新入口、源工作树标签和不可用提示中文化。新增本地磁盘发现不拓展到远程扫描，原有远程 Git 工作树路径保留；不恢复 collab。
- 同组 checkout 发现读取 Delta stores 和 Git worktree registry，校验同源关系、clone slot、普通目录/文件以及重新打开前的路径；保留上游不跟随被替换目录/特殊文件的保护。Fs 新增 git_command，使用不可信仓库 Git 选项、GPUI executor 的 5 秒超时及 kill_on_drop；源仓库行等待 500ms 后允许其他关闭行先显示。Git 分支扫描将远端默认分支缓存到 RepositorySnapshot，proto/远程快照收发及 FakeFs 同步适配；保持既有 Delta 同源分组、工作区和侧栏生命周期。
- 合入 `f02fe65230`：Ollama /show 解析布尔或等级 thinking 元数据，提供商注册能力/强度目录并按有效 effort 或服务端默认值设置请求 think。保留本地请求/配置、上下文窗口、effort 列表归一化及会话级保存门控，不恢复独立 thinking 开关；协议层布尔字段不等于恢复 UI 开关。保留上游序列化、缺省/不支持强度、none/布尔能力测试，未运行。
- 合入 `05c93905c5`：按路径关闭时仅匹配 singleton/InvalidItem，关闭 multibuffer 不再连带关闭光标下文件；Pane、Workspace 和 TabSwitcher 调用方成组适配。合入 `67c513c8a1`：无 Git 仓库时聚焦面板而非提交编辑器。合入 `b0e921dadc`：excerpt 边界迭代到范围末尾即停止，并修复展开 diff 中间开始的子范围定位；保留本地多缓冲区实现和上游回归用例，不宣称性能实测改善。
- 首次 Windows 默认目标 cargo check 发现侧栏新增过滤调用了已删除的 Project::is_via_collab；移除该无使用场景的条件，保留断连/仓库检查，第二次通过（2.81s）。19 个文件已暂存（+3991/-320），Git 未解决冲突及 tracked 未暂存差异为空，普通/暂存区 diff 检查通过；crates/assets 无本轮冲突标记，只有合法 SEARCH/REPLACE 模板。已删沙箱依赖/类型、独立思考开关未恢复；根 Cargo.toml/Cargo.lock 不变。未运行测试、lint、格式检查、性能基准、打包或跨平台构建，测试目标未编译验证。README 人工审阅提示保留，本清单仅本地更新，不强制暂存。

## 上一段合并的关联适配（`990491f0ea..2b248e6072`）

- 第五段合并 9 个提交，已通过 Windows 默认目标 `cargo check`，已按用户要求提交为 `d1ff100257`；之后还剩 65 个上游提交。保持删除 11 个 modify/delete 文件：两项 CI 工作流、agent 沙箱、agent_ui_benchmarks Cargo、AI 引导、云提供商、sandbox 两个源码、视觉测试 runner 和两项工作流生成器；没有新增 crate。`c506354e4c` 只涉及已删 Windows 沙箱，不恢复；cargo-shear 升级只涉及已删工作流，不恢复这些工作流。
- 合入 `168964ea32` 的会话级模型/profile/effort 选择、统一默认配置保存入口、恢复/保存默认动作、选中行刷新，以及 thread_only 和受限工作区自动降级来源持久化。保留本地 context_window、model_efforts 记忆、模型编辑面板和 effort slider；会话级模式阻止 effort 记忆及模型选项写入全局默认。保留 unresolved 模型与提供商恢复链路，不恢复 thinking_enabled/enable_thinking 或独立思考开关。
- 本地计划选择器的 secondary 选择透传到底层会话，计划 Build 的模型选项与 profile 保存也接入默认保存门控。保持本地新建会话打开新标签、保留多个空白会话的行为；仅复用尚未有标签的空白草稿时重置其会话级状态，不重置已停放的空白标签。相关上游测试适配本地行为，未运行。
- 模型目录变化后的继续对话及后台模型恢复测试保留；已删云提供商专属 HTTP 测试不恢复，使用 fake provider 的通用测试不依赖已删云常量。撤回仅供云测试的 cloud_llm_client feature/依赖与 agent dev-feature，不恢复云 API 客户端。
- 合入 `79af38b26c` 的文本/列表测量复用、字体代次及缩放失效、测量 probe 与最终绘制布局区分；保留本地 TextLayoutCache、line_bottoms、实际 shaping 宽度判断、逐阶段行缓存和有界淘汰缓存。仍由布局节点持有的行布局保留在活动缓存，其余未用行继续进入本地淘汰缓存；保留 retained-list 局部重绘、场景复用、原生视图及合成器。合入随机元素树的布局/文本/弹层回归场景，未运行测试或基准，不宣称性能实测改善。
- 合入 `6837f17378` 的 deferred prepaint 内容裁剪，保留本地延迟绘制就地遍历与重放；合入 `d990d327bc` Git 面板换行标题的垂直留白及已保存模型不可用提示，保留中文文案与 AI 设置路由。合入 JDK 25 和 Student 计划文档更新，保留本地 Plan Mode、模型选项说明和已删云编辑预测文档差异，不对上游文档改品牌。
- 首次 check 发现 Git tooltip 闭包需 move，修复后两次 Windows 默认目标 `cargo check` 通过，最后一次 15.36s。最终 35 个文件已暂存（+4233/-503），未解决冲突和未暂存 tracked 差异为空，暂存区 diff 检查通过。crates/assets 仅匹配合法 SEARCH/REPLACE 模板标记，docs 的 JavaScript/TypeScript 原有标记未改；已删云客户端/思考开关符号及沙箱依赖未恢复。Cargo.lock 与本段前一致。未运行测试、lint、格式检查、性能基准、打包或跨平台构建；测试目标未编译验证。README 人工审阅提示保持不变，本清单仅本地更新，不强制暂存。

## 上一段合并的关联适配（`10113795df..990491f0ea`）

- 第四段取 15 个提交，将布局节点复用与后续会话级模型选择拆开处理；已按用户要求提交为 `f64b4a2d05`。保持已删沙箱/代理、调试器、旧编辑预测、Vim、评测和开发发布文件的删除；没有新增 crate。
- 不恢复 Windows AppContainer/PSE 沙箱（`5e40758731`）或 Linux 沙箱网络修复（`d46358213a`、`831229fe70`）；移除新引入的 `windows_psec.rs`，撤回 CLI 隐藏启动入口、sandbox/flatbuffers 依赖和仅供沙箱的 shell/提示词/设置/审批 UI 修改。保留本地 agent_shell_program、工具权限与受限模式。sandbox 目录原有 README/LICENSE 保留，不把删 crate 扩大为无关文档删除；沙箱文档本轮不更新。
- 合入 GPUI 布局节点跨帧复用（`90549abcfd`）：按元素路径 PathHash 与请求序号复用，样式/子节点改变时更新并失效；测量闭包每帧替换并标脏；未请求节点按帧淘汰。保留本地分块场景复用、列表保留绘制、PathBuffers、原生视图与异步合成器，不替换这些不同阶段的优化。
- 合入阶梯动画和标签低频重绘（`d9089f4eac`）、动画链缩短保护（`a4227490e1`）及各段独立帧率上限（`8057df9a20`）。保留本地合成器 opacity/rotation/translation、frame_time 和饱和时间差处理；改用可取消的定时任务，防止旧帧率定时器阻塞较快的新动画。保留 GPUI 不启用 test-support 时的测试门控修复（`5a63e1a9e3`），不恢复已删 CI 工作流。
- 合入远程补全触发上下文和过期刷新修复（`1a391ced25`）及位置锚点修复（`e224d55b90`）：Project/LspStore/GetCompletions/proto 一起改用 Anchor，携带 trigger_character，并在并发编辑后重新校验无显式 text edit 的补全范围；编辑器复用菜单时取消旧补全任务。远程测试文件保持删除，保留本地项目/编辑器回归测试。
- 合入 ACP v2 终端换行归一化（`6501df1576`），展示终端增量和快照统一走 write_output，删除旧 raw API 及其引用；保留 chunk/UTF-8/ANSI 和只读展示终端测试。
- 合入 Windows 启动时避免同步刷新系统字体（`58fea3d335`）：本地提前获取字体集合以解析系统 UI 字体的结构保留，仅将现有调用的刷新参数改为 false，不重复创建集合。合入 GPU 驱动查询简化（`990491f0ea`），统一 DXGI，连同厂商 DLL loader、AMD 下载打包和安装器接线一起移除，保留中文错误。
- 合入 Rust 1.100 trim_prefix/trim_suffix 简化（`c31063a050`），不借旧测试冲突恢复本地已改写的 grep 或已删模块；保留项目外路径、远程连接、补全提供商与 Weft 标识。
- Windows 默认目标 `cargo check` 两次通过，最后一次 15.76s。60 个文件已暂存（+1684/-592）；普通及暂存区 diff 检查通过，未解决冲突和未暂存 tracked 差异为空；crates/assets 仅匹配合法 SEARCH/REPLACE 模板标记，已移除 API 无引用。Cargo 自动整理后的 lock 与本段前一致。未运行测试、lint、格式检查、性能基准、打包或跨平台构建；合入的布局/动画/补全测试和基准未编译验证，不宣称性能实测改善。本清单仅本地更新，不强制暂存。

## 上一段合并的关联适配（`f126950f9d..10113795df`）

- 第三段合并 22 个提交，已按用户要求提交为 `e9ca1c15d0`。保持删除 35 个 modify/delete 冲突文件，不恢复协作、开发容器、Web/iOS、旧模型提供商、评测和已删发布/合规模块；本轮没有新增 crate。`call.proto` 中仅供协作重连使用的设置重发字段不合入。
- Rust 工具链随上游升级至 1.100.0；自动下载曾超时，获用户明确授权后已成功安装所需组件。ACP SDK 升级至 5.5.1，适配 schema 1.21.2 的 IndexMap、压缩状态更新和不透明字段转换；保留本地多问、多选、自定义输入字段及 v1 字符串校验。
- 合入 ACP v2 描述 Markdown 和非交互 MarkdownLabel，v1/原生描述仍按纯文本处理。文本工具输出合并相邻 Markdown 片段并保留各片元数据；接入本地工具卡片可见性判断、懒输入缓存和聊天布局，不恢复旧 PromptLocalCommand 或遥测。
- 合入 ACP v2 初始化解码失败后新连接重试 v1，保留原错误链；合入会话重放/断连恢复、子会话能力及 Idle 状态，保留前段连接级认证状态。未确认消息不自动重发；提交文本仅在附件边界插入分隔符，保留本地图片附件。历史搜索使用实际显示标题。
- 合入 Anthropic 每消息 reasoning effort 的协议类型、系统更新和能力门控，保留本地缓存断点算法；本地 token 估算忽略该元数据。Anthropic-compatible 仍传 `allows_per_message_effort: false`，本段不宣称新增完整原生会话逐消息选择功能。合入 OpenAI-compatible 数字/字符串错误代码处理，保留服务端错误信息。
- 合入 signed-zero 哈希修复、Linux 桌面字体缩放接口和 GL 无 storage 能力时纹理传输回退；保留本地 PathBuffers 复用、前段原生视图接线及合成器，不恢复 gpui_web/gpui_ios。
- 合入 GitGraph 刷新后按提交 SHA 保持选择及焦点配色、SumTree keyed item 就地插入、无本地设置工作树删除时避免通知，以及远程工作树创建时清理残留设置。新增设置测试使用 `.weft`。上游移除的八种图标已确认无 IconName 引用。
- Windows 默认目标 `cargo check` 已通过（20.33s）；此前发现的本地 ReasoningEffort 穷尽匹配和 inline-other helper IndexMap 参数错误已修复。68 个文件已暂存（+2824/-692），未解决冲突和未暂存的 tracked 差异为空，普通及暂存区 `git diff --check` 均通过；crates/assets 仅有合法 SEARCH/REPLACE 模板标记。`Cargo.lock` 由 Cargo 自动整理。未运行测试、lint、格式检查、基准、打包或跨平台构建；新增/改动测试目标未验证，Linux/GL 和 macOS 行为仍需对应平台验证。本清单被 Git 忽略，仅更新本地记录，不强制暂存。

## 上一段合并的关联适配（`4e2c957a6d..f126950f9d`）

- 第二段合并 22 个提交，已按用户要求提交为 `ce75e73f5f`。保持删除 46 个 modify/delete 冲突文件，不恢复沙箱、协作、调试器、Vim/REPL、旧提供商或已删开发模块；本轮没有新增 crate。
- `tooling/crates_io_client` 保持删除，不合入依赖它的 GPUI 发布客户端接线（`4f5e323e25`）；撤回对应 xtask 修改和新增 registry 模块，不恢复发布基础设施。
- 按用户批准的组合方案合入 macOS 原生视图（`f4fe0be1f8`、`d31d1074a0`），不是整组跳过：保留本地 Arc 场景共享、分块重放、列表保留绘制与 Windows 异步合成器；接入 NativeView、平台生命周期、Metal 透明开孔、焦点/IME、快捷键、鼠标和无障碍处理。macOS 尚未接入本地独立合成线程，不把原生视图误当成该线程的替代实现。
- 场景顺序适配不能直接照搬上游的新 Layer 结构：本地仍在绘制时分配层序号。出现原生视图后按实际图元边界分配并记录序号，防止旧层序号或缓存局部序号跨透明开孔错序；无原生视图的场景保持已有快速重放路径。含原生视图的保留内容不能直接平移重放；重复视图按首次绘制的 hitbox 保留。新增五个场景回归测试，覆盖层内/嵌套层顺序、重放、重复视图、平移拒绝及 clear 重置；未运行测试，也没有性能实测。
- 保留三个渲染器的本地 PathBuffers 跨帧复用；非 macOS 平台不提供原生视图创建，DirectX/WGPU 仅补齐枚举分支。合入 ScrollHandle 首帧 scroll_to_item 的 bounds/overflow 更新时序修复。
- 合入 ACP 外部 Agent 认证状态（`a65e743ad9`），包含连接状态监听、账户菜单和启动前认证检查；认证后恢复原输入与工作目录，保留本地加载指示延迟和聊天布局，不恢复遥测。
- 合入 Anthropic 模型能力元数据（`ad1058d78d`），适配现有兼容提供商；合入 OpenAI Responses prompt caching（`10d1b2a564`），领先系统上下文改为 developer input，并保留本地压缩重放链路。
- 合入远程服务器双客户端竞争处理（`f126950f9d`）、相对路径搜索（`29de395fea`）、终端对比度缓存（`167f53b58f`）、最小/最大锚点快速解析（`2f808b3c2d`）、工作树锁内扫描减负（`87e6a02e1e`）、Git PR URL 统一（`852edce6f8`）和 macOS Git 下载校验（`3463950447`）。上游清理仅删除无使用者的接口；保留聊天使用的滚动条配置和活动栏依赖的 Agent Panel 识别接口。
- Windows 默认目标 `cargo check` 已通过；此前发现的 hover parsed_content Option 和认证后 Loading.show_indicator 适配错误已修复。`Cargo.lock` 由 Cargo 自动整理。131 个变更文件已暂存，未解决冲突和未暂存的 tracked 差异为空，普通及暂存区 `git diff --check` 均通过；crates/assets 只匹配到合法 SEARCH/REPLACE 模板标记，没有实际合并冲突标记。未运行测试、lint、格式检查、性能基准、打包或跨平台构建；macOS/AppKit/Metal 行为仍需在 macOS 验证，不能用 Windows check 代替。本清单被 Git 忽略，仅更新本地记录，不强制暂存。

## 上一段合并的关联适配（`2eff23878e..4e2c957a6d`）

- 第一段合并 22 个提交，已按用户要求提交为 `3916e078b1`。拉取时 `origin/main` 为 `a36d4850f3`，该段之后的 133 个提交继续分段处理。
- 保持删除的 modify/delete 冲突共 53 个文件，涉及沙箱/代理、旧文件工具、协作、调试器、开发容器、Web/iOS 平台、旧模型提供商和开发评测模块；本轮没有新增 crate，也没有因依赖引入的新 crate。
- 合入远程全局技能（`0cc1ffb6b3`）：SSH/WSL 项目使用远端 `~/.agents/skills`，加载、监听、读写、目录操作、设置页创建/删除和敏感路径授权同步适配。路径逻辑搬到 `agent_skills/global_skill_paths.rs`；不恢复开发容器或已删文件工具。`settings_ui` 重新依赖现有 `agent` crate，仅用于远程技能 API。
- 合入 ACP 配置控件分类（`df1ba676f2`）；本地 composer 与消息编辑卡片都渲染拆出的响应控件。合入 Ultrafast（`6ae76a6a0a`）的能力判断与请求速度过滤，原生速度选择放在本地模型选项菜单，不恢复独立速度按钮或思考开关。
- 合入 Delta checkout 与源仓库分组（`f693ad0847`），包括工作树发现、项目身份、工作区/会话/终端持久化、侧栏、工作树选择器和标题栏；保留本地布局与中文文案。
- 合入在用 Agent 安装版本的文件锁租约（`07278eddc4`），进程退出后释放，清理缓存时跳过在用版本。保留普通外部 Agent 与远程启动，不恢复协作。
- 合入 tree-sitter 更新（`4a4c8150f0`）、远程私有文件脱敏属性（`740e018b70`）、无搜索结果清空（`b51ffab015`）、非 ASCII 文本前正则捕获组替换（`10c56fa0c6`）、空目录展开图标（`72ff4e05ee`）、保留无展示文本但有签名的 Anthropic thinking（`3d3bd04fad`）和 TypeScript/TSX 高亮（`a246423a3b`）；保留未依赖已删功能的清理。
- Windows 默认目标 `cargo check` 通过；`Cargo.lock` 冲突取上游后由 Cargo 自动整理，没有手工编辑。源码无合并标记，未解决冲突列表为空；未运行测试、lint、文档格式检查、打包或跨平台验证。编译仍报告警告，本轮未做无关清理。
- `docs/src/languages/javascript.md` 与 `typescript.md` 的合并标记已确认存在于合并前 HEAD，不是本段改动；记录但不修改。

## 上一段合并的关联适配（`f3626706fa..2eff23878e`）

- 保持删除的 modify/delete 冲突共 11 个文件：两份 GitHub 发布工作流、六份 `xtask` 发布工作流生成文件、两份 Vim 文件和 `manage_profiles_modal.rs`。不引入 Vim 新测试数据，不更新已停用的 Zed 托管模型文档（`3c2118dd69`）。
- 不合入官方 Snap 发布（`8c514d28ed`）；保留现有手动打包脚本和接口，不恢复自动发布。Windows 安装器继续使用既有 `script/terms/terms.rtf` 路径，并同步上游条款文件及生成脚本（`dd091a1b4f`）。
- ACP SDK 升至 `5.4.0`（`988007a89a`），接入 v2 历史重放边界、子会话状态和取消语义；问答表单继续保留本地滚动导航与自定义输入，字符串正则约束限定在 v1。工具调用位置支持打开图片等非文本文件（`f88e54eed5`）。
- 合入 Markdown 多字节字符选择修复（`621a6adf30`）并适配本地 `LineText`；合入空裁剪区域、Windows 剪贴板换行、Git 批量读取差异基线和 `piper` 截断文件修复（`9f1c56d6f2`、`2eff23878e`、`5cffb90247`、`264f0b67be`）。
- Windows `cargo check` 通过，`Cargo.lock` 由 Cargo 整理。`docs/src/git.md` 的 Prettier 检查通过；整本检查仍报告 `languages/javascript.md` 和 `languages/typescript.md` 有既有格式问题。本次未运行测试、打包或跨平台验证。

## 较早的合并适配（`78f5d7446c..96362135eb`）

- 保持删除的 modify/delete 冲突共 53 个文件。不引入 `sandbox_linux`，也不恢复协作、调试器、开发容器、Vim、Web/iOS 平台或已删提供商；本次没有因保留模块依赖而引入的新 crate。
- 保留 Windows 后台滚动、列表绘制缓存和本地合成动画。合入着色器裁剪和像素阶段优化（`ba490197cf`、`caead827d7`）、场景稳定排序（`d3fc053d5b`）、路径曲线分块及深度缓冲（`ffe0fa29e4`、`be07e43ea0`）；不整体替换本地绘制层和 SVG 动画接口。上游的图元分批重写和阴影近似未移植。合入 Windows 圆角描边合成修复（`e2f00a41ac`）；wgpu 预乘 alpha 改回 uniform（`8e474e1598`）只为 Safari，不合入。
- 本地 CPU 适配（与上游不同，以后合并保留）：没有 `1d8eda94bd` 抵消拆分开销，`Window::insert_quad` 只拆分不透明且可见内部不小于 64×64 设备像素的 quad，纯边框 quad 仍拆分；`PathTiles::retain_visible` 同时丢弃被丢弃分块独占的曲线；三个渲染器用 `PathBuffers` 跨帧复用路径上传缓冲；Git Graph 连线的竖直段在内容遮罩外一行处截断。
- ACP SDK 升至 `5.3.0`。计划视图使用 Markdown 加可选文件路径的结构，保留本地计划模式和布局；合入队列自动发送不抢焦点、终端权限选项只勾选点击项，以及模型拒绝错误保留详情，并兼容本地调用监控。
- Mermaid 升至 `0.9.3`，合入 SVG 文本测量和字体回退，保留本地 UI 字体跟随及缓存通知。保留独立 AI 设置窗口、模型提供商刷新和项目面板添加文件上下文。
- 普通 Windows `cargo check` 通过；未运行测试、性能基准或跨平台验证。本次改动的三篇用户文档已格式化，整本检查仍报告 13 篇本次未改动的页面存在格式问题。

## 上次合并的关联适配（`02d47bf64f..504a7f2cf2`）

- 上次上游未新增 crate；`github_releases` 是更早已合入的依赖拆分，不重复计为该次新增。
- 协议库 `agent-client-protocol` 从 `3.6.0` 升到 `5.0.0`，同步 v1/v2 schema 路径、SDK 错误和取消语义；本地新增的 `conversation_view/turn_layout.rs` 也迁移到新路径。保留线程模型刷新、图片附件、项目面板文件上下文和本地会话布局，不恢复沙箱和遥测。
- 合入 ACP v2 提交状态行延迟显示，保留本地 `TailActivityView` 初始化、逐帧渲染和终端命令卡片样式；不引入已删云端提示的常量或入口。
- 远程项目技能的读取、分享、删除和创建改走项目接口；新增测试中的设置窗口构造明确使用 `SettingsWindowKind::Ai`，保留两套设置页初始化与路由。
- GPUI 缓存实体追踪改用上游嵌套访问作用域；删除本地重复的 `detect_list_row_entities`，列表缓存统一调用 `detect_accessed_entities`，重用行时按新接口恢复订阅。保留列表行缓存、测量缓存和失焦窗口交互限帧差异，并合入透明度缓存键及 arena 生命周期修复。
- 动画在有垂直同步时间时继续使用本地逐帧采样；无帧时间时改用执行器时钟，兼容上游时钟修复。macOS Metal 帧源、离屏截图和 Linux 背景效果协议按上游合入，均不恢复 iOS/Web 平台。
- 合入 `git.auto_fetch`（默认关闭）、Git 图引用列、文件拖放、提交高亮、调试器默认尺寸及终端/差异视图滚轮缩放。设置窗口按本地 `SettingField` 类型构造，不恢复已删的 `organization_override` 字段；项目受限模式不运行任务/调试配置和工作树钩子。
- 远程服务构建产物按上游改名为 `remote-server`，打包、开发构建和保留的测试引用同步更新；Windows ZIP 内仍使用客户端所需的 `remote_server.exe`。
- 保持删除的 modify/delete 冲突共 41 个文件，包含沙箱/代理、网页搜索、协作、Web 平台、开发评测模块、通知存储、远程集成测试、可视化测试运行器、nix 和沙箱测试脚本。拒绝自动加入的 `gpui_web` 开发依赖及只涉及该平台的图片示例改动；可视化测试及已删文档预处理器的改名不合入。
- `Cargo.lock` 取上游后由 `cargo check` 自动整理，不手工编辑。普通 Windows `cargo check` 已通过；未运行测试、基准或跨平台构建。改动的四篇用户文档通过 Prettier 检查；整本检查仍有 7 篇既有格式问题，本次保留原状以避免无关改动。
