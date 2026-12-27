//! This module defines data structures, parsers, and emitters used for ArPiRobot network messages
//!
//!
//!
//! # Ports
//!
//! The ArPiRobot network protocol uses four different ports
//!
//! - Command Port (TCP): Used to send commands from the drive station to the robot. This port is
//!   also used for initial handshaking between the drive station and robot.
//!
//! - Network table Port (TCP): Used to synchronize key / value pairs between the drive station and
//!   the robot. This is implemented on a separate TCP port from the command port to ensure that
//!   important commands (eg disabling the robot) are not queued behind network table traffic.
//!
//! - Controller Port (UDP): Used by the drive station to send gamepad controller data to the robot.
//!   Implemented using UDP since minimizing latency is more important than dropped packets.
//!   Additionally, when many packets are being dropped, it is much more important that the latest
//!   controller data (which is re-sent at a fast pace anyway) gets received over enforcing ordering
//!
//! - Log Port (TCP): Used by the robot (server) to send log messages to the drive station (client)
//!
//!
//!
//!
//! # Handshaking
//!
//! Upon first connecting, the client initiates a handshake with the server. The client's handshake
//! is used to indicate which protocol versions the client supports. The server must choose a
//! protocol it also supports from the client's list. If there are no protocol versions in common,
//! the server chooses [`PROTOCOL_INVALID`]. The server then responds with the chosen version.
//!
//! Handshaking **must** be possible between any version pairing of client / server as it is the
//! handshake that is used to determine if the client and server are compatible. To achieve this,
//! the handshaking sequence and values used during handshaking **must never** be changed. Because
//! of this, handshaking does not use general messages (or message framing, etc) described below.
//! Handshaking is a special case process implemented independently.
//!
//! A handshake message is a sequence of unsigned 32-bit integers (little endian), terminated with
//! [`PROTOCOL_INVALID`]. The sequence before [`PROTOCOL_INVALID`] is received are the list of versions
//! supported (if sent by the client) or selected (if sent by the server).
//!
//! ```txt
//! | VERSION_A | VERSION_B | ... | PROTOCOL_INVALID |
//! ```
//!
//! It **is** valid to have a handshake message that contains no versions before [`PROTOCOL_INVALID`].
//! Such a message indicates that no versions are supported (client) or selected (server).
//!
//! Handshaking occurs only on the command port. Any data received by the server on the command port
//! prior to the server responding to the handshake will be treated as part of handshaking or
//! discarded. The client must not send actual commands until it receives the handshake response.
//!
//!
//! # Message Framing
//!
//! Message data is split into different "frames" for each message using a delimiter byte. Frames
//! and messages map 1 to 1. That is to say that each frame contains exactly one message and it
//! contains that message in full.
//!
//! Frames include a delimiter byte at **both** the start and end of each message. At the end of the
//! message, a delimiter byte informs the receiver that it has the entire message. At the start of
//! the message, a delimiter serves only to "force" the receiver to clear previously received data
//! (eg if garbage were sent or a previous message was corrupted) to ensure the next message is not
//! missed (unless the next message is itself corrupted too)
//!
//! ```txt
//! | MESSAGE_FRAME (~)                         |
//! | DELIM (1) | FRAME_CONTENT (~) | DELIM (1) |
//! ```
//!
//! Between the delimiters is the content of the message frame. The frame content is encoded using
//! COBS to ensure that the delimiter byte never appears within the frame content.
//!
//! The frame content includes two parts (both encoded). First is the message being sent.
//! The second is a CCITT-FALSE CRC (16-bits, little endian) of the message (pre-encode) appended.
//!
//! ```txt
//! | MESSAGE_FRAME (~)                                          |
//! | DELIM (1) | FRAME_CONTENT (~)                   | DELIM(1) |
//! | DELIM (1) | ENCODED_MESSAGE(~) | ENCODED_CRC(~) | DELIM(1) |
//!                      ^                    ^
//!                      | cobs               | cobs
//!                      v                    v
//!                   MESSAGE(~) ----------> CRC(2)
//!                              ccitt-false
//! ```
//!
//! While the framing structure imposes no strict limit on frame length, the frame content is
//! limited in practice due to messages being limited to 4096 bytes (note that the frame content
//! could be longer as there are two additional CRC bytes -> 4098 bytes before COBS encoding, which
//! could be at most 4115 bytes after encoding). Plus two additional delimiter bytes
//!
//! This length limitation exists for the following reasons:
//!
//! - It is not expected to currently have any messages (including log messages) that exceed 4KiB
//! - Limiting message sizes allows a more efficient frame encoder/decoder implementation
//! - The 16-bit CRC becomes less useful eventually (though closer to 16KiB) anyway
//!
//!
//!
//! # Message Data
//!
//! Each message will be sent in-full in a single frame. The structure of the message data itself
//! depends on the port. Each port has a set of message data structures which will be serialized
//! into raw bytes to be sent as a single message.
//!
//! TODO: Finish this section

use core::fmt;
use std::{
    cell::RefCell,
    collections::VecDeque,
    error::Error,
    ops::{Deref, DerefMut},
};

use cobs::{CobsDecoderOwned, CobsEncoder};

// =================================================================================================
// Misc utilities & parameters
// =================================================================================================

/// Used to indicate there is no valid protocol version during handshaking
///
/// THIS MUST NEVER CHANGE OR IT WILL BREAK HANDSHAKING!
pub const PROTOCOL_INVALID: u32 = 0;

/// The current protocol version implemented by this side
///
/// This must be changed when any of the following change:
///
/// - Constants, enums, structs, and format used to frame messages
/// - Constants, enums, structs serialized as messages
/// - Serializer / deserializer library version or settings if the format is not backwards
///   compatible in how it serializes / encodes data
/// - Bugs are fixed that change frame structure or crc calculation generally (eg a bug that
///   impacted all crc calculations thus would break if only one side had the fix)
///
///
/// The protocol version does not need to change when:
///
/// - The COBS library version changes (COBS is standardized)
/// - CRC implementation changes (but algorithm does not)
/// - Bugs are fixed that correct frame structure or crc calculation in specific cases (eg a bugfix
///   to fix issues with crc calculations on specific messages that failed validation anyway)
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum message (**not** frame or frame content) length
/// If this is changed, `PROTOCOL_VERSION` should be incremented
pub const MAX_MSG_LEN: usize = 4096;

/// Number of CRC bytes
pub const CRC_LEN: usize = 2;

/// Calculate the CCITT-FALSE CRC of the given data
/// Parameters:
///     data: Data slice
/// Return:
///     Calculated CRC of the given data
fn ccitt_false(data: &[u8]) -> u16 {
    let mut crc = 0xFFFF;
    for b in data {
        for i in 0..8 {
            let bit: u8 = ((b >> (7 - i) & 1) == 1) as u8;
            let c15 = ((crc >> 15 & 1) == 1) as u8;
            if c15 ^ bit != 0 {
                crc ^= 0x1021;
            }
        }
    }
    return crc;
}

// =================================================================================================

// =================================================================================================
// # Shared parser functionality
// =================================================================================================

/// Errors that can occur while parsing messages
#[derive(Debug)]
pub enum ParseError {
    MessageTooLongError,
    MessageIntegrityError,
    MessageInvalidError,
}
impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::MessageTooLongError => write!(f, "Message longer than maximum allowed"),
            ParseError::MessageIntegrityError => write!(f, "Message failed CRC check"),
            ParseError::MessageInvalidError => write!(
                f,
                "Failed to deserialize message, but passed integrity check"
            ),
        }
    }
}
impl Error for ParseError {}

/// Shared behavior for parsing messages
pub trait Parse {
    type DecoderType;

    fn parse(dec: &mut Self::DecoderType, b: &u8) -> Result<Option<Self>, ParseError>
    where
        Self: Sized;

    fn reset(dec: &mut Self::DecoderType);
}

/// Parse data received as a possible message frame and decode the messages
/// Parameters:
///     dec: The COBS decoder instance being used by this parser
///     b:   The byte
/// Returns:
///     true if a complete and valid (passing CRC check) message is available in the decoder's
///     buffer.
///     false otherwise
fn parse_frame_byte(dec: &mut CobsDecoderOwned, b: &u8) -> Result<usize, ParseError> {
    // TODO: Handle message frame too long
    // xor would be required if FRAME_DELIM were not 0x00. Implement to support that.
    // The compiler will optimize this away if FRAME_DELIM is a constant 0x00
    match dec.feed(b ^ FRAME_DELIM) {
        Ok(None) => return Ok(0), // Not a complete message
        Err(cobs::DecodeError::EmptyFrame) => return Ok(0), // Ignore empty messages
        Err(cobs::DecodeError::InvalidFrame { .. }) => {
            return Err(ParseError::MessageIntegrityError);
        }
        Err(cobs::DecodeError::TargetBufTooSmall) => return Err(ParseError::MessageTooLongError),
        Ok(Some(n)) => {
            // Got a frame of size n bytes
            if n < CRC_LEN {
                // Not enough bytes for a CRC
                return Err(ParseError::MessageIntegrityError);
            }
            let data = dec.dest();
            let crc_recv: u16 = u16::from_le_bytes([data[n - 2], data[n - 1]]);
            let crc_calc = ccitt_false(&data[0..n - 2]);
            if crc_calc != crc_recv {
                // CRC check failed
                return Err(ParseError::MessageIntegrityError);
            }
            return Ok(n - CRC_LEN);
        }
    }
}

// =================================================================================================

// =================================================================================================
// Shared encoder functionality
// =================================================================================================

/// Shared behavior for encoders
pub trait Encode {
    fn encode(&self, dest: &mut VecDeque<u8>) -> Result<usize, EncodeError>;
}

/// Get the largest possible **frame** size for a given **message** size
/// The size can vary due to COBS encoding
/// Parameters:
///     msg_len: The length of the message
/// Returns:
///     The max possible frame lenth after CRC, delimiters, and COBS encoding
///     In other words, the size `outframe` needs to be when passed to `create_frame`
const fn calc_max_frame_len(msg_len: usize) -> usize {
    return FRAME_DELIM_COUNT + cobs::max_encoding_length(msg_len + CRC_LEN);
}

/// Maximum frame length based on maximum message length
const MAX_FRAME_LEN: usize = calc_max_frame_len(MAX_MSG_LEN);

// Per-thread encode buffers used to create frames
thread_local! {
    static FRAME_BUF: RefCell<[u8; MAX_FRAME_LEN]> = const { RefCell::new([0; MAX_FRAME_LEN]) };
}

/// Message frame delimiter byte
/// If this is changed, `PROTOCOL_VERSION` must be incremented
const FRAME_DELIM: u8 = 0x00;

/// Number of delimiter bytes in a frame
const FRAME_DELIM_COUNT: usize = 2;

/// Possible errors during frame creation
#[derive(Debug)]
pub enum EncodeError {
    MessageTooLongError,
    DestBufTooSmallError,
}
impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::MessageTooLongError => write!(f, "Message longer than maximum allowed"),
            EncodeError::DestBufTooSmallError => {
                write!(f, "Output buffer smaller than the frame being created.")
            }
        }
    }
}
impl Error for EncodeError {}

/// Create a frame for a given message
/// Parameters:
///     inmsg: The raw message payload data
///     outframe: Buffer to store the frame in
/// Returns:
///     Ok on success
///     Err on error (eg if frame output buffer is too small)
pub fn create_frame(outframe: &mut [u8], inmsg: &[u8]) -> Result<usize, EncodeError> {
    // Enforce message length limit
    if inmsg.len() > MAX_MSG_LEN {
        return Err(EncodeError::MessageTooLongError);
    }

    // Calculate the CRC **before** encoding the message data
    let crc = ccitt_false(inmsg);

    // Constructing an entire frame, so start with a delimiter
    outframe[0] = FRAME_DELIM;

    // Encode message plus CRC into outframe buffer starting after the delimiter
    let outcontent = &mut outframe[1..];
    let mut enc = CobsEncoder::new(outcontent);
    let Ok(_) = enc.push(inmsg) else {
        return Err(EncodeError::DestBufTooSmallError);
    };
    let Ok(_) = enc.push(&crc.to_le_bytes()) else {
        return Err(EncodeError::DestBufTooSmallError);
    };
    let frame_content_len = enc.finalize();

    // If a delimiter other than 0x00 is used, need to xor each byte of the encoded data
    // with the delimiter to shift the encoding. This is not currently used, but implemented to
    // support if desired in the future. The compiler will optimize this away when not needed.
    if FRAME_DELIM != 0x00 {
        for i in 0..frame_content_len {
            outcontent[1 + i] ^= FRAME_DELIM;
        }
    }

    // Full frame length with the two delimiters
    let frame_len = frame_content_len + FRAME_DELIM_COUNT;

    // Insert delimiter onto end of frame
    if frame_len <= outframe.len() {
        outframe[frame_len - 1] = FRAME_DELIM;
        return Ok(frame_len);
    } else {
        return Err(EncodeError::DestBufTooSmallError);
    }
}
// =================================================================================================

// =================================================================================================
// # Generic messages
// =================================================================================================

/// Trait for messages. Currently just exists to define that messages must implement both encode and
/// parse traits. Adds no additional functionality
pub trait Message: Encode + Parse + PartialEq + std::fmt::Debug + Clone {}

// =================================================================================================

// =================================================================================================
// # Handshake messages
// =================================================================================================

/// Wrap the vec in a custom type so custom traits can be implemented on it
#[derive(Eq, PartialEq, Debug, Clone)]
pub struct Handshake(pub Vec<u32>);

impl Deref for Handshake {
    type Target = Vec<u32>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Handshake {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Parse for Handshake {
    type DecoderType = Vec<u8>;

    // HANDSHAKE ENCODING MUST NEVER CHANGE TO ENSURE HANDSHAKES ARE POSSIBLE BETWEEN ANY
    // SERVER / CLIENT VERSION PAIRING
    fn parse(dec: &mut Vec<u8>, b: &u8) -> Result<Option<Self>, ParseError> {
        dec.push(*b);
        if dec.len() > 0 && dec.len() % 4 == 0 {
            let Some(last_num) = dec.last_chunk::<4>().copied().map(u32::from_le_bytes) else {
                unreachable!("Length already checked to be at least 4");
            };
            if last_num == PROTOCOL_INVALID {
                // Got PROTOCOL_INVALID. This is the end of the handshake
                // Convert all received values into u32 vector of versions received
                let mut versions: Vec<u32> = Vec::with_capacity(dec.len() / 4);
                let (chunks, _) = dec.as_chunks::<4>();
                for &chunk in chunks {
                    versions.push(u32::from_le_bytes(chunk));
                }
                return Ok(Some(Handshake(versions)));
            }
        }
        return Ok(None);
    }

    fn reset(dec: &mut Self::DecoderType) {
        dec.clear();
    }
}

impl Encode for Handshake {
    // HANDSHAKE ENCODING MUST NEVER CHANGE TO ENSURE HANDSHAKES ARE POSSIBLE BETWEEN ANY
    // SERVER / CLIENT VERSION PAIRING
    fn encode(&self, dest: &mut VecDeque<u8>) -> Result<usize, EncodeError> {
        // Ensure the sequence ends with PROTOCOL_INVALID
        let invalid_version = vec![PROTOCOL_INVALID];
        let all_versions: &mut dyn Iterator<Item = &u32> = if self.last() != Some(&PROTOCOL_INVALID)
        {
            // Append PROTOCOL_INVALID to the end
            &mut self.iter().chain(&invalid_version)
        } else {
            // Already has PROTOCOL_INVALID on the end
            &mut self.iter()
        };

        // Write each version into the buffer
        let mut written: usize = 0;
        for version in all_versions {
            dest.extend(version.to_le_bytes());
            written += 4;
        }
        return Ok(written);
    }
}

impl Message for Handshake {}

// =================================================================================================

// =================================================================================================
// Controller Port Messages
// =================================================================================================

/// Controller state message
// TODO: Make sure this can be serialized efficiently (eg the vec<bool>)
#[derive(Eq, PartialEq, Debug, Clone)]
pub struct ControllerData {
    num: u8,
    axes: Vec<u16>,
    buttons: Vec<bool>,
    dpads: Vec<u8>,
}

impl Parse for ControllerData {
    type DecoderType = CobsDecoderOwned;

    fn parse(dec: &mut CobsDecoderOwned, b: &u8) -> Result<Option<Self>, ParseError> {
        match parse_frame_byte(dec, b) {
            Ok(0) => {
                // No error yet, but no message is fully received either
                return Ok(None);
            }
            Ok(n) => {
                // The decoder contains a decoded message (w/ valid crc)
                let _msg = &dec.dest()[0..n];
                // TODO: Deserialize into message
                dec.reset();
                // TODO: Return the deserialized message here instead
                return Err(ParseError::MessageInvalidError);
            }
            Err(e) => return Err(e),
        }
    }

    fn reset(dec: &mut Self::DecoderType) {
        dec.reset();
    }
}

impl Encode for ControllerData {
    fn encode(&self, _dest: &mut VecDeque<u8>) -> Result<usize, EncodeError> {
        // TODO
        panic!("Not yet implemented");
    }
}

impl Message for ControllerData {}

// =================================================================================================

// =================================================================================================
// Command Port Messages
// =================================================================================================

// TODO: Make sure this can be serialized efficiently
/// Commands that can be sent from the drive station to the robot
#[derive(Eq, PartialEq, Debug, Clone)]
pub enum Command {
    Disable,
    Enable,
    NetTableSync,
}

impl Parse for Command {
    type DecoderType = CobsDecoderOwned;

    fn parse(dec: &mut CobsDecoderOwned, b: &u8) -> Result<Option<Self>, ParseError> {
        match parse_frame_byte(dec, b) {
            Ok(0) => {
                // No error yet, but no message is fully received either
                return Ok(None);
            }
            Ok(n) => {
                // The decoder contains a decoded message (w/ valid crc)
                let _msg = &dec.dest()[0..n];
                // TODO: Deserialize into message
                dec.reset();
                // TODO: Return the deserialized message here instead
                return Err(ParseError::MessageInvalidError);
            }
            Err(e) => return Err(e),
        }
    }

    fn reset(dec: &mut Self::DecoderType) {
        dec.reset();
    }
}

impl Encode for Command {
    fn encode(&self, _dest: &mut VecDeque<u8>) -> Result<usize, EncodeError> {
        // TODO
        panic!("Not yet implemented");
    }
}

impl Message for Command {}

// =================================================================================================

// =================================================================================================
// Net Table Port Messages
// =================================================================================================

// TODO: Make sure this can be serialized efficiently
#[derive(PartialEq, Debug, Clone)]
pub enum NtValue {
    Integer(i64),
    Float(f64),
    String(String),
    Raw(Vec<u8>),
}

#[derive(PartialEq, Debug, Clone)]
pub struct NtPair {
    key: String,
    value: NtValue,
}

impl Parse for NtPair {
    type DecoderType = CobsDecoderOwned;

    fn parse(dec: &mut CobsDecoderOwned, b: &u8) -> Result<Option<Self>, ParseError> {
        match parse_frame_byte(dec, b) {
            Ok(0) => {
                // No error yet, but no message is fully received either
                return Ok(None);
            }
            Ok(n) => {
                // The decoder contains a decoded message (w/ valid crc)
                let _msg = &dec.dest()[0..n];
                // TODO: Deserialize into message
                dec.reset();
                // TODO: Return the deserialized message here instead
                return Err(ParseError::MessageInvalidError);
            }
            Err(e) => return Err(e),
        }
    }

    fn reset(dec: &mut Self::DecoderType) {
        dec.reset();
    }
}

impl Encode for NtPair {
    fn encode(&self, _dest: &mut VecDeque<u8>) -> Result<usize, EncodeError> {
        // TODO
        panic!("Not yet implemented");
    }
}

impl Message for NtPair {}

// =================================================================================================

// =================================================================================================
// Log Port Messages
// =================================================================================================

// NOTE: Not using Logger's Record data type directly as this is not a data type this crate owns and
// thus it could change (which would require a protocol version change) unexpectedly
#[derive(Eq, PartialEq, Debug, Clone)]
pub struct LogEntry {
    level: String,
    target: String,
    message: String,
}

impl Parse for LogEntry {
    type DecoderType = CobsDecoderOwned;

    fn parse(dec: &mut CobsDecoderOwned, b: &u8) -> Result<Option<Self>, ParseError> {
        match parse_frame_byte(dec, b) {
            Ok(0) => {
                // No error yet, but no message is fully received either
                return Ok(None);
            }
            Ok(n) => {
                // The decoder contains a decoded message (w/ valid crc)
                let _msg = &dec.dest()[0..n];
                // TODO: Deserialize into message
                dec.reset();
                // TODO: Return the deserialized message here instead
                return Err(ParseError::MessageInvalidError);
            }
            Err(e) => return Err(e),
        }
    }

    fn reset(dec: &mut Self::DecoderType) {
        dec.reset();
    }
}

impl Encode for LogEntry {
    fn encode(&self, _dest: &mut VecDeque<u8>) -> Result<usize, EncodeError> {
        // TODO
        panic!("Not yet implemented");
    }
}

impl Message for LogEntry {}

// =================================================================================================

// =================================================================================================
// Unit Tests
// =================================================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{RngExt, SeedableRng, rngs::StdRng};
    use std::{error::Error, sync::OnceLock};

    // =============================================================================================
    // Raw messages used to encode/decode raw bytes for unit testing only (no serialization)
    // =============================================================================================

    /// Raw data not encoded as a message type for unit testing
    #[derive(Eq, PartialEq, Debug, Clone)]
    struct RawMessage(Vec<u8>);
    impl Deref for RawMessage {
        type Target = Vec<u8>;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    impl DerefMut for RawMessage {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }
    impl Parse for RawMessage {
        type DecoderType = CobsDecoderOwned;
        fn parse(dec: &mut CobsDecoderOwned, b: &u8) -> Result<Option<Self>, ParseError> {
            match parse_frame_byte(dec, b) {
                Ok(0) => {
                    // No error yet, but no message is fully received either
                    return Ok(None);
                }
                Ok(n) => {
                    // The decoder contains a decoded message (w/ valid crc)
                    let msg = Vec::from(&dec.dest()[0..n]);
                    dec.reset();
                    return Ok(Some(Self(msg)));
                }
                Err(e) => return Err(e),
            }
        }
        fn reset(dec: &mut CobsDecoderOwned) {
            dec.reset();
        }
    }
    impl Encode for RawMessage {
        fn encode(&self, dest: &mut VecDeque<u8>) -> Result<usize, EncodeError> {
            return FRAME_BUF.with_borrow_mut(|frame| {
                // For raw message, the data does not need to be serialized before creating a frame
                let frame_len = create_frame(frame, self)?;
                for i in 0..frame_len {
                    dest.push_back(frame[i]);
                }
                return Ok(frame_len);
            });
        }
    }
    impl Message for RawMessage {}

    // =============================================================================================

    // =============================================================================================
    // Test message generation
    // =============================================================================================

    const RAW_DATA_LEN: usize = 100;
    const NUM_RANDOM_MSGS: usize = 50;

    /// Generate raw messages without delimiters. These are generated once and re-used across each
    /// test case running on random raw messages, but will be re-generated each invocation
    fn gen_raw_data_nodelim() -> &'static [RawMessage; NUM_RANDOM_MSGS] {
        static ENV: OnceLock<[RawMessage; NUM_RANDOM_MSGS]> = OnceLock::new();
        return ENV.get_or_init(|| {
            let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
            core::array::from_fn(|_| {
                let mut buf = vec![0u8; RAW_DATA_LEN];
                rng.fill(&mut buf[..]);
                // Strip any delimiter bytes
                for it in buf.iter_mut() {
                    if *it == FRAME_DELIM {
                        *it = FRAME_DELIM ^ 0xFF;
                    }
                }
                assert!(!buf.contains(&FRAME_DELIM));
                RawMessage(buf)
            })
        });
    }

    /// Generate raw messages with delimiters
    fn gen_raw_data_withdelim() -> &'static [RawMessage; NUM_RANDOM_MSGS] {
        static ENV: OnceLock<[RawMessage; NUM_RANDOM_MSGS]> = OnceLock::new();
        return ENV.get_or_init(|| {
            let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
            core::array::from_fn(|_| {
                let mut buf = vec![0u8; RAW_DATA_LEN];
                rng.fill(&mut buf[..]);
                // Pick 3 random spots in each and place a delimiter byte there
                // Could be more from random fill, but there will be at least 3 delim bytes per
                // generated message this way
                for _ in 0..3 {
                    let pos = rng.random_range(0..RAW_DATA_LEN);
                    buf[pos] = FRAME_DELIM;
                }
                assert!(buf.contains(&FRAME_DELIM));
                RawMessage(buf)
            })
        });
    }

    /// Generate controller data messages
    fn gen_controller_data() -> &'static [ControllerData; NUM_RANDOM_MSGS] {
        static ENV: OnceLock<[ControllerData; NUM_RANDOM_MSGS]> = OnceLock::new();
        return ENV.get_or_init(|| {
            let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
            core::array::from_fn(|_| {
                let num_axes = rng.random_range(3..10);
                let num_btns = rng.random_range(8..30);
                let num_dpads = rng.random_range(0..10);
                let mut axes: Vec<u16> = vec![0u16; num_axes];
                rng.fill(&mut axes);
                let mut btns: Vec<bool> = vec![false; num_btns];
                btns.fill_with(||rng.random_bool(0.5));
                let mut dpads: Vec<u8> = vec![0u8; num_dpads];
                rng.fill(&mut dpads);
                assert_eq!(axes.len(), num_axes);
                assert_eq!(btns.len(), num_btns);
                assert_eq!(dpads.len(), num_dpads);
                ControllerData {
                    num: rng.random_range(0..=255),
                    axes: axes,
                    buttons: btns,
                    dpads: dpads,
                }
            })
        });
    }

    /// Generate handshake messages
    fn gen_handshakes() -> &'static [Handshake; NUM_RANDOM_MSGS] {
        static ENV: OnceLock<[Handshake; NUM_RANDOM_MSGS]> = OnceLock::new();
        return ENV.get_or_init(|| {
            let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
            core::array::from_fn(|idx| {
                let num_versions: usize = if idx == 0 {
                    // Ensure only one element with length 0 so there are not identical handshakes
                    0
                } else {
                    // Pick a random number of versions for other handshakes
                    rng.random_range(1..8)
                };
                let mut versions = vec![0u32; num_versions];
                rng.fill(&mut versions);
                for it in versions.iter_mut() {
                    if *it == PROTOCOL_INVALID {
                        *it = PROTOCOL_INVALID + 1;
                    }
                }
                assert_eq!(versions.len(), num_versions);
                assert!(!versions.contains(&PROTOCOL_INVALID));
                versions.push(PROTOCOL_INVALID);
                assert_eq!(versions.len(), num_versions+1);
                assert!(versions.contains(&PROTOCOL_INVALID));
                Handshake(versions)
            })
        });

    }

    // TODO: Other message types
    
    // =============================================================================================

    // =============================================================================================
    // Equality comparison test cases
    // =============================================================================================

    /// Test equality comparison for a given message type as other tests rely on it working
    fn test_equality<MsgType: Message>(messages: &[MsgType]) -> Result<(), Box<dyn Error>> {
        // Need at least two different messages (assumption is all in the array are different)
        assert_ne!(messages.len(), 0);
        assert_ne!(messages.len(), 1);

        // For each message, make sure it is equal to a copy of itself, but not equal to any other
        // messages in the given list (assumption is each message is different in the input array)
        for i in 0..messages.len() {
            for j in 0..messages.len() {
                let copy = messages[j].clone();
                if i == j {
                    assert_eq!(messages[i], copy);
                } else {
                    assert_ne!(messages[i], copy);
                }
            }
        }
        return Ok(());
    }

    /// Test equality comparison of raw messages
    #[test]
    fn test_equality_raw() -> Result<(), Box<dyn Error>> {
        let msgs = gen_raw_data_nodelim(); // Could use either nodelim or withdelim for this test
        return test_equality(msgs);
    }

    /// Test equality comparison of controller data messages
    #[test]
    fn test_equality_controller() -> Result<(), Box<dyn Error>> {
        let msgs = gen_controller_data();
        return test_equality(msgs);
    }

    /// Test equality comparison of handshake messages
    #[test]
    fn test_equality_handshake() -> Result<(), Box<dyn Error>> {
        let msgs = gen_handshakes();
        return test_equality(msgs);
    }

    // TODO: Other message types
    
    // =============================================================================================


    // =============================================================================================
    // Message encode / decode test cases
    // =============================================================================================

    /// Test Encode / Decode of a given message type
    fn test_encode_decode<MsgType: Message>(
        dec: &mut MsgType::DecoderType,
        messages: &[MsgType],
    ) -> Result<(), Box<dyn Error>> {
        assert_ne!(messages.len(), 0);
        for msg in messages {
            // Encode it
            let mut dest = VecDeque::with_capacity(calc_max_frame_len(MAX_MSG_LEN));
            let frame_len = msg.encode(&mut dest)?;
            assert_ne!(frame_len, 0);
            println!("frame_len = {}", frame_len);

            // Decode it
            let dec_msg: MsgType;
            MsgType::reset(dec);
            for i in 0..frame_len {
                let Some(b) = dest.pop_front() else { 
                    assert!(false);
                    unreachable!("See assert false above");
                };
                let is_last = i == frame_len - 1;
                let res = MsgType::parse(dec, &b)?;
                if is_last {
                    assert!(res.is_some());
                    // Make sure decoded message matches original
                    dec_msg = res.unwrap();
                    assert_eq!(*msg, dec_msg);
                    break;
                } else {
                    assert!(res.is_none());
                }
            }
        }
        return Ok(());
    }

    /// Test raw encoding and decoding messages without delimiters in them
    #[test]
    fn test_encode_decode_raw_nodelim() -> Result<(), Box<dyn Error>> {
        let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
        let msgs = gen_raw_data_nodelim();
        return test_encode_decode(&mut dec, msgs);
    }

    /// Test raw encoding and decoding messages with delimiters in them
    #[test]
    fn test_encode_decode_raw_withdelim() -> Result<(), Box<dyn Error>> {
        let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
        let msgs = gen_raw_data_withdelim();
        return test_encode_decode(&mut dec, msgs);
    }

    /// Test encoding and decoding controller data messages
    #[test]
    fn test_encode_decode_controller() -> Result<(), Box<dyn Error>> {
        let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
        let msgs = gen_controller_data();
        return test_encode_decode(&mut dec, msgs);
    }

    /// Test encoding and decoding handshake messages
    #[test]
    fn test_encode_decode_handshake() -> Result<(), Box<dyn Error>> {
        let mut dec: Vec<u8> = Vec::with_capacity(9);
        let msgs = gen_handshakes();
        return test_encode_decode(&mut dec, msgs);
    }
    
    // TODO: Other message types

    // =============================================================================================

    // TODO: Encode failure with too long
    // TODO: Decode faiulre with CRC tampering
    // TODO: Decode failure with too long
    // TODO: Decode failure with modified/illegal COBS but re-written CRC
    // TODO: Encode failures with too many axes or buttons leading to too large message
    // TODO: Make some / most of this code shared for different message types?
    // TODO: Some known pattern tests to validate things like CRCs being added?
}

// =================================================================================================

