use crate::get_packet_length::{MAXIMUM_PACKET_LENGTH, PacketLengthParseError, get_packet_length};
use crate::raw_packet::RawPacket;
use flate2::read::ZlibDecoder;
use flate2::{Compress, Compression, FlushCompress, Status};
use minecraft_protocol::prelude::*;
use std::cell::RefCell;
use std::io::{self, Read};
use std::num::TryFromIntError;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Outbound bytes are coalesced into one buffer and written with a single
/// syscall. Once the buffer reaches this size it is written out immediately so
/// a long batch (e.g. the join burst) streams instead of accumulating.
const WRITE_BUFFER_FLUSH_THRESHOLD: usize = 16 * 1024;

/// Payloads at least this large are written straight from the packet instead of
/// being copied into the write buffer first.
const DIRECT_WRITE_THRESHOLD: usize = 4 * 1024;

/// Buffers that grew past this size during a burst are released once drained so
/// idle connections do not pin burst-sized allocations.
const RETAINED_BUFFER_CAPACITY: usize = 8 * 1024;

/// Minimum free space requested from the socket per read.
const READ_CHUNK: usize = 4 * 1024;

/// Upper bound of a frame header: a 5-byte VarInt packet length.
const MAX_VAR_INT_LENGTH: usize = 5;

struct CompressionSettings {
    threshold: usize,
    level: u32,
}

thread_local! {
    /// One reusable deflate state per worker thread. A deflate state is a few
    /// hundred KB, so allocating one per packet is slow and keeping one per
    /// connection would cost that much memory per player. Compression never
    /// spans an `.await`, so the thread-local is never borrowed re-entrantly.
    static COMPRESSOR: RefCell<Option<(u32, Compress)>> = const { RefCell::new(None) };
}

fn with_compressor<T>(level: u32, f: impl FnOnce(&mut Compress) -> T) -> T {
    COMPRESSOR.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot
            .as_ref()
            .is_none_or(|(cached_level, _)| *cached_level != level)
        {
            *slot = Some((level, Compress::new(Compression::new(level), true)));
        }
        let (_, compressor) = slot.as_mut().expect("compressor was just initialised");
        f(compressor)
    })
}

pub struct PacketStream<Stream>
where
    Stream: AsyncWrite + AsyncRead + Unpin,
{
    stream: Stream,
    compression_settings: Option<CompressionSettings>,
    /// Bytes received but not yet consumed as a packet. Keeping partial frames
    /// here (rather than in a future's locals) makes [`Self::read_packet`]
    /// cancel-safe.
    read_buffer: Vec<u8>,
    /// Start of the unconsumed region of `read_buffer`.
    read_offset: usize,
    /// Frames queued by [`Self::queue_packet`] and not yet written.
    write_buffer: Vec<u8>,
}

impl<Stream> PacketStream<Stream>
where
    Stream: AsyncWrite + AsyncRead + Unpin,
{
    /// Creates a new `PacketStream` without compression.
    pub const fn new(stream: Stream) -> Self {
        Self {
            stream,
            compression_settings: None,
            read_buffer: Vec::new(),
            read_offset: 0,
            write_buffer: Vec::new(),
        }
    }

    /// Enables compression for packets with a payload size greater than or
    /// equal to `threshold`.
    pub fn set_compression(&mut self, threshold: usize, level: u32) {
        let level = level.clamp(0, 9);
        self.compression_settings = Some(CompressionSettings { threshold, level });
    }

    /// Reads a single packet from the stream, handling decompression if enabled.
    ///
    /// This method is cancel-safe: if the future is dropped before completing
    /// (e.g. another `tokio::select!` branch wins), any bytes already received
    /// stay buffered and the next call resumes from them.
    pub async fn read_packet(&mut self) -> Result<RawPacket, PacketStreamError> {
        loop {
            if let Some(packet) = self.try_take_buffered_packet()? {
                return Ok(packet);
            }
            self.fill_read_buffer().await?;
        }
    }

    /// Writes a single packet and flushes it (and anything queued before it).
    pub async fn write_packet(&mut self, packet: RawPacket) -> Result<(), PacketStreamError> {
        self.queue_packet(&packet).await?;
        self.flush().await
    }

    /// Queues a packet for writing, handling compression if enabled.
    ///
    /// Small frames are coalesced in memory; call [`Self::flush`] to make sure
    /// they reach the socket. The buffer is written out on its own once it
    /// grows large, so queueing a long batch does not accumulate it all.
    pub async fn queue_packet(&mut self, packet: &RawPacket) -> Result<(), PacketStreamError> {
        let packet_length = packet.size();
        if packet_length > MAXIMUM_PACKET_LENGTH {
            return Err(PacketLengthParseError::PacketTooLarge.into());
        }

        match self.compression_settings.as_ref() {
            None => {
                write_var_int(&mut self.write_buffer, packet_length)?;
                self.queue_payload(packet.bytes()).await?;
            }
            Some(settings) if packet_length < settings.threshold => {
                // Data Length 0 marks an uncompressed packet.
                write_var_int(&mut self.write_buffer, packet_length + 1)?;
                self.write_buffer.push(0);
                self.queue_payload(packet.bytes()).await?;
            }
            Some(settings) => {
                let level = settings.level;
                let payload = packet.compressed_payload(settings.threshold, level, |data| {
                    with_compressor(level, |compressor| compress_payload(compressor, data))
                })?;
                write_var_int(&mut self.write_buffer, payload.as_slice().len())?;
                // Borrow juggling: the payload borrows `packet`, not `self`.
                let payload_bytes = payload.as_slice();
                if payload_bytes.len() >= DIRECT_WRITE_THRESHOLD {
                    self.write_out_buffer().await?;
                    self.stream.write_all(payload_bytes).await?;
                } else {
                    self.write_buffer.extend_from_slice(payload_bytes);
                    if self.write_buffer.len() >= WRITE_BUFFER_FLUSH_THRESHOLD {
                        self.write_out_buffer().await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Writes every queued frame to the socket and flushes it.
    pub async fn flush(&mut self) -> Result<(), PacketStreamError> {
        self.write_out_buffer().await?;
        self.stream.flush().await?;
        if self.write_buffer.capacity() > RETAINED_BUFFER_CAPACITY {
            self.write_buffer = Vec::new();
        }
        Ok(())
    }

    /// Gets a mutable reference to the underlying stream.
    pub const fn get_stream(&mut self) -> &mut Stream {
        &mut self.stream
    }

    async fn queue_payload(&mut self, payload: &[u8]) -> Result<(), PacketStreamError> {
        if payload.len() >= DIRECT_WRITE_THRESHOLD {
            self.write_out_buffer().await?;
            self.stream.write_all(payload).await?;
        } else {
            self.write_buffer.extend_from_slice(payload);
            if self.write_buffer.len() >= WRITE_BUFFER_FLUSH_THRESHOLD {
                self.write_out_buffer().await?;
            }
        }
        Ok(())
    }

    async fn write_out_buffer(&mut self) -> Result<(), PacketStreamError> {
        if !self.write_buffer.is_empty() {
            self.stream.write_all(&self.write_buffer).await?;
            self.write_buffer.clear();
        }
        Ok(())
    }

    /// Reads more bytes from the socket into the read buffer. Cancel-safe:
    /// `read_buf` either completes having appended data or appends nothing.
    async fn fill_read_buffer(&mut self) -> Result<(), PacketStreamError> {
        if self.read_offset > 0 {
            self.read_buffer.drain(..self.read_offset);
            self.read_offset = 0;
        }
        if self.read_buffer.is_empty() && self.read_buffer.capacity() > RETAINED_BUFFER_CAPACITY {
            self.read_buffer = Vec::new();
        }
        self.read_buffer.reserve(READ_CHUNK);
        let read = self.stream.read_buf(&mut self.read_buffer).await?;
        if read == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        Ok(())
    }

    /// Parses one complete frame from the read buffer, if one is available.
    fn try_take_buffered_packet(&mut self) -> Result<Option<RawPacket>, PacketStreamError> {
        let available = &self.read_buffer[self.read_offset..];
        let Some((packet_length, header_length)) = parse_frame_length(available)? else {
            return Ok(None);
        };
        let frame_end = header_length + packet_length;
        if available.len() < frame_end {
            // Make sure one read can complete a large frame.
            self.read_buffer.reserve(frame_end - available.len());
            return Ok(None);
        }

        let frame = &available[header_length..frame_end];
        let packet = if self.compression_settings.is_some() {
            decode_compressed_frame(frame)?
        } else {
            RawPacket::new(frame.to_vec()).map_err(|_| PacketStreamError::MissingPacketId)?
        };

        self.read_offset += frame_end;
        if self.read_offset == self.read_buffer.len() {
            self.read_buffer.clear();
            self.read_offset = 0;
        }
        Ok(Some(packet))
    }
}

/// Parses the frame's VarInt length prefix. Returns `None` while more bytes are
/// needed, otherwise the packet length and the prefix size.
fn parse_frame_length(bytes: &[u8]) -> Result<Option<(usize, usize)>, PacketStreamError> {
    let header = &bytes[..bytes.len().min(MAX_VAR_INT_LENGTH)];
    let Some(header_length) = header
        .iter()
        .position(|byte| byte & 0x80 == 0)
        .map(|i| i + 1)
    else {
        if header.len() == MAX_VAR_INT_LENGTH {
            return Err(PacketLengthParseError::VarIntTooLong.into());
        }
        return Ok(None);
    };

    let packet_length = get_packet_length(&header[..header_length]).map_err(|err| match err {
        PacketLengthParseError::PacketTooLarge => PacketStreamError::PacketTooLarge {
            size: MAXIMUM_PACKET_LENGTH + 1,
            max: MAXIMUM_PACKET_LENGTH,
        },
        other => other.into(),
    })?;
    if packet_length == 0 {
        return Err(PacketStreamError::ZeroLengthPacket);
    }
    Ok(Some((packet_length, header_length)))
}

fn decode_compressed_frame(frame: &[u8]) -> Result<RawPacket, PacketStreamError> {
    let mut reader = BinaryReader::new(frame);
    let data_length = usize::try_from(reader.read::<VarInt>()?.inner())?;
    // The declared uncompressed size must fit within the protocol maximum.
    // Without this a tiny compressed packet could claim a multi-gigabyte
    // size and force a huge allocation / decompression.
    if data_length > MAXIMUM_PACKET_LENGTH {
        return Err(PacketStreamError::PacketTooLarge {
            size: data_length,
            max: MAXIMUM_PACKET_LENGTH,
        });
    }
    let payload_bytes = reader.remaining_bytes()?;

    let packet_data = if data_length > 0 {
        decompress_data(&payload_bytes, data_length)?
    } else {
        // Data length of 0 means the packet is not compressed.
        payload_bytes
    };

    RawPacket::new(packet_data).map_err(|_| PacketStreamError::MissingPacketId)
}

fn write_var_int(buffer: &mut Vec<u8>, value: usize) -> Result<(), PacketStreamError> {
    let mut value = u32::try_from(value)?;
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        if value == 0 {
            buffer.push(byte);
            return Ok(());
        }
        buffer.push(byte | 0x80);
    }
}

/// Builds a compressed frame body: the uncompressed `Data Length` VarInt
/// followed by the zlib stream, reusing `compressor`'s state allocation.
fn compress_payload(compressor: &mut Compress, data: &[u8]) -> Result<Vec<u8>, PacketStreamError> {
    let mut output = Vec::with_capacity(data.len() / 2 + 64);
    write_var_int(&mut output, data.len())?;
    compress_into(compressor, data, &mut output)?;
    Ok(output)
}

fn compress_into(compressor: &mut Compress, data: &[u8], output: &mut Vec<u8>) -> io::Result<()> {
    compressor.reset();
    loop {
        let consumed = usize::try_from(compressor.total_in()).unwrap_or(usize::MAX);
        let input = data.get(consumed..).unwrap_or_default();
        if output.capacity() - output.len() < 64 {
            output.reserve(output.capacity().max(256));
        }
        let status = compressor
            .compress_vec(input, output, FlushCompress::Finish)
            .map_err(io::Error::other)?;
        if status == Status::StreamEnd {
            return Ok(());
        }
    }
}

#[derive(Error, Debug)]
pub enum PacketStreamError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    LengthParse(#[from] PacketLengthParseError),
    #[error("received a packet with length 0")]
    ZeroLengthPacket,
    #[error("received packet with length {size} which exceeds the maximum of {max}")]
    PacketTooLarge { size: usize, max: usize },
    #[error("packet is missing a packet ID")]
    MissingPacketId,
    #[error(transparent)]
    BinaryReader(#[from] BinaryReaderError),
    #[error("failed to decompress packet data: {0}")]
    DecompressionIo(#[source] io::Error),
    #[error("decompressed size mismatch: expected {expected}, got {actual}")]
    DecompressionSizeMismatch { expected: usize, actual: usize },
    #[error(transparent)]
    TryFromInt(#[from] TryFromIntError),
}

#[cfg(test)]
fn compress_data(data: &[u8], compression_level: Compression) -> io::Result<Vec<u8>> {
    let mut compressor = Compress::new(compression_level, true);
    let mut output = Vec::new();
    compress_into(&mut compressor, data, &mut output)?;
    Ok(output)
}

fn decompress_data(
    compressed_data: &[u8],
    uncompressed_size: usize,
) -> Result<Vec<u8>, PacketStreamError> {
    // Inflate at most one byte beyond the declared size. A zlib bomb whose real
    // output exceeds `uncompressed_size` then trips the size-mismatch check below
    // instead of inflating without bound into memory. `uncompressed_size` is
    // already capped to `MAXIMUM_PACKET_LENGTH` by the caller.
    let inflate_limit = u64::try_from(uncompressed_size)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    let mut decoder = ZlibDecoder::new(compressed_data).take(inflate_limit);
    let mut decompressed_data = Vec::with_capacity(uncompressed_size);

    decoder
        .read_to_end(&mut decompressed_data)
        .map_err(PacketStreamError::DecompressionIo)?;

    if decompressed_data.len() != uncompressed_size {
        return Err(PacketStreamError::DecompressionSizeMismatch {
            expected: uncompressed_size,
            actual: decompressed_data.len(),
        });
    }

    Ok(decompressed_data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // Uncompressed Read Tests

    #[tokio::test]
    async fn test_read_simple_packet() {
        // Given
        let reader = tokio_test::io::Builder::new().read(&[1, 42]).build();
        let mut packet_stream = PacketStream::new(reader);

        // When
        let packet = packet_stream.read_packet().await.unwrap();

        // Then
        assert_eq!(packet.packet_id(), Some(42));
        assert_eq!(packet.size(), 1);
    }

    #[tokio::test]
    async fn test_read_zero_length_packet() {
        // Given
        let reader = tokio_test::io::Builder::new().read(&[0]).build();
        let mut packet_stream = PacketStream::new(reader);

        // When
        let result = packet_stream.read_packet().await;

        // Then
        assert!(matches!(result, Err(PacketStreamError::ZeroLengthPacket)));
    }

    #[tokio::test]
    async fn test_read_eof() {
        // Given
        let reader = tokio_test::io::Builder::new().read(&[2, 10]).build(); // Length 2, but only 1 byte follows
        let mut packet_stream = PacketStream::new(reader);

        // When
        let result = packet_stream.read_packet().await;

        // Then
        assert!(matches!(result, Err(PacketStreamError::Io(_))));
    }

    #[tokio::test]
    async fn test_slow_read_packet() {
        // Given
        let reader = tokio_test::io::Builder::new()
            .read(&[2])
            .wait(Duration::from_millis(10))
            .read(&[42])
            .wait(Duration::from_millis(10))
            .read(&[84])
            .build();
        let mut packet_stream = PacketStream::new(reader);

        // When
        let packet = packet_stream.read_packet().await.unwrap();

        // Then
        assert_eq!(packet.packet_id(), Some(42));
        assert_eq!(packet.data(), &[84]);
    }

    #[tokio::test]
    async fn test_two_packets() {
        // Given
        let reader = tokio_test::io::Builder::new()
            .read(&[1, 42])
            .read(&[2, 80, 84])
            .build();
        let mut packet_stream = PacketStream::new(reader);

        // When
        let packet_1 = packet_stream.read_packet().await.unwrap();
        let packet_2 = packet_stream.read_packet().await.unwrap();

        // Then
        assert_eq!(packet_1.packet_id(), Some(42));
        assert_eq!(packet_2.packet_id(), Some(80));
        assert_eq!(packet_2.data(), &[84]);
    }

    // Uncompressed Write Tests

    #[test]
    fn decompress_roundtrip_ok() {
        let original = b"hello world".repeat(50);
        let compressed = compress_data(&original, Compression::new(6)).unwrap();
        let out = decompress_data(&compressed, original.len()).unwrap();
        assert_eq!(out, original);
    }

    #[test]
    fn decompress_rejects_understated_size_bomb() {
        // Compresses to a small payload but inflates far past the declared size.
        let original = vec![0u8; 10_000];
        let compressed = compress_data(&original, Compression::new(9)).unwrap();
        // A bomb lies about its uncompressed size; the inflate cap + mismatch
        // check must reject it rather than inflating unbounded.
        let result = decompress_data(&compressed, 10);
        assert!(matches!(
            result,
            Err(PacketStreamError::DecompressionSizeMismatch { .. })
        ));
    }

    #[tokio::test]
    async fn test_write_simple_packet() {
        // Given
        let packet = RawPacket::new(vec![42, 84]).unwrap();
        let expected_bytes = vec![2, 42, 84]; // Length, ID, Data
        let stream = tokio_test::io::Builder::new()
            .write(&expected_bytes)
            .build();
        let mut packet_stream = PacketStream::new(stream);

        // When / Then
        packet_stream.write_packet(packet).await.unwrap();
    }

    #[tokio::test]
    async fn read_is_cancel_safe_mid_packet() {
        // Given a packet whose second half arrives late
        let (mut client, server) = tokio::io::duplex(64);
        let mut packet_stream = PacketStream::new(server);
        client.write_all(&[3, 42]).await.unwrap();

        // When a read is cancelled while the packet is incomplete
        let cancelled =
            tokio::time::timeout(Duration::from_millis(20), packet_stream.read_packet()).await;
        assert!(cancelled.is_err(), "read should still be pending");
        client.write_all(&[1, 2]).await.unwrap();

        // Then the next read resumes with the bytes received before cancellation
        let packet = packet_stream.read_packet().await.unwrap();
        assert_eq!(packet.packet_id(), Some(42));
        assert_eq!(packet.data(), &[1, 2]);
    }

    #[tokio::test]
    async fn read_multiple_packets_from_one_segment() {
        let reader = tokio_test::io::Builder::new()
            .read(&[1, 42, 2, 80, 84, 0x80])
            .read(&[0x01])
            .read(&[7; 128])
            .build();
        let mut packet_stream = PacketStream::new(reader);

        assert_eq!(
            packet_stream.read_packet().await.unwrap().packet_id(),
            Some(42)
        );
        assert_eq!(packet_stream.read_packet().await.unwrap().data(), &[84]);
        let large = packet_stream.read_packet().await.unwrap();
        assert_eq!(large.size(), 128);
    }

    #[tokio::test]
    async fn rejects_overlong_var_int() {
        let reader = tokio_test::io::Builder::new()
            .read(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x01])
            .build();
        let mut packet_stream = PacketStream::new(reader);
        assert!(packet_stream.read_packet().await.is_err());
    }

    #[tokio::test]
    async fn queued_packets_are_coalesced_into_one_write() {
        let stream = tokio_test::io::Builder::new()
            .write(&[2, 42, 84, 1, 7])
            .build();
        let mut packet_stream = PacketStream::new(stream);

        packet_stream
            .queue_packet(&RawPacket::new(vec![42, 84]).unwrap())
            .await
            .unwrap();
        packet_stream
            .queue_packet(&RawPacket::new(vec![7]).unwrap())
            .await
            .unwrap();
        packet_stream.flush().await.unwrap();
    }

    #[tokio::test]
    async fn compressed_round_trip_small_and_large_packets() {
        let (client, server) = tokio::io::duplex(1 << 20);
        let mut writer = PacketStream::new(server);
        let mut reader = PacketStream::new(client);
        writer.set_compression(64, 6);
        reader.set_compression(64, 6);

        let small = RawPacket::new(vec![1, 2, 3]).unwrap();
        let mut large_bytes = vec![9u8];
        large_bytes.extend((0..20_000u32).map(|i| (i % 7) as u8));
        let large = RawPacket::new(large_bytes.clone()).unwrap();

        writer.queue_packet(&small).await.unwrap();
        writer.queue_packet(&large).await.unwrap();
        // Same packet again exercises the shared compressed cache.
        writer.queue_packet(&large.clone()).await.unwrap();
        writer.flush().await.unwrap();

        assert_eq!(reader.read_packet().await.unwrap().bytes(), &[1, 2, 3]);
        assert_eq!(
            reader.read_packet().await.unwrap().bytes(),
            &large_bytes[..]
        );
        assert_eq!(
            reader.read_packet().await.unwrap().bytes(),
            &large_bytes[..]
        );
    }

    #[test]
    fn compressed_payload_is_shared_between_clones() {
        let packet = RawPacket::new(vec![1; 512]).unwrap();
        let clone = packet.clone();
        let mut calls = 0;
        for p in [&packet, &clone] {
            let payload = p
                .compressed_payload(256, 6, |data| {
                    calls += 1;
                    let mut compressor = Compress::new(Compression::new(6), true);
                    compress_payload(&mut compressor, data)
                })
                .unwrap();
            assert!(!payload.as_slice().is_empty());
        }
        assert_eq!(calls, 1);
    }
}
