
use super::*;
use rand::{Rng, RngExt, SeedableRng, distr::{Distribution, StandardUniform, Uniform}, rngs::StdRng};
use std::{error::Error, sync::OnceLock};
use bitvec::prelude::*;

// =============================================================================================
// Enable enum value selection for unit testing
// =============================================================================================

impl Distribution<DpadDirection> for StandardUniform {
    fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> DpadDirection {
        match rng.random_range(0..DpadDirection::COUNT) {
            0 => DpadDirection::Center,
            1 => DpadDirection::North,
            2 => DpadDirection::South,
            3 => DpadDirection::East,
            4 => DpadDirection::West,
            5 => DpadDirection::NorthWest,
            6 => DpadDirection::NorthEast,
            7 => DpadDirection::SouthWest,
            8 => DpadDirection::SouthEast,
            DpadDirection::COUNT.. => unreachable!("Not a legal enum value")
        }
    }
}

impl TryFrom<usize> for Command {
    type Error = ();
    fn try_from(value: usize) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Command::Disable),
            1 => Ok(Command::Enable),
            2 => Ok(Command::NetTableSync),
            Command::COUNT.. => Err(()),
        }
    }
}

fn rand_string<R: Rng + ?Sized>(rng: &mut R, min_len: usize, max_len: usize) -> String {
    let ascii_printable = Uniform::new_inclusive(b' ', b'~').unwrap();
    let len = rng.random_range(min_len..max_len);
    let s: String = (0..len)
            .map(|_| ascii_printable.sample(rng) as char)
            .collect();
    return s;
}

fn rand_data<R: Rng + ?Sized>(rng: &mut R, min_len: usize, max_len: usize) -> Vec<u8> {
    let len = rng.random_range(min_len..max_len);
    let mut data = vec![0u8; len];
    rng.fill(&mut data);
    return data;
}

impl Distribution<NtValue> for StandardUniform {
    fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> NtValue {
        match rng.random_range(0..NtValue::COUNT) {
            0 => NtValue::Integer(rng.random()),
            1 => NtValue::Float(rng.random()),
            2 => NtValue::String(rand_string(rng, 1, 100)),
            3 => NtValue::Raw(rand_data(rng, 1, 100)),
            NtValue::COUNT.. => unreachable!("Not a legal enum value")
        }
    }
}

impl Distribution<LogLevel> for StandardUniform {
    fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> LogLevel {
        match rng.random_range(0..NtValue::COUNT) {
            0 => LogLevel::Error,
            1 => LogLevel::Warn,
            2 => LogLevel::Info,
            3 => LogLevel::Debug,
            4 => LogLevel::Trace,
            NtValue::COUNT.. => unreachable!("Not a legal enum value")
        }
    }
}

// =============================================================================================

// =============================================================================================
// Raw messages used to encode/decode raw bytes for unit testing only (no serialization)
// =============================================================================================

/// Raw data not encoded as a message type for unit testing
#[derive(Eq, PartialEq, Debug, Clone, Serialize, Deserialize)]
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
            let mut axes: Vec<i16> = vec![0i16; num_axes];
            rng.fill(&mut axes);
            let mut btns: BitVec<u8, Lsb0> = bitvec![u8, Lsb0; 0; num_btns];
            rng.fill(btns.as_raw_mut_slice());
            let mut dpads: Vec<DpadDirection> = vec![DpadDirection::Center; num_dpads];
            dpads.fill_with(||rng.random());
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

/// Generate command messages
fn gen_commands() -> &'static [Command; Command::COUNT] {
    static ENV: OnceLock<[Command; Command::COUNT]> = OnceLock::new();
    return ENV.get_or_init(|| {
        core::array::from_fn(|idx| {
            match Command::try_from(idx) {
                Ok(cmd) => cmd,
                Err(_) => panic!("Attempted to create illegal command"),
            }
        })
    });
}

/// Generate NT messages
fn gen_ntpairs() -> &'static [NtPair; NUM_RANDOM_MSGS] {
    static ENV: OnceLock<[NtPair; NUM_RANDOM_MSGS]> = OnceLock::new();
    return ENV.get_or_init(|| {
        let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
        core::array::from_fn(|_| {
            let key = rand_string(&mut rng, 2, 30);
            let value: NtValue = rng.random();
            NtPair{key: key, value: value}
        })
    });
}

/// Generate log messages
fn gen_logentries() -> &'static [LogEntry; NUM_RANDOM_MSGS] {
    static ENV: OnceLock<[LogEntry; NUM_RANDOM_MSGS]> = OnceLock::new();
    return ENV.get_or_init(|| {
        let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
        core::array::from_fn(|_| {
            let level: LogLevel = rng.random();
            let source = rand_string(&mut rng, 2, 16);
            let message = rand_string(&mut rng, 4, 100);
            LogEntry { level: level, target: source, message: message }
        })
    });
}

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
fn raw_message_equality() -> Result<(), Box<dyn Error>> {
    let msgs = gen_raw_data_nodelim(); // Could use either nodelim or withdelim for this test
    return test_equality(msgs);
}

/// Test equality comparison of controller data messages
#[test]
fn controller_data_equality() -> Result<(), Box<dyn Error>> {
    let msgs = gen_controller_data();
    return test_equality(msgs);
}

/// Test equality comparison of handshake messages
#[test]
fn handshake_equality() -> Result<(), Box<dyn Error>> {
    let msgs = gen_handshakes();
    return test_equality(msgs);
}

#[test]
fn command_equality() -> Result<(), Box<dyn Error>> {
    let msgs = gen_commands();
    return test_equality(msgs);
}

#[test]
fn nt_pair_equality() -> Result<(), Box<dyn Error>> {
    let msgs = gen_ntpairs();
    return test_equality(msgs);
}

#[test]
fn log_entry_equality() -> Result<(), Box<dyn Error>> {
    let msgs = gen_logentries();
    return test_equality(msgs);
}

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
fn raw_no_delim_encode_decode() -> Result<(), Box<dyn Error>> {
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let msgs = gen_raw_data_nodelim();
    return test_encode_decode(&mut dec, msgs);
}

/// Test raw encoding and decoding messages with delimiters in them
#[test]
fn raw_with_delim_encode_decode() -> Result<(), Box<dyn Error>> {
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let msgs = gen_raw_data_withdelim();
    return test_encode_decode(&mut dec, msgs);
}

/// Test encoding and decoding controller data messages
#[test]
fn controller_data_encode_decode() -> Result<(), Box<dyn Error>> {
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let msgs = gen_controller_data();
    return test_encode_decode(&mut dec, msgs);
}

/// Test encoding and decoding handshake messages
#[test]
fn handshake_encode_decode() -> Result<(), Box<dyn Error>> {
    let mut dec: Vec<u8> = Vec::with_capacity(9);
    let msgs = gen_handshakes();
    return test_encode_decode(&mut dec, msgs);
}

#[test]
fn command_encode_decode() -> Result<(), Box<dyn Error>> {
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let msgs = gen_commands();
    return test_encode_decode(&mut dec, msgs);
}

#[test]
fn test_encode_decode_ntpair() -> Result<(), Box<dyn Error>> {
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let msgs = gen_ntpairs();
    return test_encode_decode(&mut dec, msgs);
}

#[test]
fn test_encode_decode_logentry() -> Result<(), Box<dyn Error>> {
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let msgs = gen_logentries();
    return test_encode_decode(&mut dec, msgs);
}

// =============================================================================================

// =============================================================================================
// Frame creation failure cases
// =============================================================================================



// =============================================================================================

// TODO: Encode failure with too long
// TODO: Decode failure with CRC tampering
// TODO: Decode failure with too long
// TODO: Decode failure with modified/illegal COBS but re-written CRC
// TODO: Encode failures with too many axes or buttons leading to too large message
// TODO: Make some / most of this code shared for different message types?
// TODO: Some known pattern tests to validate things like CRCs being added?
