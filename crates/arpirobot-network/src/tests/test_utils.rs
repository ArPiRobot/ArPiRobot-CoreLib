use std::sync::OnceLock;

use bitvec::{order::Lsb0, vec::BitVec};
use rand::{Rng, RngExt, SeedableRng, distr::{Distribution, StandardUniform, Uniform}, rngs::StdRng};
use strum::EnumCount;
use crate::{Command, LogEntry, NtPair, NtValue, protocol::{ControllerData, DpadDirection, Handshake, LogLevel, PROTOCOL_INVALID}}; 
use bitvec::prelude::*;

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
// Test message generation
// =================================================================================================

pub const NUM_RANDOM_MSGS: usize = 50;

/// Generate controller data messages
pub fn gen_controller_data() -> &'static [ControllerData; NUM_RANDOM_MSGS] {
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
pub fn gen_handshakes() -> &'static [Handshake; NUM_RANDOM_MSGS] {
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
pub fn gen_commands() -> &'static [Command; Command::COUNT] {
    static ENV: OnceLock<[Command; Command::COUNT]> = OnceLock::new();
    return ENV.get_or_init(|| {
        core::array::from_fn(|idx| match Command::try_from(idx) {
            Ok(cmd) => cmd,
            Err(_) => panic!("Attempted to create illegal command"),
        })
    });
}

/// Generate NT messages
pub fn gen_ntpairs() -> &'static [NtPair; NUM_RANDOM_MSGS] {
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
pub fn gen_logentries() -> &'static [LogEntry; NUM_RANDOM_MSGS] {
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
