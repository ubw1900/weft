use acp_thread::ProcessOutput;
use agent_client_protocol::v2::schema as acp_v2;
use anyhow::Result;
use futures::FutureExt as _;
use gpui::{App, AppContext as _, AsyncApp, Entity, SharedString, Task};
use project::Project;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use crate::{AgentTool, ThreadEnvironment, ToolCallEventStream, ToolInput};

/// Executes a shell one-liner and returns the combined output.
///
/// This tool spawns a process using the user's shell, reads from stdout and stderr (preserving the order of writes), and returns a string with the combined output result.
///
/// Use this tool for builds, tests, git, package managers, and other commands that need a shell. When the dedicated tools below are available, do not use it to search, find, read, or edit project files, including with PowerShell equivalents:
/// - Search contents: `grep` tool, not `grep`, `rg`, `findstr`, or `Select-String`.
/// - Find paths: `find_path` tool, not `find` or recursive `ls`/`Get-ChildItem`.
/// - Read files: `read_file` tool, not `cat`, `head`, `tail`, `sed`, or `Get-Content`.
/// - Edit files: `edit_file` or `write_file` tool, not `sed -i`, redirection, or `Set-Content`.
///
/// Exceptions: searching files the `grep` tool cannot reach (ignored by `.gitignore`, outside the project, in a remote project, binary, or over its size limit), viewing lines too long for `read_file`, searching git history, and filtering another command's output by content.
///
/// Run independent commands as separate parallel calls. Chain only commands that depend on each other, using the syntax of the current shell.
///
/// The output results will be shown to the user already, only list it again if necessary, avoid being redundant.
///
/// Always set the working directory with the `cd` parameter, never with `cd` inside `command`.
///
/// Do not generate terminal commands that use shell substitutions or interpolations such as `$VAR`, `${VAR}`, `$(...)`, backticks, `$((...))`, `<(...)`, or `>(...)`. Resolve those values yourself before calling this tool, or ask the user for the literal value to use.
///
/// Do not pipe output to `head`, `tail`, or similar output-filtering commands just to reduce what you receive. Instead, use `head_lines` and/or `tail_lines`; this keeps the terminal output visible to the user in real time while limiting only the final output sent back to you. When both are specified, the first `head_lines` lines are returned, then a blank line, then the last `tail_lines` lines. Avoid requesting too many lines, or the response may waste tokens or exceed the context window.
///
/// Without `head_lines` or `tail_lines`, only the end of the output is returned, up to the configured byte limit (16 KiB by default).
///
/// Do not use this tool for commands that run indefinitely, such as servers (like `npm run start`, `npm run dev`, `python -m http.server`, etc) or file watchers that don't terminate on their own.
///
/// For potentially long-running commands, prefer specifying `timeout_ms` to bound runtime. If a command times out, report it and let the user decide whether to rerun it with a longer timeout.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
pub struct TerminalToolInput {
    /// The one-liner command to execute. Do not include shell substitutions or interpolations such as `$VAR`, `${VAR}`, `$(...)`, backticks, `$((...))`, `<(...)`, or `>(...)`; resolve those values first or ask the user for the literal value to use.
    pub command: String,
    /// Working directory: a project root directory or any subdirectory of one, given by name or absolute path.
    pub cd: String,
    /// Optional maximum runtime (in milliseconds). If exceeded, the running terminal task is killed.
    pub timeout_ms: Option<u64>,
    /// Return only the first N lines of terminal output to the model after the command finishes.
    #[serde(default)]
    pub head_lines: Option<usize>,
    /// Return only the last N lines of terminal output to the model after the command finishes.
    #[serde(default)]
    pub tail_lines: Option<usize>,
}

struct TerminalToolRequest {
    command: String,
    cd: String,
    timeout_ms: Option<u64>,
    selection: TerminalOutputSelection,
}

impl From<TerminalToolInput> for TerminalToolRequest {
    fn from(input: TerminalToolInput) -> Self {
        Self {
            command: input.command,
            cd: input.cd,
            timeout_ms: input.timeout_ms,
            selection: TerminalOutputSelection {
                head_lines: input.head_lines,
                tail_lines: input.tail_lines,
            },
        }
    }
}

pub struct TerminalTool {
    project: Entity<Project>,
    environment: Rc<dyn ThreadEnvironment>,
}

impl TerminalTool {
    pub fn new(project: Entity<Project>, environment: Rc<dyn ThreadEnvironment>) -> Self {
        Self {
            project,
            environment,
        }
    }
}

impl AgentTool for TerminalTool {
    type Input = TerminalToolInput;
    type Output = String;

    const NAME: &'static str = "terminal";

    fn kind() -> acp_v2::ToolKind {
        acp_v2::ToolKind::Execute
    }

    fn allow_in_restricted_mode() -> bool {
        false
    }

    fn retains_raw_output_in_ui() -> bool {
        false
    }

    fn initial_title(
        &self,
        input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        terminal_initial_title(input.map(|input| input.command))
    }

    fn replay(
        &self,
        _input: Self::Input,
        output: Self::Output,
        event_stream: ToolCallEventStream,
        _cx: &mut App,
    ) -> Result<()> {
        event_stream
            .update_fields(|update| update.content(vec![acp_v2::ToolCallContent::from(output)]));
        Ok(())
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx| {
            let input = input.recv().await.map_err(|e| e.to_string())?;
            run_terminal_tool(
                self.project.clone(),
                self.environment.clone(),
                input.into(),
                event_stream,
                cx,
            )
            .await
        })
    }
}

fn terminal_initial_title(input: Result<String, serde_json::Value>) -> SharedString {
    input.map_or_else(|_| "".into(), Into::into)
}

async fn run_terminal_tool(
    project: Entity<Project>,
    environment: Rc<dyn ThreadEnvironment>,
    input: TerminalToolRequest,
    event_stream: ToolCallEventStream,
    cx: &mut AsyncApp,
) -> Result<String, String> {
    let selection = input.selection;
    let (working_dir, authorize) = cx.update(|cx| {
        let working_dir = working_dir(&input.cd, &project, cx).map_err(|err| err.to_string())?;
        let context =
            crate::ToolPermissionContext::new(TerminalTool::NAME, vec![input.command.clone()]);
        let authorize =
            event_stream.authorize(SharedString::new(input.command.clone()), context, cx);
        Result::<_, String>::Ok((working_dir, authorize))
    })?;

    authorize.await.map_err(|e| e.to_string())?;
    if event_stream.was_cancelled_by_user() {
        return Err("Terminal tool cancelled by user".into());
    }

    if let Some(binding) = &event_stream.collaboration {
        cx.update(|cx| binding.validate_terminal(working_dir.as_deref(), &input.command, cx))
            .map_err(|error| error.to_string())?;
    }
    if let Some(review) = &event_stream.review {
        cx.update(|cx| review.validate_terminal(working_dir.as_deref(), &input.command, project.read(cx), cx))
            .map_err(|error| error.to_string())?;
    }

    let output_byte_limit = if selection.is_enabled() {
        None
    } else {
        Some(cx.update(|cx| agent_settings::AgentSettings::get_global(cx).terminal_output_limit_bytes))
    };
    let command_start = event_stream.isolated_member().map(|binding| {
        binding.start_command(event_stream.tool_call_id().0.to_string(), input.command.clone())
    }).transpose().map_err(|error| error.to_string())?;
    cx.update(|cx| event_stream.goal_command_started(
        &input.command, working_dir.as_deref(), project.read(cx), cx,
    ));
    let terminal = environment
        .create_terminal(
            input.command.clone(),
            Vec::new(),
            working_dir,
            output_byte_limit,
            cx,
        )
        .await
        .map_err(|e| format!("{e:#}"))?;

    let terminal_id = terminal.id(cx).map_err(|e| e.to_string())?;
    event_stream.update_fields(|update| {
        update.content(vec![acp_v2::ToolCallContent::Terminal(
            acp_v2::Terminal::new(terminal_id),
        )])
    });

    let timeout = input.timeout_ms.map(Duration::from_millis);
    let mut timed_out = false;
    let mut user_stopped_via_signal = false;
    let wait_for_exit = terminal.wait_for_exit(cx).map_err(|e| e.to_string())?;

    match timeout {
        Some(timeout) => {
            let timeout_task = cx.background_executor().timer(timeout);
            futures::select! {
                _ = wait_for_exit.clone().fuse() => {},
                _ = timeout_task.fuse() => {
                    timed_out = true;
                    terminal.kill(cx).map_err(|e| e.to_string())?;
                    wait_for_exit.await;
                }
                _ = event_stream.cancelled_by_user().fuse() => {
                    user_stopped_via_signal = true;
                    terminal.kill(cx).map_err(|e| e.to_string())?;
                    wait_for_exit.await;
                }
            }
        }
        None => {
            futures::select! {
                _ = wait_for_exit.clone().fuse() => {},
                _ = event_stream.cancelled_by_user().fuse() => {
                    user_stopped_via_signal = true;
                    terminal.kill(cx).map_err(|e| e.to_string())?;
                    wait_for_exit.await;
                }
            }
        }
    }

    let user_stopped_via_signal = user_stopped_via_signal || event_stream.was_cancelled_by_user();
    let stopped = terminal.was_stopped_by_user(cx);
    let output = terminal.current_output(cx).map_err(|e| e.to_string())?;
    if !timed_out && !user_stopped_via_signal && matches!(stopped, Ok(false))
        && let Some(exit_code) = output.exit_status.as_ref().filter(|status| status.signal.is_none()).and_then(|status| status.exit_code)
    {
        if let Some(start) = command_start
            && let Err(error) = cx.background_spawn(async move { start.finish(exit_code) }).await
        {
            log::warn!("协作终端执行证据未记录：{error:#}");
        }
        if exit_code == 0 && let Some(review) = &event_stream.review {
            review.record_command();
        }
    }
    event_stream.goal_command_finished(
        &output,
        timed_out,
        user_stopped_via_signal || !matches!(stopped, Ok(false)),
        selection.is_enabled(),
    );
    let user_stopped_via_terminal = stopped.unwrap_or(false);
    Ok(process_content(
        output,
        &input.command,
        timed_out,
        user_stopped_via_signal || user_stopped_via_terminal,
        selection,
        output_byte_limit,
    ))
}

#[derive(Clone, Copy, Debug, Default)]
struct TerminalOutputSelection {
    head_lines: Option<usize>,
    tail_lines: Option<usize>,
}

impl TerminalOutputSelection {
    fn is_enabled(self) -> bool {
        self.head_lines.is_some() || self.tail_lines.is_some()
    }
}

fn select_terminal_output_lines(output: &str, selection: TerminalOutputSelection) -> String {
    match (selection.head_lines, selection.tail_lines) {
        (None, None) => output.to_string(),
        (Some(head_lines), None) => output
            .lines()
            .take(head_lines)
            .collect::<Vec<_>>()
            .join("\n"),
        (None, Some(tail_lines)) => {
            let lines = output.lines().collect::<Vec<_>>();
            let start = lines.len().saturating_sub(tail_lines);
            lines[start..].join("\n")
        }
        (Some(head_lines), Some(tail_lines)) => {
            let lines = output.lines().collect::<Vec<_>>();
            let head = lines
                .iter()
                .take(head_lines)
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            let tail_start = lines.len().saturating_sub(tail_lines);
            let tail = lines[tail_start..].join("\n");
            format!("{head}\n\n{tail}")
        }
    }
}

fn process_content(
    output: ProcessOutput,
    command: &str,
    timed_out: bool,
    user_stopped: bool,
    selection: TerminalOutputSelection,
    output_byte_limit: Option<u64>,
) -> String {
    let trimmed = output.output.trim();
    let selected = select_terminal_output_lines(trimmed, selection);
    let is_empty = selected.is_empty();

    // The terminal truncates on a UTF-8 boundary, so the retained suffix can
    // end up empty even though output was discarded (e.g. the limit lands
    // inside a multi-byte character). Report the truncation in that case too.
    let truncation_note = if output.truncated {
        let retained_bytes = trimmed.len();
        let limit = output_byte_limit.unwrap_or(retained_bytes as u64);
        let mut note = format!(
            "Command output too long: showing only the last {retained_bytes} bytes, truncated at the {limit}-byte limit."
        );
        if !user_stopped {
            note.push_str(
                "\n\nIf the part you need appears earlier in the output, re-run the command with head_lines - only if it is safe to repeat.",
            );
        }
        Some(note)
    } else {
        None
    };

    let fenced = format!("```\n{selected}\n```");
    let content = if let Some(note) = &truncation_note {
        format!("{note}\n\n{fenced}")
    } else {
        fenced
    };

    let result = if user_stopped {
        if is_empty {
            "The user stopped this command. No output was captured before stopping.\n\n\
            Since the user intentionally interrupted this command, ask them what they would like to do next \
            rather than automatically retrying or assuming something went wrong."
                .to_string()
        } else {
            format!(
                "The user stopped this command. Output captured before stopping:\n\n{content}\n\n\
                Since the user intentionally interrupted this command, ask them what they would like to do next \
                rather than automatically retrying or assuming something went wrong."
            )
        }
    } else if timed_out {
        if is_empty {
            format!("Command \"{command}\" timed out. No output was captured.")
        } else {
            format!("Command \"{command}\" timed out. Output captured before timeout:\n\n{content}")
        }
    } else {
        match output
            .exit_status
            .as_ref()
            .and_then(|status| status.exit_code)
        {
            Some(0) => {
                if is_empty {
                    "Command executed successfully.".to_string()
                } else {
                    content
                }
            }
            Some(exit_code) => {
                if is_empty {
                    format!("Command \"{command}\" failed with exit code {exit_code}.")
                } else {
                    format!("Command \"{command}\" failed with exit code {exit_code}.\n\n{content}")
                }
            }
            None => {
                if is_empty {
                    "Command terminated unexpectedly. No output was captured.".to_string()
                } else {
                    format!("Command terminated unexpectedly. Output captured:\n\n{content}")
                }
            }
        }
    };

    if is_empty {
        if let Some(note) = truncation_note {
            format!("{result}\n\n{note}")
        } else {
            result
        }
    } else {
        result
    }
}

fn working_dir(cd: &str, project: &Entity<Project>, cx: &mut App) -> Result<Option<PathBuf>> {
    let project = project.read(cx);

    if cd == "." || cd.is_empty() {
        let mut worktrees = project.worktrees(cx);
        match worktrees.next() {
            Some(worktree) => {
                anyhow::ensure!(
                    worktrees.next().is_none(),
                    "'.' is ambiguous in multi-root workspaces. Please specify a root directory explicitly.",
                );
                Ok(Some(worktree.read(cx).abs_path().to_path_buf()))
            }
            None => Ok(None),
        }
    } else {
        let path_style = project.path_style(cx);
        let worktree_roots = project
            .worktrees(cx)
            .filter_map(|worktree| {
                let worktree = worktree.read(cx);
                let root_dir = worktree.root_dir()?;
                Some((worktree.root_name_str(), root_dir.to_path_buf()))
            })
            .collect::<Vec<_>>();

        if let Some(dir) = resolve_cd_in_worktrees(cd, path_style, &worktree_roots) {
            Ok(Some(dir))
        } else {
            anyhow::bail!("`cd` 目录 {cd:?} 不在项目的任何根目录中。")
        }
    }
}

fn resolve_cd_in_worktrees(
    cd: &str,
    path_style: util::paths::PathStyle,
    worktree_roots: &[(&str, PathBuf)],
) -> Option<PathBuf> {
    let cd_path = path_style.normalize_lexically(cd);
    let is_absolute = path_style.is_absolute(&cd_path);

    worktree_roots.iter().find_map(|(root_name, abs_path)| {
        let abs_path = path_style.normalize_lexically(abs_path);
        let prefix: &Path = if is_absolute {
            &abs_path
        } else {
            Path::new(*root_name)
        };
        let subpath = path_style.strip_prefix(&cd_path, prefix).ok()?;
        let resolved_path = if subpath.is_empty() {
            abs_path.clone()
        } else {
            path_style.normalize_lexically(path_style.join(&abs_path, subpath))
        };

        path_style
            .starts_with(&resolved_path, &abs_path)
            .then_some(resolved_path)
    })
}
