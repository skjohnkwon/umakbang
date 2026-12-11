//! Finds FL Studio projects built to exploit the bitmap parser overflow, as a step of the same
//! per-file pass that detects tempo and key.
//!
//! FL Studio 2.7 through 2026.1 share one `.bmp` parser (BeepMap, Harmor and other plugins keep
//! a bitmap in their plugin state). It caps the palette count with a *signed* `colors > 256`, so
//! a BITMAPINFOHEADER whose `biClrUsed` has bit 31 set gets past the cap, and the count times
//! four, cut to 32 bits, is how many bytes are read into a 1024-byte stack buffer. The published
//! proof of concept uses 0x800001DE: 0x778 bytes, 888 past the end. Fixed in 2026.2.
//! Research: zll.la/posts/fl-rce. Advisory: Image-Line knowledge base answer 1020.
//!
//! No encoder writes a palette count of two billion, so that bit is the signature: nothing here
//! has to recognise a payload, only the header that delivers one. The event walk and the rule
//! follow the researcher's own scanner (ziiias.github.io/bitmapoverflowscanner). Files are only
//! read. A clean answer means none of the known delivery shapes is there, not that a project is
//! safe; updating FL Studio is the fix.

use std::path::Path;

const SIGN_BIT: u32 = 0x8000_0000;
const PALETTE_BUFFER: u32 = 1024;
const PLUGIN_NAME: u32 = 0xC9;
const PLUGIN_STATE: u32 = 0xD5;
const EXTENDED: u8 = 0xAC;
/// Projects are a few megabytes; anything near this is not one worth reading whole.
const MAX_READ: u64 = 256 * 1024 * 1024;

/// Whether a file is one this pass checks rather than decodes: a project or a plugin preset.
pub fn applies(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".flp") || lower.ends_with(".fst")
}

/// What is wrong with the file, or `None` when nothing is (or it could not be read: a file
/// that cannot be read cannot be opened in FL Studio either).
pub fn check_file(path: &Path) -> Option<String> {
    if std::fs::metadata(path).ok()?.len() > MAX_READ {
        return None;
    }
    check(&std::fs::read(path).ok()?)
}

fn u16le(b: &[u8], at: usize) -> Option<u16> {
    b.get(at..at.checked_add(2)?).map(|s| u16::from_le_bytes([s[0], s[1]]))
}

fn u32le(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at.checked_add(4)?).map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

struct Event {
    start: usize,
    end: usize,
    id: u32,
    /// The name the last 0xC9 gave, so a 0xD5 state knows whose it is.
    plugin: String,
}

/// The FLdt event stream, as far as it walks. A stream that breaks partway is kept up to the
/// break: the bytes are searched whole regardless, the events only say whose state a header
/// sits in.
fn events(b: &[u8]) -> Vec<Event> {
    let mut out = Vec::new();
    if b.get(..4) != Some(b"FLhd") {
        return out;
    }
    let Some(header) = u32le(b, 4) else { return out };
    let chunk = 8 + header as usize;
    if header < 6 || b.get(chunk..chunk + 4) != Some(b"FLdt") {
        return out;
    }
    let (mut at, mut plugin) = (chunk + 8, String::new());
    while at < b.len() {
        let mut id = b[at] as u32;
        at += 1;
        let mut kind = id >> 6;
        // FL 25.2.4 and later: 0xAC prefixes a four-byte id whose top nibble is the size class.
        if id == EXTENDED as u32 {
            let Some(wide) = u32le(b, at) else { break };
            id = wide;
            at += 4;
            kind = match id >> 28 {
                0 => 0,
                4 => 1,
                8 => 2,
                12 => 3,
                _ => 4,
            };
        }
        let mut length = [1usize, 2, 4, 0, 0][kind as usize];
        if kind == 3 {
            let mut ended = false;
            for i in 0..5 {
                let Some(&digit) = b.get(at) else { break };
                at += 1;
                length += ((digit & 127) as usize) << (7 * i);
                if digit & 128 == 0 {
                    ended = true;
                    break;
                }
            }
            if !ended {
                break;
            }
        }
        let end = at.saturating_add(length).min(b.len());
        if id == PLUGIN_NAME && (4..=256).contains(&length) {
            let units: Vec<u16> = b[at..end].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            let name = String::from_utf16_lossy(&units);
            let name = name.split('\0').next().unwrap_or("").trim();
            plugin = if name.chars().all(|c| (' '..='~').contains(&c)) { name.to_string() } else { String::new() };
        }
        out.push(Event { start: at, end, id, plugin: plugin.clone() });
        if id == PLUGIN_STATE {
            plugin.clear();
        }
        if end < at.saturating_add(length) {
            break;
        }
        at = end;
    }
    out
}

fn event_at(events: &[Event], offset: usize) -> Option<&Event> {
    let i = events.partition_point(|e| e.start <= offset).checked_sub(1)?;
    let e = &events[i];
    (offset < e.end).then_some(e)
}

/// A BITMAPINFOHEADER at `dib` whose palette count has bit 31 set, described. Only the 40-byte
/// header carries a count; the 12-byte core header has none and the parser zeroes it.
fn dangerous_dib(b: &[u8], dib: usize, end: usize) -> Option<String> {
    if u32le(b, dib)? != 40 || dib + 36 > end {
        return None;
    }
    let count = u32le(b, dib + 32)?;
    if count < SIGN_BIT {
        return None;
    }
    let read = count.wrapping_mul(4);
    Some(if read > PALETTE_BUFFER {
        format!("a bitmap whose palette count ({count:#x}) makes FL Studio before 2026.2 read {read} bytes into a {PALETTE_BUFFER}-byte buffer")
    } else {
        format!("a bitmap with an impossible palette count ({count:#x}), the exploit's signature, though this one stays inside the buffer")
    })
}

fn owner(event: Option<&Event>) -> &str {
    event.filter(|e| e.id == PLUGIN_STATE).map_or("", |e| e.plugin.as_str())
}

fn found(detail: String, plugin: &str) -> String {
    if plugin.is_empty() { format!("Carries {detail}.") } else { format!("{plugin} carries {detail}.") }
}

/// The first dangerous bitmap header in a project, preset or bitmap, described.
pub fn check(b: &[u8]) -> Option<String> {
    let events = events(b);
    let mut seen = Vec::new();
    // Bitmaps with a file header: "BM", twelve more bytes, then the DIB header.
    for at in memfind(b, b"BM") {
        let dib = at + 14;
        let event = event_at(&events, at);
        let mut end = event.map_or(b.len(), |e| e.end);
        // BeepMap sizes its stream from the length in front of the image, so that, not the
        // event, is how much of the header the parser sees.
        if let Some(e) = event.filter(|e| e.id == PLUGIN_STATE && e.plugin == "BeepMap") {
            let image = match u32le(b, e.start) {
                Some(0) => Some(e.start + 0x44),
                Some(1) => Some(e.start + 0x1B0),
                _ => None,
            };
            if image == Some(at) {
                if let Some(length) = at.checked_sub(4).and_then(|l| u32le(b, l)) {
                    end = end.min(at.saturating_add(length as usize));
                }
            }
        }
        seen.push(dib);
        if let Some(detail) = dangerous_dib(b, dib, end) {
            return Some(found(detail, owner(event)));
        }
    }
    // A bare DIB header with no "BM" before it: other plugins share the parser and nothing
    // says they all keep the file header. Planes 1, a real bit depth and a bit-31 count
    // together do not happen by chance, so only that combination counts.
    for at in memfind(b, &[40, 0, 0, 0]) {
        if seen.contains(&at) || u16le(b, at + 12) != Some(1) || !matches!(u16le(b, at + 14), Some(1 | 4 | 8 | 16 | 24 | 32)) {
            continue;
        }
        if let Some(detail) = dangerous_dib(b, at, b.len()) {
            return Some(found(detail, owner(event_at(&events, at))));
        }
    }
    None
}

/// Every offset `needle` starts at.
fn memfind<'a>(hay: &'a [u8], needle: &'a [u8]) -> impl Iterator<Item = usize> + 'a {
    let first = needle[0];
    hay.iter().enumerate().filter(move |&(at, &byte)| byte == first && hay[at..].starts_with(needle)).map(|(at, _)| at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn varlen(id: u8, data: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        let mut n = data.len();
        loop {
            let byte = (n & 127) as u8;
            n >>= 7;
            out.push(byte | if n > 0 { 128 } else { 0 });
            if n == 0 {
                break;
            }
        }
        out.extend_from_slice(data);
        out
    }

    fn bmp(colors: u32, file_header: bool) -> Vec<u8> {
        let mut dib = Vec::new();
        for v in [40u32, 16, 16] {
            dib.extend_from_slice(&v.to_le_bytes());
        }
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&8u16.to_le_bytes());
        for v in [0u32, 0, 2835, 2835, colors, 0] {
            dib.extend_from_slice(&v.to_le_bytes());
        }
        dib.extend(std::iter::repeat_n(0u8, 1024));
        if !file_header {
            return dib;
        }
        let mut out = b"BM".to_vec();
        out.extend_from_slice(&(14 + dib.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend(dib);
        out
    }

    /// Version 0 keeps the image at 0x44, its length in the dword just before.
    fn beepmap_state(image: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; 0x40];
        out.extend_from_slice(&(image.len() as u32).to_le_bytes());
        out.extend_from_slice(image);
        out
    }

    fn name(text: &str) -> Vec<u8> {
        text.encode_utf16().chain([0]).flat_map(|u| u.to_le_bytes()).collect()
    }

    fn project(plugin: &str, state: &[u8], extended: bool) -> Vec<u8> {
        let mut stream = vec![0x00, 0x01, 0x42, 140, 0];
        if extended {
            stream.extend_from_slice(&[0xAC, 0x01, 0x01, 0x00, 0x00, 0x07]);
        }
        stream.extend(varlen(0xC9, &name(plugin)));
        stream.extend(varlen(0xD5, state));
        let mut out = b"FLhd".to_vec();
        out.extend_from_slice(&6u32.to_le_bytes());
        out.extend_from_slice(&[0, 0, 1, 0, 96, 0]);
        out.extend_from_slice(b"FLdt");
        out.extend_from_slice(&(stream.len() as u32).to_le_bytes());
        out.extend(stream);
        out
    }

    #[test]
    fn real_palettes_are_clean() {
        for colors in [0, 2, 16, 256, 300] {
            assert_eq!(check(&project("BeepMap", &beepmap_state(&bmp(colors, true)), false)), None, "{colors}");
        }
    }

    #[test]
    fn the_published_count_is_caught_in_beepmap() {
        let found = check(&project("BeepMap", &beepmap_state(&bmp(0x8000_01DE, true)), true)).expect("flagged");
        assert!(found.starts_with("BeepMap carries") && found.contains("read 1912 bytes"), "{found}");
    }

    #[test]
    fn another_plugin_without_a_file_header() {
        let mut state = vec![1, 2];
        state.extend(bmp(0x8000_0400, false));
        let found = check(&project("Harmor", &state, false)).expect("flagged");
        assert!(found.starts_with("Harmor carries"), "{found}");
    }

    /// Over a real library, for false positives: `FLP_GUARD_DIR=Z:\ cargo test --release
    /// flp_guard::tests::a_library -- --ignored --nocapture`. Only reads.
    #[test]
    #[ignore]
    fn a_library() {
        let root = std::env::var("FLP_GUARD_DIR").expect("FLP_GUARD_DIR");
        let (mut checked, mut flagged, mut stack) = (0, Vec::new(), vec![std::path::PathBuf::from(root)]);
        let started = std::time::Instant::now();
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    stack.push(path);
                } else if applies(&path.to_string_lossy()) {
                    checked += 1;
                    if let Some(found) = check_file(&path) {
                        flagged.push(format!("{}: {found}", path.display()));
                    }
                }
            }
        }
        println!("checked {checked} in {:?}, flagged {}", started.elapsed(), flagged.len());
        for line in &flagged {
            println!("  {line}");
        }
    }

    /// One file whatever it is called (a downloaded sample kept without its extension):
    /// `FLP_GUARD_FILE=... cargo test --release flp_guard::tests::a_file -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn a_file() {
        let path = std::env::var("FLP_GUARD_FILE").expect("FLP_GUARD_FILE");
        println!("{path}: {:?}", check(&std::fs::read(&path).expect("readable")));
    }

    #[test]
    fn a_broken_stream_is_still_searched() {
        let mut data = project("BeepMap", &beepmap_state(&bmp(0x8000_01DE, true)), false);
        data[14..18].copy_from_slice(b"XXXX");
        assert!(check(&data).is_some());
        assert!(check(&bmp(0x8000_01DE, true)).is_some());
        assert_eq!(check(&bmp(256, true)), None);
    }
}
