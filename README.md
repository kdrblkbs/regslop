# regslop

regulatory slop generator

This project implements a rather simple agentic loop to automate regulatory work. And of course it produces high-quality, pristine documents, not just slop.

## Why?

Well, you might ask: "WTF is wrong with you? Why don't you just use an existing harness? There are plenty to choose from."

First of all, I wrote this on holiday, and I don't need to justify how I spend my free time. Sure, I could be out there in a foreign country, wandering through old towns, eating great food, watching the sunset by the sea. Or I could stay inside my Airbnb and write Rust. Honestly, it's a no-brainer, right?

But to be fair, and to get back to your question: I asked myself the same thing, and it was explained to me that the agent could break out (this is meant to run in CI, if you dare). That's plausible. Likely, even. And once it breaks out, it'll probably become Skynet and so on...

By the way, that's why I'm always nice and friendly to AI.

That should answer all questions. :)

## Running with Docker

### Build the image

```sh
docker build -t regslop:dev .
```

### Run the container

regslop reads its config from `./regslop_config.toml` in its working directory and writes everything it produces into `./regslop_sandbox`, plus the transcript `./regslop_transcript.json` (see [Log and transcript](#log-and-transcript)). Inside the container, the working directory is `/work`. To use a different config file, pass its path with `-c`/`--config`.

Adjust `regslop_config.toml` to your repositories and prompts. The two required tokens can be set either in the file (`token` in `[git]` and in `[bedrock]`) or as environment variables, see below.

**Source repository folders.** Each entry in `in_repos` is cloned into `regslop_sandbox/in/<name>`, where `<name>` is the last segment of `repository_path` (`example-org/inventory-service` goes to `in/inventory-service`). These are the paths your task prompt refers to. If two entries end up with the same name, e.g. `team-a/backend` and `team-b/backend`, or the same repository on two branches, set `local_name` on one of them; otherwise regslop refuses to start. Names are compared case-insensitively.

```toml
in_repos = [
    { repository_path = "team-a/backend" },                           # in/backend
    { repository_path = "team-b/backend", local_name = "backend-b" }, # in/backend-b
]
```

**Results and pull requests.** After a successful run, regslop commits everything the model changed in `out/<name>`, pushes it to a new branch `regslop/<UTC timestamp>` (e.g. `regslop/20261213-153012`) and opens a **draft** pull request (GitHub) or draft merge request (GitLab) into the branch the out repo was cloned from, i.e. its `source_branch` or the default branch. The link is printed at the end. Nothing is pushed when the run fails (e.g. the model doesn't finish within `max_iterations`), and nothing is committed when the model changed nothing. The commit is authored by `regslop` with the email `commit_email` (default `regslop@noreply.invalid`), independent of your git config, and unsigned.

If `out_repo.status_report` is set and the run wrote that file, it becomes the description of the pull request (cut off at 65536 characters); otherwise the description is a short generic text. The report is model output, so it is shown verbatim as a code block: rendered as Markdown, it could mention people, reference issues or, on GitLab, run quick actions like `/ready` or `/assign` with the token's permissions. Set it to the status report path your task prompt asks for, relative to the out repo:

```toml
[git]
open_pull_request = true # default; false leaves the changes uncommitted in the sandbox
# commit_email = "regslop@noreply.invalid"

[git.out_repo]
repository_path = "example-org/inventory-regulatory"
source_branch = "main"
status_report = "documents/test-concept/REGULATORY_STATUS_REPORT.md"
```

For local runs where you just want to look at the results, set `open_pull_request = false` (or `REGSLOP_GIT__OPEN_PULL_REQUEST=false`). The token then only needs read access.

**Token permissions.** The same `[git] token` is used for cloning, pushing and the API:

- GitHub: a fine-grained personal access token (or GitHub App token) with access to all repositories in the config, with *Contents: Read and write* and *Pull requests: Read and write* on the out repo (read-only *Contents* is enough for the source repos). For a classic token, the `repo` scope. Note that GitHub only allows draft pull requests in public repositories and on paid plans for private ones; on GitHub Free, creating the pull request fails for private repositories.
- GitLab: a personal, group or project access token with the `api` scope and at least the *Developer* role on the out repo (`read_repository` is enough for the source repos, but one token has to cover all of them, so in practice `api`).

**What regslop refuses to push.** The model's output is untrusted: anything in the source repositories can try to steer it (prompt injection). Pushing a branch can start CI right away, e.g. GitHub Actions `push` workflows run from the pushed branch with the repository's secrets, before anyone looks at the pull request. So regslop refuses to commit and push, and stops with an error listing the offending paths, if the changes add, modify, delete or rename anything

- named `.git`, `.gitmodules`, `.gitattributes`, `.github`, `.gitlab` or `.gitlab-ci.yml`, or after the configuration of a third-party CI service that builds pushed branches: `.circleci`, `.travis.yml`, `azure-pipelines.yml`, `.azure-pipelines`, `Jenkinsfile`, `.buildkite`, `.drone.yml`, `appveyor.yml` or `.appveyor.yml` (in any directory, case-insensitive), or
- that is not a regular file, e.g. a symlink or a submodule.

This is defense in depth, not a sandbox for CI. Running your pipeline on the pull request is fine, e.g. to check the generated PDFs, but it processes model-written content: build scripts, templates, filters, even raw LaTeX in Markdown can run code in the pipeline. Make sure pipelines for `regslop/` branches and their pull requests can't access secrets or internal networks, and protect your target branch.

**Environment variables.** Every config value can also be set via an environment variable, which overrides the config file. The name is `REGSLOP_` followed by the TOML path in upper case, with `__` (two underscores) between table and key:

```sh
REGSLOP_GIT__TOKEN="..."             # [git] token, required
REGSLOP_BEDROCK__TOKEN="..."         # [bedrock] token, required
REGSLOP_BEDROCK__MAX_ITERATIONS=64   # [bedrock] max_iterations
REGSLOP_GIT__OPEN_PULL_REQUEST=false # [git] open_pull_request
```

Every environment variable starting with `REGSLOP_` is read as config, so one that matches no config key (e.g. a typo like `REGSLOP_GIT_TOKEN` with a single underscore) stops regslop with an error. Don't use the `REGSLOP_` prefix for anything else.

Lists such as `in_repos` can only be replaced as a whole, using TOML inline syntax, e.g. `REGSLOP_GIT__IN_REPOS='[{ repository_path = "org/repo", source_branch = "main" }]'`. An env var can override a value but not remove it; to drop an optional value such as `temperature`, edit the file.

With Docker, pass them with `-e`, e.g. `-e REGSLOP_GIT__TOKEN`. Without a value, Docker takes the value from your shell.

**Recommended: mount a working directory.** Put `regslop_config.toml` into a directory and mount that directory as `/work`. The sandbox with the results then ends up next to the config on your machine:

```sh
docker run --rm \
  --user "$(id -u):$(id -g)" \
  -e REGSLOP_GIT__TOKEN -e REGSLOP_BEDROCK__TOKEN \
  -v "$PWD:/work" \
  regslop:dev
# results:    ./regslop_sandbox/out/
# transcript: ./regslop_transcript.json
```

- `-v "$PWD:/work"` makes the current directory available inside the container as `/work`.
- `--user "$(id -u):$(id -g)"` runs the container as your user so it can write to that directory. The files it creates will be owned by you, not by root.
- `--rm` deletes the container after it exits. Your files are safe because they live in the mounted directory.

**Config only.** You can also mount just the config file, read-only. The sandbox and the transcript then live inside the container and are **deleted when the container exits**, so the pushed branch and the pull request are all that's left of the run. Don't combine this with `open_pull_request = false`, the results would be lost:

```sh
docker run --rm \
  -e REGSLOP_GIT__TOKEN -e REGSLOP_BEDROCK__TOKEN \
  -v "$PWD/regslop_config.toml:/work/regslop_config.toml:ro" \
  regslop:dev
```

**Custom config path.** Arguments after the image name are passed to regslop, so you can point it at a config somewhere else, e.g. a read-only secrets mount:

```sh
docker run --rm \
  --user "$(id -u):$(id -g)" \
  -v "$PWD:/work" \
  -v "$HOME/.config/regslop/prod.toml:/config/regslop.toml:ro" \
  regslop:dev --config /config/regslop.toml
```

Run `regslop --help` for all options.

> **Never mount a directory at `/work/regslop_sandbox`.** On every run regslop deletes that directory recursively. If it is a mount, regslop first **deletes everything inside the mounted directory on your machine** and only then fails, because the mount point itself can't be removed.

## Log and transcript

regslop prints a concise log to stdout: per iteration the model's text, each tool call with a short preview of its result, the stop reason, token usage and latency, and a summary at the end. Errors and warnings go to stderr. Prompts and full file contents are not printed, which keeps CI logs short and readable.

The complete conversation is written to `./regslop_transcript.json` in the working directory, next to the sandbox (with Docker: `/work/regslop_transcript.json`, i.e. next to your config when you mount a working directory). It is rewritten after every iteration, so it is also there after a crash or an abort, and it is replaced on the next run. It contains:

- `request`: the latest request in the Bedrock Converse wire format, i.e. system prompt, tool definitions and all messages including the tool results,
- `responses`: every response body as received, in order, including stop reason, usage and the model's final answer. A body that isn't valid JSON is kept as a string.

The transcript contains your prompts and the contents of every file the model read or wrote, so treat it like the repositories themselves. It is kept outside `regslop_sandbox` on purpose: the model's file tools are restricted to the sandbox, so the model can't read or overwrite it.

## Disclaimer

This is a work in progress at best. There are lots of TODOs, some of them load-bearing. If you run it anyway, that's on you (and probably on CI).

I do intend to keep working on this, assuming I can find the time. Which, judging by how this project started, depends mostly on how good the weather is on my next holiday.
