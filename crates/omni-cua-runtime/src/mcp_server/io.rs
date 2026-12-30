use super::*;
use futures_util::{
    FutureExt, StreamExt,
    future::{BoxFuture, join_all},
    stream::FuturesUnordered,
};
use std::{io, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;

const OVERLOADED: i64 = -32000;
const OUTPUT_STALL: Duration = Duration::from_secs(1);
type Jobs = FuturesUnordered<BoxFuture<'static, io::Result<String>>>;

pub(super) async fn serve<R, W>(state: Arc<McpState>, reader: R, writer: W) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(128);
    let output = tokio::spawn(write_lines(writer, rx));
    let mut jobs = Jobs::new();
    // EOF, I/O failure and cancellation of the public future all close
    // the same lifetime signal. Cleanup must outlive the input reader.
    let (lifetime, closed) = tokio::sync::oneshot::channel::<()>();
    let owner = state.clone();
    let cleanup = tokio::spawn(async move {
        let _ = closed.await;
        let remaining = owner.sessions().take().unwrap_or_default();
        use crate::session_brain::direct::CLEANUP_FAILED;
        CLEANUP_FAILED
            .scope(std::cell::Cell::new(false), async {
                join_all(remaining.values().map(|s| s.brain.shutdown())).await;
                CLEANUP_FAILED.with(std::cell::Cell::get)
            })
            .await
    });
    let mut backlog = String::new();
    let result = receive(&state, reader, &tx, &mut jobs, &mut backlog).await;
    drop(lifetime);
    // Close admissions and release active input before polling queued writes.
    let unconfirmed = cleanup.await.map_err(io::Error::other)?;
    if !backlog.is_empty() {
        let _ = tx.send(backlog).await;
    }
    while let Some(reply) = jobs.next().await {
        let _ = tx.send(reply?).await;
    }
    drop(tx);
    output.await.map_err(io::Error::other)??;
    if unconfirmed {
        return Err(io::Error::other("input release is unconfirmed"));
    }
    result
}

// One owner sequences admission, revocation and first poll of each write.
// Pending device operations yield to the reader; they never hold a read permit.
async fn receive<R: AsyncRead + Unpin>(
    state: &Arc<McpState>,
    reader: R,
    tx: &mpsc::Sender<String>,
    jobs: &mut Jobs,
    backlog: &mut String,
) -> io::Result<()> {
    let ordinary = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    let mut reader = BufReader::new(reader);
    let mut bytes = Vec::new();
    let mut burst = 0;
    loop {
        // Bound read bursts so a busy input cannot starve stops or responses.
        if burst == MAX_CONCURRENT_REQUESTS {
            burst = 0;
            if let Some(Some(value)) = jobs.next().now_or_never() {
                respond(tx, backlog, value?)?;
            }
        }
        bytes.clear();
        let n = {
            let read = read_bounded_line(&mut reader, &mut bytes);
            tokio::pin!(read);
            loop {
                tokio::select! {
                    biased;
                    _=tx.closed()=>return Err(io::ErrorKind::BrokenPipe.into()),
                    permit=tx.reserve(), if !backlog.is_empty()=>{
                        permit.map_err(|_|io::ErrorKind::BrokenPipe)?.send(std::mem::take(backlog));
                    }
                    n=&mut read=>break n?,
                    Some(reply)=jobs.next(),if !jobs.is_empty()=>respond(tx, backlog,reply?)?,
                }
            }
        };
        if n == 0 {
            return Ok(());
        }
        burst += 1;
        let result = match parse(&bytes) {
            Ok(Some(req)) => enqueue(state.clone(), &ordinary, jobs, req),
            Ok(None) => continue,
            Err(e) => Err(e),
        };
        if let Err(resp) = result {
            respond(tx, backlog, resp.to_string())?;
        }
    }
}

fn enqueue(
    state: Arc<McpState>,
    ordinary: &Arc<Semaphore>,
    jobs: &mut Jobs,
    mut req: JsonRpcRequest,
) -> Result<(), Value> {
    let Some(id) = req.id.take() else {
        return Ok(());
    };
    let call = decode(req, &id);
    let is_stop = matches!(call, Ok(Tool::StopSession(_)));
    let permit = if is_stop {
        None
    } else {
        Some(ordinary.clone().try_acquire_owned().map_err(|_| {
            jsonrpc_error(id.clone(), OVERLOADED, "too many concurrent MCP requests")
        })?)
    };
    let mut task_signal = None;
    let mut action: BoxFuture<'static, Value> = match call? {
        Tool::CreateSession(a) => Box::pin(async move { tool_create_session(&state, *a).await }),
        Tool::ScanDevice(a) => Box::pin(async move { tool_scan_device(&state, a).await }),
        Tool::DeleteSession(a) | Tool::StopSession(a) => {
            let action = revoke(&state, &a.session_id, &id, !is_stop)?;
            let worker = tokio::spawn(async move {
                let _permit = permit;
                jsonrpc_ok(id, action.await).to_string()
            });
            jobs.push(Box::pin(worker.map(|r| r.map_err(io::Error::other))));
            return Ok(());
        }
        Tool::ExecuteAtoms(a) => {
            let Session { brain, fence, .. } = admit(&state, &a.session_id, &id)?;
            Box::pin(tool_execute_atoms(brain, a, fence.subscribe()))
        }
        Tool::RunTask(a) => {
            let Session { brain, fence, .. } = admit(&state, &a.session_id, &id)?;
            task_signal = Some(fence.subscribe());
            Box::pin(tool_run_task(brain, *a))
        }
    };
    jobs.push(Box::pin(async move {
        // Register run_task synchronously with the connection before handing
        // its pending stream to a worker. Direct atoms recheck at registration.
        if let Some(signal) = task_signal {
            if signal.has_changed().unwrap_or(true) {
                let err = tool_err(AtomErrorCode::Cancelled, "task cancelled before dispatch");
                return Ok(jsonrpc_ok(id, err).to_string());
            }
            if let Some(reply) = action.as_mut().now_or_never() {
                return Ok(jsonrpc_ok(id, reply).to_string());
            }
        }
        // Keep device work and large receipt serialization off the input loop.
        tokio::spawn(async move {
            let _permit = permit;
            jsonrpc_ok(id, action.await).to_string()
        })
        .await
        .map_err(io::Error::other)
    }));
    Ok(())
}

impl Session {
    // Admission and each device dispatch must check the same live scope.
    // An implicit cleanup can fail without a stop RPC changing the watch.
    pub(super) fn writable(&self, sessions: &Sessions) -> bool {
        !sessions.values().any(|s| {
            self.conflicts(s)
                && (s.brain.input_unconfirmed()
                    || (self.key == s.key
                        && !Arc::ptr_eq(&self.brain, &s.brain)
                        && s.brain.owns_input())
                    || !matches!(*s.fence.borrow(), Stop::Clean | Stop::Exposed))
        })
    }

    fn conflicts(&self, other: &Self) -> bool {
        // Managed sessions arbitrate their own grants, queue and revocation
        // by generation and application. A waiting task cannot stop the owner.
        if self.brain.managed_session().is_some() && other.brain.managed_session().is_some() {
            return Arc::ptr_eq(&self.brain, &other.brain);
        }
        // A missing identity cannot prove that two endpoints are isolated.
        self.key.is_empty() || other.key.is_empty() || self.key == other.key
    }
}

fn busy(id: &Value) -> Value {
    jsonrpc_error(
        id.clone(),
        OVERLOADED,
        "session stop pending or unconfirmed",
    )
}

fn admit(state: &McpState, sid: &str, id: &Value) -> Result<Session, Value> {
    let sessions = state.sessions();
    let map = sessions.as_ref().ok_or_else(|| busy(id))?;
    let active = map
        .get(sid)
        .ok_or_else(|| jsonrpc_ok(id.clone(), session_not_found(sid)))?;
    if !active.writable(map) {
        return Err(busy(id));
    }
    active.fence.send_if_modified(|status| {
        if matches!(status, Stop::Clean) {
            *status = Stop::Exposed;
            return true;
        }
        false
    });
    Ok(active.clone())
}

fn revoke(
    state: &Arc<McpState>,
    sid: &str,
    id: &Value,
    delete: bool,
) -> Result<BoxFuture<'static, Value>, Value> {
    let sessions = state.sessions();
    let map = sessions.as_ref().ok_or_else(|| busy(id))?;
    let target = map
        .get(sid)
        .ok_or_else(|| jsonrpc_ok(id.clone(), session_not_found(sid)))?;
    if let Stop::Pending { explicit, .. } = &*target.fence.borrow()
        && (*explicit || delete)
    {
        return Err(busy(id));
    }
    // Only share individual device acknowledgements. Even when a previous
    // request is already stopping the target, compute this request's scope.
    let mut waiting = Vec::new();
    let mut reserved = Vec::new();
    for session in map.values().filter(|s| target.conflicts(s)) {
        let direct = session.brain.session_id() == sid;
        session.fence.send_if_modified(|status| {
            // A task cleanup can finish after a successful explicit stop.
            // A failed stop of a never-used session has no input to reclaim
            // on behalf of another alias. Its own fence still blocks writes.
            let unconfirmed = matches!(status, Stop::Clean) && session.brain.input_unconfirmed();
            match status {
                Stop::Clean | Stop::Failed { exposed: false } if !direct && !unconfirmed => {
                    return false;
                }
                Stop::Pending { explicit, ack } => {
                    *explicit |= direct;
                    waiting.push(ack.clone());
                    return false;
                }
                _ => {}
            }
            // A failed release is still owed even after the original batch
            // finished. Only the request reserving this stop settles its state.
            let exposed =
                unconfirmed || matches!(status, Stop::Exposed | Stop::Failed { exposed: true });
            reserved.push((waiting.len(), session.fence.clone(), exposed));
            let device = session.brain.clone();
            // Shared futures are first polled by join_all, after watch has
            // published every revocation. Never launch a worker inside the
            // watch mutation: a worker could acknowledge the old version.
            let ack = async move {
                let worker = tokio::spawn(async move {
                    crate::session_brain::direct::DELETING
                        .scope(delete && direct, device.stop())
                        .await
                        .map_err(|err| device_tool_err(&err))
                });
                worker.await.unwrap_or_else(|_| {
                    Err(tool_err(
                        AtomErrorCode::DeviceDisconnected,
                        "stop not confirmed",
                    ))
                })
            }
            .boxed()
            .shared();
            waiting.push(ack.clone());
            *status = Stop::Pending {
                explicit: direct,
                ack,
            };
            true
        });
    }
    let brain = target.brain.clone();
    let state = state.clone();
    Ok(Box::pin(async move {
        let results = join_all(waiting).await;
        let id = brain.session_id();
        if delete && results.iter().all(Result::is_ok) {
            // A negative peer acknowledgement must leave the target reachable
            // for a retry, and the fence stays closed throughout teardown.
            brain.shutdown().await;
            if let Some(map) = state.sessions().as_mut() {
                map.remove(id);
            }
        }
        for (index, fence, exposed) in reserved {
            fence.send_replace(if results[index].is_ok() {
                Stop::Clean
            } else {
                Stop::Failed { exposed }
            });
        }
        if let Some(error) = results.into_iter().find_map(Result::err) {
            return error;
        }
        if delete {
            tool_ok(json!({"deleted":true,"session_id":id}))
        } else {
            tool_ok(json!({"stopped":true,"session_id":id,"deploy_mode":brain.deploy_mode()}))
        }
    }))
}

fn parse(bytes: &[u8]) -> Result<Option<JsonRpcRequest>, Value> {
    if bytes.len() > MAX_LINE_BYTES {
        return Err(jsonrpc_error(
            Value::Null,
            JSONRPC_INVALID_REQUEST,
            "JSON-RPC request exceeds maximum allowed line size",
        ));
    }
    let line = std::str::from_utf8(bytes)
        .map_err(|_| jsonrpc_error(Value::Null, JSONRPC_PARSE_ERROR, "invalid UTF-8 input"))?
        .trim();
    if line.is_empty() {
        return Ok(None);
    }
    serde_json::from_str(line).map(Some).map_err(|err| {
        jsonrpc_error(
            Value::Null,
            JSONRPC_PARSE_ERROR,
            &format!("malformed JSON-RPC request: {err}"),
        )
    })
}

// The reader may run an entire burst before stdout gets scheduled.
// Coalesce overflow in wire order, bounded by bytes, without waiting for
// the writer before reading a stop. The writer adds the final newline.
fn respond(tx: &mpsc::Sender<String>, backlog: &mut String, value: String) -> io::Result<()> {
    if backlog.is_empty() {
        match tx.try_reserve() {
            Ok(permit) => {
                permit.send(value);
                return Ok(());
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            Err(mpsc::error::TrySendError::Full(_)) => {}
        }
    }
    if backlog.len() + value.len() + 1 > MAX_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "MCP output backlog exceeded",
        ));
    }
    if !backlog.is_empty() {
        backlog.push('\n');
    }
    backlog.push_str(&value);
    Ok(())
}

async fn write_lines<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut rx: mpsc::Receiver<String>,
) -> io::Result<()> {
    while let Some(mut line) = rx.recv().await {
        line.push('\n');
        // Tokio stdout may buffer a complete write in a blocking worker.
        // Bound each transfer, not the total time to deliver a large response.
        for chunk in line.as_bytes().chunks(4096) {
            let mut rest = chunk;
            while !rest.is_empty() {
                let n = tokio::time::timeout(OUTPUT_STALL, writer.write(rest)).await??;
                if n == 0 {
                    return Err(io::ErrorKind::WriteZero.into());
                }
                rest = &rest[n..];
            }
        }
        tokio::time::timeout(OUTPUT_STALL, writer.flush()).await??;
    }
    Ok(())
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    out: &mut Vec<u8>,
) -> Result<usize, std::io::Error> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        let (consume, found_nl) = match available.iter().position(|b| *b == b'\n') {
            Some(idx) => (idx + 1, true),
            None => (available.len(), false),
        };
        if out.len() <= MAX_LINE_BYTES {
            let remaining = (MAX_LINE_BYTES + 1).saturating_sub(out.len());
            out.extend_from_slice(&available[..consume.min(remaining)]);
        }
        reader.consume(consume);
        total = total.saturating_add(consume);
        if found_nl {
            return Ok(total);
        }
    }
}
