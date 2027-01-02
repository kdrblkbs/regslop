//! Opens a merge request (GitHub: pull request) with the changes of a run.

use std::path::Path;

use anyhow::Context;
use reqwest::Url;
use reqwest::blocking::Client;
use reqwest::blocking::ClientBuilder;
use reqwest::blocking::RequestBuilder;
use serde_json::Value;
use serde_json::json;

use crate::git;
use crate::git::GitConfig;
use crate::git::Provider;
use crate::log;

// fixed on purpose: model output in here could mention people or trigger GitLab quick actions
const DESCRIPTION: &str = "\
regslop wrote these changes and nobody has reviewed them yet. Hidden instructions in one of the \
repositories may have influenced them.

1. Read the diff first, not the rendered files: opening those loads images, and an image URL can \
send data to another server.
2. Look for new links, images, HTML and raw LaTeX.
3. Check claims against the source code, above all about tests, results and approvals.
4. Only then open the rendered files and start manual jobs, e.g. one that builds a PDF.
";
const ERROR_BODY_MAX_CHARS: usize = 2000;

struct MergeRequest<'a> {
    branch: &'a str,
    target_branch: &'a str,
    title: &'a str,
    draft: bool,
}

/// Commits and pushes the changes in the clone of `out_repo` to a new branch and opens a merge
/// request for it.
pub(crate) fn publish(config: &GitConfig, out_dir: &Path) -> anyhow::Result<()> {
    let Some(pushed) = git::commit_and_push(config, out_dir)
        .context("failed to push the changes, they are still in the sandbox")?
    else {
        println!("\nno changes, no merge request opened");
        return Ok(());
    };
    let repository_path = &config.out_repo.repository_path;
    let branch = &pushed.branch;
    println!(
        "\npushed changes in {} file(s) to branch {branch} of {repository_path}",
        pushed.changed_files
    );

    let merge_request = MergeRequest {
        branch,
        target_branch: &pushed.target_branch,
        title: &config.merge_request.title,
        draft: config.merge_request.draft,
    };
    let url = endpoint(config.provider, &config.base_url, repository_path)
        .and_then(|endpoint| {
            let client = client_builder().build()?;
            open(
                &client,
                config.provider,
                &endpoint,
                &config.token,
                &merge_request,
            )
        })
        .with_context(|| {
            format!(
                "the changes are pushed to branch {branch:?} of {repository_path:?}, but there may \
                 be no merge request for them, open it by hand if needed"
            )
        })?;
    println!("merge request: {}", log::escape_untrusted(&url));
    Ok(())
}

fn client_builder() -> ClientBuilder {
    // same rule as for git: the token is never sent to another url
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        // GitHub rejects requests without a user agent
        .user_agent("regslop")
}

/// the url that creates merge requests
fn endpoint(provider: Provider, base_url: &str, repository_path: &str) -> anyhow::Result<Url> {
    let base = git::parse_https_base_url(base_url)?;
    let url = match provider {
        Provider::Github => {
            let api = if base.host_str() == Some("github.com") {
                Url::parse("https://api.github.com/")?
            } else {
                // GitHub Enterprise Server
                base.join("api/v3/")?
            };
            api.join(&format!("repos/{repository_path}/pulls"))?
        }
        Provider::Gitlab => {
            // '/' is the only char in a validated repository_path that needs encoding
            let project = repository_path.replace('/', "%2F");
            base.join(&format!("api/v4/projects/{project}/merge_requests"))?
        }
    };
    Ok(url)
}

/// Returns the web url of the merge request.
fn open(
    client: &Client,
    provider: Provider,
    endpoint: &Url,
    token: &str,
    merge_request: &MergeRequest,
) -> anyhow::Result<String> {
    let body = create_body(provider, merge_request);
    let created = send(client.post(endpoint.clone()).json(&body), provider, token)
        .context("failed to open the merge request")?;
    web_url(provider, &created)
}

fn create_body(provider: Provider, merge_request: &MergeRequest) -> Value {
    let MergeRequest {
        branch,
        target_branch,
        title,
        draft,
    } = merge_request;
    match provider {
        Provider::Github => json!({
            "title": title,
            "body": DESCRIPTION,
            "head": branch,
            "base": target_branch,
            "draft": draft,
        }),
        Provider::Gitlab => {
            // GitLab has no draft field, the title prefix makes it a draft
            let prefix = if *draft { "Draft: " } else { "" };
            json!({
                "title": format!("{prefix}{title}"),
                "description": DESCRIPTION,
                "source_branch": branch,
                "target_branch": target_branch,
            })
        }
    }
}

fn web_url(provider: Provider, merge_request: &Value) -> anyhow::Result<String> {
    let field = match provider {
        Provider::Github => "html_url",
        Provider::Gitlab => "web_url",
    };
    merge_request[field]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("the response has no {field}"))
}

fn send(request: RequestBuilder, provider: Provider, token: &str) -> anyhow::Result<Value> {
    let request = match provider {
        Provider::Github => request
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28"),
        Provider::Gitlab => request,
    };
    let response = request.bearer_auth(token).send()?;
    let status = response.status();
    let body = response
        .text()
        .context("failed to read the response body")?;
    let shortened = || log::shorten(&body, ERROR_BODY_MAX_CHARS);
    anyhow::ensure!(
        !status.is_redirection(),
        "the server answered with a redirect ({status}), which is not followed so that the token \
         is never sent elsewhere. the repository may have moved or been renamed, update \
         repository_path or base_url"
    );
    anyhow::ensure!(
        status.is_success(),
        "request failed with: {status} - {}",
        shortened()
    );
    serde_json::from_str(&body)
        .with_context(|| format!("failed to parse the response body: {}", shortened()))
}

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::io::BufReader;
    use std::io::Read;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::mpsc;

    use super::*;

    const MERGE_REQUEST: MergeRequest = MergeRequest {
        branch: "regslop/update-20260131-235959",
        target_branch: "main",
        title: "Update docs",
        draft: true,
    };

    struct Received {
        head: String,
        body: String,
    }

    /// answers one connection per response, in order, and hands out the received requests
    fn spawn_server(responses: Vec<String>) -> (Url, mpsc::Receiver<Received>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("to bind a local port");
        let addr = listener.local_addr().expect("listener to have an address");
        let (sender, receiver) = mpsc::channel();
        // detached: the thread ends with the test process
        std::thread::spawn(move || {
            for response in responses {
                let (stream, _) = listener.accept().expect("to accept a connection");
                let mut reader = BufReader::new(stream);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    let read = reader.read_line(&mut head).expect("to read the head");
                    assert_ne!(read, 0, "connection closed early");
                }
                let length = head
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("to read the body");
                let body = String::from_utf8(body).expect("body to be UTF-8");
                let _ = sender.send(Received { head, body });
                reader
                    .get_mut()
                    .write_all(response.as_bytes())
                    .expect("to write the response");
            }
        });
        let url = Url::parse(&format!("http://{addr}/requests")).expect("valid url");
        (url, receiver)
    }

    fn response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn call(provider: Provider, endpoint: &Url) -> anyhow::Result<String> {
        // no_proxy: a proxy of the developer's machine can't reach the test server
        let client = client_builder().no_proxy().build().expect("client");
        open(&client, provider, endpoint, "secret", &MERGE_REQUEST)
    }

    #[test]
    fn endpoint_ok() {
        for (provider, base_url, expected) in [
            (
                Provider::Github,
                "https://github.com",
                "https://api.github.com/repos/group/docs/pulls",
            ),
            (
                Provider::Github,
                "https://github.example.com/",
                "https://github.example.com/api/v3/repos/group/docs/pulls",
            ),
            (
                Provider::Gitlab,
                "https://gitlab.com",
                "https://gitlab.com/api/v4/projects/group%2Fdocs/merge_requests",
            ),
            (
                Provider::Gitlab,
                "https://example.com:8443/gitlab",
                "https://example.com:8443/gitlab/api/v4/projects/group%2Fdocs/merge_requests",
            ),
        ] {
            let url = endpoint(provider, base_url, "group/docs").expect("valid endpoint");
            assert_eq!(url.as_str(), expected);
        }
    }

    #[test]
    fn endpoint_err_when_not_https() {
        assert!(endpoint(Provider::Gitlab, "http://gitlab.com", "group/docs").is_err());
    }

    #[test]
    fn create_body_ok() {
        assert_eq!(
            create_body(Provider::Github, &MERGE_REQUEST),
            json!({
                "title": "Update docs",
                "body": DESCRIPTION,
                "head": "regslop/update-20260131-235959",
                "base": "main",
                "draft": true,
            })
        );
        assert_eq!(
            create_body(Provider::Gitlab, &MERGE_REQUEST),
            json!({
                "title": "Draft: Update docs",
                "description": DESCRIPTION,
                "source_branch": "regslop/update-20260131-235959",
                "target_branch": "main",
            })
        );
        let ready = MergeRequest {
            draft: false,
            ..MERGE_REQUEST
        };
        assert_eq!(create_body(Provider::Github, &ready)["draft"], false);
        assert_eq!(
            create_body(Provider::Gitlab, &ready)["title"],
            "Update docs"
        );
    }

    #[test]
    fn open_ok() {
        for (provider, created) in [
            (Provider::Github, r#"{"html_url": "https://x/2"}"#),
            (Provider::Gitlab, r#"{"web_url": "https://x/2"}"#),
        ] {
            let (url, received) = spawn_server(vec![response("201 Created", created)]);

            assert_eq!(call(provider, &url).expect("to succeed"), "https://x/2");

            let create = received.recv().expect("the create request");
            assert!(create.head.starts_with("POST /requests "));
            let head = create.head.to_ascii_lowercase();
            assert!(head.contains("authorization: bearer secret"), "{head}");
            assert!(head.contains("user-agent: regslop"), "{head}");
            let body: Value = serde_json::from_str(&create.body).expect("a json body");
            assert_eq!(body, create_body(provider, &MERGE_REQUEST));
        }
    }

    #[test]
    fn open_err_shows_status_and_body() {
        let (url, _received) = spawn_server(vec![response(
            "422 Unprocessable Entity",
            r#"{"message": "drafts not supported"}"#,
        )]);

        let err = call(Provider::Github, &url).expect_err("to fail");

        let err = format!("{err:#}");
        assert!(err.contains("422"), "{err}");
        assert!(err.contains("drafts not supported"), "{err}");
    }

    #[test]
    fn open_err_does_not_follow_redirects() {
        let (other, other_received) = spawn_server(vec![response("200 OK", "[]")]);
        let (url, _received) = spawn_server(vec![format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: {other}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        )]);

        let err = call(Provider::Gitlab, &url).expect_err("redirect to be refused");

        assert!(format!("{err:#}").contains("redirect"), "{err:#}");
        assert!(
            other_received.try_recv().is_err(),
            "the redirect target must not be contacted"
        );
    }
}
