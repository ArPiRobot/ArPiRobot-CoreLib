use cobs::CobsDecoderOwned;

use crate::{NtPair, NtValue, protocol::{CRC_LEN, MAX_MSG_LEN, Message}, server::ports::PortReader};
use std::{collections::VecDeque, io::{self, Cursor, Read}, ops::{Deref, DerefMut}};

pub struct NonBlockingCursor<T> (Cursor<T>);
impl<T> Deref for NonBlockingCursor<T> {
    type Target = Cursor<T>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl<T> DerefMut for NonBlockingCursor<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}
impl<T: AsRef<[u8]>> Read for NonBlockingCursor<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match self.0.read(buf)? {
            0 => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "vector empty",
            )),
            n => Ok(n),
        }
    }
}

// =================================================================================================
// Test port reader functionality
// =================================================================================================

// NOTE: All tests in this section rely on the assumption that parsing and encoding of messages
// works as expected. Encode / parse functionality is tested as part of the protocol module tests

/// Generate a test message
macro_rules! test_message {
    ($n:expr) => {
        NtPair{
            key: format!("Message {}", $n),
            value: NtValue::String(format!("Test message #{}", $n))
        }
    };
}

/// Encode and chunk a message
fn encode_and_chunk(msg: &impl Message, num_chunks: usize) -> Vec<NonBlockingCursor<Vec<u8>>> {
    let mut buffer: VecDeque<u8> = VecDeque::new();
    msg.encode(&mut buffer).unwrap();
    let mut chunks: Vec<NonBlockingCursor<Vec<u8>>> = Vec::new();
    let chunk_size = buffer.len().div_ceil(num_chunks);
    let rem = buffer.len() - (num_chunks * chunk_size);
    let slice = buffer.make_contiguous();
    for ch in slice.chunks(chunk_size) {
        chunks.push(NonBlockingCursor(Cursor::new(ch.to_vec())));
    }
    if rem > 0 {
        let last_chunk = &slice[slice.len().saturating_sub(rem)..];
        chunks.push(NonBlockingCursor(Cursor::new(last_chunk.to_vec())));
    }
    return chunks;
}

/// Test a port reader by feeding it the set of inputs sequentially and ensure it parses a given set
/// of output messages as expected.
fn port_reader_test(
    inputs: &mut [impl Read],
    outputs: &[NtPair],
) {
    let mut pr = PortReader::<NtPair>::new("test port");
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let mut output_idx = 0;

    // Read each input
    for input_idx in 0..inputs.len() {
        let input = &mut inputs[input_idx];
        match pr.read(input, &mut dec) {
            Ok(msg) => {
                // Ensure there is another expected output and that it matches the parsed message
                assert_ne!(output_idx, outputs.len());
                assert_eq!(msg, outputs[output_idx]);
                output_idx += 1;
            }
            Err(e) => {
                // Only would block errors are acceptable
                assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
            }
        }
    }

    // Ensure all expected outputs were seen
    assert_eq!(output_idx, outputs.len());
}

/// Test port reader with a single message in a single read operation
#[test]
fn port_reader_single_vector_single_message() {
    let mut inputs: Vec<NonBlockingCursor<Vec<u8>>> = Vec::new();
    let mut outputs: Vec<NtPair> = Vec::new();
    
    // First message in 1 chunk
    outputs.push(test_message!(1));
    inputs.extend(encode_and_chunk(outputs.last().unwrap(), 1));

    // Run the test
    port_reader_test(&mut inputs, &outputs);
}

// =================================================================================================
