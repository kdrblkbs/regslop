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

regslop reads its config from `./regslop_config.toml` in its working directory and writes everything it produces into `./regslop_sandbox`. Inside the container, the working directory is `/work`. To use a different config file, pass its path with `-c`/`--config`.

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
# results: ./regslop_sandbox/out/
```

- `-v "$PWD:/work"` makes the current directory available inside the container as `/work`.
- `--user "$(id -u):$(id -g)"` runs the container as your user so it can write to that directory. The files it creates will be owned by you, not by root.
- `--rm` deletes the container after it exits. Your files are safe because they live in the mounted directory.

**Config only.** You can also mount just the config file, read-only. The sandbox then lives inside the container and is **deleted when the container exits**. This is only useful once regslop pushes its results by itself, which it doesn't do yet:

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

## Disclaimer

This is a work in progress at best. There are lots of TODOs, some of them load-bearing. If you run it anyway, that's on you (and probably on CI).

I do intend to keep working on this, assuming I can find the time. Which, judging by how this project started, depends mostly on how good the weather is on my next holiday.
