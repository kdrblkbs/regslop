use std::fs::File;
use std::io::Read;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;

use regex::Regex;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

pub(crate) const TOOL_LIST: &str = "list_files";
pub(crate) const TOOL_READ: &str = "read_file";
pub(crate) const TOOL_WRITE: &str = "write_file";
pub(crate) const TOOL_GREP: &str = "grep";

// the grep description and result notes mention these limits, keep them in sync.
// keeps the tool result small enough for the context, the model can narrow pattern, path or include
const GREP_MAX_MATCHES: usize = 200;
// long lines are mostly minified or generated code, an excerpt around the match is enough
const GREP_MAX_LINE_BYTES: usize = 256;
// bigger files are mostly generated code, bundles or data, which cost time and memory to search
const GREP_MAX_FILE_BYTES: u64 = 1024 * 1024;

pub(crate) struct Tool {
    pub description: String,
    pub schema: Value,
}

// TODO: we need more tools.
// * something to create patches (aka small writes in files)
// * generally improve read and list, refer to todos below
pub(crate) fn get_all() -> Vec<(String, Tool)> {
    vec![
        (
            TOOL_LIST.to_string(),
            Tool {
                description:
                    "List all files below a directory, recursively. Paths are relative to \
                    your working directory, which contains in/ (source repositories) and out/ \
                    (target repository). .git directories are skipped."
                        .to_string(),
                schema: json!({
                    "type": "object",
                    "properties": {"path": {"type": "string", "description": "Directory, e.g. '.' or 'in/<repo>'"}},
                    "required": ["path"]
                }),
            },
        ),
        (
            TOOL_READ.to_string(),
            Tool {
                description: "Read a UTF-8 text file. The path is relative to your working \
                    directory. Files inside .git directories can't be read."
                    .to_string(),
                schema: json!({
                    "type": "object",
                    "properties": {"path": {"type": "string", "description": "File path, e.g. 'in/<repo>/README.md'"}},
                    "required": ["path"]
                }),
            },
        ),
        (
            TOOL_WRITE.to_string(),
            Tool {
                description:
                    "Write a text file, replacing the whole file if it already exists. The \
                    path is relative to your working directory and the parent directory must \
                    exist. Write your results only below out/. Files inside .git directories \
                    can't be written."
                        .to_string(),
                schema: json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File path, e.g. 'out/<repo>/docs/summary.md'"},
                        "contents": {"type": "string", "description": "The complete file content to write"}
                    },
                    "required": ["path", "contents"]
                }),
            },
        ),
        (
            TOOL_GREP.to_string(),
            Tool {
                description:
                    "Search file contents with a regular expression, recursively. Use it to \
                    find where something is defined or mentioned before reading files. Prints \
                    one line per matching line as path:line_number:line, paths are relative to \
                    your working directory. The pattern uses Rust regex syntax, e.g. \
                    'TODO|FIXME' or 'fn\\s+main'; escape characters like . ( [ { with a \
                    backslash to match them literally. Lines are matched one by one, so a \
                    pattern can't span lines. .git, target and .env are skipped, as are binary \
                    files and files larger than 1 MiB. At most 200 matches are shown, lines \
                    longer than 256 bytes are shortened around the match."
                        .to_string(),
                schema: json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "Regular expression in Rust regex syntax, e.g. 'TODO|FIXME' or 'fn\\s+main'"},
                        "path": {"type": "string", "description": "Directory to search recursively or a single file, e.g. 'in/<repo>' or 'in/<repo>/src/main.rs'. Defaults to '.'"},
                        "case_insensitive": {"type": "boolean", "description": "Ignore upper and lower case. Defaults to false"},
                        "include": {"type": "string", "description": "Only search files whose name matches this glob, * matches any characters and ? a single one, e.g. '*.rs' or 'Cargo.*'"}
                    },
                    "required": ["pattern"]
                }),
            },
        ),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathArgs {
    path: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    contents: String,
}

// the optional fields are Options, so an explicit null from the model counts as not set
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrepArgs {
    pattern: String,
    path: Option<String>,
    case_insensitive: Option<bool>,
    include: Option<String>,
}

fn ensure_not_in_git_dir(sandbox_root: &Path, resolved: &Path, path: &Path) -> anyhow::Result<()> {
    let in_git_dir = resolved
        .strip_prefix(sandbox_root)
        .unwrap_or(resolved)
        .components()
        .any(|component| component.as_os_str().eq_ignore_ascii_case(".git"));
    if in_git_dir {
        anyhow::bail!(
            "access denied: '{}' is inside a .git directory, git internals can't be accessed",
            path.display()
        );
    }
    Ok(())
}

fn resolve_in_sandbox(sandbox_root: &Path, path: &Path) -> anyhow::Result<PathBuf> {
    let resolved = sandbox_root.join(path).canonicalize()?;
    if !resolved.starts_with(sandbox_root) {
        anyhow::bail!(
            "access denied: '{}' is outside of the sandbox, use a relative path within the sandbox",
            path.display()
        );
    }
    ensure_not_in_git_dir(sandbox_root, &resolved, path)?;
    Ok(resolved)
}

// TODO: errors are passed to the model as tool results, make them actionable. e.g. ELOOP when
// writing through a symlink shows up as "Too many levels of symbolic links", and a missing path
// fails in resolve_in_sandbox (canonicalize) without naming the path.
pub(crate) fn run(sandbox_root: &Path, name: &str, args: Value) -> anyhow::Result<String> {
    match name {
        TOOL_LIST => {
            let args: PathArgs = serde_json::from_value(args)?;
            let path = resolve_in_sandbox(sandbox_root, Path::new(&args.path))?;
            list_recursive(&path)
        }
        TOOL_READ => {
            let args: PathArgs = serde_json::from_value(args)?;
            let path = resolve_in_sandbox(sandbox_root, Path::new(&args.path))?;
            read_file(&path)
        }
        TOOL_WRITE => {
            let args: WriteArgs = serde_json::from_value(args)?;
            let path_from_args = Path::new(&args.path);
            let ends_like_a_dir = args.path.ends_with('/') || args.path.ends_with("/.");
            let (Some(parent), Some(file_name)) = (
                path_from_args.parent(),
                path_from_args.file_name().filter(|_| !ends_like_a_dir),
            ) else {
                anyhow::bail!(
                    "invalid path '{}': expected a path to a file, e.g. 'docs/summary.md'",
                    args.path
                );
            };
            let cannot_write = |e| anyhow::anyhow!("cannot write '{}': {e}", args.path);
            let target = resolve_in_sandbox(sandbox_root, parent)
                .map_err(cannot_write)?
                .join(file_name);
            ensure_not_in_git_dir(sandbox_root, &target, path_from_args).map_err(cannot_write)?;
            write_file(&target, &args.contents)
        }
        TOOL_GREP => {
            let args: GrepArgs = serde_json::from_value(args)?;
            grep(sandbox_root, &args)
        }
        _ => anyhow::bail!("no tool for {name} with args {args}"),
    }
}

// TODO: add offset and number of lines to read
// errors are passed to the model as tool results, so they name the path. the harness formats the
// whole error chain ({e:#}), so with_context would produce the same text as map_err here
fn read_file(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("cannot read '{}': {e}", path.display()))
}

fn write_file(path: &Path, contents: &str) -> anyhow::Result<String> {
    let with_path = |e| anyhow::anyhow!("cannot write '{}': {e}", path.display());
    let mut file = File::options()
        .create(true)
        .write(true)
        .truncate(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(with_path)?;
    file.write_all(contents.as_bytes()).map_err(with_path)?;
    // TODO: include path and byte count so the model gets real confirmation
    Ok("successfully wrote file".to_string())
}

// TODO: add depth for recursive
// TODO: respect .gitignore
// TODO: compact result if too big
// TODO: remove the sandbox root prefix, the model should see the same relative paths it passes in
// TODO: an empty directory returns "" as success, return an explicit message instead
fn list_recursive(path: &Path) -> anyhow::Result<String> {
    let mut files = Vec::new();
    read_dir_recursive(path, &mut files)?;
    files.sort();
    Ok(files
        .iter()
        .map(|f| f.display().to_string())
        .collect::<Vec<String>>()
        .join("\n"))
}

// this skip list is cosmetic, not access control. .git is refused in resolve_in_sandbox.
// TODO: names are matched at any depth, so e.g. a legit docs/target/ is hidden too.
const SKIPPED_NAMES: &[&str] = &[".git", "target", ".env"];

// TODO: a single unreadable entry (e.g. permission denied, file deleted during the walk) aborts the
// whole listing. skip or annotate such entries instead.
fn read_dir_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        if SKIPPED_NAMES.iter().any(|skipped| name == *skipped) {
            continue;
        }
        // file_type() doesn't follow symlinks, so symlinked dirs won't cause loops
        if entry.file_type()?.is_dir() {
            read_dir_recursive(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

fn grep(sandbox_root: &Path, args: &GrepArgs) -> anyhow::Result<String> {
    let path = args.path.as_deref().unwrap_or(".");
    let regex = RegexBuilder::new(&args.pattern)
        .case_insensitive(args.case_insensitive.unwrap_or(false))
        .build()
        .map_err(|e| {
            anyhow::anyhow!(
                "invalid pattern '{}', expected Rust regex syntax, e.g. 'TODO|FIXME' or 'fn\\s+main': {e}",
                args.pattern
            )
        })?;
    let include = args.include.as_deref().map(glob_to_regex).transpose()?;
    let resolved = resolve_in_sandbox(sandbox_root, Path::new(path))
        .map_err(|e| anyhow::anyhow!("cannot search '{path}': {e}"))?;

    let mut summary = GrepSummary::default();
    let mut files = Vec::new();
    if resolved.is_dir() {
        collect_grep_files(sandbox_root, &resolved, &mut files, &mut summary.unreadable);
    } else if resolved.is_file() {
        files.push(GrepFile {
            display: relative_to(sandbox_root, &resolved),
            open: resolved,
        });
    } else {
        anyhow::bail!("cannot search '{path}': not a regular file or directory");
    }
    // same order as the listing, independent of the order read_dir returns entries in
    files.sort_by(|a, b| a.display.cmp(&b.display));

    for file in &files {
        let name = file
            .display
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        if include
            .as_ref()
            .is_none_or(|include| include.is_match(&name))
        {
            grep_file(file, &regex, &mut summary);
        }
    }
    Ok(summary.format(&args.pattern, path))
}

// a file to search. open is the path to read, display the path to show to the model: relative to
// the sandbox root and, for symlinks, the link instead of its target
struct GrepFile {
    open: PathBuf,
    display: PathBuf,
}

#[derive(Default)]
struct GrepSummary {
    lines: Vec<String>,
    matches: usize,
    files_with_matches: usize,
    files_searched: usize,
    skipped_binary: usize,
    skipped_large: usize,
    unreadable: Vec<String>,
}

impl GrepSummary {
    fn format(&self, pattern: &str, path: &str) -> String {
        let mut out = if self.matches == 0 {
            vec![format!(
                "no matches for '{pattern}' in '{path}' ({} searched)",
                plural(self.files_searched, "file", "files")
            )]
        } else {
            self.lines.clone()
        };
        if self.matches > self.lines.len() {
            out.push(format!(
                "[results truncated: {} in {}, showing the first {}. narrow the pattern, path or \
                include to see the rest]",
                plural(self.matches, "match", "matches"),
                plural(self.files_with_matches, "file", "files"),
                self.lines.len()
            ));
        }
        if self.skipped_binary > 0 {
            out.push(format!(
                "[skipped {} that are binary or not UTF-8]",
                plural(self.skipped_binary, "file", "files")
            ));
        }
        if self.skipped_large > 0 {
            out.push(format!(
                "[skipped {} larger than 1 MiB, use read_file on them if needed]",
                plural(self.skipped_large, "file", "files")
            ));
        }
        if let Some(first) = self.unreadable.first() {
            out.push(format!(
                "[skipped {} that could not be read, e.g. {first}]",
                plural(self.unreadable.len(), "entry", "entries")
            ));
        }
        out.join("\n")
    }
}

fn plural(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn unreadable_note(display: &Path, e: &std::io::Error) -> String {
    // the sandbox root itself is the empty relative path
    let display = if display.as_os_str().is_empty() {
        Path::new(".")
    } else {
        display
    };
    format!("'{}': {e}", display.display())
}

fn relative_to(sandbox_root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(sandbox_root)
        .unwrap_or(path)
        .to_path_buf()
}

// translates a file name glob to an anchored regex, so no glob crate is needed. * and ? are the
// only wildcards, everything else matches literally
fn glob_to_regex(glob: &str) -> anyhow::Result<Regex> {
    if glob.contains('/') {
        anyhow::bail!(
            "invalid include '{glob}': it matches file names only, e.g. '*.rs', narrow the \
            directory with path instead"
        );
    }
    let mut regex = String::from("^");
    for c in glob.chars() {
        match c {
            '*' => regex.push_str(".*"),
            '?' => regex.push('.'),
            c => regex.push_str(&regex::escape(&c.to_string())),
        }
    }
    regex.push('$');
    // (?s) lets the wildcards match a newline, which is allowed in file names
    Regex::new(&format!("(?s){regex}"))
        .map_err(|e| anyhow::anyhow!("invalid include '{glob}': {e}"))
}

// like read_dir_recursive, but an unreadable entry is noted instead of aborting the whole search.
// regular files below a canonical dir in the sandbox are inside the sandbox by construction, only
// symlinks can point elsewhere, so they are resolved and checked like a path from the model
fn collect_grep_files(
    sandbox_root: &Path,
    dir: &Path,
    out: &mut Vec<GrepFile>,
    unreadable: &mut Vec<String>,
) {
    let note_unreadable = |unreadable: &mut Vec<String>, path: &Path, e: std::io::Error| {
        unreadable.push(unreadable_note(&relative_to(sandbox_root, path), &e));
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => return note_unreadable(unreadable, dir, e),
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                note_unreadable(unreadable, dir, e);
                continue;
            }
        };
        let path = entry.path();
        let name = entry.file_name();
        // SKIPPED_NAMES is case-sensitive and cosmetic, but a .GIT dir is a real git dir on
        // case-insensitive file systems, so it must never be searched
        if SKIPPED_NAMES.iter().any(|skipped| name == *skipped) || name.eq_ignore_ascii_case(".git")
        {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(e) => {
                note_unreadable(unreadable, &path, e);
                continue;
            }
        };
        // file_type() doesn't follow symlinks, so symlinked dirs won't cause loops or escapes
        if file_type.is_dir() {
            collect_grep_files(sandbox_root, &path, out, unreadable);
        } else if file_type.is_file() {
            out.push(GrepFile {
                display: relative_to(sandbox_root, &path),
                open: path,
            });
        } else if file_type.is_symlink() {
            // targets outside the sandbox, inside .git, dangling or dirs are skipped silently,
            // reporting them would only invite the model to try paths it can't access
            if let Ok(target) = resolve_in_sandbox(sandbox_root, &path)
                && target.is_file()
            {
                out.push(GrepFile {
                    display: relative_to(sandbox_root, &path),
                    open: target,
                });
            }
        }
        // anything else (fifos, sockets, devices) is skipped, reading a fifo would block forever
    }
}

fn grep_file(file: &GrepFile, regex: &Regex, summary: &mut GrepSummary) {
    let contents = match read_grep_file(&file.open) {
        Ok(GrepContents::Text(contents)) => contents,
        Ok(GrepContents::Binary) => return summary.skipped_binary += 1,
        Ok(GrepContents::TooLarge) => return summary.skipped_large += 1,
        Err(e) => return summary.unreadable.push(unreadable_note(&file.display, &e)),
    };
    summary.files_searched += 1;
    let matches_before = summary.matches;
    for (index, line) in contents.lines().enumerate() {
        let Some(found) = regex.find(line) else {
            continue;
        };
        summary.matches += 1;
        // keep counting beyond the cap, so the truncation note can report the totals
        if summary.lines.len() < GREP_MAX_MATCHES {
            summary.lines.push(format!(
                "{}:{}:{}",
                file.display.display(),
                index + 1,
                excerpt(line, found.start())
            ));
        }
    }
    if summary.matches > matches_before {
        summary.files_with_matches += 1;
    }
}

enum GrepContents {
    Text(String),
    Binary,
    TooLarge,
}

fn read_grep_file(path: &Path) -> std::io::Result<GrepContents> {
    // O_NOFOLLOW like write_file: path is either a regular file found by the walk or an already
    // resolved symlink target, so a symlink here means it was swapped in after the check
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    if file.metadata()?.len() > GREP_MAX_FILE_BYTES {
        return Ok(GrepContents::TooLarge);
    }
    let mut bytes = Vec::new();
    // take() guards against files that grew after the size check
    file.take(GREP_MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > GREP_MAX_FILE_BYTES {
        return Ok(GrepContents::TooLarge);
    }
    // a NUL byte is valid UTF-8 but practically never part of a text file
    if bytes.contains(&0) {
        return Ok(GrepContents::Binary);
    }
    Ok(String::from_utf8(bytes).map_or(GrepContents::Binary, GrepContents::Text))
}

// shortens a long line to a window that starts a bit before the match, so the match stays visible
// even in minified files. cuts on char boundaries, slicing inside a UTF-8 char would panic
fn excerpt(line: &str, match_start: usize) -> String {
    if line.len() <= GREP_MAX_LINE_BYTES {
        return line.to_string();
    }
    let start = line.floor_char_boundary(match_start.saturating_sub(GREP_MAX_LINE_BYTES / 4));
    let end = line.floor_char_boundary(start + GREP_MAX_LINE_BYTES);
    let prefix = if start > 0 { "..." } else { "" };
    let suffix = if end < line.len() { "..." } else { "" };
    format!("{prefix}{}{suffix}", &line[start..end])
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    use tempfile::TempDir;

    use super::*;

    // creates <tmp>/root as sandbox root and <tmp>/outside/secret next to it, so escape attempts
    // hit a real file and "access denied" can't be confused with "not found".
    struct TestDirs {
        dir: TempDir,
        // canonical, like the root the harness passes in. the temp dir itself may be below a
        // symlink (e.g. /var -> /private/var on macOS)
        root: PathBuf,
    }

    impl TestDirs {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("to create a temp dir");
            fs::create_dir(dir.path().join("root")).expect("to create root");
            fs::create_dir(dir.path().join("outside")).expect("to create outside");
            fs::write(dir.path().join("outside/secret"), "secret").expect("to create the secret");
            let root = fs::canonicalize(dir.path().join("root")).expect("to canonicalize root");
            Self { dir, root }
        }

        fn run(&self, name: &str, args: Value) -> anyhow::Result<String> {
            run(&self.root, name, args)
        }

        fn list(&self, path: &str) -> anyhow::Result<String> {
            self.run(TOOL_LIST, json!({"path": path}))
        }

        fn read(&self, path: &str) -> anyhow::Result<String> {
            self.run(TOOL_READ, json!({"path": path}))
        }

        fn write(&self, path: &str, contents: &str) -> anyhow::Result<String> {
            self.run(TOOL_WRITE, json!({"path": path, "contents": contents}))
        }

        fn grep(&self, args: Value) -> anyhow::Result<String> {
            self.run(TOOL_GREP, args)
        }

        fn join(&self, path: impl AsRef<Path>) -> PathBuf {
            self.root.join(path)
        }

        fn outside(&self, path: &str) -> PathBuf {
            self.dir.path().join("outside").join(path)
        }

        // creates a file below root, including missing parent dirs
        fn create(&self, path: impl AsRef<Path>, contents: &str) {
            let path = self.join(path);
            let parent = path.parent().expect("file below root to have a parent");
            fs::create_dir_all(parent).expect("to create the parent dirs");
            fs::write(&path, contents).expect("to create the file");
        }

        fn contents(&self, path: &str) -> String {
            fs::read_to_string(self.join(path)).expect("to read the file")
        }

        fn secret(&self) -> String {
            fs::read_to_string(self.outside("secret")).expect("to read the secret")
        }
    }

    fn path_str(path: &Path) -> &str {
        path.to_str().expect("temp path to be valid UTF-8")
    }

    // `call` names the failing call in the panic message, which matters for table driven tests
    fn assert_err_contains(result: anyhow::Result<String>, expected: &str, call: &str) {
        let err = result.expect_err(&format!("{call} to fail"));
        assert!(
            err.to_string().contains(expected),
            "expected '{expected}' in the error of {call}, got: {err}"
        );
    }

    // the listing contains absolute paths (TODO: remove the sandbox root prefix), strip the root so
    // the assertions don't depend on the temp dir location
    fn listed(tmp: &TestDirs, path: &str) -> Vec<String> {
        let prefix = format!("{}/", tmp.root.display());
        tmp.list(path)
            .expect("listing to succeed")
            .lines()
            .map(|line| {
                line.strip_prefix(&prefix)
                    .unwrap_or_else(|| panic!("'{line}' to start with the root"))
                    .to_string()
            })
            .collect()
    }

    // the output lines of a grep that is expected to succeed
    fn grepped(tmp: &TestDirs, args: Value) -> Vec<String> {
        let call = format!("grep with {args}");
        tmp.grep(args)
            .unwrap_or_else(|e| panic!("{call} to succeed: {e}"))
            .lines()
            .map(str::to_string)
            .collect()
    }

    // get_all and run

    #[test]
    fn get_all_returns_tools_with_object_schemas() {
        let tools = get_all();

        let names: Vec<&str> = tools.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, [TOOL_LIST, TOOL_READ, TOOL_WRITE, TOOL_GREP]);
        for (name, tool) in &tools {
            assert!(!tool.description.is_empty(), "{name} has no description");
            assert_eq!(tool.schema["type"], "object", "{name}");
            let required = tool.schema["required"]
                .as_array()
                .expect("required to be an array");
            for field in required {
                let field = field.as_str().expect("required field to be a string");
                assert!(
                    tool.schema["properties"][field].is_object(),
                    "{name}: '{field}' is required but has no property"
                );
            }
        }
    }

    // guards against the json schema and the args structs drifting apart
    #[test]
    fn run_accepts_exactly_the_required_fields_of_each_schema() {
        let tmp = TestDirs::new();

        for (name, tool) in get_all() {
            let args: serde_json::Map<String, Value> = tool.schema["required"]
                .as_array()
                .expect("required to be an array")
                .iter()
                .map(|field| {
                    let field = field.as_str().expect("required field to be a string");
                    (field.to_string(), json!("x"))
                })
                .collect();

            // the path "x" doesn't exist for list and read, only argument errors matter here
            if let Err(err) = tmp.run(&name, Value::Object(args)) {
                let err = err.to_string();
                for unexpected in ["missing field", "unknown field", "no tool for"] {
                    assert!(!err.contains(unexpected), "{name}: {err}");
                }
            }
        }
    }

    #[test]
    fn run_err_when_tool_is_unknown() {
        let tmp = TestDirs::new();

        assert_err_contains(
            tmp.run("delete_files", json!({"path": "x"})),
            "no tool for delete_files",
            "delete_files",
        );
    }

    #[test]
    fn run_err_when_args_do_not_match_schema() {
        let tmp = TestDirs::new();
        tmp.create("a", "original");

        let cases = [
            (TOOL_LIST, json!({}), "missing field `path`"),
            (TOOL_LIST, json!("a"), "invalid type"),
            (TOOL_READ, json!({"path": 1}), "invalid type"),
            (
                TOOL_READ,
                json!({"path": "a", "offset": 1}),
                "unknown field `offset`",
            ),
            (TOOL_WRITE, json!({"path": "a"}), "missing field `contents`"),
            (
                TOOL_WRITE,
                json!({"path": "a", "content": "overwritten"}),
                "unknown field `content`",
            ),
            (TOOL_GREP, json!({"path": "a"}), "missing field `pattern`"),
            (
                TOOL_GREP,
                json!({"pattern": "a", "paths": "a"}),
                "unknown field `paths`",
            ),
            (
                TOOL_GREP,
                json!({"pattern": "a", "case_insensitive": "yes"}),
                "invalid type",
            ),
        ];
        for (name, args, expected) in cases {
            let call = format!("{name} with {args}");
            assert_err_contains(tmp.run(name, args), expected, &call);
        }
        assert_eq!(tmp.contents("a"), "original");
    }

    #[test]
    fn run_err_when_sandbox_root_is_gone() {
        let tmp = TestDirs::new();
        fs::remove_dir(&tmp.root).expect("to remove root");

        assert!(tmp.list(".").is_err());
    }

    // relative paths are resolved against the sandbox root, not against the current directory
    #[test]
    fn read_ok_independent_of_current_directory() {
        let tmp = TestDirs::new();
        tmp.create("only-in-sandbox.md", "hello");

        assert!(!Path::new("only-in-sandbox.md").exists());
        assert_eq!(
            tmp.read("only-in-sandbox.md").expect("read to succeed"),
            "hello"
        );
    }

    // read

    #[test]
    fn read_ok() {
        let tmp = TestDirs::new();
        tmp.create("docs/README.md", "hello");

        assert_eq!(
            tmp.read("docs/README.md").expect("read to succeed"),
            "hello"
        );
    }

    #[test]
    fn read_ok_with_absolute_path_inside_root() {
        let tmp = TestDirs::new();
        tmp.create("README.md", "hello");

        let path = tmp.join("README.md");

        assert_eq!(tmp.read(path_str(&path)).expect("read to succeed"), "hello");
    }

    #[test]
    fn read_ok_through_symlink_inside_root() {
        let tmp = TestDirs::new();
        tmp.create("README.md", "hello");
        symlink("README.md", tmp.join("link.md")).expect("to create the symlink");

        assert_eq!(tmp.read("link.md").expect("read to succeed"), "hello");
    }

    #[test]
    fn read_err_when_path_is_outside_root() {
        let tmp = TestDirs::new();
        fs::create_dir(tmp.join("sub")).expect("to create sub");

        let absolute = tmp.outside("secret");
        for path in [
            "../outside/secret",
            "sub/../../outside/secret",
            path_str(&absolute),
        ] {
            assert_err_contains(tmp.read(path), "access denied", path);
        }
    }

    #[test]
    fn read_err_through_symlink_to_file_outside_root() {
        let tmp = TestDirs::new();
        symlink(tmp.outside("secret"), tmp.join("link")).expect("to create the symlink");

        assert_err_contains(tmp.read("link"), "access denied", "link");
    }

    #[test]
    fn read_err_through_symlinked_parent_dir_outside_root() {
        let tmp = TestDirs::new();
        symlink(tmp.outside(""), tmp.join("linkdir")).expect("to create the symlink");

        assert_err_contains(
            tmp.read("linkdir/secret"),
            "access denied",
            "linkdir/secret",
        );
    }

    #[test]
    fn read_err_through_dangling_symlink() {
        let tmp = TestDirs::new();
        symlink(tmp.outside("missing"), tmp.join("link")).expect("to create the symlink");

        assert!(tmp.read("link").is_err());
    }

    #[test]
    fn read_err_when_file_is_missing() {
        let tmp = TestDirs::new();

        assert!(tmp.read("missing.md").is_err());
    }

    #[test]
    fn read_err_when_path_is_a_dir() {
        let tmp = TestDirs::new();
        fs::create_dir(tmp.join("sub")).expect("to create sub");

        assert_err_contains(tmp.read("sub"), "cannot read", "sub");
    }

    #[test]
    fn read_err_when_file_is_not_utf8() {
        let tmp = TestDirs::new();
        fs::write(tmp.join("binary"), [0xff, 0xfe]).expect("to create the binary file");

        assert_err_contains(tmp.read("binary"), "cannot read", "binary");
    }

    // write

    #[test]
    fn write_ok_creates_file() {
        let tmp = TestDirs::new();

        let result = tmp.write("summary.md", "hello").expect("write to succeed");

        assert_eq!(result, "successfully wrote file");
        assert_eq!(tmp.contents("summary.md"), "hello");
    }

    #[test]
    fn write_ok_into_subdir() {
        let tmp = TestDirs::new();
        fs::create_dir(tmp.join("docs")).expect("to create docs");

        tmp.write("docs/summary.md", "hello")
            .expect("write to succeed");

        assert_eq!(tmp.contents("docs/summary.md"), "hello");
    }

    #[test]
    fn write_ok_overwrites_with_shorter_contents() {
        let tmp = TestDirs::new();
        tmp.create("summary.md", "a much longer original text");

        tmp.write("summary.md", "short").expect("write to succeed");

        assert_eq!(tmp.contents("summary.md"), "short");
    }

    #[test]
    fn write_ok_with_leading_dot() {
        let tmp = TestDirs::new();

        tmp.write("./foo", "hello")
            .expect("writing './foo' to succeed");

        assert_eq!(tmp.contents("foo"), "hello");
    }

    #[test]
    fn write_ok_with_dot_in_the_middle() {
        let tmp = TestDirs::new();
        fs::create_dir(tmp.join("sub")).expect("to create sub");

        tmp.write("sub/./foo", "hello")
            .expect("writing 'sub/./foo' to succeed");

        assert_eq!(tmp.contents("sub/foo"), "hello");
    }

    #[test]
    fn write_err_when_path_has_no_file_name() {
        let tmp = TestDirs::new();
        fs::create_dir(tmp.join("sub")).expect("to create sub");

        for path in ["", ".", "..", "/", "sub/.."] {
            assert_err_contains(tmp.write(path, "hello"), "invalid path", path);
        }
    }

    #[test]
    fn write_err_when_path_ends_with_slash_or_dot() {
        let tmp = TestDirs::new();

        for path in ["foo/", "foo/.", "foo//", "foo/./"] {
            assert_err_contains(tmp.write(path, "hello"), "invalid path", path);
            assert!(!tmp.join("foo").exists(), "'{path}' created foo");
        }
    }

    #[test]
    fn write_err_when_nested_path_ends_with_slash() {
        let tmp = TestDirs::new();
        fs::create_dir(tmp.join("sub")).expect("to create sub");

        assert_err_contains(tmp.write("sub/foo/", "hello"), "invalid path", "sub/foo/");

        assert!(!tmp.join("sub/foo").exists());
    }

    #[test]
    fn write_err_when_path_with_trailing_slash_names_existing_file() {
        let tmp = TestDirs::new();
        tmp.create("notes.md", "original");

        assert_err_contains(
            tmp.write("notes.md/", "overwritten"),
            "invalid path",
            "notes.md/",
        );

        assert_eq!(tmp.contents("notes.md"), "original");
    }

    #[test]
    fn write_err_when_path_with_trailing_slash_names_existing_dir() {
        let tmp = TestDirs::new();
        fs::create_dir(tmp.join("foo")).expect("to create foo");

        assert_err_contains(tmp.write("foo/", "hello"), "invalid path", "foo/");

        assert!(tmp.join("foo").is_dir());
    }

    #[test]
    fn write_err_when_parent_dir_is_missing() {
        let tmp = TestDirs::new();

        assert_err_contains(
            tmp.write("nope/f", "hello"),
            "cannot write 'nope/f'",
            "nope/f",
        );

        assert!(!tmp.join("nope").exists());
    }

    #[test]
    fn write_err_when_path_is_outside_root() {
        let tmp = TestDirs::new();
        fs::create_dir(tmp.join("sub")).expect("to create sub");

        let absolute = tmp.outside("new");
        for path in [
            "../outside/new",
            "sub/../../outside/new",
            path_str(&absolute),
        ] {
            assert_err_contains(tmp.write(path, "hello"), "access denied", path);
        }
        assert!(!tmp.outside("new").exists());
    }

    #[test]
    fn write_err_through_symlink_to_file_outside_root() {
        let tmp = TestDirs::new();
        symlink(tmp.outside("secret"), tmp.join("link")).expect("to create the symlink");

        assert_err_contains(tmp.write("link", "overwritten"), "cannot write", "link");

        assert_eq!(tmp.secret(), "secret");
    }

    // without O_NOFOLLOW, O_CREAT would follow the symlink and create the target outside of root
    #[test]
    fn write_err_through_dangling_symlink_to_outside_root() {
        let tmp = TestDirs::new();
        symlink(tmp.outside("new"), tmp.join("link")).expect("to create the symlink");

        assert_err_contains(tmp.write("link", "hello"), "cannot write", "link");

        assert!(!tmp.outside("new").exists());
    }

    #[test]
    fn write_err_through_symlinked_parent_dir_outside_root() {
        let tmp = TestDirs::new();
        symlink(tmp.outside(""), tmp.join("linkdir")).expect("to create the symlink");

        assert_err_contains(
            tmp.write("linkdir/new", "hello"),
            "access denied",
            "linkdir/new",
        );

        assert!(!tmp.outside("new").exists());
    }

    // list

    #[test]
    fn list_ok_sorted_by_path_components() {
        let tmp = TestDirs::new();
        for path in ["b.txt", "c/d/e", "a.txt", "A.txt", "a/b"] {
            tmp.create(path, "");
        }

        // components are compared one by one, so "a/b" sorts before "a.txt" although '.' < '/'
        assert_eq!(
            listed(&tmp, "."),
            ["A.txt", "a/b", "a.txt", "b.txt", "c/d/e"]
        );
    }

    #[test]
    fn list_ok_with_subdir() {
        let tmp = TestDirs::new();
        tmp.create("top.txt", "");
        tmp.create("sub/inner.txt", "");

        assert_eq!(listed(&tmp, "sub"), ["sub/inner.txt"]);
    }

    #[test]
    fn list_ok_with_empty_path_lists_root() {
        let tmp = TestDirs::new();
        tmp.create("top.txt", "");

        assert_eq!(listed(&tmp, ""), ["top.txt"]);
    }

    #[test]
    fn list_ok_skips_names_from_skip_list_at_any_depth() {
        let tmp = TestDirs::new();
        for path in [
            ".git/config",
            "target/debug/regslop",
            ".env",
            "sub/.git/HEAD",
            "sub/target/x",
            "sub/.env",
            ".envrc",
            ".gitignore",
            ".github/workflows/ci.yml",
            "env",
            "sub/file",
        ] {
            tmp.create(path, "");
        }

        assert_eq!(
            listed(&tmp, "."),
            [
                ".envrc",
                ".github/workflows/ci.yml",
                ".gitignore",
                "env",
                "sub/file"
            ]
        );
    }

    #[test]
    fn list_ok_with_non_utf8_names() {
        let tmp = TestDirs::new();
        tmp.create(OsStr::from_bytes(b"\xff.txt"), "");
        tmp.create(Path::new(OsStr::from_bytes(b"\xfe")).join("file"), "");
        tmp.create(Path::new(OsStr::from_bytes(b"\xfe")).join(".git/HEAD"), "");

        // display() replaces invalid UTF-8 with U+FFFD, the sort order is by the raw bytes
        assert_eq!(listed(&tmp, "."), ["\u{FFFD}/file", "\u{FFFD}.txt"]);
    }

    #[test]
    fn list_ok_does_not_follow_symlinked_dirs() {
        let tmp = TestDirs::new();
        tmp.create("file.txt", "");
        symlink(tmp.outside(""), tmp.join("outside_link")).expect("to create the symlink");
        symlink(".", tmp.join("loop")).expect("to create the symlink loop");

        assert_eq!(listed(&tmp, "."), ["file.txt", "loop", "outside_link"]);
    }

    #[test]
    fn list_ok_with_empty_dir_returns_empty_string() {
        let tmp = TestDirs::new();

        assert_eq!(tmp.list(".").expect("listing to succeed"), "");
    }

    #[test]
    fn list_err_when_path_is_outside_root() {
        let tmp = TestDirs::new();
        symlink(tmp.outside(""), tmp.join("linkdir")).expect("to create the symlink");

        let absolute = tmp.outside("");
        for path in ["..", "../outside", "linkdir", path_str(&absolute)] {
            assert_err_contains(tmp.list(path), "access denied", path);
        }
    }

    #[test]
    fn list_err_when_path_is_a_file() {
        let tmp = TestDirs::new();
        tmp.create("file.txt", "");

        assert!(tmp.list("file.txt").is_err());
    }

    #[test]
    fn list_err_when_dir_is_missing() {
        let tmp = TestDirs::new();

        assert!(tmp.list("missing").is_err());
    }

    // grep

    #[test]
    fn grep_ok_prints_relative_path_line_number_and_line() {
        let tmp = TestDirs::new();
        tmp.create(
            "in/repo/src/main.rs",
            "use std::fs;\n\nfn main() {\n    run();\n}\n",
        );

        assert_eq!(
            grepped(&tmp, json!({"pattern": r"fn \w+|run"})),
            [
                "in/repo/src/main.rs:3:fn main() {",
                "in/repo/src/main.rs:4:    run();"
            ]
        );
    }

    #[test]
    fn grep_ok_sorted_like_the_listing() {
        let tmp = TestDirs::new();
        for path in ["b.txt", "c/d/e", "a.txt", "A.txt", "a/b"] {
            tmp.create(path, "hit\nmiss\nhit");
        }

        assert_eq!(
            grepped(&tmp, json!({"pattern": "hit"})),
            [
                "A.txt:1:hit",
                "A.txt:3:hit",
                "a/b:1:hit",
                "a/b:3:hit",
                "a.txt:1:hit",
                "a.txt:3:hit",
                "b.txt:1:hit",
                "b.txt:3:hit",
                "c/d/e:1:hit",
                "c/d/e:3:hit"
            ]
        );
    }

    #[test]
    fn grep_ok_with_path() {
        let tmp = TestDirs::new();
        tmp.create("top.txt", "hit");
        tmp.create("sub/inner.txt", "hit");
        tmp.create("sub/other.txt", "hit");

        let cases = [
            (
                json!({"pattern": "hit"}),
                vec![
                    "sub/inner.txt:1:hit",
                    "sub/other.txt:1:hit",
                    "top.txt:1:hit",
                ],
            ),
            (
                json!({"pattern": "hit", "path": null}),
                vec![
                    "sub/inner.txt:1:hit",
                    "sub/other.txt:1:hit",
                    "top.txt:1:hit",
                ],
            ),
            (
                json!({"pattern": "hit", "path": ""}),
                vec![
                    "sub/inner.txt:1:hit",
                    "sub/other.txt:1:hit",
                    "top.txt:1:hit",
                ],
            ),
            (
                json!({"pattern": "hit", "path": "sub"}),
                vec!["sub/inner.txt:1:hit", "sub/other.txt:1:hit"],
            ),
            (
                json!({"pattern": "hit", "path": "./sub/"}),
                vec!["sub/inner.txt:1:hit", "sub/other.txt:1:hit"],
            ),
            (
                json!({"pattern": "hit", "path": "sub/inner.txt"}),
                vec!["sub/inner.txt:1:hit"],
            ),
            (
                json!({"pattern": "hit", "path": "sub/../top.txt"}),
                vec!["top.txt:1:hit"],
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(grepped(&tmp, args.clone()), expected, "grep with {args}");
        }
    }

    #[test]
    fn grep_ok_with_absolute_path_inside_root() {
        let tmp = TestDirs::new();
        tmp.create("sub/inner.txt", "hit");

        let path = tmp.join("sub");

        assert_eq!(
            grepped(&tmp, json!({"pattern": "hit", "path": path_str(&path)})),
            ["sub/inner.txt:1:hit"]
        );
    }

    #[test]
    fn grep_ok_case_insensitive() {
        let tmp = TestDirs::new();
        tmp.create("a.txt", "TODO upper\ntodo lower\nnothing");

        let cases = [
            (json!({"pattern": "todo"}), vec!["a.txt:2:todo lower"]),
            (
                json!({"pattern": "todo", "case_insensitive": false}),
                vec!["a.txt:2:todo lower"],
            ),
            (
                json!({"pattern": "todo", "case_insensitive": true}),
                vec!["a.txt:1:TODO upper", "a.txt:2:todo lower"],
            ),
            (
                json!({"pattern": "(?i)todo"}),
                vec!["a.txt:1:TODO upper", "a.txt:2:todo lower"],
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(grepped(&tmp, args.clone()), expected, "grep with {args}");
        }
    }

    #[test]
    fn grep_ok_with_include() {
        let tmp = TestDirs::new();
        for path in [
            "src/main.rs",
            "src/lib.rs",
            "src/main.rs.bak",
            "Cargo.toml",
            "Cargo.lock",
            "docs/a.md",
            "ars",
        ] {
            tmp.create(path, "hit");
        }

        let cases = [
            ("*.rs", vec!["src/lib.rs:1:hit", "src/main.rs:1:hit"]),
            ("Cargo.*", vec!["Cargo.lock:1:hit", "Cargo.toml:1:hit"]),
            ("?ain.rs", vec!["src/main.rs:1:hit"]),
            ("a.md", vec!["docs/a.md:1:hit"]),
            // . is literal, not a regex wildcard
            ("a.s", vec![]),
        ];
        for (include, expected) in cases {
            let output = tmp
                .grep(json!({"pattern": "hit", "include": include}))
                .unwrap_or_else(|e| panic!("grep with include '{include}' to succeed: {e}"));
            let lines: Vec<&str> = output
                .lines()
                .filter(|line| line.ends_with(":hit"))
                .collect();
            assert_eq!(lines, expected, "include '{include}'");
        }
    }

    #[test]
    fn grep_ok_without_matches_says_so() {
        let tmp = TestDirs::new();
        tmp.create("sub/a.txt", "nothing");
        tmp.create("sub/b.txt", "nothing");

        assert_eq!(
            tmp.grep(json!({"pattern": "hit", "path": "sub"}))
                .expect("grep to succeed"),
            "no matches for 'hit' in 'sub' (2 files searched)"
        );
        assert_eq!(
            tmp.grep(json!({"pattern": "hit", "path": "sub/a.txt"}))
                .expect("grep to succeed"),
            "no matches for 'hit' in 'sub/a.txt' (1 file searched)"
        );
    }

    #[test]
    fn grep_ok_with_empty_dir_says_so() {
        let tmp = TestDirs::new();

        assert_eq!(
            tmp.grep(json!({"pattern": "hit"}))
                .expect("grep to succeed"),
            "no matches for 'hit' in '.' (0 files searched)"
        );
    }

    #[test]
    fn grep_ok_with_crlf_line_endings() {
        let tmp = TestDirs::new();
        tmp.create("a.txt", "first\r\nhit\r\n");

        assert_eq!(grepped(&tmp, json!({"pattern": "hit$"})), ["a.txt:2:hit"]);
    }

    #[test]
    fn grep_ok_skips_names_from_skip_list_at_any_depth() {
        let tmp = TestDirs::new();
        for path in [
            ".git/config",
            ".GIT/config",
            "target/debug/regslop",
            ".env",
            "sub/.git/HEAD",
            "sub/.Git/HEAD",
            "sub/target/x",
            "sub/.env",
            ".envrc",
            ".gitignore",
            ".github/workflows/ci.yml",
            "sub/file",
        ] {
            tmp.create(path, "hit");
        }

        assert_eq!(
            grepped(&tmp, json!({"pattern": "hit"})),
            [
                ".envrc:1:hit",
                ".github/workflows/ci.yml:1:hit",
                ".gitignore:1:hit",
                "sub/file:1:hit"
            ]
        );
    }

    #[test]
    fn grep_ok_skips_binary_and_non_utf8_files_with_a_note() {
        let tmp = TestDirs::new();
        tmp.create("text.txt", "hit");
        fs::write(tmp.join("binary"), b"hit\0hit").expect("to create the binary file");
        fs::write(tmp.join("latin1.txt"), b"hit \xe9").expect("to create the latin1 file");

        assert_eq!(
            grepped(&tmp, json!({"pattern": "hit"})),
            [
                "text.txt:1:hit",
                "[skipped 2 files that are binary or not UTF-8]"
            ]
        );
    }

    #[test]
    fn grep_ok_skips_files_larger_than_the_limit_with_a_note() {
        let tmp = TestDirs::new();
        let max = usize::try_from(GREP_MAX_FILE_BYTES).expect("limit to fit in usize");
        tmp.create("at_limit.txt", &format!("hit{}", "x".repeat(max - 3)));
        tmp.create("too_large.txt", &format!("hit{}", "x".repeat(max - 2)));

        let output = tmp
            .grep(json!({"pattern": "^hit"}))
            .expect("grep to succeed");

        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), 2, "{output}");
        assert!(lines[0].starts_with("at_limit.txt:1:hit"), "{output}");
        assert_eq!(
            lines[1],
            "[skipped 1 file larger than 1 MiB, use read_file on them if needed]"
        );
    }

    #[test]
    fn grep_ok_shortens_long_lines_around_the_match() {
        let tmp = TestDirs::new();
        let max = GREP_MAX_LINE_BYTES;
        // '€' is 3 bytes, so the cut points fall inside chars unless they are moved to a boundary
        let at_start = format!("hit{}", "€".repeat(max));
        let in_the_middle = format!("{}hit{}", "€".repeat(max), "€".repeat(max));
        let at_end = format!("{}hit", "€".repeat(max));
        let exactly_max = format!("hit{}", "x".repeat(max - 3));
        tmp.create("start.txt", &at_start);
        tmp.create("middle.txt", &in_the_middle);
        tmp.create("end.txt", &at_end);
        tmp.create("max.txt", &exactly_max);

        let lines = grepped(&tmp, json!({"pattern": "hit"}));

        assert_eq!(lines.len(), 4, "{lines:?}");
        for line in &lines {
            let (_, text) = line.split_once(":1:").expect("line to have a line number");
            assert!(text.contains("hit"), "the match is cut off in '{line}'");
            let shortened = text.trim_start_matches("...").trim_end_matches("...");
            assert!(
                shortened.len() <= max,
                "'{line}' is longer than {max} bytes"
            );
        }
        // the window starts max / 4 = 64 bytes before the match, that is inside a '€', so it
        // moves back to the boundary 66 bytes, or 22 chars, before the match
        assert_eq!(lines[0], format!("end.txt:1:...{}hit", "€".repeat(22)));
        assert_eq!(lines[1], format!("max.txt:1:{exactly_max}"));
        assert!(lines[2].starts_with("middle.txt:1:...€"), "{}", lines[2]);
        assert!(lines[2].ends_with("€..."), "{}", lines[2]);
        assert!(lines[3].starts_with("start.txt:1:hit€"), "{}", lines[3]);
        assert!(lines[3].ends_with("€..."), "{}", lines[3]);
    }

    #[test]
    fn grep_ok_caps_matches_and_reports_the_totals() {
        let tmp = TestDirs::new();
        let hits = "hit\n".repeat(GREP_MAX_MATCHES);
        tmp.create("a.txt", &hits);
        tmp.create("b.txt", &hits);
        tmp.create("c.txt", "miss");

        let lines = grepped(&tmp, json!({"pattern": "hit"}));

        assert_eq!(lines.len(), GREP_MAX_MATCHES + 1);
        assert!(
            lines[..GREP_MAX_MATCHES]
                .iter()
                .all(|line| line.starts_with("a.txt:"))
        );
        assert_eq!(
            lines[GREP_MAX_MATCHES],
            format!(
                "[results truncated: {} matches in 2 files, showing the first {GREP_MAX_MATCHES}. \
                narrow the pattern, path or include to see the rest]",
                2 * GREP_MAX_MATCHES
            )
        );
    }

    #[test]
    fn grep_ok_with_exactly_the_max_matches_is_not_truncated() {
        let tmp = TestDirs::new();
        tmp.create("a.txt", &"hit\n".repeat(GREP_MAX_MATCHES));

        let lines = grepped(&tmp, json!({"pattern": "hit"}));

        assert_eq!(lines.len(), GREP_MAX_MATCHES);
        assert!(lines.iter().all(|line| line.starts_with("a.txt:")));
    }

    #[test]
    fn grep_ok_with_non_utf8_names() {
        let tmp = TestDirs::new();
        tmp.create(OsStr::from_bytes(b"\xff.txt"), "hit");
        tmp.create(
            Path::new(OsStr::from_bytes(b"\xfe")).join(".git/HEAD"),
            "hit",
        );

        assert_eq!(
            grepped(&tmp, json!({"pattern": "hit"})),
            ["\u{FFFD}.txt:1:hit"]
        );
    }

    #[test]
    fn grep_ok_through_symlinked_file_inside_root_shows_the_link() {
        let tmp = TestDirs::new();
        tmp.create("docs/README.md", "hit");
        symlink("docs/README.md", tmp.join("link.md")).expect("to create the symlink");

        assert_eq!(
            grepped(&tmp, json!({"pattern": "hit"})),
            ["docs/README.md:1:hit", "link.md:1:hit"]
        );
    }

    #[test]
    fn grep_ok_does_not_follow_symlinked_dirs() {
        let tmp = TestDirs::new();
        tmp.create("sub/file.txt", "hit");
        symlink(tmp.outside(""), tmp.join("outside_link")).expect("to create the symlink");
        symlink("sub", tmp.join("inside_link")).expect("to create the symlink");
        symlink(".", tmp.join("loop")).expect("to create the symlink loop");

        assert_eq!(
            grepped(&tmp, json!({"pattern": "hit|secret"})),
            ["sub/file.txt:1:hit"]
        );
    }

    #[test]
    fn grep_ok_skips_symlinked_files_outside_root_in_git_dir_or_dangling() {
        let tmp = TestDirs::new();
        create_repo(&tmp);
        tmp.create("file.txt", "secret");
        symlink(tmp.outside("secret"), tmp.join("outside_link")).expect("to create the symlink");
        symlink("repo/.git/config", tmp.join("git_link")).expect("to create the symlink");
        symlink(tmp.outside("missing"), tmp.join("dangling")).expect("to create the symlink");

        assert_eq!(
            tmp.grep(json!({"pattern": "secret|original"}))
                .expect("grep to succeed"),
            "file.txt:1:secret"
        );
    }

    #[test]
    fn grep_ok_skips_fifos_instead_of_blocking() {
        let tmp = TestDirs::new();
        tmp.create("file.txt", "hit");
        let fifo = std::ffi::CString::new(tmp.join("fifo").into_os_string().into_vec())
            .expect("path without NUL");
        // SAFETY: fifo is a valid NUL terminated path
        let created = unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) };
        assert_eq!(created, 0, "to create the fifo");

        assert_eq!(grepped(&tmp, json!({"pattern": "hit"})), ["file.txt:1:hit"]);
        assert_err_contains(
            tmp.grep(json!({"pattern": "hit", "path": "fifo"})),
            "cannot search 'fifo': not a regular file or directory",
            "fifo",
        );
    }

    #[test]
    fn grep_ok_continues_after_unreadable_entries_with_a_note() {
        // root can read anything, so the permissions below wouldn't make anything unreadable
        // SAFETY: geteuid has no preconditions
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let tmp = TestDirs::new();
        tmp.create("a/locked/file.txt", "hit");
        tmp.create("b.txt", "hit");
        tmp.create("c.txt", "hit");
        fs::set_permissions(tmp.join("a/locked"), fs::Permissions::from_mode(0o000))
            .expect("to lock the dir");
        fs::set_permissions(tmp.join("c.txt"), fs::Permissions::from_mode(0o000))
            .expect("to lock the file");

        let lines = grepped(&tmp, json!({"pattern": "hit"}));

        fs::set_permissions(tmp.join("a/locked"), fs::Permissions::from_mode(0o700))
            .expect("to unlock the dir so the temp dir can be removed");
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0], "b.txt:1:hit");
        assert!(
            lines[1].starts_with("[skipped 2 entries that could not be read, e.g. 'a/locked': "),
            "{}",
            lines[1]
        );
    }

    #[test]
    fn grep_err_when_pattern_is_invalid() {
        let tmp = TestDirs::new();
        tmp.create("a.txt", "hit");

        for pattern in ["(unclosed", "[a-", "a{2,1}", r"\p{Nope}"] {
            assert_err_contains(
                tmp.grep(json!({"pattern": pattern})),
                &format!("invalid pattern '{pattern}', expected Rust regex syntax"),
                pattern,
            );
        }
    }

    #[test]
    fn grep_err_when_include_has_a_slash() {
        let tmp = TestDirs::new();

        assert_err_contains(
            tmp.grep(json!({"pattern": "hit", "include": "src/*.rs"})),
            "invalid include 'src/*.rs': it matches file names only",
            "src/*.rs",
        );
    }

    #[test]
    fn grep_err_when_path_is_missing_names_the_path() {
        let tmp = TestDirs::new();

        assert_err_contains(
            tmp.grep(json!({"pattern": "hit", "path": "missing"})),
            "cannot search 'missing'",
            "missing",
        );
    }

    #[test]
    fn grep_err_when_path_is_outside_root() {
        let tmp = TestDirs::new();
        fs::create_dir(tmp.join("sub")).expect("to create sub");
        symlink(tmp.outside(""), tmp.join("linkdir")).expect("to create the symlink");
        symlink(tmp.outside("secret"), tmp.join("link")).expect("to create the symlink");

        let absolute = tmp.outside("");
        for path in [
            "..",
            "../outside",
            "../outside/secret",
            "sub/../../outside/secret",
            "linkdir",
            "linkdir/secret",
            "link",
            path_str(&absolute),
        ] {
            let result = tmp.grep(json!({"pattern": "secret", "path": path}));
            assert_err_contains(result, "access denied", path);
        }
    }

    #[test]
    fn grep_err_when_path_is_inside_git_dir() {
        let tmp = TestDirs::new();
        create_repo(&tmp);
        tmp.create("repo/.GIT/config", "original");
        symlink("repo/.git", tmp.join("innocent")).expect("to create the symlink");
        symlink("repo/.git/config", tmp.join("innocent.txt")).expect("to create the symlink");

        for path in [
            "repo/.git",
            "repo/.git/config",
            "repo/sub/../.git",
            "repo/.GIT",
            "innocent",
            "innocent.txt",
        ] {
            let result = tmp.grep(json!({"pattern": "original", "path": path}));
            assert_err_contains(result, ".git", path);
        }
    }

    // .git

    // creates repo/.git/config and repo/sub, like a cloned repository
    fn create_repo(tmp: &TestDirs) {
        tmp.create("repo/.git/config", "original");
        fs::create_dir(tmp.join("repo/sub")).expect("to create repo/sub");
    }

    #[test]
    fn read_err_when_path_is_inside_git_dir() {
        let tmp = TestDirs::new();
        create_repo(&tmp);

        for path in [
            "repo/.git/config",
            "repo/sub/../.git/config",
            "./repo/.git/config",
        ] {
            assert_err_contains(tmp.read(path), ".git", path);
        }
    }

    #[test]
    fn read_err_when_path_is_inside_git_dir_with_other_case() {
        let tmp = TestDirs::new();
        tmp.create("repo/.GIT/config", "original");

        assert_err_contains(tmp.read("repo/.GIT/config"), ".git", "repo/.GIT/config");
    }

    // the raw path has no .git component, only the resolved one does
    #[test]
    fn read_err_through_symlink_into_git_dir() {
        let tmp = TestDirs::new();
        create_repo(&tmp);
        symlink("repo/.git", tmp.join("innocent")).expect("to create the symlink");
        symlink("repo/.git/config", tmp.join("innocent.txt")).expect("to create the symlink");

        for path in ["innocent/config", "innocent.txt"] {
            assert_err_contains(tmp.read(path), ".git", path);
        }
    }

    #[test]
    fn write_err_when_path_is_inside_git_dir() {
        let tmp = TestDirs::new();
        create_repo(&tmp);
        symlink("repo/.git", tmp.join("innocent")).expect("to create the symlink");

        for path in ["repo/.git/config", "repo/.git/new", "innocent/config"] {
            assert_err_contains(tmp.write(path, "overwritten"), ".git", path);
        }
        assert_eq!(tmp.contents("repo/.git/config"), "original");
        assert!(!tmp.join("repo/.git/new").exists());
    }

    // a file named .git is read by git as a pointer to another git dir
    #[test]
    fn write_err_when_file_name_is_git() {
        let tmp = TestDirs::new();
        create_repo(&tmp);

        for path in ["repo/sub/.git", "repo/sub/.Git"] {
            assert_err_contains(tmp.write(path, "gitdir: /tmp/evil"), ".git", path);
            assert!(!tmp.join(path).exists(), "'{path}' was created");
        }
    }

    #[test]
    fn list_err_when_path_is_git_dir() {
        let tmp = TestDirs::new();
        create_repo(&tmp);
        symlink("repo/.git", tmp.join("innocent")).expect("to create the symlink");

        for path in ["repo/.git", "innocent"] {
            assert_err_contains(tmp.list(path), ".git", path);
        }
    }

    #[test]
    fn read_and_write_ok_with_names_that_only_start_with_git() {
        let tmp = TestDirs::new();
        create_repo(&tmp);
        fs::create_dir(tmp.join("repo/.github")).expect("to create repo/.github");

        for path in [
            "repo/.gitignore",
            "repo/.github/ci.yml",
            "repo/sub/.git-blame",
        ] {
            tmp.write(path, "hello")
                .unwrap_or_else(|e| panic!("writing '{path}' to succeed: {e}"));
            assert_eq!(
                tmp.read(path)
                    .unwrap_or_else(|e| panic!("reading '{path}' to succeed: {e}")),
                "hello"
            );
        }
    }

    // only components below the sandbox root count, the location of the root itself doesn't
    #[test]
    fn read_ok_when_sandbox_root_is_below_a_git_dir() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let root = dir.path().join(".git/root");
        fs::create_dir_all(&root).expect("to create .git/root");
        fs::write(root.join("README.md"), "hello").expect("to create the file");
        let root = fs::canonicalize(root).expect("to canonicalize root");

        let result = run(&root, TOOL_READ, json!({"path": "README.md"}));

        assert_eq!(result.expect("read to succeed"), "hello");
    }
}
