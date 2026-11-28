use minecraft_protocol::prelude::{
    BinaryWriter, BinaryWriterError, EncodePacket, Identifiable, ProtocolVersion,
};
use std::fmt::Display;
use std::sync::{Arc, OnceLock};
use thiserror::Error;

/// An encoded packet (ID followed by its body), cheap to clone and share.
///
/// Clones share the same allocation, so a packet encoded once can be fanned
/// out to many connections. When compression is enabled the compressed form is
/// also computed at most once per packet and shared by every clone (see
/// [`RawPacket::compressed_payload`]), so broadcasting or replaying a cached
/// packet does not deflate it again for each recipient.
#[derive(Clone, Debug, Default)]
pub struct RawPacket {
    inner: Arc<RawPacketInner>,
}

#[derive(Debug, Default)]
struct RawPacketInner {
    data: Box<[u8]>,
    compressed: OnceLock<CompressedPayload>,
}

/// The compressed body of a packet frame: the `Data Length` VarInt followed by
/// the zlib stream, tagged with the settings it was produced with.
#[derive(Debug)]
struct CompressedPayload {
    threshold: usize,
    level: u32,
    bytes: Box<[u8]>,
}

#[derive(Error, Debug)]
pub enum RawPacketError {
    #[error("invalid packet length")]
    InvalidPacketLength,
    #[error("failed to encode packet {id} for version {version}")]
    EncodePacket { id: u8, version: i32 },
}

impl RawPacket {
    /// Creates a raw packet, containing its ID and associated data.
    /// The data vector must not be length padded.
    pub fn new(data: Vec<u8>) -> Result<Self, RawPacketError> {
        if data.is_empty() {
            Err(RawPacketError::InvalidPacketLength)
        } else {
            Ok(Self::from_boxed(data.into_boxed_slice()))
        }
    }

    fn from_boxed(data: Box<[u8]>) -> Self {
        Self {
            inner: Arc::new(RawPacketInner {
                data,
                compressed: OnceLock::new(),
            }),
        }
    }

    pub fn from_bytes(packet_id: u8, bytes: &[u8]) -> Self {
        let mut data = Vec::with_capacity(bytes.len() + 1);
        data.push(packet_id);
        data.extend_from_slice(bytes);
        Self::from_boxed(data.into_boxed_slice())
    }

    pub fn from_packet_bytes(data: Vec<u8>) -> Self {
        Self::from_boxed(data.into_boxed_slice())
    }

    /// Creates a new raw packet from a serializable packet struct.
    pub fn from_packet<T>(
        packet_id: u8,
        version_number: i32,
        packet: &T,
    ) -> Result<Self, BinaryWriterError>
    where
        T: EncodePacket + Identifiable,
    {
        let mut writer = BinaryWriter::with_capacity(128);
        writer.write(&packet_id)?;
        packet.encode(&mut writer, ProtocolVersion::from(version_number))?;

        let data = writer.into_inner();
        Ok(Self::from_boxed(data.into_boxed_slice()))
    }

    pub fn size(&self) -> usize {
        self.inner.data.len()
    }

    pub fn packet_id(&self) -> Option<u8> {
        self.inner.data.first().copied()
    }

    pub fn data(&self) -> &[u8] {
        if self.inner.data.is_empty() {
            &[]
        } else {
            &self.inner.data[1..]
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.inner.data
    }

    /// Returns the compressed frame body (`Data Length` VarInt + zlib data) for
    /// these compression settings, computing it with `compress` on first use and
    /// sharing it with every clone of this packet afterwards.
    ///
    /// Compression settings are server-wide, so in practice every caller asks
    /// for the same settings; should they ever differ from the cached ones the
    /// payload is recomputed without being cached.
    pub(crate) fn compressed_payload<E>(
        &self,
        threshold: usize,
        level: u32,
        compress: impl FnOnce(&[u8]) -> Result<Vec<u8>, E>,
    ) -> Result<CompressedBytes<'_>, E> {
        if let Some(cached) = self.inner.compressed.get() {
            if cached.threshold == threshold && cached.level == level {
                return Ok(CompressedBytes::Shared(&cached.bytes));
            }
            return compress(&self.inner.data).map(CompressedBytes::Owned);
        }
        let mut computed = Some(compress(&self.inner.data)?.into_boxed_slice());
        let cached = self.inner.compressed.get_or_init(|| CompressedPayload {
            threshold,
            level,
            bytes: computed.take().unwrap_or_default(),
        });
        if cached.threshold == threshold && cached.level == level {
            Ok(CompressedBytes::Shared(&cached.bytes))
        } else {
            // Another clone raced us with different settings; ours was not
            // stored, so hand it back directly.
            Ok(CompressedBytes::Owned(
                computed.map(Vec::from).unwrap_or_default(),
            ))
        }
    }
}

/// A compressed frame body, either shared from the packet's cache or freshly
/// computed.
pub(crate) enum CompressedBytes<'a> {
    Shared(&'a [u8]),
    Owned(Vec<u8>),
}

impl CompressedBytes<'_> {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            Self::Shared(bytes) => bytes,
            Self::Owned(bytes) => bytes,
        }
    }
}

impl Display for RawPacket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for byte in self.data() {
            write!(f, "{byte:02X} ")?;
        }
        Ok(())
    }
}
