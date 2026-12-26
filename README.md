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

**Environment variables.** Every config value can also be set via an environment variable, which overrides the config file. The name is `REGSLOP_` followed by the TOML path in upper case, with `__` (two underscores) between table and key:

```sh
REGSLOP_GIT__TOKEN="..."           # [git] token, required
REGSLOP_BEDROCK__TOKEN="..."       # [bedrock] token, required
REGSLOP_BEDROCK__MAX_ITERATIONS=64 # [bedrock] max_iterations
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

**Config only.** You can also mount just the config file, read-only. The sandbox then lives inside the container and is **deleted when the container exits**. The same goes for the transcript. This is only useful when regslop pushes its results by itself, see [Merge requests](#merge-requests):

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

## Merge requests

With `enabled = true` in `[git.merge_request]`, regslop commits the changes in `out_repo` after a successful run, pushes them and opens a merge request (a pull request on GitHub). It is off by default.

```toml
[git]
# target_branch is optional, the default is the branch that was cloned
out_repo = { repository_path = "example-org/docs", source_branch = "main", target_branch = "main", writable_paths = ["documents", "REGULATORY_STATUS_REPORT.md"] }

[git.merge_request]
enabled = true                            # default: false
branch_prefix = "regslop/update-"         # default
draft = true                              # default
title = "Update regulatory documentation" # default
```

- **`writable_paths` is required.** It lists the only files and directories in `out_repo` that the model may change, relative to the root of the repository. They must exist, except for a file with an extension such as `REGULATORY_STATUS_REPORT.md`, which the run can create in an existing directory. Changes anywhere else are refused and never pushed. Without merge requests it is optional, but still recommended.
- **CI and git configuration can never be changed**, even in a writable path: `.gitlab-ci.yml`, `.gitlab/`, `.github/`, `Jenkinsfile`, `.gitattributes` and similar files. This list can't cover everything a pipeline runs, that is what `writable_paths` is for.
- **Every run opens its own merge request.** A run that changes something pushes a new branch, `branch_prefix` plus a UTC timestamp, e.g. `regslop/update-20260131-235959`. Existing branches are never overwritten.
- Every run starts from `source_branch`, not from earlier merge requests that are still open. Close outdated ones by hand, otherwise they pile up and may conflict with each other.
- If the run fails, nothing is pushed. If nothing changed, no merge request is opened.
- If `source_branch` is a tag, `target_branch` is required.
- GitHub doesn't offer draft pull requests for every private repository, depending on the plan. Set `draft = false` there.

> **Model output is pushed without review.** Everything the model writes in `writable_paths` is pushed before a human sees it, and `draft = true` doesn't change that. The model reads untrusted text from your repositories, so a prompt injection there can influence what it writes:
>
> - **It can trigger CI.** The push and the merge request can start pipelines. If they run a file the model changed, its code runs with access to the runners and any secrets available to those pipelines. So never list a path in `writable_paths` that contains something a pipeline runs or loads, e.g. build scripts, Makefiles, included CI files or a `conf.py` for Sphinx.
> - **It can expose source code.** Contents of `in_repos`, including committed secrets, can end up in the pushed branch. Only enable this if everyone who can read `out_repo` may also see the source repositories.

**Token permissions.** The `[git]` token also needs write access to `out_repo`:

- GitHub, fine-grained token: "Contents" and "Pull requests", both read and write. Classic token: `repo`.
- GitLab: the scopes `api` and `write_repository`, with at least the Developer role.

## Log and transcript

regslop prints a concise log to stdout: per iteration the model's text, each tool call with a short preview of its result, the stop reason, token usage and latency, and a summary at the end. Errors and warnings go to stderr. Prompts and full file contents are not printed, which keeps CI logs short and readable.

The complete conversation is written to `./regslop_transcript.json` in the working directory, next to the sandbox (with Docker: `/work/regslop_transcript.json`, i.e. next to your config when you mount a working directory). It is rewritten after every iteration, so it is also there after a crash or an abort, and it is replaced on the next run. It contains:

- `request`: the latest request in the Bedrock Converse wire format, i.e. system prompt, tool definitions and all messages including the tool results,
- `responses`: every response body as received, in order, including stop reason, usage and the model's final answer. A body that isn't valid JSON is kept as a string.

The transcript contains your prompts and the contents of every file the model read or wrote, so treat it like the repositories themselves. It is kept outside `regslop_sandbox` on purpose: the model's file tools are restricted to the sandbox, so the model can't read or overwrite it.

## Disclaimer

This is a work in progress at best. There are lots of TODOs, some of them load-bearing. If you run it anyway, that's on you (and probably on CI).

I do intend to keep working on this, assuming I can find the time. Which, judging by how this project started, depends mostly on how good the weather is on my next holiday.
