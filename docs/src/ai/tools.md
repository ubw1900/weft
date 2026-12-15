---
title: AI Agent Tools - Zed
description: Built-in tools for Zed's AI agent including file editing, code search, terminal commands, web search, skills, and diagnostics.
---

# Tools

Zed's built-in agent has access to these tools for reading, searching, and editing your codebase. These tools are used in the [Agent Panel](./agent-panel.md) during conversations with AI agents.

The exact tool list can vary by [Agent Profile](./agent-profiles.md), selected model provider, and Zed version.

You can configure permissions for tool actions, including situations where they are automatically approved, automatically denied, or require your confirmation on a case-by-case basis. See [Tool Permissions](./tool-permissions.md) for the list of permission-gated tools and details.

To add custom tools beyond these built-in ones, see [MCP servers](./mcp.md).

To choose which built-in tools and MCP tools are available in a Zed Agent thread, use [Agent Profiles](./agent-profiles.md). Profiles control tool availability; tool permissions control allow, deny, and confirm behavior.

## Read & Search Tools

### `diagnostics`

Gets errors and warnings for either a specific file or the entire project, useful after making edits to determine if further changes are needed.
When a path is provided, shows all diagnostics for that specific file.
When no path is provided, shows a summary of error and warning counts for all files in the project.

**Example:** After editing `src/parser.rs`, call `diagnostics` with that path to check for type errors immediately. After a larger refactor touching many files, call it without a path to see a project-wide count of errors before deciding what to fix next.

### `fetch`

Fetches a URL and returns its content as Markdown. Without a Tavily key, the tool
requests the page directly and converts HTML to Markdown locally. Plain text is
returned unchanged, and JSON is formatted in a code block.

If you configure a [Tavily API key](#search-web-tavily), `fetch` first uses Tavily
Extract with basic extraction and Markdown output. If the request fails, the URL
cannot be extracted, or the extracted content is empty, the tool falls back to
requesting the page directly.

`fetch` is governed by tool permissions, agent profiles, and project trust. It is not run inside the terminal OS sandbox, so terminal sandbox network grants such as `allow_hosts` and `allow_all_hosts` do not apply to it.

**Example:** Fetching a library's changelog page to check whether a breaking API change was introduced in a recent version before writing integration code.

### `grep`

Searches file contents across the project using regular expressions or literal text. Use it when you need exact or regex matches, such as the definition of a symbol whose name you know or every occurrence of it.

The tool respects `.gitignore`, includes hidden files, and skips binary files. You can narrow the search with a glob filter and set `ignoreCase` for case-insensitive matching.

To search a file or folder outside the project, use an absolute or `~`-prefixed path. On Windows, Git Bash paths such as `/e/project` are also accepted. The search follows your [`read_file` permissions](./tool-permissions.md) and global private-file and file-scan exclusions. When searching an external folder, files matching `read_file` deny or unapproved confirm rules are excluded; search a specific file to request confirmation. External paths are scanned without an index.

Use `outputMode` to choose what the search returns:

- `content` (default): Matching lines with file paths and line numbers, grouped by file. Set `context` to an integer from 0 (default) to 5 to include that many lines before and after each displayed match or ranked representative. For example, `context: 2` adds up to two lines on each side. Matches use `N: text` and surrounding lines use `N- text`. Overlapping context is shown once per page. It counts toward the byte budget but not ranking, match counts, `limit`, or `offset`. Lines longer than 500 Unicode characters are cropped around the first match or from the start of a context line, with omitted text marked. If the match itself exceeds 500 characters, the fragment shows its beginning. Use `read_file` for complete lines, functions, or control flow.
- `files_with_matches`: Each matching file's path and its first matching line number, in `path:line` format, with each file listed once and no code content. For example, `backend/src/router.rs:128` means the first match is on line 128, not that 128 lines match. Use this mode to locate files, then use `read_file` to read near the returned line. Other matches may be elsewhere in the file; use `content` to see additional locations.
- `count`: Each matching file's path followed by its number of matching lines, in `path:count` format. Unlike the line number in `files_with_matches`, this number is a total. Multiple matches on the same line count as one matching line. Each returned file's count covers the entire file.

`limit` defaults to 100 and must be greater than zero. In `content` mode, it limits matching lines across all project folders. In `files_with_matches` and `count` modes, it limits the number of matching files returned across all project folders. Files omitted by the limit are not included in the returned counts.

In `content` mode, the complete result text is limited to 64 KiB (65,536 bytes), including file paths, line numbers, and notices. In `files_with_matches` and `count` modes, the result body remains limited to 1,000,000 bytes before notices. Byte limits are not token limits.

Use `offset` to continue a search without returning earlier results again. It defaults to 0 and skips matching lines in `content` mode or matching files in the other modes. If more results remain after a count or byte limit, the tool returns `nextOffset`. Repeat the search with `offset` set to that value and keep the other parameters unchanged. For example, if the byte budget allows only 70 of 100 requested matching lines, `nextOffset=70` continues with the next matching line. A complete line or file entry must be displayed before it counts toward `nextOffset`. An offset beyond the results returns a no-more-results message.

With `rankBy`, suggested `read_file` ranges are independent of the roughly 750-byte chunks used for ranking. The tool uses syntax and query intent to choose a definition, test, or local block containing the match. It considers up to two nested blocks and the enclosing definition, normally omitting enclosing bodies over 200 lines. For 10 or fewer matching lines, it uses rules and keyword coverage only. For ranked searches, only ambiguous choices on the requested page use the existing query embedding to compare short excerpts, keyword coverage, and range length. This does not change result order or the representative line. If no suitable syntax node is available, the tool uses the search chunk. A `+N matches` note counts other matching lines in the suggested range.

In `content` mode the agent normally sets `rankBy` even for exact symbols and single-file searches. The English description specifies the trigger, object, and desired behavior rather than repeating `pattern`. For example, `cx.notify()` can be ranked by "refresh the conversation after processing a batch of streamed events". Ask for a definition, test, or example explicitly when that is the goal.

When more than 10 lines match, chunks compete by relevance across files. All 10 results can come from one file, and a path may recur to preserve score order. Much lower-scoring chunks are omitted from every page, so fewer than 10 results can remain. For multi-term intents, Weft uses the first 32 retained chunks as a reference and can extend reranking up to 256 chunks when later matches have strong keyword scores or competitive query-word coverage. It favors agreement between semantic and keyword search, uncommon words near matches, and words supported by the enclosing name, matching line, and surrounding code. Coverage comparisons include the path and use the enclosing syntax scope when available. The initial top result can still move. Weft independently selects one real matching line per chunk using nearby code, the words on the line, and whether the query asks for a declaration or a use. For the first 32 chunks it also considers short abbreviations, differences in surrounding code, and the signatures and adjacent documentation of competing methods. This choice does not change the chunk order. `offset` and `limit` then count code chunks. Each page has at most 10 code chunks, even if `limit` is higher; use `nextOffset` to see more. With 10 or fewer matching lines in `content` mode, `rankBy` preserves search order and line-based pagination. It adds a suggested `read_file` range such as `(L120-168)` unless the entire snippet is already visible, without loading the ranking model. In `files_with_matches` and `count` modes, `rankBy` has no effect. Ranking combines the [Blink Code 16M](https://huggingface.co/minishlab/blink-code-16M) embedding model (FP16 weights) built into Weft with keyword, symbol, and path signals from the matches, and needs no semantic index. Weft extracts the model to its data folder in the background at startup and verifies the files' checksums. It ranks at most the first 20,000 matching lines in search order. If that limit is reached, narrow `path`, `glob`, or `pattern` to include later matches. The agent omits `rankBy` only when every occurrence is required, such as verifying full deletion or migration, bulk edits or renames across all call sites, or exhaustive impact audits.

Without ranking, results are ordered by project root name and path, then file path and line number. Pagination searches the current files and index rather than a saved snapshot, so restart at `offset=0` after files, indexes, or project folders change. Pagination reduces repeated output but does not guarantee less scanning. Narrow `path` or `glob` when the search is too broad.

Searches use a trigram index of each project folder, based on [tgrep](https://github.com/microsoft/tgrep). Zed builds the index in the background the first time the agent searches a folder, stores it in Zed's data folder, and updates it as files change. Searches wait for the index to finish loading. If the index cannot be loaded, the search returns an error.

`grep` only works in local projects. In remote projects, the agent can search with the `terminal` tool instead.

**Example:** To inspect call sites of a function before renaming it, search for `parse_config\(` with `outputMode: "content"`. The regex matches the function name followed by an opening parenthesis, filtering out comments or variable names that happen to contain the string.

### `read_file`

Reads the content of a specified file. Use an absolute or `~`-prefixed path to read a file outside the project. On Windows, Git Bash paths such as `/e/project/file.txt` are also accepted.

## Web Tools

### `search_web`

Searches 7 sources in parallel, then merges the results, removes duplicates, and ranks them. The sources are Bing, Wikipedia, GitHub, Stack Overflow, crates.io, npm, and arXiv. Results that several sources rank highly come first. It returns up to 10 results, each with a title, link, and snippet. It works with any provider and needs no API key. To read a full page from the results, the agent uses the `fetch` tool.

**Example:** Looking up whether a known bug in a dependency has been patched in a recent release, or finding the current API signature for a third-party library when the local docs are out of date.

> **Note:** Search engines may rate-limit repeated searches or change their page layout. When one engine fails, the tool still returns results from the others. It returns an error only when every engine fails. Requests use the [`proxy`](../reference/all-settings.md#network-proxy) setting. For a different search backend, connect an MCP server that provides web search. See [MCP servers](./mcp.md) for details.

#### Tavily {#search-web-tavily}

[Tavily](https://tavily.com) provides search and content extraction APIs for AI
agents. Its free plan includes 1,000 credits per month shared by search and
extraction, with no credit card required. Basic search costs 1 credit per request;
basic extraction costs 1 credit per 5 successful URL extractions. See
[Tavily's pricing documentation](https://docs.tavily.com/documentation/api-credits)
for details. Each Tavily search result includes the passage of the page that best
matches the query, so the agent needs `fetch` less often.

To use Tavily as the primary source, open the Settings Editor, go to the Web Search section of the Agents page, and paste your key into `Tavily API Key`. Or add this to your settings.json:

```json [settings]
{
  "agent": {
    "tavily_api_key": "tvly-..."
  }
}
```

When the key is set, `search_web` queries Tavily first. If Tavily returns results,
the tool returns up to 10 of them and skips the other sources. If the Tavily
request fails, for example after the monthly quota runs out, or returns no
results, the tool searches the other sources instead. The same key also enables
Tavily Extract for `fetch`; leave it empty to disable Tavily for both tools. Zed
stores the key in plain text in your settings file.

## Edit Tools

The edit tools accept project paths, and absolute or `~`-prefixed paths for files outside the project. In a remote project, they only reach files in the project. To copy, move, or create folders, the agent uses the `terminal` tool.

### `delete_path`

Deletes a file or folder (including contents recursively) at the specified path and confirms the deletion. It refuses to delete the home folder, a filesystem root, or an ancestor of the home folder or a project.

### `edit_file`

Edits files by replacing specific text with new content.

**Example:** Updating a function signature — the agent identifies the exact lines to replace and provides the updated version, leaving the surrounding code untouched. For widespread renames, it pairs this with `grep` to find every occurrence first.

### `write_file`

Creates a new file or overwrites an existing file with completely new contents.

### `terminal`

Executes shell commands and returns the combined output, creating a new shell process for each invocation.

**Example:** After editing a Rust file, run `cargo test --package my_crate 2>&1 | tail -30` to confirm the changes don't break existing tests. Or run `git diff --stat` to review which files have been modified before wrapping up a task.

## Other Tools

### `create_plan`

Saves an implementation plan as a `.plan.md` file and shows it as a plan card in
the thread. Available in the `Plan` profile. See
[Plan Mode](./agent-profiles.md#plan-mode).

### `update_todos`

Creates or updates a to-do list shown in the thread's plan bar. When the thread
built a plan, the to-do statuses are also written back to the plan file.

### `skill`

Loads instructions from an available [Skill](./skills.md) so the agent can follow project-specific or workflow-specific guidance. Skills can also be invoked by you directly with slash commands.

**Example:** When a repository has a skill for release-note writing, the agent can load that skill before drafting release notes so it follows the local format.

### `spawn_agent`

Spawns a subagent with its own context window to perform a delegated task. Useful for running parallel investigations, completing self-contained tasks, or performing research where only the outcome matters. Each subagent has access to the same tools as the parent agent.

To configure a subagent's model, reasoning effort, and speed, see [Subagent Models](./agent-settings.md#subagent-models).

**Example:** While refactoring the authentication module, spawn a subagent to investigate how session tokens are validated elsewhere in the codebase. The parent agent continues its work and reviews the subagent's findings when it completes — keeping both context windows focused on a single task.
