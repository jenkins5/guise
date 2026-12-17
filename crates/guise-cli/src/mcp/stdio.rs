//! MCP over standard input and output: the client starts `guise mcp` and the two talk
//! through its pipes, one JSON-RPC message per line.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio::task::{AbortHandle, JoinSet};
use tracing::{debug, warn};

use super::{Era, McpServer, Message, RpcError, check_modern, modern_version, parse, response};

/// How long tool calls that are still running get to finish once the input has ended.
/// A client that closes the input is not waiting for answers any more; this is for
/// requests piped in from a file or a shell, whose end follows them at once.
const END_OF_INPUT_GRACE: Duration = Duration::from_secs(2);

/// The calls that are running, by the id of their request, so that a client can cancel
/// one.
type Running = Arc<Mutex<HashMap<String, AbortHandle>>>;

/// Serves one client until its input ends.
///
/// Nothing but protocol messages is written to `output`; a client reads every line of
/// it as one.
pub async fn serve<R, W>(server: McpServer, input: R, output: W)
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (answers, mut outbox) = mpsc::unbounded_channel::<Value>();
    let writer = tokio::spawn(async move {
        let mut output = output;
        while let Some(message) = outbox.recv().await {
            // Serialized JSON has no line breaks of its own, so a message is one line.
            let mut line = message.to_string();
            line.push('\n');
            if output.write_all(line.as_bytes()).await.is_err() || output.flush().await.is_err() {
                // The client is not reading any more. Its end of the input follows.
                break;
            }
        }
    });

    let running: Running = Arc::default();
    let mut calls = JoinSet::new();
    // Whether this client began with `initialize`, which is what makes its requests
    // legacy ones from then on.
    let mut initialized = false;

    let mut input = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        match input.read_until(b'\n', &mut line).await {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                warn!("reading the client's messages failed: {err}");
                break;
            }
        }
        // Calls that have ended are of no further interest.
        while calls.try_join_next().is_some() {}
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }

        let (id, method, params) = match parse(&line) {
            Ok(Message::Request { id, method, params }) => (id, method, params),
            Ok(Message::Notification { method, params }) => {
                if method == "notifications/cancelled" {
                    cancel(&running, &params);
                }
                continue;
            }
            Ok(Message::Response) => continue,
            Err((id, error)) => {
                let _ = answers.send(response(id.as_ref(), Err(error)));
                continue;
            }
        };

        let era = if modern_version(&params).is_some() {
            Era::Modern
        } else if initialized || method == "initialize" || method == "ping" {
            Era::Legacy
        } else {
            // Neither generation: the answer says what both expect. `check_modern` is
            // what finds the version missing.
            let missing = check_modern(&params).err().unwrap_or_else(|| {
                RpcError::invalid_params("this request names no protocol version")
            });
            let _ = answers.send(response(Some(&id), Err(missing)));
            continue;
        };

        if method != "tools/call" {
            // Answered in place: these take no time, and their order is then the order
            // they were asked in.
            let outcome = server.answer(era, &method, &params).await;
            initialized |= method == "initialize" && era == Era::Legacy && outcome.is_ok();
            let _ = answers.send(response(Some(&id), outcome));
            continue;
        }

        // A tool call may take as long as a page takes to load, and others are not to
        // wait for it.
        let key = id.to_string();
        let server = server.clone();
        let answers = answers.clone();
        let ended = Arc::clone(&running);
        let ended_key = key.clone();
        // Held across the spawn, so that the call cannot end before it is on record.
        let mut on_record = running.lock().unwrap_or_else(|e| e.into_inner());
        let call = calls.spawn(async move {
            let outcome = server.answer(era, &method, &params).await;
            ended
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&ended_key);
            let _ = answers.send(response(Some(&id), outcome));
        });
        on_record.insert(key, call);
        drop(on_record);
    }

    let unfinished = async { while calls.join_next().await.is_some() {} };
    if tokio::time::timeout(END_OF_INPUT_GRACE, unfinished)
        .await
        .is_err()
    {
        debug!("the input ended with tool calls still running; they are abandoned");
        calls.shutdown().await;
    }
    drop(answers);
    let _ = writer.await;
}

/// Stops the call a `notifications/cancelled` names. Nothing more is sent for it.
fn cancel(running: &Running, params: &Value) {
    let Some(id) = params.get("requestId") else {
        return;
    };
    let call = running
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id.to_string());
    if let Some(call) = call {
        debug!(request = %id, "tool call cancelled by the client");
        call.abort();
    }
}
