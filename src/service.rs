use std::{collections::HashMap, path::PathBuf};

use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{io::AsyncWriteExt, sync::mpsc, task::JoinHandle};
use tokio_util::codec::{FramedRead, LinesCodec};

use crate::{
    agent::{self, AgentEvent, AgentInput, AgentOutput, Draft},
    protocol::{self, CaptureParams, MAX_FRAME_BYTES, PROTOCOL_VERSION, Request, StartParams},
    store::Store,
};

enum RuntimeMessage {
    Notice {
        run_id: String,
        generation: String,
        event: AgentEvent,
    },
    Finished {
        run_id: String,
        generation: String,
        output: Result<AgentOutput>,
    },
}

struct Service {
    store: Store,
    root: PathBuf,
    tasks: HashMap<String, JoinHandle<()>>,
    runtime_tx: mpsc::Sender<RuntimeMessage>,
    output: mpsc::Sender<Value>,
}

#[derive(Deserialize)]
struct SessionRef {
    session_id: String,
}
#[derive(Deserialize)]
struct RunRef {
    run_id: String,
}
#[derive(Deserialize)]
struct ProposalRef {
    proposal_id: String,
}
#[derive(Deserialize)]
struct OpenSession {
    title: Option<String>,
}
#[derive(Deserialize)]
struct Receipt {
    proposal_id: String,
    apply_token: String,
    status: String,
    observed_hash: Option<String>,
    detail: Option<String>,
}
#[derive(Deserialize)]
struct Search {
    query: String,
    limit: Option<usize>,
}

fn params<T: for<'de> Deserialize<'de>>(value: &Value) -> Result<T> {
    serde_json::from_value(value.clone()).context("invalid_params: malformed method parameters")
}

impl Service {
    async fn emit(&self, event: &str, data: impl serde::Serialize) -> Result<()> {
        let mut notification = protocol::notification(event, data);
        if matches!(event, "tool.called" | "tool.result")
            && serde_json::to_vec(&notification)?.len() > MAX_FRAME_BYTES
        {
            let field = if event == "tool.called" {
                "arguments"
            } else {
                "result"
            };
            let encoded = serde_json::to_vec(&notification["data"][field])?;
            notification["data"][field] = json!({
                "truncated": true,
                "encoded_bytes": encoded.len(),
                "sha256": format!("{:x}", Sha256::digest(&encoded)),
                "message": "Tool payload exceeds the live view limit; the full event remains in SQLite."
            });
        }
        self.output
            .send(notification)
            .await
            .context("output connection closed")
    }

    async fn request(&mut self, request: &Request) -> Result<Value> {
        ensure!(
            request.v == PROTOCOL_VERSION,
            "unsupported_protocol: expected protocol version 1"
        );
        ensure!(
            !request.id.is_empty() && request.id.len() <= 128,
            "invalid_params: request id must contain 1..128 bytes"
        );
        match request.method.as_str() {
            "hello" => Ok(json!({
                "name": "rigged", "protocol_version": PROTOCOL_VERSION,
                "version": env!("CARGO_PKG_VERSION"), "root": self.root,
            })),
            "session.open" => {
                let p: OpenSession = params(&request.params)?;
                Ok(serde_json::to_value(self.store.create_session(
                    p.title.as_deref().unwrap_or("New session"),
                )?)?)
            }
            "session.list" => Ok(json!({"sessions": self.store.list_sessions()?})),
            "session.resume" => {
                let p: SessionRef = params(&request.params)?;
                self.resume_view(&p.session_id)
            }
            "buffer.capture" => {
                let p: CaptureParams = params(&request.params)?;
                validate_source_path(&self.root, &p.path)?;
                Ok(serde_json::to_value(self.store.capture(p)?)?)
            }
            "run.start" => {
                let p: StartParams = params(&request.params)?;
                ensure!(
                    matches!(p.provider.as_str(), "openai" | "mock"),
                    "invalid_params: supported providers are openai and mock"
                );
                ensure!(
                    !p.prompt.trim().is_empty(),
                    "invalid_params: prompt cannot be empty"
                );
                ensure!(
                    p.prompt.len() <= 256 * 1024,
                    "invalid_params: prompt exceeds 256 KiB"
                );
                ensure!(
                    p.mock_delay_ms <= 30_000,
                    "invalid_params: mock delay exceeds 30 seconds"
                );
                if p.provider == "openai" {
                    ensure!(
                        std::env::var("OPENAI_API_KEY").is_ok_and(|s| !s.trim().is_empty()),
                        "provider_configuration: OPENAI_API_KEY is required"
                    );
                    ensure!(
                        p.mock_replacement_lines.is_none() && p.mock_delay_ms == 0,
                        "invalid_params: mock options require provider mock"
                    );
                }
                let snapshot = self.store.snapshot(&p.snapshot_id)?;
                ensure!(
                    snapshot.session_id == p.session_id,
                    "invalid_params: snapshot belongs to another session"
                );
                let history = self.store.history(&p.session_id)?;
                let run = self.store.start_run(&p)?;
                let run_id = run.id.clone();
                let generation = run.generation.clone();
                let tx = self.runtime_tx.clone();
                let input = AgentInput {
                    snapshot,
                    prompt: p.prompt.clone(),
                    model: p.model.clone(),
                    history,
                };
                let task = tokio::spawn(async move {
                    let (notice_tx, mut notices) = mpsc::channel(32);
                    let future: std::pin::Pin<
                        Box<dyn std::future::Future<Output = Result<AgentOutput>> + Send>,
                    > = if p.provider == "mock" {
                        Box::pin(mock_run(
                            input,
                            p.mock_replacement_lines,
                            p.mock_delay_ms,
                            notice_tx,
                        ))
                    } else {
                        Box::pin(agent::run(input, notice_tx))
                    };
                    tokio::pin!(future);
                    loop {
                        tokio::select! {
                            Some(event) = notices.recv() => {
                                if tx.send(RuntimeMessage::Notice { run_id: run_id.clone(), generation: generation.clone(), event }).await.is_err() { break; }
                            }
                            output = &mut future => {
                                while let Ok(event) = notices.try_recv() {
                                    if tx.send(RuntimeMessage::Notice { run_id: run_id.clone(), generation: generation.clone(), event }).await.is_err() { return; }
                                }
                                let _ = tx.send(RuntimeMessage::Finished { run_id, generation, output }).await;
                                break;
                            }
                        }
                    }
                });
                self.tasks.insert(run.id.clone(), task);
                // The reply is queued by the caller before model/tool notifications
                // can be processed by the owner loop.
                Ok(serde_json::to_value(run)?)
            }
            "run.cancel" => {
                let p: RunRef = params(&request.params)?;
                let run = self.store.cancel_run(&p.run_id)?;
                if let Some(task) = self.tasks.remove(&p.run_id) {
                    task.abort();
                }
                self.emit("run.cancelled", &run).await?;
                Ok(serde_json::to_value(run)?)
            }
            "proposal.get" => {
                let p: ProposalRef = params(&request.params)?;
                Ok(serde_json::to_value(
                    self.store.get_proposal(&p.proposal_id)?,
                )?)
            }
            "proposal.prepare" => {
                let p: ProposalRef = params(&request.params)?;
                Ok(serde_json::to_value(
                    self.store.prepare_proposal(&p.proposal_id)?,
                )?)
            }
            "proposal.record" => {
                let p: Receipt = params(&request.params)?;
                Ok(serde_json::to_value(self.store.record_proposal(
                    &p.proposal_id,
                    &p.apply_token,
                    &p.status,
                    p.observed_hash.as_deref(),
                    p.detail.as_deref(),
                )?)?)
            }
            "proposal.reject" => {
                let p: ProposalRef = params(&request.params)?;
                Ok(serde_json::to_value(
                    self.store.reject_proposal(&p.proposal_id)?,
                )?)
            }
            "memory.search" => {
                let p: Search = params(&request.params)?;
                let limit = p.limit.unwrap_or(20).clamp(1, 100);
                Ok(json!({"events": self.store.search(&p.query, limit)?}))
            }
            _ => bail!("unknown_method: {}", request.method),
        }
    }

    async fn runtime_message(&mut self, message: RuntimeMessage) -> Result<()> {
        match message {
            RuntimeMessage::Notice {
                run_id,
                generation,
                event,
            } => {
                let (kind, payload) = match event {
                    AgentEvent::ToolCalled { name, arguments } => {
                        ("tool.called", json!({"name": name, "arguments": arguments}))
                    }
                    AgentEvent::ToolResult { name, result } => {
                        ("tool.result", json!({"name": name, "result": result}))
                    }
                };
                match self
                    .store
                    .record_tool_event(&run_id, &generation, kind, &payload)
                {
                    Ok(record) => {
                        let mut data = payload;
                        data["run_id"] = json!(run_id);
                        data["session_id"] = json!(record.session_id);
                        self.emit(kind, data).await?;
                    }
                    Err(error) if is_fenced(&error) => {}
                    Err(error) => return Err(error),
                }
            }
            RuntimeMessage::Finished {
                run_id,
                generation,
                output,
            } => {
                self.tasks.remove(&run_id);
                match output {
                    Ok(output) => {
                        let proposal = match output.proposal {
                            Some(draft) => match self.store.create_proposal(
                                &run_id,
                                &generation,
                                draft.replacement_lines,
                                &draft.reason,
                            ) {
                                Ok(proposal) => Some(proposal),
                                Err(error) if is_fenced(&error) => return Ok(()),
                                Err(error) => {
                                    self.fail(&run_id, &generation, &format!("{error:#}"))
                                        .await?;
                                    return Ok(());
                                }
                            },
                            None => None,
                        };
                        match self.store.complete_run(
                            &run_id,
                            &generation,
                            &output.answer,
                            &output.messages,
                        ) {
                            Ok(run) => {
                                if let Some(proposal) = proposal {
                                    self.emit("run.proposal", proposal).await?;
                                }
                                self.emit("run.completed", run).await?;
                            }
                            Err(error) if is_fenced(&error) => {}
                            Err(error) => {
                                self.fail(&run_id, &generation, &format!("{error:#}"))
                                    .await?;
                            }
                        }
                    }
                    Err(error) => {
                        self.fail(&run_id, &generation, &format!("{error:#}"))
                            .await?
                    }
                }
            }
        }
        Ok(())
    }

    async fn fail(&mut self, id: &str, generation: &str, message: &str) -> Result<()> {
        // Provider errors may include response bodies. Keep failure records and
        // their notifications bounded even when those bodies are very large.
        let mut detail = message.chars().take(64 * 1024).collect::<String>();
        if detail.len() < message.len() {
            detail.push_str(" [truncated]");
        }
        let detail = detail.replace('\0', "\\0");
        match self.store.fail_run(id, generation, &detail) {
            Ok(run) => {
                self.emit(
                    "run.failed",
                    json!({"run_id": id, "session_id": run.session_id, "message": detail}),
                )
                .await
            }
            Err(error) if is_fenced(&error) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn shutdown(&mut self) {
        for (id, task) in self.tasks.drain() {
            task.abort();
            let _ = self.store.cancel_run(&id);
        }
    }

    fn resume_view(&self, session_id: &str) -> Result<Value> {
        let session = self.store.get_session(session_id)?;
        let events = self.store.events(session_id)?;
        let proposals = self.store.proposals(session_id)?;
        let total_events = events.len();
        let total_proposals = proposals.len();
        let mut remaining = 6 * 1024 * 1024usize;
        let mut selected_proposals = Vec::new();
        for proposal in proposals.into_iter().rev().take(16) {
            let size = serde_json::to_vec(&proposal)?.len();
            if size > remaining {
                break;
            }
            remaining -= size;
            selected_proposals.push(proposal);
        }
        selected_proposals.reverse();
        remaining = remaining.min(2 * 1024 * 1024);
        let mut selected_events = Vec::new();
        let mut payloads_truncated = false;
        for mut event in events.into_iter().rev().take(200) {
            let payload = serde_json::to_string(&event.payload)?;
            if payload.len() > 64 * 1024 {
                event.payload = json!({
                    "truncated": true,
                    "summary": payload.chars().take(16_000).collect::<String>(),
                    "note": "Full event remains in the local history database.",
                });
                payloads_truncated = true;
            }
            let size = serde_json::to_vec(&event)?.len();
            if size > remaining {
                break;
            }
            remaining -= size;
            selected_events.push(event);
        }
        selected_events.reverse();
        Ok(json!({
            "session": session,
            "events_truncated": payloads_truncated || selected_events.len() < total_events,
            "proposals_truncated": selected_proposals.len() < total_proposals,
            "events": selected_events,
            "proposals": selected_proposals,
        }))
    }
}

fn is_fenced(error: &anyhow::Error) -> bool {
    let text = error.to_string();
    text.starts_with("stale_generation:") || text.starts_with("invalid_state:")
}

fn validate_source_path(root: &std::path::Path, relative: &str) -> Result<()> {
    use std::path::Component;
    let path = std::path::Path::new(relative);
    ensure!(
        !relative.is_empty() && !relative.contains('\\') && !path.is_absolute(),
        "invalid_params: buffer path must be relative to the project root"
    );
    let mut current = root.to_path_buf();
    for component in path.components() {
        let Component::Normal(part) = component else {
            bail!("invalid_params: path traversal is not supported");
        };
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) => ensure!(
                !metadata.file_type().is_symlink(),
                "invalid_params: symlink paths are not supported"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("cannot inspect buffer path"),
        }
    }
    if let Ok(metadata) = std::fs::metadata(&current) {
        ensure!(
            metadata.is_file(),
            "invalid_params: only regular files are supported"
        );
    }
    Ok(())
}

async fn mock_run(
    input: AgentInput,
    replacement: Option<Vec<String>>,
    delay_ms: u64,
    events: mpsc::Sender<AgentEvent>,
) -> Result<AgentOutput> {
    if delay_ms > 0 {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }
    let replacement_lines =
        replacement.unwrap_or_else(|| input.prompt.split('\n').map(str::to_owned).collect());
    let _ = events
        .send(AgentEvent::ToolCalled {
            name: "read_buffer".into(),
            arguments: json!({"path": input.snapshot.path}),
        })
        .await;
    let _ = events.send(AgentEvent::ToolResult { name: "read_buffer".into(), result: json!({"content_hash": input.snapshot.content_hash, "lines": input.snapshot.lines}) }).await;
    let _ = events.send(AgentEvent::ToolCalled { name: "propose_edit".into(), arguments: json!({"path": input.snapshot.path, "base_hash": input.snapshot.content_hash, "replacement_lines": replacement_lines}) }).await;
    let _ = events
        .send(AgentEvent::ToolResult {
            name: "propose_edit".into(),
            result: json!({"status": "proposed", "applied": false}),
        })
        .await;
    let answer =
        "Offline mock: prepared the supplied replacement for review. No model API was called."
            .to_owned();
    let messages = serde_json::to_value(vec![
        rig::completion::Message::user(input.prompt),
        rig::completion::Message::assistant(answer.clone()),
    ])?;
    Ok(AgentOutput {
        answer,
        proposal: Some(Draft {
            replacement_lines,
            reason: "Explicit offline fixture".into(),
        }),
        messages,
    })
}

/// A bounded, single-owner protocol loop. The store never crosses an await into
/// a model call, and delayed results are checked against durable generations.
pub async fn serve(store: Store, root: PathBuf) -> Result<()> {
    let (output_tx, mut output_rx) = mpsc::channel::<Value>(64);
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(value) = output_rx.recv().await {
            let mut bytes = serde_json::to_vec(&value)?;
            ensure!(
                bytes.len() <= MAX_FRAME_BYTES,
                "outgoing protocol frame is too large"
            );
            bytes.push(b'\n');
            stdout.write_all(&bytes).await?;
            stdout.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    });
    let (runtime_tx, mut runtime_rx) = mpsc::channel(64);
    let mut service = Service {
        store,
        root,
        tasks: HashMap::new(),
        runtime_tx,
        output: output_tx.clone(),
    };
    let mut input = FramedRead::new(
        tokio::io::stdin(),
        LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
    );
    // Connection-local response cache. Once an answer is evicted, its ID stays
    // seen and cannot execute again. Clients resume explicitly after reconnect.
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut cached: HashMap<String, Value> = HashMap::new();
    let mut cache_bytes = 0usize;
    let loop_result: Result<()> = async {
        loop {
            tokio::select! {
                frame = input.next() => {
                    let Some(frame) = frame else { break; };
                    let frame = frame.context("invalid or oversized input frame")?;
                    let request: Request = match serde_json::from_str(&frame) {
                        Ok(request) => request,
                        Err(error) => {
                            output_tx.send(protocol::error("", "invalid_request", &error.to_string())).await?;
                            continue;
                        }
                    };
                    if request.id.is_empty() || request.id.len() > 128 {
                        output_tx.send(protocol::error("", "invalid_request", "request id must contain 1..128 bytes")).await?;
                        continue;
                    }
                    let fingerprint = format!("{:x}", Sha256::digest(frame.as_bytes()));
                    if let Some(previous) = seen.get(&request.id) {
                        let answer = if previous != &fingerprint {
                            protocol::error(&request.id, "request_id_reused", "request id already belongs to different content")
                        } else {
                            cached.get(&request.id).cloned().unwrap_or_else(|| protocol::error(&request.id, "response_expired", "request was already handled; resume session without repeating the mutation"))
                        };
                        output_tx.send(answer).await?;
                        continue;
                    }
                    ensure!(seen.len() < 100_000, "connection request limit reached; reconnect and resume");
                    let answer = match service.request(&request).await {
                        Ok(result) => protocol::response(&request.id, result),
                        Err(error) => {
                            let message = format!("{error:#}");
                            let code = message.split(':').next().filter(|code| !code.contains(' ')).unwrap_or("internal_error");
                            protocol::error(&request.id, code, &message)
                        }
                    };
                    let size = serde_json::to_vec(&answer)?.len();
                    let answer = if size > MAX_FRAME_BYTES {
                        protocol::error(&request.id, "result_too_large", "result exceeds the protocol frame limit")
                    } else { answer };
                    if cache_bytes + size > 16 * 1024 * 1024 || cached.len() >= 1024 {
                        cached.clear(); cache_bytes = 0;
                    }
                    cache_bytes += size;
                    seen.insert(request.id.clone(), fingerprint);
                    cached.insert(request.id.clone(), answer.clone());
                    output_tx.send(answer.clone()).await?;
                    if request.method == "run.start"
                        && let Some(run) = answer.get("result")
                    {
                        output_tx.send(protocol::notification("run.started", run)).await?;
                    }
                }
                Some(message) = runtime_rx.recv() => service.runtime_message(message).await?,
                _ = tokio::signal::ctrl_c() => break,
            }
        }
        Ok(())
    }.await;
    service.shutdown();
    drop(service);
    drop(output_tx);
    writer.await.context("output task failed")??;
    loop_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn oversized_tool_notifications_preserve_identity_and_bound_the_live_view() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join("state.sqlite3"), root.path()).unwrap();
        let (output, mut output_rx) = mpsc::channel(1);
        let (runtime_tx, _) = mpsc::channel(1);
        let service = Service {
            store,
            root: root.path().to_owned(),
            tasks: HashMap::new(),
            runtime_tx,
            output,
        };
        for (event, field) in [("tool.called", "arguments"), ("tool.result", "result")] {
            let mut data = json!({"run_id": "run", "session_id": "session", "name": "read_buffer"});
            data[field] = json!({"text": "\u{1}".repeat(MAX_FRAME_BYTES / 6)});
            service.emit(event, data).await.unwrap();
            let notification = output_rx.recv().await.unwrap();
            assert!(serde_json::to_vec(&notification).unwrap().len() < MAX_FRAME_BYTES);
            assert_eq!(notification["event"], event);
            assert_eq!(notification["data"]["run_id"], "run");
            assert_eq!(notification["data"]["session_id"], "session");
            assert_eq!(notification["data"][field]["truncated"], true);
            assert!(
                notification["data"][field]["encoded_bytes"]
                    .as_u64()
                    .unwrap()
                    >= MAX_FRAME_BYTES as u64
            );
        }
    }

    #[test]
    fn paths_cannot_escape_root() {
        let root = tempfile::tempdir().unwrap();
        assert!(validate_source_path(root.path(), "../secret").is_err());
        assert!(validate_source_path(root.path(), "/tmp/secret").is_err());
        assert!(validate_source_path(root.path(), "src/new.rs").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_components_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/tmp", root.path().join("outside")).unwrap();
        assert!(validate_source_path(root.path(), "outside/file.rs").is_err());
    }
}
