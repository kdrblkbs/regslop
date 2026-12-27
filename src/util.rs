use std::fs::create_dir_all;
use std::fs::remove_dir_all;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;

#[derive(Debug)]
pub(crate) struct Sandbox {
    pub(crate) root: PathBuf,
    pub(crate) in_dir: PathBuf,
    pub(crate) out_dir: PathBuf,
    /// what the model may change, with absolute paths
    pub(crate) writable: WritableFiles,
}

/// Which files the model may change. The write tools check it with absolute paths, and again before
/// the push with paths relative to the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WritableFiles {
    pub(crate) paths: Vec<PathBuf>,
    /// file extensions allowed in the directories in `paths`, which also limits the file names.
    /// `None` allows all of them. hidden files and directories, whose name starts with a dot, are
    /// never allowed there. a file that is itself in `paths` was chosen by the user, so it is allowed
    /// whatever its name
    pub(crate) extensions: Option<Vec<String>>,
}

impl WritableFiles {
    /// Fails with the reason if `path` can't be changed, or created if it `is_new`. `base` is left
    /// out of the paths in it.
    pub(crate) fn check(&self, path: &Path, base: &Path, is_new: bool) -> anyhow::Result<()> {
        let shown = |path: &Path| {
            let relative = path.strip_prefix(base).unwrap_or(path);
            format!("'{}'", relative.display())
        };
        if self.paths.iter().any(|writable| path == writable) {
            return Ok(());
        }
        let mut below_dirs = self
            .paths
            .iter()
            .filter_map(|dir| path.strip_prefix(dir).ok())
            .peekable();
        if below_dirs.peek().is_none() {
            let writable: Vec<String> = self.paths.iter().map(|path| shown(path)).collect();
            anyhow::bail!(
                "only files at or below {} can be changed",
                writable.join(", ")
            );
        }
        // hidden files are mostly configuration that a tool loads on its own, PROTECTED_NAMES can't
        // list all of them. all: a hidden directory can be listed next to the one that contains it
        let is_hidden = below_dirs.all(|below_dir| {
            below_dir
                .components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
        });
        anyhow::ensure!(
            !is_hidden,
            "files and directories whose name starts with '.' can only be changed if they are \
             listed in writable_paths"
        );
        let Some(extensions) = &self.extensions else {
            return Ok(());
        };
        let has_allowed_extension = path.extension().is_some_and(|extension| {
            extensions
                .iter()
                .any(|allowed| extension.eq_ignore_ascii_case(allowed))
        });
        anyhow::ensure!(
            has_allowed_extension,
            "only files with the extension {} can be changed there",
            extensions
                .iter()
                .map(|extension| format!(".{extension}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        // only the file name: the model can't create directories, so their names are not its choice
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        anyhow::ensure!(
            is_harmless_file_name(&name),
            "the file name must not start with '.' or '-', contain a word that starts with '-', or \
             contain anything but letters, digits, spaces and {SAFE_NAME_CHARS}"
        );
        // unquoted, "a secrets.env b.md" is three files. existing names are not the model's choice
        anyhow::ensure!(
            !is_new || !name.contains(' '),
            "the name of a new file must not contain spaces, use '-' or '_' instead"
        );
        Ok(())
    }
}

// allowed in addition to letters, digits and spaces. a list of forbidden characters can never be
// complete: a script that pastes a name into shell code turns {--lua-filter=x,b}.md into an option,
// and "a #.md" comments out the rest of the command
const SAFE_NAME_CHARS: &str = "-_.()";

// characters that unicode counts as letters or accents but that are invisible: two names that differ
// only in them look the same to a reviewer. a test checks that none is missing
const INVISIBLE_CHARS: &[char] = &['\u{34f}', '\u{115f}', '\u{1160}', '\u{3164}', '\u{ffa0}'];

/// Whether a script that handles the file carelessly still treats `name` as a file. The content
/// isn't the only risk: with `pandoc *.md`, a file called --lua-filter=x.md is an option that runs
/// x.md, and tools load files like .latexmkrc on their own.
fn is_harmless_file_name(name: &str) -> bool {
    !name.starts_with(['.', '-'])
        && name.chars().all(is_harmless_char)
        // an unquoted name is split at spaces: "a --lua-filter=x.md". a lone dash is common in
        // titles and is no option
        && !name
            .split_whitespace()
            .any(|word| word.starts_with('-') && word != "-")
}

fn is_harmless_char(c: char) -> bool {
    let is_allowed = c.is_alphanumeric()
        || c == ' '
        || SAFE_NAME_CHARS.contains(c)
        // accents that are stored separately from their letter, e.g. in names from macOS
        || matches!(c, '\u{300}'..='\u{36f}');
    is_allowed && !INVISIBLE_CHARS.contains(&c)
}

// files that CI systems run, that decide who has to review a change (CODEOWNERS) or that change how
// git treats other files. also instructions that coding agents load on their own, e.g. a review bot in
// CI: a prompt injection could use them to spread from a source repo to the next agent.
// the model must not change them, even in a writable path.
// also files that editors and git hooks load or run, for whoever opens or commits the results.
// this list can't be complete: a pipeline may also run any script or include any file, only
// WritableFiles protects those
const PROTECTED_NAMES: &[&str] = &[
    "CODEOWNERS",
    ".circleci",
    ".buildkite",
    ".travis.yml",
    ".drone.yml",
    ".woodpecker",
    ".woodpecker.yml",
    ".woodpecker.yaml",
    ".cirrus.yml",
    ".appveyor.yml",
    "appveyor.yml",
    "azure-pipelines.yml",
    "azure-pipelines.yaml",
    "bitbucket-pipelines.yml",
    "Jenkinsfile",
    ".husky",
    ".pre-commit-config.yaml",
    ".envrc",
    ".vscode",
    ".devcontainer",
    ".devcontainer.json",
    ".lfsconfig",
    ".mailmap",
    "AGENT.md",
    "AGENTS.md",
    "AGENTS.override.md",
    "CLAUDE.md",
    "CLAUDE.local.md",
    "GEMINI.md",
    "QWEN.md",
    "REVIEW.md",
    "SKILL.md",
    "WARP.md",
    ".agents",
    ".claude",
    ".clinerules",
    ".codex",
    ".cursor",
    ".cursorrules",
    ".gemini",
    ".mcp.json",
    ".windsurf",
    ".windsurfrules",
];
// every name that starts with .git, e.g. .github, .gitlab-ci.yml, .gitignore (can hide new files
// from git add) or .gitattributes (can hide a file from the diff a reviewer sees)
const PROTECTED_PREFIX: &str = ".git";
// GitLab's convention for included files, e.g. docs.gitlab-ci.yml
const PROTECTED_SUFFIXES: &[&str] = &[".gitlab-ci.yml", ".gitlab-ci.yaml"];

/// `name` without upper and lower case. Some file systems ignore the case of all letters, not only of
/// ASCII ones: there AGENTſ.md, with a long s, is the same file as AGENTS.md. The long s only becomes
/// an s in upper case, the Kelvin sign only becomes a k in lower case, so this needs both.
fn fold_case(name: &str) -> String {
    name.to_uppercase().to_lowercase()
}

/// The first component of `path` (relative to its repository) that is CI, git or agent
/// configuration, which includes CODEOWNERS.
pub(crate) fn protected_component(path: &Path) -> Option<String> {
    path.components().find_map(|component| {
        let Component::Normal(name) = component else {
            return None;
        };
        // ignoring case, because on a case-insensitive file system it is the same file
        let name = name.to_string_lossy();
        let folded = fold_case(&name);
        let is_protected = folded.starts_with(PROTECTED_PREFIX)
            || PROTECTED_SUFFIXES
                .iter()
                .any(|suffix| folded.ends_with(suffix))
            || PROTECTED_NAMES
                .iter()
                .any(|protected| folded == fold_case(protected));
        is_protected.then(|| name.into_owned())
    })
}

fn ignore_if_not_found_or_err(e: io::Error) -> anyhow::Result<()> {
    if e.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else {
        Err(e.into())
    }
}

pub(crate) fn prepare_sandbox(
    sandbox_root: impl AsRef<Path>,
    sandbox_in: impl AsRef<Path>,
    sandbox_out: impl AsRef<Path>,
) -> anyhow::Result<Sandbox> {
    let base = sandbox_root.as_ref();
    remove_dir_all(base)
        .or_else(ignore_if_not_found_or_err)
        .with_context(|| format!("removing {}", base.display()))?;

    create_dir_all(base).with_context(|| format!("creating {}", base.display()))?;
    // canonical, because the tools check every path with starts_with against the root. a relative
    // or symlinked root would deny every access. canonicalize needs the dir to exist
    let root = base
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", base.display()))?;

    let in_dir = root.join(sandbox_in);
    let out_dir = root.join(sandbox_out);

    create_dir_all(&in_dir).with_context(|| format!("creating {}", in_dir.display()))?;
    create_dir_all(&out_dir).with_context(|| format!("creating {}", out_dir.display()))?;

    Ok(Sandbox {
        root,
        in_dir,
        // nothing until out_repo is cloned, see git::resolve_writable_paths
        writable: WritableFiles {
            paths: Vec::new(),
            extensions: None,
        },
        out_dir,
    })
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use super::*;

    const IN: &str = "foo";
    const OUT: &str = "bar";

    #[test]
    fn protected_component_ok() {
        for (path, expected) in [
            (".gitlab-ci.yml", Some(".gitlab-ci.yml")),
            (".github/workflows/ci.yml", Some(".github")),
            ("documents/.GitHub/x.md", Some(".GitHub")),
            ("documents/docs.gitlab-ci.yml", Some("docs.gitlab-ci.yml")),
            ("jenkinsfile", Some("jenkinsfile")),
            ("documents/.gitattributes", Some(".gitattributes")),
            ("documents/test-concept/01.md", None),
            ("documents/github/jenkinsfile.md", None),
            ("documents/.gitignore", Some(".gitignore")),
            ("documents/.GitIgnore", Some(".GitIgnore")),
            (".git-blame-ignore-revs", Some(".git-blame-ignore-revs")),
            (".lfsconfig", Some(".lfsconfig")),
            ("docs/CODEOWNERS", Some("CODEOWNERS")),
            ("docs/codeowners", Some("codeowners")),
            ("documents/docs.gitlab-ci.yaml", Some("docs.gitlab-ci.yaml")),
            (".woodpecker.yaml", Some(".woodpecker.yaml")),
            ("AGENTS.md", Some("AGENTS.md")),
            ("documents/CLAUDE.md", Some("CLAUDE.md")),
            ("documents/claude.md", Some("claude.md")),
            ("documents/.claude/commands/x.md", Some(".claude")),
            ("documents/agents-overview.md", None),
            ("documents/codeowners.md", None),
            ("documents/gitignore.md", None),
            // other letters that are the same as s and k if the case of all letters is ignored
            ("documents/AGENT\u{17f}.md", Some("AGENT\u{17f}.md")),
            ("documents/s\u{212a}ill.md", Some("s\u{212a}ill.md")),
            ("documents/QWEN.md", Some("QWEN.md")),
            ("REVIEW.md", Some("REVIEW.md")),
            ("documents/Agent.md", Some("Agent.md")),
            (".mcp.json", Some(".mcp.json")),
            (".husky/pre-commit", Some(".husky")),
            ("documents/Prüfung.md", None),
        ] {
            assert_eq!(
                protected_component(Path::new(path)).as_deref(),
                expected,
                "{path}"
            );
        }
    }

    fn check(path: &str, extensions: Option<&[&str]>) -> anyhow::Result<()> {
        let writable = WritableFiles {
            paths: vec!["/out/documents".into(), "/out/documents/meta.yml".into()],
            extensions: extensions.map(|e| e.iter().map(ToString::to_string).collect()),
        };
        writable.check(Path::new(path), Path::new("/out"), false)
    }

    #[test]
    fn writable_files_check_ok() {
        for path in [
            "/out/documents/a.md",
            "/out/documents/A.MD",
            "/out/documents/sub/a.md",
            "/out/documents/Prüfung 1 - Überblick (neu).md",
            "/out/documents/Pru\u{308}fung.md",
            "/out/documents/node-js_v1.0.md",
            // the user listed this file
            "/out/documents/meta.yml",
            // the model can't create directories, so the name is not its choice
            "/out/documents/R&D/a.md",
        ] {
            check(path, Some(&["md"])).unwrap_or_else(|e| panic!("{path}: {e}"));
        }
        check("/out/documents/a.yml", Some(&["md", "yml"])).expect("yml to be allowed");
        check("/out/documents/a.py", None).expect("every type to be allowed");
        check("/out/documents/a & b", None).expect("every name to be allowed");
    }

    #[test]
    fn writable_files_check_err_for_hidden_paths() {
        for path in [
            "/out/documents/.latexmkrc",
            "/out/documents/.config/a.md",
            "/out/documents/.config/sub/a.md",
            "/out/documents/sub/.envrc",
            "/out/documents/.a.md",
            "/out/documents/.md",
        ] {
            for extensions in [None, Some(["md"].as_slice())] {
                let err = check(path, extensions).expect_err(path).to_string();
                assert!(err.contains("starts with '.'"), "{path}: {err}");
            }
        }
    }

    #[test]
    fn writable_files_check_ok_in_listed_hidden_directories() {
        let hidden = "documents/.vitepress";
        // the order must not matter
        for paths in [["documents", hidden], [hidden, "documents"]] {
            let writable = WritableFiles {
                paths: paths.iter().map(PathBuf::from).collect(),
                extensions: Some(vec!["md".to_string()]),
            };
            let check = |path: &str| writable.check(Path::new(path), Path::new(""), false);

            check("documents/a.md").expect("documents to be ok");
            check("documents/.vitepress/sub/a.md").expect("the listed directory to be ok");
            for path in ["documents/.roo/a.md", "documents/.vitepress/.cache/a.md"] {
                let err = check(path).expect_err(path).to_string();
                assert!(err.contains("starts with '.'"), "{path}: {err}");
            }
        }
    }

    #[test]
    fn writable_files_check_refuses_spaces_only_in_new_names() {
        let writable = WritableFiles {
            paths: vec!["documents".into(), "documents/my report.md".into()],
            extensions: Some(vec!["md".to_string()]),
        };
        let check = |path: &str, is_new| writable.check(Path::new(path), Path::new(""), is_new);

        for name in ["a secrets.env b.md", "a - b.md", " a.md"] {
            let path = format!("documents/{name}");
            check(&path, false).expect("an existing file to be ok");
            let err = check(&path, true).expect_err(name).to_string();
            assert!(err.contains("must not contain spaces"), "{name}: {err}");
        }
        for path in [
            "documents/a-b.md",
            // the model can't create directories, so the name is not its choice
            "documents/my dir/a.md",
            // the user listed this file
            "documents/my report.md",
        ] {
            check(path, true).unwrap_or_else(|e| panic!("{path}: {e}"));
        }
    }

    #[test]
    fn harmless_chars_are_visible() {
        let invisible = regex::Regex::new(r"^\p{Default_Ignorable_Code_Point}$").expect("a regex");
        for c in ('\0'..=char::MAX).filter(|c| is_harmless_char(*c)) {
            assert!(
                !invisible.is_match(c.encode_utf8(&mut [0; 4])),
                "{c:?} is invisible"
            );
        }
        for c in INVISIBLE_CHARS {
            assert!(!is_harmless_file_name(&format!("a{c}.md")), "{c:?}");
        }
    }

    #[test]
    fn writable_files_check_err() {
        for (path, expected) in [
            (
                "/out/Makefile",
                "at or below 'documents', 'documents/meta.yml'",
            ),
            ("/out/documents-old/a.md", "at or below"),
            ("/out/documents/other.yml", "extension .md"),
            ("/out/documents/sub/meta.yml", "extension .md"),
            ("/out/documents/conf.py", "extension .md"),
            ("/out/documents/Makefile", "extension .md"),
            ("/out/documents/a.md.py", "extension .md"),
            ("/out/documents/a.md ", "extension .md"),
            ("/out/documents/-a.md", "file name"),
            ("/out/documents/--lua-filter=evil.md", "file name"),
            ("/out/documents/a --lua-filter=evil.md", "file name"),
            ("/out/documents/$(id).md", "file name"),
            ("/out/documents/`id`.md", "file name"),
            ("/out/documents/a;id.md", "file name"),
            ("/out/documents/a'b.md", "file name"),
            ("/out/documents/a\"b.md", "file name"),
            ("/out/documents/a\\b.md", "file name"),
            ("/out/documents/a\nb.md", "file name"),
            ("/out/documents/{--lua-filter=evil,b}.md", "file name"),
            ("/out/documents/a.md {--lua-filter=evil,b}.md", "file name"),
            ("/out/documents/a #.md", "file name"),
            ("/out/documents/[ab].md", "file name"),
            ("/out/documents/~a.md", "file name"),
            ("/out/documents/@a.md", "file name"),
            // invisible: a zero width space and a right-to-left override
            ("/out/documents/a\u{200b}.md", "file name"),
            ("/out/documents/a\u{202e}b.md", "file name"),
        ] {
            let err = check(path, Some(&["md"])).expect_err(path).to_string();
            assert!(err.contains(expected), "{path}: {err}");
        }
    }

    #[test]
    fn prepare_sandbox_ok() {
        let tmp = tempfile::tempdir().expect("to create a temp dir");
        let sandbox_root = tmp.path().join("sandbox");

        let sandbox = prepare_sandbox(&sandbox_root, IN, OUT).expect("sandbox to be prepared");

        // the temp dir itself may be below a symlink (e.g. /var -> /private/var on macOS)
        let expected_root = sandbox_root
            .canonicalize()
            .expect("to canonicalize the sandbox root");
        assert_eq!(sandbox.root, expected_root);
        assert_eq!(sandbox.in_dir, expected_root.join(IN));
        assert_eq!(sandbox.out_dir, expected_root.join(OUT));
        assert!(sandbox.writable.paths.is_empty(), "nothing is cloned yet");
        assert!(sandbox.in_dir.is_dir());
        assert!(sandbox.out_dir.is_dir());
    }

    #[test]
    fn prepare_sandbox_ok_root_is_canonical() {
        let tmp = tempfile::tempdir().expect("to create a temp dir");
        let tmp_path = tmp
            .path()
            .canonicalize()
            .expect("to canonicalize the temp dir");
        create_dir_all(tmp_path.join("real")).expect("to create real");
        std::os::unix::fs::symlink(tmp_path.join("real"), tmp_path.join("link"))
            .expect("to create the symlink");

        for (sandbox_root, expected_root) in [
            (tmp_path.join("sub/../sandbox"), tmp_path.join("sandbox")),
            (tmp_path.join("link/sandbox"), tmp_path.join("real/sandbox")),
        ] {
            let sandbox = prepare_sandbox(&sandbox_root, IN, OUT).expect("sandbox to be prepared");

            assert_eq!(sandbox.root, expected_root, "{}", sandbox_root.display());
            assert_eq!(sandbox.in_dir, expected_root.join(IN));
            assert_eq!(sandbox.out_dir, expected_root.join(OUT));
        }
    }

    #[test]
    fn prepare_sandbox_with_delete_and_recreate_ok() {
        let tmp = tempfile::tempdir().expect("to create a temp dir");
        let sandbox_root = tmp.path().join("sandbox");
        let sandbox_in_dir = sandbox_root.join(IN);
        let sandbox_in_dir_file = sandbox_in_dir.join("in.file");
        create_dir_all(&sandbox_in_dir).expect("to create sandbox/in in tmp folder");
        File::create(&sandbox_in_dir_file).expect("to create sandbox/in/in.file");
        let sandbox_out_dir = sandbox_root.join(OUT);
        let sandbox_out_dir_file = sandbox_out_dir.join("out.file");
        create_dir_all(&sandbox_out_dir).expect("to create sandbox/out in tmp folder");
        File::create(&sandbox_out_dir_file).expect("to create sandbox/out/out.file");
        let sandbox_root_file = sandbox_root.join("root.file");
        File::create(&sandbox_root_file).expect("to create sandbox/root.file");

        prepare_sandbox(&sandbox_root, IN, OUT).expect("sandbox to be prepared");

        assert!(sandbox_in_dir.is_dir());
        assert!(sandbox_out_dir.is_dir());
        assert!(!sandbox_in_dir_file.exists());
        assert!(!sandbox_out_dir_file.exists());
        assert!(!sandbox_root_file.exists());
    }

    #[test]
    fn prepare_sandbox_err_when_path_is_file() {
        let tmp = tempfile::tempdir().expect("to create a temp dir");
        let sandbox_file = tmp.path().join("sandbox");
        File::create(&sandbox_file).expect("to create file");

        let result = prepare_sandbox(sandbox_file, IN, OUT);

        assert!(result.is_err());
    }
}
