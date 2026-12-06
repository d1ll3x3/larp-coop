//! Knowing the title: the target title binary (build 1.0.2.1) as
//! `larp` maps it (`larp-image-b99f876b74d4a77f.dll`), from bytes alone.
//!
//! - [`PeInfo`]: the PE64 headers (TimeDateStamp, SizeOfImage, sections,
//!   exception directory) parsed from the image's first page.
//! - [`title_by`]: both ridden commands sit where build 1.0.2.1 has them,
//!   begin as expected (or with a jump, if ridden already) and carry their
//!   own id.
//! - [`Pattern`]: `"44 8B 05 ?? ..."` byte signatures, as the trainer's
//!   `thread_hash_count` signature.

use crate::native::{self, NATIVES, RIDES};

/// PE `TimeDateStamp` and `SizeOfImage` of build 1.0.2.1
/// of the target title binary.
pub const TIME_DATE_STAMP: u32 = 0x6AF7_83D4;
pub const SIZE_OF_IMAGE: u32 = 0x0B06_D000;
/// BLAKE3 of the original exe, as larp checks it (for the log).
pub const BLAKE3: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
/// Names under which the image may be listed.
pub const MODULE_NAMES: [&str; 1] = ["larp-image-"];

/// The script runtime's count of registered script threads: a RIP-relative
/// load at +3 (instruction length 7) of a u32; > 0 once scripts run.
pub const THREAD_HASH_COUNT: &str = "44 8B 05 ?? ?? ?? ?? 45 85 C0 0F 84 ?? ?? ?? ?? 89 F0 41 FF C8 C1 E8 10 31 F0 69 C0 6B CA EB 85";
/// The tail of the TLS holder signature (larp patches its first 9 bytes); its
/// `+6` u32 is expected to be 0x1478.
pub const TLS_HOLDER: &str = "48 8B 00 48 8B 90 ?? ?? ?? ?? 31 C0 48 85 D2 75 03 89 01 C3";
pub const TLS_HOLDER_OFFSET: u32 = 0x1478;
/// A sane thread count.
pub const MAX_SCRIPT_THREADS: u32 = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub rva: u32,
    pub size: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeInfo {
    pub time_date_stamp: u32,
    pub size_of_image: u32,
    pub sections: Vec<Section>,
    /// RVA and size of the exception directory (RUNTIME_FUNCTION array).
    pub exception: (u32, u32),
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

impl PeInfo {
    /// The headers in `head` (the image's first bytes, at least a page).
    pub fn parse(head: &[u8]) -> Option<PeInfo> {
        if head.get(0..2)? != b"MZ" {
            return None;
        }
        let nt = u32_at(head, 0x3c)? as usize;
        if !(0x40..=0xf00).contains(&nt) || head.get(nt..nt + 4)? != b"PE\0\0" {
            return None;
        }
        let file = nt + 4;
        let sections_n = usize::from(u16_at(head, file + 2)?);
        let time_date_stamp = u32_at(head, file + 4)?;
        let optional_size = usize::from(u16_at(head, file + 16)?);
        let opt = file + 20;
        if u16_at(head, opt)? != 0x20b {
            return None; // not PE32+
        }
        let size_of_image = u32_at(head, opt + 56)?;
        let dirs_n = u32_at(head, opt + 108)? as usize;
        // Data directory 3: exception.
        let exception = if dirs_n > 3 { (u32_at(head, opt + 112 + 3 * 8)?, u32_at(head, opt + 112 + 3 * 8 + 4)?) } else { (0, 0) };
        let first = opt + optional_size;
        let mut sections = Vec::with_capacity(sections_n);
        for i in 0..sections_n.min(96) {
            let s = first + i * 40;
            let raw = head.get(s..s + 8)?;
            let name = String::from_utf8_lossy(&raw[..raw.iter().position(|b| *b == 0).unwrap_or(8)]).into_owned();
            let virtual_size = u32_at(head, s + 8)?;
            let rva = u32_at(head, s + 12)?;
            let raw_size = u32_at(head, s + 16)?;
            sections.push(Section { name, rva, size: if virtual_size != 0 { virtual_size } else { raw_size } });
        }
        Some(PeInfo { time_date_stamp, size_of_image, sections, exception })
    }

    pub fn is_target_build(&self) -> bool {
        self.time_date_stamp == TIME_DATE_STAMP && self.size_of_image == SIZE_OF_IMAGE
    }

    pub fn section(&self, name: &str) -> Option<&Section> {
        self.sections.iter().find(|s| s.name == name)
    }
}

/// `RUNTIME_FUNCTION` entries (begin, end RVAs) from the exception directory bytes.
pub fn runtime_functions(bytes: &[u8]) -> Vec<(u32, u32)> {
    let (entries, _) = bytes.as_chunks::<12>();
    entries
        .iter()
        .map(|c| (u32::from_le_bytes([c[0], c[1], c[2], c[3]]), u32::from_le_bytes([c[4], c[5], c[6], c[7]])))
        .filter(|(b, e)| e > b)
        .collect()
}

/// Whether an image of `size` bytes is build 1.0.2.1: both ridden commands
/// are where they are known to be, begin as known (or with a jump if
/// ridden already) and carry their ids. `read(offset, len)` gives image bytes.
pub fn title_by(size: usize, read: &dyn Fn(usize, usize) -> Option<Vec<u8>>) -> bool {
    RIDES.iter().all(|(n, head)| {
        let (_, id, at) = NATIVES[*n as usize];
        at + 0x400 <= size
            && read(at, 0x400).is_some_and(|mut code| {
                if code.first() == Some(&0xe9) && code.len() >= head.len() {
                    code[..head.len()].copy_from_slice(head);
                }
                code.starts_with(head) && native::is_handler(&code, id)
            })
    })
}

/// Which ridden commands already begin with a jump (another mod rides them).
pub fn ridden_already(read: &dyn Fn(usize, usize) -> Option<Vec<u8>>) -> Vec<native::Native> {
    RIDES
        .iter()
        .filter(|(n, _)| read(NATIVES[*n as usize].2, 1).is_some_and(|b| b.first() == Some(&0xe9)))
        .map(|(n, _)| *n)
        .collect()
}

/// A byte signature with `??` wildcards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern(Vec<Option<u8>>);

impl Pattern {
    pub fn parse(text: &str) -> Option<Pattern> {
        let bytes: Option<Vec<Option<u8>>> = text
            .split_whitespace()
            .map(|t| if t == "??" || t == "?" { Some(None) } else { u8::from_str_radix(t, 16).ok().map(Some) })
            .collect();
        bytes.filter(|b| !b.is_empty() && b[0].is_some()).map(Pattern)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn at(&self, hay: &[u8], i: usize) -> bool {
        self.0.iter().enumerate().all(|(k, b)| b.is_none_or(|b| hay[i + k] == b))
    }

    /// (number of matches, first match offset).
    pub fn find(&self, hay: &[u8]) -> (usize, Option<usize>) {
        let n = self.0.len();
        if hay.len() < n {
            return (0, None);
        }
        let first_byte = self.0[0].expect("first byte is not a wildcard");
        let (mut count, mut first) = (0, None);
        let mut i = 0;
        while i + n <= hay.len() {
            match hay[i..=hay.len() - n].iter().position(|b| *b == first_byte) {
                Some(p) => i += p,
                None => break,
            }
            if self.at(hay, i) {
                count += 1;
                first.get_or_insert(i);
            }
            i += 1;
        }
        (count, first)
    }

    /// The single match, if exactly one.
    pub fn unique(&self, hay: &[u8]) -> Option<usize> {
        match self.find(hay) {
            (1, first) => first,
            _ => None,
        }
    }
}

/// The address a RIP-relative operand names: `disp` at `instruction +
/// disp_at`, relative to the end of the `len`-byte instruction.
pub fn rip_target(instruction: usize, len: usize, disp: i32) -> usize {
    (instruction + len).wrapping_add_signed(disp as isize)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A PE64 header page with the given stamp/size, a .text section and an exception directory.
    pub fn pe_header(stamp: u32, size: u32) -> Vec<u8> {
        let mut h = vec![0u8; 0x1000];
        h[0..2].copy_from_slice(b"MZ");
        h[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        h[0x80..0x84].copy_from_slice(b"PE\0\0");
        let file = 0x84;
        h[file..file + 2].copy_from_slice(&0x8664u16.to_le_bytes());
        h[file + 2..file + 4].copy_from_slice(&2u16.to_le_bytes());
        h[file + 4..file + 8].copy_from_slice(&stamp.to_le_bytes());
        h[file + 16..file + 18].copy_from_slice(&0xf0u16.to_le_bytes());
        let opt = file + 20;
        h[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        h[opt + 56..opt + 60].copy_from_slice(&size.to_le_bytes());
        h[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        h[opt + 112 + 24..opt + 112 + 28].copy_from_slice(&0x5000u32.to_le_bytes());
        h[opt + 112 + 28..opt + 112 + 32].copy_from_slice(&0x24u32.to_le_bytes());
        let sec = opt + 0xf0;
        for (i, (name, rva, vsize)) in [(".text", 0x1000u32, 0x3000u32), (".pdata", 0x5000, 0x200)].iter().enumerate() {
            let s = sec + i * 40;
            h[s..s + name.len()].copy_from_slice(name.as_bytes());
            h[s + 8..s + 12].copy_from_slice(&vsize.to_le_bytes());
            h[s + 12..s + 16].copy_from_slice(&rva.to_le_bytes());
        }
        h
    }

    #[test]
    fn pe_headers_are_read() {
        let info = PeInfo::parse(&pe_header(TIME_DATE_STAMP, SIZE_OF_IMAGE)).expect("pe");
        assert!(info.is_target_build());
        assert_eq!(info.section(".text"), Some(&Section { name: ".text".into(), rva: 0x1000, size: 0x3000 }));
        assert_eq!(info.exception, (0x5000, 0x24));
        assert!(!PeInfo::parse(&pe_header(TIME_DATE_STAMP + 1, SIZE_OF_IMAGE)).unwrap().is_target_build());
        assert!(!PeInfo::parse(&pe_header(TIME_DATE_STAMP, SIZE_OF_IMAGE - 0x1000)).unwrap().is_target_build());
        assert_eq!(PeInfo::parse(&[0u8; 0x1000]), None);
        let mut bad = pe_header(1, 2);
        bad[0x3c] = 0xff;
        bad[0x3d] = 0xff;
        assert_eq!(PeInfo::parse(&bad), None);
        let mut pe32 = pe_header(1, 2);
        pe32[0x84 + 20] = 0x0b;
        pe32[0x84 + 21] = 0x01;
        assert_eq!(PeInfo::parse(&pe32), None);
    }

    #[test]
    fn runtime_functions_are_listed() {
        let mut b = Vec::new();
        for (begin, end, unwind) in [(0x1000u32, 0x1040u32, 0x9000u32), (0x1040, 0x1040, 0), (0x2000, 0x2100, 0x9010)] {
            b.extend(begin.to_le_bytes());
            b.extend(end.to_le_bytes());
            b.extend(unwind.to_le_bytes());
        }
        assert_eq!(runtime_functions(&b), vec![(0x1000, 0x1040), (0x2000, 0x2100)]);
    }

    #[test]
    fn patterns_find_unique_matches() {
        let p = Pattern::parse(THREAD_HASH_COUNT).expect("parse");
        assert_eq!(p.len(), 32);
        let mut hay = vec![0x44u8; 5000];
        let mut sig = vec![0x44, 0x8b, 0x05, 0x10, 0x20, 0x00, 0x00, 0x45, 0x85, 0xc0, 0x0f, 0x84, 1, 2, 3, 4];
        sig.extend([0x89, 0xf0, 0x41, 0xff, 0xc8, 0xc1, 0xe8, 0x10, 0x31, 0xf0, 0x69, 0xc0, 0x6b, 0xca, 0xeb, 0x85]);
        hay[1234..1234 + 32].copy_from_slice(&sig);
        assert_eq!(p.unique(&hay), Some(1234));
        let disp = i32::from_le_bytes(hay[1237..1241].try_into().unwrap());
        assert_eq!(rip_target(0x1_4000_0000 + 1234, 7, disp), 0x1_4000_0000 + 1234 + 7 + 0x2010);
        hay[4000..4032].copy_from_slice(&sig);
        assert_eq!(p.find(&hay), (2, Some(1234)));
        assert_eq!(p.unique(&hay), None, "two matches is no match");
        assert_eq!(Pattern::parse("?? 00"), None, "leading wildcard");
        assert_eq!(Pattern::parse("zz"), None);
        assert!(Pattern::parse(TLS_HOLDER).is_some());
        assert_eq!(rip_target(100, 7, -20), 87);
    }

    /// A sparse image of build 1.0.2.1: just the two ridden handlers.
    pub fn sparse_title() -> BTreeMap<usize, Vec<u8>> {
        let mut image = BTreeMap::new();
        for (n, head) in RIDES {
            let (_, id, at) = NATIVES[n as usize];
            let mut code = head.to_vec();
            code.extend([0x83, 0x79, 0x10, 0x00, 0x48, 0x89, 0xce, 0x78, 0x10]);
            code.resize(code.len() + 0x10, 0x90);
            code.extend([0x48, 0xb9]);
            code.extend(id.to_le_bytes());
            code.extend([0x48, 0x89, 0x08]);
            code.resize(0x400, 0xcc);
            image.insert(at, code);
        }
        image
    }

    pub fn reader(image: &BTreeMap<usize, Vec<u8>>) -> impl Fn(usize, usize) -> Option<Vec<u8>> + '_ {
        move |at, len| {
            image.iter().find(|(start, code)| at >= **start && at + len <= **start + code.len()).map(|(start, code)| code[at - start..at - start + len].to_vec())
        }
    }

    #[test]
    fn the_title_is_known_by_its_ridden_commands() {
        let image = sparse_title();
        let size = SIZE_OF_IMAGE as usize;
        assert!(title_by(size, &reader(&image)));
        assert!(ridden_already(&reader(&image)).is_empty());
        // Too small an image: no.
        assert!(!title_by(0x3e8_5810, &reader(&image)));
        // Ridden already by someone: still the title, and reported as ridden.
        let mut ridden = image.clone();
        let at = NATIVES[RIDES[0].0 as usize].2;
        ridden.get_mut(&at).unwrap()[..5].copy_from_slice(&[0xe9, 1, 2, 3, 4]);
        assert!(title_by(size, &reader(&ridden)));
        assert_eq!(ridden_already(&reader(&ridden)), vec![RIDES[0].0]);
        // Another build: a different id in one handler.
        let mut other = image.clone();
        let at = NATIVES[RIDES[1].0 as usize].2;
        let code = other.get_mut(&at).unwrap();
        let p = code.windows(2).position(|w| w == [0x48, 0xb9]).unwrap();
        code[p + 2] ^= 1;
        assert!(!title_by(size, &reader(&other)));
        // A different prologue.
        let mut moved = image;
        moved.get_mut(&NATIVES[RIDES[0].0 as usize].2).unwrap()[0] = 0x55;
        assert!(!title_by(size, &reader(&moved)));
    }
}
