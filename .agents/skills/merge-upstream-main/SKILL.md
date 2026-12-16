---
name: merge-upstream-main
description: 把上游 Zed 最新正式版合并进精简版分支 zed-lite，暂不合入发布后的提交。按精简边界合入已有功能的修复和必要依赖重构，拒绝恢复已删功能或引入无关新模块；分析冲突后停下汇报、不提交。Use when the user asks to pull or merge remote main, sync upstream, merge the latest stable release into zed-lite, or resolve conflicts from such a merge (拉取 main、合并 main、同步上游、合并最新正式版、合并冲突).
---

# 合并上游最新正式版到 zed-lite

即使用户说“合并 main”，也只合并截至最新正式版标签的代码。发布后尚未进入正式版的提交（包括小修复）留到后续正式版再合入。

`zed-lite` 是上游 zed 的精简版：已确认删除的 crate 和功能以清单为准，AI 部分（`agent*`、`language_model*`、`edit_prediction*`）改动很多。合并目标：吸收上游修复和被依赖的重构，不带回已删的模块和功能，并让本分支和上游的差异尽量小。

- `origin` = github.com/zed-industries/zed（上游），`gitee` = 用户的精简版远程。
- **开始前必须读 [lite-scope.md](lite-scope.md)**，它是判断“要不要”的依据。
- 环境是 Windows PowerShell：不用 `head`/`grep`/`tail`，用 git 自带参数或 `Select-Object`。

## 流程

```
- [ ] 1. 准备
- [ ] 2. 预分析
- [ ] 3. 合并但不提交
- [ ] 4. 逐文件分类处理
- [ ] 5. 验证
- [ ] 6. 更新 lite-scope.md 并汇报（不提交）
```

### 1. 准备

```powershell
git branch --show-current   # 必须是 zed-lite
git status --short          # 发起新合并前必须为空，否则停下问用户
```

查询 [Zed 最新正式版](https://api.github.com/repos/zed-industries/zed/releases/latest)，确认 `draft` 和 `prerelease` 均为 `false`，且 `tag_name` 格式为 `v数字.数字.数字`。用该标签替换 `<tag>`，只拉取这个标签：

```powershell
git fetch --no-tags origin "refs/tags/<tag>"
git rev-parse --verify 'FETCH_HEAD^{commit}'
```

逐条执行，查询、校验、拉取或解析失败就停下汇报，禁止改用 `origin/main`。记录标签和解析出的完整提交哈希，后文的 `<release-sha>` 一律替换为这个固定值。

若用户要求继续处理已有合并冲突，核对 `git rev-parse MERGE_HEAD` 与该值一致后直接进入第 4 步，否则停下请用户确认。

执行 `git merge-base --is-ancestor <release-sha> HEAD`：退出码 0 表示已包含该正式版，直接汇报并结束，不回退现有提交；1 才继续预分析，其他退出码停下汇报错误。

### 2. 预分析

```powershell
git rev-list --left-right --count HEAD...<release-sha>
git log --oneline HEAD..<release-sha>
git diff --name-status HEAD...<release-sha>
```

- 提交信息用于初步判断修复、重构或新功能；最终以 diff、代码入口和调用链为准。逐项审查本次全部变更文件，`lite-scope.md` 是已确认的精简边界，不是审查白名单；清单未提及的改动也不能跳过。
- 找出上游新增的目录，尤其是 HEAD 里不存在的 `crates/<name>/`；用 `git merge-base HEAD <release-sha>` 和历史区分“本分支已删除”与“上游后来新增”，不能只按两端目录差集判断。
- 待合入的提交太多（例如超过 200 个）时，可分批审查，合并目标仍是同一个正式版提交。

### 3. 合并但不提交

```powershell
git merge --no-ff --no-commit <release-sha>
```

需要放弃时用 `git merge --abort`。

### 4. 逐文件分类处理

列出状态：`git status --short`，冲突文件：`git diff --name-only --diff-filter=U`。

**上游新 crate**

- 检查保留的模块是否依赖它：`git grep -n "<crate_name>" -- "*Cargo.toml"`，以及 `git grep -n "<crate_name>::"`。
- 被保留模块依赖（通常是上游从已有 crate 拆分或改名出来的）：**合入**，记到 lite-scope.md 的“因被依赖而合入”。
- 纯新功能：`git rm -r crates/<name>`，并撤回根 `Cargo.toml`（workspace `members`、`[workspace.dependencies]`）和其他 crate 的 `Cargo.toml` 里对它的引用。

**本分支已删除、上游又修改（modify/delete 冲突）**

保持删除：`git rm <path>`。

**已有模块、无冲突**

- 修复和重构直接保留。
- 以下范围中本次发生变化的文件，**即使没冲突也要逐个看 diff**：`git diff HEAD -- <path>`。属于 lite-scope.md 中已砍功能的改动要去掉；保留行为要沿调用链成组核对，不能只保留界面或注册中的一侧。
  - AI 核心与连接：`crates/agent*`、`crates/acp_thread`、`crates/language_model*`、`crates/edit_prediction*`、`crates/copilot*`。
  - 配置与设置窗口：`crates/settings_content/` 的 AI 配置类型、`crates/settings_ui/src/settings_ui.rs`、`page_data.rs` 和相关子页/组件。保留独立 AI 窗口、按页面/配置路径路由及两套页面初始化。
  - 应用与跨模块入口：`crates/zed/src/main.rs`、`crates/zed/src/zed.rs`、`crates/zed/src/zed/edit_prediction_registry.rs`、`crates/zed_actions/src/lib.rs`、`crates/project_panel/src/project_panel.rs` 及本次 diff 涉及的其他调用方。保留提供商变化后的线程模型刷新，以及 `AddFilesToThread` 的菜单、动作和插入/预填充链路。
- 检查合入的代码有没有引用已删 crate 或已删符号，有就按精简版现有结构做最小适配，不恢复已删功能。

**内容冲突**

1. 弄清上游意图：`git log --oneline HEAD..<release-sha> -- <file>`，`git show <sha> -- <file>`。正式版完整文件：`git show <release-sha>:<path>`。
2. 理解本分支实现：用 `SembleSearch`（英文 query）找对应实现和调用方，用 `SembleFindRelated` 扩展，用 `Read` 确认。AI 部分必须把调用链追踪完整再决定，不能简单选 ours 或 theirs。
3. 按优先级取舍：
   - 和精简无关的地方，用上游写法（减少以后的冲突）。
   - 只在为精简必须改的地方，保留本分支写法。
   - 两边都有明确缺陷时才写第三种写法，并在汇报里说明理由。
   - 上游的 bug 修复要保留；上游借冲突带回的已删功能要拒绝。

**非 crate 文件**

- `assets/settings/default.json`：去掉 lite-scope.md 中已删设置项的新增或修改。
- `assets/keymaps/*.json`：去掉已删命名空间的绑定；部分删除的命名空间逐条对照本分支现状。
- 根 `Cargo.toml`：跟随上面对 crate 的决定。
- `.github/workflows`、`docs/`、`script/`、`nix/` 等：本分支已删的文件保持删除；只涉及已删 crate 的改动不合入。

**`Cargo.lock`**

不手工编辑。冲突时取上游版本，由第 5 步的 `cargo check` 自动整理：

```powershell
git checkout --theirs Cargo.lock
git add Cargo.lock
```

### 5. 验证

本 skill 内的两个例外（覆盖全局规则中“语义搜索为主、不主动构建”的默认做法）：

- 需要**找全**的检查用 `git grep -n <精确符号>`，例如已删 crate 名、已删 action、被移除的函数是否还被引用。理解代码仍以 `SembleSearch` 为主。
- 收尾运行 `cargo check`。失败时定位根因并修复，再重跑，直到通过。

```powershell
git diff --name-only --diff-filter=U          # 必须为空
git grep -n -e "<<<<<<<" -e ">>>>>>>" -- crates assets
cargo check
```

### 6. 收尾

- 更新 [lite-scope.md](lite-scope.md)：本次正式版标签及提交哈希、新拒绝的 crate/功能/设置项、因被依赖而合入的 crate。
- **不执行 `git commit`**，停下按下面的模板汇报，由用户确认后自己提交。

## 汇报模板

```markdown
## 合并上游正式版 <tag> 汇报

上游范围：HEAD..<release-sha>，共 N 个待合入提交。

### 跳过的新 crate / 功能
- <crate 或功能>：<理由>

### 因被依赖而合入的新 crate
- <crate>：被 <模块> 依赖

### 保持删除的文件
- <路径或目录>（N 个文件）

### 合入的修复
- <sha> <简述>

### 冲突处理
- <文件>：采用 上游 / 本分支 / 合成，理由：<一句话>

### cargo check
<通过 / 失败及原因>

### 需要用户确认
- <不确定的取舍>
```
