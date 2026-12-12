---
title: Agent Profiles - Zed
description: Configure Zed Agent profiles for model selection, built-in tool availability, and MCP tool availability.
---

# Agent Profiles

Agent profiles control how the [Zed Agent](./zed-agent.md) behaves in a thread. A profile can set a default model and choose which [built-in tools](./tools.md) and MCP tools are available.

Profiles do not decide whether a tool call is allowed automatically. Use [Tool Permissions](./tool-permissions.md) to control allow, deny, and confirm behavior.

## Built-in Profiles {#built-in-profiles}

Zed includes four built-in profiles:

- `Write`: enables tools for reading, editing, and running commands.
- `Plan`: enables research, terminal, MCP, and planning tools, with instructions
  to research and write an implementation plan instead of changing your project.
  Project editing tools are disabled. Terminal and MCP tools remain available,
  but the agent is instructed not to use them to make changes.
  See [Plan Mode](#plan-mode).
- `Ask`: focuses on read-only codebase questions.
- `Minimal`: uses no project tools.

## Plan Mode {#plan-mode}

In the `Plan` profile, the agent reads your code, asks clarifying questions,
and then calls the `create_plan` tool. The plan is saved as a `.plan.md` file in
the `plans` folder of your Zed config directory, with its to-dos in the YAML
frontmatter.

The plan appears as a card in the thread:

- **Open** shows the plan in a tab, where you can check off to-dos, add new
  ones, and open the source file for editing. The tab's model picker is the
  same as the thread's: choosing a model, context window, or effort there
  changes the thread.
- **Build** switches the thread to the `Write` profile and asks the agent to
  implement the plan with the thread's current model.

The thread shows the request as a **Build** card with the plan name, not the full
plan text; click the name to open the plan. While building, the agent marks
to-dos as in progress or completed with the `update_todos` tool. Progress shows
in the plan bar above the message editor and is written back to the plan file.
Each
`update_todos` call appears in the thread as one line naming the change, such as
the to-do it started or completed. If you stop the agent, the to-do it was
working on shows as cancelled.

Follow-up messages in the `Plan` profile revise the existing plan file unless
you ask for a separate plan.

## Switch Profiles {#switch-profiles}

Picking a profile in the [Agent Panel](./agent-panel.md) also saves it as `agent.default_profile`, so new threads start with it. To change it for the current thread only, pick it with {#kb menu::SecondaryConfirm}; see [Changing Models](./agent-panel.md#changing-models).

Cycling profiles with {#kb agent::CycleModeSelector} only changes the current thread.


## Configure Profiles {#configure-profiles}

Open the profile selector in the [Agent Panel](./agent-panel.md) to switch between the built-in profiles. The selector does not provide a profile editor or list custom profiles.

You can configure profile settings directly in `settings.json`. Existing custom profiles remain in your settings.

## Profiles and Settings {#settings}

Profiles are stored under `agent.profiles` in your settings.

```json [settings]
{
  "agent": {
    "profiles": {
      "ask": {
        "name": "Ask",
        "tools": {
          "read_file": true,
          "grep": true,
          "terminal": false,
          "edit_file": false
        },
        "enable_all_context_servers": false,
        "context_servers": {},
        "default_model": {
          "provider": "zed.dev",
          "model": "claude-sonnet-4-5"
        }
      }
    }
  }
}
```

The exact model IDs and provider IDs depend on your configured [LLM Providers](./llm-providers.md).

## Profiles vs. Tool Permissions {#profiles-vs-tool-permissions}

| Setting          | Controls                                                              | Example                                   |
| ---------------- | --------------------------------------------------------------------- | ----------------------------------------- |
| Agent profile    | Whether a tool is available in a profile                              | Disable `terminal` in a read-only profile |
| Tool permissions | Whether a permission-gated tool call is allowed, denied, or confirmed | Always confirm `terminal` commands        |

If a tool is not available in the active profile, the Zed Agent cannot use it. If the tool is available and permission-gated, [Tool Permissions](./tool-permissions.md) still controls whether the tool call requires approval.

## Agent Path Boundaries {#agent-path-boundaries}

Agent profiles apply to the Zed Agent. External Agents and [Terminal Threads](./terminal-threads.md) do not use Zed Agent profiles unless their integration explicitly supports similar behavior.
