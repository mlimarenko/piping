//! Local TCP port forwarding for the desktop shell.
//!
//! The authorized service page obtains a short-lived ticket and calls these
//! commands. The shell connects to the service's multiplexed forwarding socket
//! and listens on the desktop user's loopback interface only. Every byte that
//! reaches the remote host passes through that authenticated socket; the local
//! listener never exposes a LAN address.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use piping_contracts::ssh_forward::{
    Direction, FORWARD_TICKET_HEADER, ForwardTarget, Frame, MAX_DATA, MAX_ERROR, MAX_STREAMS,
    MAX_TUNNELS_PER_SESSION, Payload,
};
use serde::Serialize;
use tauri::{AppHandle, Manager, Url, WebviewWindow};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};

use crate::service_for_window;

/// The only address a native listener is ever bound to.
const LOCAL_HOST: &str = "127.0.0.1";
const FORWARD_PATH_PREFIX: &str = "/api/v1/ws/ssh/";
const FORWARD_PATH_SUFFIX: &str = "/forward";
const SESSION_ID_MAX_LEN: usize = 128;
const TOKEN_MAX_LEN: usize = 16 * 1024;
const URL_MAX_LEN: usize = 2048;
const FORWARD_ID_MAX_LEN: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const WRITER_STOP_TIMEOUT: Duration = Duration::from_secs(1);
const STREAM_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
const WS_QUEUE_FRAMES: usize = 64;
const STREAM_QUEUE_FRAMES: usize = 8;
const ABORTED_STREAM_RETENTION: usize = 64;
const WS_MESSAGE_MAX: usize = 5 + MAX_DATA;
const ENDED_RECORDS_RETAINED: usize = 8;

type ForwardSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;
type StreamErrorSink = Arc<dyn Fn(String) + Send + Sync>;
type ForwardStop = (watch::Sender<bool>, Option<JoinHandle<()>>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum ForwardStatus {
    Active,
    Stopped,
    Failed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortForwardDescription {
    id: String,
    session_id: String,
    local_host: String,
    local_port: u16,
    remote_host: String,
    remote_port: u16,
    status: ForwardStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct Record {
    sequence: u64,
    owner: String,
    generation: u64,
    description: PortForwardDescription,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Registry {
    next_generation: u64,
    next_sequence: u64,
    generations: HashMap<String, u64>,
    records: HashMap<String, Record>,
}

/// Managed state for the window-scoped forward registry.
pub struct PortForwardManager {
    registry: Mutex<Registry>,
    open_gate: tokio::sync::Mutex<()>,
}

impl Default for PortForwardManager {
    fn default() -> Self {
        Self {
            registry: Mutex::new(Registry::default()),
            open_gate: tokio::sync::Mutex::new(()),
        }
    }
}

impl PortForwardManager {
    /// Start a new window generation, discarding forwards of a dead window
    /// that happened to use the same label.
    fn register_window(&self, label: &str) -> u64 {
        let mut registry = self.registry.lock().expect("forward registry lock");
        registry.register_window(label)
    }

    fn stop_window(&self, label: &str) {
        let mut registry = self.registry.lock().expect("forward registry lock");
        registry.generations.remove(label);
        registry.remove_owner(label);
    }

    fn generation(&self, label: &str) -> Option<u64> {
        let registry = self.registry.lock().expect("forward registry lock");
        registry.generations.get(label).copied()
    }

    fn ensure_capacity(&self, owner: &str, generation: u64) -> Result<(), String> {
        let registry = self.registry.lock().expect("forward registry lock");
        registry.ensure_capacity(owner, generation)
    }

    fn insert(
        &self,
        id: &str,
        owner: &str,
        generation: u64,
        description: PortForwardDescription,
        stop: watch::Sender<bool>,
    ) -> Result<(), String> {
        let mut registry = self.registry.lock().expect("forward registry lock");
        registry.ensure_capacity(owner, generation)?;
        registry.insert(id, owner, generation, description, stop);
        Ok(())
    }

    fn attach_task(&self, id: &str, task: JoinHandle<()>) {
        let mut registry = self.registry.lock().expect("forward registry lock");
        let Some(record) = registry.records.get_mut(id) else {
            task.abort();
            return;
        };
        if record.description.status == ForwardStatus::Active {
            record.task = Some(task);
        } else {
            task.abort();
        }
    }

    fn list(&self, owner: &str) -> Vec<PortForwardDescription> {
        let registry = self.registry.lock().expect("forward registry lock");
        registry.list(owner)
    }

    fn close_for(&self, owner: &str, id: &str) -> Result<ForwardStop, String> {
        let mut registry = self.registry.lock().expect("forward registry lock");
        registry.close(owner, id)
    }

    fn mark_failed(&self, id: &str, owner: &str, message: &str) {
        let mut registry = self.registry.lock().expect("forward registry lock");
        registry.mark_failed(id, owner, message);
    }

    fn note_error(&self, id: &str, owner: &str, message: &str) {
        let mut registry = self.registry.lock().expect("forward registry lock");
        registry.note_error(id, owner, message);
    }
}

impl Registry {
    fn ensure_capacity(&self, owner: &str, generation: u64) -> Result<(), String> {
        if self.generations.get(owner) != Some(&generation) {
            return Err("the Piping window was closed or reloaded".to_string());
        }
        let active = self
            .records
            .values()
            .filter(|record| {
                record.owner == owner
                    && record.generation == generation
                    && record.description.status == ForwardStatus::Active
            })
            .count();
        if active >= MAX_TUNNELS_PER_SESSION {
            return Err(format!(
                "this window already has {MAX_TUNNELS_PER_SESSION} active port forwards"
            ));
        }
        Ok(())
    }

    fn register_window(&mut self, label: &str) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let generation = self.next_generation;
        self.generations.insert(label.to_string(), generation);
        self.remove_owner(label);
        generation
    }

    fn remove_owner(&mut self, owner: &str) {
        let ids: Vec<String> = self
            .records
            .iter()
            .filter(|(_, record)| record.owner == owner)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(record) = self.records.remove(&id) {
                stop_record(record);
            }
        }
    }

    fn insert(
        &mut self,
        id: &str,
        owner: &str,
        generation: u64,
        description: PortForwardDescription,
        stop: watch::Sender<bool>,
    ) {
        let mut ended: Vec<(u64, String)> = self
            .records
            .iter()
            .filter(|(_, record)| {
                record.owner == owner && record.description.status != ForwardStatus::Active
            })
            .map(|(id, record)| (record.sequence, id.clone()))
            .collect();
        if ended.len() >= ENDED_RECORDS_RETAINED {
            ended.sort_unstable();
            let excess = ended.len() + 1 - ENDED_RECORDS_RETAINED;
            for (_, ended_id) in ended.into_iter().take(excess) {
                self.records.remove(&ended_id);
            }
        }

        self.next_sequence = self.next_sequence.wrapping_add(1);
        self.records.insert(
            id.to_string(),
            Record {
                sequence: self.next_sequence,
                owner: owner.to_string(),
                generation,
                description,
                stop,
                task: None,
            },
        );
    }

    fn list(&self, owner: &str) -> Vec<PortForwardDescription> {
        let Some(generation) = self.generations.get(owner).copied() else {
            return Vec::new();
        };
        let mut records: Vec<&Record> = self
            .records
            .values()
            .filter(|record| record.owner == owner && record.generation == generation)
            .collect();
        records.sort_by_key(|record| record.sequence);
        records
            .into_iter()
            .map(|record| record.description.clone())
            .collect()
    }

    fn close(&mut self, owner: &str, id: &str) -> Result<ForwardStop, String> {
        if !valid_identifier(id, FORWARD_ID_MAX_LEN) {
            return Err("port forward not found".to_string());
        }
        let record = self
            .records
            .get_mut(id)
            .filter(|record| record.owner == owner)
            .ok_or_else(|| "port forward not found".to_string())?;
        if record.description.status == ForwardStatus::Active {
            record.description.status = ForwardStatus::Stopped;
            record.description.error = None;
        }
        Ok((record.stop.clone(), record.task.take()))
    }

    fn mark_failed(&mut self, id: &str, owner: &str, message: &str) {
        let Some(record) = self.records.get_mut(id) else {
            return;
        };
        if record.owner != owner || record.description.status != ForwardStatus::Active {
            return;
        }
        record.description.status = ForwardStatus::Failed;
        record.description.error = Some(safe_error(message));
    }

    fn note_error(&mut self, id: &str, owner: &str, message: &str) {
        let Some(record) = self.records.get_mut(id) else {
            return;
        };
        if record.owner != owner || record.description.status != ForwardStatus::Active {
            return;
        }
        record.description.error = Some(safe_error(message));
    }
}

fn stop_record(record: Record) {
    let _ = record.stop.send(true);
    if let Some(task) = record.task {
        task.abort();
    }
}

/// Runs a validated ticket request. The WebSocket handshake happens before a
/// record exists, so a rejected ticket or unreachable service is reported as an
/// error instead of a broken forward marked active.
#[expect(
    clippy::too_many_arguments,
    reason = "the command signature is the agreed page-to-shell contract"
)]
#[tauri::command]
pub async fn open_port_forward(
    app: AppHandle,
    window: WebviewWindow,
    websocket_url: String,
    token: String,
    session_id: String,
    local_port: Option<u16>,
    remote_host: String,
    remote_port: u16,
) -> Result<PortForwardDescription, String> {
    let service = service_for_window(&app, &window)?;
    let target = validate_forward_request(
        &service,
        &websocket_url,
        &token,
        &session_id,
        local_port,
        &remote_host,
        remote_port,
    )?;
    let owner = window.label().to_string();
    let manager = app.state::<PortForwardManager>();
    let _open_gate = manager.open_gate.lock().await;
    let generation = manager
        .generation(&owner)
        .ok_or_else(|| "window does not belong to a Piping instance".to_string())?;
    manager.ensure_capacity(&owner, generation)?;

    let listener = bind_local(target.local_port)?;
    let local_addr = listener
        .local_addr()
        .map_err(|_| "the local listener address is unavailable".to_string())?;
    if local_addr.ip() != Ipv4Addr::LOCALHOST {
        return Err("the local listener is not bound to loopback".to_string());
    }

    let websocket = connect_websocket(&target.websocket_url, &token).await?;
    let id = next_forward_id();
    let description = PortForwardDescription {
        id: id.clone(),
        session_id,
        local_host: LOCAL_HOST.to_string(),
        local_port: local_addr.port(),
        remote_host: target.target.host,
        remote_port: target.target.port,
        status: ForwardStatus::Active,
        error: None,
    };
    let (stop, stop_rx) = watch::channel(false);
    manager.insert(&id, &owner, generation, description.clone(), stop.clone())?;

    let failure_app = app.clone();
    let failure_id = id.clone();
    let failure_owner = owner.clone();
    let error_app = app.clone();
    let error_id = id.clone();
    let error_owner = owner.clone();
    let on_stream_error: StreamErrorSink = Arc::new(move |message| {
        error_app
            .state::<PortForwardManager>()
            .note_error(&error_id, &error_owner, &message);
    });
    let task = tokio::spawn(async move {
        match run_relay(listener, websocket, stop, stop_rx, on_stream_error, None).await {
            Ok(()) => {}
            Err(message) => failure_app.state::<PortForwardManager>().mark_failed(
                &failure_id,
                &failure_owner,
                &message,
            ),
        }
    });
    manager.attach_task(&id, task);

    Ok(description)
}

#[tauri::command]
pub async fn close_port_forward(
    app: AppHandle,
    window: WebviewWindow,
    id: String,
) -> Result<(), String> {
    service_for_window(&app, &window)?;
    let manager = app.state::<PortForwardManager>();
    let (stop, task) = manager.close_for(window.label(), &id)?;
    let _ = stop.send(true);
    if let Some(mut task) = task
        && timeout(STOP_TIMEOUT, &mut task).await.is_err()
    {
        task.abort();
        let _ = task.await;
    }
    Ok(())
}

#[tauri::command]
pub fn list_port_forwards(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<Vec<PortForwardDescription>, String> {
    service_for_window(&app, &window)?;
    Ok(app.state::<PortForwardManager>().list(window.label()))
}

/// Registers a newly built service window. The generation prevents a reused
/// label from inheriting the previous window's forwards.
pub(crate) fn register_service_window(app: &AppHandle, label: &str) {
    app.state::<PortForwardManager>().register_window(label);
}

/// Stops every forward owned by a window that was destroyed or navigated away
/// from its service origin.
pub(crate) fn stop_window_forwards(app: &AppHandle, label: &str) {
    app.state::<PortForwardManager>().stop_window(label);
}

struct ValidatedRequest {
    websocket_url: Url,
    target: ForwardTarget,
    local_port: Option<u16>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "one validation boundary mirrors the untrusted command fields"
)]
fn validate_forward_request(
    service: &Url,
    raw_url: &str,
    token: &str,
    session_id: &str,
    local_port: Option<u16>,
    remote_host: &str,
    remote_port: u16,
) -> Result<ValidatedRequest, String> {
    validate_ticket(token)?;
    if !valid_identifier(session_id, SESSION_ID_MAX_LEN) {
        return Err("invalid SSH session identifier".to_string());
    }
    let target = ForwardTarget {
        host: remote_host.to_string(),
        port: remote_port,
    };
    target
        .validate()
        .map_err(|_| "invalid remote host or port".to_string())?;
    let websocket_url = validate_websocket_url(service, raw_url, session_id)?;
    Ok(ValidatedRequest {
        websocket_url,
        target,
        local_port,
    })
}

fn validate_websocket_url(service: &Url, raw_url: &str, session_id: &str) -> Result<Url, String> {
    if raw_url.is_empty() || raw_url.len() > URL_MAX_LEN {
        return Err("invalid forwarding address".to_string());
    }
    if raw_url
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err("invalid forwarding address".to_string());
    }
    let url = Url::parse(raw_url).map_err(|_| "invalid forwarding address".to_string())?;
    let expected_scheme = match service.scheme() {
        "http" => "ws",
        "https" => "wss",
        _ => return Err("the Piping instance is not an HTTP service".to_string()),
    };
    if url.scheme() != expected_scheme
        || url.host_str() != service.host_str()
        || url.port_or_known_default() != service.port_or_known_default()
    {
        return Err("the forwarding address is outside this Piping instance".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("the forwarding address must not contain credentials".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("the forwarding address must not contain a query or fragment".to_string());
    }
    let expected_path = format!("{FORWARD_PATH_PREFIX}{session_id}{FORWARD_PATH_SUFFIX}");
    if url.path() != expected_path {
        return Err("the forwarding address does not match this SSH session".to_string());
    }
    Ok(url)
}

fn validate_ticket(token: &str) -> Result<(), String> {
    // The ticket is opaque and travels only in the dedicated native request
    // header, so the URL and access logs stay free of it. Reject structural
    // hazards (empty, control, whitespace, non-ASCII, oversized) rather than
    // the backend's alphabet.
    let option_like = token.starts_with('-') && token.len() <= 64;
    let valid = !token.is_empty()
        && token.len() <= TOKEN_MAX_LEN
        && !option_like
        && token.bytes().all(|byte| (33..=126).contains(&byte));
    if valid {
        Ok(())
    } else {
        Err("invalid port forwarding ticket".to_string())
    }
}

fn valid_identifier(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn bind_local(local_port: Option<u16>) -> Result<StdTcpListener, String> {
    let port = local_port.unwrap_or(0);
    let listener = StdTcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .map_err(|_| "the local port is unavailable on 127.0.0.1".to_string())?;
    listener
        .set_nonblocking(true)
        .map_err(|_| "the local listener could not be prepared".to_string())?;
    Ok(listener)
}

fn ensure_crypto_provider() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// A dedicated header keeps the ticket out of request URLs. Transport errors
/// below use fixed text rather than exposing request headers or server replies.
async fn connect_websocket(url: &Url, token: &str) -> Result<ForwardSocket, String> {
    ensure_crypto_provider();
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|_| "invalid forwarding address".to_string())?;
    let value = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(token)
        .map_err(|_| "invalid port forwarding ticket".to_string())?;
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::HeaderName::from_static(FORWARD_TICKET_HEADER),
        value,
    );
    let config = WebSocketConfig::default()
        .max_message_size(Some(WS_MESSAGE_MAX))
        .max_frame_size(Some(WS_MESSAGE_MAX))
        .max_write_buffer_size(WS_MESSAGE_MAX * 4);
    match timeout(
        CONNECT_TIMEOUT,
        connect_async_with_config(request, Some(config), true),
    )
    .await
    {
        Ok(Ok((websocket, _response))) => Ok(websocket),
        Ok(Err(_)) => Err("the Piping service rejected the forwarding connection".to_string()),
        Err(_) => Err("the Piping service did not answer the forwarding connection".to_string()),
    }
}

fn next_forward_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!(
        "forward-{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

enum StreamCommand {
    Data(Vec<u8>),
    Fin,
    Close,
    Abort,
}

struct StreamEntry {
    inbound: mpsc::Sender<StreamCommand>,
    stream_stop: watch::Sender<bool>,
    local_abort: Arc<AtomicBool>,
    server_finished: bool,
    aborted: bool,
}

impl StreamEntry {
    async fn send(&self, command: StreamCommand) -> Result<(), String> {
        match self.inbound.send(command).await {
            Ok(()) => Ok(()),
            // A local TCP failure can close the queue after dispatch starts.
            Err(_) if self.local_abort.load(Ordering::Relaxed) => Ok(()),
            Err(_) => Err("forwarding stream is closed".to_string()),
        }
    }
}

/// Bounded memory of streams retired locally. Server frames already in flight
/// for one of these ids are discarded instead of failing unrelated streams;
/// an id outside this set and the active map is still an unknown-stream error.
#[derive(Default)]
struct AbortedStreams {
    ids: HashSet<u32>,
    order: VecDeque<u32>,
}

impl AbortedStreams {
    fn contains(&self, stream_id: u32) -> bool {
        self.ids.contains(&stream_id)
    }

    fn remember(&mut self, stream_id: u32) {
        if !self.ids.insert(stream_id) {
            return;
        }
        self.order.push_back(stream_id);
        if self.order.len() > ABORTED_STREAM_RETENTION
            && let Some(oldest) = self.order.pop_front()
        {
            self.ids.remove(&oldest);
        }
    }

    fn forget(&mut self, stream_id: u32) {
        if self.ids.remove(&stream_id) {
            self.order.retain(|saved| *saved != stream_id);
        }
    }
}

struct StopGuard {
    stop: watch::Sender<bool>,
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// Relays one authenticated WebSocket to one loopback listener. Returning an
/// error tears down the listener, the socket and every per-stream task.
async fn run_relay(
    listener: StdTcpListener,
    websocket: ForwardSocket,
    stop: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    on_stream_error: StreamErrorSink,
    joined_streams: Option<Arc<AtomicUsize>>,
) -> Result<(), String> {
    let _guard = StopGuard { stop: stop.clone() };
    let listener = TcpListener::from_std(listener)
        .map_err(|_| "the local listener could not be started".to_string())?;
    let (mut websocket_write, mut websocket_read) = websocket.split();
    let (outbound, mut outbound_rx) = mpsc::channel::<Message>(WS_QUEUE_FRAMES);
    let (writer_failed, mut writer_failed_rx) = mpsc::channel::<()>(1);
    // Keep one sender in the relay so the failure channel cannot appear closed
    // merely because the writer observed a user-requested stop.
    let _writer_failed_guard = writer_failed.clone();
    let (local_failures, mut local_failure_rx) = mpsc::channel::<u32>(MAX_STREAMS);
    let _local_failure_guard = local_failures.clone();

    let mut writer_stop = stop_rx.clone();
    let mut writer = JoinSet::new();
    writer.spawn(async move {
        tokio::select! {
            biased;
            _ = writer_stop.wait_for(|stopped| *stopped) => {}
            _ = async move {
                while let Some(message) = outbound_rx.recv().await {
                    if websocket_write.send(message).await.is_err() {
                        let _ = writer_failed.try_send(());
                        return;
                    }
                }
            } => {}
        }
    });

    let mut streams: HashMap<u32, StreamEntry> = HashMap::new();
    let mut aborted = AbortedStreams::default();
    let mut tasks = JoinSet::new();
    let mut next_stream_id: u32 = 1;
    let mut service_closed = false;
    let transfer = async {
        loop {
            tokio::select! {
                joined = tasks.join_next(), if !tasks.is_empty() => {
                    // Retire completed per-connection tasks promptly; otherwise a
                    // long-lived tunnel would retain every finished connection.
                    if joined.is_some()
                        && let Some(counter) = &joined_streams
                    {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                }
                local_failure = local_failure_rx.recv() => {
                    if let Some(stream_id) = local_failure
                        && let Some(entry) = streams.remove(&stream_id)
                    {
                        let _ = entry.stream_stop.send(true);
                        let close = Frame { stream_id, payload: Payload::Close };
                        let Ok(bytes) = close.encode(Direction::ClientToServer) else {
                            break Err("could not close a forwarding stream".to_string());
                        };
                        if outbound.send(Message::binary(bytes)).await.is_err() {
                            break Err("the forwarding connection is closed".to_string());
                        }
                        aborted.remember(stream_id);
                    }
                }
                accepted = listener.accept() => {
                    let Ok((socket, _peer)) = accepted else {
                        break Err("the local listener failed".to_string());
                    };
                    if streams.len() >= MAX_STREAMS {
                        drop(socket);
                        continue;
                    }
                    let stream_id = allocate_stream_id(&mut next_stream_id, &streams, &aborted);
                    let open = Frame { stream_id, payload: Payload::Open };
                    let Ok(bytes) = open.encode(Direction::ClientToServer) else {
                        break Err("could not open a forwarding stream".to_string());
                    };
                    if outbound.send(Message::binary(bytes)).await.is_err() {
                        break Err("the forwarding connection is closed".to_string());
                    }
                    let (inbound, inbound_rx) = mpsc::channel(STREAM_QUEUE_FRAMES);
                    let (stream_stop, stream_stop_rx) = watch::channel(false);
                    let local_abort = Arc::new(AtomicBool::new(false));
                    streams.insert(
                        stream_id,
                        StreamEntry {
                            inbound: inbound.clone(),
                            stream_stop: stream_stop.clone(),
                            local_abort: local_abort.clone(),
                            server_finished: false,
                            aborted: false,
                        },
                    );
                    spawn_stream_tasks(
                        &mut tasks,
                        socket,
                        stream_id,
                        inbound_rx,
                        outbound.clone(),
                        stop_rx.clone(),
                        stream_stop,
                        stream_stop_rx,
                        local_failures.clone(),
                        local_abort,
                    );
                }
                message = websocket_read.next() => {
                    match message {
                        None | Some(Ok(Message::Close(_))) => {
                            service_closed = true;
                            break Err("the Piping service closed the forwarding connection".to_string());
                        }
                        Some(Err(_)) => {
                            break Err("the forwarding connection failed".to_string());
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            let frame = match Frame::decode(&bytes, Direction::ServerToClient) {
                                Ok(frame) => frame,
                                Err(_) => break Err("invalid forwarding frame".to_string()),
                            };
                            if let Err(message) = dispatch_server_frame(frame, &mut streams, &mut aborted, &on_stream_error).await {
                                break Err(message);
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if outbound.send(Message::Pong(payload)).await.is_err() {
                                break Err("the forwarding connection is closed".to_string());
                            }
                        }
                        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Frame(_))) => {}
                        Some(Ok(Message::Text(_))) => {
                            break Err("unexpected forwarding message".to_string());
                        }
                    }
                }
            }
        }
    };
    // Cancellation covers blocked queue sends inside a selected branch too.
    // Both JoinSets abort their children if this relay itself is force-dropped.
    let mut cancellation = stop_rx.clone();
    let outcome = tokio::select! {
        biased;
        _ = cancellation.wait_for(|stopped| *stopped) => Ok(()),
        _ = writer_failed_rx.recv() => Err("the forwarding connection failed".to_string()),
        outcome = transfer => outcome,
    };

    // The service closes a stream (and then the socket) only after its final
    // DATA/FIN frames. Let already-dispatched close frames reach the local
    // sockets before cancelling the writer, so the client sees buffered data
    // and EOF rather than an empty aborted connection.
    if service_closed || streams.is_empty() {
        let _ = timeout(STREAM_DRAIN_TIMEOUT, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }
    let _ = stop.send(true);
    let _ = timeout(WRITER_STOP_TIMEOUT, writer.join_next()).await;
    writer.shutdown().await;
    tasks.shutdown().await;
    drop(streams);
    outcome
}

fn allocate_stream_id(
    next: &mut u32,
    streams: &HashMap<u32, StreamEntry>,
    aborted: &AbortedStreams,
) -> u32 {
    loop {
        let candidate = *next;
        *next = next.wrapping_add(1);
        if *next == 0 {
            *next = 1;
        }
        if candidate != 0 && !streams.contains_key(&candidate) && !aborted.contains(candidate) {
            return candidate;
        }
    }
}

async fn dispatch_server_frame(
    frame: Frame,
    streams: &mut HashMap<u32, StreamEntry>,
    aborted: &mut AbortedStreams,
    on_stream_error: &StreamErrorSink,
) -> Result<(), String> {
    let stream_id = frame.stream_id;
    if !streams.contains_key(&stream_id) {
        if !aborted.contains(stream_id) {
            return Err("forwarding data arrived for an unknown stream".to_string());
        }
        // A locally aborted stream may still have server frames in flight.
        // Close is its terminal frame; every other frame is discarded.
        if matches!(frame.payload, Payload::Close) {
            aborted.forget(stream_id);
        }
        return Ok(());
    }
    match frame.payload {
        Payload::Data(data) => {
            let entry = streams
                .get_mut(&stream_id)
                .ok_or_else(|| "forwarding data arrived for an unknown stream".to_string())?;
            if entry.aborted || entry.local_abort.load(Ordering::Relaxed) {
                return Ok(());
            }
            if entry.server_finished {
                return Err("forwarding data arrived after the stream ended".to_string());
            }
            entry.send(StreamCommand::Data(data)).await
        }
        Payload::Fin => {
            let entry = streams
                .get_mut(&stream_id)
                .ok_or_else(|| "forwarding data arrived for an unknown stream".to_string())?;
            if entry.aborted || entry.local_abort.load(Ordering::Relaxed) {
                return Ok(());
            }
            if entry.server_finished {
                return Err("duplicate forwarding stream end".to_string());
            }
            entry.server_finished = true;
            entry.send(StreamCommand::Fin).await
        }
        Payload::Close => {
            let entry = streams
                .remove(&stream_id)
                .ok_or_else(|| "forwarding data arrived for an unknown stream".to_string())?;
            if entry.aborted || entry.local_abort.load(Ordering::Relaxed) {
                return Ok(());
            }
            if entry.inbound.send(StreamCommand::Close).await.is_err() {
                let _ = entry.stream_stop.send(true);
            }
            Ok(())
        }
        Payload::Error(message) => {
            let entry = streams
                .get_mut(&stream_id)
                .ok_or_else(|| "forwarding data arrived for an unknown stream".to_string())?;
            if entry.aborted || entry.local_abort.load(Ordering::Relaxed) {
                return Ok(());
            }
            // The service sends one bounded Error followed by Close for a
            // failed stream. Keep the entry until that Close so the pair is
            // valid protocol, not unknown-stream data.
            entry.aborted = true;
            let _ = entry.stream_stop.send(true);
            let _ = entry.inbound.send(StreamCommand::Abort).await;
            on_stream_error(message);
            Ok(())
        }
        Payload::Open => Err("unexpected forwarding frame".to_string()),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the two half-close loops and their cancellation channels are explicit"
)]
fn spawn_stream_tasks(
    tasks: &mut JoinSet<()>,
    socket: TcpStream,
    stream_id: u32,
    inbound: mpsc::Receiver<StreamCommand>,
    outbound: mpsc::Sender<Message>,
    stop: watch::Receiver<bool>,
    stream_stop: watch::Sender<bool>,
    stream_stop_rx: watch::Receiver<bool>,
    local_failures: mpsc::Sender<u32>,
    local_abort: Arc<AtomicBool>,
) {
    let (mut read_half, mut write_half) = socket.into_split();

    let mut read_global_stop = stop.clone();
    let mut read_stream_stop = stream_stop_rx.clone();
    let read_stream_stop_signal = stream_stop.clone();
    let read_local_failures = local_failures.clone();
    let read_local_abort = local_abort.clone();
    tasks.spawn(async move {
        let mut buffer = vec![0u8; MAX_DATA];
        loop {
            tokio::select! {
                changed = read_global_stop.changed() => {
                    if changed.is_err() || *read_global_stop.borrow() {
                        return;
                    }
                }
                changed = read_stream_stop.changed() => {
                    if changed.is_err() || *read_stream_stop.borrow() {
                        return;
                    }
                }
                read = read_half.read(&mut buffer) => {
                    match read {
                        Ok(0) => {
                            let frame = Frame { stream_id, payload: Payload::Fin };
                            if let Ok(bytes) = frame.encode(Direction::ClientToServer) {
                                let _ = outbound.send(Message::binary(bytes)).await;
                            }
                            return;
                        }
                        Ok(size) => {
                            let frame = Frame {
                                stream_id,
                                payload: Payload::Data(buffer[..size].to_vec()),
                            };
                            let Ok(bytes) = frame.encode(Direction::ClientToServer) else {
                                read_local_abort.store(true, Ordering::Relaxed);
                                let _ = read_stream_stop_signal.send(true);
                                return;
                            };
                            if outbound.send(Message::binary(bytes)).await.is_err() {
                                read_local_abort.store(true, Ordering::Relaxed);
                                let _ = read_stream_stop_signal.send(true);
                                return;
                            }
                        }
                        Err(_) => {
                            read_local_abort.store(true, Ordering::Relaxed);
                            let _ = read_local_failures.try_send(stream_id);
                            let _ = read_stream_stop_signal.send(true);
                            return;
                        }
                    }
                }
            }
        }
    });

    let mut write_global_stop = stop;
    let mut write_stream_stop = stream_stop_rx;
    let write_stream_stop_signal = stream_stop;
    let write_local_failures = local_failures;
    let write_local_abort = local_abort;
    let mut inbound = inbound;
    tasks.spawn(async move {
        loop {
            tokio::select! {
                changed = write_global_stop.changed() => {
                    if changed.is_err() || *write_global_stop.borrow() {
                        return;
                    }
                }
                changed = write_stream_stop.changed() => {
                    if changed.is_err() || *write_stream_stop.borrow() {
                        return;
                    }
                }
                command = inbound.recv() => {
                    match command {
                        None => return,
                        Some(StreamCommand::Data(data)) => {
                            if write_half.write_all(&data).await.is_err() {
                                write_local_abort.store(true, Ordering::Relaxed);
                                let _ = write_local_failures.try_send(stream_id);
                                let _ = write_stream_stop_signal.send(true);
                                return;
                            }
                        }
                        Some(StreamCommand::Fin) => {
                            let _ = write_half.shutdown().await;
                        }
                        Some(StreamCommand::Close) => {
                            let _ = write_half.shutdown().await;
                            let _ = write_stream_stop_signal.send(true);
                            return;
                        }
                        Some(StreamCommand::Abort) => {
                            let _ = write_stream_stop_signal.send(true);
                            return;
                        }
                    }
                }
            }
        }
    });
}

fn safe_error(message: &str) -> String {
    message
        .chars()
        .filter(|character| !character.is_control())
        .take(MAX_ERROR)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> Url {
        Url::parse("https://piping.example.com").unwrap()
    }

    fn http_service() -> Url {
        Url::parse("http://piping.example.com:9080").unwrap()
    }

    #[test]
    fn forwarding_url_must_stay_on_the_service_route() {
        let valid = "wss://piping.example.com/api/v1/ws/ssh/session-1/forward";
        assert!(validate_websocket_url(&service(), valid, "session-1").is_ok());
        assert!(
            validate_websocket_url(
                &service(),
                "wss://piping.example.com:443/api/v1/ws/ssh/session-1/forward",
                "session-1"
            )
            .is_ok()
        );

        for rejected in [
            "ws://piping.example.com/api/v1/ws/ssh/session-1/forward",
            "wss://piping.example.com:444/api/v1/ws/ssh/session-1/forward",
            "wss://evil.example/api/v1/ws/ssh/session-1/forward",
            "wss://user:secret@piping.example.com/api/v1/ws/ssh/session-1/forward",
            "wss://piping.example.com/api/v1/ws/ssh/session-1/forward?token=x",
            "wss://piping.example.com/api/v1/ws/ssh/session-1/forward#fragment",
            "wss://piping.example.com/api/v1/ws/ssh/session-2/forward",
            "wss://piping.example.com/api/v1/ws/ssh/session-1/forward/",
            "wss://piping.example.com/api/v1/ws/ssh/session%2D1/forward",
            "https://piping.example.com/api/v1/ws/ssh/session-1/forward",
            "HTTP://piping.example.com/api/v1/ws/ssh/session-1/forward",
        ] {
            assert!(
                validate_websocket_url(&service(), rejected, "session-1").is_err(),
                "{rejected}"
            );
        }

        assert!(
            validate_websocket_url(
                &http_service(),
                "ws://piping.example.com:9080/api/v1/ws/ssh/session-1/forward",
                "session-1"
            )
            .is_ok()
        );
        assert!(
            validate_websocket_url(
                &http_service(),
                "wss://piping.example.com:9080/api/v1/ws/ssh/session-1/forward",
                "session-1"
            )
            .is_err()
        );
    }

    #[test]
    fn tickets_and_identifiers_reject_unsafe_shapes() {
        for token in [
            "",
            "-option",
            "--flag=value",
            "with space",
            "with\ncontrol",
            "with\u{7f}control",
            "with\tcontrol",
            &"a".repeat(TOKEN_MAX_LEN + 1),
        ] {
            assert!(validate_ticket(token).is_err(), "{token:?}");
        }
        let long_opaque_ticket = format!("-{}", "A".repeat(200));
        for token in [
            "eyJhbGciOiJIUzI1NiJ9.payload.signature",
            "A_b-c.d~e+f/g=",
            long_opaque_ticket.as_str(),
        ] {
            assert!(validate_ticket(token).is_ok(), "{token:?}");
        }

        for id in [
            "",
            "-option",
            "with space",
            "with/slash",
            "with.dot",
            &"a".repeat(SESSION_ID_MAX_LEN + 1),
        ] {
            assert!(!valid_identifier(id, SESSION_ID_MAX_LEN), "{id:?}");
        }
        assert!(valid_identifier(
            "6d4a1a5e-5f8f-4b1e-9d05-0d6f3a0a4e11",
            128
        ));
    }

    #[test]
    fn remote_target_uses_the_shared_validation() {
        let invalid = validate_forward_request(
            &service(),
            "wss://piping.example.com/api/v1/ws/ssh/session-1/forward",
            "ticket-1",
            "session-1",
            None,
            "user@host",
            22,
        );
        assert!(invalid.is_err());
        let invalid_port = validate_forward_request(
            &service(),
            "wss://piping.example.com/api/v1/ws/ssh/session-1/forward",
            "ticket-1",
            "session-1",
            None,
            "db.internal",
            0,
        );
        assert!(invalid_port.is_err());
        let valid = validate_forward_request(
            &service(),
            "wss://piping.example.com/api/v1/ws/ssh/session-1/forward",
            "ticket-1",
            "session-1",
            Some(15432),
            "db.internal",
            5432,
        )
        .unwrap();
        assert_eq!(valid.target.host, "db.internal");
        assert_eq!(valid.target.port, 5432);
        assert_eq!(valid.local_port, Some(15432));
    }

    #[test]
    fn local_listener_is_loopback_only_with_selected_or_ephemeral_ports() {
        let ephemeral = bind_local(None).unwrap();
        let ephemeral_addr = ephemeral.local_addr().unwrap();
        assert_eq!(ephemeral_addr.ip(), Ipv4Addr::LOCALHOST);
        assert_ne!(ephemeral_addr.port(), 0);

        let reserved = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let selected_port = reserved.local_addr().unwrap().port();
        drop(reserved);
        let selected = bind_local(Some(selected_port)).unwrap();
        assert_eq!(selected.local_addr().unwrap().port(), selected_port);

        let occupied_port = selected.local_addr().unwrap().port();
        assert!(bind_local(Some(occupied_port)).is_err());
        let automatic = bind_local(Some(0)).unwrap();
        assert_ne!(automatic.local_addr().unwrap().port(), 0);
    }

    #[test]
    fn forwards_are_scoped_to_the_owning_window_and_its_generation() {
        let manager = PortForwardManager::default();
        let generation = manager.register_window("main");
        manager.register_window("detached-1");
        let (stop, stop_rx) = watch::channel(false);
        manager
            .insert(
                "forward-1",
                "main",
                generation,
                description("forward-1", "session-1", 15432),
                stop,
            )
            .unwrap();

        assert_eq!(manager.list("main").len(), 1);
        assert!(manager.list("detached-1").is_empty());
        assert!(manager.close_for("detached-1", "forward-1").is_err());
        assert!(manager.close_for("main", "unknown").is_err());

        let (stop, task) = manager.close_for("main", "forward-1").unwrap();
        assert!(task.is_none());
        let _ = stop.send(true);
        assert!(*stop_rx.borrow());
        let listed = manager.list("main");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].status, ForwardStatus::Stopped);

        let replacement = manager.register_window("main");
        assert_ne!(generation, replacement);
        assert!(manager.list("main").is_empty());
    }

    #[test]
    fn four_active_forwards_are_the_window_limit() {
        let manager = PortForwardManager::default();
        let generation = manager.register_window("main");
        for index in 1..=MAX_TUNNELS_PER_SESSION {
            let id = format!("forward-{index}");
            let (stop, _) = watch::channel(false);
            manager
                .insert(
                    &id,
                    "main",
                    generation,
                    description(&id, "session-1", 15_000 + index as u16),
                    stop,
                )
                .unwrap();
        }
        assert!(
            manager
                .ensure_capacity("main", generation)
                .unwrap_err()
                .contains("4")
        );
        let (_stop, _) = manager.close_for("main", "forward-1").unwrap();
        assert!(manager.ensure_capacity("main", generation).is_ok());
    }

    #[test]
    fn window_teardown_rejects_an_inflight_forward_even_if_the_label_is_reused() {
        for reopen in [false, true] {
            let manager = PortForwardManager::default();
            let stale_generation = manager.register_window("main");
            manager.stop_window("main");
            assert_eq!(manager.generation("main"), None);
            let replacement = reopen.then(|| manager.register_window("main"));
            let (stop, _) = watch::channel(false);
            assert!(
                manager
                    .insert(
                        "late-forward",
                        "main",
                        stale_generation,
                        description("late-forward", "session-1", 15432),
                        stop,
                    )
                    .is_err()
            );
            assert!(manager.list("main").is_empty());
            assert!(manager.ensure_capacity("main", stale_generation).is_err());
            if let Some(generation) = replacement {
                let (stop, _) = watch::channel(false);
                manager
                    .insert(
                        "current-forward",
                        "main",
                        generation,
                        description("current-forward", "session-1", 15432),
                        stop,
                    )
                    .unwrap();
                assert_eq!(manager.list("main").len(), 1);
            }
        }
    }

    #[tokio::test]
    async fn a_stream_error_followed_by_close_is_not_unknown_stream_data() {
        let (inbound, mut inbound_rx) = mpsc::channel(STREAM_QUEUE_FRAMES);
        let (stream_stop, stream_stop_rx) = watch::channel(false);
        let mut streams = HashMap::from([(
            7,
            StreamEntry {
                inbound,
                stream_stop,
                local_abort: Arc::new(AtomicBool::new(false)),
                server_finished: false,
                aborted: false,
            },
        )]);
        let mut aborted = AbortedStreams::default();
        let errors: StreamErrorSink = Arc::new(|_| {});

        let failed = dispatch_server_frame(
            Frame {
                stream_id: 7,
                payload: Payload::Error("target refused".to_string()),
            },
            &mut streams,
            &mut aborted,
            &errors,
        )
        .await;
        assert!(failed.is_ok());
        assert!(matches!(
            inbound_rx.recv().await,
            Some(StreamCommand::Abort)
        ));
        assert!(*stream_stop_rx.borrow());
        assert!(streams.contains_key(&7));

        let closed = dispatch_server_frame(
            Frame {
                stream_id: 7,
                payload: Payload::Close,
            },
            &mut streams,
            &mut aborted,
            &errors,
        )
        .await;
        assert!(closed.is_ok());
        assert!(streams.is_empty());
        assert!(inbound_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn frames_after_fin_are_invalid_unless_locally_aborted() {
        for payload in [Payload::Data(vec![1]), Payload::Fin] {
            let (inbound, _inbound_rx) = mpsc::channel(1);
            let (stream_stop, _stop_rx) = watch::channel(false);
            let local_abort = Arc::new(AtomicBool::new(false));
            let mut streams = HashMap::from([(
                7,
                StreamEntry {
                    inbound,
                    stream_stop,
                    local_abort: local_abort.clone(),
                    server_finished: true,
                    aborted: false,
                },
            )]);
            let mut aborted = AbortedStreams::default();
            let errors: StreamErrorSink = Arc::new(|_| {});
            let frame = Frame {
                stream_id: 7,
                payload,
            };
            assert!(
                dispatch_server_frame(frame.clone(), &mut streams, &mut aborted, &errors)
                    .await
                    .is_err()
            );
            local_abort.store(true, Ordering::Relaxed);
            assert!(
                dispatch_server_frame(frame, &mut streams, &mut aborted, &errors)
                    .await
                    .is_ok()
            );
        }
    }

    #[tokio::test]
    async fn local_abort_during_backpressured_dispatch_keeps_the_relay_usable() {
        let (inbound, inbound_rx) = mpsc::channel(1);
        inbound.send(StreamCommand::Data(vec![1])).await.unwrap();
        let (stream_stop, _stop_rx) = watch::channel(false);
        let local_abort = Arc::new(AtomicBool::new(false));
        let mut streams = HashMap::from([(
            7,
            StreamEntry {
                inbound,
                stream_stop,
                local_abort: local_abort.clone(),
                server_finished: false,
                aborted: false,
            },
        )]);
        let mut aborted = AbortedStreams::default();
        let errors: StreamErrorSink = Arc::new(|_| {});
        let mut delivery = Box::pin(dispatch_server_frame(
            Frame {
                stream_id: 7,
                payload: Payload::Data(vec![2]),
            },
            &mut streams,
            &mut aborted,
            &errors,
        ));
        assert!(
            timeout(Duration::from_millis(50), &mut delivery)
                .await
                .is_err()
        );
        local_abort.store(true, Ordering::Relaxed);
        drop(inbound_rx);
        assert!(
            timeout(Duration::from_secs(1), delivery)
                .await
                .unwrap()
                .is_ok()
        );
    }

    #[tokio::test]
    async fn stop_cancels_bidirectional_backpressure_and_closes_the_websocket() {
        let listener = bind_local(None).unwrap();
        let local_addr = listener.local_addr().unwrap();
        let server_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let server_addr = server_listener.local_addr().unwrap();
        let (opened, ready) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = server_listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let Message::Binary(bytes) = websocket.next().await.unwrap().unwrap() else {
                panic!("expected stream OPEN");
            };
            let open = Frame::decode(&bytes, Direction::ClientToServer).unwrap();
            assert_eq!(open.payload, Payload::Open);
            let (mut output, mut input) = websocket.split();
            let sending = tokio::spawn(async move {
                let bytes = Frame {
                    stream_id: open.stream_id,
                    payload: Payload::Data(vec![1; MAX_DATA]),
                }
                .encode(Direction::ServerToClient)
                .unwrap();
                for _ in 0..2048 {
                    if output.send(Message::binary(bytes.clone())).await.is_err() {
                        break;
                    }
                }
            });
            opened.send(()).unwrap();
            let _ = released.await;
            sending.abort();
            let _ = sending.await;
            while let Some(message) = input.next().await {
                if matches!(message, Err(_) | Ok(Message::Close(_))) {
                    return;
                }
            }
        });
        let websocket = connect_websocket(
            &Url::parse(&format!(
                "ws://{server_addr}/api/v1/ws/ssh/backpressure/forward"
            ))
            .unwrap(),
            "forwarding-test-ticket",
        )
        .await
        .unwrap();
        let (stop, stop_rx) = watch::channel(false);
        let relay = tokio::spawn(run_relay(
            listener,
            websocket,
            stop.clone(),
            stop_rx,
            Arc::new(|_| {}),
            None,
        ));
        let mut client = TcpStream::connect(local_addr).await.unwrap();
        let mut writing = tokio::spawn(async move {
            let bytes = vec![0; MAX_DATA];
            for _ in 0..2048 {
                client.write_all(&bytes).await?;
            }
            Ok::<_, std::io::Error>(())
        });
        timeout(Duration::from_secs(5), ready)
            .await
            .unwrap()
            .unwrap();
        assert!(
            timeout(Duration::from_millis(200), &mut writing)
                .await
                .is_err(),
            "the fixture must apply backpressure before stop"
        );
        stop.send(true).unwrap();
        timeout(Duration::from_secs(5), relay)
            .await
            .expect("stop must cancel a blocked stream dispatch")
            .unwrap()
            .unwrap();
        assert!(TcpStream::connect(local_addr).await.is_err());
        release.send(()).unwrap();
        timeout(Duration::from_secs(5), server)
            .await
            .expect("stop must close the forwarding WebSocket")
            .unwrap();
        writing.abort();
        let _ = writing.await;
    }

    #[tokio::test]
    async fn repeated_local_connections_are_joined_and_the_listener_stays_usable() {
        let listener = bind_local(None).unwrap();
        let local_addr = listener.local_addr().unwrap();
        let websocket_server = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let websocket_addr = websocket_server.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = websocket_server.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            loop {
                let Some(message) = websocket.next().await else {
                    break;
                };
                let Ok(Message::Binary(bytes)) = message else {
                    break;
                };
                let Ok(frame) = Frame::decode(&bytes, Direction::ClientToServer) else {
                    break;
                };
                match frame.payload {
                    Payload::Data(data) => {
                        let reply = Frame {
                            stream_id: frame.stream_id,
                            payload: Payload::Data(data),
                        };
                        websocket
                            .send(Message::binary(
                                reply.encode(Direction::ServerToClient).unwrap(),
                            ))
                            .await
                            .unwrap();
                    }
                    Payload::Fin => {
                        for payload in [Payload::Fin, Payload::Close] {
                            let frame = Frame {
                                stream_id: frame.stream_id,
                                payload,
                            };
                            websocket
                                .send(Message::binary(
                                    frame.encode(Direction::ServerToClient).unwrap(),
                                ))
                                .await
                                .unwrap();
                        }
                    }
                    Payload::Close | Payload::Error(_) => break,
                    Payload::Open => {}
                }
            }
        });

        let websocket_url = format!(
            "ws://127.0.0.1:{}/api/v1/ws/ssh/session-1/forward",
            websocket_addr.port()
        );
        let (websocket, _) = tokio_tungstenite::connect_async(websocket_url)
            .await
            .unwrap();
        let (stop, stop_rx) = watch::channel(false);
        let joined = Arc::new(AtomicUsize::new(0));
        let relay = tokio::spawn(run_relay(
            listener,
            websocket,
            stop.clone(),
            stop_rx,
            Arc::new(|_| {}),
            Some(joined.clone()),
        ));

        for connection in 1..=5usize {
            let mut client = TcpStream::connect(local_addr).await.unwrap();
            client.write_all(b"ping").await.unwrap();
            client.shutdown().await.unwrap();
            let mut received = Vec::new();
            timeout(Duration::from_secs(5), client.read_to_end(&mut received))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(received, b"ping");

            let expected_joined = connection * 2;
            timeout(Duration::from_secs(5), async {
                while joined.load(Ordering::Relaxed) < expected_joined {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("completed stream tasks were not joined");
        }

        let _ = stop.send(true);
        let outcome = timeout(Duration::from_secs(5), relay)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.is_ok());
        assert!(TcpStream::connect(local_addr).await.is_err());
        let _ = server.await;
    }

    #[tokio::test]
    async fn local_resets_close_the_proxy_stream_and_release_their_slots() {
        let listener = bind_local(None).unwrap();
        let local_addr = listener.local_addr().unwrap();
        let websocket_server = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let websocket_addr = websocket_server.local_addr().unwrap();
        let (closed_streams, mut closed_stream_rx) = mpsc::channel::<u32>(MAX_STREAMS);
        let server = tokio::spawn(async move {
            let (stream, _) = websocket_server.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            loop {
                let Some(message) = websocket.next().await else {
                    break;
                };
                let Ok(Message::Binary(bytes)) = message else {
                    break;
                };
                let Ok(frame) = Frame::decode(&bytes, Direction::ClientToServer) else {
                    break;
                };
                match frame.payload {
                    Payload::Data(data) => {
                        let reply = Frame {
                            stream_id: frame.stream_id,
                            payload: Payload::Data(data),
                        };
                        websocket
                            .send(Message::binary(
                                reply.encode(Direction::ServerToClient).unwrap(),
                            ))
                            .await
                            .unwrap();
                    }
                    Payload::Fin => {
                        for payload in [Payload::Fin, Payload::Close] {
                            let frame = Frame {
                                stream_id: frame.stream_id,
                                payload,
                            };
                            websocket
                                .send(Message::binary(
                                    frame.encode(Direction::ServerToClient).unwrap(),
                                ))
                                .await
                                .unwrap();
                        }
                    }
                    Payload::Close => {
                        closed_streams.send(frame.stream_id).await.unwrap();
                        let terminal = Frame {
                            stream_id: frame.stream_id,
                            payload: Payload::Close,
                        };
                        websocket
                            .send(Message::binary(
                                terminal.encode(Direction::ServerToClient).unwrap(),
                            ))
                            .await
                            .unwrap();
                    }
                    Payload::Error(_) => {}
                    Payload::Open => {}
                }
            }
        });

        let websocket_url = format!(
            "ws://127.0.0.1:{}/api/v1/ws/ssh/session-1/forward",
            websocket_addr.port()
        );
        let (websocket, _) = tokio_tungstenite::connect_async(websocket_url)
            .await
            .unwrap();
        let (stop, stop_rx) = watch::channel(false);
        let joined = Arc::new(AtomicUsize::new(0));
        let relay = tokio::spawn(run_relay(
            listener,
            websocket,
            stop.clone(),
            stop_rx,
            Arc::new(|_| {}),
            Some(joined.clone()),
        ));

        for reset in 1..=MAX_STREAMS {
            let client = TcpStream::connect(local_addr).await.unwrap();
            client.set_zero_linger().unwrap();
            drop(client);

            timeout(Duration::from_secs(5), closed_stream_rx.recv())
                .await
                .expect("a local reset did not send a client Close")
                .expect("the forwarding server closed unexpectedly");

            let expected_joined = reset * 2;
            timeout(Duration::from_secs(5), async {
                while joined.load(Ordering::Relaxed) < expected_joined {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("a failed local stream left a half alive");
        }

        // The failed streams must not consume the sixteen-stream cap.
        let mut client = TcpStream::connect(local_addr).await.unwrap();
        client.write_all(b"ok").await.unwrap();
        client.shutdown().await.unwrap();
        let mut received = Vec::new();
        timeout(Duration::from_secs(5), client.read_to_end(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, b"ok");

        let _ = stop.send(true);
        let outcome = timeout(Duration::from_secs(5), relay)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.is_ok());
        assert!(TcpStream::connect(local_addr).await.is_err());
        let _ = server.await;
    }

    #[tokio::test]
    #[expect(
        clippy::result_large_err,
        reason = "tungstenite's handshake callback requires a full HTTP error response"
    )]
    async fn forwarding_ticket_travels_in_the_dedicated_header() {
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

        let websocket_server = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let websocket_addr = websocket_server.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(None));
        let capture = captured.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = websocket_server.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_hdr_async(
                stream,
                move |request: &Request, response: Response| {
                    let header = request
                        .headers()
                        .get(FORWARD_TICKET_HEADER)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);
                    let query = request.uri().query().map(str::to_string);
                    let uri = request.uri().to_string();
                    *capture.lock().unwrap() = Some((header, query, uri));
                    Ok(response)
                },
            )
            .await
            .unwrap();
            let _ = websocket.close(None).await;
        });

        let url = Url::parse(&format!(
            "ws://127.0.0.1:{}/api/v1/ws/ssh/session-1/forward",
            websocket_addr.port()
        ))
        .unwrap();
        let token = "synthetic-forwarding-ticket";
        let websocket = connect_websocket(&url, token).await.unwrap();

        let (header, query, uri) = captured
            .lock()
            .unwrap()
            .take()
            .expect("the forwarding handshake was not observed");
        assert!(
            header.as_deref() == Some(token),
            "forwarding ticket header mismatch"
        );
        assert!(query.is_none(), "the forwarding URL must not carry a query");
        assert!(
            !uri.contains(token),
            "the forwarding URL must not carry the ticket"
        );
        drop(websocket);
        let _ = server.await;
    }

    #[test]
    fn description_serializes_the_agreed_camel_case_contract() {
        let json = serde_json::to_value(description("forward-1", "session-1", 15432)).unwrap();
        assert_eq!(json["id"], "forward-1");
        assert_eq!(json["sessionId"], "session-1");
        assert_eq!(json["localHost"], "127.0.0.1");
        assert_eq!(json["localPort"], 15432);
        assert_eq!(json["remoteHost"], "db.internal");
        assert_eq!(json["remotePort"], 5432);
        assert_eq!(json["status"], "active");
        assert!(json.get("token").is_none());
    }

    fn description(id: &str, session: &str, local_port: u16) -> PortForwardDescription {
        PortForwardDescription {
            id: id.to_string(),
            session_id: session.to_string(),
            local_host: LOCAL_HOST.to_string(),
            local_port,
            remote_host: "db.internal".to_string(),
            remote_port: 5432,
            status: ForwardStatus::Active,
            error: None,
        }
    }

    #[tokio::test]
    async fn relay_carries_duplex_bytes_through_half_close_and_closes_the_listener() {
        let listener = bind_local(None).unwrap();
        let local_addr = listener.local_addr().unwrap();
        let websocket_server = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let websocket_addr = websocket_server.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = websocket_server.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let open = next_frame(&mut websocket, Direction::ClientToServer).await;
            assert_eq!(open.payload, Payload::Open);
            let data = next_frame(&mut websocket, Direction::ClientToServer).await;
            assert_eq!(data.payload, Payload::Data(b"ping".to_vec()));
            let fin = next_frame(&mut websocket, Direction::ClientToServer).await;
            assert_eq!(fin.payload, Payload::Fin);
            websocket
                .send(Message::binary(
                    Frame {
                        stream_id: open.stream_id,
                        payload: Payload::Data(b"pong".to_vec()),
                    }
                    .encode(Direction::ServerToClient)
                    .unwrap(),
                ))
                .await
                .unwrap();
            websocket
                .send(Message::binary(
                    Frame {
                        stream_id: open.stream_id,
                        payload: Payload::Fin,
                    }
                    .encode(Direction::ServerToClient)
                    .unwrap(),
                ))
                .await
                .unwrap();
            websocket
                .send(Message::binary(
                    Frame {
                        stream_id: open.stream_id,
                        payload: Payload::Close,
                    }
                    .encode(Direction::ServerToClient)
                    .unwrap(),
                ))
                .await
                .unwrap();
            websocket.close(None).await.unwrap();
        });

        let websocket_url = format!(
            "ws://127.0.0.1:{}/api/v1/ws/ssh/session-1/forward",
            websocket_addr.port()
        );
        let (websocket, _) = tokio_tungstenite::connect_async(websocket_url)
            .await
            .unwrap();
        let (stop, stop_rx) = watch::channel(false);
        let relay = tokio::spawn(run_relay(
            listener,
            websocket,
            stop,
            stop_rx,
            Arc::new(|_| {}),
            None,
        ));

        let mut client = TcpStream::connect(local_addr).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        client.shutdown().await.unwrap();
        let mut received = Vec::new();
        timeout(Duration::from_secs(5), client.read_to_end(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(received, b"pong");

        let outcome = timeout(Duration::from_secs(5), relay)
            .await
            .unwrap()
            .unwrap();
        assert!(outcome.is_err());
        assert!(TcpStream::connect(local_addr).await.is_err());
        timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn unknown_stream_data_fails_the_whole_relay_closed() {
        let listener = bind_local(None).unwrap();
        let local_addr = listener.local_addr().unwrap();
        let websocket_server = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let websocket_addr = websocket_server.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = websocket_server.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            websocket
                .send(Message::binary(
                    Frame {
                        stream_id: 99,
                        payload: Payload::Data(b"stray".to_vec()),
                    }
                    .encode(Direction::ServerToClient)
                    .unwrap(),
                ))
                .await
                .unwrap();
            let _ = websocket.next().await;
        });

        let websocket_url = format!(
            "ws://127.0.0.1:{}/api/v1/ws/ssh/session-1/forward",
            websocket_addr.port()
        );
        let (websocket, _) = tokio_tungstenite::connect_async(websocket_url)
            .await
            .unwrap();
        let (stop, stop_rx) = watch::channel(false);
        let outcome = timeout(
            Duration::from_secs(5),
            run_relay(listener, websocket, stop, stop_rx, Arc::new(|_| {}), None),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            Err("forwarding data arrived for an unknown stream".to_string())
        );
        assert!(TcpStream::connect(local_addr).await.is_err());
        let _ = server.await;
    }

    /// Native acceptance against a real forwarding backend. The backend
    /// acceptance supplies a short-lived scoped ticket and a remote TCP echo
    /// target; this test starts the production listener and relay without a
    /// Tauri window. Required environment is a failure, never a skip.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires PIPING_FORWARD_TEST_* and a live Piping SSH forwarding backend"]
    async fn native_backend_tcp_forward() {
        let raw_url = required_env("PIPING_FORWARD_TEST_WS_URL");
        let token = required_env("PIPING_FORWARD_TEST_TOKEN");
        let session_id = required_env("PIPING_FORWARD_TEST_SESSION_ID");
        let mut service = Url::parse(&raw_url).expect("PIPING_FORWARD_TEST_WS_URL is not a URL");
        let service_scheme = match service.scheme() {
            "ws" => "http",
            "wss" => "https",
            _ => panic!("PIPING_FORWARD_TEST_WS_URL must use ws or wss"),
        };
        service
            .set_scheme(service_scheme)
            .expect("PIPING_FORWARD_TEST_WS_URL cannot be mapped to a service origin");

        let target = validate_forward_request(
            &service,
            &raw_url,
            &token,
            &session_id,
            None,
            "127.0.0.1",
            18080,
        )
        .expect("the native forwarding ticket does not match the desktop contract");
        let listener = bind_local(None).expect("could not bind a loopback listener");
        let local_addr = listener
            .local_addr()
            .expect("listener address is unavailable");
        assert_eq!(local_addr.ip(), Ipv4Addr::LOCALHOST);

        let websocket = connect_websocket(&target.websocket_url, &token)
            .await
            .expect("the live forwarding socket rejected the ticket");
        let (stop, stop_rx) = watch::channel(false);
        let stopped = stop.subscribe();
        let relay = tokio::spawn(run_relay(
            listener,
            websocket,
            stop.clone(),
            stop_rx,
            Arc::new(|_| {}),
            None,
        ));

        let clients: Vec<_> = (0..3)
            .map(|seed: u64| {
                let bytes = native_payload(seed, 96 * 1024 + seed as usize * 4096);
                tokio::spawn(exchange_echo(local_addr, bytes))
            })
            .collect();
        for client in futures_util::future::join_all(clients).await {
            client
                .expect("a local forwarding client panicked")
                .expect("a local forwarding client failed");
        }

        let _ = stop.send(true);
        let outcome = timeout(Duration::from_secs(30), relay)
            .await
            .expect("the relay did not stop")
            .expect("the relay task panicked");
        assert!(outcome.is_ok(), "the relay failed: {outcome:?}");
        assert!(*stopped.borrow());
        assert!(TcpStream::connect(local_addr).await.is_err());
    }

    fn required_env(name: &str) -> String {
        match std::env::var(name) {
            Ok(value) if !value.is_empty() => value,
            _ => panic!("{name} must be set for the native forwarding acceptance"),
        }
    }

    fn native_payload(seed: u64, length: usize) -> Vec<u8> {
        let mut state = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (0..length)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (state >> 33) as u8
            })
            .collect()
    }

    async fn exchange_echo(addr: SocketAddr, expected: Vec<u8>) -> Result<(), String> {
        let stream = timeout(Duration::from_secs(30), TcpStream::connect(addr))
            .await
            .map_err(|_| "local connect timed out".to_string())?
            .map_err(|error| error.to_string())?;
        let (mut read_half, mut write_half) = stream.into_split();
        let reader = tokio::spawn(async move {
            let mut received = Vec::new();
            timeout(
                Duration::from_secs(60),
                read_half.read_to_end(&mut received),
            )
            .await
            .map_err(|_| "local read timed out".to_string())?
            .map_err(|error| error.to_string())?;
            Ok::<Vec<u8>, String>(received)
        });
        for chunk in expected.chunks(16 * 1024) {
            write_half
                .write_all(chunk)
                .await
                .map_err(|error| error.to_string())?;
        }
        write_half
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        let received = reader.await.map_err(|error| error.to_string())??;
        if received != expected {
            return Err(format!(
                "echo mismatch: sent {} bytes and received {} bytes",
                expected.len(),
                received.len()
            ));
        }
        Ok(())
    }

    async fn next_frame<S>(websocket: &mut WebSocketStream<S>, direction: Direction) -> Frame
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let message = timeout(Duration::from_secs(5), websocket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match message {
            Message::Binary(bytes) => Frame::decode(&bytes, direction).unwrap(),
            other => panic!("unexpected websocket message: {other:?}"),
        }
    }
}
