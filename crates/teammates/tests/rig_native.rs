use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rig::completion::CompletionRequest;
use rig::message::{Message, ToolResultContent};
use rig::providers::openai::OpenAIConfig;
use rig::tool::{Tool, ToolContext, tool_definition};
use serde::Deserialize;
use serde_json::{Value, json};
use teammates::store::Store;
use teammates::workspace::{DocumentView, Workspace};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

struct ReadFile(DocumentView);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    file_id: String,
}

impl Tool for ReadFile {
    type Args = ReadArgs;
    type Error = std::io::Error;
    type Output = Value;

    const NAME: &'static str = "read_file";

    fn description(&self) -> String {
        "Read the assigned file at the pinned version.".into()
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"file_id":{"type":"string"}},
            "required":["file_id"],"additionalProperties":false})
    }

    async fn call(&self, _: &mut ToolContext, args: ReadArgs) -> std::io::Result<Value> {
        if args.file_id != self.0.id.to_string() {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(json!({"file_id":args.file_id,"version":self.0.version,"text":self.0.text()}))
    }
}

async fn model_reply(listener: &TcpListener, message: Value, stop: &str) -> Result<Value> {
    let (stream, _) = listener.accept().await?;
    let mut request = BufReader::new(stream);
    let mut headers = String::new();
    while !headers.ends_with("\r\n\r\n") {
        ensure!(request.read_line(&mut headers).await? > 0 && headers.len() < 8192);
    }
    ensure!(headers.starts_with("POST /v1/chat/completions "));
    let length = headers
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .context("missing content length")?
        .parse::<usize>()?;
    ensure!(length < 64 * 1024);
    let mut body = vec![0; length];
    request.read_exact(&mut body).await?;
    let response =
        json!({"id":"chatcmpl-test","object":"chat.completion","created":1,"model":"fixture",
        "choices":[{"index":0,"message":message,"finish_reason":stop}],
        "usage":{"prompt_tokens":8,"completion_tokens":4,"total_tokens":12}})
        .to_string();
    let wire = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
        response.len()
    );
    request.get_mut().write_all(wire.as_bytes()).await?;
    Ok(serde_json::from_slice(&body)?)
}

#[tokio::test]
async fn model_and_typed_tool_round_trip_use_only_the_pinned_file() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("state");
    drop(Store::open(&database, directory.path())?);
    let mut workspace = Workspace::open(&database, directory.path())?;
    let file = workspace.request(
        protocol::Method::DocumentOpen,
        json!({"op_id":protocol::stable_uuid("test","open"),"path":"demo.rs","text":"pinned"}),
    )?;
    let id = file["document_id"].as_str().context("file id")?;
    workspace.request(
        protocol::Method::DocumentReplace,
        json!({"op_id":protocol::stable_uuid("test","edit"),"document_id":id,"base_version":file["version"],"text":"newer"}),
    )?;
    let tool = ReadFile(
        workspace
            .primary()
            .document(id, Some(file["version"].as_str().context("version")?))?,
    );
    let mut context = ToolContext::new();
    assert_eq!(
        tool.call(
            &mut context,
            ReadArgs {
                file_id: "other".into()
            }
        )
        .await
        .expect_err("outside scope")
        .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let model = OpenAIConfig::new("fixture")
        .with_base_url(format!("http://{}/v1", listener.local_addr()?))
        .client()
        .chat("fixture");
    let provider = async {
        let first = model_reply(&listener,json!({"role":"assistant","content":null,"tool_calls":[
            {"id":"read-1","type":"function","function":{"name":"read_file","arguments":json!({"file_id":id}).to_string()}}
        ]}),"tool_calls").await?;
        assert_eq!(first["tools"][0]["function"]["name"], "read_file");
        let second = model_reply(
            &listener,
            json!({"role":"assistant","content":"Read the assigned version."}),
            "stop",
        )
        .await?;
        let history = second["messages"].as_array().context("messages")?;
        assert_eq!(history.len(), 3);
        let result = history.last().context("tool result")?;
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], "read-1");
        let content: Value =
            serde_json::from_str(result["content"].as_str().context("tool text")?)?;
        assert_eq!(
            content,
            json!({"file_id":id,"version":file["version"],"text":"pinned"})
        );
        Ok::<_, anyhow::Error>(())
    };
    let coordinator = async {
        let prompt = Message::user(format!("Read file {id}"));
        let response = model
            .call(CompletionRequest::new(prompt.clone()).tool(tool_definition(&tool)))
            .await?;
        let call = response.tool_calls().next().context("tool call")?;
        ensure!(
            call.function.name.as_str() == ReadFile::NAME
                && call.function.invalid_arguments.is_none()
        );
        let args = serde_json::from_value(Value::Object(call.function.arguments.clone()))?;
        let value = tool.call(&mut context, args).await?;
        let result = call.result(vec![ToolResultContent::text(value.to_string())]);
        // Rig projects old calls as plain conversation if the next turn omits the tool definition.
        let next = CompletionRequest::new(Message::tool_results(vec![result]))
            .tool(tool_definition(&tool))
            .messages([prompt, response.message().context("assistant message")?]);
        assert_eq!(model.call(next).await?.text(), "Read the assigned version.");
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(provider, coordinator)
    })
    .await??;
    Ok(())
}
