//! Browser access, the running part: the tunnel inside the Vrspi server.
//!
//! Contract: `.local/prd/vrspi-browser-connect.md`, "Spec v2" sections 5-7.
//! The supervisor follows the settings `vrspi device connect` writes
//! (`crate::device_access`) and keeps one outbound WebSocket to the relay
//! while browser access is on. Each stream the relay opens is piped to this
//! machine's own client socket, the same one a local `vrspi` attaches to.
//!
//! It never touches `App` state: it reads its settings from disk, reports its
//! status to a file, and costs one poll of two small files every few seconds
//! while idle.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, Semaphore};

use super::device_tunnel::{
    after_close, after_refusal, data_frames, AfterClose, Backoff, CloseReason, Frame, OpenFail,
    Reaction, Status, Streams, MAX_MESSAGE, MAX_SEND_DATA, PING_INTERVAL, SILENCE_LIMIT,
    STREAM_CREDIT,
};
use crate::net::websocket::{self, Message};

/// How often the supervisor re-reads the settings when nothing else happens.
const SETTINGS_POLL: Duration = Duration::from_secs(3);

/// What the supervisor needs to run a tunnel; a change restarts it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Wanted {
    tunnel_url: String,
    token: String,
}

/// Reads what should be running right now, from the files `device connect`
/// and `device disconnect` write.
fn wanted() -> Option<Wanted> {
    let settings = crate::device_access::load_settings().ok().flatten()?;
    if !settings.browser_access || settings.session != crate::session::active_name() {
        return None;
    }
    let relay = settings.relay_url?;
    let tunnel_url = settings.tunnel_url?;
    if !crate::device_access::tunnel_url_matches(&relay, &tunnel_url) {
        return None;
    }
    Some(Wanted {
        tunnel_url,
        token: crate::device_access::read_token()?,
    })
}

/// Whether this server owns the status report. A server for another session,
/// or one that never ran browser access, must not overwrite it.
fn owns_status() -> bool {
    crate::device_access::load_settings()
        .ok()
        .flatten()
        .is_some_and(|settings| settings.session == crate::session::active_name())
}

fn report(status: &Status) {
    if let Err(err) = crate::device_access::write_status(status) {
        tracing::warn!(%err, "could not record browser access status");
    }
}

/// Starts the supervisor on the current Tokio runtime. Called once by the
/// server; idle unless browser access is on for this session.
pub(crate) fn spawn_supervisor() {
    tokio::spawn(supervise(crate::server::socket_paths::client_socket_path()));
}

async fn supervise(client_socket: PathBuf) {
    // The tunnel task for what is wanted now. A task that stopped for good
    // (revoked, replaced, too old) keeps its entry, so nothing restarts it
    // until the settings change, for example by `vrspi device connect`.
    let mut running: Option<(Wanted, tokio::task::JoinHandle<()>)> = None;
    loop {
        let wanted = wanted();
        if wanted.as_ref() != running.as_ref().map(|(current, _)| current) {
            if let Some((_, task)) = running.take() {
                task.abort();
            }
            match wanted {
                Some(wanted) => {
                    let task = tokio::spawn(keep_tunnel(wanted.clone(), client_socket.clone()));
                    running = Some((wanted, task));
                }
                None if owns_status() => report(&Status::Off),
                None => {}
            }
        }
        tokio::time::sleep(SETTINGS_POLL).await;
    }
}

/// Pseudo-random fraction in `[0, 1)` for backoff jitter; no dependency needed.
fn jitter() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    f64::from(nanos % 1_000_000) / 1_000_000.0
}

/// Keeps the tunnel up until the relay says to stop.
async fn keep_tunnel(wanted: Wanted, client_socket: PathBuf) {
    let mut backoff = Backoff::default();
    loop {
        report(&Status::Connecting);
        let limits = websocket::Limits {
            max_frame_bytes: 64 * 1024,
            max_message_bytes: MAX_MESSAGE,
            connect_timeout: Duration::from_secs(8),
        };
        let started = Instant::now();
        let decision = match websocket::connect_device(&wanted.tunnel_url, &wanted.token, limits)
            .await
        {
            Ok(socket) => {
                report(&Status::Online);
                tracing::info!("browser access tunnel online");
                let code = run_tunnel(socket, &client_socket).await;
                tracing::info!(?code, lasted = ?started.elapsed(), "browser access tunnel ended");
                backoff.tunnel_ended(started.elapsed());
                // A 4401 right after `connect` rotated the token is the old
                // tunnel being retired, not this machine being revoked.
                let rotated = crate::device_access::read_token().as_deref() != Some(&wanted.token);
                after_close(code, rotated)
            }
            Err(websocket::Error::Rejected(status)) => {
                tracing::warn!(status, "relay refused the browser access tunnel");
                let decision = after_refusal(status);
                if decision == AfterClose::Reconnect {
                    report(&Status::Error(format!(
                        "app.vrspi.com refused the connection ({status}); retrying"
                    )));
                }
                decision
            }
            Err(err) => {
                tracing::warn!(%err, "could not reach the relay for browser access");
                report(&Status::Error(format!(
                    "cannot reach app.vrspi.com ({err}); retrying"
                )));
                AfterClose::Reconnect
            }
        };
        match decision {
            AfterClose::Reconnect => {
                let delay = backoff.next(jitter());
                tokio::time::sleep(delay).await;
            }
            AfterClose::Stop(status) => {
                // During a server handoff the new server takes the tunnel
                // over (4409); only the process that still owns the report
                // may say the tunnel was replaced.
                let ours = crate::device_access::read_status()
                    .is_none_or(|report| report.pid == std::process::id());
                if status != Status::Replaced || ours {
                    report(&status);
                }
                return;
            }
        }
    }
}

/// What the stream threads tell the tunnel.
enum Event {
    Opened(u32),
    OpenFailed(u32),
    Data(u32, Vec<u8>),
    Consumed(u32, usize),
    LocalClosed(u32),
}

/// The tunnel's handle on one stream's local connection.
struct Local {
    /// Bytes from the relay, written to the local socket by the stream's writer.
    to_local: mpsc::UnboundedSender<Vec<u8>>,
    /// Mirrors the credit the relay has granted for sending; the reader may
    /// only read as much as it holds, which bounds memory per stream.
    send_permits: Arc<Semaphore>,
    closed: Arc<AtomicBool>,
}

impl Drop for Local {
    fn drop(&mut self) {
        // Wake a reader waiting for credit, and stop it at its next read.
        self.closed.store(true, Ordering::Release);
        self.send_permits.close();
    }
}

async fn send_frame<S>(sink: &mut S, frame: &Frame) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
{
    sink.send(Message::Binary(frame.encode().into()))
        .await
        .is_ok()
}

async fn close_with<S>(sink: &mut S, code: u16)
where
    S: futures_util::Sink<Message> + Unpin,
{
    use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
    let _ = sink
        .send(Message::Close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: "".into(),
        })))
        .await;
}

/// Runs one connected tunnel until it ends; returns the relay's close code.
async fn run_tunnel(socket: websocket::Socket, client_socket: &std::path::Path) -> Option<u16> {
    let (mut sink, mut source) = socket.split();
    let (events_tx, mut events) = mpsc::channel::<Event>(64);
    let runtime = tokio::runtime::Handle::current();
    let mut streams = Streams::default();
    let mut locals: HashMap<u32, Local> = HashMap::new();
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_heard = Instant::now();

    loop {
        let silence = tokio::time::sleep_until((last_heard + SILENCE_LIMIT).into());
        tokio::select! {
            message = source.next() => {
                let message = match message {
                    Some(Ok(message)) => message,
                    Some(Err(_)) | None => return None,
                };
                last_heard = Instant::now();
                match message {
                    Message::Binary(bytes) => {
                        let frame = match Frame::decode(&bytes) {
                            Ok(frame) => frame,
                            Err(err) => {
                                close_with(&mut sink, err.close_code()).await;
                                return Some(err.close_code());
                            }
                        };
                        let reaction = streams.on_frame(frame);
                        if !react(reaction, &mut sink, &mut locals, &events_tx, &runtime, client_socket).await {
                            return None;
                        }
                    }
                    Message::Text(_) => {
                        close_with(&mut sink, 4400).await;
                        return Some(4400);
                    }
                    Message::Ping(payload) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            return None;
                        }
                    }
                    Message::Close(frame) => return frame.map(|frame| u16::from(frame.code)),
                    Message::Pong(_) | Message::Frame(_) => {}
                }
            }
            _ = ping.tick() => {
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return None;
                }
            }
            _ = silence => {
                tracing::info!("browser access tunnel went silent; reconnecting");
                return None;
            }
            Some(event) = events.recv() => {
                let frames: Vec<Frame> = match event {
                    Event::Opened(stream) => vec![Frame::OpenOk { stream }],
                    Event::OpenFailed(stream) => {
                        streams.remove(stream);
                        locals.remove(&stream);
                        vec![Frame::OpenFail { stream, reason: OpenFail::ServerNotRunning }]
                    }
                    Event::Data(stream, bytes) => {
                        // The reader already holds credit for these bytes, so
                        // spending it here can only fail if the two disagree.
                        let spent = streams.get_mut(stream).map(|state| state.send.spend(bytes.len()));
                        match spent {
                            Some(true) => data_frames(stream, &bytes).collect(),
                            Some(false) => {
                                streams.remove(stream);
                                locals.remove(&stream);
                                vec![Frame::Close { stream, reason: CloseReason::FlowControl }]
                            }
                            None => Vec::new(),
                        }
                    }
                    Event::Consumed(stream, len) => streams.consumed(stream, len).into_iter().collect(),
                    Event::LocalClosed(stream) => {
                        if streams.get_mut(stream).is_some() {
                            streams.remove(stream);
                            locals.remove(&stream);
                            vec![Frame::Close { stream, reason: CloseReason::LocalClosed }]
                        } else {
                            Vec::new()
                        }
                    }
                };
                for frame in &frames {
                    if !send_frame(&mut sink, frame).await {
                        return None;
                    }
                }
            }
        }
    }
}

/// Applies one reaction. `false` means the tunnel can no longer be written.
async fn react<S>(
    reaction: Reaction,
    sink: &mut S,
    locals: &mut HashMap<u32, Local>,
    events: &mpsc::Sender<Event>,
    runtime: &tokio::runtime::Handle,
    client_socket: &std::path::Path,
) -> bool
where
    S: futures_util::Sink<Message> + Unpin,
{
    match reaction {
        Reaction::OpenLocal { stream } => {
            let local = open_local(stream, client_socket, events.clone(), runtime.clone());
            locals.insert(stream, local);
            true
        }
        Reaction::Reply(frame) => send_frame(sink, &frame).await,
        Reaction::Deliver { stream, bytes } => {
            if let Some(local) = locals.get(&stream) {
                let _ = local.to_local.send(bytes);
            }
            true
        }
        Reaction::MaySend { stream, increment } => {
            if let Some(local) = locals.get(&stream) {
                local.send_permits.add_permits(increment as usize);
            }
            true
        }
        Reaction::Drop { stream, reply } => {
            locals.remove(&stream);
            match reply {
                Some(frame) => send_frame(sink, &frame).await,
                None => true,
            }
        }
        Reaction::Ignore => true,
    }
}

/// Connects one stream to the local client socket on its own threads.
///
/// Two plain threads per stream, because Windows named pipes cannot be polled:
/// one reads the local socket, one writes to it. A stream lives as long as a
/// browser tab, and at most 8 exist per tunnel.
fn open_local(
    stream: u32,
    client_socket: &std::path::Path,
    events: mpsc::Sender<Event>,
    runtime: tokio::runtime::Handle,
) -> Local {
    let (to_local, mut from_tunnel) = mpsc::unbounded_channel::<Vec<u8>>();
    let send_permits = Arc::new(Semaphore::new(STREAM_CREDIT as usize));
    let closed = Arc::new(AtomicBool::new(false));
    let local = Local {
        to_local,
        send_permits: Arc::clone(&send_permits),
        closed: Arc::clone(&closed),
    };
    let path = client_socket.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("vrspi-browser-stream".into())
        .spawn(move || {
            let connection = match crate::ipc::connect_local_stream(&path) {
                Ok(connection) => Arc::new(connection),
                Err(err) => {
                    tracing::info!(%err, "browser stream: local server not reachable");
                    let _ = events.blocking_send(Event::OpenFailed(stream));
                    return;
                }
            };
            if events.blocking_send(Event::Opened(stream)).is_err() {
                return;
            }
            let writer_connection = Arc::clone(&connection);
            let writer_events = events.clone();
            let writer_closed = Arc::clone(&closed);
            let writer = std::thread::Builder::new()
                .name("vrspi-browser-stream-write".into())
                .spawn(move || {
                    while let Some(bytes) = from_tunnel.blocking_recv() {
                        let mut out = &*writer_connection;
                        if out.write_all(&bytes).and_then(|()| out.flush()).is_err() {
                            break;
                        }
                        if writer_events
                            .blocking_send(Event::Consumed(stream, bytes.len()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    writer_closed.store(true, Ordering::Release);
                    // Unix: the server sees end-of-input and drops this
                    // client, which also ends the reader below.
                    #[cfg(unix)]
                    let _ = crate::ipc::shutdown_local_stream_write(&writer_connection);
                });
            if writer.is_err() {
                let _ = events.blocking_send(Event::LocalClosed(stream));
                return;
            }
            let mut buf = vec![0u8; MAX_SEND_DATA];
            loop {
                let read = match (&*connection).read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => read,
                };
                if closed.load(Ordering::Acquire) {
                    break;
                }
                // Wait for the relay to grant credit for these bytes.
                let permit = runtime.block_on(send_permits.acquire_many(read as u32));
                match permit {
                    Ok(permit) => permit.forget(),
                    Err(_) => break,
                }
                if events
                    .blocking_send(Event::Data(stream, buf[..read].to_vec()))
                    .is_err()
                {
                    break;
                }
            }
            let _ = events.blocking_send(Event::LocalClosed(stream));
        });
    if let Err(err) = spawned {
        tracing::warn!(%err, "could not start a browser stream");
    }
    local
}
