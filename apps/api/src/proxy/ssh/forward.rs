//! Multiplexed SSH TCP forwarding through the operator's authenticated
//! ControlMaster.
//!
//! One WebSocket leg is a *tunnel*. A tunnel carries at most [`MAX_STREAMS`]
//! concurrent destination connections; every connection is a mux-only
//! `ssh -S <control socket> -W <target>` sidecar that reuses the master that
//! already authenticated. Nothing in this module opens a listener: `-L`, `-R`
//! and `-D` are never passed, and a missing master makes the sidecar fail
//! closed instead of dialing the destination itself.
//!
//! Admission is bounded twice: per session ([`MAX_TUNNELS_PER_SESSION`]
//! tunnels, [`MAX_STREAMS`] streams each) and process-wide
//! ([`MAX_FORWARD_TUNNELS_GLOBAL`] tunnels, [`MAX_FORWARD_STREAMS_GLOBAL`]
//! sidecars). Every stream costs one sidecar process, so the global stream cap
//! also bounds the processes and pipes this proxy can hold. Hitting either
//! stream cap ends the whole tunnel and with it every child, because a tunnel
//! that cannot serve its clients must not keep half its sidecars alive.
//!
//! Backpressure is bounded by memory, not by time: a valid peer may be slow for
//! as long as it likes. At the documented caps one tunnel can queue at most 8
//! outbound frames, 8 stream-event frames, one undelivered socket frame and,
//! per stream, 2 inbound frames plus up to 4 in flight (one client→remote write
//! and three client-bound frames): ≈ 7 MiB of 64 KiB frames. Transfer sends
//! remain select arms, so a stalled client→remote queue never stops
//! remote-output draining and a stalled client→remote write never stops the
//! stream's own stdout read. Tunnel shutdown cancels and reaps stream tasks.

use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use piping_contracts::ssh_forward::{
    Direction, FORWARD_TICKET_HEADER, ForwardTarget, Frame, MAX_DATA, MAX_ERROR, MAX_STREAMS,
    MAX_TUNNELS_PER_SESSION, Payload,
};
use tokio::process::Command;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

use crate::integrations::proxy::{ProxyWsMode, validate_proxy_ws_token_from_provider};

use super::*;

/// Process-wide tunnel cap. A tunnel is one forwarding WebSocket leg.
const MAX_FORWARD_TUNNELS_GLOBAL: usize = 64;
/// Process-wide sidecar cap. A stream is one mux-only `ssh -W` process.
const MAX_FORWARD_STREAMS_GLOBAL: usize = 256;
/// Frames buffered for the socket writer. The writer awaits the socket, so a
/// slow client stops the tunnel owner at this bound instead of growing memory.
const FORWARD_OUTBOUND_CAPACITY: usize = 8;
/// Frames buffered between sidecar stream tasks and the tunnel owner.
const FORWARD_STREAM_EVENTS_CAPACITY: usize = 8;
/// Ordered client→remote frames buffered per stream before the tunnel owner
/// stops accepting further client data for that stream.
const FORWARD_INBOUND_CAPACITY: usize = 2;
/// Upper bound only for teardown traffic: the final client close frame, the
/// writer join, the JoinSet drain and the post-exit stdout drain. It is
/// deliberately *not* applied to ordinary DATA sends or stdin writes, because a
/// valid peer may be backpressured for far longer; those are bounded by memory
/// and stay cancellable through the select arms instead.
const FORWARD_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(2);
/// Bound for reaping the sidecar task set on teardown.
const FORWARD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// Bytes drained from a sidecar's stdout after it exited. The child is gone, so
/// this only covers what a lingering grandchild could still write; the drain
/// itself is bounded per read by [`FORWARD_TEARDOWN_TIMEOUT`].
const FORWARD_DRAIN_MAX_BYTES: usize = MAX_DATA * 4;
/// Stream ids remembered after their sidecar was reaped, so a frame that was
/// already in flight can still be recognised instead of being treated as a
/// protocol violation. Bounded: it only has to cover the in-flight window.
const FORWARD_RETIRED_STREAM_LIMIT: usize = MAX_STREAMS * 2;

fn lock_forward_counts(
    counts: &StdMutex<HashMap<Uuid, usize>>,
) -> StdMutexGuard<'_, HashMap<Uuid, usize>> {
    counts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Bounded admission for forwarding tunnels and their sidecars.
struct ForwardAdmission {
    tunnels_global: Arc<Semaphore>,
    streams_global: Arc<Semaphore>,
    tunnels_per_session: StdMutex<HashMap<Uuid, usize>>,
}

impl ForwardAdmission {
    fn new(max_tunnels: usize, max_streams: usize) -> Self {
        Self {
            tunnels_global: Arc::new(Semaphore::new(max_tunnels)),
            streams_global: Arc::new(Semaphore::new(max_streams)),
            tunnels_per_session: StdMutex::new(HashMap::new()),
        }
    }

    /// Reserves one tunnel for `connection_id`. The per-session slot is taken
    /// first so a refused tunnel never consumes a global permit.
    fn acquire_tunnel(self: &Arc<Self>, connection_id: Uuid) -> Option<ForwardTunnelAdmission> {
        {
            let mut counts = lock_forward_counts(&self.tunnels_per_session);
            let count = counts.entry(connection_id).or_insert(0);
            if *count >= MAX_TUNNELS_PER_SESSION {
                return None;
            }
            *count += 1;
        }
        match self.tunnels_global.clone().try_acquire_owned() {
            Ok(permit) => Some(ForwardTunnelAdmission {
                _global: permit,
                connection_id,
                admission: Arc::clone(self),
            }),
            Err(_) => {
                // The session slot was taken before the global permit; give it
                // back so a refused leg cannot exhaust the session's own bound.
                let mut counts = lock_forward_counts(&self.tunnels_per_session);
                if let Some(count) = counts.get_mut(&connection_id) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        counts.remove(&connection_id);
                    }
                }
                None
            }
        }
    }

    fn acquire_stream(&self) -> Option<OwnedSemaphorePermit> {
        self.streams_global.clone().try_acquire_owned().ok()
    }
}

/// Held for the whole forwarding leg; releasing it reopens one session slot.
struct ForwardTunnelAdmission {
    _global: OwnedSemaphorePermit,
    connection_id: Uuid,
    admission: Arc<ForwardAdmission>,
}

impl Drop for ForwardTunnelAdmission {
    fn drop(&mut self) {
        let mut counts = lock_forward_counts(&self.admission.tunnels_per_session);
        if let Some(count) = counts.get_mut(&self.connection_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.connection_id);
            }
        }
    }
}

fn forward_admission() -> Arc<ForwardAdmission> {
    static ADMISSION: OnceLock<Arc<ForwardAdmission>> = OnceLock::new();
    Arc::clone(ADMISSION.get_or_init(|| {
        Arc::new(ForwardAdmission::new(
            MAX_FORWARD_TUNNELS_GLOBAL,
            MAX_FORWARD_STREAMS_GLOBAL,
        ))
    }))
}

/// One auditable denial of a forwarding leg. The event carries only the
/// connection id and a fixed reason code: never the grant itself, the
/// destination, SSH diagnostics or traffic.
fn deny_forward(
    connection_id: Uuid,
    reason: &'static str,
    status: StatusCode,
    message: &'static str,
) -> Response {
    log_event(
        LogLevel::Warning,
        "proxy.ssh.forward.denied",
        EventFields::default()
            .with_operation("proxy_ssh_forward")
            .with_resource("proxy_connection", connection_id.to_string())
            .with_status("denied")
            .with_context("reason", reason.to_string()),
    );
    (
        status,
        axum::Json(super::super::ErrorResponse {
            error: message.to_string(),
        }),
    )
        .into_response()
}

/// Admits one forwarding leg for a `Forward` grant only.
///
/// The route is decided before the upgrade, exactly like the operator attach
/// latch: a refused leg is an HTTP status the caller can classify, never a
/// socket it could mistake for a live tunnel. A `ForwardTicket` grant carries
/// freshly captured API credentials for the API relay and must never be
/// accepted here, so every other mode is refused. Every refusal message is
/// fixed text: internal resolution errors never reach the caller.
pub(crate) async fn ws_forward_handler(
    state: Arc<ProxyState>,
    connection_id: Uuid,
    headers: HeaderMap,
    ws: axum::extract::ws::WebSocketUpgrade,
) -> Response {
    let token = (headers.get_all(FORWARD_TICKET_HEADER).iter().count() == 1)
        .then(|| {
            headers
                .get(FORWARD_TICKET_HEADER)
                .and_then(|value| value.to_str().ok())
        })
        .flatten()
        .filter(|value| !value.is_empty() && value.len() <= 16384);
    let Some(token) = token else {
        return deny_forward(
            connection_id,
            "credential_invalid",
            StatusCode::UNAUTHORIZED,
            "Invalid forwarding credential",
        );
    };
    let payload = match validate_proxy_ws_token_from_provider(
        state.shared_secret_provider.as_ref(),
        token,
        connection_id,
        state.ws_token_ttl_seconds,
    ) {
        Ok(Some(payload)) => payload,
        Ok(None) | Err(_) => {
            return deny_forward(
                connection_id,
                "credential_invalid",
                StatusCode::UNAUTHORIZED,
                "Invalid forwarding credential",
            );
        }
    };
    if payload.mode != ProxyWsMode::Forward {
        return deny_forward(
            connection_id,
            "credential_mode",
            StatusCode::UNAUTHORIZED,
            "Invalid forwarding credential",
        );
    }
    let (Some(target), Some(generation)) = (payload.target, payload.generation) else {
        // The validator rejects a Forward token without both, so this arm only
        // keeps the route total for a future payload change.
        return deny_forward(
            connection_id,
            "credential_scope",
            StatusCode::UNAUTHORIZED,
            "Invalid forwarding credential",
        );
    };
    if target.validate().is_err() {
        return deny_forward(
            connection_id,
            "target_invalid",
            StatusCode::BAD_REQUEST,
            "Invalid forwarding target",
        );
    }

    let entry = { state.connections.read().await.get(&connection_id).cloned() };
    let Some(entry) = entry else {
        return deny_forward(
            connection_id,
            "connection_unavailable",
            StatusCode::NOT_FOUND,
            "Forwarding connection not found",
        );
    };
    if entry.generation != generation || *entry.ended_tx.borrow() {
        return deny_forward(
            connection_id,
            "generation_unavailable",
            StatusCode::CONFLICT,
            "Forwarding generation is no longer available",
        );
    }
    if !matches!(
        super::super::parse_connection_type(&entry.payload),
        Ok(ProxyConnectionType::Ssh)
    ) {
        return deny_forward(
            connection_id,
            "not_ssh_session",
            StatusCode::CONFLICT,
            "Forwarding requires an SSH session",
        );
    }
    let upstream = match forward_upstream(&entry.payload) {
        Ok(upstream) => upstream,
        Err(_) => {
            return deny_forward(
                connection_id,
                "payload_unusable",
                StatusCode::CONFLICT,
                "Forwarding requires a usable SSH session",
            );
        }
    };
    // Readiness is decided from the live ControlMaster, not from the stored
    // connection: a registered connection without a ready master refuses here.
    if active_ssh_control_path(&state, connection_id)
        .await
        .is_err()
    {
        return deny_forward(
            connection_id,
            "session_not_ready",
            StatusCode::CONFLICT,
            "SSH session is not ready for forwarding",
        );
    }
    let Some(tunnel) = forward_admission().acquire_tunnel(connection_id) else {
        return deny_forward(
            connection_id,
            "tunnel_limit",
            StatusCode::TOO_MANY_REQUESTS,
            "Forward tunnel limit reached",
        );
    };
    // Subscribe before the upgrade and release the connection entry now: the
    // leg must not keep a payload that still carries credentials, jump hops or
    // arbitrary ssh options alive for its whole lifetime.
    let ended = entry.ended_tx.subscribe();
    drop(entry);

    ws.max_message_size(MAX_DATA + 5)
        .max_frame_size(MAX_DATA + 5)
        .on_upgrade(move |socket| async move {
            proxy_ws_forward_loop(
                ForwardLeg {
                    state,
                    connection_id,
                    generation,
                    target,
                    upstream,
                    ended,
                },
                tunnel,
                socket,
            )
            .await
        })
        .into_response()
}

/// The only connection facts forwarding needs: the already-authenticated
/// master endpoint used for the `-W` sidecar's destination argument.
///
/// The parsed launch config also carries the password, the private key, the jump
/// chain and arbitrary ssh options; none of those are retained or logged here,
/// and they are dropped as soon as this value is built.
struct ForwardUpstream {
    host: String,
    port: u16,
    username: String,
}

fn forward_upstream(payload: &Value) -> Result<ForwardUpstream, AppError> {
    let launch = extract_ssh_launch_config(payload)
        .map_err(|error| AppError::Validation(error.to_string()))?;
    // `..` drops every credential, hop and option field at the end of this
    // statement instead of keeping them alive for the leg.
    let SshLaunchConfig {
        host,
        port,
        username,
        ..
    } = launch;
    Ok(ForwardUpstream {
        host,
        port,
        username,
    })
}

/// Everything one admitted leg resolves once, before the socket loop starts.
struct ForwardLeg {
    state: Arc<ProxyState>,
    connection_id: Uuid,
    generation: Uuid,
    target: ForwardTarget,
    upstream: ForwardUpstream,
    ended: watch::Receiver<bool>,
}

async fn proxy_ws_forward_loop(
    leg: ForwardLeg,
    _tunnel: ForwardTunnelAdmission,
    mut socket: WebSocket,
) {
    let ForwardLeg {
        state,
        connection_id,
        generation,
        target,
        upstream,
        mut ended,
    } = leg;

    // The owner session is the authority for both generation binding and the
    // master's lifetime: its terminal state is what ends the tunnels when the
    // SSH session or ControlMaster goes away.
    let Some(session) = observe::observer_session(&state, connection_id, generation)
        .await
        .filter(|session| {
            session.is_ready()
                && !session.process_exit_sealed()
                && session.terminal_state().is_none()
        })
    else {
        super::super::send_close_frame(
            &mut socket,
            WS_CLOSE_TARGET_UNAVAILABLE,
            "SSH session unavailable",
        )
        .await;
        return;
    };
    let mut terminal = session.terminal_receiver();
    let mut process_exit = session.process_exit_receiver();
    // A watch receiver only reports changes after it was created, so re-check
    // the facts once more: an end that raced the subscription would otherwise
    // never wake this leg.
    if *ended.borrow()
        || session.terminal_state().is_some()
        || session.process_exit_sealed()
        || !session.is_ready()
    {
        super::super::send_close_frame(
            &mut socket,
            WS_CLOSE_TARGET_UNAVAILABLE,
            "SSH session unavailable",
        )
        .await;
        return;
    }

    log_event(
        LogLevel::Info,
        "proxy.ssh.forward.start",
        EventFields::default()
            .with_operation("proxy_ssh_forward")
            .with_resource("proxy_connection", connection_id.to_string()),
    );

    let (mut sender, mut receiver) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(FORWARD_OUTBOUND_CAPACITY);
    let mut writer = tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            let closing = matches!(message, Message::Close(_));
            if sender.send(message).await.is_err() || closing {
                break;
            }
        }
    });

    let (events_tx, mut events_rx) =
        mpsc::channel::<ForwardStreamEvent>(FORWARD_STREAM_EVENTS_CAPACITY);
    let mut tunnel = ForwardTunnel {
        state: state.clone(),
        connection_id,
        upstream,
        target,
        admission: forward_admission(),
        events: events_tx.clone(),
        streams: HashMap::new(),
        retired: VecDeque::new(),
        tasks: JoinSet::new(),
        pending: None,
        next_epoch: 1,
    };
    let mut pending_out: Option<Message> = None;

    let close = loop {
        // Two frames can be waiting without a deadline: the client frame whose
        // stream queue is full and the client-bound frame whose socket writer is
        // behind. Both are delivered as select arms, so remote output, session
        // end and cancellation are still polled while they wait.
        let pending_inbound = tunnel.has_pending();
        let pending_message = pending_out.is_some();
        let inbound_delivery = if pending_inbound {
            tunnel.pending_delivery()
        } else {
            None
        };
        let outbound_message = if pending_message {
            pending_out.clone()
        } else {
            None
        };
        let mut inbound_delivered: Option<bool> = None;
        let mut outbound_delivered: Option<bool> = None;
        tokio::select! {
            biased;
            _ = ended.changed() => {
                if *ended.borrow() {
                    break Some((WS_CLOSE_NORMAL, "SSH session ended"));
                }
            }
            _ = terminal.changed() => {
                if session.terminal_state().is_some() {
                    break Some((WS_CLOSE_TARGET_UNAVAILABLE, "SSH session ended"));
                }
            }
            _ = process_exit.changed() => {
                if session.process_exit_sealed() {
                    break Some((WS_CLOSE_TARGET_UNAVAILABLE, "SSH session ended"));
                }
            }
            joined = tunnel.reap_stream_task(), if !tunnel.tasks.is_empty() => {
                if joined.is_err() {
                    break Some((WS_CLOSE_INTERNAL_ERROR, "Forwarding stream failed"));
                }
            }
            delivered = async {
                match outbound_message {
                    Some(message) => out_tx.send(message).await.is_ok(),
                    None => true,
                }
            }, if pending_message => {
                outbound_delivered = Some(delivered);
            }
            delivered = async {
                match inbound_delivery {
                    Some((inbound_tx, frame)) => inbound_tx.send(frame).await.is_ok(),
                    None => true,
                }
            }, if pending_inbound => {
                inbound_delivered = Some(delivered);
            }
            event = events_rx.recv(), if !pending_message => {
                let Some(event) = event else { break None };
                match event {
                    ForwardStreamEvent::Frame(frame) => {
                        let Ok(bytes) = frame.encode(Direction::ServerToClient) else {
                            break Some((WS_CLOSE_INTERNAL_ERROR, "Invalid forward frame"));
                        };
                        pending_out = Some(Message::Binary(bytes.into()));
                    }
                    ForwardStreamEvent::Closed { stream_id, epoch } => {
                        tunnel.on_closed(stream_id, epoch);
                    }
                }
            }
            message = receiver.next(), if !pending_inbound && !pending_message => {
                let Some(message) = message else { break None };
                match message {
                    Ok(Message::Binary(bytes)) => {
                        match Frame::decode(bytes.as_ref(), Direction::ClientToServer) {
                            Ok(frame) => {
                                if let Some(close) = tunnel.handle(frame).await {
                                    break Some(close);
                                }
                            }
                            Err(_) => break Some((WS_CLOSE_INVALID_PAYLOAD, "Invalid forward frame")),
                        }
                    }
                    Ok(Message::Close(_)) => break None,
                    Ok(Message::Ping(_) | Message::Pong(_)) => {}
                    Ok(Message::Text(_)) => {
                        break Some((WS_CLOSE_INVALID_PAYLOAD, "Binary frames only"));
                    }
                    Err(_) => break None,
                }
            }
        }
        // Queues are only mutated after the select, so a frame that lost its
        // race stays in its slot (`Sender::send` is cancel safe).
        match outbound_delivered {
            Some(true) => pending_out = None,
            Some(false) => break Some((WS_CLOSE_TARGET_UNAVAILABLE, "Forwarding stalled")),
            None => {}
        }
        match inbound_delivered {
            Some(true) => tunnel.clear_pending(),
            Some(false) => tunnel.cancel_pending(),
            None => {}
        }
    };

    // Every stream queue closes here, every cancellation handle is notified and
    // the task set is reaped: no sidecar outlives its tunnel, even when a send
    // was blocked.
    tunnel.shutdown().await;
    drop(tunnel);
    drop(events_tx);

    let (code, reason) = close.unwrap_or((WS_CLOSE_NORMAL, "Forwarding ended"));
    log_event(
        if code == WS_CLOSE_NORMAL {
            LogLevel::Info
        } else {
            LogLevel::Warning
        },
        "proxy.ssh.forward.stop",
        EventFields::default()
            .with_operation("proxy_ssh_forward")
            .with_resource("proxy_connection", connection_id.to_string())
            .with_status("closed")
            .with_context("reason", reason.to_string()),
    );
    // The close frame goes through the same bounded writer so it cannot be
    // reordered behind a queued data frame. A client that stopped reading is
    // already gone, so a failed enqueue is dropped rather than retried.
    let _ = timeout(
        Duration::from_secs(1),
        out_tx.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }))),
    )
    .await;
    drop(out_tx);
    if timeout(Duration::from_secs(1), &mut writer).await.is_err() {
        // The writer is only waiting on an unresponsive client socket; aborting
        // it drops the socket, which is the result we wanted anyway.
        writer.abort();
    }
    drop(receiver);
}

/// Drain and terminal frames retain backpressure until delivered or canceled by
/// their owning stream. A timeout here would silently lose CLOSE.
async fn send_stream_frame(
    events: &mpsc::Sender<ForwardStreamEvent>,
    stream_id: u32,
    payload: Payload,
) -> bool {
    events
        .send(ForwardStreamEvent::Frame(Frame { stream_id, payload }))
        .await
        .is_ok()
}

/// Ordered client→remote frame. DATA and FIN share one queue so the sidecar
/// observes them exactly in the order the client sent them. CLOSE travels in
/// the same queue; a queue that cannot accept it falls back to the cancellation
/// handle, so an abort never depends on available queue space.
#[derive(Clone)]
enum InboundFrame {
    Data(Vec<u8>),
    Fin,
    Close,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum StreamPhase {
    /// The client may still send DATA and exactly one FIN.
    Open,
    /// The client sent FIN. Only CLOSE is legal; the remote may still answer.
    ClientFinished,
    /// The client aborted. The id stays reserved until the child is reaped.
    Closing,
}

struct ForwardStream {
    inbound_tx: mpsc::Sender<InboundFrame>,
    phase: StreamPhase,
    epoch: u64,
    /// Cancellation path that does not depend on queue capacity. A watch
    /// channel keeps the latest version, so a cancellation raised while a task
    /// is not parked is still observed instead of being lost.
    kill: watch::Sender<()>,
}

#[derive(Debug)]
enum ForwardStreamEvent {
    Frame(Frame),
    /// Sidecar reaped. `epoch` identifies the exact stream instance, so a stale
    /// event can never remove a later stream that reused the same id.
    Closed {
        stream_id: u32,
        epoch: u64,
    },
}

/// One client→remote frame waiting for space in its stream's ordered queue.
///
/// The owner never awaits that queue inside its socket branch: while a frame is
/// pending, the loop keeps draining remote-output events and only stops reading
/// new client frames. A peer that must see its response before it accepts more
/// input therefore cannot deadlock the tunnel.
struct PendingInbound {
    stream_id: u32,
    inbound_tx: mpsc::Sender<InboundFrame>,
    frame: InboundFrame,
}

/// One tunnel's stream table plus the facts every stream needs.
struct ForwardTunnel {
    state: Arc<ProxyState>,
    connection_id: Uuid,
    upstream: ForwardUpstream,
    target: ForwardTarget,
    admission: Arc<ForwardAdmission>,
    events: mpsc::Sender<ForwardStreamEvent>,
    streams: HashMap<u32, ForwardStream>,
    retired: VecDeque<u32>,
    /// Owned sidecar tasks. Shutdown aborts and reaps them; detaching them is
    /// never the normal path, because a detached child could outlive the leg.
    tasks: JoinSet<()>,
    /// At most one undelivered client frame; the socket branch is disabled while
    /// it exists, so client DATA/FIN keep their order.
    pending: Option<PendingInbound>,
    next_epoch: u64,
}

impl ForwardTunnel {
    /// Returns `Some(close)` only for a condition that must end the whole
    /// tunnel; per-stream refusals are reported as `Error` frames.
    async fn handle(&mut self, frame: Frame) -> Option<(u16, &'static str)> {
        // The loop disables client reads while a frame is pending, so this only
        // fires for a caller that bypassed that guard.
        if self.pending.is_some() {
            return Some((WS_CLOSE_INTERNAL_ERROR, "Forwarding stalled"));
        }
        match frame.payload {
            Payload::Open => self.open(frame.stream_id).await,
            Payload::Data(data) => self.data(frame.stream_id, data).await,
            Payload::Fin => self.fin(frame.stream_id).await,
            Payload::Close => self.close(frame.stream_id).await,
            // `Frame::decode` never yields this for the client direction.
            Payload::Error(_) => Some((WS_CLOSE_INVALID_PAYLOAD, "Invalid forward frame")),
        }
    }

    fn is_retired(&self, stream_id: u32) -> bool {
        self.retired.contains(&stream_id)
    }

    /// True while a client frame is waiting for its stream's queue. The tunnel
    /// loop disables further client reads until it is delivered.
    fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// The waiting client frame, cloned so the delivery future owns it and no
    /// borrow of the tunnel is held across the select.
    fn pending_delivery(&self) -> Option<(mpsc::Sender<InboundFrame>, InboundFrame)> {
        self.pending
            .as_ref()
            .map(|pending| (pending.inbound_tx.clone(), pending.frame.clone()))
    }

    fn clear_pending(&mut self) {
        self.pending = None;
    }

    /// The sidecar task is gone, so this id has nothing left to write to:
    /// cancel it and keep the reservation until its reaped event arrives.
    fn cancel_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.cancel(pending.stream_id);
        }
    }

    fn queue_inbound(&mut self, stream_id: u32, frame: InboundFrame) {
        let Some(inbound_tx) = self
            .streams
            .get(&stream_id)
            .map(|stream| stream.inbound_tx.clone())
        else {
            // The stream ended between the caller's state check and this queue;
            // the frame has no destination and is dropped with it.
            return;
        };
        self.pending = Some(PendingInbound {
            stream_id,
            inbound_tx,
            frame,
        });
    }

    fn retire(&mut self, stream_id: u32) {
        self.retired.push_back(stream_id);
        while self.retired.len() > FORWARD_RETIRED_STREAM_LIMIT {
            self.retired.pop_front();
        }
    }

    /// A stream id is only reusable once its sidecar has been reaped, and the
    /// epoch makes its `Closed` event harmless for any later stream.
    async fn open(&mut self, stream_id: u32) -> Option<(u16, &'static str)> {
        if self.streams.contains_key(&stream_id) {
            return Some((WS_CLOSE_INVALID_PAYLOAD, "Forward stream is still active"));
        }
        if self.streams.len() >= MAX_STREAMS {
            log_event(
                LogLevel::Warning,
                "proxy.ssh.forward.stream_limit",
                EventFields::default()
                    .with_operation("proxy_ssh_forward")
                    .with_resource("proxy_connection", self.connection_id.to_string())
                    .with_status("refused"),
            );
            return Some((WS_CLOSE_TARGET_UNAVAILABLE, "Forward stream limit reached"));
        }
        let Some(sidecar) = self.admission.acquire_stream() else {
            log_event(
                LogLevel::Warning,
                "proxy.ssh.forward.capacity_exhausted",
                EventFields::default()
                    .with_operation("proxy_ssh_forward")
                    .with_resource("proxy_connection", self.connection_id.to_string())
                    .with_status("refused"),
            );
            return Some((WS_CLOSE_TARGET_UNAVAILABLE, "Forward capacity exhausted"));
        };
        // Resolve the master per stream: a stream always uses the master that
        // is live now, never a path captured earlier in the leg.
        let control_path = match active_ssh_control_path(&self.state, self.connection_id).await {
            Ok(path) => path,
            Err(_) => {
                return self.refuse_stream(stream_id, "SSH session unavailable");
            }
        };
        let command = match build_forward_command(
            &control_path,
            &self.upstream.host,
            self.upstream.port,
            &self.upstream.username,
            &self.target,
        ) {
            Ok(command) => command,
            Err(_) => {
                return self.refuse_stream(stream_id, "Invalid forward target");
            }
        };
        let (inbound_tx, inbound_rx) = mpsc::channel(FORWARD_INBOUND_CAPACITY);
        let (kill, kill_rx) = watch::channel(());
        let epoch = self.next_epoch;
        self.next_epoch = self.next_epoch.saturating_add(1);
        self.retired.retain(|retired| *retired != stream_id);
        self.tasks.spawn(run_forward_stream(
            stream_id,
            epoch,
            command,
            sidecar,
            self.events.clone(),
            inbound_rx,
            kill_rx,
        ));
        self.streams.insert(
            stream_id,
            ForwardStream {
                inbound_tx,
                phase: StreamPhase::Open,
                epoch,
                kill,
            },
        );
        None
    }

    async fn data(&mut self, stream_id: u32, data: Vec<u8>) -> Option<(u16, &'static str)> {
        let Some(stream) = self.streams.get(&stream_id) else {
            // A frame that was already in flight when the sidecar was reaped is
            // legitimate; anything else references a stream never opened.
            return if self.is_retired(stream_id) {
                None
            } else {
                Some((WS_CLOSE_INVALID_PAYLOAD, "Unknown forward stream"))
            };
        };
        match stream.phase {
            StreamPhase::Open => {}
            // In flight behind the client's own CLOSE; the abort wins.
            StreamPhase::Closing => return None,
            StreamPhase::ClientFinished => {
                return Some((WS_CLOSE_INVALID_PAYLOAD, "Forward data after FIN"));
            }
        }
        self.queue_inbound(stream_id, InboundFrame::Data(data));
        None
    }

    async fn fin(&mut self, stream_id: u32) -> Option<(u16, &'static str)> {
        let Some(stream) = self.streams.get(&stream_id) else {
            return if self.is_retired(stream_id) {
                None
            } else {
                Some((WS_CLOSE_INVALID_PAYLOAD, "Unknown forward stream"))
            };
        };
        match stream.phase {
            StreamPhase::Open => {}
            StreamPhase::Closing => return None,
            StreamPhase::ClientFinished => {
                return Some((WS_CLOSE_INVALID_PAYLOAD, "Duplicate forward FIN"));
            }
        }
        // The phase flips before delivery: the client promised no further DATA
        // even while the FIN frame is still queued behind earlier DATA.
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.phase = StreamPhase::ClientFinished;
        }
        self.queue_inbound(stream_id, InboundFrame::Fin);
        None
    }

    async fn close(&mut self, stream_id: u32) -> Option<(u16, &'static str)> {
        let Some(stream) = self.streams.get(&stream_id) else {
            return if self.is_retired(stream_id) {
                None
            } else {
                Some((WS_CLOSE_INVALID_PAYLOAD, "Unknown forward stream"))
            };
        };
        if stream.phase == StreamPhase::Closing {
            return None;
        }
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.phase = StreamPhase::Closing;
        }
        self.queue_inbound(stream_id, InboundFrame::Close);
        None
    }

    /// Marks a stream as closing and cancels its sidecar without waiting for a
    /// queue slot. The id stays reserved until the reaped event arrives.
    fn cancel(&mut self, stream_id: u32) {
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.phase = StreamPhase::Closing;
            // The value is unused; only the version bump reaches the task.
            let _ = stream.kill.send_replace(());
        }
    }

    /// Applies a reaped event only to the stream instance that produced it.
    fn on_closed(&mut self, stream_id: u32, epoch: u64) {
        if self
            .streams
            .get(&stream_id)
            .is_some_and(|stream| stream.epoch == epoch)
        {
            self.streams.remove(&stream_id);
            self.retire(stream_id);
        }
    }

    /// Closes every child and reaps every sidecar task.
    ///
    /// Queues are dropped and each cancellation handle is notified first; the
    /// task set is then drained with a bound, so a task that ignored its
    /// cancellation is aborted instead of outliving the tunnel. Sidecar permits
    /// live inside those tasks and are therefore only released by this cleanup.
    async fn reap_stream_task(&mut self) -> Result<(), tokio::task::JoinError> {
        self.tasks.join_next().await.transpose().map(|_| ())
    }

    async fn shutdown(&mut self) {
        for stream in self.streams.values() {
            // The value is unused; only the version bump reaches the task.
            let _ = stream.kill.send_replace(());
        }
        self.streams.clear();
        self.pending = None;
        if timeout(FORWARD_SHUTDOWN_TIMEOUT, self.tasks.shutdown())
            .await
            .is_err()
        {
            // Abort was already requested for every task; detaching stops the
            // JoinSet from blocking teardown, and `kill_on_drop` on each child
            // remains the last resort for the ones still not scheduled.
            self.tasks.detach_all();
        }
    }

    fn refuse_stream(
        &mut self,
        stream_id: u32,
        reason: &'static str,
    ) -> Option<(u16, &'static str)> {
        // Reserve the complete terminal pair or close the tunnel; never lose
        // half of it when other streams fill the shared event queue.
        let Ok(permits) = self.events.try_reserve_many(2) else {
            return Some((WS_CLOSE_TARGET_UNAVAILABLE, "Forwarding stalled"));
        };
        for (permit, payload) in
            permits.zip([Payload::Error(bounded_error_text(reason)), Payload::Close])
        {
            permit.send(ForwardStreamEvent::Frame(Frame { stream_id, payload }));
        }
        self.retire(stream_id);
        None
    }
}

/// Builds the mux-only sidecar for one destination.
///
/// The destination argument is the payload-derived master target; the forwarded
/// target only names the remote TCP endpoint. Both are validated before
/// reaching the argv, and the existing control options pin `-F /dev/null`,
/// `ControlMaster=no` and the fail-closed ProxyCommand, so a missing master can
/// never turn into a direct connection.
fn build_forward_command(
    control_path: &str,
    host: &str,
    port: u16,
    username: &str,
    target: &ForwardTarget,
) -> Result<Command, AppError> {
    let destination = target
        .ssh_destination()
        .map_err(|error| AppError::Validation(error.to_string()))?;
    let mut command = Command::new("ssh");
    command
        .kill_on_drop(true)
        .env("TERM", "dumb")
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .arg("-o")
        .arg("LogLevel=ERROR")
        .arg("-p")
        .arg(port.to_string());
    append_ssh_control_options(&mut command, Some(control_path));
    command
        .arg("-W")
        .arg(destination)
        .arg("-l")
        .arg(username)
        .arg(host)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(command)
}

/// Runs one mux-only sidecar and relays it against a single stream id.
///
/// The remote direction and the client direction close independently: a remote
/// EOF only reports `Fin` and keeps the child's stdin alive until the client
/// finishes, aborts or the child exits. Every failure frame carries fixed text,
/// so no sidecar stderr (which can name the master socket, the destination or a
/// remote banner) ever reaches the client.
async fn run_forward_stream(
    stream_id: u32,
    epoch: u64,
    mut command: Command,
    _sidecar: OwnedSemaphorePermit,
    events: mpsc::Sender<ForwardStreamEvent>,
    mut inbound: mpsc::Receiver<InboundFrame>,
    mut kill: watch::Receiver<()>,
) {
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(_) => {
            tokio::select! {
                biased;
                _ = kill.changed() => {}
                _ = async {
                    send_stream_error(&events, stream_id, "SSH forwarding sidecar failed to start").await;
                    let _ = events.send(ForwardStreamEvent::Closed { stream_id, epoch }).await;
                } => {}
            }
            return;
        }
    };
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    // Drain stderr and discard it: the pipe must never fill, and its content is
    // never surfaced because it can name the master socket, the destination or
    // a remote-supplied banner.
    if let Some(mut stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut buffer = [0u8; 512];
            loop {
                match stderr.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        });
    }

    let mut buffer = vec![0u8; MAX_DATA];
    let mut aborted = false;
    let mut cancelled = false;
    let mut remote_closed = false;
    let mut client_finished = false;
    let mut exited: Option<std::io::Result<std::process::ExitStatus>> = None;
    // Bytes accepted from the client but not yet written to the child. Holding
    // at most one frame bounds memory and makes DATA→FIN ordering explicit: the
    // next client frame is only accepted once this buffer is flushed.
    let mut pending: Vec<u8> = Vec::new();
    // Client-bound frames not yet accepted by the tunnel owner. Reads are
    // disabled while it is non-empty, so it holds at most the frame in flight
    // plus the terminal pair.
    let mut outbox: VecDeque<Payload> = VecDeque::new();

    // Both directions are pumped by the same select, so a blocked client→remote
    // write never stops the remote→client read, and a blocked client-bound send
    // never stops the client→remote write. A peer that writes before it reads
    // therefore cannot deadlock the pair, and neither direction has a deadline:
    // only memory is bounded.
    loop {
        if aborted || exited.is_some() || (remote_closed && stdin.is_none()) {
            break;
        }
        let has_outbox = !outbox.is_empty();
        let outbox_front = outbox.front().cloned();
        let mut delivered_out: Option<bool> = None;
        let mut drained: Option<usize> = None;
        tokio::select! {
            biased;
            _ = kill.changed() => {
                aborted = true;
                cancelled = true;
            }
            sent = async {
                match outbox_front {
                    Some(payload) => events
                        .send(ForwardStreamEvent::Frame(Frame { stream_id, payload }))
                        .await
                        .is_ok(),
                    None => true,
                }
            }, if has_outbox => {
                delivered_out = Some(sent);
            }
            frame = inbound.recv(), if pending.is_empty() => match frame {
                Some(InboundFrame::Data(data)) => {
                    pending = data;
                }
                Some(InboundFrame::Fin) => {
                    // Half-close. The flag closes the child's stdin only after
                    // every earlier DATA byte has been written.
                    client_finished = true;
                }
                Some(InboundFrame::Close) | None => {
                    aborted = true;
                }
            },
            written = async {
                let writer = stdin.as_mut().expect("stdin write branch is enabled");
                writer.write(&pending[..]).await
            }, if stdin.is_some() && !pending.is_empty() => match written {
                Ok(bytes) => {
                    drained = Some(bytes);
                }
                Err(_) => {
                    queue_stream_error(&mut outbox, "SSH forwarding write failed");
                    aborted = true;
                }
            },
            read = async {
                let reader = stdout.as_mut().expect("stdout read branch is enabled");
                reader.read(&mut buffer).await
            }, if !remote_closed && !has_outbox => match read {
                Ok(0) => {
                    // Remote half done: report it and keep the client direction.
                    remote_closed = true;
                    outbox.push_back(Payload::Fin);
                }
                Ok(bytes) => {
                    outbox.push_back(Payload::Data(buffer[..bytes].to_vec()));
                }
                Err(_) => {
                    queue_stream_error(&mut outbox, "SSH forwarding read failed");
                    aborted = true;
                }
            },
            status = child.wait() => {
                exited = Some(status);
            }
        }
        // Queue mutation happens only after the select, so a send that lost its
        // race keeps its frame (`Sender::send` is cancel safe).
        if let Some(bytes) = drained {
            pending.drain(..bytes);
        }
        match delivered_out {
            Some(true) => {
                outbox.pop_front();
            }
            // The owner is gone; there is nothing left to report to.
            Some(false) => aborted = true,
            None => {}
        }
        if client_finished && pending.is_empty() {
            // FIN applies only after the earlier DATA bytes reached the child.
            stdin = None;
        }
    }

    // Reap before waiting for terminal-frame capacity. A slow reader must not
    // retain a child process, and tunnel shutdown can still abort this task.
    let _ = child.kill().await;
    if cancelled {
        return;
    }
    let finish = async {
        let mut closed = outbox
            .iter()
            .any(|payload| matches!(payload, Payload::Close));
        while let Some(payload) = outbox.pop_front() {
            if !send_stream_frame(&events, stream_id, payload).await {
                return;
            }
        }

        if !aborted && let Some(status) = exited {
            if !remote_closed && let Some(mut output) = stdout.take() {
                let mut drained = 0usize;
                while drained < FORWARD_DRAIN_MAX_BYTES {
                    let Ok(Ok(bytes)) =
                        timeout(FORWARD_TEARDOWN_TIMEOUT, output.read(&mut buffer)).await
                    else {
                        break;
                    };
                    if bytes == 0 {
                        break;
                    }
                    drained = drained.saturating_add(bytes);
                    if !send_stream_frame(
                        &events,
                        stream_id,
                        Payload::Data(buffer[..bytes].to_vec()),
                    )
                    .await
                    {
                        return;
                    }
                }
            }
            if status.is_ok_and(|status| status.success()) {
                if !remote_closed {
                    let _ = send_stream_frame(&events, stream_id, Payload::Fin).await;
                }
            } else {
                send_stream_error(&events, stream_id, "SSH forwarding failed").await;
                closed = true;
            }
        }

        // FIN closes one direction; CLOSE releases the client's stream reservation.
        // Terminal frames keep the same backpressure as DATA instead of disappearing
        // on a timeout. The owning tunnel cancels and reaps this task on shutdown.
        if !closed {
            let _ = send_stream_frame(&events, stream_id, Payload::Close).await;
        }
        let _ = events
            .send(ForwardStreamEvent::Closed { stream_id, epoch })
            .await;
    };
    tokio::select! {
        biased;
        _ = kill.changed() => {}
        _ = finish => {}
    }
}

fn queue_stream_error(outbox: &mut VecDeque<Payload>, message: &'static str) {
    outbox.push_back(Payload::Error(bounded_error_text(message)));
    outbox.push_back(Payload::Close);
}

/// Sends a bounded `Error` frame followed by `Close` for one stream. The text
/// is a fixed message capped to the wire limit by bytes, so no external detail
/// can leak and a multi-byte excerpt cannot produce an unencodable frame.
async fn send_stream_error(
    events: &mpsc::Sender<ForwardStreamEvent>,
    stream_id: u32,
    message: &'static str,
) {
    let _ = send_stream_frame(
        &events,
        stream_id,
        Payload::Error(bounded_error_text(message)),
    )
    .await;
    let _ = send_stream_frame(&events, stream_id, Payload::Close).await;
}

fn bounded_error_text(message: &str) -> String {
    let mut bounded = String::new();
    for character in message.chars().filter(|character| !character.is_control()) {
        if bounded.len() + character.len_utf8() > MAX_ERROR {
            break;
        }
        bounded.push(character);
    }
    bounded
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::http::StatusCode;
    use tokio::net::TcpListener;
    use tokio_tungstenite::{
        MaybeTlsStream, connect_async,
        tungstenite::{Error as WsError, client::IntoClientRequest},
    };

    use crate::integrations::proxy::shared_secret_provider::{
        ProxySharedSecretProvider, StaticProxySharedSecretProvider,
    };
    use crate::integrations::proxy::ws_token::{
        ForwardEvidence, create_forward_ticket, create_proxy_forward_ws_token,
        create_proxy_ws_token,
    };

    fn test_state() -> Arc<ProxyState> {
        Arc::new(
            ProxyState::new(&piping_inventory_domain::config::ProxyConfig::default())
                .expect("proxy state"),
        )
    }

    fn test_upstream() -> ForwardUpstream {
        ForwardUpstream {
            host: "10.0.0.5".into(),
            port: 22,
            username: "ops".into(),
        }
    }

    fn test_tunnel(
        admission: Arc<ForwardAdmission>,
    ) -> (ForwardTunnel, mpsc::Receiver<ForwardStreamEvent>) {
        let (events, events_rx) = mpsc::channel(FORWARD_STREAM_EVENTS_CAPACITY);
        let tunnel = ForwardTunnel {
            state: test_state(),
            connection_id: Uuid::now_v7(),
            upstream: test_upstream(),
            target: ForwardTarget {
                host: "db.internal".into(),
                port: 5432,
            },
            admission,
            events,
            streams: HashMap::new(),
            retired: VecDeque::new(),
            tasks: JoinSet::new(),
            pending: None,
            next_epoch: 1,
        };
        (tunnel, events_rx)
    }

    struct TestStream {
        inbound: mpsc::Receiver<InboundFrame>,
        kill: watch::Receiver<()>,
    }

    impl TestStream {
        async fn assert_closed(&mut self, reason: &str) {
            let frame = timeout(Duration::from_secs(5), self.inbound.recv())
                .await
                .expect("stream queue closure deadline");
            assert!(frame.is_none(), "{reason}");
        }
    }

    fn insert_test_stream(
        tunnel: &mut ForwardTunnel,
        stream_id: u32,
        phase: StreamPhase,
        capacity: usize,
    ) -> TestStream {
        let (inbound_tx, inbound) = mpsc::channel(capacity);
        // The task-side receiver stands in for a real sidecar task; it is
        // created before any cancellation can be raised, exactly like `open`.
        let (kill, kill_rx) = watch::channel(());
        let epoch = tunnel.next_epoch;
        tunnel.next_epoch += 1;
        tunnel.streams.insert(
            stream_id,
            ForwardStream {
                inbound_tx,
                phase,
                epoch,
                kill,
            },
        );
        TestStream {
            inbound,
            kill: kill_rx,
        }
    }

    struct StreamHarness {
        events: mpsc::Receiver<ForwardStreamEvent>,
        inbound: mpsc::Sender<InboundFrame>,
        kill: watch::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    }

    impl StreamHarness {
        fn start(command: Command, stream_id: u32) -> Self {
            let (events, events_rx) = mpsc::channel(8);
            let (inbound, inbound_rx) = mpsc::channel(FORWARD_INBOUND_CAPACITY);
            let (kill, kill_rx) = watch::channel(());
            let sidecar = Arc::new(Semaphore::new(1))
                .try_acquire_owned()
                .expect("sidecar permit");
            let task = tokio::spawn(run_forward_stream(
                stream_id, 1, command, sidecar, events, inbound_rx, kill_rx,
            ));
            Self {
                events: events_rx,
                inbound,
                kill,
                task,
            }
        }

        async fn next_frame(&mut self) -> Frame {
            loop {
                match timeout(Duration::from_secs(5), self.events.recv())
                    .await
                    .expect("stream event deadline")
                    .expect("stream event")
                {
                    ForwardStreamEvent::Frame(frame) => return frame,
                    ForwardStreamEvent::Closed { .. } => continue,
                }
            }
        }
    }

    async fn deliver_pending_or_fail(tunnel: &mut ForwardTunnel) {
        let (inbound_tx, frame) = tunnel.pending_delivery().expect("pending client frame");
        inbound_tx.send(frame).await.expect("deliver pending frame");
        tunnel.clear_pending();
    }

    fn piped_command(program: &str, args: &[&str]) -> Command {
        let mut command = Command::new(program);
        command
            .args(args)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    #[tokio::test]
    async fn admission_bounds_session_tunnels_and_global_sidecars() {
        let admission = Arc::new(ForwardAdmission::new(8, 2));
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();

        let mut held = Vec::new();
        for _ in 0..MAX_TUNNELS_PER_SESSION {
            held.push(
                admission
                    .acquire_tunnel(first)
                    .expect("a session admits its bounded tunnels"),
            );
        }
        assert!(
            admission.acquire_tunnel(first).is_none(),
            "a tunnel beyond the per-session bound must be refused"
        );
        assert!(
            admission.acquire_tunnel(second).is_some(),
            "another session keeps its own tunnel budget"
        );

        let _stream_a = admission.acquire_stream().expect("first sidecar");
        let stream_b = admission.acquire_stream().expect("second sidecar");
        assert!(
            admission.acquire_stream().is_none(),
            "global sidecar admission must be bounded"
        );
        drop(_stream_a);
        assert!(
            admission.acquire_stream().is_some(),
            "a finished sidecar frees its global slot"
        );
        drop(stream_b);

        drop(held);
        assert!(
            admission.acquire_tunnel(first).is_some(),
            "closing a tunnel frees its session slot"
        );
    }

    #[test]
    fn forward_sidecar_is_mux_only_and_opens_no_listener() {
        let target = ForwardTarget {
            host: "db.internal".into(),
            port: 5432,
        };
        let command =
            build_forward_command("/tmp/piping-forward.sock", "10.0.0.5", 2222, "ops", &target)
                .expect("forward command");
        let args: Vec<String> = command
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();

        assert!(
            args.windows(2)
                .any(|pair| pair == ["-S", "/tmp/piping-forward.sock"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-W", "db.internal:5432"])
        );
        assert!(args.windows(2).any(|pair| pair == ["-l", "ops"]));
        assert!(args.windows(2).any(|pair| pair == ["-p", "2222"]));
        assert!(args.iter().any(|argument| argument == "ControlMaster=no"));
        assert!(args.iter().any(|argument| argument == "BatchMode=yes"));
        assert_eq!(args.last().map(String::as_str), Some("10.0.0.5"));
        for listener in ["-L", "-R", "-D", "-N", "-g"] {
            assert!(
                !args.iter().any(|argument| argument == listener),
                "a forwarding sidecar must never ask ssh for {listener}"
            );
        }

        let ipv6 = build_forward_command(
            "/tmp/piping-forward.sock",
            "10.0.0.5",
            22,
            "ops",
            &ForwardTarget {
                host: "::1".into(),
                port: 80,
            },
        )
        .expect("ipv6 forward command");
        let args: Vec<String> = ipv6
            .as_std()
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect();
        assert!(args.windows(2).any(|pair| pair == ["-W", "[::1]:80"]));
        assert!(
            build_forward_command(
                "/tmp/piping-forward.sock",
                "10.0.0.5",
                22,
                "ops",
                &ForwardTarget {
                    host: "user@host".into(),
                    port: 80,
                },
            )
            .is_err(),
            "an unvalidated destination must never reach the argv"
        );
    }

    #[tokio::test]
    async fn terminal_frames_survive_backpressure_longer_than_the_teardown_deadline() {
        let (events, events_rx) = mpsc::channel(1);
        events
            .try_send(ForwardStreamEvent::Frame(Frame {
                stream_id: 99,
                payload: Payload::Fin,
            }))
            .unwrap();
        let (inbound, inbound_rx) = mpsc::channel(FORWARD_INBOUND_CAPACITY);
        let (kill, kill_rx) = watch::channel(());
        let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
        let task = tokio::spawn(run_forward_stream(
            1,
            1,
            piped_command("/bin/true", &[]),
            permit,
            events,
            inbound_rx,
            kill_rx,
        ));
        let mut harness = StreamHarness {
            events: events_rx,
            inbound,
            kill,
            task,
        };
        assert!(
            timeout(
                FORWARD_TEARDOWN_TIMEOUT + Duration::from_millis(100),
                &mut harness.task,
            )
            .await
            .is_err(),
            "terminal delivery must wait for capacity rather than drop frames"
        );
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 99,
                payload: Payload::Fin
            }
        );
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 1,
                payload: Payload::Fin
            }
        );
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 1,
                payload: Payload::Close
            }
        );
        timeout(Duration::from_secs(5), harness.task)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            harness.events.recv().await,
            Some(ForwardStreamEvent::Closed {
                stream_id: 1,
                epoch: 1,
            })
        ));
    }

    #[tokio::test]
    async fn sequential_stream_completions_release_tasks_without_stopping_the_tunnel() {
        let (mut tunnel, mut events) = test_tunnel(Arc::new(ForwardAdmission::new(4, 8)));
        for stream_id in 1..=MAX_STREAMS as u32 * 3 {
            let (inbound_tx, inbound) = mpsc::channel(FORWARD_INBOUND_CAPACITY);
            let (kill, kill_rx) = watch::channel(());
            tunnel.streams.insert(
                stream_id,
                ForwardStream {
                    inbound_tx,
                    phase: StreamPhase::Open,
                    epoch: 1,
                    kill,
                },
            );
            let permit = tunnel.admission.acquire_stream().unwrap();
            tunnel.tasks.spawn(run_forward_stream(
                stream_id,
                1,
                piped_command("/bin/true", &[]),
                permit,
                tunnel.events.clone(),
                inbound,
                kill_rx,
            ));
            let mut closed = false;
            loop {
                match timeout(Duration::from_secs(5), events.recv())
                    .await
                    .unwrap()
                    .unwrap()
                {
                    ForwardStreamEvent::Frame(Frame {
                        payload: Payload::Close,
                        ..
                    }) => closed = true,
                    ForwardStreamEvent::Frame(_) => {}
                    ForwardStreamEvent::Closed { stream_id, epoch } => {
                        assert!(closed, "a terminal frame must precede reservation release");
                        tunnel.on_closed(stream_id, epoch);
                        break;
                    }
                }
            }
            timeout(Duration::from_secs(5), tunnel.reap_stream_task())
                .await
                .unwrap()
                .unwrap();
            assert!(tunnel.tasks.is_empty());
            assert!(tunnel.streams.is_empty());
        }
    }

    #[tokio::test]
    async fn global_cancellation_does_not_wait_for_terminal_queue_capacity() {
        for command in [piped_command("/bin/cat", &[]), piped_command("", &[])] {
            let (events, mut events_rx) = mpsc::channel(1);
            events
                .try_send(ForwardStreamEvent::Frame(Frame {
                    stream_id: 99,
                    payload: Payload::Fin,
                }))
                .expect("fill the outbound queue");
            let (_inbound, inbound_rx) = mpsc::channel(FORWARD_INBOUND_CAPACITY);
            let (kill, kill_rx) = watch::channel(());
            let permit = Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap();
            kill.send_replace(());
            let task = tokio::spawn(run_forward_stream(
                1, 1, command, permit, events, inbound_rx, kill_rx,
            ));
            timeout(Duration::from_secs(5), task)
                .await
                .expect("cancellation must not wait for a blocked peer")
                .expect("stream task");
            assert!(matches!(
                events_rx.try_recv(),
                Ok(ForwardStreamEvent::Frame(Frame {
                    stream_id: 99,
                    payload: Payload::Fin,
                }))
            ));
            assert!(events_rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn stream_relay_preserves_data_before_fin() {
        let mut harness = StreamHarness::start(piped_command("/bin/cat", &[]), 7);
        harness
            .inbound
            .send(InboundFrame::Data(b"hello-forward".to_vec()))
            .await
            .expect("stream input");
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 7,
                payload: Payload::Data(b"hello-forward".to_vec()),
            }
        );

        harness
            .inbound
            .send(InboundFrame::Fin)
            .await
            .expect("client half-close");
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 7,
                payload: Payload::Fin,
            }
        );
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 7,
                payload: Payload::Close
            }
        );
        timeout(Duration::from_secs(5), harness.task)
            .await
            .expect("stream task ends after the remote half-closes")
            .expect("stream task");
    }

    #[tokio::test]
    async fn remote_eof_before_failure_still_reports_error_and_close() {
        let mut harness = StreamHarness::start(
            piped_command("/bin/sh", &["-c", "exec 1>&-; read ignored; exit 1"]),
            12,
        );
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 12,
                payload: Payload::Fin
            }
        );
        harness
            .inbound
            .send(InboundFrame::Data(b"finish\n".to_vec()))
            .await
            .expect("unblock failing child");
        assert!(matches!(
            harness.next_frame().await.payload,
            Payload::Error(_)
        ));
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 12,
                payload: Payload::Close
            }
        );
        timeout(Duration::from_secs(5), harness.task)
            .await
            .expect("failed child ends")
            .expect("stream task");
    }

    #[tokio::test]
    async fn remote_eof_keeps_the_client_direction_open() {
        // Closes stdout (remote FIN) but keeps stdin open and the process alive.
        let mut harness = StreamHarness::start(
            piped_command(
                "/bin/sh",
                &["-c", "printf bye; exec 1>&-; exec /bin/cat >/dev/null"],
            ),
            3,
        );
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 3,
                payload: Payload::Data(b"bye".to_vec()),
            }
        );
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 3,
                payload: Payload::Fin,
            }
        );
        // The remote half is done but the child must survive until the client
        // finishes: killing it here would drop the client→remote direction.
        assert!(
            timeout(Duration::from_millis(300), &mut harness.task)
                .await
                .is_err(),
            "remote EOF must not end the stream while the client direction is open"
        );

        // A client FIN completes the half-close and releases the task.
        harness
            .inbound
            .send(InboundFrame::Fin)
            .await
            .expect("client half-close");
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 3,
                payload: Payload::Close
            }
        );
        timeout(Duration::from_secs(5), harness.task)
            .await
            .expect("client FIN ends the stream")
            .expect("stream task");
    }

    #[tokio::test]
    async fn client_close_kills_the_sidecar_and_acknowledges_close() {
        let mut harness = StreamHarness::start(piped_command("/bin/sleep", &["30"]), 9);
        harness
            .inbound
            .send(InboundFrame::Close)
            .await
            .expect("client abort");
        assert_eq!(
            harness.next_frame().await,
            Frame {
                stream_id: 9,
                payload: Payload::Close
            }
        );
        timeout(Duration::from_secs(5), harness.task)
            .await
            .expect("aborted child is reaped")
            .expect("stream task");
        assert!(matches!(
            harness.events.recv().await,
            Some(ForwardStreamEvent::Closed { stream_id: 9, .. }) | None
        ));
        assert!(
            harness.events.try_recv().is_err(),
            "no data or duplicate terminal frame after CLOSE"
        );
    }

    #[tokio::test]
    async fn stream_cap_closes_the_whole_tunnel_and_every_child() {
        let admission = Arc::new(ForwardAdmission::new(4, MAX_STREAMS * 2));
        let (mut tunnel, _events) = test_tunnel(admission);
        let mut reserved = Vec::new();
        for stream_id in 1..=MAX_STREAMS as u32 {
            reserved.push(insert_test_stream(
                &mut tunnel,
                stream_id,
                StreamPhase::Open,
                FORWARD_INBOUND_CAPACITY,
            ));
        }

        let close = tunnel
            .handle(Frame {
                stream_id: 99,
                payload: Payload::Open,
            })
            .await
            .expect("a full stream table must close the tunnel");
        assert_eq!(
            close,
            (WS_CLOSE_TARGET_UNAVAILABLE, "Forward stream limit reached")
        );

        tunnel.shutdown().await;
        for mut stream in reserved {
            stream
                .assert_closed("the tunnel close must drop every stream queue")
                .await;
            assert!(
                timeout(Duration::from_secs(5), stream.kill.changed())
                    .await
                    .is_ok(),
                "shutdown wakes each cancellation handle"
            );
        }
    }

    #[tokio::test]
    async fn exhausted_global_sidecar_admission_closes_the_affected_tunnel() {
        let admission = Arc::new(ForwardAdmission::new(4, 1));
        let held = admission.acquire_stream().expect("the only sidecar slot");
        let (mut tunnel, _events) = test_tunnel(Arc::clone(&admission));
        let mut reserved =
            insert_test_stream(&mut tunnel, 2, StreamPhase::Open, FORWARD_INBOUND_CAPACITY);

        let close = tunnel
            .handle(Frame {
                stream_id: 3,
                payload: Payload::Open,
            })
            .await
            .expect("an exhausted global sidecar cap must close the tunnel");
        assert_eq!(
            close,
            (WS_CLOSE_TARGET_UNAVAILABLE, "Forward capacity exhausted")
        );

        tunnel.shutdown().await;
        reserved
            .assert_closed("the affected tunnel must drop its existing stream queue as well")
            .await;
        assert!(
            timeout(Duration::from_secs(5), reserved.kill.changed())
                .await
                .is_ok()
        );
        drop(held);
    }

    #[tokio::test]
    async fn stream_id_is_reserved_until_its_child_is_reaped() {
        let (mut tunnel, _events) = test_tunnel(Arc::new(ForwardAdmission::new(4, 8)));
        let mut reserved =
            insert_test_stream(&mut tunnel, 5, StreamPhase::Open, FORWARD_INBOUND_CAPACITY);

        // A second OPEN while the first child is alive is refused, not reused.
        let close = tunnel
            .handle(Frame {
                stream_id: 5,
                payload: Payload::Open,
            })
            .await
            .expect("an active id must not be reused");
        assert_eq!(
            close,
            (WS_CLOSE_INVALID_PAYLOAD, "Forward stream is still active")
        );

        // The client closes: the id stays reserved until the child is reaped.
        assert!(
            tunnel
                .handle(Frame {
                    stream_id: 5,
                    payload: Payload::Close,
                })
                .await
                .is_none()
        );
        deliver_pending_or_fail(&mut tunnel).await;
        assert!(tunnel.streams.contains_key(&5));
        assert_eq!(
            tunnel.streams[&5].phase,
            StreamPhase::Closing,
            "a closed id is reserved while its child drains"
        );
        assert_eq!(
            tunnel
                .handle(Frame {
                    stream_id: 5,
                    payload: Payload::Open,
                })
                .await,
            Some((WS_CLOSE_INVALID_PAYLOAD, "Forward stream is still active")),
            "a closing id is still reserved"
        );

        // A stale reaped event from an older instance cannot remove anything.
        tunnel.on_closed(5, tunnel.streams[&5].epoch + 100);
        assert!(tunnel.streams.contains_key(&5));

        let epoch = tunnel.streams[&5].epoch;
        tunnel.on_closed(5, epoch);
        assert!(!tunnel.streams.contains_key(&5));
        assert!(tunnel.is_retired(5));
        assert!(matches!(
            timeout(Duration::from_secs(5), reserved.inbound.recv()).await,
            Ok(Some(InboundFrame::Close))
        ));
        reserved
            .assert_closed("the reaped stream queue is dropped")
            .await;
    }

    #[tokio::test]
    async fn stale_reaped_event_cannot_remove_a_replacement_stream() {
        let (mut tunnel, _events) = test_tunnel(Arc::new(ForwardAdmission::new(4, 8)));
        let _old = insert_test_stream(&mut tunnel, 6, StreamPhase::Open, FORWARD_INBOUND_CAPACITY);
        let old_epoch = tunnel.streams[&6].epoch;
        tunnel.on_closed(6, old_epoch);
        assert!(!tunnel.streams.contains_key(&6));

        // The id is reused by a new instance; the old event is now stale.
        let _replacement =
            insert_test_stream(&mut tunnel, 6, StreamPhase::Open, FORWARD_INBOUND_CAPACITY);
        tunnel.on_closed(6, old_epoch);
        assert!(
            tunnel.streams.contains_key(&6),
            "a stale Closed event must not remove the replacement stream"
        );
    }

    #[tokio::test]
    async fn refused_stream_retires_inflight_client_frames() {
        let (mut tunnel, mut events) = test_tunnel(Arc::new(ForwardAdmission::new(4, 8)));
        assert!(
            tunnel.open(21).await.is_none(),
            "a missing master refuses this stream"
        );
        assert!(matches!(
            events.recv().await,
            Some(ForwardStreamEvent::Frame(Frame {
                stream_id: 21,
                payload: Payload::Error(_)
            }))
        ));
        assert!(matches!(
            events.recv().await,
            Some(ForwardStreamEvent::Frame(Frame {
                stream_id: 21,
                payload: Payload::Close
            }))
        ));
        for payload in [
            Payload::Data(b"in-flight".to_vec()),
            Payload::Fin,
            Payload::Close,
        ] {
            assert!(
                tunnel
                    .handle(Frame {
                        stream_id: 21,
                        payload
                    })
                    .await
                    .is_none()
            );
        }
        assert!(tunnel.streams.is_empty());
        assert!(!tunnel.has_pending());
    }

    #[tokio::test]
    async fn refused_stream_never_enqueues_a_partial_terminal_pair() {
        let (mut tunnel, mut events) = test_tunnel(Arc::new(ForwardAdmission::new(4, 8)));
        for _ in 1..FORWARD_STREAM_EVENTS_CAPACITY {
            tunnel
                .events
                .try_send(ForwardStreamEvent::Frame(Frame {
                    stream_id: 1,
                    payload: Payload::Fin,
                }))
                .expect("fill event queue");
        }
        assert_eq!(
            tunnel.refuse_stream(22, "SSH session unavailable"),
            Some((WS_CLOSE_TARGET_UNAVAILABLE, "Forwarding stalled"))
        );
        for _ in 1..FORWARD_STREAM_EVENTS_CAPACITY {
            assert!(matches!(
                events.try_recv(),
                Ok(ForwardStreamEvent::Frame(Frame {
                    stream_id: 1,
                    payload: Payload::Fin
                }))
            ));
        }
        assert!(
            events.try_recv().is_err(),
            "the refusal must not leave an ERROR without CLOSE"
        );
    }

    #[tokio::test]
    async fn illegal_client_state_is_rejected_but_retired_late_frames_are_dropped() {
        let (mut tunnel, _events) = test_tunnel(Arc::new(ForwardAdmission::new(4, 8)));

        assert_eq!(
            tunnel
                .handle(Frame {
                    stream_id: 1,
                    payload: Payload::Data(b"late".to_vec()),
                })
                .await,
            Some((WS_CLOSE_INVALID_PAYLOAD, "Unknown forward stream"))
        );

        let mut stream =
            insert_test_stream(&mut tunnel, 2, StreamPhase::Open, FORWARD_INBOUND_CAPACITY);
        assert!(
            tunnel
                .handle(Frame {
                    stream_id: 2,
                    payload: Payload::Fin,
                })
                .await
                .is_none()
        );
        // The client's FIN is delivered before the next client frame is read.
        deliver_pending_or_fail(&mut tunnel).await;
        assert_eq!(
            tunnel
                .handle(Frame {
                    stream_id: 2,
                    payload: Payload::Data(b"after-fin".to_vec()),
                })
                .await,
            Some((WS_CLOSE_INVALID_PAYLOAD, "Forward data after FIN"))
        );
        assert_eq!(
            tunnel
                .handle(Frame {
                    stream_id: 2,
                    payload: Payload::Fin,
                })
                .await,
            Some((WS_CLOSE_INVALID_PAYLOAD, "Duplicate forward FIN"))
        );
        // The ordered queue received exactly one FIN and no data frame.
        assert!(matches!(
            stream.inbound.recv().await,
            Some(InboundFrame::Fin)
        ));
        assert!(stream.inbound.try_recv().is_err());

        // A retired id keeps accepting in-flight frames without affecting
        // anything alive.
        let _retired =
            insert_test_stream(&mut tunnel, 3, StreamPhase::Open, FORWARD_INBOUND_CAPACITY);
        let epoch = tunnel.streams[&3].epoch;
        tunnel.on_closed(3, epoch);
        assert!(
            tunnel
                .handle(Frame {
                    stream_id: 3,
                    payload: Payload::Data(b"in-flight".to_vec()),
                })
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn blocked_stream_queue_defers_delivery_and_stays_cancellable() {
        let (mut tunnel, _events) = test_tunnel(Arc::new(ForwardAdmission::new(4, 8)));
        // Capacity one, already full, and nobody drains it.
        let mut stream = insert_test_stream(&mut tunnel, 4, StreamPhase::Open, 1);
        tunnel.streams[&4]
            .inbound_tx
            .send(InboundFrame::Data(b"fill".to_vec()))
            .await
            .expect("fill the queue");

        // Accepting the client frame must not wait for the queue: the tunnel
        // keeps draining remote-output events while the frame is pending.
        let started = Instant::now();
        assert!(
            tunnel
                .handle(Frame {
                    stream_id: 4,
                    payload: Payload::Data(b"blocked".to_vec()),
                })
                .await
                .is_none()
        );
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "the owner must not block on a full stream queue"
        );
        assert!(tunnel.has_pending());

        // Delivery has no deadline: a valid slow peer may stay backpressured.
        // The frame must survive losing the race (cancel-safe send) and the
        // tunnel must stay responsive.
        let (inbound_tx, frame) = tunnel.pending_delivery().expect("pending frame");
        assert!(
            timeout(Duration::from_millis(200), inbound_tx.send(frame))
                .await
                .is_err(),
            "delivery must wait for the stream instead of failing on a deadline"
        );
        assert!(
            tunnel.has_pending(),
            "an undelivered frame stays queued for the next poll"
        );
        assert_eq!(tunnel.streams[&4].phase, StreamPhase::Open);

        // Once the sidecar drains its queue the frame is delivered and the
        // stream stays usable.
        assert!(matches!(
            stream.inbound.recv().await,
            Some(InboundFrame::Data(bytes)) if bytes.as_slice() == b"fill"
        ));
        deliver_pending_or_fail(&mut tunnel).await;
        assert!(!tunnel.has_pending());
        assert_eq!(tunnel.streams[&4].phase, StreamPhase::Open);
        assert!(matches!(
            stream.inbound.recv().await,
            Some(InboundFrame::Data(bytes)) if bytes.as_slice() == b"blocked"
        ));
        assert!(
            !stream.kill.has_changed().expect("cancellation channel"),
            "a backpressured but healthy stream must not be cancelled"
        );
    }

    #[tokio::test]
    async fn blocked_stdin_write_does_not_stop_reading_remote_output() {
        // The sidecar never reads stdin and writes 200 KiB to stdout. Once the
        // client→remote write blocks on a full pipe, the remote direction must
        // still be pumped; otherwise a write-before-read peer would deadlock.
        let mut harness = StreamHarness::start(
            piped_command("/bin/sh", &["-c", "exec head -c 200000 /dev/zero"]),
            11,
        );
        harness
            .inbound
            .send(InboundFrame::Data(vec![0u8; MAX_DATA]))
            .await
            .expect("first client frame");
        harness
            .inbound
            .send(InboundFrame::Data(vec![0u8; MAX_DATA]))
            .await
            .expect("second client frame");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut received = 0usize;
        while received < 100_000 {
            assert!(
                Instant::now() < deadline,
                "the remote direction stalled behind a blocked stdin write"
            );
            match harness.next_frame().await.payload {
                Payload::Data(bytes) => received += bytes.len(),
                other => panic!("unexpected frame before the remote output drained: {other:?}"),
            }
        }
        harness.kill.send_replace(());
        timeout(Duration::from_secs(5), harness.task)
            .await
            .expect("stream task ends after cancellation")
            .expect("stream task");
    }

    #[tokio::test]
    async fn forward_route_admits_only_a_ready_forward_grant() {
        let provider = StaticProxySharedSecretProvider::ephemeral_embedded().expect("provider");
        let secret = provider.get().expect("credential").secret;
        let state = Arc::new(
            ProxyState::new_with_provider(
                &piping_inventory_domain::config::ProxyConfig::default(),
                Arc::new(provider),
            )
            .expect("proxy state"),
        );
        let connection_id = Uuid::now_v7();
        let entry = super::super::super::ProxyConnection::new(
            serde_json::json!({
                "connection_type": "ssh",
                "host": "10.0.0.5",
                "port": 22,
                "credentials": { "username": "ops" },
            }),
            Arc::new(RwLock::new(ConnectionMetricsState::default())),
        );
        let generation = entry.generation;
        state.connections.write().await.insert(connection_id, entry);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
        let address = listener.local_addr().expect("listener address");
        let server = tokio::spawn(async move {
            axum::serve(listener, super::super::super::build_proxy_router(state))
                .await
                .expect("fixture server");
        });
        let target = ForwardTarget {
            host: "db.internal".into(),
            port: 5432,
        };
        let request = |id: Uuid, token: &str| {
            let mut request = format!("ws://{address}/proxy/v1/ws/forward/{id}")
                .into_client_request()
                .expect("forwarding request");
            request.headers_mut().insert(
                FORWARD_TICKET_HEADER,
                token.parse().expect("forwarding header"),
            );
            request
        };

        // A ticket grant carries API credentials and belongs to the API relay.
        let ticket = create_forward_ticket(
            &secret,
            connection_id,
            Uuid::now_v7(),
            generation,
            &target,
            &ForwardEvidence {
                cookie: Some("session=test".into()),
                auth_method: "cookie".into(),
                api_token_id: None,
            },
        )
        .expect("ticket");
        assert_status(
            connect_async(request(connection_id, &ticket)).await,
            StatusCode::UNAUTHORIZED,
        )
        .await;

        // Operator grants never open a forwarding leg.
        let operator =
            create_proxy_ws_token(&secret, connection_id, Uuid::now_v7()).expect("operator token");
        assert_status(
            connect_async(request(connection_id, &operator)).await,
            StatusCode::UNAUTHORIZED,
        )
        .await;

        // A scoped Forward grant with no ready ControlMaster is refused as a
        // conflict: readiness is read from the live session, not the token.
        let forward = create_proxy_forward_ws_token(
            &secret,
            connection_id,
            Uuid::now_v7(),
            generation,
            &target,
        )
        .expect("forward token");
        assert_status(
            connect_async(request(connection_id, &forward)).await,
            StatusCode::CONFLICT,
        )
        .await;
        assert_status(
            connect_async(format!(
                "ws://{address}/proxy/v1/ws/forward/{connection_id}?token={forward}"
            ))
            .await,
            StatusCode::UNAUTHORIZED,
        )
        .await;
        let mut duplicate = request(connection_id, &forward);
        duplicate.headers_mut().append(
            FORWARD_TICKET_HEADER,
            forward.parse().expect("forwarding header"),
        );
        assert_status(connect_async(duplicate).await, StatusCode::UNAUTHORIZED).await;

        // A stale generation is refused even with a valid Forward grant.
        let stale = create_proxy_forward_ws_token(
            &secret,
            connection_id,
            Uuid::now_v7(),
            Uuid::now_v7(),
            &target,
        )
        .expect("stale forward token");
        assert_status(
            connect_async(request(connection_id, &stale)).await,
            StatusCode::CONFLICT,
        )
        .await;

        // An unknown connection is not addressable at all.
        let unknown = Uuid::now_v7();
        let unknown_token =
            create_proxy_forward_ws_token(&secret, unknown, Uuid::now_v7(), generation, &target)
                .expect("unknown connection token");
        assert_status(
            connect_async(request(unknown, &unknown_token)).await,
            StatusCode::NOT_FOUND,
        )
        .await;

        server.abort();
    }

    async fn assert_status(
        result: Result<
            (
                tokio_tungstenite::WebSocketStream<MaybeTlsStream<TcpStream>>,
                axum::http::Response<Option<Vec<u8>>>,
            ),
            WsError,
        >,
        expected: StatusCode,
    ) {
        match result {
            Ok((mut socket, response)) => {
                assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
                // The route must refuse before any upgrade; close the unexpected
                // socket and fail the test.
                let _ = socket.close(None).await;
                panic!("the route must refuse the leg before any upgrade");
            }
            Err(WsError::Http(response)) => assert_eq!(response.status(), expected),
            Err(other) => panic!("unexpected connect failure: {other}"),
        }
    }
}
