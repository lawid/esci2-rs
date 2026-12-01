//! ESC/I-2 command layer (ported from `ES2Command/Src/Command/ESCI2/` in epsonscan2).
//!
//! * Modes: `FS X` control, `FS Y` inquiry, `FS Z` maintenance. Each is answered by
//!   one byte (`0x06` ACK). The current mode must be left with `FIN` before entering
//!   another one; the scanner does not answer `FS x` while already in a mode.
//! * Request: `CODE` + `x%07X` param length [+ params]. The last write commits a
//!   64-byte read.
//! * Reply: 64-byte header `CODE x%07X <#tokens…> #---`, then `len` data bytes.

use crate::codec::{self, Code, Encoder, Entry, Token, Tokenizer};
use crate::error::{Error, Result};
use crate::is::{ConnectOptions, Event, IsConnection};
use crate::trace;
use std::collections::HashMap;
use std::thread::sleep;
use std::time::Duration;

pub const HEADER_SIZE: usize = 64;
pub const ACK: u8 = 0x06;
pub const NAK: u8 = 0x15;
const FS: u8 = 0x1C;

/// Request codes.
pub mod req {
    pub const FINALIZE: &str = "FIN ";
    pub const CANCEL: &str = "CAN ";
    pub const INFO: &str = "INFO";
    pub const CAPA: &str = "CAPA";
    pub const CAPB: &str = "CAPB";
    pub const PARA: &str = "PARA";
    pub const PARB: &str = "PARB";
    pub const RESA: &str = "RESA";
    pub const RESB: &str = "RESB";
    pub const STAT: &str = "STAT";
    pub const AFM: &str = "AFM ";
    pub const MECH: &str = "MECH";
    pub const TRDT: &str = "TRDT";
    pub const IMG: &str = "IMG ";
    pub const SRDY: &str = "SRDY";
    pub const JOB: &str = "JOB ";
    pub const EXI: &str = "EXI ";
    pub const ADMIN_LOCK: &str = "als ";
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    None,
    Control,
    Inquiry,
    Maintenance,
}

impl Mode {
    fn fs_byte(self) -> Option<u8> {
        match self {
            Mode::Control => Some(b'X'),
            Mode::Inquiry => Some(b'Y'),
            Mode::Maintenance => Some(b'Z'),
            Mode::None => None,
        }
    }
}

/// `#pst`: page start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageStart {
    pub width: i64,
    pub dummy_bytes_per_line: i64,
    pub height: i64,
}

/// Progress of the side currently being transferred (see [`Scanner::scan_with_progress`]).
#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub surface: Code,
    pub start: PageStart,
    /// Image bytes received so far for this side.
    pub bytes: usize,
    /// Sides already completed in this batch.
    pub sides_done: usize,
}

/// A parsed reply.
#[derive(Clone, Debug)]
pub struct Reply {
    pub code: Code,
    pub header: Vec<Entry>,
    pub data: Vec<u8>,
}

impl Reply {
    pub fn get(&self, key: &str) -> Option<&Entry> {
        codec::find(&self.header, key)
    }
    /// `#err <part> <factor>`
    pub fn error(&self) -> Option<(Code, Code)> {
        let e = self.get("#err")?;
        let mut it = e.values.iter().filter_map(Token::as_code);
        Some((it.next()?, it.next().unwrap_or(Code::new(""))))
    }
    /// `#nrd <reason>`; `NONE` means ready.
    pub fn not_ready(&self) -> Option<Code> {
        self.get("#nrd")?.first_code().filter(|c| c.as_str() != "NONE")
    }
    pub fn page_start(&self) -> Option<PageStart> {
        let v: Vec<i64> = self.get("#pst")?.values.iter().filter_map(Token::as_int).collect();
        Some(PageStart { width: *v.first()?, dummy_bytes_per_line: *v.get(1)?, height: *v.get(2)? })
    }
    /// `#pen width height`
    pub fn page_end(&self) -> Option<(i64, i64)> {
        let v: Vec<i64> = self.get("#pen")?.values.iter().filter_map(Token::as_int).collect();
        Some((*v.first()?, *v.get(1)?))
    }
    /// `#typ IMGA|IMGB`
    pub fn surface(&self) -> Option<Code> {
        self.get("#typ")?.first_code()
    }
    /// `#lft n`: pages left over.
    pub fn leftover(&self) -> Option<i64> {
        self.get("#lft")?.first_int()
    }
    /// `#atn CAN `: cancel requested on the panel.
    pub fn attention(&self) -> Option<Code> {
        self.get("#atn")?.first_code().filter(|c| c.as_str() != "NONE")
    }
    /// `#par OK  |FAIL|LOST`
    pub fn param_status(&self) -> Option<Code> {
        self.get("#par")?.first_code()
    }
    pub fn double_feed(&self) -> bool {
        self.get("#dfi").is_some_and(|e| e.has_code("DFED"))
    }
    /// Data block parsed as entries (INFO/CAPA/RESA/STAT replies).
    pub fn entries(&self) -> Result<Vec<Entry>> {
        codec::parse_entries(&self.data)
    }
}

/// Paper source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Adf { duplex: bool },
    Flatbed,
}

/// Scan parameters. Encoded in the key order epsonscan2 uses
/// ("some models return #parFAIL according to the order").
#[derive(Clone, Debug)]
pub struct ScanParams {
    pub source: Source,
    /// Main / sub resolution (dpi).
    pub resolution: (i32, i32),
    /// `C024` RGB24, `M008` gray8, `M001` mono, `C048`, `M016`, …
    pub color: Code,
    /// `JPG ` or `RAW `.
    pub format: Code,
    /// `#JPG` quality 1-100.
    pub jpeg_quality: Option<u16>,
    /// `#THR` threshold for mono.
    pub threshold: Option<u16>,
    /// `#GMM`: `UG10`, `UG18`, `UG22`.
    pub gamma: Option<Code>,
    /// `#PAG`: 0 = until the feeder is empty.
    pub pages: Option<i32>,
    /// `#ACQ`: left, top, width, height in pixels at `resolution`.
    pub area: Option<(i32, i32, i32, i32)>,
    /// `#BSZ`: maximum transfer block size.
    pub buffer_size: Option<i32>,
    /// Extra `#ADF` sub-codes such as `DFL1`; sent sorted together with `DPLX`,
    /// like epsonscan2 (it keeps them in a `std::set`).
    pub adf_options: Vec<Code>,
    /// `#GMT`: 256-entry tables per channel (`BLU `, `GRN `, `RED `, `MONO`).
    pub gamma_tables: Vec<(Code, Vec<u8>)>,
    /// `#CMX`: colour matrix mode, e.g. `UNIT`.
    pub color_matrix: Option<Code>,
    /// Extra raw tokens appended at the end.
    pub extra: Vec<u8>,
}

impl Default for ScanParams {
    fn default() -> Self {
        ScanParams {
            source: Source::Adf { duplex: false },
            resolution: (300, 300),
            color: Code::new("C024"),
            format: Code::new("JPG"),
            jpeg_quality: Some(85),
            threshold: None,
            gamma: None,
            pages: Some(0),
            area: None,
            buffer_size: None,
            adf_options: Vec::new(),
            gamma_tables: Vec::new(),
            color_matrix: None,
            extra: Vec::new(),
        }
    }
}

impl ScanParams {
    /// Acquisition area from a size in millimetres, origin top-left.
    pub fn with_area_mm(mut self, width_mm: f64, height_mm: f64) -> Self {
        let px = |mm: f64, dpi: i32| (mm / 25.4 * dpi as f64).round() as i32;
        self.area = Some((0, 0, px(width_mm, self.resolution.0), px(height_mm, self.resolution.1)));
        self
    }

    pub fn encode(&self) -> Vec<u8> {
        self.encode_groups().concat()
    }

    /// The parameter block split into one group per key, in epsonscan2's key
    /// order. Groups are the units [`Scanner::set_params_split`] may spread over
    /// several `PARA` requests when the block exceeds the device buffer.
    pub fn encode_groups(&self) -> Vec<Vec<u8>> {
        let mut groups = Vec::new();
        let mut push = |f: &dyn Fn(&mut Encoder)| {
            let mut e = Encoder::new();
            f(&mut e);
            groups.push(e.into_bytes());
        };
        match self.source {
            Source::Adf { duplex } => {
                let mut subs: Vec<Code> = self.adf_options.clone();
                if duplex {
                    subs.push(Code::new("DPLX"));
                }
                subs.sort();
                subs.dedup();
                push(&|e| {
                    e.code("#ADF");
                    for c in &subs {
                        e.code(*c);
                    }
                });
            }
            Source::Flatbed => push(&|e| {
                e.code("#FB ");
            }),
        }
        push(&|e| {
            e.code("#RSM").int(self.resolution.0);
        });
        push(&|e| {
            e.code("#RSS").int(self.resolution.1);
        });
        push(&|e| {
            e.code("#COL").code(self.color);
        });
        push(&|e| {
            e.code("#FMT").code(self.format);
        });
        if let Some(q) = self.jpeg_quality.filter(|_| self.format.as_str() == "JPG") {
            push(&|e| {
                e.code("#JPG").dec(q);
            });
        }
        if let Some(t) = self.threshold {
            push(&|e| {
                e.code("#THR").dec(t);
            });
        }
        if let Some(g) = self.gamma {
            push(&|e| {
                e.code("#GMM").code(g);
            });
        }
        for (ch, table) in &self.gamma_tables {
            push(&|e| {
                e.code("#GMT").code(*ch).bytes(table);
            });
        }
        if let Some(m) = self.color_matrix {
            push(&|e| {
                e.code("#CMX").code(m);
            });
        }
        if let Some(p) = self.pages {
            push(&|e| {
                e.code("#PAG").int(p);
            });
        }
        if let Some((l, t, w, h)) = self.area {
            push(&|e| {
                e.code("#ACQ").int(l).int(t).int(w).int(h);
            });
        }
        if let Some(b) = self.buffer_size {
            push(&|e| {
                e.code("#BSZ").int(b);
            });
        }
        if !self.extra.is_empty() {
            groups.push(self.extra.clone());
        }
        groups
    }

    /// Bits per sample of the colour format (`C024` → 8, `M001` → 1, …).
    pub fn bits_per_sample(&self) -> u32 {
        match self.color.as_str() {
            "M001" => 1,
            "C048" | "M016" => 16,
            _ => 8,
        }
    }

    pub fn is_color(&self) -> bool {
        self.color.as_str().starts_with('C')
    }

    /// Add what epsonscan2 sends on top of the basic settings, but only what the
    /// scanner's `CAPA` advertises (`ColorType::GetEngineKeyValues`,
    /// `DoubleFeedDetectionLevel`):
    /// * `#GMM UG18` for 8/16-bit, `UG10` for 1-bit;
    /// * identity `#GMT` tables (`BLU`/`GRN`/`RED` for colour, `MONO` otherwise);
    /// * `#CMX UNIT` for colour;
    /// * `#ADF DFLn` double-feed detection (`DFL0` = off, if the scanner lists it).
    ///
    /// Returns one note per added setting, for logs.
    pub fn adapt_to(&mut self, capa: &[Entry], double_feed: DoubleFeed) -> Vec<String> {
        let mut notes = Vec::new();
        if let Some(gmm) = codec::find(capa, "#GMM") {
            let want = if self.bits_per_sample() == 1 { "UG10" } else { "UG18" };
            if gmm.has_code(want) {
                self.gamma = Some(Code::new(want));
                notes.push(format!("gamma {want}"));
                if let Some(gmt) = codec::find(capa, "#GMT") {
                    let identity: Vec<u8> = (0..=255u8).collect();
                    let channels: &[&str] = if self.is_color() { &["BLU", "GRN", "RED"] } else { &["MONO"] };
                    self.gamma_tables = channels.iter().filter(|c| gmt.has_code(c)).map(|c| (Code::new(c), identity.clone())).collect();
                    if !self.gamma_tables.is_empty() {
                        notes.push(format!("identity gamma tables ({})", channels.join("/")));
                    }
                }
                if self.is_color() && codec::find(capa, "#CMX").is_some_and(|e| e.has_code("UNIT")) {
                    self.color_matrix = Some(Code::new("UNIT"));
                    notes.push("colour matrix UNIT".into());
                }
            }
        }
        if matches!(self.source, Source::Adf { .. }) {
            if let Some(adf) = codec::find(capa, "#ADF") {
                let code = double_feed.code();
                self.adf_options.retain(|c| !c.as_str().starts_with("DFL"));
                if adf.has_code(code) {
                    self.adf_options.push(Code::new(code));
                    notes.push(format!("double-feed detection {double_feed} ({code})"));
                } else if double_feed != DoubleFeed::Off {
                    notes.push(format!("double-feed detection {double_feed} not supported by this scanner"));
                }
            }
        }
        notes
    }
}

/// Double-feed detection level (`#ADF DFL0…DFL3`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DoubleFeed {
    #[default]
    Off,
    Low,
    High,
    VeryLow,
}

impl DoubleFeed {
    /// The `#ADF` sub-code (`ESCI2Accessor::SetDoubleFeedDetection`).
    pub fn code(self) -> &'static str {
        match self {
            DoubleFeed::Off => "DFL0",
            DoubleFeed::Low => "DFL1",
            DoubleFeed::High => "DFL2",
            DoubleFeed::VeryLow => "DFL3",
        }
    }
}

impl std::fmt::Display for DoubleFeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DoubleFeed::Off => "off",
            DoubleFeed::Low => "low",
            DoubleFeed::High => "high",
            DoubleFeed::VeryLow => "very-low",
        })
    }
}

impl std::str::FromStr for DoubleFeed {
    type Err = String;
    fn from_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "off" => Ok(DoubleFeed::Off),
            "low" => Ok(DoubleFeed::Low),
            "high" => Ok(DoubleFeed::High),
            "very-low" | "verylow" => Ok(DoubleFeed::VeryLow),
            _ => Err(format!("double-feed detection must be off, low, high or very-low, not {s:?}")),
        }
    }
}

/// ADF background level as measured by the scanner (`INFO #ADF BGLF` front /
/// `BGLB` back): centre and half-width per channel, at gamma 1.0.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackgroundLevel {
    pub red: (i64, i64),
    pub green: (i64, i64),
    pub blue: (i64, i64),
    pub mono: (i64, i64),
}

impl BackgroundLevel {
    /// Parse `BGLF`/`BGLB` (8 numbers: R, R width, G, G width, B, B width, mono, mono width)
    /// from the `#ADF` entry of an `INFO` reply.
    pub fn from_info(info: &[Entry], back: bool) -> Option<BackgroundLevel> {
        let adf = codec::find(info, "#ADF")?;
        let key = Code::new(if back { "BGLB" } else { "BGLF" });
        let i = adf.values.iter().position(|t| t.as_code() == Some(key))?;
        let v: Vec<i64> = adf.values[i + 1..].iter().map_while(Token::as_int).take(8).collect();
        (v.len() == 8).then(|| BackgroundLevel { red: (v[0], v[1]), green: (v[2], v[3]), blue: (v[4], v[5]), mono: (v[6], v[7]) })
    }

    /// Convert to the `(R, G, B, range)` dtrplugin expects for an image with
    /// `channels` samples per pixel, exactly like epsonscan2's
    /// `ConvertBackground10To18` (Filter/DTR.cpp): the scanner measures at
    /// gamma 1.0, images are gamma 1.8.
    pub fn for_dtr(&self, channels: usize) -> (i64, i64, i64, i64) {
        fn conv((c, w): (i64, i64)) -> (i64, i64) {
            let rev = |x: i64| (255.0 * (x as f64 / 255.0).powf(1.0 / 1.8)) as i64;
            let (max, min) = ((c + w).min(255), (c - w).max(0));
            let (cmax, cmin) = (rev(max), rev(min));
            let range = cmax - cmin;
            ((cmin + range / 2).min(255), range)
        }
        if channels == 1 {
            let (m, mw) = conv(self.mono);
            (m, m, m, mw)
        } else {
            let ((r, rw), (g, gw), (b, bw)) = (conv(self.red), conv(self.green), conv(self.blue));
            (r, g, b, rw.max(gw).max(bw))
        }
    }
}

/// One scanned page side.
#[derive(Clone, Debug)]
pub struct Page {
    /// `IMGA` front, `IMGB` back.
    pub surface: Code,
    pub start: PageStart,
    /// Final size from `#pen` (can differ from `start` with auto-size detection).
    pub end: Option<(i64, i64)>,
    pub data: Vec<u8>,
    pub double_feed: bool,
}

impl Page {
    /// Final pixel size (`#pen` if present, else `#pst`).
    pub fn size(&self) -> (i64, i64) {
        self.end.unwrap_or((self.start.width, self.start.height))
    }

    /// Write the page to `dir` as `page{index:04}{a|b}.jpg` (JPEG) or `.pnm` (RAW).
    pub fn save(&self, dir: &std::path::Path, index: usize, params: &ScanParams) -> std::io::Result<std::path::PathBuf> {
        let side = if self.surface.as_str() == "IMGB" { "b" } else { "a" };
        let (w, h) = self.size();
        if params.format.as_str() == "JPG" {
            let path = dir.join(format!("page{index:04}{side}.jpg"));
            let mut data = std::borrow::Cow::Borrowed(&self.data[..]);
            if let Some((_, end_h)) = self.end {
                if let Some(fixed) = jpeg_with_height(&self.data, end_h) {
                    trace!(1, "JPEG height patched to #pen height {end_h}");
                    data = std::borrow::Cow::Owned(fixed);
                }
            }
            std::fs::write(&path, &data)?;
            return Ok(path);
        }
        // RAW → PNM; strip per-line dummy bytes.
        let (magic, bpl) = match params.color.as_str() {
            "M001" => ("P4", (w as usize).div_ceil(8)),
            "M008" => ("P5", w as usize),
            "M016" => ("P5", w as usize * 2),
            "C048" => ("P6", w as usize * 6),
            _ => ("P6", w as usize * 3),
        };
        let stride = bpl + self.start.dummy_bytes_per_line.max(0) as usize;
        let lines = self.data.len().checked_div(stride).map_or(0, |n| n.min(h as usize));
        let maxval = match (magic, params.color.as_str()) {
            ("P4", _) => "",
            (_, "M016" | "C048") => "65535\n",
            _ => "255\n",
        };
        let mut out = format!("{magic}\n{w} {lines}\n{maxval}").into_bytes();
        for l in 0..lines {
            let row = &self.data[l * stride..l * stride + bpl];
            if magic == "P4" {
                // Assumed ESC/I-2 mono 1 = white; PBM 1 = black (unverified).
                out.extend(row.iter().map(|b| !b));
            } else {
                out.extend_from_slice(row);
            }
        }
        let path = dir.join(format!("page{index:04}{side}.pnm"));
        std::fs::write(&path, out)?;
        Ok(path)
    }
}

/// The scanner writes the JPEG frame header (SOF) with the *requested* height
/// before it knows where the paper ends; a page shorter than the acquisition
/// area then ends early and viewers show a grey bottom or report corrupt data.
/// epsonscan2 hides this by decoding and re-encoding with the `#pen` height;
/// patching the 16-bit height in SOF is lossless. Returns `None` when no
/// change is needed (or the stream isn't a JPEG we understand).
pub fn jpeg_with_height(data: &[u8], height: i64) -> Option<Vec<u8>> {
    if !(1..=0xFFFF).contains(&height) || data.get(..2) != Some(&[0xFF, 0xD8]) {
        return None;
    }
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return None;
        }
        let marker = data[i + 1];
        if marker == 0xFF {
            i += 1; // fill byte
            continue;
        }
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        // SOF0..SOF15, excluding DHT (C4), JPG (C8) and DAC (CC).
        if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
            let at = i + 5; // FF Cx len(2) precision(1) height(2)
            let cur = u16::from_be_bytes([*data.get(at)?, *data.get(at + 1)?]) as i64;
            if height >= cur {
                return None;
            }
            let mut out = data.to_vec();
            out[at..at + 2].copy_from_slice(&(height as u16).to_be_bytes());
            return Some(out);
        }
        if marker == 0xDA {
            return None; // reached scan data without a frame header
        }
        i += 2 + len;
    }
    None
}

/// ESC/I-2 client on top of an [`IsConnection`].
pub struct Scanner {
    conn: IsConnection,
    mode: Mode,
    /// `INFO #DSZ`: device buffer size; `PARA` blocks are split to fit.
    max_param_size: Option<usize>,
    /// Retries on `#nrd BUSY` / `WUP ` (100 ms apart, like epsonscan2).
    pub busy_retries: u32,
}

impl Scanner {
    pub fn connect(host: &str, opts: &ConnectOptions) -> Result<Self> {
        Ok(Scanner::new(IsConnection::connect(host, opts)?))
    }

    pub fn new(conn: IsConnection) -> Self {
        Scanner { conn, mode: Mode::None, max_param_size: None, busy_retries: 600 }
    }

    pub fn connection(&mut self) -> &mut IsConnection {
        &mut self.conn
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Switch modes (`FIN`, then `FS X/Y/Z`).
    pub fn set_mode(&mut self, mode: Mode) -> Result<()> {
        if self.mode == mode {
            return Ok(());
        }
        if self.mode != Mode::None {
            self.finalize()?;
        }
        trace!(1, "mode {:?} → {:?}", self.mode, mode);
        if let Some(b) = mode.fs_byte() {
            trace!(1, "→ FS {} (1c {:02x}), expecting ACK", b as char, b);
            let r = self.conn.transact(&[FS, b], 1)?;
            trace!(
                1,
                "← 0x{:02x} {}",
                r[0],
                match r[0] {
                    ACK => "ACK",
                    NAK => "NAK",
                    _ => "??",
                }
            );
            if r[0] != ACK {
                return Err(Error::Nak(r[0]));
            }
        }
        self.mode = mode;
        Ok(())
    }

    /// `FIN`: leave ESC/I-2 mode.
    pub fn finalize(&mut self) -> Result<()> {
        let r = self.raw_request(Code::new(req::FINALIZE), None);
        self.mode = Mode::None;
        r.map(|_| ())
    }

    /// Send one request and read the reply, without retries or error mapping.
    pub fn raw_request(&mut self, code: Code, params: Option<&[u8]>) -> Result<Reply> {
        match params {
            Some(p) if !p.is_empty() => trace!(1, "→ {code} with {} param bytes: {}", p.len(), trace::ascii(p, 200)),
            _ => trace!(1, "→ {code}"),
        }
        let t0 = std::time::Instant::now();
        let mut hdr = Vec::with_capacity(12);
        hdr.extend_from_slice(&code.0);
        hdr.extend_from_slice(format!("x{:07X}", params.map_or(0, |p| p.len())).as_bytes());
        match params {
            Some(p) if !p.is_empty() => {
                self.conn.write(&hdr, 0)?;
                self.conn.write(p, HEADER_SIZE as u32)?;
            }
            _ => self.conn.write(&hdr, HEADER_SIZE as u32)?,
        }
        let mut raw = self.conn.read(HEADER_SIZE)?;

        // Header: CODE, x-length, then entries up to "#---". If the terminator does
        // not fit in 64 bytes the scanner sends more in 4-byte steps.
        let (reply_code, len, header) = loop {
            match parse_header(&raw) {
                Ok(Some(h)) => break h,
                Ok(None) if raw.len() < 64 * 64 => {
                    self.conn.write(&[], 4)?;
                    raw.extend(self.conn.read(4)?);
                }
                Ok(None) => return Err(Error::Protocol("reply header without terminator".into())),
                Err(e) => return Err(e),
            }
        };
        if trace::enabled(1) {
            let h: Vec<String> = header.iter().map(|e| e.to_string()).collect();
            trace!(1, "← {reply_code} data_len={len} header=[{}]", h.join(", "));
        }
        if reply_code != code {
            return Err(Error::UnexpectedReply { request: code, reply: reply_code });
        }
        let data = if len > 0 {
            self.conn.write(&[], len as u32)?;
            self.conn.read(len)?
        } else {
            Vec::new()
        };
        if !data.is_empty() {
            trace!(
                1,
                "← {len} data bytes in {:?}: {}",
                t0.elapsed(),
                if code.as_str() == "IMG" {
                    format!("<image data, starts {:02x?}>", &data[..data.len().min(8)])
                } else {
                    trace::ascii(&data, 300)
                }
            );
        }
        Ok(Reply { code: reply_code, header, data })
    }

    /// `RunSequence`: request with BUSY/WUP retries and `#err`/`#nrd` mapping.
    pub fn request(&mut self, code: &str, params: Option<&[u8]>) -> Result<Reply> {
        let code = Code::new(code);
        let mut tries = 0;
        loop {
            let r = self.raw_request(code, params)?;
            if let Some((part, factor)) = r.error() {
                trace!(1, "scanner reported error: part={part} factor={factor}");
                return Err(Error::Scanner { part, factor });
            }
            match r.not_ready().as_ref().map(Code::as_str) {
                Some("BUSY") | Some("WUP") if tries < self.busy_retries => {
                    tries += 1;
                    if tries == 1 || tries % 10 == 0 {
                        trace!(1, "scanner not ready ({}), retry #{tries} in 100 ms", r.not_ready().unwrap());
                    }
                    sleep(Duration::from_millis(100));
                    continue;
                }
                Some("RSVD") | Some("AFEN") => return Err(Error::NotReady(r.not_ready().unwrap())),
                _ => return Ok(r),
            }
        }
    }

    fn inquiry(&mut self, code: &str) -> Result<Vec<Entry>> {
        if self.mode != Mode::Control {
            self.set_mode(Mode::Inquiry)?;
        }
        self.request(code, None)?.entries()
    }

    /// `INFO`: model, serial, firmware, ADF/FB features, buffer size, …
    pub fn info(&mut self) -> Result<Vec<Entry>> {
        let info = self.inquiry(req::INFO)?;
        if let Some(dsz) = codec::find(&info, "#DSZ").and_then(Entry::first_int).filter(|&n| n > 0) {
            self.max_param_size = Some(dsz as usize);
        }
        Ok(info)
    }

    /// Device buffer size from the last `INFO` (`#DSZ`), if known.
    pub fn max_param_size(&self) -> Option<usize> {
        self.max_param_size
    }
    /// `CAPA`: capabilities for the front side.
    pub fn capabilities(&mut self) -> Result<Vec<Entry>> {
        self.inquiry(req::CAPA)
    }
    /// `CAPB`: capabilities for the back side.
    pub fn capabilities_back(&mut self) -> Result<Vec<Entry>> {
        self.inquiry(req::CAPB)
    }
    /// `EXI `: extended info.
    pub fn extended_info(&mut self) -> Result<Vec<Entry>> {
        self.inquiry(req::EXI)
    }
    /// `STAT`: status (allowed in inquiry and control mode).
    pub fn status(&mut self) -> Result<Vec<Entry>> {
        self.inquiry(req::STAT)
    }
    /// `RESA`: currently set parameters (control mode).
    pub fn current_params(&mut self) -> Result<Vec<Entry>> {
        self.set_mode(Mode::Control)?;
        self.request(req::RESA, None)?.entries()
    }

    /// `PARA`: set scan parameters (control mode). Checks `#par OK`.
    pub fn set_params(&mut self, params: &[u8]) -> Result<()> {
        self.set_mode(Mode::Control)?;
        let r = self.request(req::PARA, Some(params))?;
        match r.param_status() {
            Some(c) if c.as_str() != "OK" => Err(Error::ParameterRejected(c)),
            _ => Ok(()),
        }
    }

    /// `PARA` with the block spread over several requests when it doesn't fit
    /// the device buffer (`#DSZ`), splitting only between keys, like
    /// epsonscan2's `SendParameters`.
    pub fn set_params_split(&mut self, groups: &[Vec<u8>]) -> Result<()> {
        let max = self.max_param_size.unwrap_or(usize::MAX);
        let mut chunk: Vec<u8> = Vec::new();
        for g in groups {
            if !chunk.is_empty() && chunk.len() + g.len() > max {
                self.set_params(&chunk)?;
                chunk.clear();
            }
            chunk.extend_from_slice(g);
        }
        if !chunk.is_empty() {
            self.set_params(&chunk)?;
        }
        Ok(())
    }

    /// `SRDY #ON  / #OFF`: show "push scan ready" on the panel.
    pub fn push_scan_ready(&mut self, on: bool) -> Result<()> {
        self.set_mode(Mode::Control)?;
        let mut e = Encoder::new();
        e.code(if on { "#ON " } else { "#OFF" });
        self.request(req::SRDY, Some(e.as_bytes())).map(|_| ())
    }

    /// `JOB #STD|#CON|#AFM|#AFC|#END`
    pub fn job_mode(&mut self, mode: &str) -> Result<()> {
        self.set_mode(Mode::Control)?;
        let mut e = Encoder::new();
        e.code(mode);
        self.request(req::JOB, Some(e.as_bytes())).map(|_| ())
    }

    /// `MECH <#ADF LOAD|EJCT …>`
    pub fn mech(&mut self, params: &[u8]) -> Result<()> {
        self.set_mode(Mode::Control)?;
        self.request(req::MECH, Some(params)).map(|_| ())
    }

    /// `TRDT`: start scanning.
    pub fn start_transfer(&mut self) -> Result<()> {
        self.set_mode(Mode::Control)?;
        self.request(req::TRDT, None).map(|_| ())
    }

    /// `IMG `: next image block.
    pub fn image_block(&mut self) -> Result<Reply> {
        self.request(req::IMG, None)
    }

    /// `CAN `
    pub fn cancel(&mut self) -> Result<()> {
        self.request(req::CANCEL, None).map(|_| ())
    }

    /// Full scan: `PARA` → `TRDT` → `IMG` loop. `on_page` gets each finished side.
    /// Returns the number of page sides delivered.
    pub fn scan(&mut self, params: &ScanParams, on_page: impl FnMut(Page) -> Result<()>) -> Result<usize> {
        self.scan_with_progress(params, |_| Ok(()), on_page)
    }

    /// Like [`scan`](Self::scan), but `on_block` is called after every `IMG` block
    /// with the side currently being received. Returning an error (e.g.
    /// [`Error::Cancelled`]) sends `CAN ` and aborts the scan.
    pub fn scan_with_progress(
        &mut self,
        params: &ScanParams,
        mut on_block: impl FnMut(&Progress) -> Result<()>,
        mut on_page: impl FnMut(Page) -> Result<()>,
    ) -> Result<usize> {
        let feeder = matches!(params.source, Source::Adf { .. });
        trace!(1, "scan: {:?}", params);
        self.set_params_split(&params.encode_groups())?;
        self.start_transfer()?;

        let mut open: HashMap<Code, Page> = HashMap::new();
        let mut current = Code::new("IMGA");
        let mut done = 0usize;

        let result = (|| -> Result<()> {
            loop {
                let r = match self.image_block() {
                    Ok(r) => r,
                    Err(e) if e.is_paper_empty() && done > 0 => return Ok(()),
                    Err(e) => return Err(e),
                };
                if r.attention().is_some_and(|c| c.as_str() == "CAN") {
                    self.cancel()?;
                    return Ok(());
                }
                if let Some(s) = r.surface() {
                    current = s;
                }
                trace!(
                    1,
                    "IMG block: surface={current} pst={:?} pen={:?} lft={:?} atn={:?} data={} bytes",
                    r.page_start(),
                    r.page_end(),
                    r.leftover(),
                    r.attention(),
                    r.data.len()
                );
                if let Some(start) = r.page_start() {
                    open.insert(current, Page { surface: current, start, end: None, data: Vec::new(), double_feed: false });
                }
                if !r.data.is_empty() {
                    match open.get_mut(&current) {
                        Some(p) => p.data.extend_from_slice(&r.data),
                        None => return Err(Error::Protocol("image data before #pst".into())),
                    }
                }
                if let Some(p) = open.get(&current) {
                    on_block(&Progress { surface: current, start: p.start, bytes: p.data.len(), sides_done: done })?;
                }
                let mut finished = false;
                if let Some(end) = r.page_end() {
                    if let Some(mut p) = open.remove(&current) {
                        p.end = Some(end);
                        p.double_feed = r.double_feed();
                        on_page(p)?;
                        done += 1;
                    }
                    finished = true;
                }
                if r.leftover() == Some(0) || (finished && !feeder && open.is_empty()) {
                    return Ok(());
                }
            }
        })();
        if result.is_err() {
            let _ = self.cancel();
        }
        result.map(|_| done)
    }

    /// Wait for the panel *Scan* button (`0x90 01`). Other events are returned too.
    pub fn wait_event(&mut self) -> Result<Event> {
        self.conn.wait_event()
    }

    /// Leave ESC/I-2 mode and end the IS job.
    pub fn close(mut self) -> Result<()> {
        if self.mode != Mode::None {
            let _ = self.finalize();
        }
        self.conn.end_job()
    }
}

/// Parse a reply header. `Ok(None)` = terminator not reached yet.
pub fn parse_header(raw: &[u8]) -> Result<Option<(Code, usize, Vec<Entry>)>> {
    let mut t = Tokenizer::new(raw);
    let code = match t.next_token()? {
        Some(Token::Code(c)) => c,
        other => return Err(Error::Protocol(format!("bad reply code {other:?}"))),
    };
    let len = match t.next_token()? {
        Some(tok) => tok.as_int().ok_or_else(|| Error::Protocol(format!("bad reply length {tok:?}")))? as usize,
        None => return Ok(None),
    };
    let mut toks = Vec::new();
    loop {
        match t.next_token() {
            Ok(Some(Token::Key(k))) if k.0 == *b"#---" => break,
            Ok(Some(tok)) => toks.push(tok),
            Ok(None) | Err(_) => return Ok(None),
        }
    }
    Ok(Some((code, len, codec::entries(toks))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad64(s: &[u8]) -> Vec<u8> {
        let mut v = s.to_vec();
        v.resize(64, 0);
        v
    }

    #[test]
    fn header_info() {
        // Captured from a DS-80W.
        let (c, n, h) = parse_header(&pad64(b"INFOx000011C#nrdNONE#---")).unwrap().unwrap();
        assert_eq!(c.as_str(), "INFO");
        assert_eq!(n, 0x11C);
        assert_eq!(codec::find(&h, "#nrd").unwrap().first_code().unwrap().as_str(), "NONE");
    }

    #[test]
    fn header_image() {
        let raw = pad64(b"IMG x0001000#typIMGA#psti0002480i0000000i0003508#---");
        let (_, n, h) = parse_header(&raw).unwrap().unwrap();
        let r = Reply { code: Code::new("IMG"), header: h, data: vec![] };
        assert_eq!(n, 0x1000);
        assert_eq!(r.surface().unwrap().as_str(), "IMGA");
        assert_eq!(r.page_start(), Some(PageStart { width: 2480, dummy_bytes_per_line: 0, height: 3508 }));
    }

    #[test]
    fn header_error() {
        let raw = pad64(b"TRDTx0000000#errADF PE  #---");
        let (_, _, h) = parse_header(&raw).unwrap().unwrap();
        let r = Reply { code: Code::new("TRDT"), header: h, data: vec![] };
        let (p, f) = r.error().unwrap();
        assert_eq!((p.as_str(), f.as_str()), ("ADF", "PE"));
    }

    #[test]
    fn unterminated() {
        assert!(parse_header(&pad64(b"IMG x0000000#typIMGA")).unwrap().is_none());
    }

    #[test]
    fn params_order() {
        let p = ScanParams { source: Source::Adf { duplex: true }, ..Default::default() }.with_area_mm(210.0, 297.0);
        let s = String::from_utf8_lossy(&p.encode()).to_string();
        assert!(s.starts_with("#ADFDPLX#RSMi0000300#RSSi0000300#COLC024#FMTJPG #JPGd085#PAGi0000000#ACQ"));
        assert!(s.ends_with("i0000000i0000000i0002480i0003508"));
    }

    #[test]
    fn jpeg_height_patch() {
        // SOI, APP0 (len 4), SOF0 (precision 8, h 3508, w 2480, 1 comp), SOS…
        let mut j = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0xAA, 0xBB];
        j.extend([0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x0D, 0xB4, 0x09, 0xB0, 0x01, 0x01, 0x11, 0x00]);
        j.extend([0xFF, 0xDA, 0x00, 0x02, 0x12, 0x34, 0xFF, 0xD9]);
        let out = jpeg_with_height(&j, 2800).unwrap();
        assert_eq!(&out[13..15], &2800u16.to_be_bytes());
        assert_eq!(out.len(), j.len());
        assert!(jpeg_with_height(&j, 3508).is_none(), "same height: unchanged");
        assert!(jpeg_with_height(&j, 4000).is_none(), "never grow");
        assert!(jpeg_with_height(b"P6\n", 10).is_none());
    }
}
