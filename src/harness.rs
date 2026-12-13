use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use reqwest::blocking::Client;

use crate::BedrockConfig;
use crate::converse;
use crate::log;
use crate::tools;
use crate::transcript::Transcript;

const PARSE_ERROR_BODY_MAX_CHARS: usize = 2000;

fn build_request_url(base: &str, model: &str) -> String {
    format!("{base}/model/{model}/converse")
}

fn build_request(
    system_prompt: &str,
    messages: Vec<converse::Message>,
    max_tokens: u32,
    temperature: Option<f32>,
) -> converse::Request {
    let tools = tools::get_all()
        .into_iter()
        .map(|(name, tool)| {
            converse::Tool::ToolSpec(converse::ToolSpec {
                name,
                description: tool.description,
                input_schema: converse::InputSchema::Json(tool.schema),
            })
        })
        .collect::<Vec<converse::Tool>>();
    converse::Request {
        additional_model_request_fields: None,
        inference_config: Some(converse::InferenceConfig {
            max_tokens: Some(max_tokens),
            temperature,
            top_p: None,
            stop_sequences: Vec::new(),
        }),
        system: vec![converse::SystemBlock::Text(system_prompt.to_string())],
        messages,
        tool_config: Some(converse::ToolConfig {
            tools,
            tool_choice: None,
        }),
    }
}

fn ensure_is_success_response(
    response: reqwest::blocking::Response,
) -> anyhow::Result<reqwest::blocking::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let error_type = response
        .headers()
        .get("x-amzn-errortype")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(':').next())
        .unwrap_or("unknown error type")
        .to_owned();
    let body = response
        .text()
        .unwrap_or_else(|e| format!("failed to read response body: {e}"));
    anyhow::bail!("request failed with: {status} - {error_type} - {body}");
}

fn validate_response_message(message: &converse::Message) -> anyhow::Result<()> {
    if message.role != converse::Role::Assistant {
        anyhow::bail!("response message has wrong role: {message:?}")
    }
    for content in &message.content {
        match content {
            converse::ContentBlock::Text(_)
            | converse::ContentBlock::ToolUse(_)
            | converse::ContentBlock::CachePoint(_) => {}
            converse::ContentBlock::ToolResult(result) => anyhow::bail!(
                "assistant message contains a toolResult for tool_use_id '{}', only the harness sends tool results",
                result.tool_use_id
            ),
            converse::ContentBlock::ReasoningContent(reasoning) => {
                warn_if_reasoning_is_unknown(reasoning);
            }
            converse::ContentBlock::Unknown(u) => {
                if u.get("toolUse").is_some() {
                    anyhow::bail!("failed to parse toolUse: {u}");
                }
                eprintln!(
                    "WARN: content block is unknown {}",
                    log::escape_untrusted(&u.to_string())
                );
            }
        }
    }
    Ok(())
}

fn warn_if_reasoning_is_unknown(reasoning: &converse::Reasoning) {
    if let converse::Reasoning::Unknown(u) = reasoning {
        eprintln!(
            "WARN: reasoning is unknown {}",
            log::escape_untrusted(&u.to_string())
        );
    }
}

// prints the message block by block and runs each tool right after its call is printed, so every
// call is followed by its result in the log
fn run_tool_uses(
    sandbox_root: &Path,
    message: &converse::Message,
    stats: &mut log::RunStats,
) -> anyhow::Result<Vec<converse::ContentBlock>> {
    let mut tool_results = Vec::new();
    for content in &message.content {
        print_content_block(content);
        if let converse::ContentBlock::ToolUse(tool_use) = content {
            let result = run_tool_use(sandbox_root, tool_use);
            stats.record_tool_result(&tool_use.name, result.status);
            println!("{}", log::format_tool_result(&result));
            tool_results.push(converse::ContentBlock::ToolResult(result));
        }
    }
    if tool_results.is_empty() {
        anyhow::bail!(
            "stop reason is tool use, but the message contains no toolUse block: {:?}",
            message.content
        );
    }
    Ok(tool_results)
}

fn run_tool_use(sandbox_root: &Path, tool_use: &converse::ToolUse) -> converse::ToolResult {
    let (text, status) = match tools::run(sandbox_root, &tool_use.name, tool_use.input.clone()) {
        Ok(output) => (output, converse::ToolStatus::Success),
        Err(e) => (format!("{e:#}"), converse::ToolStatus::Error),
    };
    converse::ToolResult {
        tool_use_id: tool_use.tool_use_id.clone(),
        content: vec![converse::ToolResultContent::Text(text)],
        status: Some(status),
    }
}

fn print_content_block(content: &converse::ContentBlock) {
    if let Some(formatted) = log::format_content_block(content) {
        println!("{formatted}");
    }
}

fn print_message(message: &converse::Message) {
    for content in &message.content {
        print_content_block(content);
    }
}

fn send_request(
    client: &Client,
    request_url: &str,
    token: &str,
    request: &converse::Request,
) -> anyhow::Result<String> {
    let http_response = client
        .post(request_url)
        .bearer_auth(token)
        .json(request)
        .send()?;
    let http_response = ensure_is_success_response(http_response)?;
    http_response
        .text()
        .context("failed to read the response body")
}

// parsed from text instead of with reqwest's json(), so a body that doesn't match can be shown
fn parse_response(body: &str, transcript_path: &Path) -> anyhow::Result<converse::Response> {
    serde_json::from_str(body).with_context(|| {
        format!(
            "failed to parse the response body (full body in {}): {}",
            transcript_path.display(),
            log::shorten(body, PARSE_ERROR_BODY_MAX_CHARS)
        )
    })
}

// the transcript is for debugging, a failed write (e.g. disk full) must not end a paid-for run
fn write_transcript(transcript: &Transcript, request: &converse::Request) {
    if let Err(e) = transcript.write(request) {
        eprintln!("WARN: failed to write the transcript: {e:#}");
    }
}

pub(crate) fn run(
    sandbox_root: &Path,
    transcript_path: &Path,
    bedrock_config: &BedrockConfig,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let mut stats = log::RunStats::default();
    let result = run_loop(sandbox_root, transcript_path, bedrock_config, &mut stats);
    // also after an error, the summary tells how far the run got and what it cost
    println!("\n{}", log::format_summary(&stats, started.elapsed()));
    result
}

fn run_loop(
    sandbox_root: &Path,
    transcript_path: &Path,
    bedrock_config: &BedrockConfig,
    stats: &mut log::RunStats,
) -> anyhow::Result<()> {
    let client = Client::builder()
        .timeout(Duration::from_mins(bedrock_config.client_timeout_mins))
        .build()?;

    let request_url = build_request_url(&bedrock_config.base_url, &bedrock_config.model);
    let task_message = converse::Message {
        role: converse::Role::User,
        content: vec![converse::ContentBlock::Text(
            bedrock_config.task_prompt.clone(),
        )],
    };
    let mut request = build_request(
        &bedrock_config.system_prompt,
        vec![task_message],
        bedrock_config.max_tokens,
        bedrock_config.temperature,
    );

    let mut transcript = Transcript::new(transcript_path);
    // fails here, before the first paid request, if the file can't be written at all. this also
    // replaces the transcript of a previous run
    transcript
        .write(&request)
        .context("failed to write the transcript")?;
    println!(
        "{}",
        log::format_start(
            &bedrock_config.model,
            bedrock_config.max_iterations,
            &bedrock_config.system_prompt,
            &bedrock_config.task_prompt,
            &transcript.path().display().to_string(),
        )
    );

    for i in 0..bedrock_config.max_iterations {
        stats.start_iteration();
        println!(
            "\n{}",
            log::format_iteration_header(i, bedrock_config.max_iterations)
        );

        let body = send_request(&client, &request_url, &bedrock_config.token, &request)?;
        transcript.record_response(&body);
        write_transcript(&transcript, &request);

        let response = parse_response(&body, transcript.path())?;
        stats.record_usage(&response.usage);
        println!("{}", log::format_response_stats(&response));
        let message_from_response = response.output.into_message()?;
        validate_response_message(&message_from_response)?;
        let tool_results = match response.stop_reason {
            converse::StopReason::EndTurn => {
                print_message(&message_from_response);
                return Ok(());
            }
            converse::StopReason::ToolUse => {
                run_tool_uses(sandbox_root, &message_from_response, stats)?
            }
            _ => {
                print_message(&message_from_response);
                anyhow::bail!(
                    "not implemented StopReason: {}",
                    response.stop_reason.as_str()
                );
            }
        };
        request.messages.push(message_from_response);
        request.messages.push(converse::Message {
            role: converse::Role::User,
            content: tool_results,
        });
        write_transcript(&transcript, &request);
    }

    anyhow::bail!(
        "model did not end its turn within {} iterations, the task is likely unfinished",
        bedrock_config.max_iterations
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_response_ok() {
        let body = r#"{
            "output": {"message": {"role": "assistant", "content": [{"text": "done"}]}},
            "stopReason": "end_turn",
            "usage": {"inputTokens": 10, "outputTokens": 2, "totalTokens": 12},
            "metrics": {"latencyMs": 100}
        }"#;

        let response =
            parse_response(body, Path::new("transcript.json")).expect("response to parse");

        assert_eq!(response.stop_reason, converse::StopReason::EndTurn);
        assert_eq!(response.usage.total_tokens, 12);
    }

    #[test]
    fn parse_response_err_shows_the_body() {
        let long_body = format!(r#"{{"message": "{}"}}"#, "ä".repeat(5000));
        let cases = [
            (
                r#"{"message": "throttled"}"#.to_string(),
                r#"{"message": "throttled"}"#,
            ),
            (
                "<html>bad gateway</html>".to_string(),
                "<html>bad gateway</html>",
            ),
            // cut to a readable length, on a char boundary
            (long_body, "ääää…"),
        ];
        for (body, expected) in cases {
            let err =
                parse_response(&body, Path::new("transcript.json")).expect_err("parsing to fail");

            let err = format!("{err:#}");
            assert!(err.contains(expected), "expected '{expected}' in: {err}");
            assert!(err.contains("full body in transcript.json"), "{err}");
            assert!(err.chars().count() < 2500, "error not shortened: {err}");
        }
    }
}
