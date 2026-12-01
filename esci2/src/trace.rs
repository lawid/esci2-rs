//! Minimal stderr tracing, controlled by [`set_level`] or the `ESCI2_TRACE` env var.
//!
//! * 0: off
//! * 1: ESC/I-2 requests/replies, mode switches, IS session events
//! * 2: every IS frame (header + hex dump)
//! * 3: full hex dumps (no truncation)

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, Once};
use std::time::{SystemTime, UNIX_EPOCH};

static LEVEL: AtomicU8 = AtomicU8::new(0);
static INIT: Once = Once::new();

type Sink = Box<dyn Fn(&str) + Send>;
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Route trace output to `f` instead of stderr (e.g. into a TUI log pane).
/// `f` receives whole lines, possibly several separated by `\n`.
pub fn set_sink(f: impl Fn(&str) + Send + 'static) {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
}

/// Emit already-formatted trace text (ending in `\n`).
pub fn emit(text: &str) {
    match SINK.lock() {
        Ok(g) if g.is_some() => (g.as_ref().unwrap())(text.trim_end_matches('\n')),
        _ => eprint!("{text}"),
    }
}

pub fn set_level(l: u8) {
    INIT.call_once(|| {});
    LEVEL.store(l, Ordering::Relaxed);
}

pub fn level() -> u8 {
    INIT.call_once(|| {
        if let Some(l) = std::env::var("ESCI2_TRACE").ok().and_then(|v| v.parse().ok()) {
            LEVEL.store(l, Ordering::Relaxed);
        }
    });
    LEVEL.load(Ordering::Relaxed)
}

pub fn enabled(l: u8) -> bool {
    level() >= l
}

/// `HH:MM:SS.mmm` UTC.
pub fn stamp() -> String {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let s = d.as_secs() % 86400;
    format!("{:02}:{:02}:{:02}.{:03}", s / 3600, s % 3600 / 60, s % 60, d.subsec_millis())
}

/// Printable preview: ASCII as-is, other bytes as `\xNN`.
pub fn ascii(b: &[u8], max: usize) -> String {
    let mut s = String::new();
    for &c in b.iter().take(max) {
        if (0x20..0x7f).contains(&c) {
            s.push(c as char)
        } else if c == 0 {
            s.push('·')
        } else {
            s.push_str(&format!("\\x{c:02x}"))
        }
    }
    if b.len() > max {
        s.push_str(&format!("… (+{} bytes)", b.len() - max));
    }
    s
}

/// Classic hex dump; truncated to 256 bytes unless level >= 3.
pub fn hexdump(b: &[u8]) -> String {
    let max = if enabled(3) { b.len() } else { b.len().min(256) };
    let mut out = String::new();
    for (i, chunk) in b[..max].chunks(16).enumerate() {
        out.push_str(&format!("            {:04x}  ", i * 16));
        for j in 0..16 {
            match chunk.get(j) {
                Some(x) => out.push_str(&format!("{x:02x} ")),
                None => out.push_str("   "),
            }
        }
        out.push(' ');
        out.extend(chunk.iter().map(|&c| if (0x20..0x7f).contains(&c) { c as char } else { '.' }));
        out.push('\n');
    }
    if max < b.len() {
        out.push_str(&format!("            … {} more bytes (use level 3 for full dumps)\n", b.len() - max));
    }
    out
}

#[macro_export]
macro_rules! trace {
    ($lvl:expr, $($t:tt)*) => {
        if $crate::trace::enabled($lvl) {
            $crate::trace::emit(&format!("{} [{}] {}\n", $crate::trace::stamp(), match $lvl { 1 => "esci2", 2 => "is   ", _ => "dump " }, format!($($t)*)));
        }
    };
}
