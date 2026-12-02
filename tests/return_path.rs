//! Return-path tests against a scripted fake TDS server.
//!
//! The fake server completes prelogin/login, then can send one row of a result
//! set and stall before its terminal `DONE`. That models a query that is still
//! running when its sqlx stream is dropped, without needing a live SQL Server.
//!
//! `mssql-mock-tds` provides the wire-format helpers; the connection handling
//! here is intentionally small and specific to these tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use futures_util::StreamExt;
use mssql_mock_tds::protocol::{
    PACKET_HEADER_SIZE, PacketHeader, PacketType, build_attention_ack_packet, build_done_token,
    build_login_ack, build_prelogin_response, build_query_result, parse_sql_batch,
};
use mssql_mock_tds::query_response::{
    ColumnDefinition, ColumnValue, QueryResponse, Row, SqlDataType,
};
use sqlx_core::Either;
use sqlx_core::connection::Connection;
use sqlx_core::executor::Executor;
use sqlx_core::query::query;
use sqlx_core::query_scalar::query_scalar;
use sqlx_mssql_rs::{MssqlConnection, MssqlPoolOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// How the first connection should answer SQL batches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behavior {
    /// Answer every batch with a complete `SELECT 1` result.
    Normal,
    /// Send one row of the stall query, then acknowledge `ATTENTION`.
    StallThenAck,
    /// Send one row of the stall query, then ignore `ATTENTION`.
    StallThenIgnore,
    /// Accept the connection but never answer a SQL batch.
    Blackhole,
}

impl Behavior {
    fn stalls(self) -> bool {
        matches!(self, Self::StallThenAck | Self::StallThenIgnore)
    }

    fn acknowledges_attention(self) -> bool {
        matches!(self, Self::StallThenAck)
    }
}

struct Config {
    first_behavior: Behavior,
    /// Upper-cased SQL fragment that selects the stalling query.
    stall_marker: String,
}

struct FakeServer {
    addr: std::net::SocketAddr,
    connections: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeServer {
    async fn start(first_behavior: Behavior, stall_marker: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake TDS server");
        let addr = listener.local_addr().expect("fake server address");
        let connections = Arc::new(AtomicUsize::new(0));
        let config = Arc::new(Config {
            first_behavior,
            stall_marker: stall_marker.to_ascii_uppercase(),
        });

        let counter = Arc::clone(&connections);
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let index = counter.fetch_add(1, Ordering::SeqCst);
                let config = Arc::clone(&config);
                tokio::spawn(async move {
                    // Only the first connection is scripted; replacements use
                    // normal responses so a discarded connection can be
                    // replaced within the test deadline.
                    let behavior = if index == 0 {
                        config.first_behavior
                    } else {
                        Behavior::Normal
                    };
                    let _ = handle_connection(socket, behavior, config.stall_marker.clone()).await;
                });
            }
        });

        Self {
            addr,
            connections,
            task,
        }
    }

    fn url(&self) -> String {
        format!(
            "mssql://sa:Password1!@127.0.0.1:{}/master?encrypt=off",
            self.addr.port()
        )
    }

    fn connection_count(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_connection(
    mut socket: TcpStream,
    behavior: Behavior,
    stall_marker: String,
) -> std::io::Result<()> {
    // PreLogin.
    match read_message(&mut socket).await? {
        Some((packet_type, _)) if packet_type == PacketType::PreLogin as u8 => {}
        _ => return Ok(()),
    }
    socket.write_all(&build_prelogin_response()).await?;

    // Login7.
    match read_message(&mut socket).await? {
        Some((packet_type, _)) if packet_type == PacketType::Login7 as u8 => {}
        _ => return Ok(()),
    }
    let mut login = build_login_ack();
    login.extend_from_slice(&build_done_token(0));
    write_packet(&mut socket, PacketType::TabularResult, &login).await?;

    let mut stalled = false;

    while let Some((packet_type, body)) = read_message(&mut socket).await? {
        match PacketType::try_from(packet_type) {
            Ok(PacketType::SqlBatch) => {
                let sql = parse_sql_batch(&body)
                    .unwrap_or_default()
                    .to_ascii_uppercase();

                if !stalled && behavior.stalls() && sql.contains(&stall_marker) {
                    socket.write_all(&partial_result()).await?;
                    stalled = true;
                    continue;
                }

                if behavior == Behavior::Blackhole {
                    // Leave the request unanswered, but keep reading so a
                    // client-side timeout can still settle its ATTENTION.
                    continue;
                }

                let response = build_query_result(&QueryResponse::select_one());
                socket.write_all(&response).await?;
            }
            Ok(PacketType::Attention) if stalled => {
                if behavior.acknowledges_attention() {
                    socket.write_all(&build_attention_ack_packet()).await?;
                } else {
                    // Simulate a peer that cannot be resynchronized.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    return Ok(());
                }
            }
            Ok(PacketType::Attention) if behavior == Behavior::Blackhole => {
                // Let a timed-out request settle its cancellation instead of
                // spending the transport's attention timeout too.
                socket.write_all(&build_attention_ack_packet()).await?;
            }
            _ => {}
        }
    }

    Ok(())
}

/// Reads one TDS message, joining its packets until the end-of-message flag.
async fn read_message(socket: &mut TcpStream) -> std::io::Result<Option<(u8, Vec<u8>)>> {
    let mut body = Vec::new();

    loop {
        let mut header = [0u8; PACKET_HEADER_SIZE];
        match socket.read_exact(&mut header).await {
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        }

        let length = u16::from_be_bytes([header[2], header[3]]) as usize;
        if length < PACKET_HEADER_SIZE {
            return Ok(None);
        }

        let status = header[1];
        let mut payload = vec![0u8; length - PACKET_HEADER_SIZE];
        socket.read_exact(&mut payload).await?;
        body.extend_from_slice(&payload);

        if status & 0x01 != 0 {
            return Ok(Some((header[0], body)));
        }
    }
}

async fn write_packet(
    socket: &mut TcpStream,
    packet_type: PacketType,
    body: &[u8],
) -> std::io::Result<()> {
    let mut packet = BytesMut::with_capacity(PACKET_HEADER_SIZE + body.len());
    PacketHeader::new(
        packet_type,
        u16::try_from(PACKET_HEADER_SIZE + body.len()).expect("packet fits in u16"),
        1,
    )
    .write(&mut packet);
    packet.extend_from_slice(body);
    socket.write_all(&packet).await
}

/// Builds a result set with one row but without its terminal `DONE`.
///
/// The client positions on the column metadata and can read the row, but the
/// batch remains open because the response never ends.
fn partial_result() -> Vec<u8> {
    let response = QueryResponse::new(
        vec![ColumnDefinition::new("id", SqlDataType::Int)],
        vec![Row::new(vec![ColumnValue::Int(1)])],
    );

    let mut packet = build_query_result(&response);
    const DONE_LEN: usize = 13;
    let done_at = packet.len() - DONE_LEN;
    assert_eq!(
        packet[done_at], 0xFD,
        "expected the scripted response to end in a DONE token"
    );

    packet.truncate(done_at);
    let length = u16::try_from(packet.len()).expect("partial response fits in u16");
    packet[2..4].copy_from_slice(&length.to_be_bytes());
    packet.to_vec()
}

/// A peer that never answers must not hold `ping` open.
#[tokio::test]
async fn ping_is_bounded_when_the_server_never_answers() {
    let server = FakeServer::start(Behavior::Blackhole, "unused").await;
    let mut conn = MssqlConnection::connect(&server.url())
        .await
        .expect("connect to fake server");

    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(10), conn.ping()).await;
    let elapsed = started.elapsed();

    assert!(result.is_ok(), "ping exceeded its own timeout");
    assert!(
        result.unwrap().is_err(),
        "ping should fail against a black-holed peer"
    );
    assert!(
        elapsed >= Duration::from_secs(4),
        "ping returned before its deadline: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "ping took too long to time out: {elapsed:?}"
    );
}

/// Dropping a stream that is still streaming sends ATTENTION and leaves the
/// connection reusable.
#[tokio::test]
async fn dropped_stream_is_cancelled_before_ping() {
    let server = FakeServer::start(Behavior::StallThenAck, "SELECT id FROM stall_once").await;
    let mut conn = MssqlConnection::connect(&server.url())
        .await
        .expect("connect to fake server");

    {
        let mut stream = (&mut conn).fetch_many(query("SELECT id FROM stall_once"));
        let first = stream
            .next()
            .await
            .expect("stream ended before the first row")
            .expect("stream failed");
        assert!(matches!(first, Either::Right(_)), "expected a row");
    }

    let started = Instant::now();
    let ping = tokio::time::timeout(Duration::from_secs(10), conn.ping()).await;
    assert!(
        matches!(ping, Ok(Ok(()))),
        "ping after cancellation failed: {ping:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "cancellation took too long: {:?}",
        started.elapsed()
    );
}

/// If the server ignores ATTENTION, the pool must discard the connection and
/// replace it instead of waiting for the abandoned query to finish.
#[tokio::test]
async fn unacknowledged_cancel_discards_the_connection() {
    let server = FakeServer::start(Behavior::StallThenIgnore, "SELECT id FROM stall_once").await;
    let pool = MssqlPoolOptions::new()
        .max_connections(1)
        .connect(&server.url())
        .await
        .expect("create pool");

    {
        let mut conn = pool.acquire().await.expect("acquire connection");
        let mut stream = (&mut *conn).fetch_many(query("SELECT id FROM stall_once"));
        let first = stream
            .next()
            .await
            .expect("stream ended before the first row")
            .expect("stream failed");
        assert!(matches!(first, Either::Right(_)), "expected a row");
        drop(stream);
        // `conn` drops here; returning it to the pool runs the bounded ping in
        // the background.
    }

    let started = Instant::now();
    let acquired = tokio::time::timeout(Duration::from_secs(15), pool.acquire()).await;
    assert!(acquired.is_ok(), "pool slot was never released");

    let acquired = acquired.unwrap();
    assert!(
        acquired.is_ok(),
        "pool failed to replace the discarded connection: {:?}",
        acquired.err()
    );
    assert!(
        started.elapsed() < Duration::from_secs(12),
        "pool took too long to replace the connection: {:?}",
        started.elapsed()
    );
    assert!(
        server.connection_count() >= 2,
        "the connection that ignored cancellation was reused"
    );

    let value: i32 = query_scalar("SELECT 1")
        .fetch_one(&mut *acquired.unwrap())
        .await
        .expect("replacement connection should work");
    assert_eq!(value, 1);
}

/// `command_timeout` bounds the query itself, even when the server never
/// answers.
#[tokio::test]
async fn command_timeout_bounds_a_black_holed_query() {
    let server = FakeServer::start(Behavior::Blackhole, "unused").await;
    let url = format!("{}&command_timeout=1", server.url());
    let mut conn = MssqlConnection::connect(&url)
        .await
        .expect("connect to fake server");

    let started = Instant::now();
    let result: Result<i32, _> = tokio::time::timeout(
        Duration::from_secs(10),
        query_scalar("SELECT 1").fetch_one(&mut conn),
    )
    .await
    .expect("query exceeded the outer test timeout");

    assert!(result.is_err(), "black-holed query should fail");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "command_timeout did not bound the query: {:?}",
        started.elapsed()
    );
}
