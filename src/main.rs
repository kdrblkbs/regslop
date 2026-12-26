use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use anyhow::ensure;
use clap::Parser;
use figment::Figment;
use figment::providers::Env;
use figment::providers::Format;
use figment::providers::Toml;
use serde::Deserialize;

mod converse;
mod git;
mod harness;
mod log;
mod merge_request;
mod tools;
mod transcript;
mod util;

const SANDBOX_ROOT: &str = "./regslop_sandbox";
const SANDBOX_IN: &str = "in";
const SANDBOX_OUT: &str = "out";
// next to the sandbox, not inside it: the sandbox root is the root of the model's file tools, and
// the model shouldn't read (or overwrite) its own transcript
const TRANSCRIPT_PATH: &str = "./regslop_transcript.json";

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Args {
    /// Path to the config file
    #[arg(short, long, default_value("./regslop_config.toml"))]
    config: PathBuf,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BedrockConfig {
    max_iterations: usize,
    client_timeout_mins: u64,
    max_tokens: u32,
    temperature: Option<f32>,
    #[serde(default)]
    token: String,
    base_url: String,
    model: String,
    system_prompt: String,
    task_prompt: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    git: git::GitConfig,
    bedrock: BedrockConfig,
}

fn clone_repos(git_config: &git::GitConfig, sandbox: &util::Sandbox) -> anyhow::Result<()> {
    for repo in &git_config.in_repos {
        git::clone(
            git_config,
            &sandbox.in_dir,
            &repo.repository_path,
            repo.source_branch.as_deref(),
            // explicit even without local_name, so the clone ends up exactly where validate
            // checked it. the default is the directory git would pick anyway
            Some(repo.local_name()),
        )?;
    }
    let out_repo = &git_config.out_repo;
    git::clone(
        git_config,
        &sandbox.out_dir,
        &out_repo.repository_path,
        out_repo.source_branch.as_deref(),
        None,
    )
}

fn load_config(config_path: &Path) -> anyhow::Result<Config> {
    let config: Config = Figment::new()
        .merge(Toml::file_exact(config_path))
        .merge(Env::prefixed("REGSLOP_").split("__"))
        .extract()
        .context("failed to load config")?;

    ensure!(
        !config.git.token.trim().is_empty(),
        "git token is empty, set `token` in [git] of the config file or the env var \
         REGSLOP_GIT__TOKEN"
    );
    ensure!(
        !config.bedrock.token.trim().is_empty(),
        "bedrock token is empty, set `token` in [bedrock] of the config file or the env var \
         REGSLOP_BEDROCK__TOKEN"
    );
    config.git.validate().context("invalid [git] config")?;

    Ok(config)
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // errors can carry untrusted text, e.g. a response body or a model's content block.
            // {e:#} puts the whole chain on one line, escape_untrusted keeps it there
            eprintln!("Error: {}", log::escape_untrusted(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

fn run() -> anyhow::Result<()> {
    let args = Args::parse();
    let config = load_config(&args.config)?;

    let mut sandbox = util::prepare_sandbox(SANDBOX_ROOT, SANDBOX_IN, SANDBOX_OUT)?;
    clone_repos(&config.git, &sandbox)?;
    sandbox.writable = git::resolve_writable_paths(&config.git, &sandbox.out_dir)?;
    git::check_symlinks(&config.git, &sandbox.out_dir, &sandbox.writable)?;
    if config.git.merge_request.enabled {
        // before the model run: it costs money, and its results may be lost if publishing fails
        git::check_publish(&config.git, &sandbox.out_dir)
            .context("can't open a merge request after the run")?;
    }

    harness::run(&sandbox, Path::new(TRANSCRIPT_PATH), &config.bedrock)?;

    if config.git.merge_request.enabled {
        merge_request::publish(&config.git, &sandbox.out_dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = include_str!("../regslop_config.toml");

    #[test]
    fn committed_config_deserializes() {
        let config = Figment::from(Toml::string(CONFIG))
            .extract::<Config>()
            .expect("committed config to match the config structs");
        config
            .git
            .validate()
            .expect("committed git config to be valid");
    }
}
