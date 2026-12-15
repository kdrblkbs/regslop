//! Concise, human-readable run log for stdout.
//!
//! Only what is new per iteration is printed: the model's text, its tool calls with short previews
//! of their results, and the token usage. The full conversation goes to the transcript file, see
//! `transcript.rs`. Everything here returns Strings, so the format can be tested.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

use crate::converse;
use crate::tools;

// the model's narration is usually short. the cap only guards against a model that puts a whole
// document into its text instead of a file
const TEXT_MAX_LINES: usize = 60;
const TEXT_MAX_CHARS: usize = 4000;
const REASONING_PREVIEW_CHARS: usize = 100;
const RESULT_MAX_LINES: usize = 5;
const RESULT_MAX_CHARS: usize = 500;
// errors are short, and they are what you look for when a run goes wrong
const ERROR_MAX_LINES: usize = 20;
const ERROR_MAX_CHARS: usize = 2000;
const ARGS_MAX_CHARS: usize = 200;

// every line of model or file content gets this prefix. besides indenting, it keeps content from
// starting a line, so e.g. a `::error::` line in a source file can't act as a GitHub Actions
// workflow command. commands that are found anywhere in a line are handled by escape_untrusted
const BLOCK_PREFIX: &str = "  │ ";

/// Cuts `text` after at most `max_chars` chars, always on a char boundary.
pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// Like [`truncate_chars`], but marks a cut with `…`.
pub(crate) fn shorten(text: &str, max_chars: usize) -> String {
    let truncated = truncate_chars(text, max_chars);
    if truncated.len() < text.len() {
        format!("{truncated}…")
    } else {
        truncated.to_string()
    }
}

/// Makes text that the model, a repo or a response body controls safe to print as (part of) one
/// log line.
///
/// Control chars except tabs are escaped. Besides newlines this covers \r and ANSI escapes, which
/// could overwrite or recolor earlier log lines in a terminal.
///
/// Every `##` becomes `#\#`, because CI runners look for log commands anywhere in a line, not only
/// at its start: `##[set-output ...]` (GitHub Actions), `##vso[task.setvariable ...]` (Azure
/// Pipelines), `##teamcity[...]`. Some of them can set variables for later pipeline steps. The
/// separator is a visible ASCII char on purpose: zero-width chars may be ignored by the runner's
/// culture-sensitive string search.
pub(crate) fn escape_untrusted(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_control() && c != '\t' {
            escaped.extend(c.escape_default());
            continue;
        }
        escaped.push(c);
        if c == '#' && chars.peek() == Some(&'#') {
            escaped.push('\\');
        }
    }
    escaped
}

fn one_line(text: &str, max_chars: usize) -> String {
    escape_untrusted(&shorten(text, max_chars))
}

fn noun(n: usize, singular: &str) -> String {
    if n == 1 {
        singular.to_string()
    } else {
        format!("{singular}s")
    }
}

fn count(n: usize, singular: &str) -> String {
    format!("{n} {}", noun(n, singular))
}

fn size(text: &str) -> String {
    format!(
        "{}, {}",
        count(text.lines().count(), "line"),
        count(text.len(), "byte")
    )
}

fn first_lines(text: &str, max_lines: usize) -> &str {
    let Some(nth) = max_lines.checked_sub(1) else {
        return "";
    };
    match text.match_indices('\n').nth(nth) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

// the first lines of `text`, each prefixed with BLOCK_PREFIX, plus a note on what was cut
fn block(text: &str, max_lines: usize, max_chars: usize) -> Vec<String> {
    // a trailing newline is no content worth a "1 more byte" note
    let text = text.trim_end_matches(['\n', '\r']);
    let shown = truncate_chars(first_lines(text, max_lines), max_chars);
    let mut lines: Vec<String> = shown
        .lines()
        .map(|line| {
            format!("{BLOCK_PREFIX}{}", escape_untrusted(line))
                .trim_end()
                .to_string()
        })
        .collect();
    let hidden_bytes = text.len() - shown.len();
    if hidden_bytes > 0 {
        let hidden_lines = text.lines().count() - shown.lines().count();
        let hidden = if hidden_lines > 0 {
            format!(
                "{hidden_lines} more {}, {hidden_bytes} more {}",
                noun(hidden_lines, "line"),
                noun(hidden_bytes, "byte")
            )
        } else {
            format!("{hidden_bytes} more {}", noun(hidden_bytes, "byte"))
        };
        lines.push(format!("{BLOCK_PREFIX}… ({hidden})"));
    }
    lines
}

pub(crate) fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs == 0 {
        format!("{}ms", duration.as_millis())
    } else if secs < 60 {
        format!("{:.1}s", duration.as_secs_f64())
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m {}s", secs / 3600, secs % 3600 / 60, secs % 60)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Tokens {
    input: u64,
    output: u64,
    total: u64,
    cache_read: u64,
    cache_write: u64,
}

impl Tokens {
    fn add(&mut self, usage: &converse::Usage) {
        self.input += u64::from(usage.input_tokens);
        self.output += u64::from(usage.output_tokens);
        self.total += u64::from(usage.total_tokens);
        self.cache_read += u64::from(usage.cache_read_input_tokens);
        self.cache_write += u64::from(usage.cache_write_input_tokens);
    }

    fn format(&self) -> String {
        let mut parts = vec![
            format!("{} in", self.input),
            format!("{} out", self.output),
            format!("{} total", self.total),
        ];
        // only present with prompt caching, which is off by default
        if self.cache_read > 0 {
            parts.push(format!("{} cache read", self.cache_read));
        }
        if self.cache_write > 0 {
            parts.push(format!("{} cache write", self.cache_write));
        }
        parts.join(", ")
    }
}

/// One line about the run before the first request. The prompts aren't printed, they are in the
/// transcript.
pub(crate) fn format_start(
    model: &str,
    max_iterations: usize,
    system_prompt: &str,
    task_prompt: &str,
    transcript_path: &str,
) -> String {
    format!(
        "model {}, up to {}, system prompt {}, task prompt {}, full transcript in {}",
        one_line(model, ARGS_MAX_CHARS),
        count(max_iterations, "iteration"),
        count(system_prompt.chars().count(), "char"),
        count(task_prompt.chars().count(), "char"),
        escape_untrusted(transcript_path),
    )
}

/// `iteration` counts from 0, the header from 1.
pub(crate) fn format_iteration_header(iteration: usize, max_iterations: usize) -> String {
    format!("── iteration {}/{max_iterations} ──", iteration + 1)
}

pub(crate) fn format_response_stats(response: &converse::Response) -> String {
    let mut tokens = Tokens::default();
    tokens.add(&response.usage);
    format!(
        "response: {} · tokens: {} · latency: {}",
        response.stop_reason.as_str(),
        tokens.format(),
        format_duration(Duration::from_millis(response.metrics.latency_ms))
    )
}

/// A line (or block) for one content block of a model response, `None` for blocks that are only
/// bookkeeping.
pub(crate) fn format_content_block(content: &converse::ContentBlock) -> Option<String> {
    match content {
        converse::ContentBlock::Text(text) if text.trim().is_empty() => None,
        converse::ContentBlock::Text(text) => {
            let mut lines = vec!["assistant:".to_string()];
            lines.extend(block(text, TEXT_MAX_LINES, TEXT_MAX_CHARS));
            Some(lines.join("\n"))
        }
        converse::ContentBlock::ToolUse(tool_use) => Some(format_tool_call(tool_use)),
        converse::ContentBlock::ToolResult(result) => Some(format_tool_result(result)),
        converse::ContentBlock::ReasoningContent(reasoning) => Some(format_reasoning(reasoning)),
        converse::ContentBlock::CachePoint(_) => None,
        converse::ContentBlock::Unknown(value) => Some(format!(
            "unknown content block: {}",
            compact_json(value, ARGS_MAX_CHARS)
        )),
    }
}

fn format_reasoning(reasoning: &converse::Reasoning) -> String {
    match reasoning {
        converse::Reasoning::ReasoningText(reasoning) => format!(
            "reasoning ({}): {}",
            count(reasoning.text.chars().count(), "char"),
            one_line(reasoning.text.trim(), REASONING_PREVIEW_CHARS)
        ),
        converse::Reasoning::RedactedContent(_) => "reasoning (redacted)".to_string(),
        converse::Reasoning::Unknown(_) => "reasoning (unknown format)".to_string(),
    }
}

pub(crate) fn format_tool_call(tool_use: &converse::ToolUse) -> String {
    format!(
        "→ {} {}",
        one_line(&tool_use.name, ARGS_MAX_CHARS),
        summarize_args(&tool_use.name, &tool_use.input)
    )
}

fn compact_json(value: &Value, max_chars: usize) -> String {
    one_line(&value.to_string(), max_chars)
}

fn str_arg<'a>(input: &'a Value, name: &str) -> Option<&'a str> {
    input.get(name)?.as_str()
}

// Some(None) when the arg is missing or null, which the tools treat as not set, and None when it
// has the wrong type, so the summary falls back to json
fn optional_arg<'a, T>(
    input: &'a Value,
    name: &str,
    get: impl Fn(&'a Value) -> Option<T>,
) -> Option<Option<T>> {
    match input.get(name) {
        None | Some(Value::Null) => Some(None),
        Some(value) => get(value).map(Some),
    }
}

fn summarize_args(name: &str, input: &Value) -> String {
    summarize_known_args(name, input).unwrap_or_else(|| match name {
        tools::TOOL_WRITE | tools::TOOL_EDIT => {
            compact_json(&without_file_text(input), ARGS_MAX_CHARS)
        }
        _ => compact_json(input, ARGS_MAX_CHARS),
    })
}

// the args of a malformed write or edit, with sizes instead of the text that was meant for the
// file. only args known to hold no such text are kept, the text may be in a misspelled one
fn without_file_text(input: &Value) -> Value {
    let size_only = |value: &Value| match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(text) => Value::from(format!("({})", size(text))),
        Value::Array(_) | Value::Object(_) => {
            Value::from(format!("({})", size(&value.to_string())))
        }
    };
    let Value::Object(args) = input else {
        return size_only(input);
    };
    args.iter()
        .map(|(name, value)| match name.as_str() {
            "path" | "replace_all" => (name.clone(), value.clone()),
            _ => (name.clone(), size_only(value)),
        })
        .collect()
}

// a nicer summary for tools whose args we know. add an arm per tool, everything else (and args
// that don't match, which the tool will reject anyway) falls back to compact json
fn summarize_known_args(name: &str, input: &Value) -> Option<String> {
    match name {
        tools::TOOL_LIST | tools::TOOL_READ => {
            Some(one_line(str_arg(input, "path")?, ARGS_MAX_CHARS))
        }
        // the contents end up in the file, the log only needs to show how much was written
        tools::TOOL_WRITE => Some(format!(
            "{} ({})",
            one_line(str_arg(input, "path")?, ARGS_MAX_CHARS),
            size(str_arg(input, "contents")?)
        )),
        // like for write, the log only shows how much text was replaced by how much, not the text
        tools::TOOL_EDIT => {
            let path = str_arg(input, "path")?;
            let old = str_arg(input, "old_string")?;
            let new = str_arg(input, "new_string")?;
            let replace_all = optional_arg(input, "replace_all", Value::as_bool)?;
            Some(format!(
                "{} ({} → {}{})",
                one_line(path, ARGS_MAX_CHARS),
                size(old),
                size(new),
                if replace_all == Some(true) {
                    ", replace all"
                } else {
                    ""
                }
            ))
        }
        // the pattern is quoted like in the tool's own messages, it often contains spaces. the
        // path is shown with the tool's default, the options only when they are set
        tools::TOOL_GREP => {
            let pattern = str_arg(input, "pattern")?;
            let path = optional_arg(input, "path", Value::as_str)?
                .filter(|path| !path.is_empty())
                .unwrap_or(".");
            let include = optional_arg(input, "include", Value::as_str)?;
            let case_insensitive = optional_arg(input, "case_insensitive", Value::as_bool)?;
            let mut options = Vec::new();
            if let Some(include) = include {
                options.push(format!("include {}", one_line(include, ARGS_MAX_CHARS)));
            }
            if case_insensitive == Some(true) {
                options.push("case-insensitive".to_string());
            }
            let mut summary = format!(
                "'{}' in {}",
                one_line(pattern, ARGS_MAX_CHARS),
                one_line(path, ARGS_MAX_CHARS)
            );
            if !options.is_empty() {
                summary.push_str(&format!(" ({})", options.join(", ")));
            }
            Some(summary)
        }
        _ => None,
    }
}

fn tool_result_text(result: &converse::ToolResult) -> String {
    result
        .content
        .iter()
        .map(|content| match content {
            converse::ToolResultContent::Text(text) => text.clone(),
            converse::ToolResultContent::Json(value) => value.to_string(),
        })
        .collect::<Vec<String>>()
        .join("\n")
}

pub(crate) fn format_tool_result(result: &converse::ToolResult) -> String {
    let text = tool_result_text(result);
    let is_error = result.status == Some(converse::ToolStatus::Error);
    let status = if is_error { "error" } else { "ok" };
    let summary = if text.is_empty() {
        "empty".to_string()
    } else {
        size(&text)
    };
    let (max_lines, max_chars) = if is_error {
        (ERROR_MAX_LINES, ERROR_MAX_CHARS)
    } else {
        (RESULT_MAX_LINES, RESULT_MAX_CHARS)
    };
    let mut lines = vec![format!("  {status} · {summary}")];
    lines.extend(block(&text, max_lines, max_chars));
    lines.join("\n")
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ToolCounts {
    ok: usize,
    error: usize,
}

impl ToolCounts {
    fn format(&self) -> String {
        format!(
            "{} ({} ok, {})",
            self.ok + self.error,
            self.ok,
            count(self.error, "error")
        )
    }
}

/// Counters for the summary at the end of a run.
#[derive(Debug, Default)]
pub(crate) struct RunStats {
    iterations: usize,
    tokens: Tokens,
    tools: BTreeMap<String, ToolCounts>,
}

impl RunStats {
    pub(crate) fn start_iteration(&mut self) {
        self.iterations += 1;
    }

    pub(crate) fn record_usage(&mut self, usage: &converse::Usage) {
        self.tokens.add(usage);
    }

    pub(crate) fn record_tool_result(&mut self, name: &str, status: Option<converse::ToolStatus>) {
        let counts = self.tools.entry(name.to_string()).or_default();
        match status {
            Some(converse::ToolStatus::Error) => counts.error += 1,
            Some(converse::ToolStatus::Success) | None => counts.ok += 1,
        }
    }
}

pub(crate) fn format_summary(stats: &RunStats, elapsed: Duration) -> String {
    let all = stats
        .tools
        .values()
        .fold(ToolCounts::default(), |all, counts| ToolCounts {
            ok: all.ok + counts.ok,
            error: all.error + counts.error,
        });
    let mut lines = vec![
        "── summary ──".to_string(),
        format!("iterations: {}", stats.iterations),
        format!("tokens: {}", stats.tokens.format()),
        format!("tool calls: {}", all.format()),
    ];
    for (name, counts) in &stats.tools {
        lines.push(format!(
            "  {}: {}",
            one_line(name, ARGS_MAX_CHARS),
            counts.format()
        ));
    }
    lines.push(format!("duration: {}", format_duration(elapsed)));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn tool_use(name: &str, input: Value) -> converse::ToolUse {
        converse::ToolUse {
            tool_use_id: "tooluse_1".to_string(),
            name: name.to_string(),
            input,
        }
    }

    fn tool_result(text: &str, status: Option<converse::ToolStatus>) -> converse::ToolResult {
        converse::ToolResult {
            tool_use_id: "tooluse_1".to_string(),
            content: vec![converse::ToolResultContent::Text(text.to_string())],
            status,
        }
    }

    fn usage(input: u32, output: u32, cache_read: u32, cache_write: u32) -> converse::Usage {
        converse::Usage {
            input_tokens: input,
            output_tokens: output,
            total_tokens: input + output,
            cache_read_input_tokens: cache_read,
            cache_write_input_tokens: cache_write,
        }
    }

    fn response(stop_reason: converse::StopReason, latency_ms: u64) -> converse::Response {
        converse::Response {
            output: converse::Output::Message(converse::Message {
                role: converse::Role::Assistant,
                content: Vec::new(),
            }),
            stop_reason,
            usage: usage(12345, 234, 0, 0),
            metrics: converse::Metrics { latency_ms },
        }
    }

    // truncation

    #[test]
    fn truncate_chars_cuts_on_char_boundaries() {
        let cases = [
            ("", 3, ""),
            ("abc", 3, "abc"),
            ("abcd", 3, "abc"),
            ("abc", 0, ""),
            ("äöüß", 2, "äö"),
            ("🦀🦀", 1, "🦀"),
            ("a🦀b", 2, "a🦀"),
            // a combining accent is a char of its own
            ("e\u{301}x", 1, "e"),
        ];
        for (text, max_chars, expected) in cases {
            assert_eq!(
                truncate_chars(text, max_chars),
                expected,
                "truncate_chars({text:?}, {max_chars})"
            );
        }
    }

    #[test]
    fn shorten_marks_only_cut_text() {
        let cases = [
            ("abc", 3, "abc"),
            ("abcd", 3, "abc…"),
            ("äöü", 1, "ä…"),
            ("", 0, ""),
        ];
        for (text, max_chars, expected) in cases {
            assert_eq!(
                shorten(text, max_chars),
                expected,
                "shorten({text:?}, {max_chars})"
            );
        }
    }

    #[test]
    fn block_truncates_lines_and_chars() {
        let cases = [
            ("one line", 2, 100, vec!["  │ one line"]),
            ("one line\n", 2, 100, vec!["  │ one line"]),
            ("", 2, 100, vec![]),
            (
                "a\nb\nc\nd",
                2,
                100,
                vec!["  │ a", "  │ b", "  │ … (2 more lines, 4 more bytes)"],
            ),
            (
                "abcdef\nx",
                2,
                3,
                vec!["  │ abc", "  │ … (1 more line, 5 more bytes)"],
            ),
            ("abcdef", 2, 3, vec!["  │ abc", "  │ … (3 more bytes)"]),
            // ö is two bytes, the cut must not split it
            ("aöb", 1, 2, vec!["  │ aö", "  │ … (1 more byte)"]),
            ("🦀🦀🦀", 1, 1, vec!["  │ 🦀", "  │ … (8 more bytes)"]),
            ("a\n\nb", 3, 100, vec!["  │ a", "  │", "  │ b"]),
            ("crlf\r\nline\r\n", 3, 100, vec!["  │ crlf", "  │ line"]),
        ];
        for (text, max_lines, max_chars, expected) in cases {
            assert_eq!(
                block(text, max_lines, max_chars),
                expected,
                "block({text:?}, {max_lines}, {max_chars})"
            );
        }
    }

    #[test]
    fn block_escapes_control_chars_and_keeps_content_off_line_starts() {
        let lines = block("::error::boom\n\u{1b}[31mred\rover\twritten", 5, 100);

        assert_eq!(
            lines,
            ["  │ ::error::boom", "  │ \\u{1b}[31mred\\rover\twritten"]
        );
    }

    #[test]
    fn escape_untrusted_breaks_up_ci_log_commands() {
        let cases = [
            ("##[set-output name=x]evil", r"#\#[set-output name=x]evil"),
            (
                "<!-- ##vso[task.setvariable variable=BASH_ENV]/x.sh -->",
                r"<!-- #\#vso[task.setvariable variable=BASH_ENV]/x.sh -->",
            ),
            ("##teamcity[setParameter]", r"#\#teamcity[setParameter]"),
            // an odd number of # must not leave a ## behind
            ("###[", r"#\#\#["),
            ("## Build", r"#\# Build"),
            ("# heading #1, #2", "# heading #1, #2"),
            ("", ""),
        ];
        for (text, expected) in cases {
            let escaped = escape_untrusted(text);

            assert_eq!(escaped, expected, "escape_untrusted({text:?})");
            assert!(!escaped.contains("##"), "## left in: {escaped}");
        }
    }

    #[test]
    fn format_tool_result_breaks_up_ci_log_commands() {
        let result = tool_result(
            "# Title\n<!-- ##vso[task.setvariable variable=X]y -->",
            Some(converse::ToolStatus::Success),
        );

        let formatted = format_tool_result(&result);

        assert!(!formatted.contains("##"), "## left in: {formatted}");
    }

    // durations and stats

    #[test]
    fn format_duration_picks_a_readable_unit() {
        let cases = [
            (Duration::from_millis(0), "0ms"),
            (Duration::from_millis(850), "850ms"),
            (Duration::from_millis(3210), "3.2s"),
            (Duration::from_secs(192), "3m 12s"),
            (Duration::from_secs(3723), "1h 2m 3s"),
        ];
        for (duration, expected) in cases {
            assert_eq!(format_duration(duration), expected, "{duration:?}");
        }
    }

    #[test]
    fn format_response_stats_shows_cache_tokens_only_when_used() {
        let mut with_cache = response(converse::StopReason::ToolUse, 3210);
        with_cache.usage = usage(100, 20, 80, 5);

        let cases = [
            (
                response(converse::StopReason::EndTurn, 850),
                "response: end_turn · tokens: 12345 in, 234 out, 12579 total · latency: 850ms",
            ),
            (
                with_cache,
                "response: tool_use · tokens: 100 in, 20 out, 120 total, 80 cache read, 5 cache write · latency: 3.2s",
            ),
        ];
        for (response, expected) in cases {
            assert_eq!(format_response_stats(&response), expected);
        }
    }

    #[test]
    fn format_start_does_not_print_the_prompts() {
        let line = format_start(
            "eu.amazon.nova-lite-v1:0",
            128,
            "secret system prompt",
            "äöü",
            "./regslop_transcript.json",
        );

        assert_eq!(
            line,
            "model eu.amazon.nova-lite-v1:0, up to 128 iterations, system prompt 20 chars, \
             task prompt 3 chars, full transcript in ./regslop_transcript.json"
        );
    }

    #[test]
    fn format_summary_counts_tool_calls_per_tool() {
        let mut stats = RunStats::default();
        stats.start_iteration();
        stats.record_usage(&usage(1000, 100, 0, 0));
        stats.start_iteration();
        stats.record_usage(&usage(2000, 200, 500, 0));
        stats.record_tool_result("read_file", Some(converse::ToolStatus::Success));
        stats.record_tool_result("read_file", Some(converse::ToolStatus::Error));
        stats.record_tool_result("list_files", None);

        assert_eq!(
            format_summary(&stats, Duration::from_secs(192)),
            "── summary ──\n\
             iterations: 2\n\
             tokens: 3000 in, 300 out, 3300 total, 500 cache read\n\
             tool calls: 3 (2 ok, 1 error)\n  \
             list_files: 1 (1 ok, 0 errors)\n  \
             read_file: 2 (1 ok, 1 error)\n\
             duration: 3m 12s"
        );
    }

    #[test]
    fn format_summary_without_tool_calls() {
        let summary = format_summary(&RunStats::default(), Duration::from_millis(5));

        assert!(
            summary.contains("tool calls: 0 (0 ok, 0 errors)"),
            "unexpected summary: {summary}"
        );
    }

    // content blocks

    #[test]
    fn format_tool_call_summarizes_args() {
        let long_pattern = "x".repeat(300);
        let cases = [
            (
                tool_use(tools::TOOL_READ, json!({"path": "in/repo/README.md"})),
                "→ read_file in/repo/README.md".to_string(),
            ),
            (
                tool_use(tools::TOOL_LIST, json!({"path": "."})),
                "→ list_files .".to_string(),
            ),
            (
                tool_use(
                    tools::TOOL_WRITE,
                    json!({"path": "out/docs/a.md", "contents": "# Title\n\nsecret body\n"}),
                ),
                "→ write_file out/docs/a.md (3 lines, 21 bytes)".to_string(),
            ),
            // args that don't match fall back to json, the tool reports the actual error
            (
                tool_use(tools::TOOL_READ, json!({"file": "a.md"})),
                r#"→ read_file {"file":"a.md"}"#.to_string(),
            ),
            (
                tool_use(tools::TOOL_WRITE, json!({"path": "a.md"})),
                r#"→ write_file {"path":"a.md"}"#.to_string(),
            ),
            (
                tool_use(
                    tools::TOOL_EDIT,
                    json!({"path": "out/docs/a.md", "old_string": "old line\n",
                           "new_string": "new line\nsecond line\n"}),
                ),
                "→ edit_file out/docs/a.md (1 line, 9 bytes → 2 lines, 21 bytes)".to_string(),
            ),
            (
                tool_use(
                    tools::TOOL_EDIT,
                    json!({"path": "a.md", "old_string": "TODO", "new_string": "",
                           "replace_all": true}),
                ),
                "→ edit_file a.md (1 line, 4 bytes → 0 lines, 0 bytes, replace all)".to_string(),
            ),
            // null and false mean not set, like in the tool
            (
                tool_use(
                    tools::TOOL_EDIT,
                    json!({"path": "a.md", "old_string": "a", "new_string": "b",
                           "replace_all": null}),
                ),
                "→ edit_file a.md (1 line, 1 byte → 1 line, 1 byte)".to_string(),
            ),
            (
                tool_use(
                    tools::TOOL_EDIT,
                    json!({"path": "a.md", "old_string": "a", "new_string": "b",
                           "replace_all": false}),
                ),
                "→ edit_file a.md (1 line, 1 byte → 1 line, 1 byte)".to_string(),
            ),
            (
                tool_use(
                    tools::TOOL_EDIT,
                    json!({"path": "a\n::error::b##[x]", "old_string": "a", "new_string": "b"}),
                ),
                "→ edit_file a\\n::error::b#\\#[x] (1 line, 1 byte → 1 line, 1 byte)".to_string(),
            ),
            (
                tool_use(tools::TOOL_EDIT, json!({"path": "a.md", "old_string": "a"})),
                r#"→ edit_file {"old_string":"(1 line, 1 byte)","path":"a.md"}"#.to_string(),
            ),
            (
                tool_use(
                    tools::TOOL_EDIT,
                    json!({"path": "a.md", "old_string": "a", "new_string": "b",
                           "replace_all": "yes"}),
                ),
                concat!(
                    r#"→ edit_file {"new_string":"(1 line, 1 byte)","#,
                    r#""old_string":"(1 line, 1 byte)","path":"a.md","replace_all":"yes"}"#
                )
                .to_string(),
            ),
            (
                tool_use(
                    tools::TOOL_GREP,
                    json!({"pattern": "fn main", "path": "in/repo"}),
                ),
                "→ grep 'fn main' in in/repo".to_string(),
            ),
            // the path defaults to '.' like in the tool
            (
                tool_use(tools::TOOL_GREP, json!({"pattern": "TODO"})),
                "→ grep 'TODO' in .".to_string(),
            ),
            (
                tool_use(tools::TOOL_GREP, json!({"pattern": "TODO", "path": ""})),
                "→ grep 'TODO' in .".to_string(),
            ),
            (
                tool_use(
                    tools::TOOL_GREP,
                    json!({"pattern": "todo|fixme", "path": "in", "include": "*.rs",
                           "case_insensitive": true}),
                ),
                "→ grep 'todo|fixme' in in (include *.rs, case-insensitive)".to_string(),
            ),
            // null and false mean not set, like in the tool
            (
                tool_use(
                    tools::TOOL_GREP,
                    json!({"pattern": "TODO", "path": null, "include": null,
                           "case_insensitive": false}),
                ),
                "→ grep 'TODO' in .".to_string(),
            ),
            (
                tool_use(tools::TOOL_GREP, json!({ "pattern": long_pattern })),
                format!("→ grep '{}…' in .", "x".repeat(ARGS_MAX_CHARS)),
            ),
            (
                tool_use(tools::TOOL_GREP, json!({"pattern": "a\n::error::b##[x]"})),
                "→ grep 'a\\n::error::b#\\#[x]' in .".to_string(),
            ),
            (
                tool_use(tools::TOOL_GREP, json!({"path": "in"})),
                r#"→ grep {"path":"in"}"#.to_string(),
            ),
            (
                tool_use(
                    tools::TOOL_GREP,
                    json!({"pattern": "TODO", "case_insensitive": "yes"}),
                ),
                r#"→ grep {"case_insensitive":"yes","pattern":"TODO"}"#.to_string(),
            ),
            (
                tool_use(tools::TOOL_GREP, json!({"pattern": "TODO", "path": 1})),
                r#"→ grep {"path":1,"pattern":"TODO"}"#.to_string(),
            ),
            // unknown tools fall back to json, shortened
            (
                tool_use("find", json!({"name": "*.md", "path": "in"})),
                r#"→ find {"name":"*.md","path":"in"}"#.to_string(),
            ),
            (
                tool_use("find", json!({ "name": long_pattern })),
                format!(r#"→ find {{"name":"{}…"#, "x".repeat(ARGS_MAX_CHARS - 9)),
            ),
            // a path or name with a newline must not break the line
            (
                tool_use(tools::TOOL_READ, json!({"path": "a\n::error::b"})),
                "→ read_file a\\n::error::b".to_string(),
            ),
            (
                tool_use("evil\ntool", json!({})),
                "→ evil\\ntool {}".to_string(),
            ),
        ];
        for (tool_use, expected) in cases {
            assert_eq!(
                format_tool_call(&tool_use),
                expected,
                "{} with {}",
                tool_use.name,
                tool_use.input
            );
        }
    }

    #[test]
    fn format_tool_call_does_not_print_write_contents() {
        let call = tool_use(
            tools::TOOL_WRITE,
            json!({"path": "out/a.md", "contents": "do not log me"}),
        );

        let line = format_tool_call(&call);

        assert!(!line.contains("do not log me"), "contents in: {line}");
    }

    #[test]
    fn format_tool_call_does_not_print_edited_text() {
        let call = tool_use(
            tools::TOOL_EDIT,
            json!({"path": "out/a.md", "old_string": "old secret", "new_string": "new secret"}),
        );

        let line = format_tool_call(&call);

        assert!(!line.contains("secret"), "edited text in: {line}");
    }

    // malformed args fall back to json, which must not bring the text back
    #[test]
    fn format_tool_call_does_not_print_file_text_of_malformed_calls() {
        let cases = [
            (
                tools::TOOL_EDIT,
                json!({"path": "a.md", "old_string": "secret", "new_string": "secret",
                       "replace_all": "true"}),
            ),
            (
                tools::TOOL_EDIT,
                json!({"path": "a.md", "old_str": "secret"}),
            ),
            (
                tools::TOOL_EDIT,
                json!({"path": "a.md", "edits": [{"old_string": "secret"}]}),
            ),
            (tools::TOOL_EDIT, json!("secret")),
            (tools::TOOL_WRITE, json!({"path": 1, "contents": "secret"})),
            (
                tools::TOOL_WRITE,
                json!({"path": "a.md", "content": "secret"}),
            ),
        ];
        for (name, input) in cases {
            let line = format_tool_call(&tool_use(name, input));

            assert!(!line.contains("secret"), "file text in: {line}");
            assert!(line.contains("1 line"), "no size in: {line}");
        }
    }

    #[test]
    fn format_tool_result_previews_ok_and_shows_errors() {
        let long_ok = (1..=100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<String>>()
            .join("\n");
        let cases = [
            (
                tool_result(
                    "successfully wrote file",
                    Some(converse::ToolStatus::Success),
                ),
                "  ok · 1 line, 23 bytes\n  │ successfully wrote file".to_string(),
            ),
            (tool_result("", None), "  ok · empty".to_string()),
            (
                tool_result(&long_ok, Some(converse::ToolStatus::Success)),
                "  ok · 100 lines, 791 bytes\n  \
                 │ line 1\n  │ line 2\n  │ line 3\n  │ line 4\n  │ line 5\n  \
                 │ … (95 more lines, 757 more bytes)"
                    .to_string(),
            ),
            (
                tool_result(
                    "cannot read 'in/x': No such file or directory (os error 2)",
                    Some(converse::ToolStatus::Error),
                ),
                "  error · 1 line, 58 bytes\n  \
                 │ cannot read 'in/x': No such file or directory (os error 2)"
                    .to_string(),
            ),
        ];
        for (result, expected) in cases {
            assert_eq!(format_tool_result(&result), expected);
        }
    }

    #[test]
    fn format_tool_result_shows_more_of_errors_than_of_results() {
        let text = (1..=10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<String>>()
            .join("\n");

        let ok = format_tool_result(&tool_result(&text, Some(converse::ToolStatus::Success)));
        let error = format_tool_result(&tool_result(&text, Some(converse::ToolStatus::Error)));

        assert!(!ok.contains("line 10"), "ok result not truncated: {ok}");
        assert!(error.contains("line 10"), "error truncated: {error}");
    }

    #[test]
    fn format_content_block_by_kind() {
        let cases = [
            (
                converse::ContentBlock::Text("I'll read the README first.\n".to_string()),
                Some("assistant:\n  │ I'll read the README first.".to_string()),
            ),
            (converse::ContentBlock::Text(" \n".to_string()), None),
            (
                converse::ContentBlock::ReasoningContent(converse::Reasoning::ReasoningText(
                    converse::ReasoningText {
                        text: "The user wants\nan overview.".to_string(),
                        signature: None,
                    },
                )),
                Some("reasoning (27 chars): The user wants\\nan overview.".to_string()),
            ),
            (
                converse::ContentBlock::ReasoningContent(converse::Reasoning::ReasoningText(
                    converse::ReasoningText {
                        text: "x".repeat(500),
                        signature: None,
                    },
                )),
                Some(format!(
                    "reasoning (500 chars): {}…",
                    "x".repeat(REASONING_PREVIEW_CHARS)
                )),
            ),
            (
                converse::ContentBlock::ReasoningContent(converse::Reasoning::RedactedContent(
                    "c2VjcmV0".to_string(),
                )),
                Some("reasoning (redacted)".to_string()),
            ),
            (
                converse::ContentBlock::CachePoint(converse::CachePoint::default()),
                None,
            ),
            (
                converse::ContentBlock::Unknown(json!({"image": {}})),
                Some(r#"unknown content block: {"image":{}}"#.to_string()),
            ),
            (
                converse::ContentBlock::ToolUse(tool_use(tools::TOOL_LIST, json!({"path": "in"}))),
                Some("→ list_files in".to_string()),
            ),
        ];
        for (content, expected) in cases {
            assert_eq!(format_content_block(&content), expected, "{content:?}");
        }
    }

    #[test]
    fn format_content_block_caps_long_text() {
        let text = "word ".repeat(2000);

        let formatted = format_content_block(&converse::ContentBlock::Text(text))
            .expect("text to be formatted");

        assert!(
            formatted.chars().count() < TEXT_MAX_CHARS + 100,
            "text not capped, {} chars",
            formatted.chars().count()
        );
        assert!(
            formatted.ends_with("… (6000 more bytes)"),
            "unexpected end: {formatted}"
        );
    }

    // this is the whole log of one iteration as the harness prints it, it doubles as an example
    // of the format
    #[test]
    fn format_iteration_example() {
        let mut response = response(converse::StopReason::ToolUse, 3210);
        response.usage = usage(12345, 234, 0, 0);
        let lines = [
            format_iteration_header(2, 128),
            format_response_stats(&response),
            format_content_block(&converse::ContentBlock::Text(
                "Let me look at the service's README and the existing docs.".to_string(),
            ))
            .expect("text to be formatted"),
            format_tool_call(&tool_use(
                tools::TOOL_GREP,
                json!({"pattern": "fn main", "path": "in/inventory-service", "include": "*.rs"}),
            )),
            format_tool_result(&tool_result(
                "in/inventory-service/src/main.rs:12:fn main() {",
                Some(converse::ToolStatus::Success),
            )),
            format_tool_call(&tool_use(
                tools::TOOL_READ,
                json!({"path": "in/inventory-service/README.md"}),
            )),
            format_tool_result(&tool_result(
                "# Inventory Service\n\nTracks stock levels per warehouse.\n\n## Build\n\
                 cargo build\n\n## Test\ncargo test\n",
                Some(converse::ToolStatus::Success),
            )),
            format_tool_call(&tool_use(
                tools::TOOL_WRITE,
                json!({"path": "out/inventory-regulatory/docs/architecture.md",
                       "contents": "# Architecture\n\n...\n"}),
            )),
            format_tool_result(&tool_result(
                "successfully wrote file",
                Some(converse::ToolStatus::Success),
            )),
            format_tool_call(&tool_use(
                tools::TOOL_READ,
                json!({"path": "in/inventory-web/README"}),
            )),
            format_tool_result(&tool_result(
                "cannot read 'in/inventory-web/README': No such file or directory (os error 2)",
                Some(converse::ToolStatus::Error),
            )),
        ];

        assert_eq!(
            lines.join("\n"),
            "── iteration 3/128 ──
response: tool_use · tokens: 12345 in, 234 out, 12579 total · latency: 3.2s
assistant:
  │ Let me look at the service's README and the existing docs.
→ grep 'fn main' in in/inventory-service (include *.rs)
  ok · 1 line, 47 bytes
  │ in/inventory-service/src/main.rs:12:fn main() {
→ read_file in/inventory-service/README.md
  ok · 9 lines, 98 bytes
  │ # Inventory Service
  │
  │ Tracks stock levels per warehouse.
  │
  │ #\\# Build
  │ … (4 more lines, 32 more bytes)
→ write_file out/inventory-regulatory/docs/architecture.md (3 lines, 20 bytes)
  ok · 1 line, 23 bytes
  │ successfully wrote file
→ read_file in/inventory-web/README
  error · 1 line, 77 bytes
  │ cannot read 'in/inventory-web/README': No such file or directory (os error 2)"
        );
    }
}
