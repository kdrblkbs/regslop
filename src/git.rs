use std::path::Path;
use std::process::Command;

use anyhow::Context;
use base64::prelude::*;
use serde::Deserialize;

const COMMIT_NAME: &str = "regslop";
const COMMIT_EMAIL: &str = "regslop@localhost";
const COMMIT_MESSAGE: &str = "Update regulatory documentation";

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

/// returns stdout without surrounding whitespace
fn run_git<S: AsRef<str>>(
    working_dir: &Path,
    args: &[S],
    envs: Vec<(&str, String)>,
) -> anyhow::Result<String> {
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

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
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

/// Checks that the clone of `out_repo` below `out_dir` has a branch the merge request can target.
/// Meant to be called before the paid model run, whose results would otherwise be lost.
pub(crate) fn check_target_branch(config: &GitConfig, out_dir: &Path) -> anyhow::Result<()> {
    let out_repo = &config.out_repo;
    let repo_dir = out_dir.join(default_local_name(&out_repo.repository_path));
    // no credentials needed, this only looks at the local clone
    resolve_target_branch(&repo_dir, out_repo.target_branch.as_deref(), &[])?;
    Ok(())
}

/// Commits everything that changed in the clone of `out_repo` below `out_dir` and pushes it to
/// a new branch. `None` if nothing changed.
pub(crate) fn commit_and_push(
    config: &GitConfig,
    out_dir: &Path,
) -> anyhow::Result<Option<Pushed>> {
    let out_repo = &config.out_repo;
    let repo_url = build_repo_url(&config.base_url, &out_repo.repository_path)?;
    let auth_env = auth_envs(config.provider, &config.base_url, &config.token)?;
    commit_and_push_to(
        &out_dir.join(default_local_name(&out_repo.repository_path)),
        &repo_url,
        out_repo.target_branch.as_deref(),
        &config.merge_request.branch_prefix,
        &auth_env,
    )
}

fn commit_and_push_to(
    repo_dir: &Path,
    repo_url: &str,
    target_branch: Option<&str>,
    branch_prefix: &str,
    envs: &[(&'static str, String)],
) -> anyhow::Result<Option<Pushed>> {
    run_git(repo_dir, &["add", "--all"], envs.to_vec())?;
    let changed = run_git(
        repo_dir,
        &["diff", "--cached", "--name-only"],
        envs.to_vec(),
    )?;
    if changed.is_empty() {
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
        changed_files: changed.lines().count(),
    }))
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
            ("", "enabled = true"),
            (
                "source_branch = \"main\"\ntarget_branch = \"develop\"",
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
            let config = config_with_merge_request("", &toml).expect("config to deserialize");
            assert!(
                config.validate().is_err(),
                "{merge_request} must be rejected"
            );
        }
    }

    const BRANCH_PREFIX: &str = "regslop/update-";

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
        target_branch: Option<&str>,
    ) -> anyhow::Result<Option<Pushed>> {
        let source = source.to_str().expect("temp path to be valid UTF-8");
        commit_and_push_to(
            clone,
            source,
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
        write(&seed, "edited.md", "old");
        write(&seed, "deleted.md", "old");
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
        write(&clone, "new.md", "new");
        write(&clone, "edited.md", "new");
        std::fs::remove_file(clone.join("deleted.md")).expect("to delete the file");

        let pushed = push(&source, &clone, None)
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
            "D\tdeleted.md\nM\tedited.md\nA\tnew.md"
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

        let refs_before = git_ok(&source, &["show-ref"]);

        let pushed = push(&source, &clone, None).expect("no error");

        assert_eq!(pushed, None);
        assert_eq!(git_ok(&source, &["show-ref"]), refs_before);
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

        let err = push(&source, &clone, None).expect_err("target to be required");
        assert!(err.to_string().contains("set target_branch"), "{err}");

        let pushed = push(&source, &clone, Some("develop"))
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

        let err = push(&source, &clone, Some("missing")).expect_err("push to fail");

        assert!(
            err.to_string()
                .contains("\"missing\" does not exist in out_repo"),
            "{err}"
        );
        assert_eq!(git_ok(&source, &["show-ref"]), refs_before);
    }

    #[test]
    fn check_target_branch_ok_and_err() {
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

            let result = check_target_branch(&config, out_dir.path());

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
