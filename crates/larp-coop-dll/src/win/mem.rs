//! Memory checks, the search for the title's image, and the read-only look
//! at the script runtime's thread count.

use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_IMAGE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD,
    PAGE_NOACCESS, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
};
use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};

use crate::native::Native;
use crate::title::{self, PeInfo, Pattern};

pub fn readable(at: usize, len: usize) -> bool {
    allowed(at, len, false)
}

/// Whether `len` bytes at `at` are committed and readable (and writable if `write`).
pub fn allowed(at: usize, len: usize, write: bool) -> bool {
    let (mut at, end) = (at, at.saturating_add(len));
    if at < 0x1_0000 {
        return false;
    }
    while at < end {
        // SAFETY: a plain query about an address.
        let region = unsafe {
            let mut region: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            if VirtualQuery(at as _, &mut region, std::mem::size_of_val(&region)) == 0 || region.RegionSize == 0 {
                return false;
            }
            region
        };
        if region.State != MEM_COMMIT || region.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 || region.Protect == 0 {
            return false;
        }
        let writes = PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
        if write && region.Protect & writes == 0 {
            return false;
        }
        let next = (region.BaseAddress as usize).saturating_add(region.RegionSize);
        if next <= at {
            return false;
        }
        at = next;
    }
    true
}

/// `T` at `at`, if readable.
pub fn read<T: Copy>(at: usize) -> Option<T> {
    // SAFETY: checked readable; T is plain data.
    readable(at, std::mem::size_of::<T>()).then(|| unsafe { std::ptr::read_unaligned(at as *const T) })
}

pub fn read_u32(at: usize) -> Option<u32> {
    read::<u32>(at)
}

/// `len` bytes at `base + at` within an image of `size`, if readable.
pub fn image_bytes(base: usize, size: usize, at: usize, len: usize) -> Option<Vec<u8>> {
    let end = at.checked_add(len)?;
    // SAFETY: inside the image and readable.
    (end <= size && readable(base + at, len)).then(|| unsafe { std::slice::from_raw_parts((base + at) as *const u8, len) }.to_vec())
}

/// Whether the image of `size` at `base` is build 1.0.2.1.
///
/// # Safety
/// `base` is a mapped image of at least `size` bytes (each read is checked).
pub unsafe fn is_title(base: usize, size: usize) -> bool {
    title::title_by(size, &|at, len| image_bytes(base, size, at, len))
}

/// Ridden commands that already begin with a jump.
///
/// # Safety
/// As [`is_title`].
pub unsafe fn ridden_already(base: usize, size: usize) -> Vec<Native> {
    title::ridden_already(&|at, len| image_bytes(base, size, at, len))
}

fn headers(base: usize) -> Option<PeInfo> {
    image_bytes(base, 0x1000, 0, 0x1000).and_then(|h| PeInfo::parse(&h))
}

pub enum Search {
    Title { base: usize, size: usize, how: &'static str, info: Option<PeInfo> },
    /// The image is there but is not build 1.0.2.1.
    Wrong { what: String },
    NotYet,
}

fn modules() -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    // SAFETY: plain module listing of our own process.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: MODULEENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<MODULEENTRY32W>() as u32;
        let mut more = Module32FirstW(snap, &mut entry);
        while more != 0 {
            let name_len = entry.szModule.iter().position(|c| *c == 0).unwrap_or(entry.szModule.len());
            out.push((entry.modBaseAddr as usize, entry.modBaseSize as usize, String::from_utf16_lossy(&entry.szModule[..name_len])));
            more = Module32NextW(snap, &mut entry);
        }
        CloseHandle(snap);
    }
    out
}

fn named_like_title(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    title::MODULE_NAMES.iter().any(|n| lower.starts_with(n))
}

/// Looks for the title's image: the module list first, then a sweep of the
/// address space for an image whose PE stamp and size are build 1.0.2.1;
/// either way confirmed by [`is_title`].
pub fn find_title() -> Search {
    let mut wrong: Option<String> = None;
    let min_size = 0x3e8_5810 + 0x400;
    for (base, size, name) in modules() {
        // SAFETY: a listed module of this process; every read is checked.
        if size >= min_size && unsafe { is_title(base, size) } {
            return Search::Title { base, size, how: "module list", info: headers(base) };
        }
        if named_like_title(&name) {
            let info = headers(base);
            wrong = Some(format!(
                "module {name} at {base:#x}, {size:#x} bytes, stamp {:#x}",
                info.as_ref().map_or(0, |i| i.time_date_stamp)
            ));
        }
    }
    // Fallback: images not in the module list.
    let mut system: SYSTEM_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: fills the struct.
    unsafe { GetSystemInfo(&mut system) };
    let mut at = system.lpMinimumApplicationAddress as usize;
    let max = system.lpMaximumApplicationAddress as usize;
    let mut queried = 0;
    while at < max && queried < 400_000 {
        // SAFETY: a plain query.
        let region = unsafe {
            let mut region: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            if VirtualQuery(at as _, &mut region, std::mem::size_of_val(&region)) == 0 || region.RegionSize == 0 {
                break;
            }
            region
        };
        queried += 1;
        let start = region.BaseAddress as usize;
        if region.State == MEM_COMMIT && region.Type == MEM_IMAGE && region.AllocationBase as usize == start
            && let Some(info) = headers(start)
            && info.is_target_build()
        {
            let size = info.size_of_image as usize;
            // SAFETY: an image of this process; every read is checked.
            if unsafe { is_title(start, size) } {
                return Search::Title { base: start, size, how: "PE stamp sweep", info: Some(info) };
            }
            wrong = Some(format!("image at {start:#x} has the 1.0.2.1 stamp and size but not its commands"));
        }
        let next = start + region.RegionSize;
        if next <= at {
            break;
        }
        at = next;
    }
    match wrong {
        Some(what) => Search::Wrong { what },
        None => Search::NotYet,
    }
}

/// The address of the script runtime's thread count (read only), from the
/// `thread_hash_count` signature in `.text`.
///
/// # Safety
/// The image of `size` at `base` is mapped.
pub unsafe fn script_counter(base: usize, size: usize, info: Option<&PeInfo>) -> Result<usize, String> {
    let info = info.ok_or("no PE headers")?;
    let text = info.section(".text").ok_or("no .text section")?;
    let (start, len) = (text.rva as usize, text.size as usize);
    if start + len > size || len < 64 {
        return Err(format!(".text out of the image ({start:#x}+{len:#x})"));
    }
    if !readable(base + start, len) {
        return Err(".text not wholly readable".into());
    }
    // SAFETY: checked readable just above, inside the image.
    let hay = unsafe { std::slice::from_raw_parts((base + start) as *const u8, len) };
    let pattern = Pattern::parse(title::THREAD_HASH_COUNT).ok_or("bad signature")?;
    let (count, first) = pattern.find(hay);
    let Some(at) = first.filter(|_| count == 1) else {
        return Err(format!("thread count signature found {count} times, not once"));
    };
    let disp = i32::from_le_bytes(hay[at + 3..at + 7].try_into().expect("4 bytes"));
    let counter = title::rip_target(base + start + at, 7, disp);
    if !readable(counter, 4) {
        return Err(format!("thread count at {counter:#x} not readable"));
    }
    // A cross-check only: the TLS holder offset the trainer expects.
    if let Some(tls) = Pattern::parse(title::TLS_HOLDER).and_then(|p| p.unique(hay)) {
        let offset = u32::from_le_bytes(hay[tls + 6..tls + 10].try_into().expect("4 bytes"));
        log!("TLS holder offset {offset:#x} (expected {:#x})", title::TLS_HOLDER_OFFSET);
    }
    Ok(counter)
}
