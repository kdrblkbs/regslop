//! after a successful run: commit the changes of the out repo, push them to a new branch and open
//! a draft pull request (github) or draft merge request (gitlab) for a human to review

use std::path::Path;
use std::time::Duration;
use std::time::SystemTime;

use anyhow::Context;
use reqwest::blocking::Client;
use serde_json::Value;
use serde_json::json;

use crate::git;
use crate::git::GitConfig;
use crate::git::Provider;
use crate::log;

const BRANCH_PREFIX: &str = "regslop/";
const TITLE: &str = "regslop: regulatory documentation update";
/// github's limit for a pull request body. gitlab allows more, but the full report is in the diff
/// anyway, so one limit is enough
const MAX_DESCRIPTION_CHARS: usize = 65_536;
/// error bodies of the api are shown to the user, but not endlessly
const MAX_ERROR_BODY_CHARS: usize = 2_000;
const API_TIMEOUT: Duration = Duration::from_secs(60);

const DESCRIPTION_HEADER: &str = "Opened by regslop after an automated run. The changes were \
    written by a language model from untrusted repository contents: review them carefully before \
    marking this as ready and merging.";

/// `regslop/<utc timestamp>`, e.g. `regslop/20261213-153012`
fn branch_name(now: SystemTime) -> anyhow::Result<String> {
    let unix_secs = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .context("system clock is before 1970")?
        .as_secs();
    Ok(format!(
        "{BRANCH_PREFIX}{}",
        format_utc_timestamp(unix_secs)
    ))
}

/// `YYYYMMDD-HHMMSS` in utc. hand-rolled instead of pulling in a date crate for one timestamp
fn format_utc_timestamp(unix_secs: u64) -> String {
    let (year, month, day) = civil_from_days(unix_secs / 86_400);
    let secs_of_day = unix_secs % 86_400;
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        secs_of_day / 3_600,
        secs_of_day % 3_600 / 60,
        secs_of_day % 60
    )
}

/// (year, month, day) of a day count since 1970-01-01, proleptic gregorian calendar. howard
/// hinnant's `civil_from_days`, restricted to days >= 0 so everything stays unsigned
/// <https://howardhinnant.github.io/date_algorithms.html#civil_from_days>
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    // shift the epoch to 0000-03-01, so the leap day is the last day of the (march based) year
    let z = days + 719_468;
    let era = z / 146_097;
    let day_of_era = z % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_from_march = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_from_march + 2) / 5 + 1;
    let month = if month_from_march < 10 {
        month_from_march + 3
    } else {
        month_from_march - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// the rest api endpoint that creates a pull request (github) or merge request (gitlab)
pub(crate) fn pull_request_api_url(
    provider: Provider,
    base_url: &str,
    repository_path: &str,
) -> anyhow::Result<reqwest::Url> {
    // same checks as for cloning: valid path, below base_url
    git::build_repo_url(base_url, repository_path)?;
    let base = git::parse_base_url(base_url)?;
    anyhow::ensure!(
        base.scheme() == "https",
        "base_url {base_url:?} must use https, the token is never sent over {:?}",
        base.scheme()
    );
    let url = match provider {
        Provider::Github => {
            let [owner, repo] = repository_path.split('/').collect::<Vec<_>>()[..] else {
                anyhow::bail!(
                    "invalid repository_path {repository_path:?}: github expects owner/repo"
                );
            };
            github_api_base(&base)?.join(&format!("repos/{owner}/{repo}/pulls"))?
        }
        // the project is addressed by its url-encoded path. validated paths contain nothing but
        // ascii letters, digits, '-', '_', '.' and '/', so only '/' needs encoding
        Provider::Gitlab => base.join(&format!(
            "api/v4/projects/{}/merge_requests",
            repository_path.replace('/', "%2F")
        ))?,
    };
    Ok(url)
}

/// with a trailing slash, so `join` appends to it
fn github_api_base(base: &reqwest::Url) -> anyhow::Result<reqwest::Url> {
    let host = base.host_str().unwrap_or_default();
    let api_base = if host == "github.com" {
        "https://api.github.com/".to_string()
    } else if host.ends_with(".ghe.com") {
        // github enterprise cloud with data residency
        format!("https://api.{host}/")
    } else {
        // github enterprise server
        format!("{base}api/v3/")
    };
    reqwest::Url::parse(&api_base).with_context(|| format!("invalid api url {api_base:?}"))
}

fn build_request_body(
    provider: Provider,
    title: &str,
    description: &str,
    head_branch: &str,
    base_branch: &str,
) -> Value {
    match provider {
        Provider::Github => json!({
            "title": title,
            "body": description,
            "head": head_branch,
            "base": base_branch,
            "draft": true,
        }),
        Provider::Gitlab => json!({
            // the title prefix marks a merge request as draft on every gitlab version, the `draft`
            // attribute only exists on newer ones
            "title": format!("Draft: {title}"),
            "description": description,
            "source_branch": head_branch,
            "target_branch": base_branch,
            // the branch only exists for this merge request
            "remove_source_branch": true,
        }),
    }
}

/// the field of the api response that holds the link for humans
fn web_url_field(provider: Provider) -> &'static str {
    match provider {
        Provider::Github => "html_url",
        Provider::Gitlab => "web_url",
    }
}

/// `https_only` is a parameter only so the tests can talk to a local http responder.
/// redirects are not followed, so the token is never sent to another url
fn build_client(https_only: bool) -> anyhow::Result<Client> {
    Client::builder()
        .https_only(https_only)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(API_TIMEOUT)
        // github rejects requests without a user agent
        .user_agent(concat!("regslop/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("building the http client")
}

/// first `max_chars` characters of `text`, ending with `note` if anything was cut. the note
/// counts towards `max_chars`
fn truncate_with_note(text: &str, max_chars: usize, note: &str) -> String {
    if log::truncate_chars(text, max_chars).len() == text.len() {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(note.chars().count());
    format!("{}{note}", log::truncate_chars(text, keep))
}

/// defense in depth: no known api echoes the token, but if one ever does, it doesn't reach the
/// logs through the error message
fn sanitize_error_body(body: &str, token: &str) -> String {
    let body = if token.is_empty() {
        body.to_string()
    } else {
        body.replace(token, "[REDACTED]")
    };
    truncate_with_note(body.trim(), MAX_ERROR_BODY_CHARS, " [...]")
}

/// sends the create request and returns the web url of the new pull request
fn send_create_request(
    client: &Client,
    provider: Provider,
    url: reqwest::Url,
    token: &str,
    body: &Value,
) -> anyhow::Result<String> {
    // bearer works on both: on gitlab for personal, project and group access tokens and for oauth
    // tokens, while PRIVATE-TOKEN rejects oauth tokens. bearer_auth also marks the header as
    // sensitive, so it is redacted from debug output
    let mut request = client.post(url.clone()).bearer_auth(token).json(body);
    if provider == Provider::Github {
        request = request
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
    }
    let response = request
        .send()
        .with_context(|| format!("sending the request to {url}"))?;
    let status = response.status();
    let text = response
        .text()
        .with_context(|| format!("reading the response of {url}"))?;
    if !status.is_success() {
        let hint = if status.is_redirection() {
            "\nhint: redirects are not followed so that the token is never sent elsewhere, check \
             base_url"
        } else {
            ""
        };
        anyhow::bail!(
            "{url} answered {status}: {}{hint}",
            sanitize_error_body(&text, token)
        );
    }
    let response: Value = serde_json::from_str(&text)
        .with_context(|| format!("{url} answered {status} without json"))?;
    let field = web_url_field(provider);
    response
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .with_context(|| {
            format!(
                "{url} answered {status} without {field}: {}",
                sanitize_error_body(&text, token)
            )
        })
}

/// the status report, if the run changed it, otherwise a generic text. the report is model output
/// like the rest of the diff, so it is only used when it is a regular file that this run committed
fn build_description(
    repo_dir: &Path,
    status_report: Option<&str>,
    changes: &[git::StagedChange],
) -> String {
    let Some(status_report) = status_report else {
        return DESCRIPTION_HEADER.to_string();
    };
    let committed = changes
        .iter()
        .any(|change| change.path == status_report && !change.is_deletion());
    if !committed {
        return format!(
            "{DESCRIPTION_HEADER}\n\nThe status report `{status_report}` was not written in this \
             run."
        );
    }
    let path = repo_dir.join(status_report);
    let report = std::fs::symlink_metadata(&path)
        .ok()
        .filter(std::fs::Metadata::is_file)
        .and_then(|_| std::fs::read_to_string(&path).ok());
    let Some(report) = report else {
        eprintln!("WARN: could not read the status report {}", path.display());
        return format!(
            "{DESCRIPTION_HEADER}\n\nThe status report `{status_report}` could not be read."
        );
    };
    truncate_with_note(
        &format!(
            "{DESCRIPTION_HEADER}\n\nThe status report `{status_report}` as written in this run, \
             shown verbatim:\n\n{}",
            as_indented_code_block(&report)
        ),
        MAX_DESCRIPTION_CHARS,
        &format!("\n\n[...] truncated, see `{status_report}` for the full report"),
    )
}

/// the report is model output, so neither forge may interpret it. gitlab runs quick actions
/// (`/ready`, `/assign @user`, `/target_branch x`, ...) from description lines that start with
/// '/', also when the merge request is created through the api, with the token's permissions. in
/// a code block, github and gitlab show mentions, issue references, links and html as plain
/// text. indented rather than fenced: the content could close a fence early, but it can't end an
/// indented block, and no line starts with '/' anymore. a bare '\r' ends a line in markdown too,
/// so it is normalized first, otherwise the next line would escape the block
fn as_indented_code_block(report: &str) -> String {
    report
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end()
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("    {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// commits, pushes and opens the draft pull request. call it only after a successful run
pub(crate) fn run(config: &GitConfig, repo_dir: &Path) -> anyhow::Result<()> {
    if !config.open_pull_request {
        println!(
            "open_pull_request is disabled, the changes stay uncommitted in {}",
            repo_dir.display()
        );
        return Ok(());
    }
    // before anything is pushed, so a bad config can't leave a branch without pull request
    let api_url = pull_request_api_url(
        config.provider,
        &config.base_url,
        &config.out_repo.repository_path,
    )?;
    let base_branch = git::current_branch(repo_dir)?;
    let branch = branch_name(SystemTime::now())?;

    let changes = git::commit_all_to_new_branch(repo_dir, &branch, TITLE, &config.commit_email)?;
    if changes.is_empty() {
        println!(
            "no changes in {}, nothing to commit, push or open a pull request for",
            repo_dir.display()
        );
        return Ok(());
    }
    let description =
        build_description(repo_dir, config.out_repo.status_report.as_deref(), &changes);

    git::push_branch(config, repo_dir, &branch)?;
    println!("pushed branch {branch}");

    let body = build_request_body(config.provider, TITLE, &description, &branch, &base_branch);
    let web_url = send_create_request(
        &build_client(true)?,
        config.provider,
        api_url,
        &config.token,
        &body,
    )
    .with_context(|| {
        format!(
            "branch {branch} was pushed, but opening the pull request into {base_branch} failed"
        )
    })?;
    // the url comes from the response body
    println!(
        "opened draft pull request: {}",
        log::escape_untrusted(&web_url)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::io::Write;
    use std::net::SocketAddr;
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    use super::*;

    const TOKEN: &str = "test-token";

    #[test]
    fn format_utc_timestamp_ok() {
        // expected values generated with: date -u -d @<secs> +%Y%m%d-%H%M%S
        for (unix_secs, expected) in [
            (0, "19700101-000000"),
            (951_782_400, "20000229-000000"),
            (951_868_800, "20000301-000000"),
            (1_709_210_096, "20240229-123456"),
            (1_781_364_612, "20260613-153012"),
            (1_798_761_599, "20261231-235959"),
            (4_102_444_799, "20991231-235959"),
            // 2100 is not a leap year
            (4_107_542_399, "21000228-235959"),
            (4_107_542_400, "21000301-000000"),
        ] {
            assert_eq!(format_utc_timestamp(unix_secs), expected, "{unix_secs}");
        }
    }

    #[test]
    fn branch_name_ok() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_781_364_612);
        assert_eq!(
            branch_name(now).expect("branch name to be built"),
            "regslop/20260613-153012"
        );
    }

    #[test]
    fn branch_name_err_before_1970() {
        let before = SystemTime::UNIX_EPOCH - Duration::from_secs(1);
        assert!(branch_name(before).is_err());
    }

    #[test]
    fn pull_request_api_url_ok() {
        for (provider, base_url, path, expected) in [
            (
                Provider::Github,
                "https://github.com",
                "org/docs",
                "https://api.github.com/repos/org/docs/pulls",
            ),
            (
                Provider::Github,
                "https://GitHub.com/",
                "org/docs",
                "https://api.github.com/repos/org/docs/pulls",
            ),
            (
                Provider::Github,
                "https://github.example.com",
                "org/docs",
                "https://github.example.com/api/v3/repos/org/docs/pulls",
            ),
            (
                Provider::Github,
                "https://example.com/github",
                "org/docs",
                "https://example.com/github/api/v3/repos/org/docs/pulls",
            ),
            (
                Provider::Github,
                "https://octocorp.ghe.com",
                "org/docs",
                "https://api.octocorp.ghe.com/repos/org/docs/pulls",
            ),
            (
                Provider::Gitlab,
                "https://gitlab.com",
                "group/sub/my-docs_1.x",
                "https://gitlab.com/api/v4/projects/group%2Fsub%2Fmy-docs_1.x/merge_requests",
            ),
            (
                Provider::Gitlab,
                "https://example.com:8443/gitlab/",
                "group/docs",
                "https://example.com:8443/gitlab/api/v4/projects/group%2Fdocs/merge_requests",
            ),
        ] {
            assert_eq!(
                pull_request_api_url(provider, base_url, path)
                    .expect("api url to be built")
                    .as_str(),
                expected,
                "{provider:?} {base_url} + {path}"
            );
        }
    }

    #[test]
    fn pull_request_api_url_err_when_invalid() {
        for (provider, base_url, path) in [
            (Provider::Github, "http://github.com", "org/docs"),
            (Provider::Gitlab, "http://gitlab.example.com", "group/docs"),
            (Provider::Gitlab, "file:///tmp", "group/docs"),
            (Provider::Github, "https://github.com", "org/sub/docs"),
            (Provider::Github, "https://github.com", "docs"),
            (Provider::Gitlab, "https://gitlab.example.com", "../docs"),
            (
                Provider::Gitlab,
                "https://gitlab.example.com",
                "group/docs?x",
            ),
            (
                Provider::Gitlab,
                "https://gitlab.example.com",
                "group%2Fdocs",
            ),
            (Provider::Gitlab, "not a url", "group/docs"),
        ] {
            assert!(
                pull_request_api_url(provider, base_url, path).is_err(),
                "{provider:?} {base_url} + {path} must be rejected"
            );
        }
    }

    #[test]
    fn build_request_body_ok() {
        assert_eq!(
            build_request_body(Provider::Github, "title", "body", "regslop/x", "main"),
            json!({
                "title": "title",
                "body": "body",
                "head": "regslop/x",
                "base": "main",
                "draft": true,
            })
        );
        assert_eq!(
            build_request_body(Provider::Gitlab, "title", "body", "regslop/x", "main"),
            json!({
                "title": "Draft: title",
                "description": "body",
                "source_branch": "regslop/x",
                "target_branch": "main",
                "remove_source_branch": true,
            })
        );
    }

    #[test]
    fn truncate_with_note_ok() {
        for (text, max_chars, expected) in [
            ("short", 10, "short"),
            ("exactly10!", 10, "exactly10!"),
            ("this is too long", 10, "this i[..]"),
            // counts characters, not bytes, and never cuts one in half
            ("äöüäöüäöüäöü", 10, "äöüäöü[..]"),
            ("long", 2, "[..]"),
        ] {
            let truncated = truncate_with_note(text, max_chars, "[..]");
            assert_eq!(truncated, expected, "{text:?}");
        }
    }

    #[test]
    fn sanitize_error_body_ok() {
        assert_eq!(
            sanitize_error_body(&format!(" bad token {TOKEN}, {TOKEN}\n"), TOKEN),
            "bad token [REDACTED], [REDACTED]"
        );
        assert_eq!(sanitize_error_body("body", ""), "body");
        let long = sanitize_error_body(&"x".repeat(10_000), TOKEN);
        assert_eq!(long.chars().count(), MAX_ERROR_BODY_CHARS);
        assert!(long.ends_with(" [...]"), "{long}");
    }

    const REPORT: &str = "docs/REPORT.md";

    fn added(path: &str) -> git::StagedChange {
        git::StagedChange {
            old_mode: "000000".to_string(),
            new_mode: "100644".to_string(),
            path: path.to_string(),
        }
    }

    #[test]
    fn build_description_ok() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        std::fs::create_dir(dir.path().join("docs")).expect("to create docs");
        std::fs::write(dir.path().join(REPORT), "# Report\nall good").expect("to write report");
        let deleted = git::StagedChange {
            new_mode: "000000".to_string(),
            ..added(REPORT)
        };

        for (case, status_report, changes, expected) in [
            (
                "no report configured",
                None,
                vec![added(REPORT)],
                DESCRIPTION_HEADER.to_string(),
            ),
            (
                "report written",
                Some(REPORT),
                vec![added("docs/a.md"), added(REPORT)],
                format!(
                    "{DESCRIPTION_HEADER}\n\nThe status report `{REPORT}` as written in this \
                     run, shown verbatim:\n\n    # Report\n    all good"
                ),
            ),
            (
                "report not written in this run",
                Some(REPORT),
                vec![added("docs/a.md")],
                format!(
                    "{DESCRIPTION_HEADER}\n\nThe status report `{REPORT}` was not written in \
                     this run."
                ),
            ),
            (
                "report deleted",
                Some(REPORT),
                vec![deleted],
                format!(
                    "{DESCRIPTION_HEADER}\n\nThe status report `{REPORT}` was not written in \
                     this run."
                ),
            ),
        ] {
            assert_eq!(
                build_description(dir.path(), status_report, &changes),
                expected,
                "{case}"
            );
        }
    }

    #[test]
    fn as_indented_code_block_ok() {
        for (case, report, expected) in [
            ("single line", "all good", "    all good"),
            (
                "blank lines and trailing newlines",
                "# Report\n\nall good\n\n",
                "    # Report\n\n    all good",
            ),
            (
                "quick actions and mentions",
                "/ready\n/assign @someone\n@org/team Fixes #1",
                "    /ready\n    /assign @someone\n    @org/team Fixes #1",
            ),
            (
                "fences can't close the block",
                "```\n/ready\n````\n~~~",
                "    ```\n    /ready\n    ````\n    ~~~",
            ),
            (
                "crlf and bare cr",
                "a\r\n/ready\rb",
                "    a\n    /ready\n    b",
            ),
            ("already indented", "  x", "      x"),
        ] {
            assert_eq!(as_indented_code_block(report), expected, "{case}");
        }
    }

    #[test]
    fn build_description_ok_neutralizes_markdown_of_the_report() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        std::fs::create_dir(dir.path().join("docs")).expect("to create docs");
        std::fs::write(
            dir.path().join(REPORT),
            "done\n/ready\r/target_branch x\n```\n@someone <img src=x>\n",
        )
        .expect("to write report");

        let description = build_description(dir.path(), Some(REPORT), &[added(REPORT)]);

        let report = description
            .split_once("shown verbatim:\n\n")
            .expect("the report to follow the intro")
            .1;
        for line in report.split('\n') {
            assert!(
                line.is_empty() || line.starts_with("    "),
                "{line:?} escapes the code block"
            );
        }
        assert!(
            !description.lines().any(|line| line.starts_with('/')),
            "{description}"
        );
    }

    #[test]
    fn build_description_ok_when_report_is_not_a_regular_file() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        std::fs::create_dir(dir.path().join("docs")).expect("to create docs");
        std::fs::write(dir.path().join("secret"), "secret").expect("to write secret");
        std::os::unix::fs::symlink(dir.path().join("secret"), dir.path().join(REPORT))
            .expect("to create the symlink");

        let description = build_description(dir.path(), Some(REPORT), &[added(REPORT)]);

        assert!(!description.contains("secret"), "{description}");
        assert!(description.ends_with("could not be read."), "{description}");
    }

    #[test]
    fn build_description_ok_truncates_long_reports() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        std::fs::create_dir(dir.path().join("docs")).expect("to create docs");
        std::fs::write(dir.path().join(REPORT), "ä".repeat(MAX_DESCRIPTION_CHARS))
            .expect("to write report");

        let description = build_description(dir.path(), Some(REPORT), &[added(REPORT)]);

        assert_eq!(description.chars().count(), MAX_DESCRIPTION_CHARS);
        assert!(description.starts_with(DESCRIPTION_HEADER));
        assert!(
            description.ends_with(&format!("see `{REPORT}` for the full report")),
            "{}",
            &description[description.len() - 200..]
        );
    }

    /// accepts one connection, answers it with `response` and returns the raw request
    fn serve_once(response: String) -> (SocketAddr, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("to bind a local port");
        let addr = listener.local_addr().expect("listener to have an address");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("to accept a connection");
            let mut request = Vec::new();
            let mut buf = [0; 8192];
            // read until the headers and content-length bytes of body are in
            loop {
                let n = stream.read(&mut buf).expect("to read the request");
                request.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&request).to_string();
                if let Some((headers, body)) = text.split_once("\r\n\r\n") {
                    let content_length = headers
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().expect("a content length"))
                        })
                        .unwrap_or(0);
                    if body.len() >= content_length {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            stream
                .write_all(response.as_bytes())
                .expect("to write the response");
            String::from_utf8_lossy(&request).to_string()
        });
        (addr, handle)
    }

    fn http_response(status: &str, extra_headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{extra_headers}Content-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn send_to(
        addr: SocketAddr,
        provider: Provider,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<String> {
        let url = reqwest::Url::parse(&format!("http://{addr}{path}")).expect("a valid url");
        let client = build_client(false).expect("client to be built");
        send_create_request(&client, provider, url, TOKEN, body)
    }

    /// (lowercased request line and headers, body)
    fn split_request(request: &str) -> (String, Value) {
        let (head, body) = request
            .split_once("\r\n\r\n")
            .expect("request to have a body");
        (
            head.to_ascii_lowercase(),
            serde_json::from_str(body).expect("request body to be json"),
        )
    }

    #[test]
    fn send_create_request_ok_github() {
        let (addr, request) = serve_once(http_response(
            "201 Created",
            "",
            r#"{"url": "https://api.github.com/repos/org/docs/pulls/7",
                "html_url": "https://github.com/org/docs/pull/7"}"#,
        ));
        let body = build_request_body(Provider::Github, TITLE, "description", "regslop/x", "main");

        let web_url =
            send_to(addr, Provider::Github, "/repos/org/docs/pulls", &body).expect("to succeed");

        assert_eq!(web_url, "https://github.com/org/docs/pull/7");
        let (head, sent_body) = split_request(&request.join().expect("responder to finish"));
        assert!(
            head.starts_with("post /repos/org/docs/pulls http/1.1\r\n"),
            "{head}"
        );
        for header in [
            "authorization: bearer test-token",
            "accept: application/vnd.github+json",
            "x-github-api-version: 2022-11-28",
            "user-agent: regslop/",
            "content-type: application/json",
        ] {
            assert!(head.contains(header), "{header:?} not in {head}");
        }
        assert_eq!(sent_body, body);
    }

    #[test]
    fn send_create_request_ok_gitlab() {
        let (addr, request) = serve_once(http_response(
            "201 Created",
            "",
            r#"{"iid": 3, "web_url": "https://gitlab.example.com/group/docs/-/merge_requests/3"}"#,
        ));
        let body = build_request_body(Provider::Gitlab, TITLE, "description", "regslop/x", "main");

        let web_url = send_to(
            addr,
            Provider::Gitlab,
            "/api/v4/projects/group%2Fdocs/merge_requests",
            &body,
        )
        .expect("to succeed");

        assert_eq!(
            web_url,
            "https://gitlab.example.com/group/docs/-/merge_requests/3"
        );
        let (head, sent_body) = split_request(&request.join().expect("responder to finish"));
        assert!(
            head.starts_with("post /api/v4/projects/group%2fdocs/merge_requests http/1.1\r\n"),
            "{head}"
        );
        assert!(head.contains("authorization: bearer test-token"), "{head}");
        assert!(!head.contains("x-github-api-version"), "{head}");
        assert_eq!(sent_body, body);
    }

    #[test]
    fn send_create_request_err_contains_status_and_body_but_not_token() {
        for (provider, response, expected_in_err) in [
            (
                Provider::Github,
                http_response(
                    "422 Unprocessable Entity",
                    "",
                    &format!(r#"{{"message": "Validation Failed", "echo": "{TOKEN}"}}"#),
                ),
                vec![
                    "422 Unprocessable Entity",
                    "Validation Failed",
                    "[REDACTED]",
                ],
            ),
            (
                Provider::Gitlab,
                http_response(
                    "409 Conflict",
                    "",
                    r#"{"message": ["Another open merge request already exists"]}"#,
                ),
                vec!["409 Conflict", "Another open merge request already exists"],
            ),
            (
                Provider::Gitlab,
                http_response("201 Created", "", r#"{"iid": 3}"#),
                vec!["without web_url"],
            ),
            (
                Provider::Github,
                http_response("201 Created", "", "not json"),
                vec!["without json"],
            ),
        ] {
            let (addr, _) = serve_once(response);
            let body = build_request_body(provider, TITLE, "description", "regslop/x", "main");

            let err = send_to(addr, provider, "/create", &body).expect_err("request to fail");

            let err = format!("{err:#}");
            for expected in expected_in_err {
                assert!(err.contains(expected), "{expected:?} not in {err}");
            }
            assert!(!err.contains(TOKEN), "token leaked into {err}");
        }
    }

    #[test]
    fn send_create_request_does_not_follow_redirects() {
        let other_host = TcpListener::bind("127.0.0.1:0").expect("to bind a local port");
        let other_addr = other_host
            .local_addr()
            .expect("listener to have an address");
        let (addr, _) = serve_once(http_response(
            "307 Temporary Redirect",
            &format!("Location: http://{other_addr}/create\r\n"),
            "",
        ));
        let body = build_request_body(Provider::Github, TITLE, "description", "regslop/x", "main");

        let err = send_to(addr, Provider::Github, "/create", &body).expect_err("redirect to fail");

        assert!(err.to_string().contains("307"), "{err}");
        assert!(
            err.to_string().contains("redirects are not followed"),
            "{err}"
        );
        other_host
            .set_nonblocking(true)
            .expect("to make the listener non-blocking");
        assert!(
            other_host
                .accept()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock),
            "the redirect target must not be contacted"
        );
    }

    #[test]
    fn run_ok_does_nothing_when_disabled() {
        let dir = tempfile::tempdir().expect("to create a temp dir");
        use figment::providers::Format;
        let config: GitConfig = figment::Figment::from(figment::providers::Toml::string(
            r#"
            provider = "github"
            base_url = "https://github.com"
            in_repos = []
            out_repo = { repository_path = "org/docs" }
            open_pull_request = false
            "#,
        ))
        .extract()
        .expect("config to deserialize");
        let not_a_repo = dir.path().join("missing");

        run(&config, &not_a_repo).expect("disabled publish to succeed without a repository");

        assert!(!not_a_repo.exists());
    }
}
