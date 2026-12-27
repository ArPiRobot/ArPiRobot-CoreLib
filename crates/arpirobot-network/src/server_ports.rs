use crate::{
    Command, LogEntry, NtPair,
    protocol::{
        CRC_LEN, ControllerData, Encode, EncodeError, Handshake, MAX_MSG_LEN, Message, Parse,
        ParseError,
    },
};
use cobs::CobsDecoderOwned;
use log::{debug, error, info, warn};
use mio::{
    Interest, Registry, Token, Waker,
    net::{TcpListener, TcpStream, UdpSocket},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    io::{IoSlice, Read, Write},
    sync::Mutex,
};
use std::{
    io,
    net::{IpAddr, SocketAddr},
};

// =================================================================================================
// Port reader for TCP and UDP
// =================================================================================================

struct PortReader<MsgType: Parse> {
    port_name: &'static str,
    data: [u8; 1024],
    start: usize, // inclusive
    end: usize,   // exclusive
    _phantom: std::marker::PhantomData<MsgType>,
}
impl<MsgType: Parse> PortReader<MsgType> {
    fn new(port_name: &'static str) -> Self {
        return Self {
            port_name: port_name,
            data: [0; 1024],
            start: 0,
            end: 0,
            _phantom: std::marker::PhantomData,
        };
    }
    fn read(
        &mut self,
        source: &mut impl Read,
        dec: &mut MsgType::DecoderType,
    ) -> io::Result<MsgType> {
        // Read until there is no more data (requirement for mio event polling to work) or we get
        // a message (in which case the caller is responsible for calling until there is not more
        // data to be read (WouldBlock error)
        loop {
            if self.start != self.end {
                // Chunk is empty (nothing left from a previous read). Read more data now
                match source.read(&mut self.data) {
                    Ok(n) => {
                        self.start = 0;
                        self.end = n;
                        if n == 0 {
                            // Got an EoF from the client (clean disconnect)
                            info!("Client disconnected from {} port", self.port_name);
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionAborted,
                                "Client disconnected",
                            ));
                        }
                    }
                    Err(e) => {
                        match e.kind() {
                            // No more data to read
                            io::ErrorKind::WouldBlock => return Err(e),

                            // Syscall interrupted, call again
                            io::ErrorKind::Interrupted => {}

                            // Other errors indicate client closed without EOF
                            _ => {
                                // Client connection lost
                                self.start = 0;
                                self.end = 0;
                                error!("Client connection lost on {} port", self.port_name);
                                return Err(e);
                            }
                        }
                    }
                }
            } else {
                // Chunk (still) has data in it. Handle from where it was left off previously
                while self.start < self.end {
                    let m = MsgType::parse(dec, &self.data[self.start]);
                    self.start += 1;
                    match m {
                        Ok(None) => {}               // No message yet. Keep parsing
                        Ok(Some(m)) => return Ok(m), // Got a message
                        Err(ParseError::MessageTooLongError) => {
                            warn!("{} client sent a message that was too long", self.port_name);
                        }
                        Err(ParseError::MessageIntegrityError) => {
                            debug!("Received corrupted message on {} port", self.port_name);
                        }
                        Err(ParseError::DeserializeError(_)) => {
                            debug!("Failed to deserialize message on {} port", self.port_name);
                        }
                    }
                }
            }
        }
    }
    fn reset(&mut self, dec: &mut MsgType::DecoderType) {
        self.start = 0;
        self.end = 0;
        MsgType::reset(dec);
    }
}

// =================================================================================================

// =================================================================================================
// Port writer for TCP and UDP
// =================================================================================================

struct PortWriter<MsgType: Encode> {
    port_name: &'static str,
    wbuffer: Mutex<VecDeque<u8>>, // Store bytes pending writing
    waker: Waker,                 // Used to wake event loop
    _phantom: std::marker::PhantomData<MsgType>,
}
impl<MsgType: Encode> PortWriter<MsgType> {
    pub fn new(
        port_name: &'static str,
        registry: &Registry,
        wbuf_token: Token,
    ) -> io::Result<Self> {
        let waker = Waker::new(registry, wbuf_token)?;
        return Ok(Self {
            port_name: port_name,
            wbuffer: Mutex::new(VecDeque::with_capacity(1024)),
            waker: waker,
            _phantom: std::marker::PhantomData,
        });
    }
    pub fn queue_write(&self, msg: &MsgType) -> io::Result<()> {
        let mut buf = self.wbuffer.lock().unwrap();
        self.waker.wake()?; // Wake first in case wake fails
        match msg.encode(&mut buf) {
            Ok(written) => debug!("Wrote {} bytes to {} port", written, self.port_name),
            Err(e) => {
                error!("BUG: Failed to encode message. {}", e);
                match e {
                    EncodeError::MessageTooLongError => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Failed to create data frame because input data exceeded legal message size",
                        ));
                    }
                    EncodeError::DestBufTooSmallError => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "Failed to create data frame because a buffer was too small",
                        ));
                    },
                    EncodeError::SerializeError(_) => {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "Serialize failed"));
                    }
                }
            }
        }
        return Ok(());
    }
    pub fn flush_writes(&mut self, sink: &mut impl Write) -> io::Result<()> {
        let mut buf = self.wbuffer.lock().unwrap();
        loop {
            let (slice1, slice2) = buf.as_slices(); // Ring buffer may be 1 or 2 contiguous slices
            let io_slices = [IoSlice::new(slice1), IoSlice::new(slice2)];
            match sink.write_vectored(&io_slices) {
                Ok(n) => {
                    buf.drain(..n); // Wrote n bytes. Remove from the buffer
                    if buf.is_empty() {
                        return Ok(()); // Buffer is empty, done writing
                    } else {
                        // Did not finish writing. Caller is expected to poll for when port becomes
                        // writable again
                        return Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "Write incomplete, would block.",
                        ));
                    }
                }
                Err(e) => {
                    if e.kind() == io::ErrorKind::Interrupted {
                        // Syscall interrupted. Just retry the write
                    } else {
                        // Got an actual error
                        return Err(e);
                    }
                }
            }
        }
    }
    pub fn reset(&mut self) {
        let mut buf = self.wbuffer.lock().unwrap();
        buf.clear();
    }
}

// =================================================================================================

// =================================================================================================
// Internal (shared) TCP port functionality
// =================================================================================================

struct TcpPortInternal<MsgType: Message> {
    listener: TcpListener,       // TCP server
    stream: Option<TcpStream>,   // Single connected client
    stream_registered: bool,     // True if polling the client for events
    name: &'static str,          // Human readable port name
    reader: PortReader<MsgType>, // Port reader and state
    writer: PortWriter<MsgType>, // Port writer and state
    client_token: Token,         // Token for polling connected client
}
impl<MsgType: Message> TcpPortInternal<MsgType> {
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self> {
        let mut listener = TcpListener::bind(address)?;
        registry.register(&mut listener, listener_token, Interest::READABLE)?;
        return Ok(Self {
            listener: listener,
            stream: None,
            stream_registered: false,
            name: name,
            reader: PortReader::new(name),
            writer: PortWriter::new(name, registry, wbuf_token)?,
            client_token: client_token,
        });
    }
    fn read(&mut self, dec: &mut MsgType::DecoderType) -> io::Result<MsgType> {
        if let Some(s) = &mut self.stream {
            return self.reader.read(s, dec);
        }
        error!(
            "Attempted to read from {} port, but no client was connected",
            self.name
        );
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "No client is connected",
        ));
    }
    fn queue_write(&mut self, msg: &MsgType) -> io::Result<()> {
        return self.writer.queue_write(msg);
    }
    fn flush_writes(&mut self) -> io::Result<()> {
        let Some(stream) = &mut self.stream else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "No client connected",
            ));
        };
        return self.writer.flush_writes(stream);
    }
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)> {
        let mut accepted_ip = None;
        let mut rejected_ips = Vec::new();
        // Accept until we get WouldBlock error otherwise the mio event may not fire again
        loop {
            match self.listener.accept() {
                Ok((s, a)) => {
                    if self.stream.is_none() {
                        self.stream = Some(s);
                        accepted_ip = Some(a.ip());
                    } else {
                        warn!("Got multiple connections on {} port", self.name);
                        rejected_ips.push(a.ip());
                        drop(s);
                    }
                }
                Err(e) => {
                    match e.kind() {
                        io::ErrorKind::WouldBlock => break, // No more connections to accept

                        // Syscall interrupted, call again
                        io::ErrorKind::Interrupted => {}

                        // Other errors indicate client closed without EOF
                        _ => {
                            warn!("Failed to accept client on {} port", self.name);
                            return Err(e);
                        }
                    }
                }
            }
        }
        return Ok((accepted_ip, rejected_ips));
    }
    fn drop_client(&mut self, registry: Option<&Registry>) {
        if let Some(s) = &mut self.stream
            && let Some(r) = registry
            && self.stream_registered
        {
            if let Err(_) = r.deregister(s) {
                error!("Poll dregistre failed on {} port", self.name);
            }
            self.stream_registered = false;
        } else if self.stream.is_some() && self.stream_registered {
            // This is indicative of a server bug, but still drop the client connection
            error!(
                "BUG: Client on {} port disconnected without proper deregistration. Event loop will be broken now!",
                self.name
            );
        }
        self.stream = None; // Will drop the old stream if it was not none
    }
    fn poll(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        let Some(s) = &mut self.stream else {
            return Ok(());
        };
        if let Some(i) = interest {
            // Trying to either register for the first time, or change interest if already polling
            self.stream_registered = true;
            return registry.register(s, self.client_token, i);
        } else if self.stream_registered {
            // Trying to deregister
            self.stream_registered = false;
            if let Err(_) = registry.deregister(s) {
                error!("Poll dregistre failed on {} port", self.name);
            }
            return Ok(());
        } else {
            // Calling deregister if not previously registered is undefined behavior so just
            // silently succeed in deregistration
            return Ok(());
        }
    }
    fn client_ip(&self) -> Option<IpAddr> {
        if let Some(s) = &self.stream {
            if let Ok(a) = s.peer_addr() {
                return Some(a.ip());
            }
        }
        return None;
    }
}

// =================================================================================================
// Internal (shared) UDP port functionality
// =================================================================================================

// NOTE: Implementation for writing to UDP ports here is untested as it is not currently used

// UDP Socket doesn't implement read/write traits
struct UdpSocketWithReadWrite {
    socket: UdpSocket,
    remote_ip: Option<IpAddr>,
    remote_port: Option<u16>,
}
impl Read for UdpSocketWithReadWrite {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.socket.recv_from(buf) {
                Ok((n, addr)) => {
                    if self.remote_ip.is_some_and(|ip| addr.ip() == ip) {
                        // Got a message from the correct IP. Ignore other messages or if no IP is
                        // set ignore all messages
                        if self.remote_port.is_none()
                            || self.remote_port.is_some_and(|port| port == addr.port())
                        {
                            // Either no remote port is set (in which case accept messages from any
                            // remote port) or the message is from the port we are listening from
                            return Ok(n);
                        }
                    }
                }
                Err(e) => {
                    // Pass all errors back up
                    return Err(e);
                }
            }
        }
    }
}
impl Write for UdpSocketWithReadWrite {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let (Some(rip), Some(rport)) = (&self.remote_ip, &self.remote_port) else {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Write on UDP not possible without remote ip and port set",
            ));
        };
        return self.socket.send_to(buf, SocketAddr::new(*rip, *rport));
    }
    fn flush(&mut self) -> io::Result<()> {
        return Ok(());
    }
}

struct UdpPortInternal<MsgType: Message> {
    socket: UdpSocketWithReadWrite, // UDP server
    socket_registered: bool,        // Is polling registered
    name: &'static str,             // Human readable port name
    reader: PortReader<MsgType>,    // Port reader and state
    writer: PortWriter<MsgType>,    // Port writer and state
    socket_token: Token,            // Token for polling the port
}
impl<MsgType: Message> UdpPortInternal<MsgType> {
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        socket_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self> {
        return Ok(Self {
            socket: UdpSocketWithReadWrite {
                socket: UdpSocket::bind(address)?,
                remote_ip: None,
                remote_port: None,
            },
            socket_registered: false,
            name: name,
            reader: PortReader::new(name),
            writer: PortWriter::new(name, registry, wbuf_token)?,
            socket_token: socket_token,
        });
    }
    fn read(&mut self, dec: &mut MsgType::DecoderType) -> io::Result<MsgType> {
        return self.reader.read(&mut self.socket, dec);
    }
    #[allow(dead_code)]
    fn queue_write(&mut self, msg: &MsgType) -> io::Result<()> {
        return self.writer.queue_write(msg);
    }
    #[allow(dead_code)]
    fn flush_writes(&mut self) -> io::Result<()> {
        return self.writer.flush_writes(&mut self.socket);
    }
    fn poll(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        if let Some(i) = interest {
            // Trying to either register for the first time, or change interest if already polling
            self.socket_registered = true;
            return registry.register(&mut self.socket.socket, self.socket_token, i);
        } else if self.socket_registered {
            // Trying to deregister
            self.socket_registered = false;
            if let Err(_) = registry.deregister(&mut self.socket.socket) {
                error!("Poll dregister failed on {} port", self.name);
            }
            return Ok(());
        } else {
            // Calling deregister if not previously registered is undefined behavior so just
            // silently succeed in deregistration
            return Ok(());
        }
    }
    #[allow(dead_code)]
    fn connect_full(&mut self, addr: &SocketAddr) {
        self.socket.remote_ip = Some(addr.ip());
        self.socket.remote_port = Some(addr.port());
    }
    fn connect_partial(&mut self, addr: &IpAddr) {
        self.socket.remote_ip = Some(*addr);
        self.socket.remote_port = None;
    }
    fn disconnect(&mut self) {
        self.socket.remote_ip = None;
        self.socket.remote_port = None;
    }
}

// =================================================================================================

// =================================================================================================
// Traits to be implemented by specific ports
// =================================================================================================

/// Public facing functions both TCP and UDP ports must provide
pub trait ServerPort<MsgType: Encode> {
    /// Read from this port until a message is found or until there is no more data to read
    fn read(&mut self) -> io::Result<MsgType>;

    /// Human readable name for this port
    fn name(&self) -> &str;

    /// Reset reading state
    fn reset_read_state(&mut self);

    /// Reset writing state
    fn reset_write_state(&mut self);

    /// Queue `data` to be written at the next write flush ([`flush_writes`])
    fn queue_write(&mut self, msg: &MsgType) -> io::Result<()>;

    /// Flush any queued write data to the connected client now. This will return Ok if the buffer
    /// is fully drained or if there is not data to write (this function should ideally only be
    /// called if there is data waiting, indicated either by an even from the waker or from polling
    /// the stream for writable events).
    /// If this function returns a WouldBlock error, the caller should start polling for writable
    /// events and call this function again when one is received until it gets Ok response
    fn flush_writes(&mut self) -> io::Result<()>;

    /// Start/stop polling for events on this port. Events will be registered on the
    /// given `registry` using the stored token from the [`bind`] function
    fn poll(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()>;
}

/// Public facing functions TCP ports must provide
pub trait ServerTcpPort<MsgType: Encode>: ServerPort<MsgType> {
    /// Bind the listener to the given `address` and configure polling for listener readable events
    /// on the given `registry` using the `listener_token`. The provided `name` is a human readable
    /// name that will be used in logs generated by this port. The provided `client_token` will be
    /// stored for use later when the [`poll`] function is called
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self>
    where
        Self: Sized;

    /// Accept incoming client connections. If this port does not yet have a client, the connection
    /// will be accepted and stored. Subsequent connections will be rejected and dropped. This
    /// function will return the IP address of the accepted connection (if one) and a vector of the
    /// IPs of rejected connections (if any)
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)>;

    /// Drop a connected client if any. If the client previously had events registered for polling,
    /// it is required to pass the same `registry` here so it can be properly deregistered before
    /// the connection is dropped
    fn drop_client(&mut self, registry: Option<&Registry>);

    /// Get IP address of connected client
    fn client_ip(&self) -> Option<IpAddr>;
}

/// Public facing functions UDP ports must provide
pub trait ServerUdpPort<MsgType: Encode>: ServerPort<MsgType> {
    /// Bind the listener to the given `address`. Polling for socket readable events will be
    /// started later with the stored socket_token. The provided `name` is a human readable
    /// name that will be used in logs generated by this port.
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        socket_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self>
    where
        Self: Sized;

    /// Start listening from a specific address and port. This is required before writing to the UDP
    /// port will work.
    #[allow(dead_code)]
    fn connect_full(&mut self, addr: &SocketAddr);

    /// Start listing from a specific IP, but any port. This is sufficient for reading from the UDP
    /// port to work, but writing will fail.
    fn connect_partial(&mut self, addr: &IpAddr);

    /// Stop listening / sending
    fn disconnect(&mut self);
}

// =================================================================================================

// =================================================================================================
// Controller Port
// =================================================================================================

pub struct ControllerPort {
    udp: UdpPortInternal<ControllerData>,
    dec: CobsDecoderOwned,
}
impl ServerUdpPort<ControllerData> for ControllerPort {
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        socket_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self> {
        return Ok(Self {
            udp: UdpPortInternal::bind(name, address, registry, socket_token, wbuf_token)?,
            dec: CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN),
        });
    }

    fn connect_full(&mut self, addr: &SocketAddr) {
        self.udp.connect_full(addr);
    }

    fn connect_partial(&mut self, addr: &IpAddr) {
        self.udp.connect_partial(addr);
    }

    fn disconnect(&mut self) {
        self.udp.disconnect();
    }
}
impl ServerPort<ControllerData> for ControllerPort {
    fn read(&mut self) -> io::Result<ControllerData> {
        return self.udp.read(&mut self.dec);
    }

    fn name(&self) -> &str {
        return self.udp.name;
    }

    fn reset_read_state(&mut self) {
        self.udp.reader.reset(&mut self.dec);
    }

    fn reset_write_state(&mut self) {
        self.udp.writer.reset();
    }

    fn queue_write(&mut self, msg: &ControllerData) -> io::Result<()> {
        return self.udp.queue_write(msg);
    }

    fn flush_writes(&mut self) -> io::Result<()> {
        return self.udp.flush_writes();
    }

    fn poll(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        return self.udp.poll(registry, interest);
    }
}

// =================================================================================================

// =================================================================================================
// Command Port
// =================================================================================================

/// Command port parse implementation will need multiple decoders depending on message type
pub enum CHDecoder {
    Handshake(Vec<u8>),
    Command(CobsDecoderOwned),
}

/// Command port needs to work with either command or handshake message types
#[derive(Eq, PartialEq, Debug, Clone, Serialize, Deserialize)]
pub enum CHWrapper {
    Command(Command),
    Handshake(Handshake),
}
impl Parse for CHWrapper {
    type DecoderType = CHDecoder;
    fn parse(dec: &mut CHDecoder, b: &u8) -> Result<Option<Self>, ParseError> {
        match dec {
            CHDecoder::Command(dec) => match Command::parse(dec, b) {
                Ok(None) => return Ok(None),
                Ok(Some(cmd)) => return Ok(Some(CHWrapper::Command(cmd))),
                Err(e) => return Err(e),
            },
            CHDecoder::Handshake(dec) => match Handshake::parse(dec, b) {
                Ok(None) => return Ok(None),
                Ok(Some(hsk)) => return Ok(Some(CHWrapper::Handshake(hsk))),
                Err(e) => return Err(e),
            },
        };
    }
    fn reset(dec: &mut CHDecoder) {
        match dec {
            CHDecoder::Handshake(dec) => Handshake::reset(dec),
            CHDecoder::Command(dec) => Command::reset(dec),
        }
    }
}
impl Encode for CHWrapper {
    fn encode(&self, dest: &mut VecDeque<u8>) -> Result<usize, EncodeError> {
        match self {
            CHWrapper::Command(cmd) => return cmd.encode(dest),
            CHWrapper::Handshake(hsk) => return hsk.encode(dest),
        }
    }
}
impl Message for CHWrapper {}

pub struct CommandPort {
    tcp: TcpPortInternal<CHWrapper>,
    dec_hsk: CHDecoder,
    dec_cmd: CHDecoder,
    handshake_done: bool,
}
impl ServerTcpPort<CHWrapper> for CommandPort {
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self> {
        return Ok(Self {
            tcp: TcpPortInternal::bind(
                name,
                address,
                registry,
                listener_token,
                client_token,
                wbuf_token,
            )?,
            dec_hsk: CHDecoder::Handshake(Vec::with_capacity(8)),
            dec_cmd: CHDecoder::Command(CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN)),
            handshake_done: false,
        });
    }
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)> {
        return self.tcp.accept_client();
    }
    fn drop_client(&mut self, registry: Option<&Registry>) {
        self.reset_read_state();
        self.reset_write_state();
        return self.tcp.drop_client(registry);
    }
    fn client_ip(&self) -> Option<IpAddr> {
        return self.tcp.client_ip();
    }
}
impl ServerPort<CHWrapper> for CommandPort {
    fn read(&mut self) -> io::Result<CHWrapper> {
        if self.handshake_done {
            return self.tcp.read(&mut self.dec_cmd);
        } else {
            return self.tcp.read(&mut self.dec_hsk);
        }
    }
    fn name(&self) -> &str {
        return self.tcp.name;
    }
    fn reset_read_state(&mut self) {
        self.tcp.reader.reset(&mut self.dec_hsk);
        self.tcp.reader.reset(&mut self.dec_cmd);
        self.handshake_done = false;
    }
    fn reset_write_state(&mut self) {
        self.tcp.writer.reset();
    }
    fn queue_write(&mut self, msg: &CHWrapper) -> io::Result<()> {
        return self.tcp.queue_write(msg);
    }
    fn flush_writes(&mut self) -> io::Result<()> {
        return self.tcp.flush_writes();
    }
    fn poll(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        return self.tcp.poll(registry, interest);
    }
}

// =================================================================================================

// =================================================================================================
// Net Table Port
// =================================================================================================

pub struct NetTablePort {
    tcp: TcpPortInternal<NtPair>,
    dec: CobsDecoderOwned,
}
impl ServerTcpPort<NtPair> for NetTablePort {
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self> {
        return Ok(Self {
            tcp: TcpPortInternal::bind(
                name,
                address,
                registry,
                listener_token,
                client_token,
                wbuf_token,
            )?,
            dec: CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN),
        });
    }
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)> {
        return self.tcp.accept_client();
    }
    fn drop_client(&mut self, registry: Option<&Registry>) {
        self.reset_read_state();
        self.reset_write_state();
        return self.tcp.drop_client(registry);
    }
    fn client_ip(&self) -> Option<IpAddr> {
        return self.tcp.client_ip();
    }
}
impl ServerPort<NtPair> for NetTablePort {
    fn read(&mut self) -> io::Result<NtPair> {
        return self.tcp.read(&mut self.dec);
    }
    fn name(&self) -> &str {
        return self.tcp.name;
    }
    fn reset_read_state(&mut self) {
        self.tcp.reader.reset(&mut self.dec);
    }
    fn reset_write_state(&mut self) {
        self.tcp.writer.reset();
    }
    fn queue_write(&mut self, msg: &NtPair) -> io::Result<()> {
        return self.tcp.queue_write(msg);
    }
    fn flush_writes(&mut self) -> io::Result<()> {
        return self.tcp.flush_writes();
    }
    fn poll(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        return self.tcp.poll(registry, interest);
    }
}

// =================================================================================================

// =================================================================================================
// Log Port
// =================================================================================================

pub struct LogPort {
    tcp: TcpPortInternal<LogEntry>,
    dec: CobsDecoderOwned,
}
impl ServerTcpPort<LogEntry> for LogPort {
    fn bind(
        name: &'static str,
        address: SocketAddr,
        registry: &Registry,
        listener_token: Token,
        client_token: Token,
        wbuf_token: Token,
    ) -> io::Result<Self> {
        return Ok(Self {
            tcp: TcpPortInternal::bind(
                name,
                address,
                registry,
                listener_token,
                client_token,
                wbuf_token,
            )?,
            dec: CobsDecoderOwned::new(MAX_MSG_LEN + CRC_LEN),
        });
    }
    fn accept_client(&mut self) -> io::Result<(Option<IpAddr>, Vec<IpAddr>)> {
        return self.tcp.accept_client();
    }
    fn drop_client(&mut self, registry: Option<&Registry>) {
        self.reset_read_state();
        self.reset_write_state();
        return self.tcp.drop_client(registry);
    }
    fn client_ip(&self) -> Option<IpAddr> {
        return self.tcp.client_ip();
    }
}
impl ServerPort<LogEntry> for LogPort {
    fn read(&mut self) -> io::Result<LogEntry> {
        return self.tcp.read(&mut self.dec);
    }
    fn name(&self) -> &str {
        return self.tcp.name;
    }
    fn reset_read_state(&mut self) {
        self.tcp.reader.reset(&mut self.dec);
    }
    fn reset_write_state(&mut self) {
        self.tcp.writer.reset();
    }
    fn queue_write(&mut self, msg: &LogEntry) -> io::Result<()> {
        return self.tcp.queue_write(msg);
    }
    fn flush_writes(&mut self) -> io::Result<()> {
        return self.tcp.flush_writes();
    }
    fn poll(&mut self, registry: &Registry, interest: Option<Interest>) -> io::Result<()> {
        return self.tcp.poll(registry, interest);
    }
}

// =================================================================================================

