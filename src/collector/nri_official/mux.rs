//! NRI's two logical ttrpc connections multiplexed over one Unix socket.

use futures_core::Stream;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::UnixStream;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

pub const CONN_ID_PLUGIN: u32 = 1;
pub const CONN_ID_RUNTIME: u32 = 2;
pub const DUPLEX_BUF: usize = 4 * 1024 * 1024;
// ttrpc limits an encoded message to 4 MiB and prefixes it with a 10-byte
// header. Keep the previous small transport slack, but derive the wire limit
// from ttrpc rather than coupling it to the in-memory duplex buffer size.
const TTRPC_TRANSPORT_SLACK: usize = 256;
pub const MAX_MUX_PAYLOAD: usize =
    ttrpc::proto::MESSAGE_LENGTH_MAX + ttrpc::proto::MESSAGE_HEADER_LENGTH + TTRPC_TRANSPORT_SLACK;
pub const WRITE_CHUNK: usize = 64 * 1024;

const HEADER_LEN: usize = 8;

/// The plugin-service and runtime-service ends consumed by ttrpc.
pub struct NriMuxEnds {
    pub conn1: DuplexStream,
    pub conn2: DuplexStream,
}

pub type MuxTask = JoinHandle<io::Result<()>>;

/// Split a connected NRI socket into its two logical ttrpc connections.
///
/// The returned tasks are, in order, the socket reader, conn1 writer and conn2
/// writer. A socket frame is an 8-byte big-endian `(connection id, length)`
/// header followed by exactly `length` payload bytes.
pub fn make_mux(socket: UnixStream) -> (NriMuxEnds, [MuxTask; 3]) {
    let (mut socket_rx, socket_tx) = socket.into_split();
    let socket_tx = Arc::new(Mutex::new(socket_tx));

    let (conn1, conn1_mux) = tokio::io::duplex(DUPLEX_BUF);
    let (conn2, conn2_mux) = tokio::io::duplex(DUPLEX_BUF);
    let (conn1_read, mut conn1_write) = tokio::io::split(conn1_mux);
    let (conn2_read, mut conn2_write) = tokio::io::split(conn2_mux);

    let reader = tokio::spawn(async move {
        let result = async {
            loop {
                let mut header = [0_u8; HEADER_LEN];
                // Distinguish a clean EOF between frames from a truncated header.
                if socket_rx.read(&mut header[..1]).await? == 0 {
                    return Ok(());
                }
                socket_rx.read_exact(&mut header[1..]).await?;

                let conn_id = u32::from_be_bytes(header[..4].try_into().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid mux connection id")
                })?);
                let payload_len = u32::from_be_bytes(header[4..].try_into().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid mux payload length")
                })?) as usize;
                if payload_len > MAX_MUX_PAYLOAD {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("mux payload length {payload_len} exceeds limit {MAX_MUX_PAYLOAD}"),
                    ));
                }

                let mut payload = vec![0_u8; payload_len];
                socket_rx.read_exact(&mut payload).await?;
                match conn_id {
                    CONN_ID_PLUGIN => conn1_write.write_all(&payload).await?,
                    CONN_ID_RUNTIME => conn2_write.write_all(&payload).await?,
                    unknown => {
                        tracing::warn!(
                            "[NriOfficialMux] Discarding {} bytes for unknown connection {}",
                            payload.len(),
                            unknown
                        );
                    }
                }
            }
        }
        .await;

        // `tokio::io::split` halves share the underlying duplex. Explicitly
        // shut down both mux-facing writers so ttrpc observes socket EOF.
        let _ = conn1_write.shutdown().await;
        let _ = conn2_write.shutdown().await;
        result
    });

    let conn1_socket_tx = Arc::clone(&socket_tx);
    let conn1_writer = tokio::spawn(async move {
        write_logical_connection(CONN_ID_PLUGIN, conn1_read, conn1_socket_tx).await
    });
    let conn2_writer = tokio::spawn(async move {
        write_logical_connection(CONN_ID_RUNTIME, conn2_read, socket_tx).await
    });

    (
        NriMuxEnds { conn1, conn2 },
        [reader, conn1_writer, conn2_writer],
    )
}

async fn write_logical_connection<R>(
    conn_id: u32,
    mut logical_rx: R,
    socket_tx: Arc<Mutex<OwnedWriteHalf>>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut buffer = vec![0_u8; WRITE_CHUNK];
    loop {
        let read = logical_rx.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }

        let payload_len = u32::try_from(read).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "mux write chunk exceeds u32")
        })?;
        let mut header = [0_u8; HEADER_LEN];
        header[..4].copy_from_slice(&conn_id.to_be_bytes());
        header[4..].copy_from_slice(&payload_len.to_be_bytes());

        // Hold the lock across header and payload so concurrent logical writers
        // can never interleave bytes belonging to different frames.
        let mut socket = socket_tx.lock().await;
        socket.write_all(&header).await?;
        socket.write_all(&buffer[..read]).await?;
    }
}

/// A ttrpc listener which yields one already-connected logical socket.
///
/// After yielding that socket it stays pending forever instead of returning
/// `None`: returning `None` makes ttrpc's `Server::shutdown` panic because
/// `Server::stop_listen` requires its accept task to remain alive while shutdown
/// sends it the listener-return channel.
pub struct OneShotLogicalListener {
    connection: Option<DuplexStream>,
}

impl OneShotLogicalListener {
    pub fn new(connection: DuplexStream) -> Self {
        Self {
            connection: Some(connection),
        }
    }
}

impl Stream for OneShotLogicalListener {
    type Item = io::Result<DuplexStream>;

    fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.connection.take() {
            Some(connection) => Poll::Ready(Some(Ok(connection))),
            None => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    async fn write_frame(socket: &mut UnixStream, conn_id: u32, payload: &[u8]) -> io::Result<()> {
        let mut header = [0_u8; HEADER_LEN];
        header[..4].copy_from_slice(&conn_id.to_be_bytes());
        header[4..].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        socket.write_all(&header).await?;
        socket.write_all(payload).await
    }

    async fn read_frame(socket: &mut UnixStream) -> io::Result<(u32, Vec<u8>)> {
        let mut header = [0_u8; HEADER_LEN];
        socket.read_exact(&mut header).await?;
        let conn_id = u32::from_be_bytes(header[..4].try_into().unwrap());
        let payload_len = u32::from_be_bytes(header[4..].try_into().unwrap()) as usize;
        let mut payload = vec![0_u8; payload_len];
        socket.read_exact(&mut payload).await?;
        Ok((conn_id, payload))
    }

    fn abort_tasks(tasks: &[MuxTask]) {
        for task in tasks {
            task.abort();
        }
    }

    #[tokio::test]
    async fn routes_both_connection_ids_in_both_directions() -> io::Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        let (mut ends, tasks) = make_mux(socket);

        write_frame(&mut peer, CONN_ID_PLUGIN, b"plugin-in").await?;
        write_frame(&mut peer, CONN_ID_RUNTIME, b"runtime-in").await?;

        let mut plugin = vec![0_u8; b"plugin-in".len()];
        let mut runtime = vec![0_u8; b"runtime-in".len()];
        timeout(Duration::from_secs(2), ends.conn1.read_exact(&mut plugin)).await??;
        timeout(Duration::from_secs(2), ends.conn2.read_exact(&mut runtime)).await??;
        assert_eq!(plugin, b"plugin-in");
        assert_eq!(runtime, b"runtime-in");

        ends.conn1.write_all(b"plugin-out").await?;
        let (conn_id, payload) = timeout(Duration::from_secs(2), read_frame(&mut peer)).await??;
        assert_eq!(conn_id, CONN_ID_PLUGIN);
        assert_eq!(payload, b"plugin-out");

        ends.conn2.write_all(b"runtime-out").await?;
        let (conn_id, payload) = timeout(Duration::from_secs(2), read_frame(&mut peer)).await??;
        assert_eq!(conn_id, CONN_ID_RUNTIME);
        assert_eq!(payload, b"runtime-out");

        abort_tasks(&tasks);
        Ok(())
    }

    #[tokio::test]
    async fn discards_unknown_connection_without_losing_frame_alignment() -> io::Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        let (mut ends, tasks) = make_mux(socket);

        write_frame(&mut peer, 99, b"discard me").await?;
        write_frame(&mut peer, CONN_ID_PLUGIN, b"next frame").await?;

        let mut payload = vec![0_u8; b"next frame".len()];
        timeout(Duration::from_secs(2), ends.conn1.read_exact(&mut payload)).await??;
        assert_eq!(payload, b"next frame");

        abort_tasks(&tasks);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_oversized_payload_before_allocating_it() -> io::Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        let (ends, tasks) = make_mux(socket);
        let [reader, conn1_writer, conn2_writer] = tasks;

        let mut header = [0_u8; HEADER_LEN];
        header[..4].copy_from_slice(&CONN_ID_PLUGIN.to_be_bytes());
        header[4..].copy_from_slice(&((MAX_MUX_PAYLOAD + 1) as u32).to_be_bytes());
        peer.write_all(&header).await?;

        let result = timeout(Duration::from_secs(2), reader)
            .await
            .expect("reader should reject the oversized frame")
            .expect("reader task should not panic");
        let error = result.expect_err("oversized payload must fail the session");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("exceeds limit"));

        drop(ends);
        conn1_writer.abort();
        conn2_writer.abort();
        Ok(())
    }

    #[tokio::test]
    async fn socket_eof_reaches_logical_connection() -> io::Result<()> {
        let (socket, peer) = UnixStream::pair()?;
        let (mut ends, tasks) = make_mux(socket);
        let [reader, conn1_writer, conn2_writer] = tasks;

        drop(peer);
        let mut byte = [0_u8; 1];
        let read = timeout(Duration::from_secs(2), ends.conn1.read(&mut byte)).await??;
        assert_eq!(read, 0, "logical conn1 must observe EOF");
        timeout(Duration::from_secs(2), reader)
            .await
            .expect("reader should exit after EOF")
            .expect("reader task should not panic")?;

        conn1_writer.abort();
        conn2_writer.abort();
        Ok(())
    }

    #[tokio::test]
    async fn payload_larger_than_duplex_buffer_applies_backpressure() -> io::Result<()> {
        let (socket, mut peer) = UnixStream::pair()?;
        let (mut ends, tasks) = make_mux(socket);
        let payload = vec![0x5a_u8; DUPLEX_BUF + 128];

        // The peer writer and socket reader can both remain blocked while the
        // logical consumer is not reading. No task may panic or discard data.
        let writer = tokio::spawn(async move {
            write_frame(&mut peer, CONN_ID_PLUGIN, &payload).await?;
            io::Result::Ok((peer, payload))
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!tasks[0].is_finished());

        let payload_len = DUPLEX_BUF + 128;
        let mut received = vec![0_u8; payload_len];
        timeout(
            Duration::from_secs(10),
            ends.conn1.read_exact(&mut received),
        )
        .await??;
        let (_peer, payload) = timeout(Duration::from_secs(2), writer)
            .await
            .expect("peer writer should finish after the consumer drains the frame")
            .expect("peer writer task should not panic")?;
        assert_eq!(received, payload);
        assert!(!tasks[0].is_finished());

        abort_tasks(&tasks);
        Ok(())
    }

    #[test]
    fn one_shot_listener_stays_pending_after_yielding_connection() {
        struct NoopWake;
        impl std::task::Wake for NoopWake {
            fn wake(self: Arc<Self>) {}
        }

        let (connection, _other) = tokio::io::duplex(16);
        let mut listener = OneShotLogicalListener::new(connection);
        let waker = std::task::Waker::from(Arc::new(NoopWake));
        let mut context = Context::from_waker(&waker);

        assert!(matches!(
            Pin::new(&mut listener).poll_next(&mut context),
            Poll::Ready(Some(Ok(_)))
        ));
        assert!(Pin::new(&mut listener).poll_next(&mut context).is_pending());
    }
}
