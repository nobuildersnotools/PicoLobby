use crate::server::client_state::ClientState;
use crate::server::controllable_interval::ControllableInterval;
use minecraft_protocol::prelude::ProtocolVersion;
use net::packet_stream::{PacketStream, PacketStreamError};
use net::raw_packet::RawPacket;
use std::ops::Add;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio::time::Instant;

/// Maximum time a single packet write (including the socket flush) may take
/// before the client is treated as unresponsive. The connection's read side has
/// its own idle timeout, but writes happen inside select-arm bodies, outside that
/// timeout. Without this cap a client that stops reading — directly, or via TCP
/// backpressure propagated through a proxy — parks the write future forever,
/// leaking the task, socket, connection permit, and lobby session. The resulting
/// `TimedOut` error is treated as a disconnect by the connection loop.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn with_write_timeout(
    write: impl Future<Output = Result<(), PacketStreamError>>,
) -> Result<(), PacketStreamError> {
    match tokio::time::timeout(WRITE_TIMEOUT, write).await {
        Ok(result) => result,
        Err(_elapsed) => Err(PacketStreamError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "timed out writing packet to client",
        ))),
    }
}

pub struct ClientData {
    client_state: Mutex<ClientState>,
    packet_stream: Mutex<PacketStream<TcpStream>>,
    interval: Mutex<ControllableInterval>,
}

impl ClientData {
    pub fn new(socket: TcpStream) -> Self {
        let client_state = ClientState::default();
        let packet_stream = PacketStream::new(socket);
        let interval = ControllableInterval::new();

        Self {
            client_state: Mutex::new(client_state),
            packet_stream: Mutex::new(packet_stream),
            interval: Mutex::new(interval),
        }
    }

    // Client state

    #[inline]
    pub async fn client(&self) -> tokio::sync::MutexGuard<'_, ClientState> {
        self.client_state.lock().await
    }

    pub async fn protocol_version(&self) -> ProtocolVersion {
        self.client().await.protocol_version()
    }

    // Stream

    pub async fn stream(&self) -> tokio::sync::MutexGuard<'_, PacketStream<TcpStream>> {
        self.packet_stream.lock().await
    }

    /// Writes a packet and flushes it, together with anything queued before it.
    pub async fn write_packet(&self, raw_packet: RawPacket) -> Result<(), PacketStreamError> {
        let mut stream = self.stream().await;
        with_write_timeout(stream.write_packet(raw_packet)).await
    }

    /// Queues a packet without flushing. Frames are coalesced so a batch costs
    /// one socket write instead of one per packet; call [`Self::flush`] once the
    /// batch is complete.
    pub async fn queue_packet(&self, raw_packet: &RawPacket) -> Result<(), PacketStreamError> {
        let mut stream = self.stream().await;
        with_write_timeout(stream.queue_packet(raw_packet)).await
    }

    /// Queues several packets under a single stream lock, then flushes.
    pub async fn write_packets(
        &self,
        raw_packets: impl IntoIterator<Item = RawPacket>,
    ) -> Result<(), PacketStreamError> {
        let mut stream = self.stream().await;
        with_write_timeout(async {
            for raw_packet in raw_packets {
                stream.queue_packet(&raw_packet).await?;
            }
            stream.flush().await
        })
        .await
    }

    pub async fn flush(&self) -> Result<(), PacketStreamError> {
        let mut stream = self.stream().await;
        with_write_timeout(stream.flush()).await
    }

    pub async fn read_packet(&self) -> Result<RawPacket, PacketStreamError> {
        self.stream().await.read_packet().await
    }

    pub async fn shutdown(&self) -> Result<(), PacketStreamError> {
        let mut stream = self.stream().await;
        // Best effort: deliver anything still queued before closing.
        let _ = with_write_timeout(stream.flush()).await;
        stream.get_stream().shutdown().await?;
        drop(stream);
        self.interval().await.clear_interval().await;
        Ok(())
    }

    // Keep alive

    /// Arms the keep-alive timer once the client is ready for it. `modern_period`
    /// is only awaited when the timer actually needs arming.
    pub async fn enable_keep_alive_if_needed(&self, modern_period: impl Future<Output = Duration>) {
        if self.client().await.should_enable_keep_alive() {
            if self
                .protocol_version()
                .await
                .is_before_inclusive(ProtocolVersion::V1_7_6)
            {
                let start = Instant::now().add(Duration::from_secs(2));
                let period = Duration::from_secs(2);
                self.interval().await.set_interval_at(start, period).await;
            } else {
                let period = modern_period.await;
                self.interval().await.set_interval(period).await;
            }
            self.client().await.set_keep_alive_enabled();
        }
    }

    pub async fn keep_alive_tick(&self) {
        self.interval().await.tick().await;
    }

    #[inline]
    async fn interval(&self) -> tokio::sync::MutexGuard<'_, ControllableInterval> {
        self.interval.lock().await
    }
}
