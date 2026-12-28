use futures::{Stream, StreamExt, stream::SelectAll};
#[cfg(unix)]
use std::path::PathBuf;
use std::{
    io::{self, ErrorKind},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncBufRead, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf},
    sync::mpsc::{self, error::TrySendError},
    task::JoinHandle,
};

#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

#[cfg(windows)]
use crate::windows_pipe::{self, NamedPipeListener};
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeServer;

use crate::{FrontendEvent, FrontendRequest, IpcError, IpcListenerCreationError};

const CLIENT_CHANNEL_CAPACITY: usize = 64;
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_LINE_BYTES: usize = 64 * 1024;

#[cfg(unix)]
type ClientStream = UnixStream;
#[cfg(windows)]
type ClientStream = NamedPipeServer;

enum ClientStreamEvent {
    Request(FrontendRequest),
    Error { client_id: u64, error: IpcError },
    Eof { client_id: u64 },
}

fn oversized_line_error() -> IpcError {
    IpcError::Io(io::Error::new(
        ErrorKind::InvalidData,
        format!("ipc line exceeded maximum length of {MAX_LINE_BYTES} bytes"),
    ))
}

struct BoundedClientStream<R> {
    client_id: u64,
    reader: Option<BufReader<R>>,
    buf: Vec<u8>,
    pending_eof: bool,
}

impl<R: AsyncRead> BoundedClientStream<R> {
    fn new(client_id: u64, reader: R) -> Self {
        Self {
            client_id,
            reader: Some(BufReader::new(reader)),
            buf: Vec::new(),
            pending_eof: false,
        }
    }
}

impl<R: AsyncRead + Unpin> Stream for BoundedClientStream<R> {
    type Item = ClientStreamEvent;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            let Some(reader) = this.reader.as_mut() else {
                if this.pending_eof {
                    this.pending_eof = false;
                    return Poll::Ready(Some(ClientStreamEvent::Eof {
                        client_id: this.client_id,
                    }));
                }
                return Poll::Ready(None);
            };

            let available = match Pin::new(&mut *reader).poll_fill_buf(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(buf)) => buf,
                Poll::Ready(Err(e)) => {
                    this.reader = None;
                    this.buf.clear();
                    return Poll::Ready(Some(ClientStreamEvent::Error {
                        client_id: this.client_id,
                        error: e.into(),
                    }));
                }
            };

            if available.is_empty() {
                this.reader = None;
                if this.buf.is_empty() {
                    return Poll::Ready(Some(ClientStreamEvent::Eof {
                        client_id: this.client_id,
                    }));
                }
                if this.buf.last() == Some(&b'\r') {
                    this.buf.pop();
                }
                let line = std::mem::take(&mut this.buf);
                return match serde_json::from_slice::<FrontendRequest>(&line) {
                    Ok(req) => {
                        this.pending_eof = true;
                        Poll::Ready(Some(ClientStreamEvent::Request(req)))
                    }
                    Err(e) => Poll::Ready(Some(ClientStreamEvent::Error {
                        client_id: this.client_id,
                        error: e.into(),
                    })),
                };
            }

            if let Some(newline_pos) = available.iter().position(|&b| b == b'\n') {
                if this.buf.len() + newline_pos > MAX_LINE_BYTES {
                    this.reader = None;
                    this.buf.clear();
                    return Poll::Ready(Some(ClientStreamEvent::Error {
                        client_id: this.client_id,
                        error: oversized_line_error(),
                    }));
                }
                this.buf.extend_from_slice(&available[..newline_pos]);
                Pin::new(&mut *reader).consume(newline_pos + 1);
                if this.buf.last() == Some(&b'\r') {
                    this.buf.pop();
                }
                let line = std::mem::take(&mut this.buf);
                return match serde_json::from_slice::<FrontendRequest>(&line) {
                    Ok(req) => Poll::Ready(Some(ClientStreamEvent::Request(req))),
                    Err(e) => {
                        this.reader = None;
                        this.buf.clear();
                        Poll::Ready(Some(ClientStreamEvent::Error {
                            client_id: this.client_id,
                            error: e.into(),
                        }))
                    }
                };
            }

            let available_len = available.len();
            if this.buf.len() + available_len > MAX_LINE_BYTES {
                this.reader = None;
                this.buf.clear();
                return Poll::Ready(Some(ClientStreamEvent::Error {
                    client_id: this.client_id,
                    error: oversized_line_error(),
                }));
            }
            this.buf.extend_from_slice(available);
            Pin::new(&mut *reader).consume(available_len);
        }
    }
}

struct ClientSender {
    id: u64,
    tx: mpsc::Sender<Arc<str>>,
    writer_task: JoinHandle<()>,
}

pub struct AsyncFrontendListener {
    #[cfg(windows)]
    listener: NamedPipeListener,
    #[cfg(unix)]
    listener: UnixListener,
    #[cfg(unix)]
    socket_path: PathBuf,
    line_streams: SelectAll<BoundedClientStream<ReadHalf<ClientStream>>>,
    client_senders: Vec<ClientSender>,
    next_client_id: u64,
    write_timeout: Duration,
}

fn spawn_client_writer<W>(
    mut tx: W,
    mut rx: mpsc::Receiver<Arc<str>>,
    write_timeout: Duration,
) -> JoinHandle<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        while let Some(frame) = rx.recv().await {
            match tokio::time::timeout(write_timeout, tx.write_all(frame.as_bytes())).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    log::debug!("frontend ipc write failed: {e}");
                    break;
                }
                Err(_) => {
                    log::warn!(
                        "frontend ipc write timed out after {write_timeout:?}; disconnecting slow client"
                    );
                    break;
                }
            }
        }
        let _ = tx.shutdown().await;
    })
}

impl AsyncFrontendListener {
    pub async fn new() -> Result<Self, IpcListenerCreationError> {
        #[cfg(unix)]
        let (socket_path, listener) = {
            let socket_path = crate::default_socket_path()?;

            log::debug!("remove socket: {socket_path:?}");
            if socket_path.exists() {
                // try to connect to see if some other instance
                // of lan-mouse is already running
                match UnixStream::connect(&socket_path).await {
                    // connected -> lan-mouse is already running
                    Ok(_) => return Err(IpcListenerCreationError::AlreadyRunning),
                    // lan-mouse is not running but a socket was left behind
                    Err(e) => {
                        log::debug!("{socket_path:?}: {e} - removing left behind socket");
                        let _ = std::fs::remove_file(&socket_path);
                    }
                }
            }
            let listener = match UnixListener::bind(&socket_path) {
                Ok(ls) => ls,
                // some other lan-mouse instance has bound the socket in the meantime
                Err(e) if e.kind() == ErrorKind::AddrInUse => {
                    return Err(IpcListenerCreationError::AlreadyRunning);
                }
                Err(e) => return Err(IpcListenerCreationError::Bind(e)),
            };
            (socket_path, listener)
        };

        #[cfg(windows)]
        let listener = {
            let user_sid =
                windows_pipe::current_user_sid().map_err(crate::SocketPathError::WindowsUserSid)?;
            let pipe_name = format!(r"\\.\pipe\lan-mouse-{user_sid}");
            NamedPipeListener::bind(pipe_name, user_sid)?
        };

        let adapter = Self {
            listener,
            #[cfg(unix)]
            socket_path,
            line_streams: SelectAll::new(),
            client_senders: vec![],
            next_client_id: 0,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
        };

        Ok(adapter)
    }

    fn register_client(&mut self, stream: ClientStream) {
        let client_id = self.next_client_id;
        self.next_client_id = self.next_client_id.wrapping_add(1);

        let (rx, tx) = tokio::io::split(stream);
        self.line_streams
            .push(BoundedClientStream::new(client_id, rx));
        let (frame_tx, frame_rx) = mpsc::channel(CLIENT_CHANNEL_CAPACITY);
        let writer_task = spawn_client_writer(tx, frame_rx, self.write_timeout);
        self.client_senders.push(ClientSender {
            id: client_id,
            tx: frame_tx,
            writer_task,
        });
    }

    fn disconnect_client(&mut self, client_id: u64) {
        if let Some(pos) = self.client_senders.iter().position(|c| c.id == client_id) {
            let entry = self.client_senders.swap_remove(pos);
            entry.writer_task.abort();
            drop(entry.tx);
        }
    }

    pub async fn broadcast(&mut self, notify: FrontendEvent) {
        self.client_senders.retain(|c| !c.tx.is_closed());
        if self.client_senders.is_empty() {
            return;
        }

        // encode event once and share across all connected clients
        let mut json = serde_json::to_string(&notify).unwrap();
        json.push('\n');
        let frame: Arc<str> = Arc::from(json);

        self.client_senders
            .retain(|c| match c.tx.try_send(Arc::clone(&frame)) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    log::warn!("frontend ipc client queue full; dropping slow client");
                    false
                }
                Err(TrySendError::Closed(_)) => false,
            });
    }
}

#[cfg(unix)]
impl Drop for AsyncFrontendListener {
    fn drop(&mut self) {
        log::debug!("remove socket: {:?}", self.socket_path);
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

impl Stream for AsyncFrontendListener {
    type Item = Result<FrontendRequest, IpcError>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.line_streams.poll_next_unpin(cx) {
                Poll::Ready(Some(ClientStreamEvent::Request(request))) => {
                    return Poll::Ready(Some(Ok(request)));
                }
                Poll::Ready(Some(ClientStreamEvent::Error { client_id, error })) => {
                    self.disconnect_client(client_id);
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Ready(Some(ClientStreamEvent::Eof { client_id })) => {
                    self.disconnect_client(client_id);
                }
                Poll::Ready(None) | Poll::Pending => break,
            }
        }

        let mut sync = false;
        #[cfg(unix)]
        while let Poll::Ready(res) = self.listener.poll_accept(cx) {
            match res {
                Ok((stream, _)) => {
                    self.register_client(stream);
                    sync = true;
                }
                Err(e) => {
                    log::debug!("frontend ipc accept error: {e}");
                    break;
                }
            }
        }
        #[cfg(windows)]
        while let Poll::Ready(res) = self.listener.poll_accept(cx) {
            match res {
                Ok(stream) => {
                    self.register_client(stream);
                    sync = true;
                }
                Err(e) => {
                    log::debug!("frontend ipc accept error: {e}");
                    break;
                }
            }
        }

        if sync {
            Poll::Ready(Some(Ok(FrontendRequest::Sync)))
        } else {
            Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio::io::AsyncBufReadExt;

    #[cfg(unix)]
    type TestClientStream = UnixStream;
    #[cfg(windows)]
    type TestClientStream = tokio::net::windows::named_pipe::NamedPipeClient;

    #[cfg(unix)]
    type TestEndpoint = PathBuf;
    #[cfg(windows)]
    type TestEndpoint = String;

    #[cfg(unix)]
    async fn make_test_listener(write_timeout: Duration) -> (AsyncFrontendListener, TestEndpoint) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SOCKET_COUNTER: AtomicU64 = AtomicU64::new(0);

        let id = SOCKET_COUNTER.fetch_add(1, Ordering::Relaxed);
        let socket_path =
            std::env::temp_dir().join(format!("lm-ipc-test-{}-{id}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).expect("bind test unix listener");
        let adapter = AsyncFrontendListener {
            listener,
            socket_path: socket_path.clone(),
            line_streams: SelectAll::new(),
            client_senders: vec![],
            next_client_id: 0,
            write_timeout,
        };
        (adapter, socket_path)
    }

    #[cfg(windows)]
    async fn make_test_listener(write_timeout: Duration) -> (AsyncFrontendListener, TestEndpoint) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static PIPE_COUNTER: AtomicU64 = AtomicU64::new(0);

        let id = PIPE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let user_sid = windows_pipe::current_user_sid().expect("query current user sid");
        let pipe_name = format!(
            r"\\.\pipe\lan-mouse-test-{user_sid}-{}-{id}",
            std::process::id()
        );
        let listener = NamedPipeListener::bind(pipe_name.clone(), user_sid)
            .expect("bind test named pipe listener");
        let adapter = AsyncFrontendListener {
            listener,
            line_streams: SelectAll::new(),
            client_senders: vec![],
            next_client_id: 0,
            write_timeout,
        };
        (adapter, pipe_name)
    }

    #[cfg(unix)]
    async fn connect_test_client(endpoint: &TestEndpoint) -> TestClientStream {
        UnixStream::connect(endpoint)
            .await
            .expect("connect test unix client")
    }

    #[cfg(windows)]
    async fn connect_test_client(endpoint: &TestEndpoint) -> TestClientStream {
        use tokio::net::windows::named_pipe::ClientOptions;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match ClientOptions::new()
                .security_qos_flags(windows_pipe::PIPE_CLIENT_SQOS_FLAGS)
                .open(endpoint)
            {
                Ok(client) => return client,
                Err(e) if e.raw_os_error() == Some(windows_pipe::WIN32_ERROR_PIPE_BUSY) => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out connecting to test named pipe {endpoint}"
                    );
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(e) => panic!("connect test named pipe client failed: {e}"),
            }
        }
    }

    async fn accept_clients(listener: &mut AsyncFrontendListener, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while listener.client_senders.len() < expected {
            assert!(
                Instant::now() < deadline,
                "timed out accepting {expected} clients (got {})",
                listener.client_senders.len()
            );
            if let Ok(Some(Ok(req))) =
                tokio::time::timeout(Duration::from_millis(50), listener.next()).await
            {
                assert_eq!(req, FrontendRequest::Sync);
            }
        }
        assert_eq!(listener.client_senders.len(), expected);
    }

    #[tokio::test]
    async fn stalled_client_does_not_block_broadcast_or_starve_healthy_client() {
        let (mut listener, endpoint) = make_test_listener(Duration::from_millis(200)).await;
        let _stalled = connect_test_client(&endpoint).await;
        let healthy = connect_test_client(&endpoint).await;
        accept_clients(&mut listener, 2).await;

        let total_events = 500usize;
        let (received_tx, mut received_rx) = tokio::sync::watch::channel(0usize);
        let drain_task = tokio::spawn(async move {
            let mut lines = BufReader::new(healthy).lines();
            let mut received = Vec::with_capacity(total_events);
            while let Ok(Some(line)) = lines.next_line().await {
                let event: FrontendEvent =
                    serde_json::from_str(&line).expect("valid newline-delimited json");
                received.push(event);
                let _ = received_tx.send(received.len());
                if received.len() == total_events {
                    break;
                }
            }
            received
        });

        let pad = "x".repeat(4096);
        let mut max_broadcast = Duration::ZERO;
        let overall = Instant::now();
        let max_in_flight = CLIENT_CHANNEL_CAPACITY / 4;
        for seq in 0..total_events {
            let event = FrontendEvent::Error(format!("{seq}:{pad}"));
            let t0 = Instant::now();
            listener.broadcast(event).await;
            let dt = t0.elapsed();
            if dt > max_broadcast {
                max_broadcast = dt;
            }
            assert!(
                dt < Duration::from_millis(50),
                "broadcast #{seq} blocked for {dt:?}"
            );
            // Let the healthy client's writer and reader tasks keep pace on
            // single-threaded runtimes and OSes with small Unix socket buffers
            // (e.g. macOS defaults to 8 KiB send/recv buffers). The stalled
            // client never drains, so its bounded queue still overflows and
            // triggers eviction.
            let sent = seq + 1;
            if sent.saturating_sub(*received_rx.borrow()) >= max_in_flight {
                tokio::time::timeout(
                    Duration::from_secs(5),
                    received_rx.wait_for(|&n| sent.saturating_sub(n) < max_in_flight),
                )
                .await
                .expect("healthy client fell behind while draining")
                .expect("healthy client drain task exited early");
            }
        }
        let total_elapsed = overall.elapsed();
        eprintln!(
            "[POST-FIX] stalled+healthy {total_events}x4KiB: max_broadcast={max_broadcast:?}, total={total_elapsed:?}"
        );

        let received = tokio::time::timeout(Duration::from_secs(5), drain_task)
            .await
            .expect("healthy client drain timed out")
            .expect("drain task panicked");
        assert_eq!(received.len(), total_events);
        for (seq, event) in received.iter().enumerate() {
            match event {
                FrontendEvent::Error(msg) => {
                    assert!(
                        msg.starts_with(&format!("{seq}:")),
                        "event out of order at {seq}"
                    );
                }
                other => panic!("unexpected event at {seq}: {other:?}"),
            }
        }

        // Stalled client should have been evicted while healthy client remains connected
        assert_eq!(listener.client_senders.len(), 1);
    }

    #[tokio::test]
    async fn stalled_client_writer_exits_on_write_timeout() {
        let write_timeout = Duration::from_millis(80);
        let (mut listener, endpoint) = make_test_listener(write_timeout).await;
        let _stalled = connect_test_client(&endpoint).await;
        accept_clients(&mut listener, 1).await;

        // Send a few very large frames (well under CLIENT_CHANNEL_CAPACITY=64) so
        // the kernel socket buffer fills and `write_all` hits `write_timeout`.
        let huge = FrontendEvent::Error("z".repeat(256 * 1024));
        for _ in 0..8 {
            listener.broadcast(huge.clone()).await;
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while !listener.client_senders[0].tx.is_closed() {
            assert!(
                Instant::now() < deadline,
                "stalled client writer did not exit after write timeout"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Next broadcast prunes the closed sender without leaking it
        listener
            .broadcast(FrontendEvent::Error("after".into()))
            .await;
        assert!(listener.client_senders.is_empty());
    }

    #[tokio::test]
    async fn bursty_reconnect_fits_within_client_queue_without_eviction() {
        let (mut listener, endpoint) = make_test_listener(DEFAULT_WRITE_TIMEOUT).await;
        let healthy = connect_test_client(&endpoint).await;
        accept_clients(&mut listener, 1).await;

        for seq in 0..CLIENT_CHANNEL_CAPACITY {
            listener
                .broadcast(FrontendEvent::Error(format!("burst-{seq}")))
                .await;
        }
        assert_eq!(listener.client_senders.len(), 1);

        let mut lines = BufReader::new(healthy).lines();
        for seq in 0..CLIENT_CHANNEL_CAPACITY {
            let line = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
                .await
                .expect("timed out reading burst event")
                .expect("io error")
                .expect("unexpected eof");
            let event: FrontendEvent = serde_json::from_str(&line).expect("valid json");
            match event {
                FrontendEvent::Error(msg) => assert_eq!(msg, format!("burst-{seq}")),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(listener.client_senders.len(), 1);
    }

    #[tokio::test]
    async fn disconnected_client_does_not_leak_sender_entry() {
        let (mut listener, endpoint) = make_test_listener(DEFAULT_WRITE_TIMEOUT).await;
        let client = connect_test_client(&endpoint).await;
        accept_clients(&mut listener, 1).await;

        drop(client);

        // Trigger a write so the writer task observes broken pipe / reset and exits
        let deadline = Instant::now() + Duration::from_secs(2);
        while !listener.client_senders.is_empty() {
            assert!(
                Instant::now() < deadline,
                "disconnected client leaked a sender entry"
            );
            listener
                .broadcast(FrontendEvent::Error("ping".into()))
                .await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(listener.client_senders.is_empty());
    }

    #[tokio::test]
    async fn zero_client_broadcast_short_circuits_and_benchmarks() {
        let (mut listener, _endpoint) = make_test_listener(DEFAULT_WRITE_TIMEOUT).await;
        let payload = FrontendEvent::Error("e".repeat(256));
        let start = Instant::now();
        for _ in 0..20_000 {
            listener.broadcast(payload.clone()).await;
        }
        let elapsed = start.elapsed();
        eprintln!(
            "[POST-FIX] zero-client 20_000 broadcasts: {elapsed:?} ({:.2} ns/op)",
            elapsed.as_nanos() as f64 / 20_000.0
        );
        assert!(listener.client_senders.is_empty());
    }

    #[tokio::test]
    async fn dropping_listener_closes_client_writers_cleanly() {
        let (mut listener, endpoint) = make_test_listener(DEFAULT_WRITE_TIMEOUT).await;
        let client = connect_test_client(&endpoint).await;
        accept_clients(&mut listener, 1).await;

        listener
            .broadcast(FrontendEvent::Error("hello".into()))
            .await;

        let mut lines = BufReader::new(client).lines();
        let first = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .expect("timed out reading first event")
            .expect("io error")
            .expect("expected first event");
        let parsed: FrontendEvent = serde_json::from_str(&first).expect("valid json");
        assert!(matches!(parsed, FrontendEvent::Error(ref s) if s == "hello"));

        drop(listener);

        let eof = tokio::time::timeout(Duration::from_secs(2), lines.next_line())
            .await
            .expect("client did not observe EOF after listener drop")
            .expect("io error on EOF");
        assert!(eof.is_none(), "expected EOF after listener drop");
    }

    #[tokio::test]
    async fn malformed_json_line_disconnects_client_and_blocks_subsequent_line() {
        let (mut listener, endpoint) = make_test_listener(DEFAULT_WRITE_TIMEOUT).await;
        let mut attacker = connect_test_client(&endpoint).await;
        let mut healthy = connect_test_client(&endpoint).await;
        accept_clients(&mut listener, 2).await;

        // Simulate cross-protocol HTTP request smuggling followed by a valid AuthorizeKey line
        let smuggled = "POST / HTTP/1.1\r\n{\"AuthorizeKey\":[\"evil\",\"fp\"]}\n";
        attacker
            .write_all(smuggled.as_bytes())
            .await
            .expect("write smuggled payload");
        attacker.flush().await.expect("flush smuggled payload");

        let first = tokio::time::timeout(Duration::from_secs(2), listener.next())
            .await
            .expect("timed out waiting for parse error")
            .expect("listener stream ended unexpectedly");
        assert!(
            matches!(first, Err(IpcError::Json(_))),
            "expected JSON parse error, got {first:?}"
        );

        // Attacker's writer handle must be removed immediately while healthy client remains
        assert_eq!(listener.client_senders.len(), 1);

        // Attacker must observe connection close (EOF) and its pipelined AuthorizeKey must never run
        let mut attacker_lines = BufReader::new(attacker).lines();
        let eof = tokio::time::timeout(Duration::from_secs(2), attacker_lines.next_line())
            .await
            .expect("attacker did not observe connection close");
        match eof {
            Ok(None) | Err(_) => {}
            Ok(Some(line)) => panic!("unexpected line received by disconnected attacker: {line}"),
        }

        // Healthy client still works and no pipelined AuthorizeKey is delivered
        healthy
            .write_all(b"\"EnableEmulation\"\n")
            .await
            .expect("write healthy request");
        healthy.flush().await.expect("flush healthy request");
        let next_req = tokio::time::timeout(Duration::from_secs(2), listener.next())
            .await
            .expect("timed out waiting for healthy request")
            .expect("listener stream ended")
            .expect("healthy request should parse");
        assert_eq!(next_req, FrontendRequest::EnableEmulation);
    }

    #[tokio::test]
    async fn oversized_line_disconnects_client_immediately() {
        let (mut listener, endpoint) = make_test_listener(DEFAULT_WRITE_TIMEOUT).await;
        let mut attacker = connect_test_client(&endpoint).await;
        accept_clients(&mut listener, 1).await;

        let mut payload = vec![b'a'; MAX_LINE_BYTES + 128];
        payload.extend_from_slice(b"\n\"EnableEmulation\"\n");
        let _ = attacker.write_all(&payload).await;
        let _ = attacker.flush().await;

        let first = tokio::time::timeout(Duration::from_secs(2), listener.next())
            .await
            .expect("timed out waiting for oversized line error")
            .expect("listener stream ended unexpectedly");
        assert!(
            matches!(first, Err(IpcError::Io(ref e)) if e.kind() == ErrorKind::InvalidData),
            "expected InvalidData error for oversized line, got {first:?}"
        );
        assert!(listener.client_senders.is_empty());

        // Subsequent pipelined request must not be processed
        let subsequent = tokio::time::timeout(Duration::from_millis(100), listener.next()).await;
        assert!(
            subsequent.is_err(),
            "unexpected item processed after oversized line: {subsequent:?}"
        );
    }

    #[tokio::test]
    async fn oversized_unterminated_stream_disconnects_without_newline() {
        let (mut listener, endpoint) = make_test_listener(DEFAULT_WRITE_TIMEOUT).await;
        let mut attacker = connect_test_client(&endpoint).await;
        accept_clients(&mut listener, 1).await;

        let payload = vec![b'x'; MAX_LINE_BYTES + 128];
        let _ = attacker.write_all(&payload).await;
        let _ = attacker.flush().await;

        let first = tokio::time::timeout(Duration::from_secs(2), listener.next())
            .await
            .expect("timed out waiting for oversized unterminated error")
            .expect("listener stream ended unexpectedly");
        assert!(
            matches!(first, Err(IpcError::Io(ref e)) if e.kind() == ErrorKind::InvalidData),
            "expected InvalidData error for oversized unterminated stream, got {first:?}"
        );
        assert!(listener.client_senders.is_empty());
    }

    #[tokio::test]
    async fn non_newline_terminated_request_before_eof_cleans_up_client_sender() {
        let (mut listener, endpoint) = make_test_listener(DEFAULT_WRITE_TIMEOUT).await;
        let mut client = connect_test_client(&endpoint).await;
        accept_clients(&mut listener, 1).await;

        client
            .write_all(b"\"EnableEmulation\"")
            .await
            .expect("write final request without newline");
        client.flush().await.expect("flush final request");
        drop(client);

        let req = tokio::time::timeout(Duration::from_secs(2), listener.next())
            .await
            .expect("timed out waiting for non-newline final request")
            .expect("listener stream ended unexpectedly")
            .expect("valid final request");
        assert_eq!(req, FrontendRequest::EnableEmulation);

        // Next poll must process the pending EOF and remove the client sender without emitting an error.
        let after = tokio::time::timeout(Duration::from_millis(100), listener.next()).await;
        assert!(
            after.is_err(),
            "expected listener to remain pending after EOF cleanup, got {after:?}"
        );
        assert!(
            listener.client_senders.is_empty(),
            "client_senders should be empty after non-newline EOF"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_concurrent_clients_connect_without_pipe_busy_timeout() {
        use tokio::net::windows::named_pipe::ClientOptions;

        let (mut listener, endpoint) = make_test_listener(DEFAULT_WRITE_TIMEOUT).await;

        // Open multiple clients before polling the listener at all to verify the kernel pipe backlog.
        let mut clients = Vec::new();
        for i in 0..4 {
            let client = ClientOptions::new()
                .security_qos_flags(windows_pipe::PIPE_CLIENT_SQOS_FLAGS)
                .open(&endpoint)
                .unwrap_or_else(|e| panic!("concurrent client #{i} failed to open pipe: {e}"));
            clients.push(client);
        }

        accept_clients(&mut listener, 4).await;

        for client in &mut clients {
            client
                .write_all(b"\"EnableEmulation\"\n")
                .await
                .expect("write request");
            client.flush().await.expect("flush request");
        }

        for _ in 0..4 {
            let req = tokio::time::timeout(Duration::from_secs(2), listener.next())
                .await
                .expect("timed out waiting for concurrent client request")
                .expect("listener stream ended")
                .expect("valid request");
            assert_eq!(req, FrontendRequest::EnableEmulation);
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_named_pipe_default_listener_security_and_clients() {
        use crate::{Status, connect, connect_async};

        let pipe_name = crate::default_pipe_name().expect("default_pipe_name");
        assert!(
            pipe_name.starts_with(r"\\.\pipe\lan-mouse-S-1-"),
            "unexpected pipe name format: {pipe_name}"
        );

        let mut listener = AsyncFrontendListener::new()
            .await
            .expect("create default Windows named pipe listener");

        // Verify no listener binds 127.0.0.1:5252
        let tcp_probe = tokio::time::timeout(
            Duration::from_millis(300),
            tokio::net::TcpStream::connect("127.0.0.1:5252"),
        )
        .await;
        assert!(
            !matches!(tcp_probe, Ok(Ok(_))),
            "127.0.0.1:5252 must not accept TCP connections on Windows"
        );

        // Verify single-instance enforcement returns AlreadyRunning
        let second = AsyncFrontendListener::new().await;
        assert!(
            matches!(second, Err(IpcListenerCreationError::AlreadyRunning)),
            "second listener should return AlreadyRunning, got: {:?}",
            second.err()
        );

        // Verify same-user async client connects and exchanges JSON frames
        let (mut async_rx, mut async_tx) = connect_async(Some(Duration::from_secs(2)))
            .await
            .expect("connect_async should succeed for same user");
        accept_clients(&mut listener, 1).await;

        async_tx
            .request(FrontendRequest::EnableEmulation)
            .await
            .expect("send async request");
        let req = tokio::time::timeout(Duration::from_secs(2), listener.next())
            .await
            .expect("timed out waiting for async client request")
            .expect("listener ended")
            .expect("valid request");
        assert_eq!(req, FrontendRequest::EnableEmulation);

        listener
            .broadcast(FrontendEvent::EmulationStatus(Status::Enabled))
            .await;
        let event = tokio::time::timeout(Duration::from_secs(2), async_rx.next())
            .await
            .expect("timed out waiting for async event")
            .expect("async client stream ended")
            .expect("valid event");
        assert!(matches!(
            event,
            FrontendEvent::EmulationStatus(Status::Enabled)
        ));

        drop(async_rx);
        drop(async_tx);

        // Verify same-user sync client connects and supports concurrent blocking read + write
        let sync_handle = tokio::task::spawn_blocking(connect);
        let sync_accept = tokio::time::timeout(Duration::from_secs(2), listener.next())
            .await
            .expect("timed out accepting sync client")
            .expect("listener ended")
            .expect("sync request");
        assert_eq!(sync_accept, FrontendRequest::Sync);

        let (mut sync_rx, mut sync_tx) = sync_handle
            .await
            .expect("sync connect task panicked")
            .expect("sync connect should succeed for same user");

        // Start a blocking read on another OS thread while writing from a second thread
        let reader_thread = std::thread::spawn(move || sync_rx.next_event());
        std::thread::sleep(Duration::from_millis(50));

        tokio::task::spawn_blocking(move || {
            sync_tx
                .request(FrontendRequest::EnableCapture)
                .expect("sync write must not deadlock while reader blocks")
        })
        .await
        .expect("sync write task panicked");

        let sync_req = tokio::time::timeout(Duration::from_secs(2), listener.next())
            .await
            .expect("timed out waiting for sync client request")
            .expect("listener ended")
            .expect("valid sync request");
        assert_eq!(sync_req, FrontendRequest::EnableCapture);

        listener
            .broadcast(FrontendEvent::CaptureStatus(Status::Enabled))
            .await;
        let sync_event = tokio::task::spawn_blocking(move || {
            reader_thread.join().expect("reader thread panicked")
        })
        .await
        .expect("join task panicked")
        .expect("sync reader observed unexpected EOF")
        .expect("valid sync event");
        assert!(matches!(
            sync_event,
            FrontendEvent::CaptureStatus(Status::Enabled)
        ));
    }
}
