use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Context;
use base64::prelude::*;
use serde::Deserialize;

use crate::util::WritableFiles;
use crate::util::protected_component;

const COMMIT_NAME: &str = "regslop";
const COMMIT_EMAIL: &str = "regslop@localhost";
const COMMIT_MESSAGE: &str = "Update regulatory documentation";
const DEFAULT_WRITABLE_EXTENSION: &str = "md";
const SYMLINK_MODE: &str = "120000";
/// a regular file, an executable one and a deleted one. not a symlink or a submodule
const PUSHABLE_MODES: &[&str] = &["100644", "100755", "000000"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Provider {
    Github,
    Gitlab,
}

impl Provider {
    fn auth_user(self) -> &'static str {
        match self {
            Provider::Github => "x-access-token",
            // works for personal, group and project access tokens and oauth tokens.
            // TODO: gitlab ci job tokens ($CI_JOB_TOKEN) need the user "gitlab-ci-token" instead
            Provider::Gitlab => "oauth2",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InRepository {
    pub(crate) repository_path: String,
    pub(crate) source_branch: Option<String>,
    /// directory name below in/, defaults to the last segment of repository_path. needed when two
    /// in_repos would otherwise end up in the same directory, e.g. team-a/backend and team-b/backend
    pub(crate) local_name: Option<String>,
}

impl InRepository {
    pub(crate) fn local_name(&self) -> &str {
        self.local_name
            .as_deref()
            .unwrap_or_else(|| default_local_name(&self.repository_path))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutRepository {
    pub(crate) repository_path: String,
    pub(crate) source_branch: Option<String>,
    /// branch the merge request targets, defaults to the branch that was cloned
    pub(crate) target_branch: Option<String>,
    /// files and directories the model may change, relative to the root of the repository.
    /// required for merge requests. without it everything except hidden files and CI, git and agent
    /// configuration
    pub(crate) writable_paths: Option<Vec<String>>,
    /// extensions of the files the model may change in the directories in `writable_paths`, defaults
    /// to md. a file listed in `writable_paths` can have any extension
    pub(crate) writable_extensions: Option<Vec<String>>,
}

impl OutRepository {
    /// `writable_paths` and `writable_extensions`, validated. the paths are relative to the root of
    /// the repository and have no trailing slashes. `None` without `writable_paths`
    fn writable_files(&self) -> anyhow::Result<Option<WritableFiles>> {
        let Some(paths) = &self.writable_paths else {
            anyhow::ensure!(
                self.writable_extensions.is_none(),
                "writable_extensions of out_repo has no effect without writable_paths"
            );
            return Ok(None);
        };
        anyhow::ensure!(
            !paths.is_empty(),
            "writable_paths of out_repo is empty, the model could not write anything"
        );
        let paths = paths
            .iter()
            .map(|path| parse_writable_path(path))
            .collect::<anyhow::Result<_>>()?;
        Ok(Some(WritableFiles {
            paths,
            extensions: Some(self.writable_extensions()?),
        }))
    }

    fn writable_extensions(&self) -> anyhow::Result<Vec<String>> {
        let Some(extensions) = &self.writable_extensions else {
            return Ok(vec![DEFAULT_WRITABLE_EXTENSION.to_string()]);
        };
        anyhow::ensure!(
            !extensions.is_empty(),
            "writable_extensions of out_repo is empty, leave it out to allow \
             {DEFAULT_WRITABLE_EXTENSION:?}"
        );
        for extension in extensions {
            anyhow::ensure!(
                !extension.is_empty() && extension.chars().all(|c| c.is_ascii_alphanumeric()),
                "invalid writable_extensions entry {extension:?}: expected only the letters and \
                 digits after the last dot of a file name, e.g. \"md\""
            );
        }
        Ok(extensions.clone())
    }
}

fn parse_writable_path(path: &str) -> anyhow::Result<PathBuf> {
    let parsed: PathBuf = Path::new(path).components().collect();
    let is_below_root = parsed
        .components()
        .all(|c| matches!(c, Component::Normal(name) if !name.eq_ignore_ascii_case(".git")));
    anyhow::ensure!(
        is_below_root && !path.trim().is_empty(),
        "invalid writable_paths entry {path:?}: expected a file or directory relative to the root \
         of out_repo, e.g. \"documents\""
    );
    if let Some(name) = protected_component(&parsed) {
        anyhow::bail!(
            "invalid writable_paths entry {path:?}: {name:?} is CI, git or agent configuration, which \
             the model can never change"
        );
    }
    Ok(parsed)
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct MergeRequestConfig {
    pub(crate) enabled: bool,
    /// every run that changes something pushes a new branch: this prefix plus a timestamp
    pub(crate) branch_prefix: String,
    pub(crate) draft: bool,
    pub(crate) title: String,
}

impl Default for MergeRequestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            branch_prefix: "regslop/update-".to_string(),
            draft: true,
            title: "Update regulatory documentation".to_string(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GitConfig {
    pub(crate) provider: Provider,
    pub(crate) base_url: String,
    #[serde(default)]
    pub(crate) token: String,
    pub(crate) in_repos: Vec<InRepository>,
    pub(crate) out_repo: OutRepository,
    #[serde(default)]
    pub(crate) merge_request: MergeRequestConfig,
}

impl GitConfig {
    /// checks what can be checked without the network, so a bad config fails before the sandbox
    /// is wiped and before anything is cloned
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        validate_repository_path(&self.out_repo.repository_path)?;
        self.out_repo.writable_files()?;
        // lowercase, so names that only differ in case also clash on case-insensitive filesystems
        let mut seen: Vec<(String, &str)> = Vec::new();
        for repo in &self.in_repos {
            validate_repository_path(&repo.repository_path)?;
            let local_name = repo.local_name();
            anyhow::ensure!(
                is_valid_path_segment(local_name) && !local_name.eq_ignore_ascii_case(".git"),
                "invalid local_name {local_name:?} of {:?}: expected a single directory name \
                 consisting of ascii letters, digits, '-', '_' and '.'",
                repo.repository_path
            );
            let key = local_name.to_ascii_lowercase();
            if let Some((_, other)) = seen.iter().find(|(seen_key, _)| *seen_key == key) {
                anyhow::bail!(
                    "in_repos {other:?} and {:?} would both be cloned into in/{local_name}, \
                     set a distinct local_name on one of them",
                    repo.repository_path
                );
            }
            seen.push((key, &repo.repository_path));
        }
        if self.merge_request.enabled {
            self.validate_merge_request()?;
        }
        Ok(())
    }

    fn validate_merge_request(&self) -> anyhow::Result<()> {
        let MergeRequestConfig {
            branch_prefix,
            title,
            ..
        } = &self.merge_request;
        anyhow::ensure!(
            is_valid_push_branch(&push_branch(branch_prefix, "20260101-000000")),
            "invalid merge_request branch_prefix {branch_prefix:?}: expected the start of a branch \
             name like regslop/update- consisting of ascii letters, digits, '-', '_', '.' and '/'"
        );
        anyhow::ensure!(!title.trim().is_empty(), "the merge_request title is empty");
        anyhow::ensure!(
            self.out_repo.writable_paths.is_some(),
            "merge requests need writable_paths in out_repo, e.g. writable_paths = [\"documents\"]. \
             the changes are pushed without review, so list only paths that CI doesn't run"
        );
        Ok(())
    }
}

fn push_branch(prefix: &str, timestamp: &str) -> String {
    format!("{prefix}{timestamp}")
}

/// stricter than git, which is fine for a branch that only regslop writes to
fn is_valid_push_branch(branch: &str) -> bool {
    !branch.starts_with('-')
        && branch.split('/').all(|segment| {
            is_valid_path_segment(segment)
                && !segment.starts_with('.')
                && !segment.ends_with('.')
                && !segment.ends_with(".lock")
                && !segment.contains("..")
        })
}

/// the directory name git itself would pick for the clone url
fn default_local_name(repository_path: &str) -> &str {
    repository_path
        .rsplit('/')
        .next()
        .unwrap_or(repository_path)
}

fn basic_auth_header(user: &str, git_token: &str) -> String {
    let basic_auth_value_in_base64 = BASE64_STANDARD.encode(format!("{user}:{git_token}"));
    format!("Authorization: Basic {basic_auth_value_in_base64}")
}

fn auth_envs(
    provider: Provider,
    base_url: &str,
    git_token: &str,
) -> anyhow::Result<Vec<(&'static str, String)>> {
    let url = parse_https_base_url(base_url)?;
    Ok(vec![
        ("GIT_CONFIG_COUNT", "2".to_string()),
        (
            "GIT_CONFIG_KEY_0",
            format!("http.{}/.extraHeader", url.origin().ascii_serialization()),
        ),
        (
            "GIT_CONFIG_VALUE_0",
            basic_auth_header(provider.auth_user(), git_token),
        ),
        ("GIT_CONFIG_KEY_1", "http.followRedirects".to_string()),
        ("GIT_CONFIG_VALUE_1", "false".to_string()),
    ])
}

fn parse_base_url(base_url: &str) -> anyhow::Result<reqwest::Url> {
    let mut base = base_url.to_string();
    if !base.ends_with('/') {
        base.push('/');
    }
    reqwest::Url::parse(&base).with_context(|| format!("invalid base_url {base_url:?}"))
}

/// for everything that sends the token
pub(crate) fn parse_https_base_url(base_url: &str) -> anyhow::Result<reqwest::Url> {
    let url = parse_base_url(base_url)?;
    anyhow::ensure!(
        url.scheme() == "https",
        "base_url {base_url:?} must use https, the token is never sent over {:?}",
        url.scheme()
    );
    Ok(url)
}

fn is_valid_path_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn validate_repository_path(repository_path: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        repository_path.split('/').all(is_valid_path_segment),
        "invalid repository_path {repository_path:?}: expected a path like group/sub/repo \
         consisting of ascii letters, digits, '-', '_' and '.'"
    );
    Ok(())
}

fn build_repo_url(base_url: &str, repository_path: &str) -> anyhow::Result<String> {
    validate_repository_path(repository_path)?;
    let base = parse_base_url(base_url)?;
    let repo_url = base.join(&format!("{repository_path}.git"))?;
    anyhow::ensure!(
        repo_url.origin() == base.origin() && repo_url.path().starts_with(base.path()),
        "repository url {repo_url} is not below base_url {base}"
    );
    Ok(repo_url.into())
}

fn build_clone_args(
    repo_url: String,
    source_branch: Option<&str>,
    local_name: Option<&str>,
) -> Vec<String> {
    let mut args = vec!["clone".to_string()];
    if let Some(branch) = source_branch {
        args.push(format!("--branch={branch}"));
    }
    args.push("--".to_string());
    args.push(repo_url);
    if let Some(local_name) = local_name {
        args.push(local_name.to_string());
    }
    args
}

/// returns stdout without trailing line breaks. other whitespace can be part of a file name
fn run_git<S: AsRef<str>>(
    working_dir: &Path,
    args: &[S],
    envs: Vec<(&str, String)>,
) -> anyhow::Result<String> {
    let stdout = run_git_bytes(working_dir, args, envs)?;
    Ok(String::from_utf8_lossy(&stdout)
        .trim_end_matches('\n')
        .to_string())
}

/// returns stdout unchanged, for file names that are used to open the file: they can be any bytes
fn run_git_bytes<S: AsRef<str>>(
    working_dir: &Path,
    args: &[S],
    envs: Vec<(&str, String)>,
) -> anyhow::Result<Vec<u8>> {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let output = Command::new("git")
        .current_dir(working_dir)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(envs)
        .args(&args)
        .output()
        .with_context(|| {
            format!(
                "running git {} in {}",
                args.join(" "),
                working_dir.display()
            )
        })?;

    if !output.status.success() {
        let err_str = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "git {} failed ({}): {}{}",
            args.join(" "),
            output.status,
            err_str.trim(),
            redirect_hint(&err_str)
        );
    }

    Ok(output.stdout)
}

/// redirects are not followed (http.followRedirects=false) so the token is never sent to another
/// url. that also means a moved or renamed repository fails with a bare http 3xx, so explain it
fn redirect_hint(git_stderr: &str) -> &'static str {
    // stable wording, because git runs with LC_ALL=C
    if git_stderr.contains("The requested URL returned error: 3") {
        "\nhint: the server answered with a redirect, which is not followed so that the token is \
         never sent elsewhere. the repository may have moved or been renamed, update \
         repository_path or base_url"
    } else {
        ""
    }
}

pub(crate) fn clone(
    config: &GitConfig,
    working_dir: impl AsRef<Path>,
    repository_path: &str,
    source_branch: Option<&str>,
    local_name: Option<&str>,
) -> anyhow::Result<()> {
    let repo_url = build_repo_url(&config.base_url, repository_path)?;
    let auth_env = auth_envs(config.provider, &config.base_url, &config.token)?;
    let clone_args = build_clone_args(repo_url, source_branch, local_name);
    run_git(working_dir.as_ref(), &clone_args, auth_env)?;
    Ok(())
}

/// What [`commit_and_push`] pushed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Pushed {
    pub(crate) branch: String,
    pub(crate) target_branch: String,
    pub(crate) changed_files: usize,
}

/// Checks that the clone of `out_repo` below `out_dir` has a branch the merge request can target
/// and that git accepts changes in `writable_paths` and doesn't see any there yet.
/// Meant to be called before the paid model run, whose results would otherwise be lost.
pub(crate) fn check_publish(config: &GitConfig, out_dir: &Path) -> anyhow::Result<()> {
    let out_repo = &config.out_repo;
    let repo_dir = clone_dir(out_repo, out_dir);
    // no credentials needed, this only looks at the local clone
    resolve_target_branch(&repo_dir, out_repo.target_branch.as_deref(), &[])?;
    if let Some(writable) = out_repo.writable_files()? {
        // git add only reads files whose timestamp may have changed since the clone, so it would miss
        // files that it converts if the clone took longer than a second. this rebuilds the index
        // without the timestamps, so it reads all of them
        run_git(&repo_dir, &["read-tree", "HEAD"], vec![])?;
        // fails if .gitignore of out_repo matches one of them, also if the file doesn't exist yet
        let changes = add(
            &repo_dir,
            &writable.paths,
            &["--dry-run", "--ignore-missing"],
            &[],
        )
        .context("git can't add changes in writable_paths of out_repo")?;
        // nothing has changed the clone yet, but git add converts files that don't match
        // .gitattributes. stage would take them for changes of the model
        if let Some(first) = changes.lines().next() {
            anyhow::bail!(
                "git already sees {} changed file(s) in writable_paths right after cloning \
                 out_repo, e.g. {}. usually their line endings don't match .gitattributes, to fix \
                 that run `git add --renormalize .` in out_repo and commit the result",
                changes.lines().count(),
                first.strip_prefix("add ").unwrap_or(first)
            );
        }
    }
    Ok(())
}

/// Fails if a symlink in the clone of `out_repo` below `out_dir` leads from a file the model must not
/// change to one it may change: with AGENTS.md -> documents/guide.md, changing the guide changes the
/// agent instructions. Meant to be called before the paid model run. The model can't create symlinks,
/// so there are no others later. Also fails if such a symlink leaves the repository, even through
/// another symlink: it may lead nowhere here, but to a writable file where CI checks the repository
/// out.
pub(crate) fn check_symlinks(
    config: &GitConfig,
    out_dir: &Path,
    writable: &WritableFiles,
) -> anyhow::Result<()> {
    check_symlinks_in(&clone_dir(&config.out_repo, out_dir), writable, &[])
}

fn check_symlinks_in(
    repo_dir: &Path,
    writable: &WritableFiles,
    envs: &[(&'static str, String)],
) -> anyhow::Result<()> {
    // one "<mode> <hash> <stage>\t<path>" per file
    let files = run_git_bytes(repo_dir, &["ls-files", "--stage", "-z"], envs.to_vec())?;
    let links = files
        .split(|byte| *byte == 0)
        .filter(|file| file.starts_with(SYMLINK_MODE.as_bytes()));
    for file in links {
        let tab = file.iter().position(|byte| *byte == b'\t');
        let tab = tab.context("git ls-files shows no file name")?;
        let name = Path::new(OsStr::from_bytes(&file[tab + 1..]));
        let link = repo_dir.join(name);
        let is_symlink = link
            .symlink_metadata()
            .with_context(|| format!("can't read the symlink {name:?} in out_repo"))?
            .is_symlink();
        // git then writes the target into a regular file, so the model could change where it leads
        anyhow::ensure!(
            is_symlink,
            "out_repo contains the symlink {name:?}, but git cloned it as a regular file. use a \
             file system that supports symlinks and don't set core.symlinks to false"
        );
        let leaves_repo = leaves_repo(repo_dir, &link)
            .with_context(|| format!("can't follow the symlink {name:?} in out_repo"))?;
        anyhow::ensure!(
            !leaves_repo || can_change(repo_dir, writable, &link, link.is_dir()),
            "the symlink {name:?} in out_repo is absolute or leaves the repository, maybe through \
             another symlink, so on another machine, e.g. in CI, it could lead to files the model may \
             change. use a relative symlink that stays in the repository or replace it with a regular \
             file or directory"
        );
        let Some(target) = resolve_symlink(&link) else {
            continue;
        };
        let is_dir = target.is_dir();
        let leads_to_writable = can_change(repo_dir, writable, &target, is_dir)
            || writable.paths.iter().any(|path| path.starts_with(&target));
        anyhow::ensure!(
            !leads_to_writable || can_change(repo_dir, writable, &link, is_dir),
            "the symlink {name:?} in out_repo leads to files the model may change, but the model \
             must not change {name:?} itself. replace the symlink with a regular file or directory, \
             or limit writable_paths to files it doesn't lead to. listing the symlink itself is not \
             possible"
        );
    }
    Ok(())
}

/// Whether the model may change the file `path`, or files in it if it `is_dir`
fn can_change(repo_dir: &Path, writable: &WritableFiles, path: &Path, is_dir: bool) -> bool {
    let is_protected = path
        .strip_prefix(repo_dir)
        .is_ok_and(|path| protected_component(path).is_some());
    let file = if is_dir {
        let extension = writable.extensions.iter().flatten().next();
        let extension = extension.map_or(DEFAULT_WRITABLE_EXTENSION, String::as_str);
        path.join(format!("x.{extension}"))
    } else {
        path.to_path_buf()
    };
    let is_new = file.symlink_metadata().is_err();
    !is_protected && writable.check(&file, repo_dir, is_new).is_ok()
}

/// Whether following `link`, which is in `repo_dir`, leads out of it at any step, even if it comes
/// back later. An absolute symlink always does. Goes through the path one component at a time, because
/// a directory in the middle can be a symlink too, and the files don't have to exist here.
fn leaves_repo(repo_dir: &Path, link: &Path) -> std::io::Result<bool> {
    let mut current = repo_dir.to_path_buf();
    let mut links = 0;
    // the components that are left, the next one is the last
    let relative = link.strip_prefix(repo_dir).unwrap_or(link);
    let mut pending: Vec<PathBuf> = reversed_components(relative);
    while let Some(component) = pending.pop() {
        match component.components().next() {
            Some(Component::Normal(name)) => current.push(name),
            Some(Component::ParentDir) if current != repo_dir => {
                current.pop();
                continue;
            }
            Some(Component::CurDir) | None => continue,
            // .. in the root of the repository, or an absolute path
            Some(_) => return Ok(true),
        }
        if current.is_symlink() {
            links += 1;
            // the limit of linux, a loop of symlinks never ends and leads nowhere
            if links > 40 {
                return Ok(false);
            }
            pending.extend(reversed_components(&current.read_link()?));
            current.pop();
        }
    }
    Ok(false)
}

fn reversed_components(path: &Path) -> Vec<PathBuf> {
    path.components()
        .rev()
        .map(|component| PathBuf::from(component.as_os_str()))
        .collect()
}

/// Where `link` leads, also if only the last component is missing, because the model could create
/// that file. `None` if it leads nowhere: the tools can't create directories.
fn resolve_symlink(link: &Path) -> Option<PathBuf> {
    let mut path = link.to_path_buf();
    // the limit of linux, a loop of symlinks never ends
    for _ in 0..40 {
        if let Ok(resolved) = path.canonicalize() {
            return Some(resolved);
        }
        if !path.is_symlink() {
            return Some(path);
        }
        let target = path.parent()?.join(path.read_link().ok()?);
        path = resolve_parent(&target).ok()?;
    }
    None
}

/// The directory of the clone of `out_repo` below `out_dir`
fn clone_dir(out_repo: &OutRepository, out_dir: &Path) -> PathBuf {
    out_dir.join(default_local_name(&out_repo.repository_path))
}

/// What the model may change in the clone of `out_repo` below `out_dir`, which has to be canonical,
/// with absolute paths. Fails if one of them doesn't exist, before the paid model run, unless it
/// looks like a file the model can create.
pub(crate) fn resolve_writable_paths(
    config: &GitConfig,
    out_dir: &Path,
) -> anyhow::Result<WritableFiles> {
    let out_repo = &config.out_repo;
    let repo_dir = clone_dir(out_repo, out_dir);
    let Some(WritableFiles { paths, extensions }) = out_repo.writable_files()? else {
        // not out_dir: git doesn't show files next to the clone, but a coding agent that is started
        // in the clone also loads instructions from the directories above it
        return Ok(WritableFiles {
            paths: vec![repo_dir],
            extensions: None,
        });
    };
    // the parsed paths have no trailing slash, but it says that the entry is a directory
    let entries = out_repo.writable_paths.iter().flatten();
    let paths = entries
        .zip(&paths)
        .map(|(entry, path)| {
            let expected = repo_dir.join(path);
            let resolved = if !entry.ends_with('/') && is_new_file(&expected) {
                // the parent has to exist, the tools don't create directories
                resolve_parent(&expected)
            } else {
                expected.canonicalize()
            }
            .with_context(|| {
                format!(
                    "can't find the writable_paths entry {entry:?} in out_repo. only a file with \
                     an extension, in a directory that exists, may be missing"
                )
            })?;
            // the tools compare resolved paths, so nothing below a symlink would be writable
            anyhow::ensure!(
                resolved == expected,
                "the writable_paths entry {path:?} is or contains a symlink, use the path it \
                 points to"
            );
            Ok(resolved)
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(WritableFiles { paths, extensions })
}

/// Whether nothing exists at `path` and its name has an extension, e.g. a report the first run
/// creates. A missing name without one is more likely a mistyped directory, and so is one with a
/// number as its extension, e.g. v1.0.
fn is_new_file(path: &Path) -> bool {
    // not Path::exists, that is also false for a dangling symlink
    let is_missing = path
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    let has_file_extension = path
        .extension()
        .is_some_and(|ext| !ext.to_string_lossy().bytes().all(|b| b.is_ascii_digit()));
    is_missing && has_file_extension
}

/// `path` with its parent directory resolved, for a file that doesn't exist yet
fn resolve_parent(path: &Path) -> std::io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    Ok(parent.canonicalize()?.join(name))
}

/// Commits what changed in the `writable_paths` of the clone of `out_repo` below `out_dir` and
/// pushes it to a new branch. `None` if nothing changed.
pub(crate) fn commit_and_push(
    config: &GitConfig,
    out_dir: &Path,
) -> anyhow::Result<Option<Pushed>> {
    let out_repo = &config.out_repo;
    let repo_url = build_repo_url(&config.base_url, &out_repo.repository_path)?;
    let auth_env = auth_envs(config.provider, &config.base_url, &config.token)?;
    let writable = out_repo
        .writable_files()?
        .context("writable_paths of out_repo is not set")?;
    commit_and_push_to(
        &clone_dir(out_repo, out_dir),
        &repo_url,
        &writable,
        out_repo.target_branch.as_deref(),
        &config.merge_request.branch_prefix,
        &auth_env,
    )
}

fn commit_and_push_to(
    repo_dir: &Path,
    repo_url: &str,
    writable: &WritableFiles,
    target_branch: Option<&str>,
    branch_prefix: &str,
    envs: &[(&'static str, String)],
) -> anyhow::Result<Option<Pushed>> {
    let changed_files = stage(repo_dir, writable, envs)?;
    if changed_files == 0 {
        return Ok(None);
    }

    let target_branch = resolve_target_branch(repo_dir, target_branch, envs)?;

    // hooks and signing can only come from the global git config of the machine regslop runs on,
    // they are not meant for these commits
    let mut commit_envs = envs.to_vec();
    commit_envs.extend(commit_identity_envs());
    run_git(
        repo_dir,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--no-gpg-sign",
            "--message",
            COMMIT_MESSAGE,
        ],
        commit_envs,
    )?;
    let branch = push_branch(branch_prefix, &commit_timestamp(repo_dir, envs)?);
    push_new_branch(repo_dir, repo_url, &branch, envs)?;

    Ok(Some(Pushed {
        branch,
        target_branch,
        changed_files,
    }))
}

/// Returns the output of git, with `--dry-run` that is one line per changed file, e.g. add 'a.md'.
fn add(
    repo_dir: &Path,
    writable_paths: &[PathBuf],
    options: &[&str],
    envs: &[(&'static str, String)],
) -> anyhow::Result<String> {
    let mut args = vec!["add", "--all"];
    args.extend(options);
    args.push("--");
    for path in writable_paths {
        args.push(path.to_str().context("writable path is not UTF-8")?);
    }
    let mut envs = envs.to_vec();
    // a * or a leading : in a path has no special meaning
    envs.push(("GIT_LITERAL_PATHSPECS", "1".to_string()));
    run_git(repo_dir, &args, envs)
}

/// Stages the changes in the writable paths and returns the number of changed files.
///
/// The model's tools can't change anything else, but the push is what makes a change dangerous, so
/// this doesn't rely on them and checks every file again.
fn stage(
    repo_dir: &Path,
    writable: &WritableFiles,
    envs: &[(&'static str, String)],
) -> anyhow::Result<usize> {
    // git add fails for a file the model could have created but didn't
    let existing: Vec<PathBuf> = writable
        .paths
        .iter()
        .filter(|path| repo_dir.join(path).symlink_metadata().is_ok())
        .cloned()
        .collect();
    // without any path, git add --all would stage the whole repository
    if !existing.is_empty() {
        add(repo_dir, &existing, &[], envs)?;
    }

    // --raw also shows the file mode. --no-renames, a rename would have two names. -z, so no name is
    // quoted: ":<old mode> <new mode> <old hash> <new hash> <status>", then the name
    let staged = run_git(
        repo_dir,
        &["diff", "--cached", "--raw", "--no-renames", "-z"],
        envs.to_vec(),
    )?;
    let mut fields = staged.split('\0').filter(|field| !field.is_empty());
    let mut changed_files = 0;
    while let Some(change) = fields.next() {
        let name = fields.next().context("git diff shows no file name")?;
        let change: Vec<&str> = change.split(' ').collect();
        let [_, mode, _, _, status] = change[..] else {
            anyhow::bail!("can't parse the change of {name:?} in the output of git diff");
        };
        let path = Path::new(name);
        anyhow::ensure!(
            PUSHABLE_MODES.contains(&mode),
            "refusing to push a change of {name:?}, it is not a regular file (mode {mode})"
        );
        anyhow::ensure!(
            protected_component(path).is_none(),
            "refusing to push a change of {name:?}, it is CI, git or agent configuration"
        );
        writable
            .check(path, Path::new(""), status == "A")
            .with_context(|| format!("refusing to push a change of {name:?}"))?;
        changed_files += 1;
    }
    Ok(changed_files)
}

/// commit time of HEAD in UTC, e.g. 20260131-235959
fn commit_timestamp(repo_dir: &Path, envs: &[(&'static str, String)]) -> anyhow::Result<String> {
    let mut envs = envs.to_vec();
    envs.push(("TZ", "UTC0".to_string()));
    run_git(
        repo_dir,
        &[
            "log",
            "-1",
            "--format=%cd",
            "--date=format-local:%Y%m%d-%H%M%S",
        ],
        envs,
    )
}

/// Pushes HEAD to `branch`, fails if `branch` already exists.
fn push_new_branch(
    repo_dir: &Path,
    repo_url: &str,
    branch: &str,
    envs: &[(&'static str, String)],
) -> anyhow::Result<()> {
    run_git(
        repo_dir,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "push",
            "--no-signed",
            // never overwrites anything, despite the name: the empty value after the colon means
            // that the branch must not exist. a plain push could still fast-forward an existing one
            &format!("--force-with-lease=refs/heads/{branch}:"),
            "--",
            repo_url,
            &format!("HEAD:refs/heads/{branch}"),
        ],
        envs.to_vec(),
    )?;
    Ok(())
}

fn resolve_target_branch(
    repo_dir: &Path,
    target_branch: Option<&str>,
    envs: &[(&'static str, String)],
) -> anyhow::Result<String> {
    // empty when a tag was cloned (detached HEAD)
    let cloned_branch = run_git(repo_dir, &["branch", "--show-current"], envs.to_vec())?;
    let target_branch = target_branch.unwrap_or(&cloned_branch);
    anyhow::ensure!(
        !target_branch.is_empty(),
        "no branch to open the merge request into: source_branch of out_repo is not a branch, set \
         target_branch"
    );
    run_git(
        repo_dir,
        &[
            "show-ref",
            "--verify",
            &format!("refs/remotes/origin/{target_branch}"),
        ],
        envs.to_vec(),
    )
    .with_context(|| format!("target branch {target_branch:?} does not exist in out_repo"))?;
    Ok(target_branch.to_string())
}

/// fixed, because a container or CI job usually has no git identity
fn commit_identity_envs() -> [(&'static str, String); 4] {
    [
        ("GIT_AUTHOR_NAME", COMMIT_NAME.to_string()),
        ("GIT_AUTHOR_EMAIL", COMMIT_EMAIL.to_string()),
        ("GIT_COMMITTER_NAME", COMMIT_NAME.to_string()),
        ("GIT_COMMITTER_EMAIL", COMMIT_EMAIL.to_string()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPO_URL: &str = "https://gitlab.example.com/group/repo.git";

    /// parses like `load_config` does, so the tests use the same toml parser as the binary
    fn from_toml<T: serde::de::DeserializeOwned>(toml: &str) -> anyhow::Result<T> {
        use figment::providers::Format;
        Ok(figment::Figment::from(figment::providers::Toml::string(toml)).extract()?)
    }

    /// keeps the developer's global and system git config (commit.gpgsign, http.extraHeader,
    /// url.*.insteadOf, http.proxy, ...) and proxy env vars for the local test servers out of the tests
    fn isolated_envs() -> Vec<(&'static str, String)> {
        vec![
            ("GIT_CONFIG_GLOBAL", "/dev/null".to_string()),
            ("GIT_CONFIG_NOSYSTEM", "1".to_string()),
            ("no_proxy", "127.0.0.1".to_string()),
            ("NO_PROXY", "127.0.0.1".to_string()),
        ]
    }

    /// `auth_envs` plus `isolated_envs`
    fn isolated_auth_envs(provider: Provider, base_url: &str) -> Vec<(&'static str, String)> {
        let mut envs =
            auth_envs(provider, base_url, "test").expect("https base_url to be accepted");
        envs.extend(isolated_envs());
        envs
    }

    fn git_ok(working_dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(working_dir)
            .envs(isolated_envs())
            .args(args)
            .output()
            .expect("to run git");
        assert!(output.status.success(), "git {args:?} failed: {output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// bare repo at `<dir>/source.git` with one commit on `main` and one on `develop`
    fn bare_repo_with_branches(dir: &Path) -> std::path::PathBuf {
        git_ok(dir, &["init", "--bare", "source.git"]);
        git_ok(dir, &["clone", "source.git", "seed"]);
        let seed = dir.join("seed");
        let commit = |msg: &str| {
            git_ok(
                &seed,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "--allow-empty",
                    "-m",
                    msg,
                ],
            )
        };
        commit("on main");
        git_ok(&seed, &["push", "origin", "HEAD:refs/heads/main"]);
        commit("on develop");
        git_ok(&seed, &["push", "origin", "HEAD:refs/heads/develop"]);
        git_ok(
            dir,
            &[
                "-C",
                "source.git",
                "symbolic-ref",
                "HEAD",
                "refs/heads/main",
            ],
        );
        dir.join("source.git")
    }

    #[test]
    fn provider_deserialize_ok_lowercase_only() {
        #[derive(Deserialize)]
        struct Wrapper {
            provider: Provider,
        }
        let parse = |value: &str| from_toml::<Wrapper>(&format!("provider = {value:?}"));

        assert_eq!(parse("github").expect("github").provider, Provider::Github);
        assert_eq!(parse("gitlab").expect("gitlab").provider, Provider::Gitlab);
        for invalid in ["GitHub", "Gitlab", "bitbucket", ""] {
            assert!(parse(invalid).is_err(), "{invalid:?} must be rejected");
        }
    }

    #[test]
    fn git_config_deserialize_ok() {
        let config: GitConfig = from_toml(
            r#"
            provider = "gitlab"
            base_url = "https://gitlab.example.com"
            in_repos = [
                { repository_path = "group/service" },
                { repository_path = "group/web", source_branch = "develop" },
            ]
            out_repo = { repository_path = "group/docs", source_branch = "main" }
            "#,
        )
        .expect("config to deserialize");

        assert_eq!(config.provider, Provider::Gitlab);
        assert_eq!(config.base_url, "https://gitlab.example.com");
        assert_eq!(config.token, "", "token defaults to empty");
        let in_repos: Vec<_> = config
            .in_repos
            .iter()
            .map(|r| (r.repository_path.as_str(), r.source_branch.as_deref()))
            .collect();
        assert_eq!(
            in_repos,
            [("group/service", None), ("group/web", Some("develop"))]
        );
        assert_eq!(config.out_repo.repository_path, "group/docs");
        assert_eq!(config.out_repo.source_branch.as_deref(), Some("main"));
    }

    #[test]
    fn git_config_deserialize_err_when_invalid() {
        let valid_out_repo = r#"out_repo = { repository_path = "group/docs" }"#;
        for (case, config) in [
            (
                "missing provider",
                format!("base_url = \"https://x\"\nin_repos = []\n{valid_out_repo}"),
            ),
            (
                "missing base_url",
                format!("provider = \"gitlab\"\nin_repos = []\n{valid_out_repo}"),
            ),
            (
                "unknown field in out_repo",
                "provider = \"gitlab\"\nbase_url = \"https://x\"\nin_repos = []\n\
                 out_repo = { repository_path = \"g/d\", target_branch_prefix = \"doc/\" }"
                    .to_string(),
            ),
            (
                "unknown field in in_repos",
                format!(
                    "provider = \"gitlab\"\nbase_url = \"https://x\"\n\
                     in_repos = [{{ repository_path = \"g/r\", branch = \"main\" }}]\n{valid_out_repo}"
                ),
            ),
            (
                "old string format for in_repos",
                format!(
                    "provider = \"gitlab\"\nbase_url = \"https://x\"\n\
                     in_repos = [\"https://x/g/r.git\"]\n{valid_out_repo}"
                ),
            ),
            (
                "local_name in out_repo",
                "provider = \"gitlab\"\nbase_url = \"https://x\"\nin_repos = []\n\
                 out_repo = { repository_path = \"g/d\", local_name = \"docs\" }"
                    .to_string(),
            ),
        ] {
            assert!(
                from_toml::<GitConfig>(&config).is_err(),
                "{case} must be rejected"
            );
        }
    }

    #[test]
    fn basic_auth_header_ok() {
        // expected values generated with: echo -n "<user>:test" | base64
        assert_eq!(
            basic_auth_header("x-access-token", "test"),
            "Authorization: Basic eC1hY2Nlc3MtdG9rZW46dGVzdA=="
        );
        assert_eq!(
            basic_auth_header("oauth2", "test"),
            "Authorization: Basic b2F1dGgyOnRlc3Q="
        );
    }

    #[test]
    fn auth_envs_ok_scoped_to_origin() {
        for (provider, base_url, expected_key, expected_user) in [
            (
                Provider::Github,
                "https://github.com",
                "http.https://github.com/.extraHeader",
                "x-access-token",
            ),
            (
                Provider::Gitlab,
                "https://gitlab.example.com/",
                "http.https://gitlab.example.com/.extraHeader",
                "oauth2",
            ),
            (
                Provider::Gitlab,
                "https://GitLab.example.com:8443/gitlab",
                "http.https://gitlab.example.com:8443/.extraHeader",
                "oauth2",
            ),
        ] {
            assert_eq!(
                auth_envs(provider, base_url, "test").expect("https base_url to be accepted"),
                [
                    ("GIT_CONFIG_COUNT", "2".to_string()),
                    ("GIT_CONFIG_KEY_0", expected_key.to_string()),
                    (
                        "GIT_CONFIG_VALUE_0",
                        basic_auth_header(expected_user, "test")
                    ),
                    ("GIT_CONFIG_KEY_1", "http.followRedirects".to_string()),
                    ("GIT_CONFIG_VALUE_1", "false".to_string()),
                ],
                "{base_url}"
            );
        }
    }

    #[test]
    fn auth_envs_err_when_not_https() {
        for base_url in [
            "http://gitlab.example.com",
            "ssh://git@gitlab.example.com",
            "file:///tmp/repos",
            "git@gitlab.example.com:group",
            "gitlab.example.com",
            "",
        ] {
            assert!(
                auth_envs(Provider::Gitlab, base_url, "test").is_err(),
                "{base_url:?} must be rejected"
            );
        }
    }

    #[test]
    fn auth_envs_header_is_applied_by_git_only_for_base_url_host() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let envs = isolated_auth_envs(Provider::Gitlab, "https://gitlab.example.com");
        // ask git itself which extraHeader it would send for a given url
        let header_for = |url: &str| {
            let output = Command::new("git")
                .current_dir(dir.path())
                .envs(envs.clone())
                .args(["config", "--get-urlmatch", "http.extraHeader", url])
                .output()
                .expect("to run git config");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };

        let expected = basic_auth_header("oauth2", "test");
        assert_eq!(header_for(REPO_URL), expected);
        assert_eq!(
            header_for("https://gitlab.example.com/other/sub/repo.git"),
            expected
        );
        for other in [
            "https://gitlab.example.com.evil.net/group/repo.git",
            "https://gitlab.example.com:8443/group/repo.git",
            "http://gitlab.example.com/group/repo.git",
            "https://github.com/group/repo.git",
        ] {
            assert_eq!(header_for(other), "", "no header for {other}");
        }
    }

    /// answers every connection with `response` and flags that it was contacted
    fn spawn_http_responder(
        response: impl Fn() -> String + Send + 'static,
    ) -> (
        std::net::SocketAddr,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("to bind a local port");
        let addr = listener.local_addr().expect("listener to have an address");
        let contacted = std::sync::Arc::new(AtomicBool::new(false));
        let flag = contacted.clone();
        // detached: the thread ends with the test process
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                flag.store(true, Ordering::SeqCst);
                let _ = stream.read(&mut [0; 8192]);
                let _ = stream.write_all(response().as_bytes());
            }
        });
        (addr, contacted)
    }

    #[test]
    fn run_git_with_auth_envs_does_not_follow_redirects() {
        let (other_host, other_host_contacted) = spawn_http_responder(|| {
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string()
        });
        let (redirector, _) = spawn_http_responder(move || {
            format!(
                "HTTP/1.1 301 Moved Permanently\r\n\
                 Location: http://{other_host}/repo.git/info/refs?service=git-upload-pack\r\n\
                 Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
        });
        let target = tempfile::tempdir().expect("to create a temp dir for the clone");
        let envs = isolated_auth_envs(Provider::Gitlab, "https://gitlab.example.com");
        let args = build_clone_args(format!("http://{redirector}/repo.git"), None, None);

        let err = run_git(target.path(), &args, envs).expect_err("redirect to be refused");

        assert!(err.to_string().contains("301"), "{err}");
        assert!(
            err.to_string()
                .contains("hint: the server answered with a redirect"),
            "{err}"
        );
        assert!(
            !other_host_contacted.load(std::sync::atomic::Ordering::SeqCst),
            "git must not follow the redirect to another host"
        );
    }

    #[test]
    fn redirect_hint_only_for_redirects() {
        for status in [301, 302, 307, 308] {
            let stderr = format!(
                "fatal: unable to access 'https://x/r.git/': The requested URL returned error: {status}"
            );
            assert!(
                redirect_hint(&stderr).contains("repository may have moved"),
                "{status}"
            );
        }
        for stderr in [
            "fatal: unable to access 'https://x/r.git/': The requested URL returned error: 404",
            "fatal: unable to access 'https://x/r.git/': The requested URL returned error: 403",
            "fatal: repository 'x' does not exist",
            "",
        ] {
            assert_eq!(redirect_hint(stderr), "", "{stderr:?}");
        }
    }

    #[test]
    fn build_repo_url_ok() {
        for (base_url, path, expected) in [
            ("https://gitlab.example.com", "group/repo", REPO_URL),
            ("https://gitlab.example.com/", "group/repo", REPO_URL),
            ("https://GitLab.example.com:443", "group/repo", REPO_URL),
            (
                "https://gitlab.example.com",
                "group/sub/my-repo_1.x",
                "https://gitlab.example.com/group/sub/my-repo_1.x.git",
            ),
            (
                "https://gitlab.example.com:8443",
                "group/repo",
                "https://gitlab.example.com:8443/group/repo.git",
            ),
            (
                "https://example.com/gitlab",
                "group/repo",
                "https://example.com/gitlab/group/repo.git",
            ),
        ] {
            assert_eq!(
                build_repo_url(base_url, path).expect("valid repo url"),
                expected,
                "{base_url} + {path}"
            );
        }
    }

    #[test]
    fn build_repo_url_err_when_path_is_invalid() {
        for path in [
            "",
            "/group/repo",
            "group/repo/",
            "group//repo",
            "//gitlab.example.com.evil.net/x",
            "https://gitlab.example.com.evil.net/x",
            "evil.net:443/x",
            "../other/repo",
            "group/../../repo",
            "./repo",
            "%2e%2e/repo",
            "group/repo?x",
            "group/repo#x",
            "user:pw@host/repo",
            "group/re po",
            "group\\repo",
        ] {
            assert!(
                build_repo_url("https://example.com/gitlab", path).is_err(),
                "{path:?} must be rejected"
            );
        }
    }

    #[test]
    fn build_repo_url_err_when_base_url_is_invalid() {
        assert!(build_repo_url("not a url", "group/repo").is_err());
    }

    #[test]
    fn build_clone_args_ok() {
        for (branch, expected) in [
            (None, vec!["clone", "--", REPO_URL]),
            (
                Some("develop"),
                vec!["clone", "--branch=develop", "--", REPO_URL],
            ),
            // an option-like branch stays inside the single `--branch=` argument
            (
                Some("--upload-pack=touch /tmp/pwned"),
                vec![
                    "clone",
                    "--branch=--upload-pack=touch /tmp/pwned",
                    "--",
                    REPO_URL,
                ],
            ),
        ] {
            assert_eq!(
                build_clone_args(REPO_URL.to_string(), branch, None),
                expected,
                "{branch:?}"
            );
        }
    }

    #[test]
    fn run_git_ok_clones_branch() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        let source = source.to_str().expect("temp path to be valid UTF-8");

        for (branch, expected_branch) in [(None, "main"), (Some("develop"), "develop")] {
            let target = tempfile::tempdir().expect("to create a temp dir for the clone");
            let args = build_clone_args(source.to_string(), branch, None);

            run_git(target.path(), &args, isolated_envs()).expect("clone to succeed");

            let clone_dir = target.path().join("source");
            assert_eq!(
                git_ok(&clone_dir, &["branch", "--show-current"]),
                expected_branch
            );
        }
    }

    #[test]
    fn run_git_err_contains_git_stderr() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        let source = source.to_str().expect("temp path to be valid UTF-8");

        for (args, expected_in_err) in [
            (
                build_clone_args(format!("{source}-missing"), None, None),
                "does not exist",
            ),
            (
                build_clone_args(source.to_string(), Some("no-such-branch"), None),
                "Remote branch no-such-branch not found",
            ),
        ] {
            let target = tempfile::tempdir().expect("to create a temp dir for the clone");
            let err = run_git(target.path(), &args, isolated_envs()).expect_err("clone to fail");
            assert!(
                err.to_string().contains(expected_in_err),
                "{expected_in_err:?} not in {err}"
            );
        }
    }

    #[test]
    fn clone_err_before_running_git_when_config_is_invalid() {
        let target = tempfile::tempdir().expect("to create a temp dir for the clone");
        for (base_url, path) in [
            ("http://gitlab.example.com", "group/repo"),
            ("https://gitlab.example.com", "//evil.net/group/repo"),
        ] {
            let config = GitConfig {
                provider: Provider::Gitlab,
                base_url: base_url.to_string(),
                token: "test".to_string(),
                in_repos: Vec::new(),
                out_repo: OutRepository {
                    repository_path: path.to_string(),
                    source_branch: None,
                    target_branch: None,
                    writable_paths: None,
                    writable_extensions: None,
                },
                merge_request: MergeRequestConfig::default(),
            };
            let result = clone(&config, target.path(), path, None, None);
            assert!(result.is_err(), "{base_url} + {path} must be rejected");
        }
        assert_eq!(
            std::fs::read_dir(target.path())
                .expect("to read target")
                .count(),
            0,
            "nothing must be cloned"
        );
    }

    fn config_with_in_repos(in_repos: &str) -> anyhow::Result<GitConfig> {
        from_toml(&format!(
            "provider = \"gitlab\"\nbase_url = \"https://gitlab.example.com\"\n\
             in_repos = {in_repos}\nout_repo = {{ repository_path = \"group/docs\" }}"
        ))
    }

    #[test]
    fn in_repository_local_name_ok() {
        let config = config_with_in_repos(
            r#"[
                { repository_path = "repo" },
                { repository_path = "group/sub/my-repo_1.x" },
                { repository_path = "team-a/backend", local_name = "backend-a" },
            ]"#,
        )
        .expect("config to deserialize");

        let local_names: Vec<_> = config.in_repos.iter().map(|r| r.local_name()).collect();
        assert_eq!(local_names, ["repo", "my-repo_1.x", "backend-a"]);
    }

    #[test]
    fn git_config_validate_ok() {
        for in_repos in [
            "[]",
            r#"[{ repository_path = "group/service" }, { repository_path = "group/web" }]"#,
            // same last segment, told apart by local_name
            r#"[{ repository_path = "team-a/backend" },
                { repository_path = "team-b/backend", local_name = "backend-b" }]"#,
            // same repository twice, on different branches
            r#"[{ repository_path = "group/repo", source_branch = "main" },
                { repository_path = "group/repo", source_branch = "release", local_name = "repo-release" }]"#,
        ] {
            let config = config_with_in_repos(in_repos).expect("config to deserialize");
            config
                .validate()
                .unwrap_or_else(|e| panic!("{in_repos} to be valid: {e:#}"));
        }
    }

    #[test]
    fn git_config_validate_err_when_local_names_clash() {
        for (in_repos, expected_in_err) in [
            (
                r#"[{ repository_path = "team-a/backend" }, { repository_path = "team-b/backend" }]"#,
                "\"team-a/backend\" and \"team-b/backend\" would both be cloned into in/backend",
            ),
            (
                r#"[{ repository_path = "group/repo", source_branch = "main" },
                    { repository_path = "group/repo", source_branch = "release" }]"#,
                "would both be cloned into in/repo",
            ),
            (
                r#"[{ repository_path = "group/web" },
                    { repository_path = "group/service", local_name = "web" }]"#,
                "would both be cloned into in/web",
            ),
            (
                r#"[{ repository_path = "group/backend" }, { repository_path = "other/Backend" }]"#,
                "would both be cloned into in/Backend",
            ),
        ] {
            let config = config_with_in_repos(in_repos).expect("config to deserialize");
            let err = config.validate().expect_err("clash to be rejected");
            assert!(
                err.to_string().contains(expected_in_err),
                "{expected_in_err:?} not in {err}"
            );
        }
    }

    #[test]
    fn git_config_validate_err_when_invalid_path_or_local_name() {
        for in_repos in [
            r#"[{ repository_path = "group/repo/" }]"#,
            r#"[{ repository_path = "../repo" }]"#,
            r#"[{ repository_path = "group/repo", local_name = "" }]"#,
            r#"[{ repository_path = "group/repo", local_name = "." }]"#,
            r#"[{ repository_path = "group/repo", local_name = ".." }]"#,
            r#"[{ repository_path = "group/repo", local_name = "a/b" }]"#,
            r#"[{ repository_path = "group/repo", local_name = "../escape" }]"#,
            r#"[{ repository_path = "group/repo", local_name = "/abs" }]"#,
            r#"[{ repository_path = "group/repo", local_name = "re po" }]"#,
            r#"[{ repository_path = "group/repo", local_name = ".git" }]"#,
            r#"[{ repository_path = "group/repo", local_name = ".GIT" }]"#,
            r#"[{ repository_path = "group/.git" }]"#,
        ] {
            let config = config_with_in_repos(in_repos).expect("config to deserialize");
            assert!(config.validate().is_err(), "{in_repos} must be rejected");
        }
    }

    #[test]
    fn git_config_validate_err_when_out_repo_path_is_invalid() {
        let mut config = config_with_in_repos("[]").expect("config to deserialize");
        config.out_repo.repository_path = "//evil.net/docs".to_string();
        assert!(config.validate().is_err());
    }

    #[test]
    fn build_clone_args_ok_with_local_name() {
        assert_eq!(
            build_clone_args(REPO_URL.to_string(), Some("main"), Some("backend-a")),
            ["clone", "--branch=main", "--", REPO_URL, "backend-a"]
        );
    }

    #[test]
    fn run_git_ok_clones_same_repo_into_different_local_names() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        let source = source.to_str().expect("temp path to be valid UTF-8");
        let target = tempfile::tempdir().expect("to create a temp dir for the clones");

        for (branch, local_name) in [("main", "repo-main"), ("develop", "repo-develop")] {
            let args = build_clone_args(source.to_string(), Some(branch), Some(local_name));
            run_git(target.path(), &args, isolated_envs()).expect("clone to succeed");
        }

        for (branch, local_name) in [("main", "repo-main"), ("develop", "repo-develop")] {
            assert_eq!(
                git_ok(
                    &target.path().join(local_name),
                    &["branch", "--show-current"]
                ),
                branch
            );
        }
    }

    fn config_with_merge_request(out_repo: &str, merge_request: &str) -> anyhow::Result<GitConfig> {
        from_toml(&format!(
            "provider = \"gitlab\"\nbase_url = \"https://gitlab.example.com\"\nin_repos = []\n\
             [out_repo]\nrepository_path = \"group/docs\"\n{out_repo}\n{merge_request}"
        ))
    }

    #[test]
    fn merge_request_config_ok_defaults() {
        for toml in ["", "[merge_request]"] {
            let config = config_with_merge_request("", toml).expect("config to deserialize");
            assert!(!config.merge_request.enabled, "must be opt-in");
            assert_eq!(config.merge_request.branch_prefix, "regslop/update-");
            assert!(config.merge_request.draft);
            assert_eq!(
                config.merge_request.title,
                "Update regulatory documentation"
            );
        }
    }

    #[test]
    fn merge_request_config_err_when_field_is_unknown() {
        assert!(config_with_merge_request("", "[merge_request]\nfoo = 1").is_err());
    }

    #[test]
    fn merge_request_validate_ok() {
        for (out_repo, merge_request) in [
            ("writable_paths = [\"documents\"]", "enabled = true"),
            (
                "source_branch = \"main\"\ntarget_branch = \"develop\"\n\
                 writable_paths = [\"documents/\", \"docs/Prüfung 1/REPORT.md\"]",
                "enabled = true\nbranch_prefix = \"docs/test-concept_1.x/\"",
            ),
            // not checked while disabled
            ("", "branch_prefix = \"a b\""),
        ] {
            config_with_merge_request(out_repo, &format!("[merge_request]\n{merge_request}"))
                .expect("config to deserialize")
                .validate()
                .unwrap_or_else(|e| panic!("{merge_request} to be valid: {e:#}"));
        }
    }

    #[test]
    fn merge_request_validate_err_when_branch_prefix_or_title_is_invalid() {
        for merge_request in [
            "branch_prefix = \"-x\"",
            "branch_prefix = \"a//b\"",
            "branch_prefix = \"/a\"",
            "branch_prefix = \"a..b\"",
            "branch_prefix = \"a/.b\"",
            "branch_prefix = \"a./b\"",
            "branch_prefix = \"a.lock/\"",
            "branch_prefix = \"a b\"",
            "branch_prefix = \"a:refs/heads/main\"",
            "title = \" \"",
        ] {
            let toml = format!("[merge_request]\nenabled = true\n{merge_request}");
            let config = config_with_merge_request("writable_paths = [\"documents\"]", &toml)
                .expect("config to deserialize");
            assert!(
                config.validate().is_err(),
                "{merge_request} must be rejected"
            );
        }
    }

    #[test]
    fn merge_request_validate_err_without_writable_paths() {
        let config = config_with_merge_request("", "[merge_request]\nenabled = true")
            .expect("config to deserialize");

        let err = config
            .validate()
            .expect_err("writable_paths to be required");

        assert!(err.to_string().contains("need writable_paths"), "{err}");
    }

    #[test]
    fn writable_paths_validate_err_when_invalid() {
        for paths in [
            "[]",
            "[\"\"]",
            "[\" \"]",
            "[\".\"]",
            "[\"/documents\"]",
            "[\"../other\"]",
            "[\"documents/../ci\"]",
            "[\"documents\", \".git\"]",
            "[\"documents/.GIT/hooks\"]",
            "[\".github\"]",
            "[\".gitlab-ci.yml\"]",
            "[\"AGENTS.md\"]",
        ] {
            // also without merge requests
            let config = config_with_merge_request(&format!("writable_paths = {paths}"), "")
                .expect("config to deserialize");
            assert!(config.validate().is_err(), "{paths} must be rejected");
        }
    }

    #[test]
    fn resolve_writable_paths_ok_and_err() {
        let tmp = tempfile::tempdir().expect("to create a temp dir");
        let out_dir = tmp.path().canonicalize().expect("canonical temp dir");
        let repo = out_dir.join("docs");
        std::fs::create_dir_all(repo.join("documents/concept")).expect("to create the dirs");
        std::fs::create_dir(repo.join("ci")).expect("to create ci");
        write(&repo, "REPORT.md", "");
        std::os::unix::fs::symlink("ci", repo.join("link")).expect("to create the symlink");
        let resolve = |out_repo: &str| {
            let config = config_with_merge_request(out_repo, "").expect("config to deserialize");
            resolve_writable_paths(&config, &out_dir).map(|writable| writable.paths)
        };

        // only the clone, not the directory around it
        assert_eq!(resolve("").expect("default"), [repo.as_path()]);
        assert_eq!(
            resolve("writable_paths = [\"documents/concept/\", \"REPORT.md\"]").expect("valid"),
            [repo.join("documents/concept"), repo.join("REPORT.md")]
        );
        // a file may be created by the run
        assert_eq!(
            resolve("writable_paths = [\"NEW.md\", \"documents/NEW.md\"]").expect("new files"),
            [repo.join("NEW.md"), repo.join("documents/NEW.md")]
        );
        std::os::unix::fs::symlink("nowhere", repo.join("dangling.md")).expect("to create it");
        for (path, expected) in [
            ("missing", "can't find"),
            ("missing/NEW.md", "can't find"),
            // directories, not files the run can create
            ("documents/v1.1", "can't find"),
            ("documents/v1.1/", "can't find"),
            ("documents/node.js/", "can't find"),
            ("dangling.md", "can't find"),
            ("link", "symlink"),
            ("link/NEW.md", "symlink"),
        ] {
            let err = resolve(&format!("writable_paths = [\"{path}\"]")).expect_err(path);
            assert!(format!("{err:#}").contains(expected), "{err:#}");
        }
    }

    #[test]
    fn writable_extensions_ok_and_err() {
        let writable = |toml: &str| {
            let config = config_with_merge_request(toml, "").expect("config to deserialize");
            config.validate()?;
            config.out_repo.writable_files()
        };
        let extensions = |toml: &str| {
            let toml = format!("writable_paths = [\"documents\"]\n{toml}");
            Ok::<_, anyhow::Error>(writable(&toml)?.expect("writable_paths is set").extensions)
        };

        // without writable_paths nothing is limited
        assert_eq!(writable("").expect("valid"), None);
        assert_eq!(extensions("").expect("default"), Some(vec!["md".into()]));
        assert_eq!(
            extensions("writable_extensions = [\"md\", \"yml\"]").expect("valid"),
            Some(vec!["md".into(), "yml".into()])
        );
        for invalid in ["[]", "[\"\"]", "[\".md\"]", "[\"*\"]", "[\"tar.gz\"]"] {
            let toml = format!("writable_extensions = {invalid}");
            assert!(extensions(&toml).is_err(), "{invalid} must be rejected");
        }
        let err = writable("writable_extensions = [\"md\"]").expect_err("no writable_paths");
        assert!(err.to_string().contains("no effect"), "{err}");
    }

    const BRANCH_PREFIX: &str = "regslop/update-";

    fn writable_md(paths: &[&str]) -> WritableFiles {
        WritableFiles {
            paths: paths.iter().map(PathBuf::from).collect(),
            extensions: Some(vec!["md".to_string()]),
        }
    }

    /// like `writable_md`, but with absolute paths, as the tools use them
    fn writable_in(repo: &Path, paths: &[&str]) -> WritableFiles {
        WritableFiles {
            paths: paths.iter().map(|path| repo.join(path)).collect(),
            ..writable_md(&[])
        }
    }

    fn commit_all(repo: &Path) {
        git_ok(repo, &["add", "--all"]);
        let mut envs = isolated_envs();
        envs.extend(commit_identity_envs());
        run_git(repo, &["commit", "--message", "x"], envs).expect("commit to succeed");
    }

    /// clones `source` like a run does, returns the path of the clone
    fn clone_for_push(source: &Path, dir: &Path, branch: &str) -> std::path::PathBuf {
        let source = source.to_str().expect("temp path to be valid UTF-8");
        let args = build_clone_args(source.to_string(), Some(branch), Some("clone"));
        run_git(dir, &args, isolated_envs()).expect("clone to succeed");
        dir.join("clone")
    }

    fn push(
        source: &Path,
        clone: &Path,
        writable_paths: &[&str],
        target_branch: Option<&str>,
    ) -> anyhow::Result<Option<Pushed>> {
        let source = source.to_str().expect("temp path to be valid UTF-8");
        commit_and_push_to(
            clone,
            source,
            &writable_md(writable_paths),
            target_branch,
            BRANCH_PREFIX,
            &isolated_envs(),
        )
    }

    fn write(dir: &Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).expect("to write the file");
    }

    #[test]
    fn commit_and_push_ok_with_new_edited_and_deleted_files() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        let seed = dir.path().join("seed");
        std::fs::create_dir(seed.join("documents")).expect("to create documents");
        write(&seed, "documents/edited.md", "old");
        write(&seed, "documents/deleted.md", "old");
        git_ok(&seed, &["add", "--all"]);
        git_ok(
            &seed,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-m",
                "docs",
            ],
        );
        git_ok(&seed, &["push", "origin", "HEAD:refs/heads/main"]);
        let main_before = git_ok(&source, &["rev-parse", "main"]);
        let clone = clone_for_push(&source, dir.path(), "main");
        write(&clone, "documents/new.md", "new");
        write(&clone, "documents/edited.md", "new");
        std::fs::remove_file(clone.join("documents/deleted.md")).expect("to delete the file");
        // the tools refuse to write these, but they must not be pushed in any case
        write(&clone, "Makefile", "pwned");
        write(&clone, ".gitlab-ci.yml", "pwned");

        let pushed = push(&source, &clone, &["documents"], None)
            .expect("push to succeed")
            .expect("changes to be pushed");

        assert_eq!(pushed.target_branch, "main");
        assert_eq!(pushed.changed_files, 3);
        let branch = pushed.branch.as_str();
        let timestamp = branch.strip_prefix(BRANCH_PREFIX).expect("the prefix");
        let shape = timestamp.replace(|c: char| c.is_ascii_digit(), "0");
        assert_eq!(shape, "00000000-000000", "{branch}");
        assert_eq!(
            git_ok(&source, &["diff", "--name-status", "main", branch]),
            "D\tdocuments/deleted.md\nM\tdocuments/edited.md\nA\tdocuments/new.md"
        );
        assert_eq!(
            git_ok(&source, &["log", "-1", "--format=%an %ae %cn", branch]),
            "regslop regslop@localhost regslop"
        );
        assert_eq!(git_ok(&source, &["rev-parse", "main"]), main_before);
    }

    #[test]
    fn commit_and_push_ok_none_without_changes() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        let clone = clone_for_push(&source, dir.path(), "main");

        std::fs::create_dir(clone.join("documents")).expect("to create documents");
        // not in a writable path, so it doesn't count
        write(&clone, "Makefile", "pwned");
        let refs_before = git_ok(&source, &["show-ref"]);

        let pushed = push(&source, &clone, &["documents"], None).expect("no error");

        assert_eq!(pushed, None);
        assert_eq!(git_ok(&source, &["show-ref"]), refs_before);
    }

    #[test]
    fn commit_and_push_err_for_protected_files_in_a_writable_path() {
        for name in ["x.gitlab-ci.yml", ".gitignore", "CODEOWNERS", "CLAUDE.md"] {
            let dir = tempfile::tempdir().expect("to create a temp dir");
            let source = bare_repo_with_branches(dir.path());
            let clone = clone_for_push(&source, dir.path(), "main");
            std::fs::create_dir(clone.join("documents")).expect("to create documents");
            write(&clone, "documents/ok.md", "new");
            write(&clone, &format!("documents/{name}"), "pwned");
            let refs_before = git_ok(&source, &["show-ref"]);

            let err = push(&source, &clone, &["documents"], None).expect_err(name);

            assert!(err.to_string().contains("refusing to push"), "{err}");
            assert_eq!(git_ok(&source, &["show-ref"]), refs_before, "{name}");
        }
    }

    #[test]
    fn check_publish_err_when_writable_path_is_ignored() {
        let out_dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(out_dir.path());
        let source = source.to_str().expect("temp path to be valid UTF-8");
        git_ok(out_dir.path(), &["clone", source, "docs"]);
        let clone = out_dir.path().join("docs");
        std::fs::create_dir(clone.join("documents")).expect("to create documents");
        write(&clone, "documents/a.md", "tracked");
        commit_all(&clone);
        let config = config_with_merge_request("writable_paths = [\"documents\"]", "")
            .expect("config to deserialize");
        check_publish(&config, out_dir.path()).expect("not ignored yet");

        write(&clone, ".gitignore", "documents/");

        let err = check_publish(&config, out_dir.path()).expect_err("ignored path to be refused");
        assert!(format!("{err:#}").contains("ignored"), "{err:#}");
    }

    #[test]
    fn check_publish_err_when_line_endings_do_not_match_gitattributes() {
        let out_dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(out_dir.path());
        let source = source.to_str().expect("temp path to be valid UTF-8");
        git_ok(out_dir.path(), &["clone", source, "docs"]);
        let clone = out_dir.path().join("docs");
        std::fs::create_dir(clone.join("documents")).expect("to create documents");
        write(&clone, "documents/metadata.yml", "a: 1\r\n");
        commit_all(&clone);
        let config = config_with_merge_request("writable_paths = [\"documents\"]", "")
            .expect("config to deserialize");
        check_publish(&config, out_dir.path()).expect("CRLF alone to be ok");

        write(&clone, ".gitattributes", "*.yml text");
        // like after a slow clone: the index is newer than the file, so git trusts the timestamp
        std::fs::File::options()
            .write(true)
            .open(clone.join(".git/index"))
            .expect("to open the index")
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
            .expect("to set the time of the index");

        let err = check_publish(&config, out_dir.path()).expect_err("change to be refused");
        assert!(
            err.to_string()
                .contains("1 changed file(s) in writable_paths right after cloning out_repo, e.g. 'documents/metadata.yml'"),
            "{err:#}"
        );
    }

    #[test]
    fn check_publish_ok_when_file_is_missing_and_err_when_it_is_ignored() {
        let out_dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(out_dir.path());
        let source = source.to_str().expect("temp path to be valid UTF-8");
        git_ok(out_dir.path(), &["clone", source, "docs"]);
        let config = config_with_merge_request("writable_paths = [\"REPORT.md\"]", "")
            .expect("config to deserialize");
        check_publish(&config, out_dir.path()).expect("missing file to be ok");

        write(&out_dir.path().join("docs"), ".gitignore", "REPORT.md");

        let err = check_publish(&config, out_dir.path()).expect_err("ignored file to be refused");
        assert!(format!("{err:#}").contains("ignored"), "{err:#}");
    }

    #[test]
    fn stage_ok_with_and_without_the_new_file() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        git_ok(dir.path(), &["init"]);
        std::fs::create_dir(dir.path().join("documents")).expect("to create documents");
        write(dir.path(), "documents/a.md", "new");
        // must not be staged, not even if none of the writable paths exist
        write(dir.path(), "Makefile", "pwned");
        let stage = |paths: &[&str]| {
            stage(dir.path(), &writable_md(paths), &isolated_envs()).expect("to stage")
        };

        assert_eq!(stage(&["REPORT.md"]), 0);
        assert_eq!(stage(&["documents", "REPORT.md"]), 1);
        write(dir.path(), "REPORT.md", "new");
        assert_eq!(stage(&["documents", "REPORT.md"]), 2);
    }

    #[test]
    fn stage_err_for_changes_staged_outside_of_writable_paths() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        git_ok(dir.path(), &["init"]);
        std::fs::create_dir(dir.path().join("documents")).expect("to create documents");
        write(dir.path(), "documents/ok.md", "new");
        write(dir.path(), "build ä.sh", "pwned");
        git_ok(dir.path(), &["add", "build ä.sh"]);

        let err = stage(dir.path(), &writable_md(&["documents"]), &isolated_envs())
            .expect_err("staged file to be refused");

        assert!(err.to_string().contains("build ä.sh"), "{err}");
    }

    #[test]
    fn stage_err_when_only_a_leading_space_differs_from_a_writable_path() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        git_ok(dir.path(), &["init"]);
        std::fs::create_dir(dir.path().join(" documents")).expect("to create the dir");
        write(dir.path(), " documents/a.md", "pwned");
        git_ok(dir.path(), &["add", "--all"]);

        let err = stage(dir.path(), &writable_md(&["documents"]), &isolated_envs())
            .expect_err("staged file to be refused");

        assert!(err.to_string().contains("\" documents/a.md\""), "{err}");
    }

    #[test]
    fn stage_only_allowed_types_and_names() {
        for (name, is_ok) in [
            ("a.md", true),
            // listed in writable_paths
            ("metadata.yml", true),
            ("mkdocs.yml", false),
            (".latexmkrc", false),
            ("--lua-filter=evil.md", false),
        ] {
            let dir = tempfile::tempdir().expect("to create a temp dir");
            git_ok(dir.path(), &["init"]);
            std::fs::create_dir(dir.path().join("documents")).expect("to create documents");
            write(dir.path(), &format!("documents/{name}"), "new");
            let writable = writable_md(&["documents", "documents/metadata.yml"]);

            let result = stage(dir.path(), &writable, &isolated_envs());

            assert_eq!(result.is_ok(), is_ok, "{name}: {result:?}");
        }
    }

    #[test]
    fn stage_err_for_symlinks_and_submodules() {
        for mode in ["120000", "160000"] {
            let dir = tempfile::tempdir().expect("to create a temp dir");
            git_ok(dir.path(), &["init"]);
            write(dir.path(), "target", "/proc/self/environ");
            let hash = git_ok(dir.path(), &["hash-object", "-w", "target"]);
            let entry = format!("{mode},{hash},documents/a.md");
            git_ok(
                dir.path(),
                &["update-index", "--add", "--cacheinfo", &entry],
            );

            // documents doesn't exist, so stage only sees what is in the index
            let err = stage(dir.path(), &writable_md(&["documents"]), &isolated_envs())
                .expect_err("a file that is not regular to be refused");

            assert!(err.to_string().contains("not a regular file"), "{err}");
        }
    }

    #[test]
    fn stage_ok_with_spaces_only_in_existing_names() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        git_ok(dir.path(), &["init"]);
        std::fs::create_dir(dir.path().join("documents")).expect("to create documents");
        write(dir.path(), "documents/a b.md", "old");
        let stage = || stage(dir.path(), &writable_md(&["documents"]), &isolated_envs());

        let err = stage().expect_err("a new name with a space to be refused");
        assert!(format!("{err:#}").contains("spaces"), "{err:#}");

        let mut envs = isolated_envs();
        envs.extend(commit_identity_envs());
        run_git(dir.path(), &["commit", "--message", "x"], envs).expect("commit to succeed");
        write(dir.path(), "documents/a b.md", "new contents");
        assert_eq!(stage().expect("an existing name to be ok"), 1);
    }

    /// a repo with the directories documents/sub, ci and .claude and one tracked symlink
    fn repo_with_symlink(link: &str, target: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let repo = dir.path().canonicalize().expect("canonical temp dir");
        git_ok(&repo, &["init"]);
        for name in ["documents/sub", "documents/.hidden", "ci", ".claude"] {
            std::fs::create_dir_all(repo.join(name)).expect("to create the dir");
        }
        for name in ["documents/a.md", "documents/conf.py", "documents/CLAUDE.md"] {
            write(&repo, name, "original");
        }
        write(&repo, "ci/build.sh", "original");
        std::os::unix::fs::symlink(target, repo.join(link)).expect("to create the symlink");
        git_ok(&repo, &["add", "--all"]);
        (dir, repo)
    }

    #[test]
    fn check_symlinks_err_when_one_leads_to_writable_files() {
        for (link, target) in [
            ("AGENTS.md", "documents/a.md"),
            ("Makefile", "documents/a.md"),
            ("documents/AGENTS.md", "a.md"),
            ("documents/build.py", "a.md"),
            ("documents/.hidden/rules.md", "../a.md"),
            // the model could create it
            ("AGENTS.md", "documents/new.md"),
            // directories, also one above the writable path
            (".claude/commands", "../documents/sub"),
            ("ci/docs", "../documents"),
            ("ci/root", ".."),
        ] {
            let (_dir, repo) = repo_with_symlink(link, target);
            let writable = writable_in(&repo, &["documents"]);

            let err = check_symlinks_in(&repo, &writable, &isolated_envs()).expect_err(link);

            assert!(err.to_string().contains(link), "{link}: {err}");
            assert!(err.to_string().contains("limit writable_paths"), "{err}");
        }
    }

    #[test]
    fn check_symlinks_ok_when_none_leads_to_other_files_than_its_own() {
        for (link, target) in [
            // nothing the model may change
            ("AGENTS.md", "ci/build.sh"),
            ("AGENTS.md", "documents/conf.py"),
            ("AGENTS.md", "documents/CLAUDE.md"),
            ("AGENTS.md", "documents/new.py"),
            ("AGENTS.md", "documents/.hidden/new.md"),
            ("ci/hidden", "../documents/.hidden"),
            ("AGENTS.md", "documents/missing/new.md"),
            ("AGENTS.md", "AGENTS.md"),
            // the model may change the link's own path too
            ("documents/latest.md", "a.md"),
            ("documents/latest.md", "/nowhere/a.md"),
            ("documents/latest", "sub"),
            // a writable name that leads elsewhere, the tools refuse to write through it
            ("documents/ci", "../ci"),
        ] {
            let (_dir, repo) = repo_with_symlink(link, target);
            let writable = writable_in(&repo, &["documents"]);

            check_symlinks_in(&repo, &writable, &isolated_envs())
                .unwrap_or_else(|e| panic!("{link} -> {target}: {e:#}"));
        }
    }

    #[test]
    fn check_symlinks_err_when_one_is_absolute() {
        for (link, target) in [
            // could be the checkout of a CI runner
            ("AGENTS.md", "/nowhere/docs/documents/a.md"),
            (".claude/commands", "/nowhere/docs/documents"),
            ("ci/root", "/"),
        ] {
            let (_dir, repo) = repo_with_symlink(link, target);
            let writable = writable_in(&repo, &["documents"]);

            let err = check_symlinks_in(&repo, &writable, &isolated_envs()).expect_err(link);

            assert!(err.to_string().contains(link), "{link}: {err}");
            assert!(err.to_string().contains("is absolute"), "{link}: {err}");
        }
    }

    #[test]
    fn check_symlinks_err_when_one_leaves_the_repo() {
        for (link, target, other_link, other_target) in [
            // through an absolute symlink that is allowed itself, to a file or a directory
            (
                "AGENTS.md",
                "documents/b.md",
                "documents/b.md",
                "/nowhere/a.md",
            ),
            ("AGENTS.md", "documents/b/a.md", "documents/b", "/nowhere"),
            // out of the repository and back in where CI checks it out
            (
                "AGENTS.md",
                "../../x/docs/documents/a.md",
                "ci/b",
                "build.sh",
            ),
            ("ci/docs", "../../docs/documents", "ci/b", "build.sh"),
        ] {
            let (_dir, repo) = repo_with_symlink(link, target);
            std::os::unix::fs::symlink(other_target, repo.join(other_link))
                .expect("to create the other symlink");
            git_ok(&repo, &["add", "--all"]);
            let writable = writable_in(&repo, &["documents"]);

            let err = check_symlinks_in(&repo, &writable, &isolated_envs()).expect_err(target);

            assert!(err.to_string().contains(link), "{target}: {err}");
            assert!(err.to_string().contains("leaves the repo"), "{err}");
        }
    }

    // other systems, e.g. macOS, may refuse to create such a name
    #[cfg(target_os = "linux")]
    #[test]
    fn check_symlinks_ok_and_err_when_the_name_is_not_utf8() {
        for (target, is_ok) in [("ci/build.sh", true), ("documents/a.md", false)] {
            let (_dir, repo) = repo_with_symlink("ci/other", "build.sh");
            let link = repo.join(OsStr::from_bytes(b"caf\xe9"));
            std::os::unix::fs::symlink(target, link).expect("to create the symlink");
            git_ok(&repo, &["add", "--all"]);
            let writable = writable_in(&repo, &["documents"]);

            let result = check_symlinks_in(&repo, &writable, &isolated_envs());

            assert_eq!(result.is_ok(), is_ok, "{target}: {result:?}");
            if let Err(err) = result {
                assert!(err.to_string().contains("limit writable_paths"), "{err}");
            }
        }
    }

    #[test]
    fn check_symlinks_without_writable_paths() {
        for (link, target, is_ok) in [
            ("Makefile", "documents/a.md", true),
            ("AGENTS.md", "documents/a.md", false),
            (".unknown-tool", "documents", false),
        ] {
            let (_dir, repo) = repo_with_symlink(link, target);
            let writable = WritableFiles {
                paths: vec![repo.clone()],
                extensions: None,
            };

            let result = check_symlinks_in(&repo, &writable, &isolated_envs());

            assert_eq!(result.is_ok(), is_ok, "{link}: {result:?}");
        }
    }

    #[test]
    fn check_symlinks_err_when_git_cloned_them_as_regular_files() {
        let (_dir, repo) = repo_with_symlink("documents/latest.md", "a.md");
        git_ok(&repo, &["config", "core.symlinks", "false"]);
        std::fs::remove_file(repo.join("documents/latest.md")).expect("to remove the symlink");
        write(&repo, "documents/latest.md", "a.md");

        let writable = writable_in(&repo, &["documents"]);
        let err = check_symlinks_in(&repo, &writable, &isolated_envs()).expect_err("to fail");

        assert!(err.to_string().contains("core.symlinks"), "{err}");
    }

    #[test]
    fn stage_ok_takes_writable_paths_literally() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        git_ok(dir.path(), &["init"]);
        for name in ["a*", "ab"] {
            std::fs::create_dir(dir.path().join(name)).expect("to create the dir");
            write(dir.path(), &format!("{name}/x.md"), "new");
        }

        let staged = stage(dir.path(), &writable_md(&["a*"]), &isolated_envs()).expect("to stage");

        assert_eq!(staged, 1);
        assert_eq!(
            git_ok(dir.path(), &["diff", "--cached", "--name-only"]),
            "a*/x.md"
        );
    }

    #[test]
    fn commit_timestamp_ok_in_utc() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        git_ok(dir.path(), &["init"]);
        let mut envs = isolated_envs();
        envs.extend(commit_identity_envs());
        envs.push(("GIT_COMMITTER_DATE", "2026-01-31T23:30:05-0200".to_string()));
        let args = ["commit", "--allow-empty", "--message", "x"];
        run_git(dir.path(), &args, envs).expect("commit to succeed");

        let timestamp = commit_timestamp(dir.path(), &isolated_envs()).expect("a timestamp");

        assert_eq!(timestamp, "20260201-013005");
    }

    #[test]
    fn push_new_branch_err_when_branch_exists() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        let source_url = source.to_str().expect("temp path to be valid UTF-8");
        // develop is ahead of main, so a plain push to main would be a fast-forward
        let clone = clone_for_push(&source, dir.path(), "develop");
        let refs_before = git_ok(&source, &["show-ref"]);

        push_new_branch(&clone, source_url, "main", &isolated_envs())
            .expect_err("existing branch to be refused");
        assert_eq!(git_ok(&source, &["show-ref"]), refs_before);

        push_new_branch(&clone, source_url, "new", &isolated_envs()).expect("push to succeed");
        assert_eq!(
            git_ok(&source, &["rev-parse", "new"]),
            git_ok(&source, &["rev-parse", "develop"])
        );
    }

    #[test]
    fn commit_and_push_ok_from_tag_with_target_branch() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        git_ok(&source, &["tag", "v1", "main"]);
        let clone = clone_for_push(&source, dir.path(), "v1");
        write(&clone, "new.md", "new");

        let err = push(&source, &clone, &["new.md"], None).expect_err("target to be required");
        assert!(err.to_string().contains("set target_branch"), "{err}");

        let pushed = push(&source, &clone, &["new.md"], Some("develop"))
            .expect("push to succeed")
            .expect("changes to be pushed");
        assert_eq!(pushed.target_branch, "develop");
    }

    #[test]
    fn commit_and_push_err_when_target_branch_is_missing() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        let refs_before = git_ok(&source, &["show-ref"]);
        let clone = clone_for_push(&source, dir.path(), "main");
        write(&clone, "new.md", "new");

        let err = push(&source, &clone, &["new.md"], Some("missing")).expect_err("push to fail");

        assert!(
            err.to_string()
                .contains("\"missing\" does not exist in out_repo"),
            "{err}"
        );
        assert_eq!(git_ok(&source, &["show-ref"]), refs_before);
    }

    #[test]
    fn check_publish_ok_and_err() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        git_ok(&source, &["tag", "v1", "main"]);
        let source = source.to_str().expect("temp path to be valid UTF-8");

        for (cloned, target_branch, expected_err) in [
            ("main", None, None),
            ("main", Some("develop"), None),
            ("v1", Some("main"), None),
            (
                "main",
                Some("missing"),
                Some("\"missing\" does not exist in out_repo"),
            ),
            ("v1", None, Some("set target_branch")),
        ] {
            let out_dir = tempfile::tempdir().expect("to create a temp dir");
            let branch_arg = format!("--branch={cloned}");
            git_ok(out_dir.path(), &["clone", &branch_arg, source, "docs"]);
            let out_repo =
                target_branch.map_or(String::new(), |t| format!("target_branch = \"{t}\""));
            let config = config_with_merge_request(&out_repo, "[merge_request]\nenabled = true")
                .expect("valid config");

            let result = check_publish(&config, out_dir.path());

            match expected_err {
                None => result.expect("target branch to be accepted"),
                Some(expected) => {
                    let err = result.expect_err("target branch to be refused").to_string();
                    assert!(err.contains(expected), "{err}");
                }
            }
        }
    }
}
