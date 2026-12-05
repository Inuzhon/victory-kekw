//! Bounded wire format shared by the host and the client.
//!
//! Every datagram is a 24-byte header followed by exactly the payload its
//! kind declares. The decoder treats the bytes as hostile: it checks the
//! magic, the protocol version, the declared length against the datagram, and
//! every string and float before a value reaches the session state. There is
//! no allocation before the length check, and no length is trusted.

use crate::BuildId;
use crate::MAX_PLAYERS;
use std::fmt;

/// Wire version. A session refuses a peer that speaks another one.
pub const PROTOCOL_VERSION: u16 = 1;
/// The IANA-assigned-looking private port the launcher opens by default.
pub const DEFAULT_PORT: u16 = 47820;
/// One datagram never grows past a common LAN MTU with IPv4 and UDP headers.
pub const MAX_DATAGRAM: usize = 1200;
/// Header bytes in front of every payload.
pub const HEADER_LEN: usize = 24;
/// Largest name, in UTF-8 bytes.
pub const MAX_NAME: usize = 24;
/// Largest rejection or leave text, in UTF-8 bytes.
pub const MAX_REASON: usize = 160;
/// Largest payload any message may carry.
pub const MAX_PAYLOAD: usize = MAX_DATAGRAM - HEADER_LEN;

const MAGIC: [u8; 4] = *b"VNET";

/// A player inside one session. Ids are allocated by the host; 1 is reserved
/// for a host that also plays, so a remote client never owns it by accident.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlayerId(pub u16);

impl PlayerId {
    pub const NONE: Self = Self(0);

    pub const fn get(self) -> u16 {
        self.0
    }

    pub const fn is_none(self) -> bool {
        self.0 == 0
    }
}

/// One host run. A late datagram carrying another generation is ignored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

impl SessionId {
    pub const NONE: Self = Self(0);
}

/// Proof that a returning client owns a slot the host kept during its grace
/// period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rejoin {
    pub session: SessionId,
    pub player: PlayerId,
    pub secret: u64,
}

/// One player as the session lists them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayerInfo {
    pub id: PlayerId,
    pub name: String,
}

/// Why the host refused a connection.
pub mod reject {
    pub const BUILD_MISMATCH: u8 = 2;
    pub const SESSION_FULL: u8 = 3;
    pub const BAD_REQUEST: u8 = 4;
    pub const SESSION_EXPIRED: u8 = 5;
}

/// Why a player left. The text is for the player, the code for the mod.
pub mod leave {
    pub const QUIT: u8 = 1;
    pub const TIMEOUT: u8 = 2;
    pub const KICKED: u8 = 3;
    pub const HOST_CLOSED: u8 = 4;
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Message {
    Hello {
        build: BuildId,
        name: String,
        rejoin: Option<Rejoin>,
    },
    Welcome {
        player: PlayerId,
        session: SessionId,
        secret: u64,
        peers: Vec<PlayerInfo>,
    },
    Reject {
        code: u8,
        reason: String,
    },
    Join {
        player: PlayerId,
        name: String,
    },
    Leave {
        player: PlayerId,
        reason: u8,
    },
    Snapshot {
        time_ms: u32,
        flags: u8,
        position: [f32; 3],
        velocity: [f32; 3],
        heading: f32,
    },
    Ack {
        seq: u32,
    },
    Ping {
        nonce: u32,
        time_ms: u32,
    },
    Pong {
        nonce: u32,
        host_ms: u32,
        client_ms: u32,
    },
    Bye {
        reason: u8,
    },
    Vehicle {
        vehicle: u32,
        model: u32,
        generation: u64,
        driver: PlayerId,
        seats: [Option<PlayerId>; 4],
        origin: [f32; 3],
        origin_heading: f32,
        position: [f32; 3],
        velocity: [f32; 3],
        heading: f32,
        time_ms: u32,
    },
}

impl Message {
    fn kind(&self) -> u8 {
        match self {
            Self::Hello { .. } => 1,
            Self::Welcome { .. } => 2,
            Self::Reject { .. } => 3,
            Self::Join { .. } => 4,
            Self::Leave { .. } => 5,
            Self::Snapshot { .. } => 6,
            Self::Ack { .. } => 7,
            Self::Ping { .. } => 8,
            Self::Pong { .. } => 9,
            Self::Bye { .. } => 10,
            Self::Vehicle { .. } => 11,
        }
    }

    fn is_reliable(&self) -> bool {
        matches!(self, Self::Join { .. } | Self::Leave { .. })
    }
}

/// One decoded or to-be-encoded datagram.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Frame {
    pub generation: SessionId,
    pub sender: PlayerId,
    pub seq: u32,
    pub message: Message,
}

impl Frame {
    pub fn reliable(&self) -> bool {
        self.message.is_reliable()
    }

    pub fn encode(&self) -> Result<Vec<u8>, FrameError> {
        let mut payload = Writer::default();
        payload.message(&self.message)?;
        if payload.0.len() > MAX_PAYLOAD {
            return Err(FrameError::PayloadTooLarge(payload.0.len()));
        }
        let mut out = Vec::with_capacity(HEADER_LEN + payload.0.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&PROTOCOL_VERSION.to_le_bytes());
        out.push(self.message.kind());
        out.push(u8::from(self.reliable()));
        out.extend_from_slice(&self.generation.0.to_le_bytes());
        out.extend_from_slice(&self.sender.0.to_le_bytes());
        out.extend_from_slice(&self.seq.to_le_bytes());
        out.extend_from_slice(&(payload.0.len() as u16).to_le_bytes());
        out.extend_from_slice(&payload.0);
        debug_assert_eq!(out.len(), HEADER_LEN + payload.0.len());
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, FrameError> {
        if bytes.len() < HEADER_LEN {
            return Err(FrameError::TooShort(bytes.len()));
        }
        if bytes.len() > MAX_DATAGRAM {
            return Err(FrameError::TooLarge(bytes.len()));
        }
        if bytes[..4] != MAGIC {
            return Err(FrameError::BadMagic);
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != PROTOCOL_VERSION {
            return Err(FrameError::Version(version));
        }
        let mut reader = Reader::new(bytes);
        reader.skip(4 + 2)?;
        let kind = reader.u8()?;
        let _reliable = reader.u8()?;
        let generation = SessionId(reader.u64()?);
        let sender = PlayerId(reader.u16()?);
        let seq = reader.u32()?;
        let payload_len = usize::from(reader.u16()?);
        if bytes.len() != HEADER_LEN + payload_len {
            return Err(FrameError::LengthMismatch {
                declared: payload_len,
                actual: bytes.len().saturating_sub(HEADER_LEN),
            });
        }
        let mut payload = Reader::new(reader.take(payload_len)?);
        let message = Message::parse(kind, &mut payload)?;
        payload.finish()?;
        Ok(Self {
            generation,
            sender,
            seq,
            message,
        })
    }
}

impl Message {
    fn parse(kind: u8, reader: &mut Reader<'_>) -> Result<Self, FrameError> {
        match kind {
            1 => {
                let build = BuildId::from_bytes(reader.array32()?);
                let name = reader.name()?;
                let has_rejoin = reader.u8()?;
                let rejoin = match has_rejoin {
                    0 => None,
                    1 => Some(Rejoin {
                        session: SessionId(reader.u64()?),
                        player: PlayerId(reader.u16()?),
                        secret: reader.u64()?,
                    }),
                    _ => {
                        return Err(FrameError::InvalidValue("rejoin flag must be 0 or 1"));
                    }
                };
                Ok(Self::Hello {
                    build,
                    name,
                    rejoin,
                })
            }
            2 => {
                let player = PlayerId(reader.u16()?);
                let session = SessionId(reader.u64()?);
                let secret = reader.u64()?;
                if player.is_none() {
                    return Err(FrameError::InvalidValue("welcome player id is zero"));
                }
                let count = usize::from(reader.u8()?);
                if count == 0 || count > MAX_PLAYERS {
                    return Err(FrameError::InvalidValue("welcome peer count is out of range"));
                }
                let mut peers = Vec::with_capacity(count);
                for _ in 0..count {
                    let id = PlayerId(reader.u16()?);
                    let name = reader.name()?;
                    if id.is_none() || peers.iter().any(|peer: &PlayerInfo| peer.id == id) {
                        return Err(FrameError::InvalidValue("welcome repeats an invalid player"));
                    }
                    peers.push(PlayerInfo { id, name });
                }
                Ok(Self::Welcome {
                    player,
                    session,
                    secret,
                    peers,
                })
            }
            3 => {
                let code = reader.u8()?;
                let reason = reader.reason()?;
                Ok(Self::Reject { code, reason })
            }
            4 => {
                let player = PlayerId(reader.u16()?);
                let name = reader.name()?;
                if player.is_none() {
                    return Err(FrameError::InvalidValue("join player id is zero"));
                }
                Ok(Self::Join { player, name })
            }
            5 => {
                let player = PlayerId(reader.u16()?);
                let reason = reader.u8()?;
                if player.is_none() {
                    return Err(FrameError::InvalidValue("leave player id is zero"));
                }
                Ok(Self::Leave { player, reason })
            }
            6 => {
                let time_ms = reader.u32()?;
                let flags = reader.u8()?;
                if flags & !0x07 != 0 {
                    return Err(FrameError::InvalidValue("snapshot flags are reserved"));
                }
                let mut position = [0.0f32; 3];
                for value in &mut position {
                    *value = reader.f32()?;
                }
                if !position[0].is_finite()
                    || !position[1].is_finite()
                    || !position[2].is_finite()
                    || position[0].abs() > 20_000.0
                    || position[1].abs() > 20_000.0
                    || position[2].abs() > 5_000.0
                {
                    return Err(FrameError::InvalidValue("snapshot position is outside the world"));
                }
                let mut velocity = [0.0f32; 3];
                for value in &mut velocity {
                    *value = reader.f32()?;
                }
                if velocity.iter().any(|value| !value.is_finite() || value.abs() > 1_000.0) {
                    return Err(FrameError::InvalidValue("snapshot velocity is outside the world"));
                }
                let heading = reader.f32()?;
                if !heading.is_finite() || heading.abs() > 100_000.0 {
                    return Err(FrameError::InvalidValue("snapshot heading is not finite"));
                }
                Ok(Self::Snapshot {
                    time_ms,
                    flags,
                    position,
                    velocity,
                    heading,
                })
            }
            7 => Ok(Self::Ack { seq: reader.u32()? }),
            8 => Ok(Self::Ping {
                nonce: reader.u32()?,
                time_ms: reader.u32()?,
            }),
            9 => Ok(Self::Pong {
                nonce: reader.u32()?,
                host_ms: reader.u32()?,
                client_ms: reader.u32()?,
            }),
            10 => Ok(Self::Bye {
                reason: reader.u8()?,
            }),
            11 => {
                let vehicle = reader.u32()?;
                let model = reader.u32()?;
                let generation = reader.u64()?;
                let driver = PlayerId(reader.u16()?);
                if vehicle == 0 || model == 0 || generation == 0 || driver.is_none() {
                    return Err(FrameError::InvalidValue("vehicle identity is incomplete"));
                }
                let mut seats = [None; 4];
                for seat in &mut seats {
                    let id = reader.u16()?;
                    *seat = (id != 0).then_some(PlayerId(id));
                }
                let mut origin = [0.0f32; 3];
                for value in &mut origin {
                    *value = reader.f32()?;
                }
                let origin_heading = reader.f32()?;
                let mut position = [0.0f32; 3];
                for value in &mut position {
                    *value = reader.f32()?;
                }
                let mut velocity = [0.0f32; 3];
                for value in &mut velocity {
                    *value = reader.f32()?;
                }
                let heading = reader.f32()?;
                let time_ms = reader.u32()?;
                if origin.iter().chain(position.iter()).any(|value| !value.is_finite())
                    || velocity.iter().any(|value| !value.is_finite())
                    || !origin_heading.is_finite()
                    || !heading.is_finite()
                {
                    return Err(FrameError::InvalidValue("vehicle pose is not finite"));
                }

                Ok(Self::Vehicle {
                    vehicle,
                    model,
                    generation,
                    driver,
                    seats,
                    origin,
                    origin_heading,
                    position,
                    velocity,
                    heading,
                    time_ms,
                })
            }
            other => Err(FrameError::BadKind(other)),
        }
    }
}

#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, value: u8) {
        self.0.push(value);
    }

    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn f32(&mut self, value: f32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn name(&mut self, value: &str) -> Result<(), FrameError> {
        let bytes = value.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_NAME {
            return Err(FrameError::FieldTooLong {
                field: "name",
                limit: MAX_NAME,
            });
        }
        self.u8(bytes.len() as u8);
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn reason(&mut self, value: &str) -> Result<(), FrameError> {
        let bytes = value.as_bytes();
        if bytes.is_empty() || bytes.len() > MAX_REASON {
            return Err(FrameError::FieldTooLong {
                field: "reason",
                limit: MAX_REASON,
            });
        }
        self.u16(bytes.len() as u16);
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn message(&mut self, message: &Message) -> Result<(), FrameError> {
        match message {
            Message::Hello {
                build,
                name,
                rejoin,
            } => {
                self.0.extend_from_slice(&build.bytes());
                self.name(name)?;
                match rejoin {
                    Some(rejoin) => {
                        self.u8(1);
                        self.u64(rejoin.session.0);
                        self.u16(rejoin.player.0);
                        self.u64(rejoin.secret);
                    }
                    None => self.u8(0),
                }
            }
            Message::Welcome {
                player,
                session,
                secret,
                peers,
            } => {
                if peers.is_empty() || peers.len() > MAX_PLAYERS {
                    return Err(FrameError::InvalidValue("welcome peer list is empty or too long"));
                }
                self.u16(player.0);
                self.u64(session.0);
                self.u64(*secret);
                self.u8(peers.len() as u8);
                for peer in peers {
                    self.u16(peer.id.0);
                    self.name(&peer.name)?;
                }
            }
            Message::Reject { code, reason } => {
                self.u8(*code);
                self.reason(reason)?;
            }
            Message::Join { player, name } => {
                self.u16(player.0);
                self.name(name)?;
            }
            Message::Leave { player, reason } => {
                self.u16(player.0);
                self.u8(*reason);
            }
            Message::Snapshot {
                time_ms,
                flags,
                position,
                velocity,
                heading,
            } => {
                self.u32(*time_ms);
                self.u8(*flags);
                for value in position {
                    self.f32(*value);
                }
                for value in velocity {
                    self.f32(*value);
                }
                self.f32(*heading);
            }
            Message::Ack { seq } => self.u32(*seq),
            Message::Ping { nonce, time_ms } => {
                self.u32(*nonce);
                self.u32(*time_ms);
            }
            Message::Pong {
                nonce,
                host_ms,
                client_ms,
            } => {
                self.u32(*nonce);
                self.u32(*host_ms);
                self.u32(*client_ms);
            }
            Message::Bye { reason } => self.u8(*reason),
            Message::Vehicle {
                vehicle,
                model,
                generation,
                driver,
                seats,
                origin,
                origin_heading,
                position,
                velocity,
                heading,
                time_ms,
            } => {
                self.u32(*vehicle);
                self.u32(*model);
                self.u64(*generation);
                self.u16(driver.0);
                for seat in seats {
                    self.u16(seat.map_or(0, |player| player.0));
                }
                for value in origin {
                    self.f32(*value);
                }
                self.f32(*origin_heading);
                for value in position {
                    self.f32(*value);
                }
                for value in velocity {
                    self.f32(*value);
                }
                self.f32(*heading);
                self.u32(*time_ms);
            }
        }
        Ok(())
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], FrameError> {
        let end = self.at.checked_add(count).ok_or(FrameError::Malformed("length overflow"))?;
        if end > self.bytes.len() {
            return Err(FrameError::TooShort(self.bytes.len()));
        }
        let slice = &self.bytes[self.at..end];
        self.at = end;
        Ok(slice)
    }

    fn skip(&mut self, count: usize) -> Result<(), FrameError> {
        self.take(count).map(drop)
    }

    fn u8(&mut self) -> Result<u8, FrameError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, FrameError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    fn u32(&mut self) -> Result<u32, FrameError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, FrameError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn f32(&mut self) -> Result<f32, FrameError> {
        Ok(f32::from_bits(self.u32()?))
    }

    fn array32(&mut self) -> Result<[u8; 32], FrameError> {
        let bytes = self.take(32)?;
        let mut array = [0u8; 32];
        array.copy_from_slice(bytes);
        Ok(array)
    }

    fn name(&mut self) -> Result<String, FrameError> {
        let len = usize::from(self.u8()?);
        if len == 0 || len > MAX_NAME {
            return Err(FrameError::FieldTooLong {
                field: "name",
                limit: MAX_NAME,
            });
        }
        let text = std::str::from_utf8(self.take(len)?).map_err(|_| FrameError::Utf8)?;
        if text.chars().any(char::is_control) || text.trim().is_empty() {
            return Err(FrameError::InvalidValue("name is empty or contains control characters"));
        }
        Ok(text.to_string())
    }

    fn reason(&mut self) -> Result<String, FrameError> {
        let len = usize::from(self.u16()?);
        if len == 0 || len > MAX_REASON {
            return Err(FrameError::FieldTooLong {
                field: "reason",
                limit: MAX_REASON,
            });
        }
        let text = std::str::from_utf8(self.take(len)?).map_err(|_| FrameError::Utf8)?;
        if text.chars().any(char::is_control) {
            return Err(FrameError::InvalidValue("reason contains control characters"));
        }
        Ok(text.to_string())
    }

    fn finish(&self) -> Result<(), FrameError> {
        if self.at == self.bytes.len() {
            Ok(())
        } else {
            Err(FrameError::LengthMismatch {
                declared: self.bytes.len(),
                actual: self.at,
            })
        }
    }
}

/// Shorten a display name to the wire limit without splitting a character.
pub(crate) fn sanitize_name(name: &str, fallback: PlayerId) -> String {
    let mut text: String = name
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    text = text.trim().to_string();
    while text.len() > MAX_NAME {
        let mut cut = MAX_NAME;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    if text.is_empty() {
        format!("player{}", fallback.get())
    } else {
        text
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameError {
    TooShort(usize),
    TooLarge(usize),
    BadMagic,
    Version(u16),
    BadKind(u8),
    LengthMismatch { declared: usize, actual: usize },
    PayloadTooLarge(usize),
    FieldTooLong { field: &'static str, limit: usize },
    Malformed(&'static str),
    InvalidValue(&'static str),
    Utf8,
}

impl fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooShort(length) => write!(formatter, "datagram is {length} bytes, shorter than a frame"),
            Self::TooLarge(length) => write!(formatter, "datagram is {length} bytes, above {MAX_DATAGRAM}"),
            Self::BadMagic => formatter.write_str("datagram is not a victory-net frame"),
            Self::Version(version) => write!(formatter, "victory-net protocol {version} is not {PROTOCOL_VERSION}"),
            Self::BadKind(kind) => write!(formatter, "unknown message kind {kind}"),
            Self::LengthMismatch { declared, actual } => {
                write!(formatter, "frame declares {declared} payload bytes, carries {actual}")
            }
            Self::PayloadTooLarge(length) => write!(formatter, "payload is {length} bytes, above {MAX_PAYLOAD}"),
            Self::FieldTooLong { field, limit } => write!(formatter, "{field} is longer than {limit} bytes"),
            Self::Malformed(why) => write!(formatter, "malformed frame: {why}"),
            Self::InvalidValue(why) => write!(formatter, "invalid value: {why}"),
            Self::Utf8 => formatter.write_str("text field is not UTF-8"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Deterministic pseudo-random source for session secrets. Not a cryptography
/// library: it only has to make an id guess uninteresting on a private LAN.
pub(crate) struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(name: &str) -> Frame {
        Frame {
            generation: SessionId(0),
            sender: PlayerId::NONE,
            seq: 0,
            message: Message::Hello {
                build: BuildId::from_bytes([7; 32]),
                name: name.to_string(),
                rejoin: None,
            },
        }
    }

    #[test]
    fn round_trips_every_message() {
        let frames = [
            hello("test"),
            Frame {
                generation: SessionId(42),
                sender: PlayerId(1),
                seq: 1,
                message: Message::Welcome {
                    player: PlayerId(1),
                    session: SessionId(42),
                    secret: 99,
                    peers: vec![PlayerInfo { id: PlayerId(1), name: "one".into() }],
                },
            },
            Frame {
                generation: SessionId(42),
                sender: PlayerId(0),
                seq: 2,
                message: Message::Reject {
                    code: reject::BUILD_MISMATCH,
                    reason: "build differs".into(),
                },
            },
            Frame {
                generation: SessionId(42),
                sender: PlayerId(1),
                seq: 3,
                message: Message::Join {
                    player: PlayerId(2),
                    name: "two".into(),
                },
            },
            Frame {
                generation: SessionId(42),
                sender: PlayerId(1),
                seq: 4,
                message: Message::Leave {
                    player: PlayerId(2),
                    reason: leave::TIMEOUT,
                },
            },
            Frame {
                generation: SessionId(42),
                sender: PlayerId(2),
                seq: 5,
                message: Message::Snapshot {
                    time_ms: 1234,
                    flags: 1,
                    position: [-1293.2, 399.8, 1.9],
                    velocity: [0.5, -0.25, 0.0],
                    heading: 271.5,
                },
            },
            Frame {
                generation: SessionId(42),
                sender: PlayerId(2),
                seq: 0,
                message: Message::Ack { seq: 4 },
            },
            Frame {
                generation: SessionId(42),
                sender: PlayerId(1),
                seq: 0,
                message: Message::Ping {
                    nonce: 7,
                    time_ms: 10,
                },
            },
            Frame {
                generation: SessionId(42),
                sender: PlayerId(2),
                seq: 0,
                message: Message::Pong {
                    nonce: 7,
                    host_ms: 11,
                    client_ms: 10,
                },
            },
            Frame {
                generation: SessionId(42),
                sender: PlayerId(2),
                seq: 0,
                message: Message::Bye {
                    reason: leave::QUIT,
                },
            },
            Frame {
                generation: SessionId(42),
                sender: PlayerId::NONE,
                seq: 0,
                message: Message::Vehicle {
                    vehicle: 1,
                    model: 3098136493,
                    generation: 2,
                    driver: PlayerId(1),
                    seats: [Some(PlayerId(2)), None, None, None],
                    origin: [10.0, 20.0, 3.0],
                    origin_heading: 45.0,
                    position: [11.0, 20.0, 3.0],
                    velocity: [1.0, 0.0, 0.0],
                    heading: 45.0,
                    time_ms: 500,
                },
            },
        ];
        for frame in frames {
            let bytes = frame.encode().unwrap();
            assert!(bytes.len() <= MAX_DATAGRAM);
            assert_eq!(Frame::decode(&bytes).unwrap(), frame);
        }
    }

    #[test]
    fn refuses_a_bad_magic_and_a_foreign_version() {
        let mut bytes = hello("test").encode().unwrap();
        bytes[0] = b'X';
        assert_eq!(Frame::decode(&bytes), Err(FrameError::BadMagic));
        let mut bytes = hello("test").encode().unwrap();
        bytes[4..6].copy_from_slice(&7u16.to_le_bytes());
        assert_eq!(Frame::decode(&bytes), Err(FrameError::Version(7)));
    }

    #[test]
    fn refuses_a_declared_length_that_does_not_match() {
        let bytes = hello("test").encode().unwrap();
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(matches!(
            Frame::decode(&longer),
            Err(FrameError::LengthMismatch { .. })
        ));
        let mut shorter = bytes;
        shorter.pop();
        assert!(matches!(
            Frame::decode(&shorter),
            Err(FrameError::LengthMismatch { .. })
        ));
    }

    #[test]
    fn bounds_names_and_reasons() {
        assert_eq!(
            hello(&"a".repeat(MAX_NAME + 1)).encode(),
            Err(FrameError::FieldTooLong {
                field: "name",
                limit: MAX_NAME
            })
        );
        assert!(hello(&"я".repeat(12)).encode().is_ok());
        assert!(hello(&"я".repeat(13)).encode().is_err());
    }

    #[test]
    fn refuses_non_finite_and_far_snapshots() {
        let mut frame = Frame {
            generation: SessionId(1),
            sender: PlayerId(1),
            seq: 1,
            message: Message::Snapshot {
                time_ms: 1,
                flags: 0,
                position: [0.0, 0.0, 0.0],
                velocity: [0.0, 0.0, 0.0],
                heading: 0.0,
            },
        };
        if let Message::Snapshot { position, .. } = &mut frame.message {
            position[0] = f32::NAN;
        }
        let bytes = frame.encode().unwrap();
        // Encoding writes the bits; the decoder is what rejects them.
        assert!(matches!(
            Frame::decode(&bytes),
            Err(FrameError::InvalidValue(_))
        ));
        if let Message::Snapshot { position, .. } = &mut frame.message {
            position[0] = 1.0e9;
        }
        let bytes = frame.encode().unwrap();
        assert!(matches!(
            Frame::decode(&bytes),
            Err(FrameError::InvalidValue(_))
        ));
    }

    #[test]
    fn truncation_and_random_bytes_never_panic() {
        let full = hello("test").encode().unwrap();
        for length in 0..full.len() {
            let _ = Frame::decode(&full[..length]);
        }
        let mut rng = Rng::new(0x5EED);
        let mut bytes = [0u8; 256];
        for _ in 0..5_000 {
            let len = usize::try_from(rng.next_u32() % 256).unwrap();
            for byte in &mut bytes[..len] {
                *byte = rng.next_u32() as u8;
            }
            let _ = Frame::decode(&bytes[..len]);
        }
    }

    #[test]
    fn sanitizes_a_name_to_the_wire_limit() {
        assert_eq!(sanitize_name("  ", PlayerId(2)), "player2");
        assert_eq!(sanitize_name("a\nb", PlayerId(2)), "a b");
        let long = "я".repeat(20);
        let short = sanitize_name(&long, PlayerId(2));
        assert!(short.len() <= MAX_NAME);
    }
}
