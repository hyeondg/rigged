//! ACP v2 framing and the dedicated workspace extension endpoint.
pub mod provider;

use agent_client_protocol::{self as sdk, Agent, Client, UntypedMessage};
use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use protocol::{MAX_FRAME_BYTES, Method};
use sdk::v2::{ConnectionTo, Dispatch, Responder, schema};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_util::codec::{FramedRead, LinesCodec};

pub fn transport(
    reader: impl tokio::io::AsyncRead + Send,
    writer: impl AsyncWrite + Unpin + Send,
) -> (
    impl futures_util::Sink<String, Error = std::io::Error> + Send,
    impl futures_util::Stream<Item = std::io::Result<String>> + Send,
) {
    let input = FramedRead::new(reader, LinesCodec::new_with_max_length(MAX_FRAME_BYTES))
        .map(|line| line.map_err(std::io::Error::other));
    let output = futures_util::sink::unfold(writer, async |mut writer, line: String| {
        if line.len() > MAX_FRAME_BYTES {
            return Err(std::io::Error::other("ACP frame exceeds the size limit"));
        }
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        Ok(writer)
    });
    (output, input)
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= MAX_FRAME_BYTES,
        "ACP frame exceeds the size limit"
    );
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}
