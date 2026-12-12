---
title: GitHub Copilot Inline Completions - Zed
description: Set up GitHub Copilot inline completions in Zed. Sign in to Copilot, configure when suggestions appear, and accept them as you type.
---

# Edit Prediction

Zed uses GitHub Copilot for AI inline completions. As you type, Zed requests a
completion from Copilot and displays the result inline. Press `tab` to accept a
suggestion.

For privacy and provider terms, see [AI Privacy](./privacy-and-security.md).

## Configure GitHub Copilot {#github-copilot}

Open the [Settings Editor](zed://settings/edit_predictions.providers) (`Cmd+,`
on macOS or `Ctrl+,` on Linux/Windows), search for `edit_predictions`, and set
`provider` to `copilot`:

```json [settings]
{
  "edit_predictions": {
    "provider": "copilot"
  }
}
```

To sign in to GitHub Copilot, click the Copilot icon in the status bar. A popup
window displays a device code. Copy the code, click **Connect to GitHub**, and
paste the code on the GitHub verification page. After authorization succeeds,
click **Done** to close the popup.

### GitHub Copilot Enterprise {#using-github-copilot-enterprise}

If your organization uses GitHub Copilot Enterprise, set the enterprise URI in
your settings file ([how to edit](../configuring-zed.md#settings-files)):

```json [settings]
{
  "copilot": {
    "enterprise_uri": "https://your.enterprise.domain"
  }
}
```

Replace `"https://your.enterprise.domain"` with the URL provided by your GitHub
Enterprise administrator. When you sign in through the Copilot icon, Zed opens
the configured enterprise URL for authentication.

## Display Modes {#switching-modes}

Edit Prediction has two display modes:

1. `eager` (default): display inline completions when there are no language
   server completions available.
2. `subtle`: display inline completions only while holding a modifier key (`alt`
   by default).

Set the mode in your settings file:

```json [settings]
{
  "edit_predictions": {
    "mode": "subtle"
  }
}
```

You can also switch modes from the Edit Prediction status bar menu.

## Default Key Bindings

On all platforms, you can accept an inline completion with `alt-tab`. On Linux
and Windows, `alt-tab` is often used by the system for switching windows, so
`alt-l` is also bound by default.

In `eager` mode, `tab` also accepts an inline completion unless the completion
menu is open. When the completion menu is open, `tab` accepts language server
completions. To insert whitespace with `tab`, dismiss the prediction with
{#kb editor::Cancel} first.

{#action editor::AcceptNextWordEditPrediction}
({#kb editor::AcceptNextWordEditPrediction}) accepts the current completion up
to the next word boundary.
{#action editor::AcceptNextLineEditPrediction}
({#kb editor::AcceptNextLineEditPrediction}) accepts the current completion up
to the next line boundary.

## Configuring Edit Prediction Keybindings {#edit-predictions-keybinding}

### Always Use Tab

To always use `tab` for accepting inline completions, regardless of whether the
language server completion menu is open, add this to your keymap:

```json [keymap]
[
  {
    "context": "Editor && edit_prediction",
    "bindings": {
      "tab": "editor::AcceptEditPrediction"
    }
  }
]
```

After that, {#kb editor::ComposeCompletion} remains available for accepting
language server completions.

### Always Use Alt-Tab

To stop using `tab` for accepting inline completions, unbind the default `tab`
binding in the eager edit prediction context:

```json [keymap]
[
  {
    "context": "Editor && edit_prediction",
    "unbind": {
      "tab": "editor::AcceptEditPrediction"
    }
  }
]
```

`alt-tab` remains available for accepting inline completions. On Linux and
Windows, `alt-l` does too unless you unbind it.

### Rebind Acceptance

To use another key, unbind the defaults and add your replacement:

```json [keymap]
[
  {
    "context": "Editor && edit_prediction",
    "unbind": {
      "alt-tab": "editor::AcceptEditPrediction",
      // Add this as well on Windows/Linux
      "alt-l": "editor::AcceptEditPrediction",
      "tab": "editor::AcceptEditPrediction"
    },
    "bindings": {
      "ctrl-enter": "editor::AcceptEditPrediction"
    }
  }
]
```

## Configuring the Prediction Debounce

The prediction debounce controls how long Zed waits after you stop typing before
requesting an inline completion from Copilot. Configure it in milliseconds:

```json [settings]
{
  "edit_predictions": {
    "copilot": {
      "prediction_debounce": 75
    }
  }
}
```

Set `prediction_debounce` to `0` to request a completion without an additional
delay. Normal request throttling can still apply.

## Disable Automatic Edit Predictions

You can disable inline completions while keeping manual triggering available.

### In Buffers

Set this in your settings file ([how to edit](../configuring-zed.md#settings-files)):

```json [settings]
{
  "show_edit_predictions": false
}
```

This hides every indication that a completion is available. You can still
trigger one with {#action editor::ShowEditPrediction}
or {#kb editor::ShowEditPrediction}.

### For Specific Languages

To hide inline completions for a language, set this in your settings file:

```json [settings]
{
  "languages": {
    "Python": {
      "show_edit_predictions": false
    }
  }
}
```

### In Specific Directories

To disable inline completions for specific directories or files, set this in
your settings file:

```json [settings]
{
  "edit_predictions": {
    "disabled_globs": ["~/.config/zed/settings.json"]
  }
}
```

### Turn Off Completely

Set the provider to `none` to turn off edit predictions:

```json [settings]
{
  "edit_predictions": {
    "provider": "none"
  }
}
```

## See also

- [Code Completions](../completions.md): Language server completions
- [AI Privacy](./privacy-and-security.md): AI request and data boundaries
