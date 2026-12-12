---
title: Privacy for Business - Zed Business
description: How Zed Business handles data privacy across your organization, including enforced protections for prompts and feedback data.
---

# Privacy for Business

Zed Business removes the per-member data-sharing options that Free and Pro
expose. These protections are on by default for every Business organization.
Administrators can adjust them from
[Admin Controls](./admin-controls.md); individual members can't opt in or out.

## What's enforced by default

For all members of a Zed Business organization:

- **No prompt sharing:** Conversations and prompts are never shared with Zed.
  Members can't opt into
  [AI feedback via ratings](../ai/ai-improvement.md#ai-feedback-with-ratings).
  Administrators can enable Agent Thread Feedback to allow this.
- **No edit prediction data sharing:** Zed does not collect code context
  from GitHub Copilot inline completions. Copilot handles requests under
  GitHub's terms.

Feedback controls are enforced server-side for submissions to Zed. GitHub
Copilot requests are handled separately under GitHub's terms.

## How individual plans differ

On Free and Pro, data sharing is opt-in:

- Members can rate AI responses, which shares that conversation with Zed.

Neither option is available to Zed Business members.

## What data still leaves the organization

These controls cover what Zed stores and trains on. They don't change how AI inference works: when members use Zed's hosted models, prompts and code context are still sent to the relevant provider (Anthropic, OpenAI, Google, etc.) to generate responses. Zed maintains no-training commitments with these providers, and zero-data-retention commitments for all models except [provider-designated models with safety retention](../ai/privacy-and-security.md#provider-safety-retention), such as Anthropic's Covered Models. See [AI Privacy](../ai/privacy-and-security.md#data-retention-and-training) for details.

[Bring-your-own-key](../ai/llm-providers.md), [gateways](../ai/use-a-gateway.md), [local or self-hosted models](../ai/use-a-local-model.md), [External Agents](../ai/external-agents.md), and [Terminal Threads](../ai/terminal-threads.md) are subject to each provider, gateway, server, agent, or CLI's own terms.

## Additional admin controls

Administrators have additional options in [Admin Controls](./admin-controls.md):

- Disable Zed-hosted models entirely via the Zed Model Provider toggle, so no
  prompts reach Zed's infrastructure
- Disable Agent Thread Feedback
- Disable real-time collaboration

See [Admin Controls](./admin-controls.md) for the full list.
