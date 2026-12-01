use std::path::Path;
use std::path::PathBuf;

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
mod tools;
mod util;

const SANDBOX_ROOT: &str = "./regslop_sandbox";
const SANDBOX_IN: &str = "in";
const SANDBOX_OUT: &str = "out";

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

fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let config = load_config(&args.config)?;

    let sandbox = util::prepare_sandbox(SANDBOX_ROOT, SANDBOX_IN, SANDBOX_OUT)?;
    clone_repos(&config.git, &sandbox)?;

    harness::run(&sandbox.root, &config.bedrock)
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
