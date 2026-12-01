//! The Epson **IS** network transport on TCP port 1865, which carries ESC/I-2.
//!
//! ```text
//! off size
//!  0   2   'I' 'S'
//!  2   1   packet type
//!  3   1   data type / subtype
//!  4   1   flags (scanner sets 0x10 in the connect reply: timeout TLV supported)
//!  5   1   header size = 0x0C
//!  6   4   payload length, big endian
//! 10   2   reserved = 0
//! ```
//!
//! The `0x20`/`0xA0` pair carries one byte stream in each direction. A `0x20`
//! frame writes `len` bytes and *commits* the host to read `readlen` more; the
//! scanner then sends exactly that many bytes as `0xA0` frames and never more.

use crate::error::{Error, Result};
use crate::trace;
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

pub const DEFAULT_PORT: u16 = 1865;
pub const HEADER_LEN: usize = 12;
/// Default interval between keep-alives on an idle session (5 minutes).
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(300);

/// Packet types.
pub mod ptype {
    pub const KEEPALIVE: u8 = 0x10;
    pub const DATA: u8 = 0x20;
    pub const JOB: u8 = 0x21;
    pub const EXT_TRANSFER: u8 = 0x22;
    pub const CONNECT_REPLY: u8 = 0x80;
    pub const EVENT: u8 = 0x90;
    pub const DATA_REPLY: u8 = 0xA0;
    pub const JOB_REPLY: u8 = 0xA1;
    pub const EXT_TRANSFER_REPLY: u8 = 0xA2;
}

/// Data types used with [`ptype::JOB`].
pub mod job {
    pub const START: u8 = 0;
    pub const END: u8 = 1;
}

pub const FLAG_TIMEOUT_TLV: u8 = 0x10;

/// Human name of a packet type (for logs).
pub fn ptype_name(p: u8, d: u8) -> &'static str {
    match (p, d) {
        (ptype::KEEPALIVE, _) => "KEEPALIVE",
        (ptype::DATA, _) => "DATA",
        (ptype::JOB, job::START) => "START_JOB",
        (ptype::JOB, job::END) => "END_JOB",
        (ptype::JOB, _) => "JOB?",
        (ptype::EXT_TRANSFER, 0) => "EXT_START",
        (ptype::EXT_TRANSFER, _) => "EXT_ABORT",
        (ptype::CONNECT_REPLY, _) => "CONNECT_REPLY",
        (ptype::EVENT, _) => "EVENT",
        (ptype::DATA_REPLY, _) => "DATA_REPLY",
        (ptype::JOB_REPLY, _) => "JOB_REPLY",
        (ptype::EXT_TRANSFER_REPLY, _) => "EXT_REPLY",
        _ => "UNKNOWN",
    }
}

fn trace_frame(dir: &str, f: &Frame) {
    if !trace::enabled(2) {
        return;
    }
    let extra = if f.ptype == ptype::DATA && f.payload.len() >= 8 {
        let len = u32::from_be_bytes([f.payload[0], f.payload[1], f.payload[2], f.payload[3]]);
        let rd = u32::from_be_bytes([f.payload[4], f.payload[5], f.payload[6], f.payload[7]]);
        format!(" write={len} commit_read={rd} data=\"{}\"", trace::ascii(&f.payload[8..], 48))
    } else if f.ptype == ptype::DATA_REPLY {
        format!(" \"{}\"", trace::ascii(&f.payload, 48))
    } else {
        String::new()
    };
    trace!(
        2,
        "{dir} {:<13} type=0x{:02x}/{:02x} flags=0x{:02x} len={}{extra}",
        ptype_name(f.ptype, f.dtype),
        f.ptype,
        f.dtype,
        f.flags,
        f.payload.len()
    );
    if !f.payload.is_empty() {
        trace::emit(&trace::hexdump(&f.payload));
    }
}

/// One IS frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub ptype: u8,
    pub dtype: u8,
    pub flags: u8,
    pub payload: Vec<u8>,
}

impl Frame {
    pub fn new(ptype: u8, dtype: u8, payload: Vec<u8>) -> Self {
        Frame { ptype, dtype, flags: 0, payload }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(HEADER_LEN + self.payload.len());
        v.extend_from_slice(b"IS");
        v.push(self.ptype);
        v.push(self.dtype);
        v.push(self.flags);
        v.push(HEADER_LEN as u8);
        v.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        v.extend_from_slice(&[0, 0]);
        v.extend_from_slice(&self.payload);
        v
    }

    pub fn read_from<R: Read>(r: &mut R) -> Result<Frame> {
        let mut h = [0u8; HEADER_LEN];
        r.read_exact(&mut h)?;
        if &h[..2] != b"IS" {
            return Err(Error::Protocol(format!("bad IS header {h:02x?}")));
        }
        let hsize = h[5] as usize;
        let len = u32::from_be_bytes([h[6], h[7], h[8], h[9]]) as usize;
        if hsize > HEADER_LEN {
            // Never seen; skip unknown header extension to stay in sync.
            let mut skip = vec![0u8; hsize - HEADER_LEN];
            r.read_exact(&mut skip)?;
        }
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload)?;
        Ok(Frame { ptype: h[2], dtype: h[3], flags: h[4], payload })
    }
}

/// Unsolicited events (`0x90` frames, payload byte 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// `0x01`: the panel *Scan* button was pressed.
    StartScanning,
    /// `0x02`
    Disconnect,
    /// `0x03`
    StopScanning,
    /// `0x04`
    Stop,
    /// `0x80`: job timed out.
    Timeout,
    /// `0xA0`
    ServerError,
    Unknown(u8),
}

impl Event {
    pub fn from_code(c: u8) -> Event {
        match c {
            0x01 => Event::StartScanning,
            0x02 => Event::Disconnect,
            0x03 => Event::StopScanning,
            0x04 => Event::Stop,
            0x80 => Event::Timeout,
            0xA0 => Event::ServerError,
            x => Event::Unknown(x),
        }
    }
}

/// Status in the connect reply (`0x80`), payload byte 2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectStatus {
    Ok,
    /// `0x80`: another session holds the scanner. The payload ends with the holder's IPv4.
    Reserved {
        by: Option<Ipv4Addr>,
    },
    /// `0x81`, `0x82`, `0xFF`: busy / overflow / error (exact mapping unknown).
    Other {
        code: u8,
        payload: Vec<u8>,
    },
}

impl ConnectStatus {
    pub fn parse(payload: &[u8]) -> ConnectStatus {
        match payload.get(2).copied() {
            None | Some(0) => ConnectStatus::Ok,
            Some(0x80) => {
                let by = (payload.len() >= 8).then(|| {
                    let n = payload.len();
                    Ipv4Addr::new(payload[n - 4], payload[n - 3], payload[n - 2], payload[n - 1])
                });
                ConnectStatus::Reserved { by }
            }
            Some(code) => ConnectStatus::Other { code, payload: payload.to_vec() },
        }
    }
}

impl fmt::Display for ConnectStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectStatus::Ok => f.write_str("ok"),
            ConnectStatus::Reserved { by: Some(ip) } => write!(f, "reserved by {ip}"),
            ConnectStatus::Reserved { by: None } => f.write_str("reserved by another host"),
            ConnectStatus::Other { code, payload } => write!(f, "status 0x{code:02x} ({payload:02x?})"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ConnectOptions {
    pub port: u16,
    /// Timeout sent in StartJob (seconds). The scanner keeps the reservation this
    /// long if the host disappears without EndJob. `0` may mean "forever": avoid it.
    pub job_timeout_s: u32,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        ConnectOptions {
            port: DEFAULT_PORT,
            job_timeout_s: 60,
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(30),
        }
    }
}

/// An open IS session with a started job. Ends the job on drop.
pub struct IsConnection {
    stream: TcpStream,
    flags: u8,
    events: VecDeque<Event>,
    rx: VecDeque<u8>,
    last_tx: Instant,
    job_open: bool,
    io_timeout: Duration,
    keepalive: Duration,
}

impl IsConnection {
    /// Connect, read the connect reply and send StartJob.
    pub fn connect(host: &str, opts: &ConnectOptions) -> Result<Self> {
        let addr = (host, opts.port).to_socket_addrs()?.next().ok_or_else(|| Error::Protocol(format!("cannot resolve {host}")))?;
        trace!(1, "TCP connect to {addr} (timeout {:?})", opts.connect_timeout);
        let stream = TcpStream::connect_timeout(&addr, opts.connect_timeout)?;
        trace!(1, "TCP connected, waiting for connect reply");
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(opts.io_timeout))?;
        stream.set_write_timeout(Some(opts.io_timeout))?;
        let mut c = IsConnection {
            stream,
            flags: 0,
            events: VecDeque::new(),
            rx: VecDeque::new(),
            last_tx: Instant::now(),
            job_open: false,
            io_timeout: opts.io_timeout,
            keepalive: KEEPALIVE_INTERVAL,
        };

        let reply = c.read_frame_raw()?;
        if reply.ptype != ptype::CONNECT_REPLY {
            return Err(Error::Protocol(format!("expected connect reply, got 0x{:02x}", reply.ptype)));
        }
        let status = ConnectStatus::parse(&reply.payload);
        trace!(
            1,
            "connect reply: status={status} flags=0x{:02x}{} payload={:02x?}",
            reply.flags,
            if reply.flags & FLAG_TIMEOUT_TLV != 0 { " (timeout TLV supported)" } else { "" },
            reply.payload
        );
        match status {
            ConnectStatus::Ok => {}
            s => return Err(Error::Refused(s)),
        }
        c.flags = reply.flags;

        let tlv = if c.flags & FLAG_TIMEOUT_TLV != 0 {
            let mut t = vec![0x01, 0xA0, 0x04];
            t.extend_from_slice(&opts.job_timeout_s.to_be_bytes());
            t
        } else {
            Vec::new()
        };
        trace!(1, "StartJob (job timeout {} s)", opts.job_timeout_s);
        c.send(Frame::new(ptype::JOB, job::START, tlv))?;
        // From here on Drop sends EndJob, even if the reply never arrives.
        c.job_open = true;
        let r = c.next_non_event()?;
        if r.ptype != ptype::JOB_REPLY || r.payload.first() != Some(&0x06) {
            return Err(Error::Protocol(format!("StartJob rejected: {r:02x?}")));
        }
        trace!(1, "StartJob acknowledged; scanner is reserved for this session");
        Ok(c)
    }

    /// Flags byte from the connect reply.
    pub fn flags(&self) -> u8 {
        self.flags
    }

    pub fn send(&mut self, f: Frame) -> Result<()> {
        trace_frame("──▶", &f);
        self.stream.write_all(&f.encode())?;
        self.last_tx = Instant::now();
        Ok(())
    }

    fn read_frame_raw(&mut self) -> Result<Frame> {
        let f = Frame::read_from(&mut self.stream)?;
        trace_frame("◀──", &f);
        if f.ptype == ptype::EVENT {
            trace!(1, "async event: {:?} (payload {:02x?})", f.payload.first().map(|&c| Event::from_code(c)), f.payload);
        }
        Ok(f)
    }

    /// Read frames, queueing async events, until a non-event frame arrives.
    fn next_non_event(&mut self) -> Result<Frame> {
        loop {
            let f = self.read_frame_raw()?;
            if f.ptype == ptype::EVENT {
                if let Some(&c) = f.payload.first() {
                    self.events.push_back(Event::from_code(c));
                }
                continue;
            }
            return Ok(f);
        }
    }

    /// `0x20`: write `data` and commit to reading `readlen` more bytes.
    pub fn write(&mut self, data: &[u8], readlen: u32) -> Result<()> {
        let mut p = Vec::with_capacity(8 + data.len());
        p.extend_from_slice(&(data.len() as u32).to_be_bytes());
        p.extend_from_slice(&readlen.to_be_bytes());
        p.extend_from_slice(data);
        self.send(Frame::new(ptype::DATA, 0, p))
    }

    /// Read `n` bytes of the scanner's stream (must have been committed by [`write`](Self::write)).
    pub fn read(&mut self, n: usize) -> Result<Vec<u8>> {
        while self.rx.len() < n {
            let f = self.next_non_event()?;
            match f.ptype {
                ptype::DATA_REPLY | ptype::EXT_TRANSFER_REPLY => self.rx.extend(f.payload),
                other => return Err(Error::Protocol(format!("unexpected frame 0x{other:02x}/{:02x} while reading", f.dtype))),
            }
        }
        Ok(self.rx.drain(..n).collect())
    }

    /// Write `data`, then read exactly `readlen` bytes.
    pub fn transact(&mut self, data: &[u8], readlen: u32) -> Result<Vec<u8>> {
        self.write(data, readlen)?;
        self.read(readlen as usize)
    }

    /// Change how often an idle session sends a keep-alive (default 300 s).
    pub fn set_keepalive_interval(&mut self, d: Duration) {
        self.keepalive = d;
    }

    /// Send a keep-alive if nothing was sent for the keep-alive interval.
    pub fn keepalive_if_due(&mut self) -> Result<()> {
        if self.last_tx.elapsed() >= self.keepalive {
            trace!(1, "idle for {:?}, sending keep-alive", self.last_tx.elapsed());
            self.send(Frame::new(ptype::KEEPALIVE, 0, Vec::new()))?;
        }
        Ok(())
    }

    /// Wait up to `timeout` for an async event. Sends keep-alives as needed.
    pub fn poll_event(&mut self, timeout: Duration) -> Result<Option<Event>> {
        if let Some(e) = self.events.pop_front() {
            return Ok(Some(e));
        }
        self.keepalive_if_due()?;
        // Peek first so a timeout never leaves a half-read frame behind.
        self.stream.set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        let mut b = [0u8; 1];
        let peeked = self.stream.peek(&mut b);
        self.stream.set_read_timeout(Some(self.io_timeout))?;
        match peeked {
            Ok(0) => return Err(Error::Io(io::Error::new(io::ErrorKind::UnexpectedEof, "scanner closed connection"))),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let f = self.read_frame_raw()?;
        match f.ptype {
            ptype::EVENT => Ok(f.payload.first().map(|&c| Event::from_code(c))),
            ptype::DATA_REPLY => {
                trace!(1, "WARNING: {} unsolicited stream bytes while idle (stale data?)", f.payload.len());
                // Stale stream bytes (should not happen in a clean session).
                self.rx.extend(f.payload);
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Block until an event arrives.
    pub fn wait_event(&mut self) -> Result<Event> {
        loop {
            if let Some(e) = self.poll_event(Duration::from_secs(1))? {
                return Ok(e);
            }
        }
    }

    /// Send EndJob and close. Always do this: a vanished host keeps the scanner
    /// reserved until the job timeout expires.
    pub fn end_job(&mut self) -> Result<()> {
        if !self.job_open {
            return Ok(());
        }
        self.job_open = false;
        trace!(1, "EndJob (releasing scanner)");
        self.send(Frame::new(ptype::JOB, job::END, Vec::new()))?;
        self.stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        match self.next_non_event() {
            Ok(f) => trace!(1, "EndJob reply: {} {:02x?}", ptype_name(f.ptype, f.dtype), f.payload),
            Err(e) => trace!(1, "no EndJob reply: {e}"),
        }
        Ok(())
    }
}

impl Drop for IsConnection {
    fn drop(&mut self) {
        let _ = self.end_job();
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        // Captured connect reply from a DS-80W.
        let wire = [0x49, 0x53, 0x80, 0x00, 0x10, 0x0c, 0, 0, 0, 5, 0, 0, 0x01, 0x04, 0, 0, 0];
        let f = Frame::read_from(&mut &wire[..]).unwrap();
        assert_eq!(f.ptype, 0x80);
        assert_eq!(f.flags, 0x10);
        assert_eq!(f.payload, vec![1, 4, 0, 0, 0]);
        let mut f2 = f.clone();
        f2.flags = 0x10;
        assert_eq!(f2.encode(), wire);
    }

    #[test]
    fn reserved_status() {
        let p = [0x01, 0x04, 0x80, 0x00, 0x01, 0x01, 0x00, 0x04, 0xc0, 0xa8, 0xb2, 0x04];
        assert_eq!(ConnectStatus::parse(&p), ConnectStatus::Reserved { by: Some(Ipv4Addr::new(192, 168, 178, 4)) });
    }
}
