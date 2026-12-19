use protocol::Method;
use semantic::SemanticIndex;
use std::path::Path;
use store::Store;
use store::github::Grants;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use workspace::Workspace;

use super::*;
use crate::shared;

async fn provider(listener: TcpListener) -> Result<()> {
    for (path, response) in [
        (
            "POST /device ",
            json!({"expires_in":30,"interval":1,"device_code":"secret_device","user_code":"ABCD-1234"}),
        ),
        ("POST /token ", json!({"error":"authorization_pending"})),
        ("POST /token ", json!({"access_token":"secret_bearer"})),
        ("GET /user ", json!({"id":42,"login":"octocat"})),
        (
            "POST /device ",
            json!({"expires_in":30,"interval":1,"device_code":"secret_device","user_code":"ABCD-1234"}),
        ),
        ("POST /token ", json!({"error":"access_denied"})),
    ] {
        let (stream, _) = listener.accept().await?;
        let mut stream = BufReader::new(stream);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            ensure!(stream.read_line(&mut headers).await? > 0, "unexpected EOF");
        }
        assert!(headers.starts_with(path));
        let length = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap_or("0")
            .parse()?;
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await?;
        let body = String::from_utf8(body)?;
        match path {
            "POST /device " => assert_eq!(body, "client_id=test"),
            "POST /token " => assert!(body.contains("device_code=secret_device")),
            _ => assert!(headers.contains("authorization: Bearer secret_bearer")),
        }
        let text = response.to_string();
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{text}",
                    text.len()
                )
                .as_bytes(),
            )
            .await?;
    }
    Ok(())
}

async fn owner(path: &Path, method: Method, params: Value) -> Result<Value> {
    let mut stream = BufReader::new(UnixStream::connect(path).await?);
    for (name, args) in [
        (
            Method::Hello,
            json!({"client_instance_id":protocol::ClientId::derive("test","owner")}),
        ),
        (method, params),
    ] {
        let request = json!({"v":1,"id":name,"method":name,"params":args});
        stream.write_all(format!("{request}\n").as_bytes()).await?;
        loop {
            let mut line = String::new();
            stream.read_line(&mut line).await?;
            let response: Value = serde_json::from_str(&line)?;
            if response["id"] == name.as_str() {
                ensure!(response["error"].is_null(), "{response}");
                if name == method {
                    return Ok(response["result"].clone());
                }
                break;
            }
        }
    }
    anyhow::bail!("missing response")
}

async fn request<S: AsyncRead + AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    method: Method,
    params: Value,
) -> Result<Value> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let request_id = NEXT
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        .to_string();
    let frame = json!({"v":1,"id":request_id,"method":method,"params":params});
    socket.send(Message::text(frame.to_string())).await?;
    let answer = socket.next().await.context("missing response")??;
    Ok(serde_json::from_str(answer.to_text()?)?)
}

#[tokio::test]
async fn onboard_grant_reply_and_revoke_on_one_connection() -> Result<()> {
    let root = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let path = root.path().join("owner.sock");
    let db = root.path().join("state");
    let store = Store::open_workspace(&db, root.path())?;
    let mut workspace = Workspace::open(&db, root.path())?;
    let doc = workspace.request(
        Method::DocumentOpen,
        json!({"op_id":protocol::OperationId::derive("test","doc"),"path":"demo","text":"abc"}),
    )?;
    let note=workspace.request(Method::AnnotationCreate, json!({"op_id":protocol::OperationId::derive("test","note"),"document_id":doc["document_id"],"frontiers":doc["frontiers"],"start":0,"end":1,"body":"why?"}))?;
    let thread = &note["annotation_id"];
    let expected_actor = workspace.store().human_actor("github:42", "octocat");
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    let mut github = GitHub::new("test".into())?;
    github.client = Client::builder().no_proxy().build()?;
    github.device_url = format!("{base}/device");
    github.token_url = format!("{base}/token");
    github.user_url = format!("{base}/user");
    let mock = tokio::spawn(provider(listener));
    let endpoint = Endpoint {
        listener: TcpListener::bind("127.0.0.1:0").await?,
        github: Some(Arc::new(github)),
    };
    let url = format!("ws://{}/rpc", endpoint.listener.local_addr()?);
    let server = shared::listen(
        path.clone(),
        store,
        workspace,
        SemanticIndex::default(),
        Some(endpoint),
    );
    let scenario = async {
        let mut unauthorized = url.as_str().into_client_request()?;
        unauthorized
            .headers_mut()
            .insert("authorization", "Bearer invalid".parse()?);
        assert!(
            matches!(connect_async_with_config(unauthorized, None, true).await,
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) if response.status() == 401)
        );
        let mut upgrade = url.as_str().into_client_request()?;
        upgrade
            .headers_mut()
            .insert("authorization", "Teammates-GitHub".parse()?);
        let (mut socket, _) = connect_async_with_config(upgrade, None, true).await?;
        let prompt = socket.next().await.context("no code")??.into_text()?;
        assert!(!prompt.contains("secret"));
        assert_eq!(
            serde_json::from_str::<Value>(&prompt)?["data"]["user_code"],
            "ABCD-1234"
        );
        let ready = socket.next().await.context("not ready")??.into_text()?;
        assert!(!ready.contains("secret"));
        assert_eq!(
            serde_json::from_str::<Value>(&ready)?["event"],
            "auth.ready"
        );
        let hello = request(
            &mut socket,
            Method::Hello,
            json!({"client_instance_id":protocol::ClientId::derive("test","guest"),"username":"fake"}),
        )
        .await?;
        assert_eq!(hello["result"]["principal_id"], "github:42");
        assert_eq!(hello["result"]["username"], "octocat");
        assert_eq!(
            request(&mut socket, Method::SharedList, json!({})).await?["result"]["items"],
            json!([])
        );
        let access = json!({"id":42,"access":{"threads":[thread],"reply":true}});
        assert_eq!(
            request(&mut socket, Method::AccessGrant, access.clone()).await?["error"]["code"],
            "permission_denied"
        );
        assert_eq!(
            owner(&path, Method::AccessList, json!({})).await?["accounts"][0]["login"],
            "octocat"
        );
        owner(
            &path,
            Method::AccessGrant,
            json!({"id":42,"access":{"threads":[thread]}}),
        )
        .await?;
        let unauthorized = json!({"id":thread,"op_id":protocol::OperationId::derive("test","denied"),"body":"denied"});
        assert_eq!(
            request(&mut socket, Method::SharedReply, unauthorized).await?["error"]["code"],
            "permission_denied"
        );
        owner(&path, Method::AccessGrant, access).await?;
        assert_eq!(
            request(&mut socket, Method::SharedList, json!({})).await?["result"]["items"][0]["id"],
            *thread
        );
        let reply = json!({"id":thread,"body":"new reply","op_id":protocol::OperationId::derive("test","reply"),"author":"fake"});
        assert_eq!(
            request(&mut socket, Method::SharedReply, reply).await?["result"]["posted"],
            true
        );
        let hidden = json!({"kind":"thread","id":protocol::AnnotationId::derive("test","hidden")});
        assert_eq!(
            request(&mut socket, Method::SharedRead, hidden).await?["error"]["code"],
            "permission_denied"
        );
        let head = owner(&path, Method::ThreadRead, json!({})).await?;
        let history = owner(&path, Method::ThreadHistory, head.clone()).await?;
        let last = history["items"]
            .as_array()
            .and_then(|items| items.last())
            .context("missing reply Delta")?;
        assert_eq!(last["actor"], json!(expected_actor));
        assert_eq!(last["annotation_id"], *thread);
        assert!(last.get("discussion_id").is_none());
        assert_eq!(
            request(&mut socket, Method::ThreadHistory, head).await?["error"]["code"],
            "permission_denied"
        );
        for method in [
            Method::ThreadList,
            Method::ThreadAncestry,
            Method::MemoryForFile,
            Method::MemoryForThread,
            Method::AnnotationList,
            Method::DocumentRead,
            Method::WorkspaceChanges,
            Method::IntegrationList,
            Method::IntegrationCommit,
        ] {
            assert_eq!(
                request(&mut socket, method, json!({})).await?["error"]["code"],
                "permission_denied"
            );
        }
        let query = json!({"query":"new reply"});
        let memory = owner(&path, Method::MemoryRelated, query.clone()).await?;
        assert_eq!(
            memory["items"][0]["evidence"][0]["actor_id"],
            last["actor"]["id"]
        );
        assert_eq!(memory["items"][0]["evidence"][0]["actor"], last["actor"]);
        assert_eq!(
            request(&mut socket, Method::MemoryRelated, query.clone()).await?["error"]["code"],
            "permission_denied"
        );
        let read = json!({"id":thread,"kind":"thread"});
        let text = request(&mut socket, Method::SharedRead, read.clone()).await?;
        assert!(
            text["result"]["text"]
                .as_str()
                .is_some_and(|s| s.contains("github:octocat\nnew reply"))
        );
        owner(&path, Method::AccessRevoke, json!({"id":42})).await?;
        assert_eq!(
            request(&mut socket, Method::MemoryRelated, query).await?["error"]["code"],
            "permission_denied"
        );
        assert_eq!(
            request(&mut socket, Method::SharedRead, read).await?["error"]["code"],
            "permission_denied"
        );
        let mut upgrade = url.into_client_request()?;
        upgrade
            .headers_mut()
            .insert("authorization", "Teammates-GitHub".parse()?);
        let (mut denied, _) = connect_async_with_config(upgrade, None, true).await?;
        assert!(wait_for_login(&mut denied).await.is_err());
        mock.await??;
        Ok(())
    };
    tokio::select! {
        result=server=>result,
        result=timeout(Duration::from_secs(15),scenario)=>result?,
    }
}

#[test]
fn grants_follow_an_account_across_restarts_and_renames() -> Result<()> {
    let root = tempfile::tempdir()?;
    let db = root.path().join("state");
    let store = Store::open_workspace(&db, root.path())?;
    let session = protocol::SessionId::random();
    let grant = Grants {
        sessions: vec![session],
        ..Grants::default()
    };
    assert!(store.set_github_access(42, None).is_err());
    store.github_login(42, "before")?;
    let original = Workspace::open(&db, root.path())?
        .store()
        .human_actor("github:42", "before");
    store.set_github_access(42, Some(grant))?;
    drop(store);
    let store = Store::open_workspace(&db, root.path())?;
    store.github_login(42, "renamed")?;
    store.github_login(43, "before")?;
    let workspace = Workspace::open(&db, root.path())?;
    let renamed = workspace.store().human_actor("github:42", "renamed");
    assert_eq!(original.id, renamed.id);
    assert_eq!(renamed.name, "renamed");
    assert_ne!(
        workspace.store().human_actor("github:43", "before").id,
        original.id
    );
    assert_eq!(store.github_access(42)?.sessions, [session]);
    assert!(store.github_access(43)?.sessions.is_empty());
    Ok(())
}
