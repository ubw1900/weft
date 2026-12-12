---
title: AI Feedback and Data - Zed
description: Understand opt-in AI feedback ratings, edit prediction data boundaries, and when Zed may retain AI data.
---

# AI Feedback and Data

Normal AI requests are not retained by Zed. For
[Zed-hosted models](../account/zed-hosted-models.md), provider agreements
prohibit training on your prompts or code context and require zero data
retention, except for
[provider-designated models with safety retention](./privacy-and-security.md#provider-safety-retention),
such as Anthropic's Covered Models.
This page covers the cases where Zed may retain AI data because you explicitly
shared it.

AI features in Zed include:

- [Agent Panel](./agent-panel.md)
- [Edit Prediction](./edit-prediction.md)
- [Inline Assistant](./inline-assistant.md)
- [Git commit generation](../git.md#ai-support-in-git)

For the broader request path and provider data boundaries, see
[AI Privacy](./privacy-and-security.md).

## Zed-Hosted Model Commitments {#data-retention-and-training}

Zed-hosted model zero-data-retention and no-training commitments, including the
exception for provider-designated models with safety retention (such as
Anthropic's Covered Models), are documented
on [AI Privacy](./privacy-and-security.md#data-retention-and-training).

## Response Ratings and Feedback {#ai-feedback-with-ratings}

You can rate AI responses or submit feedback to help improve Zed's system prompt,
tools, and AI product experience. Each share is opt-in, and sharing once does not
grant permission for future collection.

> **Warning:** Rating an AI response sends the conversation thread to Zed. The
> conversation thread includes your messages, AI responses, and thread metadata.
> If you do not want the thread persisted by Zed, do not rate the response.

### Data Collected from Feedback {#data-collected-ai-feedback}

For conversation threads you explicitly share through ratings or feedback, Zed
may store:

- your messages and AI responses in the conversation thread
- any commentary you include with your rating or feedback
- thread metadata, such as model used, token counts, and timestamps
- metadata about your Zed installation

If you do not rate responses or submit feedback, Zed does not store Customer Data
related to your AI feature usage for improvement.

Telemetry related to Zed's AI features is collected separately. This includes
metadata such as the AI feature being used and high-level interactions with the
feature to understand performance, such as agent response time or edit acceptance
and rejection. See [Telemetry](../telemetry.md) for details.

Collected feedback data is stored in Snowflake. Zed periodically reviews this
data to refine prompts, tools, and product behavior. Stored feedback data is
anonymized and stripped of sensitive information such as access tokens, user IDs,
and email addresses.

## Edit Prediction Data {#edit-predictions}

GitHub Copilot handles inline completion requests under GitHub's terms. Zed does
not provide a separate edit prediction data-retention setting.

## Business Controls {#business-controls}

On Zed Business, data sharing is off by default and controlled by organization
administrators. Administrators can prevent members from submitting agent thread
feedback. See [Privacy for Business](../business/privacy.md) and
[Admin Controls](../business/admin-controls.md#data-sharing).

## Applicable Terms {#applicable-terms}

See the [Zed Terms of Service](https://zed.dev/terms) for more.
