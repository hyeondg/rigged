use super::*;
use teammates::acp::provider::{Access, serve_io};
use tokio::io::{DuplexStream, ReadHalf, WriteHalf};

#[derive(Clone)]
pub(super) enum Endpoint {
    Socket(PathBuf),
    Local(mpsc::Sender<DuplexStream>),
}

pub(super) struct Provider {
    input: WriteHalf<DuplexStream>,
    output: FramedRead<ReadHalf<DuplexStream>, LinesCodec>,
    sequence: u64,
    pub attachment: Value,
    endpoint: Endpoint,
}

async fn bridge(
    owner: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    transport: DuplexStream,
) -> Result<()> {
    let (reader, writer) = tokio::io::split(transport);
    serve_io(owner, Access::Editor, reader, writer).await
}

impl Provider {
    pub async fn open(endpoint: Endpoint, thread: Option<&str>) -> Result<Self> {
        let (stream, transport) = tokio::io::duplex(65536);
        let connection = match &endpoint {
            Endpoint::Socket(path) => tokio::spawn(bridge(
                tokio::net::UnixStream::connect(path).await?,
                transport,
            )),
            Endpoint::Local(sender) => {
                let (client, server) = tokio::io::duplex(65536);
                sender.send(server).await.context("workspace stopped")?;
                tokio::spawn(bridge(client, transport))
            }
        };
        tokio::spawn(async move {
            match connection.await {
                Ok(Ok(())) => (),
                Ok(Err(error)) => eprintln!("provider: {error:#}"),
                Err(error) => eprintln!("provider stopped: {error}"),
            }
        });
        let (output, input) = tokio::io::split(stream);
        let output = FramedRead::new(output, LinesCodec::new_with_max_length(MAX_FRAME_BYTES));
        let mut provider = Self {
            input,
            output,
            sequence: 0,
            attachment: Value::Null,
            endpoint,
        };
        let init = provider.request("initialize", json!({"protocolVersion":2,"info":{"name":"teammates-automation","version":env!("CARGO_PKG_VERSION")},"capabilities":{}})).await?;
        let capabilities = &init["capabilities"];
        ensure!(
            init["protocolVersion"] == 2 && capabilities.get("session").is_none(),
            "expected an ACP v2 workspace provider"
        );
        for group in ["workspace", "memory", "context"] {
            ensure!(
                capabilities["_meta"][format!("teammates/{group}")]["version"] == 1,
                "unsupported provider extension: {group}"
            );
        }
        let mut params = json!({"client_instance_id":protocol::ClientId::random()});
        if let Some(id) = thread {
            params["thread_id"] = json!(id);
        }
        provider.attachment = provider
            .request("_teammates/workspace.attach", params)
            .await?;
        Ok(provider)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        let mut bytes =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","method":method,"id":id,"params":params}))?;
        ensure!(bytes.len() <= MAX_FRAME_BYTES, "provider request too large");
        bytes.push(b'\n');
        let exchange = async {
            self.input.write_all(&bytes).await?;
            let frame = self
                .output
                .next()
                .await
                .context("workspace provider disconnected")??;
            let reply: Value = serde_json::from_str(&frame)?;
            ensure!(
                reply["jsonrpc"] == "2.0" && reply["id"] == id && reply.get("method").is_none(),
                "unexpected provider response"
            );
            if let Some(error) = reply.get("error") {
                bail!(
                    "{}: {}",
                    error["data"]["code"].as_str().unwrap_or("provider_error"),
                    error["message"]
                        .as_str()
                        .unwrap_or("workspace request failed")
                );
            }
            reply
                .get("result")
                .cloned()
                .context("missing provider result")
        };
        match tokio::time::timeout(std::time::Duration::from_secs(15), exchange).await {
            Ok(result) => result,
            Err(error) => {
                self.input.shutdown().await?;
                Err(error).context("workspace provider timed out")
            }
        }
    }

    pub async fn query(&mut self, thread: &str, method: &str, params: Value) -> Result<Value> {
        if self.attachment["thread_id"] == thread {
            return self.request(method, params).await;
        }
        let mut child = Self::open(self.endpoint.clone(), Some(thread)).await?;
        ensure!(
            child.attachment["workspace_id"] == self.attachment["workspace_id"]
                && child.attachment["thread_id"] == thread,
            "thread_mismatch: wrong checkout"
        );
        child.request(method, params).await
    }

    pub async fn status(&mut self) -> Result<Value> {
        self.request("_teammates/workspace.status", json!({})).await
    }
}
