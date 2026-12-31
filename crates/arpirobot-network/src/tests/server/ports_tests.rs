use cobs::CobsDecoderOwned;
use mio::{Events, Poll, Token};
use super::*;

use crate::{
    NtPair, NtValue, protocol::{CRC_LEN, Encode, MAX_MSG_LEN, Message}, server::ports::{ControllerPort, PortReader, PortWriter, ServerUdpPort}, test_utils::gen_controller_data,
};
use std::{
    collections::VecDeque, error::Error, io::{self, Cursor, Read}, marker::PhantomData, net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket}, ops::{Deref, DerefMut}, str::FromStr, time::Duration,
};

pub struct NonBlockingCursor<T>(Cursor<T>);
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
            0 => Err(io::Error::new(io::ErrorKind::WouldBlock, "vector empty")),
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
        NtPair {
            key: format!("Message {}", $n),
            value: NtValue::String(format!("Test message #{}", $n)),
        }
    };
}

/// Encode and chunk a message
fn encode_and_chunk(msg: &impl Message, num_chunks: usize) -> Vec<NonBlockingCursor<Vec<u8>>> {
    let mut buffer: VecDeque<u8> = VecDeque::new();
    msg.encode(&mut buffer).unwrap();
    let mut chunks: Vec<NonBlockingCursor<Vec<u8>>> = Vec::new();
    let chunk_size = buffer.len().div_ceil(num_chunks);
    let slice = buffer.make_contiguous();
    for ch in slice.chunks(chunk_size) {
        chunks.push(NonBlockingCursor(Cursor::new(ch.to_vec())));
    }
    return chunks;
}

/// Test a port reader by feeding it the set of inputs sequentially and ensure it parses a given set
/// of output messages as expected.
fn port_reader_test(inputs: &mut [impl Read], outputs: &[NtPair]) {
    let mut pr = PortReader::<NtPair>::new("test port");
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);
    let mut output_idx = 0;

    // Read each input
    for input_idx in 0..inputs.len() {
        let input = &mut inputs[input_idx];
        // Required that caller of read functions repeat until wouldblock error to ensure that no
        // message is missed if a message is found mid read
        loop {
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
                    break; // break inner loop{} and move to next iteration of for loop (next input)
                }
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
    assert_eq!(inputs.len(), 1);
    assert_eq!(outputs.len(), 1);
    assert_ne!(inputs[0].get_ref().len(), 0);
    port_reader_test(&mut inputs, &outputs);
}

/// Test port reader with a single message split across multiple read operations
#[test]
fn port_reader_multi_vector_single_message() {
    let mut inputs: Vec<NonBlockingCursor<Vec<u8>>> = Vec::new();
    let mut outputs: Vec<NtPair> = Vec::new();

    // First message in 3 chunks
    outputs.push(test_message!(1));
    inputs.extend(encode_and_chunk(outputs.last().unwrap(), 3));

    // Run the test
    assert_eq!(inputs.len(), 3);
    assert_eq!(outputs.len(), 1);
    assert_ne!(inputs[0].get_ref().len(), 0);
    assert_ne!(inputs[1].get_ref().len(), 0);
    assert_ne!(inputs[2].get_ref().len(), 0);
    port_reader_test(&mut inputs, &outputs);
}

/// Test port reader with multiple messages in a single read operation
#[test]
fn port_reader_single_vector_multi_message() {
    let mut inputs: Vec<NonBlockingCursor<Vec<u8>>> = Vec::new();
    let mut outputs: Vec<NtPair> = Vec::new();

    // First message in 1 chunk
    outputs.push(test_message!(1));
    let chunks_a = encode_and_chunk(outputs.last().unwrap(), 1);
    assert_eq!(chunks_a.len(), 1); // Ensure only one chunk

    // Second message in 1 chunk
    outputs.push(test_message!(2));
    let chunks_b = encode_and_chunk(outputs.last().unwrap(), 1);
    assert_eq!(chunks_b.len(), 1); // Ensure only one chunk

    // Combine chunks into a single chunk
    let mut combined: Vec<u8> = Vec::new();
    combined.extend(chunks_a[0].get_ref());
    combined.extend(chunks_b[0].get_ref());
    inputs.push(NonBlockingCursor(Cursor::new(combined)));

    // Run the test
    assert_eq!(inputs.len(), 1);
    assert_eq!(outputs.len(), 2);
    assert_eq!(
        inputs[0].get_ref().len(),
        chunks_a[0].get_ref().len() + chunks_b[0].get_ref().len()
    );
    assert_ne!(inputs[0].get_ref().len(), 0);
    port_reader_test(&mut inputs, &outputs);
}

/// Test port reader with multiple messages in multiple read operations
#[test]
fn port_reader_multi_vector_multi_message() {
    let mut inputs: Vec<NonBlockingCursor<Vec<u8>>> = Vec::new();
    let mut outputs: Vec<NtPair> = Vec::new();

    // One message across 2 vectors
    outputs.push(test_message!(1));
    inputs.extend(encode_and_chunk(outputs.last().unwrap(), 2));

    // One message in one vector
    outputs.push(test_message!(2));
    inputs.extend(encode_and_chunk(outputs.last().unwrap(), 1));

    // Two messages in one vector
    outputs.push(test_message!(3));
    let chunks_a = encode_and_chunk(outputs.last().unwrap(), 1);
    assert_eq!(chunks_a.len(), 1); // Ensure only one chunk
    outputs.push(test_message!(4));
    let chunks_b = encode_and_chunk(outputs.last().unwrap(), 1);
    assert_eq!(chunks_b.len(), 1); // Ensure only one chunk
    let mut combined: Vec<u8> = Vec::new();
    combined.extend(chunks_a[0].get_ref());
    combined.extend(chunks_b[0].get_ref());
    inputs.push(NonBlockingCursor(Cursor::new(combined)));
    assert_eq!(
        inputs.last().unwrap().get_ref().len(),
        chunks_a[0].get_ref().len() + chunks_b[0].get_ref().len()
    );

    // Run the test
    assert_eq!(inputs.len(), 4);
    assert_eq!(outputs.len(), 4);
    assert_ne!(inputs[0].get_ref().len(), 0);
    assert_ne!(inputs[1].get_ref().len(), 0);
    assert_ne!(inputs[2].get_ref().len(), 0);
    assert_ne!(inputs[3].get_ref().len(), 0);
    port_reader_test(&mut inputs, &outputs);
}

/// Test port reader reset by resetting between a split message read and ensure just get would block
#[test]
fn port_reader_reset() {
    let mut pr = PortReader::<NtPair>::new("test port");
    let mut dec = CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN);

    let msg = test_message!(1);
    let mut chunks = encode_and_chunk(&msg, 2);
    assert_eq!(chunks.len(), 2);

    let mut res = pr.read(&mut chunks[0], &mut dec);
    assert!(matches!(res, Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    pr.reset(&mut dec);
    res = pr.read(&mut chunks[1], &mut dec);
    assert!(matches!(res, Err(e) if e.kind() == io::ErrorKind::WouldBlock));
}

// =================================================================================================

// =================================================================================================
// Test port writer functionality
// =================================================================================================

fn port_writer_test(message_sets: Vec<Vec<NtPair>>) -> Result<(), Box<dyn Error>> {
    let mut expected: Vec<u8> = Vec::new(); // Buffer holding the expected bytes to be written
    let mut sink: Vec<u8> = Vec::new(); // Buffer the port writer will write into
    let mut buf: VecDeque<u8> = VecDeque::new();

    let mut poll = mio::Poll::new()?;
    const TOKEN: Token = Token(1);
    let mut pw: PortWriter<NtPair> = PortWriter::new("test port", poll.registry(), TOKEN)?;
    let mut events: Events = Events::with_capacity(1);
    for msg_set in message_sets {
        // Queue all messages in the set
        for msg in msg_set {
            // Send the message
            pw.queue_write(&msg)?;

            // Encode the message manually and add it to expected data set
            msg.encode(&mut buf)?;
            expected.extend_from_slice(buf.make_contiguous());
            buf.clear();
        }

        // Ensure the wbuffer event fired afer queue
        poll.poll(&mut events, Some(Duration::ZERO))?;
        assert_eq!(events.iter().next().unwrap().token(), TOKEN);

        // Perform writes for this message set
        pw.flush_writes(&mut sink)?;
    }

    // Ensure everything was flushed and matches expected data bytes
    assert_ne!(sink.len(), 0);
    assert_eq!(sink.len(), expected.len());
    assert_eq!(sink, expected);
    return Ok(());
}

/// Test queue 1 message before flushing
#[test]
fn port_writer_queue_one_flush_once() -> Result<(), Box<dyn Error>> {
    port_writer_test(vec![vec![test_message!(1)]])?;
    return Ok(());
}

/// Test queue multiple messages before flushing once
#[test]
fn port_writer_queue_multi_flush_once() -> Result<(), Box<dyn Error>> {
    port_writer_test(vec![vec![
        test_message!(1),
        test_message!(2),
        test_message!(3),
    ]])?;
    return Ok(());
}

/// Test queue multiple messages across multiple flushes
#[test]
fn port_writer_queue_multi_flush_multi() -> Result<(), Box<dyn Error>> {
    port_writer_test(vec![
        vec![test_message!(1), test_message!(2), test_message!(3)],
        vec![test_message!(4), test_message!(5), test_message!(6)],
        vec![test_message!(7), test_message!(8), test_message!(9)],
    ])?;
    return Ok(());
}

/// Test port writer reset by resetting after a queue and ensure no data is written
#[test]
fn port_writer_reset() {
    let poll = mio::Poll::new().unwrap();
    const TOKEN: Token = Token(1);
    let mut pw: PortWriter<NtPair> = PortWriter::new("test port", poll.registry(), TOKEN).unwrap();

    let msg = test_message!(1);
    pw.queue_write(&msg).unwrap();
    pw.reset();

    let mut sink: Vec<u8> = Vec::new();
    pw.flush_writes(&mut sink).unwrap();
    assert_eq!(sink.len(), 0);
}

// =================================================================================================

// =================================================================================================
// Tests for individual ports
// =================================================================================================

const SOCKET_TOKEN: Token = Token(1);
const WBUF_TOKEN: Token = Token(1);

struct UdpTester<PortType: ServerUdpPort<MsgType>, MsgType: Message> {
    poll: Poll,
    port: PortType,
    remote: UdpSocket, 
    remote2: UdpSocket,
    _phantom: PhantomData<MsgType>,
}
impl<PortType: ServerUdpPort<MsgType>, MsgType: Message> UdpTester<PortType, MsgType> {
    fn new() -> Self {
        let poll = Poll::new().unwrap();
        let port = PortType::bind(
            "test", 
            SocketAddr::from_str("127.0.0.1:0").unwrap(),
            &poll.registry(),
            SOCKET_TOKEN,
            WBUF_TOKEN,
        ).unwrap();
        let remote = UdpSocket::bind("127.0.0.1:0").unwrap();
        let remote2 = UdpSocket::bind("127.0.0.1:0").unwrap();
        remote.connect(port.local_addr().unwrap()).unwrap();
        remote2.connect(port.local_addr().unwrap()).unwrap();
        assert_ne!(remote2.local_addr().unwrap().port(), remote.local_addr().unwrap().port());
        return Self{
            poll: poll,
            port: port,
            remote: remote,
            remote2: remote2,
            _phantom: PhantomData,
        };
    }
}

fn test_udp_read<PortType: ServerUdpPort<MsgType>, MsgType: Message>(msg: &MsgType){
    let mut udp: UdpTester<PortType, MsgType> = UdpTester::new();
    let mut msgbuf: VecDeque<u8> = VecDeque::new();
    msg.encode(&mut msgbuf).unwrap();
    let msg_data = msgbuf.make_contiguous();

    // Ensure reading fails before connect is called
    udp.remote.send("This is a test message".as_bytes()).unwrap();
    let mut res = udp.port.read();
    assert!(matches!(res, Err(e) if e.kind() == io::ErrorKind::WouldBlock));

    // Ensure reading works after connect partial is called
    udp.port.connect_partial(&udp.remote.local_addr().unwrap().ip());
    udp.remote.send(&msg_data).unwrap();
    res = udp.port.read();
    assert!(matches!(res, Ok(m) if m == *msg));
    udp.port.reset_read_state();

    // Ensure reading works from other remote port numbers after partial connect
    udp.remote2.send(&msg_data).unwrap();
    res = udp.port.read();
    assert!(matches!(res, Ok(m) if m == *msg));
    udp.port.reset_read_state();
    
    // Ensure reading fails from other remote ips after partial connect
    udp.port.disconnect();
    udp.port.connect_partial(&IpAddr::from_str("123.123.123.123").unwrap());
    udp.remote.send(&msg_data).unwrap();
    res = udp.port.read();
    assert!(matches!(res, Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    udp.port.reset_read_state();

    // Ensure reading works from correct remote after full connect
    udp.port.disconnect();
    udp.port.connect_full(&udp.remote.local_addr().unwrap());
    udp.remote.send(&msg_data).unwrap();
    res = udp.port.read();
    assert!(matches!(res, Ok(m) if m == *msg));
    udp.port.reset_read_state();

    // Ensure reading fails from different ports (same ip) after full connect
    udp.remote2.send(&msg_data).unwrap();
    res = udp.port.read();
    assert!(matches!(res, Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    udp.port.reset_read_state();
    
    // Ensure reading fails from different ips after full connect
    let mut wrong_addr_right_port = udp.remote.local_addr().unwrap();
    wrong_addr_right_port.set_ip(IpAddr::from_str("123.123.123.123").unwrap());
    udp.port.connect_full(&wrong_addr_right_port);
    udp.remote.send(&msg_data).unwrap();
    res = udp.port.read();
    assert!(matches!(res, Err(e) if e.kind() == io::ErrorKind::WouldBlock));
    udp.port.reset_read_state();
}

// TODO: test write

// TODO: test polling

#[test]
fn controller_port_read() {
    let msgs = gen_controller_data();
    test_udp_read::<ControllerPort, ControllerData>(&msgs[0]);
}

// TODO: TCP ports

// =================================================================================================
