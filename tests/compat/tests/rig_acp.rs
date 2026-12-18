use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::process::Stdio;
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

struct Owner {
    input: ChildStdin,
    output: tokio::io::Lines<BufReader<ChildStdout>>,
}

impl Owner {
    async fn next(&mut self) -> Result<Value> {
        let line = self
            .output
            .next_line()
            .await?
            .context("owner disconnected")?;
        Ok(serde_json::from_str(&line)?)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let request = json!({"v":1,"id":method,"method":method,"params":params});
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await?;
        loop {
            let response = self.next().await?;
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
            "model":"fixture", "api_key_env":"TEST_RIG_TOKEN",
            "base_url":format!("http://{}/v1", listener.local_addr()?),
            "allow_read_file":true, "instructions":"Review one file."
        }}})
        .to_string(),
    )?;
    std::fs::write(root.join("demo.rs"), "disk")?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_teammates-legacy"))
        .args(["serve", "--root"])
        .arg(root)
        .arg("--db")
        .arg(root.join("state"))
        .env("TEAMMATES_ACP_CONFIG", &config)
        .env_remove("TEAMMATES_NATIVE_CONFIG")
        .env("TEST_RIG_TOKEN", "fixture-token")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut owner = Owner {
        input: child.stdin.take().context("owner stdin")?,
        output: BufReader::new(child.stdout.take().context("owner stdout")?).lines(),
    };
    let provider = async {
        let first = model_reply(
            &listener,
            json!({"role":"assistant","content":null,"tool_calls":[
                {"id":"read-1","type":"function","function":{"name":"read_file","arguments":"{}"}}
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
        assert_eq!(content, json!({"content":"pinned\n"}));
        Ok::<_, anyhow::Error>(())
    };
    let editor = async {
        let session = owner
            .request("session.open", json!({"title":"Rig"}))
            .await?;
        let snapshot = owner
            .request(
                "buffer.capture",
                json!({
                    "session_id":session["id"],"path":"demo.rs","lines":["pinned"],
                    "endofline":true,"fileformat":"unix",
                    "lease":{"editor_id":"fixture","bufnr":1,"generation":"1","changedtick":"2"}
                }),
            )
            .await?;
        let run = owner.request("run.start",json!({
            "session_id":session["id"],"snapshot_id":snapshot["id"],"prompt":"Read the file.","agent_id":"review"
        })).await?;
        loop {
            let event = owner.next().await?;
            ensure!(event["event"] != "run.failed", "{event}");
            if event["event"] == "run.completed" {
                break;
            }
        }
        let resumed = owner
            .request("session.resume", json!({"session_id":session["id"]}))
            .await?;
        let events = resumed["events"].as_array().context("session events")?;
        for kind in [
            "acp.request_prepared",
            "model.requested",
            "tool.result",
            "acp.request_outcome",
        ] {
            ensure!(
                events
                    .iter()
                    .any(|event| event["run_id"] == run["id"] && event["kind"] == kind),
                "missing {kind}"
            );
        }
        ensure!(!resumed.to_string().contains("fixture-token"));
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(provider, editor)
    })
    .await??;
    drop(owner);
    ensure!(child.wait().await?.success());
    Ok(())
}
