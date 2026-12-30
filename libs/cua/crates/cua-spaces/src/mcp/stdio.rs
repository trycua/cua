//! MCP over stdio: newline-delimited JSON-RPC.
//!
//! A message is one line; a chunk boundary can fall anywhere, so input is
//! read line by line (never "the first line of a chunk", the framer bug
//! `FRICTION.md` §1 describes). Lines are bounded so a peer that never sends
//! a newline cannot grow memory without limit. Requests are handled
//! concurrently (a slow `create_space` does not block `ping`); responses are
//! written whole, one per line, and never interleave.

use super::{McpServer, codes, error};
use serde_json::Value;
use std::sync::Arc;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};

/// Longest accepted message line (16 MiB).
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// Serves until `input` reaches EOF. In-flight calls finish before return.
pub async fn serve<R, W>(server: McpServer, input: R, output: W) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        let mut output = output;
        while let Some(line) = rx.recv().await {
            output.write_all(line.as_bytes()).await?;
            output.write_all(b"\n").await?;
            output.flush().await?;
        }
        Ok::<_, std::io::Error>(())
    });
    let server = Arc::new(server);
    let mut reader = BufReader::new(input);
    let mut tasks = tokio::task::JoinSet::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = (&mut reader)
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        if n == 0 {
            break;
        }
        if line.len() > MAX_LINE_BYTES && !line.ends_with(b"\n") {
            let _ = tx
                .send(error(Value::Null, codes::INVALID_REQUEST, "message too large").to_string());
            discard_line(&mut reader).await?;
            continue;
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(text) {
            Ok(v) => v,
            Err(e) => {
                let _ = tx.send(error(Value::Null, codes::PARSE_ERROR, &e.to_string()).to_string());
                continue;
            }
        };
        let server = server.clone();
        let tx = tx.clone();
        tasks.spawn(async move {
            if let Some(response) = server.handle(message).await {
                let _ = tx.send(response.to_string());
            }
        });
        // Reap finished tasks so the set stays small.
        while tasks.try_join_next().is_some() {}
    }
    while tasks.join_next().await.is_some() {}
    drop(tx);
    writer.await.map_err(std::io::Error::other)??;
    Ok(())
}

/// Drops input up to and including the next newline (or EOF), holding none
/// of it: however long an oversized line is, its tail is never read as a
/// message of its own.
async fn discard_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> std::io::Result<()> {
    loop {
        let buf = reader.fill_buf().await?;
        let (used, ended) = match buf.iter().position(|b| *b == b'\n') {
            Some(at) => (at + 1, true),
            None => (buf.len(), buf.is_empty()),
        };
        reader.consume(used);
        if ended {
            return Ok(());
        }
    }
}

/// Serves on the process's stdin/stdout. Diagnostics must go to stderr.
pub async fn serve_process_stdio(server: McpServer) -> std::io::Result<()> {
    serve(server, tokio::io::stdin(), tokio::io::stdout()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// However long the line, its tail is part of it: a request hidden in
    /// there is data, not a message.
    #[tokio::test]
    async fn the_tail_of_an_oversized_line_is_never_a_message() {
        let home = tempfile::tempdir().unwrap();
        let server = McpServer::new(crate::Spaces::builder().home(home.path()).build());
        let mut input = vec![b'x'; 2 * MAX_LINE_BYTES + 1];
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\"}\n");
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"ping\"}\n");
        let (output, mut answers) = tokio::io::duplex(64 * 1024);
        serve(server, &input[..], output).await.unwrap();
        let mut text = String::new();
        answers.read_to_string(&mut text).await.unwrap();
        let ids: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].clone())
            .collect();
        assert_eq!(ids, [Value::Null, 8.into()], "{text}");
    }
}
