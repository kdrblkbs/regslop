//! The full conversation as a JSON file, for debugging. stdout only gets the concise log, see
//! `log.rs`.
//!
//! The file lives outside the sandbox, so the model's file tools can't read or overwrite it.

use std::fs;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use serde::Serialize;
use serde_json::Value;

use crate::converse;

pub(crate) struct Transcript {
    path: PathBuf,
    responses: Vec<Value>,
}

// the file format. `request` uses the Bedrock wire format, `responses` are the bodies as received
#[derive(Serialize)]
struct TranscriptFile<'a> {
    request: &'a converse::Request,
    responses: &'a [Value],
}

impl Transcript {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            responses: Vec::new(),
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Keeps a response body as JSON, or as a JSON string when it isn't valid JSON, so a response
    /// that fails to parse still ends up in the transcript.
    pub(crate) fn record_response(&mut self, body: &str) {
        let value = serde_json::from_str(body).unwrap_or_else(|_| Value::from(body));
        self.responses.push(value);
    }

    /// Rewrites the whole file with `request` (the latest state of the conversation) and all
    /// responses recorded so far.
    pub(crate) fn write(&self, request: &converse::Request) -> anyhow::Result<()> {
        let json = serde_json::to_vec_pretty(&TranscriptFile {
            request,
            responses: &self.responses,
        })
        .context("failed to serialize the transcript")?;
        // write and rename, so a run killed mid-write leaves the previous version instead of a
        // truncated file
        let tmp_path = tmp_path(&self.path);
        fs::write(&tmp_path, json)
            .with_context(|| format!("failed to write {}", tmp_path.display()))?;
        fs::rename(&tmp_path, &self.path).with_context(|| {
            format!(
                "failed to rename {} to {}",
                tmp_path.display(),
                self.path.display()
            )
        })
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn request(text: &str) -> converse::Request {
        converse::Request {
            system: vec![converse::SystemBlock::Text("system prompt".to_string())],
            messages: vec![converse::Message {
                role: converse::Role::User,
                content: vec![converse::ContentBlock::Text(text.to_string())],
            }],
            ..Default::default()
        }
    }

    fn read_json(path: &Path) -> Value {
        let text = fs::read_to_string(path).expect("to read the transcript");
        serde_json::from_str(&text).expect("the transcript to be valid json")
    }

    #[test]
    fn write_ok_with_request_and_responses() {
        let tmp = tempfile::tempdir().expect("to create a temp dir");
        let path = tmp.path().join("transcript.json");
        let mut transcript = Transcript::new(&path);
        transcript.record_response(r#"{"stopReason": "end_turn"}"#);

        transcript
            .write(&request("task"))
            .expect("write to succeed");

        assert_eq!(
            read_json(&path),
            json!({
                "request": {
                    "system": [{"text": "system prompt"}],
                    "messages": [{"role": "user", "content": [{"text": "task"}]}],
                },
                "responses": [{"stopReason": "end_turn"}],
            })
        );
        assert!(
            !tmp_path(&path).exists(),
            "the temp file to be renamed to the transcript"
        );
    }

    #[test]
    fn write_ok_keeps_invalid_json_as_string() {
        let tmp = tempfile::tempdir().expect("to create a temp dir");
        let path = tmp.path().join("transcript.json");
        let mut transcript = Transcript::new(&path);
        transcript.record_response("<html>bad gateway</html>");

        transcript
            .write(&request("task"))
            .expect("write to succeed");

        assert_eq!(
            read_json(&path)["responses"],
            json!(["<html>bad gateway</html>"])
        );
    }

    #[test]
    fn write_ok_replaces_previous_file() {
        let tmp = tempfile::tempdir().expect("to create a temp dir");
        let path = tmp.path().join("transcript.json");
        fs::write(&path, "left over from a previous run").expect("to create the old file");
        let mut transcript = Transcript::new(&path);

        transcript
            .write(&request("first"))
            .expect("first write to succeed");
        transcript.record_response(r#"{"n": 1}"#);
        transcript.record_response(r#"{"n": 2}"#);
        transcript
            .write(&request("second"))
            .expect("second write to succeed");

        let json = read_json(&path);
        assert_eq!(
            json["request"]["messages"][0]["content"][0]["text"],
            "second"
        );
        assert_eq!(json["responses"], json!([{"n": 1}, {"n": 2}]));
    }

    #[test]
    fn write_err_when_dir_is_missing() {
        let tmp = tempfile::tempdir().expect("to create a temp dir");
        let transcript = Transcript::new(tmp.path().join("missing/transcript.json"));

        let err = transcript
            .write(&request("task"))
            .expect_err("write to fail");

        assert!(
            err.to_string().contains("missing/transcript.json.tmp"),
            "error to name the path, got: {err}"
        );
    }
}
