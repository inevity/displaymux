use futures::{Stream, StreamExt, stream::SelectAll};
#[cfg(unix)]
use std::path::PathBuf;
use std::{
    io::ErrorKind,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadHalf},
    sync::mpsc::{self, error::TrySendError},
};
use tokio_stream::wrappers::LinesStream;

#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(unix)]
use tokio::net::UnixStream;

#[cfg(windows)]
use tokio::net::TcpListener;
#[cfg(windows)]
use tokio::net::TcpStream;

use crate::{FrontendEvent, FrontendRequest, IpcError, IpcListenerCreationError};

const CLIENT_CHANNEL_CAPACITY: usize = 64;
const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

pub struct AsyncFrontendListener {
    #[cfg(windows)]
    listener: TcpListener,
    #[cfg(unix)]
    listener: UnixListener,
    #[cfg(unix)]
    socket_path: PathBuf,
    #[cfg(unix)]
    line_streams: SelectAll<LinesStream<BufReader<ReadHalf<UnixStream>>>>,
    #[cfg(windows)]
    line_streams: SelectAll<LinesStream<BufReader<ReadHalf<TcpStream>>>>,
    client_senders: Vec<mpsc::Sender<Arc<str>>>,
    write_timeout: Duration,
}

fn spawn_client_writer<W>(mut tx: W, mut rx: mpsc::Receiver<Arc<str>>, write_timeout: Duration)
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
    });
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
        let listener = match TcpListener::bind("127.0.0.1:5252").await {
            Ok(ls) => ls,
            // some other lan-mouse instance has bound the socket in the meantime
            Err(e) if e.kind() == ErrorKind::AddrInUse => {
                return Err(IpcListenerCreationError::AlreadyRunning);
            }
            Err(e) => return Err(IpcListenerCreationError::Bind(e)),
        };

        let adapter = Self {
            listener,
            #[cfg(unix)]
            socket_path,
            line_streams: SelectAll::new(),
            client_senders: vec![],
            write_timeout: DEFAULT_WRITE_TIMEOUT,
        };

        Ok(adapter)
    }

    pub async fn broadcast(&mut self, notify: FrontendEvent) {
        self.client_senders.retain(|tx| !tx.is_closed());
        if self.client_senders.is_empty() {
            return;
        }

        // encode event once and share across all connected clients
        let mut json = serde_json::to_string(&notify).unwrap();
        json.push('\n');
        let frame: Arc<str> = Arc::from(json);

        self.client_senders
            .retain(|tx| match tx.try_send(Arc::clone(&frame)) {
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
        if let Poll::Ready(Some(Ok(l))) = self.line_streams.poll_next_unpin(cx) {
            let request = serde_json::from_str(l.as_str()).map_err(|e| e.into());
            return Poll::Ready(Some(request));
        }
        let mut sync = false;
        while let Poll::Ready(Ok((stream, _))) = self.listener.poll_accept(cx) {
            let (rx, tx) = tokio::io::split(stream);
            let buf_reader = BufReader::new(rx);
            let lines = buf_reader.lines();
            let lines = LinesStream::new(lines);
            self.line_streams.push(lines);
            let (frame_tx, frame_rx) = mpsc::channel(CLIENT_CHANNEL_CAPACITY);
            spawn_client_writer(tx, frame_rx, self.write_timeout);
            self.client_senders.push(frame_tx);
            sync = true;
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

    #[cfg(unix)]
    type TestClientStream = UnixStream;
    #[cfg(windows)]
    type TestClientStream = TcpStream;

    #[cfg(unix)]
    type TestEndpoint = PathBuf;
    #[cfg(windows)]
    type TestEndpoint = std::net::SocketAddr;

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
            write_timeout,
        };
        (adapter, socket_path)
    }

    #[cfg(windows)]
    async fn make_test_listener(write_timeout: Duration) -> (AsyncFrontendListener, TestEndpoint) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test tcp listener");
        let addr = listener.local_addr().expect("local addr");
        let adapter = AsyncFrontendListener {
            listener,
            line_streams: SelectAll::new(),
            client_senders: vec![],
            write_timeout,
        };
        (adapter, addr)
    }

    #[cfg(unix)]
    async fn connect_test_client(endpoint: &TestEndpoint) -> TestClientStream {
        UnixStream::connect(endpoint)
            .await
            .expect("connect test unix client")
    }

    #[cfg(windows)]
    async fn connect_test_client(endpoint: &TestEndpoint) -> TestClientStream {
        TcpStream::connect(endpoint)
            .await
            .expect("connect test tcp client")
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
        while !listener.client_senders[0].is_closed() {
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
}
