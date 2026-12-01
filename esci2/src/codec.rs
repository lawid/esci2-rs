//! ESC/I-2 data encoding.
//!
//! Everything is a sequence of 4-byte primitives (mirrors `CESCI2DataEnumerator`):
//!
//! | first byte | primitive | example |
//! |---|---|---|
//! | `d` | unsigned decimal, 3 digits | `d300` |
//! | `i` | signed decimal, 7 chars (8 bytes total) | `i0001536`, `i-000200` |
//! | `x` | hex, 7 digits (8 bytes total) | `x000FFFF` |
//! | `h` | 3 hex digits = byte length, then data padded to 4 bytes | `h006DS-80W\0\0` |
//! | `#` | key | `#ADF` |
//! | other | 4-char code (space padded) | `C024`, `JPG `, `FEED` |

use crate::error::{Error, Result};
use std::fmt;

/// A 4-byte ASCII code such as `INFO`, `#ADF` or `JPG `.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Code(pub [u8; 4]);

impl Code {
    /// Build from a string; shorter strings are padded with spaces, longer ones truncated.
    pub fn new(s: &str) -> Code {
        let mut b = [b' '; 4];
        for (d, s) in b.iter_mut().zip(s.bytes()) {
            *d = s;
        }
        Code(b)
    }
    /// The code with trailing spaces/NULs trimmed.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("????").trim_end_matches([' ', '\0'])
    }
    pub fn is_key(&self) -> bool {
        self.0[0] == b'#'
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl fmt::Debug for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "'{}'", String::from_utf8_lossy(&self.0))
    }
}
impl From<&str> for Code {
    fn from(s: &str) -> Code {
        Code::new(s)
    }
}

/// One ESC/I-2 primitive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    Key(Code),
    Code(Code),
    Dec(u16),
    Int(i32),
    Hex(u32),
    Bytes(Vec<u8>),
}

impl Token {
    pub fn as_int(&self) -> Option<i64> {
        match *self {
            Token::Dec(v) => Some(v as i64),
            Token::Int(v) => Some(v as i64),
            Token::Hex(v) => Some(v as i64),
            _ => None,
        }
    }
    pub fn as_code(&self) -> Option<Code> {
        match *self {
            Token::Code(c) | Token::Key(c) => Some(c),
            _ => None,
        }
    }
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Token::Bytes(b) => Some(b),
            _ => None,
        }
    }
    /// Lossy string form of a `h`-string (NUL padding trimmed).
    pub fn as_text(&self) -> Option<String> {
        self.as_bytes().map(|b| String::from_utf8_lossy(b).trim_end_matches('\0').to_string())
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Token::Key(c) | Token::Code(c) => write!(f, "{c}"),
            Token::Dec(v) => write!(f, "{v}"),
            Token::Int(v) => write!(f, "{v}"),
            Token::Hex(v) => write!(f, "0x{v:X}"),
            Token::Bytes(b) => match std::str::from_utf8(b) {
                Ok(s) if s.chars().all(|c| !c.is_control() || c == '\0') => {
                    write!(f, "{:?}", s.trim_end_matches('\0'))
                }
                _ => {
                    f.write_str("<")?;
                    for x in b {
                        write!(f, "{x:02x}")?;
                    }
                    f.write_str(">")
                }
            },
        }
    }
}

fn ascii_num(b: &[u8], radix: u32) -> Result<i64> {
    let s = std::str::from_utf8(b).map_err(|_| Error::Protocol(format!("non-ascii number {b:?}")))?;
    i64::from_str_radix(s.trim(), radix).map_err(|_| Error::Protocol(format!("bad number {s:?}")))
}

/// Streaming tokenizer over a byte slice.
pub struct Tokenizer<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Tokenizer<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Tokenizer { buf, pos: 0 }
    }
    pub fn position(&self) -> usize {
        self.pos
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(Error::Protocol("truncated ESC/I-2 data".into()));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }
    /// Next primitive, `Ok(None)` at end of data.
    pub fn next_token(&mut self) -> Result<Option<Token>> {
        if self.pos + 4 > self.buf.len() {
            return Ok(None);
        }
        let four = self.take(4)?;
        let c = [four[0], four[1], four[2], four[3]];
        Ok(Some(match c[0] {
            b'd' => Token::Dec(ascii_num(&c[1..], 10)? as u16),
            b'i' => {
                let mut s = c[1..].to_vec();
                s.extend_from_slice(self.take(4)?);
                Token::Int(ascii_num(&s, 10)? as i32)
            }
            b'x' => {
                let mut s = c[1..].to_vec();
                s.extend_from_slice(self.take(4)?);
                Token::Hex(ascii_num(&s, 16)? as u32)
            }
            b'h' => {
                let n = ascii_num(&c[1..], 16)? as usize;
                let aligned = n.div_ceil(4) * 4;
                let data = self.take(aligned)?;
                Token::Bytes(data[..n].to_vec())
            }
            b'#' => Token::Key(Code(c)),
            _ => Token::Code(Code(c)),
        }))
    }
}

/// Tokenize a whole data block.
pub fn tokenize(buf: &[u8]) -> Result<Vec<Token>> {
    let mut t = Tokenizer::new(buf);
    let mut out = Vec::new();
    while let Some(tok) = t.next_token()? {
        out.push(tok);
    }
    Ok(out)
}

/// A `#KEY` followed by all primitives up to the next key.
///
/// This is a lossless, rule-free view of a data block; nested structures such
/// as `#ADF TYPE FEED DPLX 1SCN …` simply appear as a flat value list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: Code,
    pub values: Vec<Token>,
}

impl Entry {
    pub fn first_int(&self) -> Option<i64> {
        self.values.iter().find_map(Token::as_int)
    }
    pub fn first_code(&self) -> Option<Code> {
        self.values.iter().find_map(Token::as_code)
    }
    pub fn first_text(&self) -> Option<String> {
        self.values.iter().find_map(Token::as_text)
    }
    /// Does a bare code appear among the values (e.g. `DPLX` under `#ADF`)?
    pub fn has_code(&self, code: &str) -> bool {
        let c = Code::new(code);
        self.values.iter().any(|t| t.as_code() == Some(c))
    }
    /// Value following a sub-code, e.g. `#ADF … RESO i0000600` → `RESO`.
    pub fn after(&self, code: &str) -> Option<&Token> {
        let c = Code::new(code);
        let i = self.values.iter().position(|t| t.as_code() == Some(c))?;
        self.values.get(i + 1)
    }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.key)?;
        for v in &self.values {
            write!(f, " {v}")?;
        }
        Ok(())
    }
}

/// Group tokens into entries. Tokens before the first key are dropped.
pub fn entries(tokens: Vec<Token>) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    for t in tokens {
        match t {
            Token::Key(k) => out.push(Entry { key: k, values: Vec::new() }),
            v => {
                if let Some(e) = out.last_mut() {
                    e.values.push(v)
                }
            }
        }
    }
    out
}

/// Parse a data block straight into entries.
pub fn parse_entries(buf: &[u8]) -> Result<Vec<Entry>> {
    Ok(entries(tokenize(buf)?))
}

pub fn find<'a>(entries: &'a [Entry], key: &str) -> Option<&'a Entry> {
    let k = Code::new(key);
    entries.iter().find(|e| e.key == k)
}

/// Builder for ESC/I-2 parameter blocks (mirrors `CESCI2DataConstructor`).
#[derive(Default, Clone, Debug)]
pub struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self::default()
    }
    /// A key or a bare 4-char code (space padded).
    pub fn code(&mut self, c: impl Into<Code>) -> &mut Self {
        self.buf.extend_from_slice(&c.into().0);
        self
    }
    pub fn dec(&mut self, v: u16) -> &mut Self {
        self.buf.extend_from_slice(format!("d{:03}", v.min(999)).as_bytes());
        self
    }
    pub fn int(&mut self, v: i32) -> &mut Self {
        self.buf.extend_from_slice(format!("i{v:07}").as_bytes());
        self
    }
    pub fn hex(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(format!("x{v:07X}").as_bytes());
        self
    }
    pub fn bytes(&mut self, data: &[u8]) -> &mut Self {
        assert!(data.len() <= 0xFFF, "h-string longer than 0xFFF");
        self.buf.extend_from_slice(format!("h{:03X}", data.len()).as_bytes());
        self.buf.extend_from_slice(data);
        let pad = data.len().div_ceil(4) * 4 - data.len();
        self.buf.extend(std::iter::repeat_n(0u8, pad));
        self
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut e = Encoder::new();
        e.code("#ADF").code("DPLX").code("#RSM").int(300).code("#JPG").dec(85).code("#X").hex(0xFF).code("#PRD").bytes(b"DS-80W");
        let toks = tokenize(e.as_bytes()).unwrap();
        assert_eq!(
            toks,
            vec![
                Token::Key("#ADF".into()),
                Token::Code("DPLX".into()),
                Token::Key("#RSM".into()),
                Token::Int(300),
                Token::Key("#JPG".into()),
                Token::Dec(85),
                Token::Key("#X".into()),
                Token::Hex(255),
                Token::Key("#PRD".into()),
                Token::Bytes(b"DS-80W".to_vec()),
            ]
        );
    }

    #[test]
    fn negative_int() {
        assert_eq!(tokenize(b"i-000200").unwrap(), vec![Token::Int(-200)]);
    }

    /// Fragment of a DS-80W INFO reply (serial number replaced).
    #[test]
    fn ds80w_info_fragment() {
        let raw = b"#DSZi0001536#DLS#SRD#EXI#JOBLISTSTD AFM CONTEND #PRDh006DS-80W\0\0#S/Nh00AXXXX000000\0\0";
        let e = parse_entries(raw).unwrap();
        assert_eq!(find(&e, "#DSZ").unwrap().first_int(), Some(1536));
        assert!(find(&e, "#SRD").is_some());
        assert!(find(&e, "#JOB").unwrap().has_code("AFM"));
        assert_eq!(find(&e, "#PRD").unwrap().first_text().as_deref(), Some("DS-80W"));
        assert_eq!(find(&e, "#S/N").unwrap().first_text().as_deref(), Some("XXXX000000"));
    }
}
