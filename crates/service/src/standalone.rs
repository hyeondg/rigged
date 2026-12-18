use super::*;

pub fn semantic_request(
    workspace: &Workspace,
    semantics: &mut SemanticIndex,
    request: &Request,
    local: bool,
) -> Result<Value> {
    workspace.primary().check_thread_scope(&request.params)?;
    match request.method {
        Method::SemanticStatus => Ok(semantics.status()),
        Method::SemanticBind => {
            let document_id = string(&request.params, "document_id")?;
            let language = match &request.params["language"] {
                Value::String(language) => Some(language.as_str()),
                Value::Null => None,
                _ => bail!("invalid_params: language must be a parser name or null"),
            };
            ensure!(
                language.is_none_or(|name| !name.is_empty() && name.len() <= 128),
                "invalid_params: parser name must contain 1..128 bytes"
            );
            let document = workspace.primary().document(document_id, None)?;
            if local {
                semantics.bind_document(document_id, language)?;
            }
            // A local parser selection changes an index projection only. It
            // neither rewrites replicated text nor loads executable code.
            let mut profile = serde_json::to_value(
                Projection {
                    workspace,
                    semantics,
                }
                .parse_document(&document)?,
            )?;
            profile["binding_revision"] = format!(
                "{:x}",
                Sha256::digest(serde_json::to_vec(&json!([
                    document_id,
                    profile["language"],
                    profile["parser_fingerprint"],
                    profile["index_status"]
                ]))?)
            )
            .into();
            profile["hint_accepted"] = (language == profile["language"].as_str()).into();
            Ok(profile)
        }
        Method::SemanticSymbols => {
            let filter = request.params["document_id"].as_str();
            let docs = Projection {
                workspace,
                semantics,
            }
            .parsed_documents(None)?;
            Ok(
                json!({"documents":docs.into_iter().filter(|d|filter.is_none_or(|id|id==d.document_id)).collect::<Vec<_>>(),"scope":"registered_documents"}),
            )
        }
        _ => bail!("unknown_method: unsupported semantic query"),
    }
}

async fn prepare(
    output: &mpsc::Sender<Value>,
    workspace: &mut Workspace,
    services: &mut LanguageServices,
    request: &Request,
) -> Result<Preparation> {
    ensure!(
        request.v == PROTOCOL_VERSION,
        "unsupported_protocol: expected version 1"
    );
    let method = request.method;
    if method == Method::Hello || request.params.get("op_id").is_some() {
        workspace::validate_ids(&request.params)?;
    }
    if method.is_evidence() {
        return evidence::prepare(workspace, &services.semantics, &services.languages, request);
    }
    let mut primary_change = false;
    let mut child_change = None;
    let mut result = if method == Method::Hello {
        json!({"name":"teammates","protocol_version":PROTOCOL_VERSION,"username":workspace.primary().local_name(),"root":workspace.root(),
            "version":env!("CARGO_PKG_VERSION"),
            "capabilities":["thread_tree","thread_history","thread_list","thread_ancestry","thread_memory","replicated_documents","positional_annotations","native_selection_context","local_symbol_context","semantic_resolution","runtime_tree_sitter"]})
    } else if method.is_semantic() {
        semantic_request(workspace, &mut services.semantics, request, true)?
    } else if method.is_integration() {
        let result = workspace.integrate_threads(method, &request.params)?;
        if method == Method::IntegrationCommit {
            let thread = string(&request.params, "thread_id")?;
            if thread == workspace.primary().id().to_string() {
                primary_change = true;
            } else {
                child_change = Some(workspace.child(thread)?.cursor()?);
            }
        }
        result
    } else {
        ensure!(
            method.is_workspace_request(),
            "unknown_method: workspace operation required"
        );
        let root = workspace.root().to_path_buf();
        let outcome = Domain {
            workspace,
            semantics: &services.semantics,
            local_root: Some(&root),
        }
        .request(request, None, None)?;
        primary_change = outcome.primary_change;
        child_change = outcome.child_change;
        outcome.value
    };
    if let Some(cursor) = child_change {
        output
            .send(protocol::notification("thread.available", cursor))
            .await?;
    } else if primary_change {
        let head = workspace.primary().cursor()?;
        output
            .send(protocol::notification(
                "workspace.changed",
                json!({"version":head["version"]}),
            ))
            .await?;
    }
    if method == Method::WorkspaceChanges {
        protocol::project_workspace_changes(&mut result);
    }
    Ok(Preparation::Ready(Some(result)))
}

pub async fn serve(workspace: Workspace, mut services: LanguageServices) -> Result<()> {
    let name = identity::username(workspace.root()).await;
    let mut workspace = workspace.with_local_name(name)?;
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
    let mut input = FramedRead::new(
        tokio::io::stdin(),
        LinesCodec::new_with_max_length(MAX_FRAME_BYTES),
    );
    // Connection-local response cache. Once an answer is evicted, its ID stays
    // seen and cannot execute again. Clients resume explicitly after reconnect.
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut cached: HashMap<String, Value> = HashMap::new();
    let mut cache_bytes = 0usize;
    let pending = FuturesUnordered::new();
    tokio::pin!(pending);
    let mut waiting = HashMap::<String, usize>::new();
    let mut eof = false;
    let loop_result: Result<()> = async {
        while !eof || !pending.is_empty() {
            let (id,answer,repeats) = tokio::select! {
                frame = input.next(), if !eof => {
                    let Some(frame) = frame else {
                        eof = true;
                        continue;
                    };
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
                        } else if let Some(count) = waiting.get_mut(&request.id) {
                            ensure!(*count < 64, "too many repeated pending requests");
                            *count += 1;
                            continue;
                        } else {
                            cached.get(&request.id).cloned().unwrap_or_else(|| protocol::error(&request.id, "response_expired", "request was already handled; check the operation receipt before retrying"))
                        };
                        output_tx.send(answer).await?;
                        continue;
                    }
                    ensure!(seen.len() < 100_000, "connection request limit reached; reconnect and resume");
                    seen.insert(request.id.clone(), fingerprint);
                    let result = match prepare(&output_tx, &mut workspace, &mut services, &request).await {
                        Ok(Preparation::Waiting(job, page)) => {
                            waiting.insert(request.id.clone(), 1);
                            pending.push(async move { (request, job.run(page).await) });
                            continue;
                        }
                        Ok(Preparation::Ready(page)) => page.context("missing workspace response"),
                        Err(error) => Err(error),
                    };
                    let answer = response(&request, result,&services.languages);
                    (request.id, answer, 1)
                }
                Some((request, done)) = pending.next(), if !pending.is_empty() => {
                    let result = Ok(done.finish(&mut workspace,&services.semantics));
                    let answer = response(&request, result,&services.languages);
                    let repeats = waiting.remove(&request.id).context("missing context request")?;
                    (request.id, answer, repeats)
                }
                _ = tokio::signal::ctrl_c() => break,
            };
            let size = serde_json::to_vec(&answer)?.len();
            let answer = if size > MAX_FRAME_BYTES {
                protocol::error(&id, "result_too_large", "result exceeds the protocol frame limit")
            } else {
                answer
            };
            if cache_bytes + size > 16 * 1024 * 1024 || cached.len() >= 1024 {
                cached.clear();
                cache_bytes = 0;
            }
            cache_bytes += size;
            cached.insert(id, answer.clone());
            for _ in 0..repeats {
                output_tx.send(answer.clone()).await?;
            }
        }
        Ok(())
    }.await;
    drop(output_tx);
    writer.await.context("output task failed")??;
    loop_result
}
