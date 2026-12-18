use std::path::Path;
use std::process::Command;

use anyhow::Context;
use base64::prelude::*;
use serde::Deserialize;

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
    // TODO add target_branch
    /// path of the status report the model writes, relative to the repository root. when the run
    /// changed it, it becomes the pull request description
    pub(crate) status_report: Option<String>,
}

impl OutRepository {
    /// directory name below out/
    pub(crate) fn local_name(&self) -> &str {
        default_local_name(&self.repository_path)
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
    /// commit the changes of a successful run, push them to a new branch and open a draft pull
    /// request. disable it for local runs that should only leave the changes in the sandbox
    #[serde(default = "default_open_pull_request")]
    pub(crate) open_pull_request: bool,
    /// author and committer email of the commit. the name is always "regslop"
    #[serde(default = "default_commit_email")]
    pub(crate) commit_email: String,
}

fn default_open_pull_request() -> bool {
    true
}

fn default_commit_email() -> String {
    // .invalid is reserved (rfc 2606), so the commits are never attributed to someone's account
    "regslop@noreply.invalid".to_string()
}

impl GitConfig {
    /// checks what can be checked without the network, so a bad config fails before the sandbox
    /// is wiped and before anything is cloned
    pub(crate) fn validate(&self) -> anyhow::Result<()> {
        validate_repository_path(&self.out_repo.repository_path)?;
        if let Some(status_report) = &self.out_repo.status_report {
            anyhow::ensure!(
                status_report.split('/').all(is_valid_path_segment),
                "invalid status_report {status_report:?}: expected a relative path like \
                 docs/REPORT.md consisting of ascii letters, digits, '-', '_' and '.'"
            );
        }
        if self.open_pull_request {
            validate_commit_email(&self.commit_email)?;
            // fails before anything is cloned or pushed, e.g. for a github path with subgroups
            crate::publish::pull_request_api_url(
                self.provider,
                &self.base_url,
                &self.out_repo.repository_path,
            )?;
        }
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
        Ok(())
    }
}

fn validate_commit_email(commit_email: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !commit_email.trim().is_empty()
            && !commit_email
                .chars()
                .any(|c| c.is_control() || matches!(c, '<' | '>')),
        "invalid commit_email {commit_email:?}: expected a plain address like bot@example.com"
    );
    Ok(())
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
    let url = parse_base_url(base_url)?;
    anyhow::ensure!(
        url.scheme() == "https",
        "base_url {base_url:?} must use https, the token is never sent over {:?}",
        url.scheme()
    );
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

pub(crate) fn parse_base_url(base_url: &str) -> anyhow::Result<reqwest::Url> {
    let mut base = base_url.to_string();
    if !base.ends_with('/') {
        base.push('/');
    }
    reqwest::Url::parse(&base).with_context(|| format!("invalid base_url {base_url:?}"))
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

pub(crate) fn build_repo_url(base_url: &str, repository_path: &str) -> anyhow::Result<String> {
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

/// runs git and returns its stdout
fn run_git(
    working_dir: &Path,
    args: &[String],
    envs: Vec<(&str, String)>,
) -> anyhow::Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(working_dir)
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(envs)
        .args(args)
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

/// the branch the clone is on, i.e. source_branch or the remote's default branch
pub(crate) fn current_branch(repo_dir: &Path) -> anyhow::Result<String> {
    let args = ["symbolic-ref", "--quiet", "--short", "HEAD"].map(String::from);
    let stdout = run_git(repo_dir, &args, Vec::new())
        .with_context(|| format!("reading the current branch of {}", repo_dir.display()))?;
    let branch = String::from_utf8(stdout).context("branch name is not valid UTF-8")?;
    Ok(branch.trim().to_string())
}

/// one entry of `git diff-index --raw`, i.e. one staged change. a rename shows up as a deletion
/// and an addition, so both paths are checked
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedChange {
    /// mode before the change, "000000" for an added file
    pub(crate) old_mode: String,
    /// mode after the change, "000000" for a deleted file
    pub(crate) new_mode: String,
    /// relative to the repository root, '/' separated
    pub(crate) path: String,
}

impl StagedChange {
    pub(crate) fn is_deletion(&self) -> bool {
        self.new_mode == MODE_ABSENT
    }
}

const MODE_ABSENT: &str = "000000";
const MODE_REGULAR_FILE: &str = "100644";
const MODE_EXECUTABLE_FILE: &str = "100755";

/// parses `git diff-index --raw -z`: `:<old mode> <new mode> <old sha> <new sha> <status>\0<path>\0`,
/// with a second path for renames and copies
fn parse_raw_diff(raw: &[u8]) -> anyhow::Result<Vec<StagedChange>> {
    let mut changes = Vec::new();
    // every field ends with \0, so the last split part is empty and not a field
    let Some(raw) = raw.strip_suffix(b"\0") else {
        anyhow::ensure!(raw.is_empty(), "git diff-index output doesn't end with \\0");
        return Ok(changes);
    };
    let mut fields = raw.split(|b| *b == 0).map(String::from_utf8_lossy);
    while let Some(header) = fields.next() {
        let parts: Vec<&str> = header
            .strip_prefix(':')
            .with_context(|| format!("unexpected git diff-index output {header:?}"))?
            .split(' ')
            .collect();
        let [old_mode, new_mode, _, _, status] = parts[..] else {
            anyhow::bail!("unexpected git diff-index output {header:?}");
        };
        let path_count = if status.starts_with(['R', 'C']) { 2 } else { 1 };
        for _ in 0..path_count {
            let path = fields
                .next()
                .filter(|path| !path.is_empty())
                .with_context(|| format!("no path after {header:?} in git diff-index output"))?;
            changes.push(StagedChange {
                old_mode: old_mode.to_string(),
                new_mode: new_mode.to_string(),
                path: path.into_owned(),
            });
        }
    }
    Ok(changes)
}

/// names that make git or the git host do more than store a file: ci pipelines (a pushed branch
/// runs github actions `push` workflows with the repository's secrets, and so do third-party ci
/// services connected to the repository), submodules, attributes (filters, diff drivers) and git
/// internals. compared case-insensitively against every path component, because
/// case-insensitive filesystems and hosts may treat `.GitHub` as `.github`
const FORBIDDEN_PATH_COMPONENTS: &[&str] = &[
    // git
    ".git",
    ".gitmodules",
    ".gitattributes",
    // the supported git hosts
    ".github",
    ".gitlab",
    ".gitlab-ci.yml",
    // third-party ci services that build pushed branches
    ".circleci",
    ".travis.yml",
    "azure-pipelines.yml",
    ".azure-pipelines",
    "Jenkinsfile",
    ".buildkite",
    ".drone.yml",
    "appveyor.yml",
    ".appveyor.yml",
];

fn forbidden_reason(change: &StagedChange) -> Option<&'static str> {
    let is_regular_or_absent =
        |mode: &str| matches!(mode, MODE_ABSENT | MODE_REGULAR_FILE | MODE_EXECUTABLE_FILE);
    if change.path.split('/').any(|component| {
        FORBIDDEN_PATH_COMPONENTS
            .iter()
            .any(|forbidden| component.eq_ignore_ascii_case(forbidden))
    }) {
        Some("ci, git or git host configuration")
    } else if !is_regular_or_absent(&change.old_mode) || !is_regular_or_absent(&change.new_mode) {
        Some("not a regular file, e.g. a symlink or submodule")
    } else {
        None
    }
}

/// the model's output is untrusted (prompt injection via the source repositories), and pushing a
/// branch can already run ci with secrets before any human looks at the pull request. so refuse
/// changes that could do more than change documentation
fn ensure_changes_are_publishable(changes: &[StagedChange]) -> anyhow::Result<()> {
    let offending: Vec<String> = changes
        .iter()
        .filter_map(|change| {
            // debug format, so control characters in model-chosen names can't mess with the output
            forbidden_reason(change).map(|reason| format!("{:?}: {reason}", change.path))
        })
        .collect();
    anyhow::ensure!(
        offending.is_empty(),
        "refusing to commit and push, the changes touch paths regslop never publishes:\n  {}",
        offending.join("\n  ")
    );
    Ok(())
}

fn build_switch_args(branch: &str) -> Vec<String> {
    vec![
        "switch".to_string(),
        "--quiet".to_string(),
        format!("--create={branch}"),
    ]
}

fn build_commit_args(message: &str) -> Vec<String> {
    vec![
        "commit".to_string(),
        // a configured commit.gpgsign would need the key of whoever runs regslop, or a prompt
        "--no-gpg-sign".to_string(),
        // a pre-commit or commit-msg hook can't block the bot's commit
        "--no-verify".to_string(),
        "--quiet".to_string(),
        format!("--message={message}"),
    ]
}

/// env beats user.name and user.email from any git config, so the identity doesn't depend on the
/// machine regslop runs on, and a missing global identity doesn't make the commit fail
fn commit_identity_envs(email: &str) -> Vec<(&'static str, String)> {
    vec![
        ("GIT_AUTHOR_NAME", COMMIT_NAME.to_string()),
        ("GIT_AUTHOR_EMAIL", email.to_string()),
        ("GIT_COMMITTER_NAME", COMMIT_NAME.to_string()),
        ("GIT_COMMITTER_EMAIL", email.to_string()),
    ]
}

const COMMIT_NAME: &str = "regslop";

/// stages everything, checks it and commits it to the new branch `branch`. returns the committed
/// changes, empty when there was nothing to commit (then no branch is created). `envs` are passed
/// to every git call, the tests use them to keep the developer's git config out
fn commit_all_to_new_branch_with_envs(
    repo_dir: &Path,
    branch: &str,
    message: &str,
    email: &str,
    envs: &[(&'static str, String)],
) -> anyhow::Result<Vec<StagedChange>> {
    let add_args = ["add", "--all"].map(String::from);
    run_git(repo_dir, &add_args, envs.to_vec())?;

    // plumbing, so porcelain config like diff.renames doesn't change the output. without rename
    // detection a rename is a deletion plus an addition, so both paths go through the check
    let diff_args = ["diff-index", "--cached", "--no-renames", "-z", "HEAD"].map(String::from);
    let raw = run_git(repo_dir, &diff_args, envs.to_vec())
        .context("listing the staged changes, the out repo needs at least one commit")?;
    let changes = parse_raw_diff(&raw)?;
    if changes.is_empty() {
        return Ok(changes);
    }
    ensure_changes_are_publishable(&changes)?;

    run_git(repo_dir, &build_switch_args(branch), envs.to_vec())?;
    let mut commit_envs = commit_identity_envs(email);
    commit_envs.extend_from_slice(envs);
    run_git(repo_dir, &build_commit_args(message), commit_envs)?;
    Ok(changes)
}

/// see `commit_all_to_new_branch_with_envs`
pub(crate) fn commit_all_to_new_branch(
    repo_dir: &Path,
    branch: &str,
    message: &str,
    email: &str,
) -> anyhow::Result<Vec<StagedChange>> {
    commit_all_to_new_branch_with_envs(repo_dir, branch, message, email, &[])
}

fn build_push_args(repo_url: String, branch: &str) -> Vec<String> {
    vec![
        "push".to_string(),
        "--no-verify".to_string(),
        "--".to_string(),
        repo_url,
        // no leading '+': never force, an existing branch of the same name makes the push fail
        format!("refs/heads/{branch}:refs/heads/{branch}"),
    ]
}

/// pushes `branch` to the out repo. to the url built from the config rather than to the remote
/// `origin`, so the push target doesn't depend on anything stored in the clone
pub(crate) fn push_branch(config: &GitConfig, repo_dir: &Path, branch: &str) -> anyhow::Result<()> {
    let repo_url = build_repo_url(&config.base_url, &config.out_repo.repository_path)?;
    let auth_env = auth_envs(config.provider, &config.base_url, &config.token)?;
    run_git(repo_dir, &build_push_args(repo_url, branch), auth_env)?;
    Ok(())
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
                    status_report: None,
                },
                open_pull_request: true,
                commit_email: default_commit_email(),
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

    fn change(old_mode: &str, new_mode: &str, path: &str) -> StagedChange {
        StagedChange {
            old_mode: old_mode.to_string(),
            new_mode: new_mode.to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn git_config_deserialize_ok_publish_defaults_and_overrides() {
        let base = "provider = \"github\"\nbase_url = \"https://github.com\"\nin_repos = []\n";
        let config: GitConfig = from_toml(&format!(
            "{base}out_repo = {{ repository_path = \"org/docs\" }}"
        ))
        .expect("config to deserialize");
        assert!(
            config.open_pull_request,
            "open_pull_request defaults to true"
        );
        assert_eq!(config.commit_email, "regslop@noreply.invalid");
        assert_eq!(config.out_repo.status_report, None);

        let config: GitConfig = from_toml(&format!(
            "{base}open_pull_request = false\ncommit_email = \"bot@example.com\"\n\
             out_repo = {{ repository_path = \"org/docs\", status_report = \"docs/REPORT.md\" }}"
        ))
        .expect("config to deserialize");
        assert!(!config.open_pull_request);
        assert_eq!(config.commit_email, "bot@example.com");
        assert_eq!(
            config.out_repo.status_report.as_deref(),
            Some("docs/REPORT.md")
        );
    }

    #[test]
    fn git_config_validate_err_when_publish_config_is_invalid() {
        for (case, change_config) in [
            (
                "status_report escaping the repository",
                (|c: &mut GitConfig| c.out_repo.status_report = Some("../secret".to_string()))
                    as fn(&mut GitConfig),
            ),
            ("absolute status_report", |c| {
                c.out_repo.status_report = Some("/etc/passwd".to_string())
            }),
            ("empty status_report", |c| {
                c.out_repo.status_report = Some(String::new())
            }),
            ("empty commit_email", |c| c.commit_email = " ".to_string()),
            ("commit_email with brackets", |c| {
                c.commit_email = "a <b@c>".to_string()
            }),
            ("commit_email with newline", |c| {
                c.commit_email = "a@b\nc".to_string()
            }),
            ("github path with subgroups", |c| {
                c.provider = Provider::Github;
                c.out_repo.repository_path = "org/sub/docs".to_string();
            }),
        ] {
            let mut config = config_with_in_repos("[]").expect("config to deserialize");
            change_config(&mut config);
            assert!(config.validate().is_err(), "{case} must be rejected");
        }
    }

    #[test]
    fn git_config_validate_ok_publish_config() {
        for (case, change_config) in [
            (
                "status_report in a subdirectory",
                (|c: &mut GitConfig| {
                    c.out_repo.status_report = Some("documents/x/REPORT_1.md".to_string())
                }) as fn(&mut GitConfig),
            ),
            ("github path with subgroups without pull request", |c| {
                c.provider = Provider::Github;
                c.out_repo.repository_path = "org/sub/docs".to_string();
                c.open_pull_request = false;
            }),
            ("gitlab path with subgroups", |c| {
                c.out_repo.repository_path = "org/sub/docs".to_string();
            }),
        ] {
            let mut config = config_with_in_repos("[]").expect("config to deserialize");
            change_config(&mut config);
            config
                .validate()
                .unwrap_or_else(|e| panic!("{case} to be valid: {e:#}"));
        }
    }

    #[test]
    fn parse_raw_diff_ok() {
        let sha = "0".repeat(40);
        let raw = format!(
            ":100644 100644 {sha} {sha} M\0docs/a.md\0\
             :000000 100644 {sha} {sha} A\0we ird\nname.md\0\
             :100644 000000 {sha} {sha} D\0.github/x.yml\0\
             :000000 120000 {sha} {sha} A\0link\0\
             :100644 100644 {sha} {sha} R100\0old.md\0new.md\0"
        );

        assert_eq!(
            parse_raw_diff(raw.as_bytes()).expect("raw diff to parse"),
            [
                change("100644", "100644", "docs/a.md"),
                change("000000", "100644", "we ird\nname.md"),
                change("100644", "000000", ".github/x.yml"),
                change("000000", "120000", "link"),
                change("100644", "100644", "old.md"),
                change("100644", "100644", "new.md"),
            ]
        );
        assert_eq!(parse_raw_diff(b"").expect("empty diff to parse"), []);
    }

    #[test]
    fn parse_raw_diff_err_when_malformed() {
        let sha = "0".repeat(40);
        for raw in [
            "docs/a.md\0".to_string(),
            format!(":100644 100644 {sha} M\0docs/a.md\0"),
            format!(":100644 100644 {sha} {sha} M\0"),
            format!(":100644 100644 {sha} {sha} R100\0old.md\0"),
            format!(":100644 100644 {sha} {sha} M\0docs/a.md"),
        ] {
            assert!(parse_raw_diff(raw.as_bytes()).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn ensure_changes_are_publishable_ok() {
        let changes = [
            change("100644", "100644", "documents/test-concept/01.md"),
            change("000000", "100644", "README.md"),
            change("100644", "000000", "old.md"),
            change("100755", "100755", "scripts/x.sh"),
            // only exact components are forbidden
            change("000000", "100644", "docs/.github-notes.md"),
            change("000000", "100644", "docs/gitlab-ci.yml.md"),
            change("000000", "100644", ".gitignore"),
            change("000000", "100644", "docs/jenkinsfile-howto.md"),
            change("000000", "100644", "docs/travis.yml.md"),
        ];
        ensure_changes_are_publishable(&changes).expect("documentation changes to be allowed");
    }

    #[test]
    fn ensure_changes_are_publishable_err_lists_offending_paths() {
        for offending in [
            change("000000", "100644", ".github/workflows/ci.yml"),
            change("100644", "100644", ".github/CODEOWNERS"),
            change("100644", "000000", ".github/workflows/ci.yml"),
            change("000000", "100644", ".GitHub/workflows/ci.yml"),
            change("000000", "100644", ".gitlab-ci.yml"),
            change("000000", "100644", ".gitlab/ci/build.yml"),
            change("000000", "100644", ".gitmodules"),
            change("000000", "100644", "docs/.gitattributes"),
            change("000000", "100644", "sub/.git/config"),
            change("000000", "100644", ".circleci/config.yml"),
            change("000000", "100644", ".travis.yml"),
            change("000000", "100644", "azure-pipelines.yml"),
            change("000000", "100644", ".azure-pipelines/build.yml"),
            change("000000", "100644", "Jenkinsfile"),
            change("000000", "100644", "ci/jenkinsfile"),
            change("000000", "100644", ".buildkite/pipeline.yml"),
            change("000000", "100644", ".drone.yml"),
            change("000000", "100644", "appveyor.yml"),
            change("100644", "100644", ".appveyor.yml"),
            change("000000", "120000", "docs/link.md"),
            change("120000", "000000", "docs/link.md"),
            change("100644", "120000", "docs/typechange.md"),
            change("000000", "160000", "docs/submodule"),
        ] {
            let changes = [change("100644", "100644", "docs/ok.md"), offending.clone()];
            let err = ensure_changes_are_publishable(&changes)
                .expect_err("offending change to be refused");
            assert!(
                err.to_string().contains(&format!("{:?}", offending.path)),
                "{offending:?} not listed in {err}"
            );
            assert!(
                !err.to_string().contains("docs/ok.md"),
                "allowed path listed in {err}"
            );
        }
    }

    /// clone of `bare_repo_with_branches` on main with a README.md, a symlink and a .github file
    /// committed, as the out repo looks after `clone`
    fn out_repo_clone(dir: &Path) -> std::path::PathBuf {
        let source = bare_repo_with_branches(dir);
        let source = source.to_str().expect("temp path to be valid UTF-8");
        run_git(
            dir,
            &build_clone_args(source.to_string(), None, Some("out")),
            isolated_envs(),
        )
        .expect("clone to succeed");
        let clone = dir.join("out");
        std::fs::write(clone.join("README.md"), "readme\n").expect("to write README.md");
        std::fs::create_dir(clone.join(".github")).expect("to create .github");
        std::fs::write(clone.join(".github/existing.yml"), "x\n").expect("to write a .github file");
        std::os::unix::fs::symlink("README.md", clone.join("existing-link"))
            .expect("to create the symlink");
        git_ok(&clone, &["add", "--all"]);
        git_ok(
            &clone,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "-m",
                "base",
            ],
        );
        clone
    }

    const TEST_BRANCH: &str = "regslop/20261213-153012";

    fn commit_in_test(clone: &Path) -> anyhow::Result<Vec<StagedChange>> {
        commit_all_to_new_branch_with_envs(
            clone,
            TEST_BRANCH,
            "regslop: test",
            "bot@example.com",
            &isolated_envs(),
        )
    }

    #[test]
    fn commit_all_to_new_branch_ok() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let clone = out_repo_clone(dir.path());
        let base_commit = git_ok(&clone, &["rev-parse", "HEAD"]);
        // both would make a plain `git commit` fail: signing needs a key, the hook rejects
        git_ok(&clone, &["config", "commit.gpgsign", "true"]);
        git_ok(&clone, &["config", "gpg.program", "false"]);
        let hook = clone.join(".git/hooks/pre-commit");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").expect("to write the hook");
        std::fs::set_permissions(&hook, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("to make the hook executable");
        std::fs::write(clone.join("README.md"), "changed\n").expect("to change README.md");
        std::fs::create_dir(clone.join("docs")).expect("to create docs");
        std::fs::write(clone.join("docs/new.md"), "new\n").expect("to write docs/new.md");

        let mut changes = commit_in_test(&clone).expect("commit to succeed");

        changes.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            changes,
            [
                change("100644", "100644", "README.md"),
                change("000000", "100644", "docs/new.md"),
            ]
        );
        assert_eq!(git_ok(&clone, &["branch", "--show-current"]), TEST_BRANCH);
        assert_eq!(
            git_ok(&clone, &["log", "-1", "--format=%an <%ae>|%cn <%ce>|%s|%P"]),
            format!(
                "regslop <bot@example.com>|regslop <bot@example.com>|regslop: test|{base_commit}"
            )
        );
        assert_eq!(
            git_ok(&clone, &["status", "--porcelain"]),
            "",
            "everything committed"
        );
    }

    #[test]
    fn commit_all_to_new_branch_ok_nothing_to_commit() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let clone = out_repo_clone(dir.path());

        let changes = commit_in_test(&clone).expect("nothing to commit to succeed");

        assert_eq!(changes, []);
        assert_eq!(git_ok(&clone, &["branch", "--show-current"]), "main");
        assert_eq!(
            git_ok(&clone, &["branch", "--list", "regslop/*"]),
            "",
            "no branch created"
        );
    }

    #[test]
    fn commit_all_to_new_branch_err_when_changes_are_forbidden() {
        fn write(clone: &Path, path: &str) {
            let path = clone.join(path);
            std::fs::create_dir_all(path.parent().expect("path to have a parent"))
                .expect("to create the parent dirs");
            std::fs::write(path, "x\n").expect("to write the file");
        }
        for (case, make_change, expected_in_err) in [
            (
                "workflow",
                (|c: &Path| write(c, ".github/workflows/ci.yml")) as fn(&Path),
                "\".github/workflows/ci.yml\"",
            ),
            (
                "gitlab ci",
                |c: &Path| write(c, ".gitlab-ci.yml"),
                "\".gitlab-ci.yml\"",
            ),
            (
                "third-party ci in the root",
                |c: &Path| write(c, ".travis.yml"),
                "\".travis.yml\"",
            ),
            (
                "nested gitattributes",
                |c: &Path| write(c, "docs/.gitattributes"),
                "\"docs/.gitattributes\"",
            ),
            (
                "gitmodules",
                |c: &Path| write(c, ".gitmodules"),
                "\".gitmodules\"",
            ),
            (
                "new symlink",
                |c: &Path| {
                    std::os::unix::fs::symlink("/etc/passwd", c.join("link.md"))
                        .expect("to create the symlink")
                },
                "\"link.md\": not a regular file",
            ),
            (
                "deleted symlink",
                |c: &Path| {
                    std::fs::remove_file(c.join("existing-link")).expect("to delete the symlink")
                },
                "\"existing-link\": not a regular file",
            ),
            (
                "symlink replaced by a file",
                |c: &Path| {
                    std::fs::remove_file(c.join("existing-link")).expect("to delete the symlink");
                    write(c, "existing-link");
                },
                "\"existing-link\": not a regular file",
            ),
            (
                "renamed out of .github",
                |c: &Path| {
                    std::fs::rename(c.join(".github/existing.yml"), c.join("existing.yml"))
                        .expect("to rename")
                },
                "\".github/existing.yml\"",
            ),
            (
                "embedded repository",
                |c: &Path| {
                    let sub = c.join("docs/sub");
                    std::fs::create_dir_all(&sub).expect("to create docs/sub");
                    git_ok(&sub, &["init", "--quiet"]);
                    git_ok(
                        &sub,
                        &[
                            "-c",
                            "user.name=t",
                            "-c",
                            "user.email=t@t",
                            "commit",
                            "--quiet",
                            "--allow-empty",
                            "-m",
                            "sub",
                        ],
                    );
                },
                "\"docs/sub\": not a regular file",
            ),
        ] {
            let dir = tempfile::tempdir().expect("to create a temp dir");
            let clone = out_repo_clone(dir.path());
            let base_commit = git_ok(&clone, &["rev-parse", "HEAD"]);
            make_change(&clone);
            write(&clone, "docs/allowed.md");

            let err = commit_in_test(&clone).expect_err("forbidden change to be refused");

            assert!(
                err.to_string().contains(expected_in_err),
                "{case}: {expected_in_err:?} not in {err}"
            );
            assert!(
                err.to_string().contains("refusing to commit"),
                "{case}: {err}"
            );
            assert_eq!(
                git_ok(&clone, &["rev-parse", "HEAD"]),
                base_commit,
                "{case}"
            );
            assert_eq!(
                git_ok(&clone, &["branch", "--show-current"]),
                "main",
                "{case}"
            );
        }
    }

    #[test]
    fn current_branch_ok() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let source = bare_repo_with_branches(dir.path());
        let source = source.to_str().expect("temp path to be valid UTF-8");

        for (branch, expected_branch) in [(None, "main"), (Some("develop"), "develop")] {
            let target = tempfile::tempdir().expect("to create a temp dir for the clone");
            let args = build_clone_args(source.to_string(), branch, Some("out"));
            run_git(target.path(), &args, isolated_envs()).expect("clone to succeed");

            assert_eq!(
                current_branch(&target.path().join("out")).expect("current branch to be read"),
                expected_branch
            );
        }
    }

    #[test]
    fn build_push_args_ok() {
        assert_eq!(
            build_push_args(REPO_URL.to_string(), TEST_BRANCH),
            [
                "push",
                "--no-verify",
                "--",
                REPO_URL,
                "refs/heads/regslop/20261213-153012:refs/heads/regslop/20261213-153012",
            ]
        );
    }

    #[test]
    fn run_git_ok_pushes_new_branch_without_force() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        let clone = out_repo_clone(dir.path());
        let source = dir.path().join("source.git");
        let source_url = source
            .to_str()
            .expect("temp path to be valid UTF-8")
            .to_string();
        std::fs::write(clone.join("README.md"), "changed\n").expect("to change README.md");
        commit_in_test(&clone).expect("commit to succeed");

        run_git(
            &clone,
            &build_push_args(source_url.clone(), TEST_BRANCH),
            isolated_envs(),
        )
        .expect("push to succeed");

        let pushed = git_ok(&clone, &["rev-parse", "HEAD"]);
        assert_eq!(
            git_ok(
                &source,
                &["rev-parse", &format!("refs/heads/{TEST_BRANCH}")]
            ),
            pushed
        );

        // a diverged branch of the same name must not be overwritten
        git_ok(
            &clone,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "--quiet",
                "--amend",
                "-m",
                "diverged",
            ],
        );
        let err = run_git(
            &clone,
            &build_push_args(source_url, TEST_BRANCH),
            isolated_envs(),
        )
        .expect_err("non fast-forward push to be rejected");
        assert!(err.to_string().contains("rejected"), "{err}");
        assert_eq!(
            git_ok(
                &source,
                &["rev-parse", &format!("refs/heads/{TEST_BRANCH}")]
            ),
            pushed,
            "remote branch unchanged"
        );
    }
}
