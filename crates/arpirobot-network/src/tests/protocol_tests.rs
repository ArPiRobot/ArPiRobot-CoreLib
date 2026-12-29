use super::*;
use bitvec::prelude::*;
use rand::{
    Rng, RngExt, SeedableRng,
    distr::{Distribution, StandardUniform, Uniform},
    rngs::StdRng,
};
use std::{error::Error, sync::OnceLock};

// =================================================================================================
// Enable enum value selection for unit testing
// =================================================================================================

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
            DpadDirection::COUNT.. => unreachable!("Not a legal enum value"),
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
            NtValue::COUNT.. => unreachable!("Not a legal enum value"),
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
            NtValue::COUNT.. => unreachable!("Not a legal enum value"),
        }
    }
}

// =================================================================================================

// =================================================================================================
// Raw messages used to encode/decode raw bytes for unit testing only (no serialization)
// =================================================================================================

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

// =================================================================================================

// =================================================================================================
// Test message generation
// =================================================================================================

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
            dpads.fill_with(|| rng.random());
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
            assert_eq!(versions.len(), num_versions + 1);
            assert!(versions.contains(&PROTOCOL_INVALID));
            Handshake(versions)
        })
    });
}

/// Generate command messages
fn gen_commands() -> &'static [Command; Command::COUNT] {
    static ENV: OnceLock<[Command; Command::COUNT]> = OnceLock::new();
    return ENV.get_or_init(|| {
        core::array::from_fn(|idx| match Command::try_from(idx) {
            Ok(cmd) => cmd,
            Err(_) => panic!("Attempted to create illegal command"),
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
            NtPair {
                key: key,
                value: value,
            }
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
            LogEntry {
                level: level,
                target: source,
                message: message,
            }
        })
    });
}

// =================================================================================================

// =================================================================================================
// Equality comparison test cases
// =================================================================================================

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

#[test]
fn chwrap_equality() -> Result<(), Box<dyn Error>> {
    let hsks = gen_handshakes();
    let cmds = gen_commands();
    let msgs: Vec<CHWrapper> = hsks
        .into_iter()
        .map(|h| CHWrapper::Handshake(h.clone()))
        .chain(cmds.into_iter().map(|c| CHWrapper::Command(c.clone())))
        .collect();
    return test_equality(&msgs);
}

// =================================================================================================

// =================================================================================================
// Message encode / decode test cases
// =================================================================================================

// TODO: Test cases to ensure encoding is not excessively large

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
fn nt_pair_encode_decode() -> Result<(), Box<dyn Error>> {
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let msgs = gen_ntpairs();
    return test_encode_decode(&mut dec, msgs);
}

#[test]
fn log_entry_encode_decode() -> Result<(), Box<dyn Error>> {
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let msgs = gen_logentries();
    return test_encode_decode(&mut dec, msgs);
}

#[test]
fn chwrapper_encode_decode() -> Result<(), Box<dyn Error>> {
    let hsks = gen_handshakes();
    let hsks_wrapped: Vec<CHWrapper> = hsks.into_iter().map(|h| CHWrapper::Handshake(h.clone())).collect();
    let cmds = gen_commands();
    let cmds_wrapped: Vec<CHWrapper> = cmds.into_iter().map(|c| CHWrapper::Command(c.clone())).collect();
    let mut dec_hsk = CHDecoder::Handshake(Vec::with_capacity(64));
    let mut dec_cmd = CHDecoder::Command(CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN));
    test_encode_decode(&mut dec_hsk, &hsks_wrapped)?;
    return test_encode_decode(&mut dec_cmd, &cmds_wrapped);
}

// =================================================================================================

// =================================================================================================
// Frame creation failure cases
// =================================================================================================

#[test]
fn encode_pass_zero_length() -> Result<(), Box<dyn Error>> {
    let data = vec![0u8; 0];
    let mut frame = [0u8; MAX_FRAME_LEN];
    let frame_size = create_frame(&mut frame, &data)?;
    // Even if input message is zero lenght, a crc will be calculated and appended
    // Thus, the actual data is 2 bytes not 0, so there will be the typical 1 byte overhead
    // [FRAME_DELIM, POINTER, CRC, CRC, FRAME_DELIM]
    // Since the CRC is known to be 0xFFFF (thus both bytes 0xFF) as long as the delimiter byte is
    // not 0xFF, POINTER will be 3 (past the end of the message)
    assert_eq!(frame_size, 5usize);
    assert_ne!(FRAME_DELIM, 0xFF);
    assert_eq!(
        &frame[0..frame_size],
        vec![FRAME_DELIM, 3, 0xFF, 0xFF, FRAME_DELIM]
    );
    return Ok(());
}

#[test]
fn encode_pass_max_len() -> Result<(), Box<dyn Error>> {
    let mut data = vec![0u8; MAX_MSG_LEN];
    let mut frame = vec![0u8; MAX_FRAME_LEN];
    let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
    rng.fill(&mut data);
    let frame_size = create_frame(&mut frame, &data)?;
    assert_ne!(frame_size, 0);
    assert!(frame_size > MAX_MSG_LEN); // Will be at least 1 overhead  byte per 254 data bytes
    assert!(frame_size < MAX_FRAME_LEN);
    assert_eq!(frame[0], FRAME_DELIM);
    assert_eq!(frame[frame_size - 1], FRAME_DELIM);
    return Ok(());
}

#[test]
fn encode_fail_too_long() -> Result<(), Box<dyn Error>> {
    let mut data = vec![0u8; MAX_MSG_LEN + 1];
    let mut frame = vec![0u8; MAX_FRAME_LEN];
    let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
    rng.fill(&mut data);
    let ret = create_frame(&mut frame, &data);
    assert!(matches!(ret, Err(EncodeError::MessageTooLongError)));
    return Ok(());
}

#[test]
fn encode_fail_dest_too_small() -> Result<(), Box<dyn Error>> {
    let mut data = vec![0u8; 100];
    let mut frame = vec![0u8; 100]; // Will be at least 1 overhead byte, so same size as data is too
    // small to be able to encode the frame
    let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
    rng.fill(&mut data);
    let ret = create_frame(&mut frame, &data);
    assert!(matches!(ret, Err(EncodeError::DestBufTooSmallError)));
    return Ok(());
}

// =================================================================================================

// =================================================================================================
// Frame parse failure cases
// =================================================================================================

fn make_parse_case_frame<const N: usize>() -> Vec<u8> {
    let mut data = vec![0u8; N];
    let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
    rng.fill(&mut data);
    let mut frame = vec![0u8; MAX_FRAME_LEN];
    let frame_size = create_frame(&mut frame, &data).unwrap();
    assert_ne!(frame_size, 0);
    frame.resize(frame_size, 0);
    return frame;
}

#[test]
fn parse_pass_zero_length_message() -> Result<(), Box<dyn Error>> {
    let frame = make_parse_case_frame::<0>();
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    for i in 0..frame.len() {
        let b = frame[i];
        let res = parse_frame_byte(&mut dec, &b);
        // Since the message is zero bytes (frame is just delimiters, overhead, and CRC)
        // Even once fully parsed this will still return Ok(0) since there is not actually a message
        // to handle. The point is that it doesn't return an error
        assert!(matches!(res, Ok(0)));
    }
    return Ok(());
}

#[test]
fn parse_pass_max_length_message() -> Result<(), Box<dyn Error>> {
    let frame = make_parse_case_frame::<MAX_MSG_LEN>();
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    for i in 0..frame.len() {
        let b = frame[i];
        let res = parse_frame_byte(&mut dec, &b);
        if i == frame.len() - 1 {
            assert!(matches!(res, Ok(n) if n != 0));
        } else {
            assert!(matches!(res, Ok(0)));
        }
    }
    return Ok(());
}

#[test]
fn parse_fail_too_long() -> Result<(), Box<dyn Error>> {
    // Manually create a too long frame (create_frame should refuse to do so)
    let mut data = vec![0u8; MAX_MSG_LEN + 1];
    let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
    rng.fill(&mut data);
    let mut frame = [0u8; calc_max_frame_len(MAX_MSG_LEN + 1)];
    frame[0] = FRAME_DELIM;
    let mut enc = CobsEncoder::new(&mut frame[1..]);
    enc.push(&data)?;
    let crc: u16 = 0xFFFF;
    enc.push(&crc.to_le_bytes())?; // Fake CRC (should fail before checking this value anyway)
    let frame_size = enc.finalize() + 2;
    frame[frame_size - 1] = FRAME_DELIM;

    // Make sure too long error if the cobs decoder buffer is too small
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    for i in 0..frame_size {
        let b = frame[i];
        let res = parse_frame_byte(&mut dec, &b);
        if i == frame_size - 2 {
            // Should exceed the decoder's buffer here since this will be a data byte not a
            // delimiter byte in this case
            assert!(matches!(res, Err(ParseError::MessageTooLongError)));
        } else if i == frame_size - 1 {
            // Will get an error about invalid cobs frame since buffer was full which becomes an
            // integrity error after we get the too long error. this is intended as if such a
            // message is recieved it almost always means somthing was corrupted during transmit
            assert!(matches!(res, Err(ParseError::MessageIntegrityError)));
        } else {
            assert!(matches!(res, Ok(0)));
        }
    }

    // Also make sure it fails if the decoder is large enough, but MAX_MSG_LEN is exceeded
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + 1 + CRC_LEN); // This is technically large enough
    for i in 0..frame_size {
        let b = frame[i];
        let res = parse_frame_byte(&mut dec, &b);
        if i == frame_size - 1 {
            // Get this only on the last byte since the buffer should be large enough
            assert!(matches!(res, Err(ParseError::MessageTooLongError)));
        } else {
            assert!(matches!(res, Ok(0)));
        }
    }
    return Ok(());
}

#[test]
fn parse_pass_zero_payload_message() -> Result<(), Box<dyn Error>> {
    let frame: Vec<u8> = vec![FRAME_DELIM, FRAME_DELIM];
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    for i in 0..frame.len() {
        let b = frame[i];
        let res = parse_frame_byte(&mut dec, &b);
        // Zero length messages should be ignored without error
        assert!(matches!(res, Ok(0)));
    }
    return Ok(());
}

#[test]
fn parse_fail_small_payload_message() -> Result<(), Box<dyn Error>> {
    let frame: Vec<u8> = vec![FRAME_DELIM, FRAME_DELIM ^ 0xFF, FRAME_DELIM];
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    for i in 0..frame.len() {
        let b = frame[i];
        let res = parse_frame_byte(&mut dec, &b);
        if i == frame.len() - 1 {
            // Will fail to valdiate CRC because message has too few bytes to contain a CRC but had
            // more than zero bytes
            assert!(matches!(res, Err(ParseError::MessageIntegrityError)));
        } else {
            // Should not fail until full message is parsed
            assert!(matches!(res, Ok(0)));
        }
    }
    return Ok(());
}

#[test]
fn parse_fail_with_crc_tamper() -> Result<(), Box<dyn Error>> {
    let mut frame = make_parse_case_frame::<100>();
    let crc_pos = frame.len() - 2; // Last byte is FRAME_DELIM, next to last is part of CRC
    frame[crc_pos] ^= 0xFF;
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    for i in 0..frame.len() {
        let b = frame[i];
        let res = parse_frame_byte(&mut dec, &b);
        if i == frame.len() - 1 {
            assert!(matches!(res, Err(ParseError::MessageIntegrityError)));
        } else {
            // Should not fail until full message is parsed
            assert!(matches!(res, Ok(0)));
        }
    }
    return Ok(());
}

#[test]
fn parse_fail_with_cobs_tamper() -> Result<(), Box<dyn Error>> {
    // Manually make a frame so we can know exactly where the first FRAME_DELIM byte is
    let mut data = vec![0u8; 100];
    let mut rng = StdRng::seed_from_u64(11849302758492014839); // arbitrary seed
    rng.fill(&mut data);
    for it in data.iter_mut() {
        if *it == FRAME_DELIM {
            *it = FRAME_DELIM ^ 0xFF;
        }
    }
    let delim_pos = 10; // Keep this under 253 (not 254 in this case b/c we need to add 1 below)
    data[delim_pos] = FRAME_DELIM;
    let mut frame = [0u8; MAX_FRAME_LEN];
    let frame_size = create_frame(&mut frame, &data)?;

    // Index 0 will be a FRAM_DELIM
    // Index 1 will be the offset to the next delimiter, which we know is before byte 254 because it
    // is placed at a fixed position above. This means if we modify the value, the decoder should
    // encounter an illegal frame where the offset is too far breaking reconstruction of the rest of
    // the data frame and eventually leading to a second FRAME_DELIM being seen. This causes an
    // InvalidFrame error with the decoder, which is expected to be treated as a message integrity
    // error (as the assumption is that a legal message was sent but became corrupted)
    frame[1] += 1; // Add 1 to the offset messing up the rest of the frame

    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    for i in 0..frame_size {
        let b = frame[i];
        let res = parse_frame_byte(&mut dec, &b);
        if res.is_err() {
            // First error is integrity error from when decoder hits something illegal
            assert!(matches!(res, Err(ParseError::MessageIntegrityError)));
            return Ok(());
        }
    }
    assert!(false); // Never got an error
    unreachable!("See above assert");
}

// =================================================================================================

// =================================================================================================
// Misc test cases
// =================================================================================================

/// Test handshake encoding and parsing work as originally designed
/// These test cases may not be modified. If they fail, something with handshaking has changed
/// which will **always** break backwards compatability and the ability to negotiate protocol
/// versions between client and server. Handshakes must remain unchanged
/// These tests attempt to detect if anything is ever inadvertantly impacted
#[test]
fn handshake_remains_unchanged() -> Result<(), Box<dyn Error>> {
    // version_numbers, encoded_bytes
    // NOTE: All must end with PROTOCOL_INVALID
    // NOTE: PROTOCOL_INVLAID must remain 0, thus it is hard-coded here
    let pairs: &[(Vec<u32>, Vec<u8>)] = &[
        (vec![0], vec![0, 0, 0, 0]),
        (vec![1, 0], vec![1, 0, 0, 0, 0, 0, 0, 0]),
        (vec![2, 0], vec![2, 0, 0, 0, 0, 0, 0, 0]),
        (vec![3, 0], vec![3, 0, 0, 0, 0, 0, 0, 0]),
        (vec![10746, 0], vec![0xFA, 0x29, 0, 0, 0, 0, 0, 0]),
        (
            vec![3, 2, 1, 0],
            vec![3, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0],
        ),
        (
            vec![10, 8, 7, 6, 1, 0],
            vec![
                10, 0, 0, 0, 8, 0, 0, 0, 7, 0, 0, 0, 6, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
            ],
        ),
        (
            vec![10746, 962, 2, 0],
            vec![0xFA, 0x29, 0, 0, 0xC2, 0x03, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0],
        ),
        (vec![828434934, 0], vec![0xF6, 0xE9, 0x60, 0x31, 0, 0, 0, 0]),
    ];

    // Check handshake encoding
    println!("Testing handshake creation");
    for (versions, expected_bytes) in pairs {
        println!("Encoding: {:?}", versions);
        let mut buffer: VecDeque<u8> = VecDeque::with_capacity(64);
        let len = Handshake(versions.clone()).encode(&mut buffer)?;
        let actual_bytes = &buffer.make_contiguous()[0..len];
        assert_eq!(actual_bytes, expected_bytes);
    }

    // Check handshake decoding
    println!("Testing handshake parsing");
    for (expected_versions, bytes) in pairs {
        println!("Decoding: {:?}", bytes);
        let mut dec: Vec<u8> = Vec::with_capacity(64);
        for i in 0..bytes.len() {
            let b = bytes[i];
            match Handshake::parse(&mut dec, &b)? {
                None => {
                    // Should get Ok(None) until all bytes have been parsed
                    assert_ne!(i, bytes.len() - 1);
                }
                Some(actual_verions) => {
                    // After last byte, expect versions
                    assert_eq!(i, bytes.len() - 1);
                    assert_eq!(actual_verions.0, *expected_versions);
                }
            }
        }
    }
    return Ok(());
}

/// Sanity check handshake constants. These rules must never change!!!
#[test]
fn handshake_constants_valid() {
    assert_eq!(PROTOCOL_INVALID, 0u32);
    assert_ne!(PROTOCOL_VERSION, PROTOCOL_INVALID);
}

/// Make sure handshake creation always adds PROTOCOL_INVALID as a terminator even if it wasn't
/// explicitly provided in the input list of versions
#[test]
fn handshake_includes_terminator() -> Result<(), Box<dyn Error>> {
    // Ensure each of the following inputs to encode result in PROTOCOL_INVALID being included in
    // the output bytes whether or not it was explicitly included
    let inputs: &[Vec<u32>] = &[
        vec![],
        vec![PROTOCOL_INVALID],
        vec![PROTOCOL_VERSION],
        vec![PROTOCOL_VERSION, PROTOCOL_INVALID],
        vec![PROTOCOL_VERSION + 1, PROTOCOL_VERSION],
        vec![PROTOCOL_VERSION + 1, PROTOCOL_VERSION, PROTOCOL_INVALID],
    ];
    for versions in inputs {
        println!("Checking {:?}", versions);
        let mut buffer: VecDeque<u8> = VecDeque::with_capacity(64);
        let len = Handshake(versions.clone()).encode(&mut buffer)?;
        let bytes = &buffer.make_contiguous()[0..len];
        let exp_len = if versions.last().is_some_and(|it| *it == PROTOCOL_INVALID) {
            versions.len() * 4
        } else {
            (versions.len() + 1) * 4
        };
        assert_eq!(len, exp_len);
        assert_eq!(bytes[len - 1], 0u8);
        assert_eq!(bytes[len - 2], 0u8);
        assert_eq!(bytes[len - 3], 0u8);
        assert_eq!(bytes[len - 4], 0u8);
    }
    return Ok(());
}

/// Ensure PROTOCOL_INVALID is not duplicated as the receiving side may stop processing data as part
/// of handshakes after it receives the first PROTOCOL_INVALID
#[test]
fn handshake_single_terminator() -> Result<(), Box<dyn Error>> {
    let mut buffer: VecDeque<u8> = VecDeque::with_capacity(64);
    let len = Handshake(vec![PROTOCOL_VERSION, PROTOCOL_INVALID, PROTOCOL_INVALID])
        .encode(&mut buffer)?;
    let bytes = &buffer.make_contiguous()[0..len];
    assert_eq!(len, 8);
    assert_eq!(bytes[len - 1], 0u8);
    assert_eq!(bytes[len - 2], 0u8);
    assert_eq!(bytes[len - 3], 0u8);
    assert_eq!(bytes[len - 4], 0u8);
    return Ok(());
}

/// Check known CRC16-CCITT-FALSE values
#[test]
fn crc_calc() {
    assert_eq!(ccitt_false(&[]), 0xFFFF);
    println!("{:X?}", "123456789".as_bytes());
    assert_eq!(ccitt_false("123456789".as_bytes()), 0x29B1);
    assert_eq!(ccitt_false("A".as_bytes()), 0xB915);
    assert_eq!(ccitt_false("abc".as_bytes()), 0x514A);
    assert_eq!(ccitt_false("Hello, World!".as_bytes()), 0x67DA);
    assert_eq!(ccitt_false(&[0]), 0xE1F0);
    assert_eq!(ccitt_false(&[0xFF]), 0xFF00);
    assert_eq!(ccitt_false(&[0x12, 0x34, 0x56, 0x78]), 0x30EC);
    assert_eq!(
        ccitt_false(&[0x1, 0x2, 0x3, 0x4, 0x5, 0x6, 0x7, 0x8]),
        0x4792
    );
}

// =================================================================================================
