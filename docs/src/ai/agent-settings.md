---
title: Agent Settings - Zed
description: Map the AI settings pages to Zed AI setup for LLM providers, External Agents, MCP servers, and related settings.
---

# Agent Settings

Agent Settings live in the **AI** section of the Settings Editor, which configures model providers, External Agents, and MCP servers.
Open it with {#action agent::OpenSettings} (also available from the top-right menu in the [Agent Panel](./agent-panel.md)), which takes you straight to the AI page.
You can also reach the same page with {#action zed::OpenSettings} and selecting **AI** in the sidebar.

Within the AI page, LLM Providers, External Agents, and MCP Servers each open as their own sub-page under the **General** section.

| Surface         | Opens with                      | Use it for                                                                  |
| --------------- | ------------------------------- | --------------------------------------------------------------------------- |
| Settings Editor | {#action agent::OpenSettings}   | AI settings: LLM providers, External Agents, MCP servers, and related pages |
| Settings file   | {#action zed::OpenSettingsFile} | Direct JSON edits and settings not exposed in UI                            |

For general settings mechanics, see [Configuring Zed](../configuring-zed.md).

## LLM Providers {#llm-providers}

The `LLM Providers` section configures model providers for Zed AI features, including Zed Agent, Inline Assistant, Git commit generation, thread summaries, and similar model-backed features.

Use this section to:

- sign in to supported subscription-backed providers
- enter provider API keys
- add OpenAI-compatible providers
- remove providers

For the model-access paths and provider-specific setup, see [LLM Providers](./llm-providers.md).

## Feature-Specific Settings {#feature-specific-settings}

Some Zed AI features have their own model or prompt settings in `settings.json`, including:

- `agent.inline_assistant_model`
- `agent.commit_message_model`
- `agent.thread_summary_model`
- `agent.compaction_model`
- `agent.subagent_model`
- `agent.commit_message_instructions`
- `agent.inline_alternatives`

Use `agent.commit_message_instructions` for instructions that apply only to generated Git commit messages:

```json [settings]
{
  "agent": {
    "commit_message_instructions": "Use the Conventional Commits format: <type>(<scope>): <description>."
  }
}
```

For feature-specific model examples, see [Feature-specific Models](#feature-specific-models).

## Automatic Compaction {#automatic-compaction}

Zed Agent can automatically compact long threads before they reach the selected model's context window. Compaction summarizes earlier messages and keeps the conversation usable without starting a new thread.

Automatic compaction is enabled by default. It triggers when 30,000 tokens or fewer remain in the model's effective context window. For example, with a 260,000-token window, compaction triggers at 230,000 tokens used. To change the threshold, open the Settings Editor and search for `auto_compact`.

Or add this to your settings.json:

```json [settings]
{
  "agent": {
    "auto_compact": {
      "enabled": true,
      "threshold": 30000
    }
  }
}
```

Set `threshold` to a positive integer. Older string settings such as `"auto"` and `"90%"`, and non-positive values, are no longer valid and fall back to the default. An existing positive value now specifies tokens remaining, not tokens used.

Zed generates a summary only when compaction is triggered, not in advance. Set `agent.auto_compact.enabled` to `false` in settings.json to disable automatic compaction.

You can compact a Zed Agent thread manually at any time by typing `/compact` in the Agent Panel message editor. For more on thread token usage and compaction behavior, see [Token Usage and Compaction](./agent-panel.md#token-usage).

## Compaction Model {#compaction-model}

By default, context compaction (both `/compact` and auto-compaction) uses the thread's currently selected model. Set `agent.compaction_model` to use a different model:

```json [settings]
{
  "agent": {
    "default_model": {
      "provider": "anthropic",
      "model": "claude-opus-4-6"
    },
    "compaction_model": {
      "provider": "anthropic",
      "model": "claude-sonnet-4-5"
    }
  }
}
```

**Notes:**

- The configured model should have a context window at least as large as the thread's primary model for predictable behavior.

## External Agents {#external-agents}

The External Agents section configures ACP-integrated agents.

Use `Add Agent` to:

- `Install from Registry`
- `Add Custom Agent`

For setup details and support boundaries, see [External Agents](./external-agents.md).

## MCP Servers {#mcp-servers}

The `MCP Servers` page configures Model Context Protocol servers connected to Zed.

Use `Add Server` (in the page header) to:

- `Add Local Server`
- `Add Remote Server`
- `Install from Extensions`

Each configured server row exposes:

- a `Configure` (gear) button to edit the server
- an `Uninstall` (trash) button to remove it
- a toggle to enable or disable it

For MCP setup, auth, server status, and agent-path boundaries, see [MCP](./mcp.md).

## Model Call Monitor {#model-call-monitor}

The model call monitor lists the calls Zed makes to language models, with their status, timing, and token usage. To open it, select the pulse icon at the bottom right of the status bar or run {#action agent::OpenModelMonitor} from the command palette. It opens in its own window, which you can move to another display or switch to full screen with `全屏`. Select a row to see that call's details in the same window.

The monitor covers Zed's own model requests, such as the Zed Agent, the Inline Assistant, and commit message generation. It can't see requests that [external agents](./external-agents.md) make from their own processes.

Records are kept for three days and then removed automatically. To delete all records and free their disk space, select `清空数据库` at the top of the monitor.

By default, Zed saves only the time, status, and usage of each call. To also save the full request and streamed response, turn on `详细模式` at the top of the monitor.

Or add this to your settings.json:

```json [settings]
{
  "language_models": {
    "request_monitor": {
      "detailed": true
    }
  }
}
```

> **Warn:** Detailed mode stores your prompts and code in a local database. It can take significant disk space during heavy use. See [AI Privacy](./privacy-and-security.md#ai-data-stored-locally).

## Related Configuration {#related-configuration}

Some AI settings are not configured on the AI settings pages:

| Task                                                         | Go to                                          |
| ------------------------------------------------------------ | ---------------------------------------------- |
| Choose which tools are available in a Zed Agent thread       | [Agent Profiles](./agent-profiles.md)          |
| Control whether tool calls are allowed, denied, or confirmed | [Tool Permissions](./tool-permissions.md)      |
| Configure reusable task instructions                         | [Skills](./skills.md)                          |
| Configure always-on personal or project instructions         | [Instructions](./instructions.md)              |
| Configure edit prediction providers                          | [Edit Prediction](./edit-prediction.md)        |

| Edit raw settings JSON                                       | [Configuring Zed](../configuring-zed.md)       |

## Feature-Specific Models {#feature-specific-models}

Zed supports feature-specific model settings for Inline Assistant, Git commit generation, thread summaries, and subagents. Configure these in settings when you need a different model for a specific workflow.

See [LLM Providers](./llm-providers.md) for model access, and [All Settings](../reference/all-settings.md) for the complete settings reference.

### Thread Title Model {#thread-title-model}

To choose the model that generates thread titles and summaries, open the Settings Editor and search for `thread_summary_model`. Titles use the selected model's default reasoning effort; `effort` in this setting is ignored.

Or add this to your settings.json:

```json [settings]
{
  "agent": {
    "thread_summary_model": {
      "provider": "anthropic",
      "model": "claude-sonnet-4-5"
    }
  }
}
```

### Subagent Models {#subagent-models}

By default, Zed Agent's subagents inherit the parent thread's model, reasoning effort, and speed. Set `agent.subagent_model` in `settings.json` to choose separate model, reasoning, and speed settings. You can override the model by asking the agent to use a specific model for a subagent. When that model matches the provider and model in `agent.subagent_model`, its `effort` and `speed` settings are preserved. This setting does not configure [External Agents](./external-agents.md).

Thinking is always enabled for models that support it. Open the model selector to choose a supported effort level: **Low**, **Medium**, **High**, or **Extra High**. Models can offer a subset of these levels. The **选项** section includes **Fast** when the model supports fast mode. Enabling Fast accepts the pricing notice shown below the switch.

Configure `agent.subagent_model` with a `provider` and `model`. To choose a reasoning effort for a model that supports it, also set `effort`:

```json [settings]
{
  "agent": {
    "subagent_model": {
      "effort": "low",
      "model": "claude-opus-4-6",
      "provider": "anthropic"
    }
  }
}
```

Choose an `effort` value supported by the selected model: `low`, `medium`, `high`, or `xhigh`. Omitting `effort` from this object does not inherit the parent's effort. It leaves effort to the selected provider and model's default behavior. The former `enable_thinking` setting is ignored and can be removed from your settings.

To find supported effort values:

1. Choose the target provider and model from the model selector in a new native Zed Agent thread, even if it is already selected, to save it as `agent.default_model`.
2. Open the model selector again and look under **思考强度**. If the model offers no effort choices, omit `effort`.
3. Choose a level and read `agent.default_model.effort` in `settings.json` for the exact value to use in `agent.subagent_model.effort`.

These controls change the current thread. They also update `agent.default_model` when the thread uses the default model, and a matching favorite model, unless the thread is [thread-only](./agent-panel.md#changing-models). Restore your previous selections afterward if needed.

The optional `speed` field accepts `"fast"` or `"standard"`. It applies only to models that support fast mode. Omitting it from `agent.subagent_model` leaves speed unspecified rather than inheriting the parent's speed.

| Model Selection                                                                         | Settings Applied                                                                                                                            |
| --------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------- |
| No specific model requested, and `agent.subagent_model` is unset                        | Inherits the parent thread's current effort and speed settings.                                                                             |
| No specific model requested, and `agent.subagent_model` is configured                   | Uses `effort` and `speed` from `agent.subagent_model`.                                                                                      |
| Requested model matches the provider and model in `agent.subagent_model`                | Uses `effort` and `speed` from `agent.subagent_model`.                                                                                      |
| Requested model differs from `agent.subagent_model`, or `agent.subagent_model` is unset | Uses matching `agent.default_model` settings. Without a match, uses the model's default effort when available and leaves speed unspecified. |

When using matching `agent.default_model` settings, unsupported or omitted `effort` falls back to the selected model's default effort, when available.

If the configured model is unavailable, subagents use the parent thread's model, effort, and speed settings.

The agent can only request a model for a subagent, not a separate effort or speed. Requesting the parent's own model is not the same as requesting no specific model: the table's rules for requested models apply instead of inheriting the parent's current settings. Subagents with a requested or configured model do not follow later changes to the parent's model, reasoning, or speed settings. Resuming a subagent keeps its existing model, reasoning, and speed settings.

### Subagent Types {#subagent-types}

The agent picks a subagent type with the `agent_type` parameter of the `spawn_agent` tool. Omitting it spawns a `general` subagent. The available types and their descriptions are listed in the agent's system prompt.

- `general`: has the same tools as the parent thread by default. Its model is `agent.subagent_model`.
- `scout`: enables `read_file`, `grep`, `find_path`, `list_directory`, `diagnostics`, `fetch`, `search_web`, `terminal`, and MCP tools by default. `find_references` and `go_to_definition` are only available when the project has a running language server. Its model is `agent.subagents.search_model`. The former type name `search` remains supported unless a custom type uses that name.
- Custom types from `agent.subagents.custom`, keyed by name. Each has a `description` the agent uses to decide when to call it, optional `instructions` added to the subagent's system prompt, an optional `model`, `tools`, and `mcp_tools`.

`tools` maps built-in tool names to `true` or `false`; unlisted tools keep the type's default (enabled for custom types). `mcp_tools` turns all MCP tools on or off. A subagent only ever gets tools that the parent thread's profile also enables.

Override the built-in types under `agent.subagents.general` and `agent.subagents.search` with the same `description`, `instructions`, `tools`, and `mcp_tools` fields. An empty `instructions` string removes the built-in instructions.

The rules above for `agent.subagent_model` apply to each type's own model. Set `agent.subagents.enabled` to `false` to stop offering the `spawn_agent` tool. A subagent's tools and instructions are fixed when it's created, so later changes don't affect existing subagents.

```json [settings]
{
  "agent": {
    "subagents": {
      "enabled": true,
      "search_model": {
        "provider": "anthropic",
        "model": "claude-haiku-4-5"
      },
      "search": {
        "tools": { "terminal": false }
      },
      "custom": {
        "reviewer": {
          "description": "Reviews a change and reports likely bugs.",
          "instructions": "Only report problems. Don't edit files.",
          "tools": { "edit_file": false, "write_file": false, "delete_path": false },
          "mcp_tools": false
        }
      }
    }
  }
}
```

You can also manage these settings on the **子代理** page of the AI settings window, which lists every type, lets you pick each one's model and effort, and lets you edit each type's description, instructions, and tools.

## Model Temperature {#model-temperature}

Most Zed AI features use the selected model's default generation behavior.
Use `agent.model_parameters` when you need to set a temperature for a provider,
a model, or a specific provider/model pair.

```json [settings]
{
  "agent": {
    "model_parameters": [
      {
        "provider": "anthropic",
        "model": "claude-sonnet-4-5",
        "temperature": 0.2
      }
    ]
  }
}
```

Zed checks matching entries from last to first. An entry can omit `provider` or
`model` to apply more broadly. For provider-specific model configuration such as
custom model entries, context windows, or gateway routing, see
[LLM Providers](./llm-providers.md) and the provider setup pages.

## Rules, Skills, and Instructions {#rules-skills-instructions}

Reusable Rules have been replaced by [Skills](./skills.md). Always-on Rules have moved to [Instructions](./instructions.md), including personal `AGENTS.md` and project instruction files.

Older builds or transitional UI may still refer to `Rules`. Use [Skills](./skills.md) for reusable task instructions and [Instructions](./instructions.md) for always-on context.
