//! A fake scanner for tests: speaks IS + ESC/I-2 on `127.0.0.1` and serves
//! synthetic pages. Enabled by the `mock` feature (and in this crate's tests).
//!
//! It implements what the real DS-80W does as far as the tools rely on it:
//! connect reply and StartJob/EndJob, the committed-read data stream, mode
//! switches (`FS X/Y`), `INFO`/`CAPA`/`STAT`, `PARA` (rejecting blocks larger
//! than `#DSZ`), `SRDY` (optionally followed by a panel button event),
//! `TRDT`/`IMG` with `#pst`/`#pen`/`#lft`, and `#err ADF PE` when the feeder
//! is empty. Every request is logged for assertions.

use crate::codec::Encoder;
use crate::is::{job, ptype, Frame};
use std::collections::VecDeque;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

/// One side of a sheet as the scanner sends it.
#[derive(Clone, Debug)]
pub struct MockPage {
    /// `IMGA` front, `IMGB` back.
    pub surface: &'static str,
    /// `#pst`: width, dummy bytes per line, height (the requested height).
    pub start: (i64, i64, i64),
    /// `#pen`: final width and height.
    pub end: (i64, i64),
    pub data: Vec<u8>,
}

impl MockPage {
    /// Raw page (`#FMT RAW`): `bytes_per_pixel` 1 (grey) or 3 (RGB), pixels from `f(x, y)`.
    pub fn raw(surface: &'static str, width: i64, height: i64, bytes_per_pixel: usize, f: impl Fn(i64, i64) -> [u8; 3]) -> MockPage {
        let mut data = Vec::with_capacity(width as usize * height as usize * bytes_per_pixel);
        for y in 0..height {
            for x in 0..width {
                let px = f(x, y);
                data.extend_from_slice(&px[..bytes_per_pixel]);
            }
        }
        MockPage { surface, start: (width, 0, height), end: (width, height), data }
    }

    /// JPEG page whose SOF says `sof_height` but the paper ended at `end_height`
    /// (what the scanner does for a short page).
    pub fn jpeg(surface: &'static str, data: Vec<u8>, width: i64, sof_height: i64, end_height: i64) -> MockPage {
        MockPage { surface, start: (width, 0, sof_height), end: (width, end_height), data }
    }
}

/// Behaviour of the fake scanner.
#[derive(Clone, Debug)]
pub struct MockConfig {
    /// `INFO` data block.
    pub info: Vec<u8>,
    /// `CAPA` data block.
    pub capa: Vec<u8>,
    /// `STAT` data block.
    pub stat: Vec<u8>,
    /// `#DSZ`-style limit: `PARA` blocks longer than this get `#par FAIL`.
    pub max_param: usize,
    /// One entry per `TRDT`; when none are left `TRDT` answers `#err ADF PE`.
    pub batches: Vec<Vec<MockPage>>,
    /// Image bytes per `IMG` block.
    pub block: usize,
    /// Send the panel *Scan* button event after `SRDY #ON` while batches remain.
    pub button_after_ready: bool,
    /// Refuse connections as "reserved by" this address.
    pub reserved_by: Option<Ipv4Addr>,
}

impl MockConfig {
    /// A DS-80W-like scanner with synthetic values.
    pub fn ds80w() -> MockConfig {
        let mut info = Encoder::new();
        info.code("#ADF").code("TYPE").code("FEED").code("DPLX").code("RESO").int(600);
        // Synthetic background levels (centre, half-width per R, G, B, mono).
        info.code("BGLF").dec(200).dec(10).dec(201).dec(11).dec(199).dec(12).dec(200).dec(10);
        info.code("BGLB").dec(190).dec(8).dec(191).dec(9).dec(189).dec(10).dec(190).dec(8);
        info.code("#VER").bytes(b"ADF 1.21");
        info.code("#DSZ").int(1536);
        info.code("#SRD");
        info.code("#JOB").code("LIST").code("STD").code("AFM").code("CONT").code("END");
        info.code("#PRD").bytes(b"DS-80W");
        info.code("#S/N").bytes(b"MOCK000001");
        let mut capa = Encoder::new();
        capa.code("#ADF").code("DPLX").code("DFL0").code("DFL1").code("DFL2");
        capa.code("#COL").code("C024").code("M008").code("M001");
        capa.code("#FMT").code("JPG").code("RAW");
        capa.code("#GMM").code("UG10").code("UG18");
        capa.code("#GMT").code("RED").code("GRN").code("BLU").code("MONO");
        capa.code("#CMX").code("UNIT").code("UM08");
        MockConfig {
            info: info.into_bytes(),
            capa: capa.into_bytes(),
            stat: Vec::new(),
            max_param: 1536,
            batches: Vec::new(),
            block: 64 * 1024,
            button_after_ready: false,
            reserved_by: None,
        }
    }
}

/// What the fake scanner saw.
#[derive(Clone, Debug, Default)]
pub struct MockLog {
    pub connections: usize,
    pub start_jobs: usize,
    pub end_jobs: usize,
    /// Every ESC/I-2 request: code and parameter block.
    pub requests: Vec<(String, Vec<u8>)>,
    pub button_events: usize,
}

impl MockLog {
    /// Parameter blocks of all `PARA` requests.
    pub fn params(&self) -> Vec<Vec<u8>> {
        self.requests.iter().filter(|(c, _)| c == "PARA").map(|(_, p)| p.clone()).collect()
    }
    pub fn count(&self, code: &str) -> usize {
        self.requests.iter().filter(|(c, _)| c == code).count()
    }
}

struct State {
    cfg: MockConfig,
    log: MockLog,
    /// Write side of the newest connection, for [`Mock::press_button`].
    writer: Option<Arc<Mutex<TcpStream>>>,
}

/// A running fake scanner. The listener thread lives until the process ends.
pub struct Mock {
    pub port: u16,
    state: Arc<Mutex<State>>,
}

impl Mock {
    pub fn start(cfg: MockConfig) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock scanner");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(State { cfg, log: MockLog::default(), writer: None }));
        let st = state.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let st = st.clone();
                std::thread::spawn(move || {
                    let _ = serve(stream, &st);
                });
            }
        });
        Mock { port, state }
    }

    pub fn log(&self) -> MockLog {
        self.state.lock().unwrap().log.clone()
    }

    /// Batches not yet scanned.
    pub fn batches_left(&self) -> usize {
        self.state.lock().unwrap().cfg.batches.len()
    }

    /// Queue another batch. An empty batch makes `TRDT` report an empty feeder.
    pub fn add_batch(&self, pages: Vec<MockPage>) {
        self.state.lock().unwrap().cfg.batches.push(pages);
    }

    /// Send the panel *Scan* button event on the newest connection now.
    pub fn press_button(&self) {
        let mut s = self.state.lock().unwrap();
        if let Some(w) = s.writer.clone() {
            s.log.button_events += 1;
            let _ = w.lock().unwrap().write_all(&Frame::new(ptype::EVENT, 0, vec![0x01]).encode());
        }
    }
}

fn reply(code: &str, header: &Encoder, data: &[u8]) -> Vec<u8> {
    let mut h = format!("{:<4}x{:07X}", code, data.len()).into_bytes();
    h.extend_from_slice(header.as_bytes());
    h.extend_from_slice(b"#---");
    if h.len() < 64 {
        h.resize(64, 0);
    }
    h.extend_from_slice(data);
    h
}

struct Conn<'a> {
    stream: TcpStream,
    writer: Arc<Mutex<TcpStream>>,
    st: &'a Mutex<State>,
    inbuf: Vec<u8>,
    out: VecDeque<u8>,
    /// Remaining image blocks of the current batch: (header, data) pairs.
    img: VecDeque<(Encoder, Vec<u8>)>,
    button_pending: bool,
}

fn serve(stream: TcpStream, st: &Mutex<State>) -> std::io::Result<()> {
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let mut c =
        Conn { stream, writer: writer.clone(), st, inbuf: Vec::new(), out: VecDeque::new(), img: VecDeque::new(), button_pending: false };
    let reserved = {
        let mut s = st.lock().unwrap();
        s.log.connections += 1;
        s.writer = Some(writer);
        s.cfg.reserved_by
    };
    let mut hello = Frame::new(ptype::CONNECT_REPLY, 0, vec![0x01, 0x04, 0, 0, 0]);
    hello.flags = crate::is::FLAG_TIMEOUT_TLV;
    if let Some(ip) = reserved {
        hello.payload = vec![0x01, 0x04, 0x80, 0x00, 0x01, 0x01, 0x00, 0x04];
        hello.payload.extend_from_slice(&ip.octets());
        c.send(&hello)?;
        return Ok(());
    }
    c.send(&hello)?;
    loop {
        let f = match Frame::read_from(&mut c.stream) {
            Ok(f) => f,
            Err(_) => return Ok(()),
        };
        match (f.ptype, f.dtype) {
            (ptype::JOB, job::START) => {
                st.lock().unwrap().log.start_jobs += 1;
                c.send(&Frame::new(ptype::JOB_REPLY, job::START, vec![0x06]))?;
            }
            (ptype::JOB, job::END) => {
                st.lock().unwrap().log.end_jobs += 1;
                c.send(&Frame::new(ptype::JOB_REPLY, job::END, vec![0x06]))?;
            }
            (ptype::KEEPALIVE, _) => {}
            (ptype::DATA, _) if f.payload.len() >= 8 => {
                let readlen = u32::from_be_bytes([f.payload[4], f.payload[5], f.payload[6], f.payload[7]]) as usize;
                c.inbuf.extend_from_slice(&f.payload[8..]);
                c.process();
                if readlen > 0 {
                    let n = readlen.min(c.out.len());
                    let chunk: Vec<u8> = c.out.drain(..n).collect();
                    c.send(&Frame::new(ptype::DATA_REPLY, 0, chunk))?;
                }
                if c.button_pending && c.out.is_empty() {
                    c.button_pending = false;
                    st.lock().unwrap().log.button_events += 1;
                    c.send(&Frame::new(ptype::EVENT, 0, vec![0x01]))?;
                }
            }
            _ => {}
        }
    }
}

impl Conn<'_> {
    fn send(&mut self, f: &Frame) -> std::io::Result<()> {
        self.writer.lock().unwrap().write_all(&f.encode())
    }

    /// Handle every complete request in `inbuf`.
    fn process(&mut self) {
        loop {
            if self.inbuf.first() == Some(&0x1C) && self.inbuf.len() >= 2 {
                self.inbuf.drain(..2);
                self.out.push_back(0x06);
                continue;
            }
            if self.inbuf.len() < 12 {
                return;
            }
            let code = String::from_utf8_lossy(&self.inbuf[..4]).into_owned();
            let len = usize::from_str_radix(std::str::from_utf8(&self.inbuf[5..12]).unwrap_or("0"), 16).unwrap_or(0);
            if self.inbuf.len() < 12 + len {
                return;
            }
            let params: Vec<u8> = self.inbuf[12..12 + len].to_vec();
            self.inbuf.drain(..12 + len);
            let bytes = self.handle(code.trim_end(), &params);
            self.out.extend(bytes);
        }
    }

    fn handle(&mut self, code: &str, params: &[u8]) -> Vec<u8> {
        let mut s = self.st.lock().unwrap();
        s.log.requests.push((code.to_string(), params.to_vec()));
        let none = Encoder::new();
        match code {
            "INFO" => reply("INFO", &none, &s.cfg.info.clone()),
            "CAPA" | "CAPB" => reply(code, &none, &s.cfg.capa.clone()),
            "STAT" => reply("STAT", &none, &s.cfg.stat.clone()),
            "PARA" => {
                let mut h = Encoder::new();
                h.code("#par").code(if params.len() > s.cfg.max_param { "FAIL" } else { "OK" });
                reply("PARA", &h, &[])
            }
            "SRDY" => {
                if s.cfg.button_after_ready && params.starts_with(b"#ON ") && s.cfg.batches.first().is_some_and(|b| !b.is_empty()) {
                    self.button_pending = true;
                }
                reply("SRDY", &none, &[])
            }
            "TRDT" => {
                if s.cfg.batches.first().is_some_and(Vec::is_empty) {
                    s.cfg.batches.remove(0);
                }
                if s.cfg.batches.is_empty() {
                    let mut h = Encoder::new();
                    h.code("#err").code("ADF").code("PE");
                    return reply("TRDT", &h, &[]);
                }
                let pages = s.cfg.batches.remove(0);
                let block = s.cfg.block.max(1);
                self.img = blocks(&pages, block);
                reply("TRDT", &none, &[])
            }
            "IMG" => match self.img.pop_front() {
                Some((h, data)) => reply("IMG ", &h, &data),
                None => {
                    let mut h = Encoder::new();
                    h.code("#err").code("ADF").code("PE");
                    reply("IMG ", &h, &[])
                }
            },
            other => reply(other, &none, &[]),
        }
    }
}

/// Split a batch into `IMG` replies the way the scanner does.
fn blocks(pages: &[MockPage], block: usize) -> VecDeque<(Encoder, Vec<u8>)> {
    let mut out = VecDeque::new();
    for (pi, p) in pages.iter().enumerate() {
        let chunks: Vec<&[u8]> = if p.data.is_empty() { vec![&[][..]] } else { p.data.chunks(block).collect() };
        let n = chunks.len();
        for (ci, chunk) in chunks.into_iter().enumerate() {
            let mut h = Encoder::new();
            h.code("#typ").code(p.surface);
            if ci == 0 {
                h.code("#pst").int(p.start.0 as i32).int(p.start.1 as i32).int(p.start.2 as i32);
            }
            if ci == n - 1 {
                h.code("#pen").int(p.end.0 as i32).int(p.end.1 as i32);
                if pi == pages.len() - 1 {
                    h.code("#lft").int(0);
                }
            }
            out.push_back((h, chunk.to_vec()));
        }
    }
    out
}
