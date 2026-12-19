use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use protocol::Method;
use serde_json::{Value, json};
use teammates::store::Store;
use teammates::workspace::Workspace;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{ChildStdin, ChildStdout, Command};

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

struct Controller {
    input: ChildStdin,
    output: tokio::io::Lines<BufReader<ChildStdout>>,
}

impl Controller {
    async fn next(&mut self) -> Result<Value> {
        let line = self
            .output
            .next_line()
            .await?
            .context("controller disconnected")?;
        Ok(serde_json::from_str(&line)?)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let request = json!({"jsonrpc":"2.0","id":method,"method":method,"params":params});
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await?;
        loop {
            let response = self.next().await?;
            ensure!(response["jsonrpc"] == "2.0", "{response}");
            if response["id"] == method {
                ensure!(response.get("result").is_some(), "{response}");
                return Ok(response["result"].clone());
            }
        }
    }
}

#[tokio::test]
async fn rig_reads_the_editor_snapshot_through_acp() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let config = root.join("agents.json");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    std::fs::write(
        &config,
        json!({"agents":{"review":{
            "backend": {
                "kind":"native", "model":"fixture", "api_key_env":"TEST_RIG_TOKEN",
                "base_url":format!("http://{}/v1", listener.local_addr()?),
                "instructions":"Review one file."
            },
            "allow_read_file":true
        }}})
        .to_string(),
    )?;
    std::fs::write(root.join("demo.rs"), "disk")?;
    let db = root.join("state");
    Store::initialize_workspace(&db, root)?;
    let (document, cursor, thread) = {
        let mut workspace = Workspace::open(&db, root)?;
        let document = workspace.request(
            Method::DocumentOpen,
            json!({
                "op_id":protocol::OperationId::random(), "path":"demo.rs", "text":"pinned\n"
            }),
        )?;
        (
            document,
            workspace.cursor()?,
            workspace.primary().id().to_string(),
        )
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_teammates-automation"))
        .arg("--root")
        .arg(root)
        .arg("--db")
        .arg(db)
        .env("TEAMMATES_ACP_CONFIG", &config)
        .env("TEST_RIG_TOKEN", "fixture-token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut controller = Controller {
        input: child.stdin.take().context("controller stdin")?,
        output: BufReader::new(child.stdout.take().context("controller stdout")?).lines(),
    };
    let provider = async {
        let first = model_reply(
            &listener,
            json!({"role":"assistant","content":null,"tool_calls":[
                {"id":"read-1","type":"function","function":{"name":"read_file","arguments":json!({"file_id":document["document_id"]}).to_string()}}
            ]}),
            "tool_calls",
        )
        .await?;
        assert_eq!(first["tools"][0]["function"]["name"], "read_file");
        let second = model_reply(
            &listener,
            json!({"role":"assistant","content":"Read the assigned version."}),
            "stop",
        )
        .await?;
        let result = second["messages"]
            .as_array()
            .and_then(|items| items.last())
            .context("tool result")?;
        assert_eq!(result["role"], "tool");
        assert_eq!(result["tool_call_id"], "read-1");
        let content: Value =
            serde_json::from_str(result["content"].as_str().context("tool text")?)?;
        assert_eq!(content["text"], "pinned\n");
        ensure!(content["receipt_id"].is_string());
        Ok::<_, anyhow::Error>(())
    };
    let editor = async {
        let enrollment = json!({
            "client_instance_id": protocol::ClientId::random(),
            "workspace_id": cursor["workspace_id"],
            "stream_id": cursor["stream_id"]
        });
        let init=controller.request("initialize",json!({"protocolVersion":2,"capabilities":{},"info":{"name":"fixture","version":"1"}})).await?;
        ensure!(
            init["protocolVersion"] == 2
                && init["capabilities"]["_meta"]["teammates/jobs"]["version"] == 1,
            "expected ACP job extension"
        );
        controller
            .request("_teammates/jobs.attach", enrollment)
            .await?;
        let task = json!({
            "op_id": protocol::OperationId::random(),
            "actor_id": "review",
            "thread_id": thread,
            "frontiers": document["frontiers"],
            "file_id": document["document_id"],
            "prompt": "Read the file."
        });
        let run = controller.request("_teammates/jobs.submit", task).await?;
        let scope = json!({"run_id":run["run_id"],"thread_id":thread});
        loop {
            let event = controller.next().await?;
            if event["method"] == "_teammates/jobs.progress"
                && event["params"]["run_id"] == run["run_id"]
            {
                let kind = &event["params"]["kind"];
                ensure!(kind != "run.failed" && kind != "run.cancelled", "{event}");
                if kind == "run.completed" {
                    break;
                }
            }
        }
        let task = controller
            .request("_teammates/jobs.get", scope.clone())
            .await?;
        assert_eq!(task["answer"], "Read the assigned version.");
        let resumed = controller.request("_teammates/jobs.events", scope).await?;
        let events = resumed["events"].as_array().context("task events")?;
        let lifecycle: Vec<_> = events
            .iter()
            .filter_map(|event| event["kind"].as_str())
            .filter(|kind| {
                kind.starts_with("acp.") || kind.starts_with("model.") || *kind == "tool.result"
            })
            .collect();
        assert_eq!(
            lifecycle,
            [
                "acp.request_prepared",
                "acp.prompt_accepted",
                "model.requested",
                "model.responded",
                "tool.result",
                "model.requested",
                "model.responded",
                "acp.request_outcome",
            ]
        );
        let prepared = events
            .iter()
            .find(|event| event["kind"] == "acp.request_prepared")
            .context("prepared request")?;
        let accepted = events
            .iter()
            .find(|event| event["kind"] == "acp.prompt_accepted")
            .context("submission receipt")?;
        let request = &prepared["payload"]["request"];
        assert_eq!(request["idempotencyKey"], run["run_id"]);
        assert_eq!(request["sessionId"], accepted["payload"]["session_id"]);
        ensure!(accepted["payload"]["message_id"].is_string());
        ensure!(!resumed.to_string().contains("fixture-token"));
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(provider, editor)
    })
    .await??;
    drop(controller);
    ensure!(child.wait().await?.success());
    Ok(())
}
