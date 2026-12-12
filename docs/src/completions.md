---
title: Code Completions - Zed
description: Zed's code completions from language servers and GitHub Copilot inline completions. Configure autocomplete behavior and documentation display.
---

# Completions

Zed supports two sources for completions:

1. "Code Completions" provided by Language Servers (LSPs) automatically installed by Zed or via [Zed Language Extensions](languages.md).
2. "Edit Predictions" provided by GitHub Copilot as inline completions. See [Edit Prediction](./ai/edit-prediction.md) for setup and keybindings.

## Language Server Code Completions {#code-completions}

When there is an appropriate language server available, Zed will provide completions of variable names, functions, and other symbols in the current file. You can disable these by adding the following to your Zed `settings.json` file:

```json [settings]
"show_completions_on_input": false
```

You can manually trigger completions with `ctrl-space` or by triggering the `editor::ShowCompletions` action from the command palette.

> Note: Using `ctrl-space` in Zed requires disabling the macOS global shortcut.
> Open **System Settings** > **Keyboard** > **Keyboard Shortcut**s >
> **Input Sources** and uncheck **Select the previous input source**.

For more information, see:

- [Configuring Supported Languages](./configuring-languages.md)
- [List of Zed Supported Languages](./languages.md)

## Edit Predictions {#edit-predictions}

GitHub Copilot provides inline completions as you type. You can accept a
completion with `tab` or configure another key binding in the
[edit prediction documentation](./ai/edit-prediction.md).
