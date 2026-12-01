//! Win32 memory engine, live options.txt reader, zero-deadspace trimmer,
//! and HotSpot 64-bit Compressed OOP struct parsers.

use std::path::{Path, PathBuf};

#[cfg(windows)]
use std::collections::HashMap;
#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use std::process::Command;

#[cfg(windows)]
use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
#[cfg(windows)]
use windows_sys::Win32::Foundation::{CloseHandle, BOOL, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM};
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
#[cfg(windows)]
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
#[cfg(windows)]
use windows_sys::Win32::System::Memory::{
    VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, MEM_PRIVATE, PAGE_EXECUTE_READWRITE,
    PAGE_GUARD, PAGE_NOACCESS, PAGE_READWRITE,
};
#[cfg(windows)]
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
};
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
};

// Minecraft 1.16.1 world bounds & Hitbox constants
pub const COORD_MIN: i32 = -30_000_000;
pub const COORD_MAX: i32 = 30_000_000;
pub const Y_MIN: i32 = 0;
pub const Y_MAX: i32 = 255;
pub const PLAYER_BOX_MIN_Y: f64 = -5.0;
pub const PLAYER_BOX_MAX_Y: f64 = 260.0;
pub const PLAYER_BOX_WIDTH_F32: f64 = 0.6000000238418579;
pub const PLAYER_HEIGHTS: [f64; 5] = [
    1.7999999523162842,
    1.8,
    1.5,
    0.6000000238418579,
    0.6,
];

pub const DEFAULT_RENDER_DISTANCE: u32 = 12;

// Memory & deadspace trimming constants
pub const MIN_REGION_SIZE: usize = 65_536; // 64 KB
pub const DEADSPACE_BLOCK_SIZE: usize = 65_536; // 64 KB
pub const MAX_READ_SIZE: usize = 32 * 1024 * 1024; // 32 MB coalesced reads
pub const FALLBACK_READ_SIZE: usize = 4 * 1024 * 1024; // 4 MB GC fallback
pub const ACTIVE_CHUNK_SIZE: usize = 6 * 1024 * 1024; // ~6 MB parallel worker chunks
pub const CHUNK_OVERLAP: usize = 32_768; // 32 KB overlap covers ±16 KB structure/spawner windows

const MAX_USERMODE_ADDR: usize = 0x0000_7FFF_FFFF_FFFF;

pub const MARK_LITERALS: [[u8; 8]; 5] = [
    [0x01, 0, 0, 0, 0, 0, 0, 0],
    [0x09, 0, 0, 0, 0, 0, 0, 0],
    [0x11, 0, 0, 0, 0, 0, 0, 0],
    [0x19, 0, 0, 0, 0, 0, 0, 0],
    [0x05, 0, 0, 0, 0, 0, 0, 0],
];

// --- Zero-Copy Little-Endian Readers ---

#[inline(always)]
pub fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    let b = buf.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

#[inline(always)]
pub fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let b = buf.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline(always)]
pub fn read_i32_le(buf: &[u8], off: usize) -> Option<i32> {
    let b = buf.get(off..off.checked_add(4)?)?;
    Some(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[allow(dead_code)]
#[inline(always)]
pub fn read_f32_le(buf: &[u8], off: usize) -> Option<f32> {
    let b = buf.get(off..off.checked_add(4)?)?;
    Some(f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline(always)]
pub fn read_f64_le(buf: &[u8], off: usize) -> Option<f64> {
    let b = buf.get(off..off.checked_add(8)?)?;
    Some(f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

// --- HotSpot 64-Bit Struct Validation & Parsing ---

#[inline(always)]
pub fn is_valid_hotspot_header(mark_word: u64, klass_ptr: u32) -> bool {
    if mark_word == 0
        || mark_word == u64::MAX
        || mark_word > MAX_USERMODE_ADDR as u64
        || klass_ptr == 0
        || klass_ptr == u32::MAX
    {
        return false;
    }
    let unlocked = (mark_word & 0x07) == 0x01 && (mark_word >> 40) == 0;
    let biased = (mark_word & 0x07) == 0x05;
    let stack_locked = (mark_word & 0x03) == 0x00;
    unlocked || biased || stack_locked
}

#[inline(always)]
pub fn is_valid_hotspot_header_at(addr: usize, mark_word: u64, klass_ptr: u32) -> bool {
    (addr & 7) == 0 && is_valid_hotspot_header(mark_word, klass_ptr)
}

#[inline(always)]
pub fn is_non_primitive_klass(klass_ptr: u32) -> bool {
    klass_ptr != 0 && klass_ptr != u32::MAX && (klass_ptr & 0xFFFF_F000) != 0x2000_0000
}

#[inline(always)]
pub fn has_valid_next_object_at(buf: &[u8], next_off: usize) -> bool {
    let Some(next_mark) = read_u64_le(buf, next_off) else {
        return false;
    };
    let Some(next_klass) = read_u32_le(buf, next_off + 8) else {
        return false;
    };
    is_valid_hotspot_header(next_mark, next_klass)
}

#[inline(always)]
pub fn is_sane_blockpos(x: i32, y: i32, z: i32) -> bool {
    (COORD_MIN..=COORD_MAX).contains(&x)
        && (Y_MIN..=Y_MAX).contains(&y)
        && (COORD_MIN..=COORD_MAX).contains(&z)
        && x != 0
        && z != 0
}

/// HotSpot Box: 12B header + 4B alignment pad + 6 float64 doubles at +16..+63.
#[inline]
pub fn read_hotspot_box(buf: &[u8], hdr_off: usize) -> Option<(u32, [f64; 6])> {
    if hdr_off.checked_add(64)? > buf.len() {
        return None;
    }
    let mark = read_u64_le(buf, hdr_off)?;
    let klass = read_u32_le(buf, hdr_off + 8)?;
    if !is_valid_hotspot_header(mark, klass) {
        return None;
    }
    let vals = [
        read_f64_le(buf, hdr_off + 16)?,
        read_f64_le(buf, hdr_off + 24)?,
        read_f64_le(buf, hdr_off + 32)?,
        read_f64_le(buf, hdr_off + 40)?,
        read_f64_le(buf, hdr_off + 48)?,
        read_f64_le(buf, hdr_off + 56)?,
    ];
    Some((klass, vals))
}

/// HotSpot Vec3d: 12B header + 4B alignment pad + 3 float64 doubles at +16..+39.
#[inline]
pub fn read_hotspot_vec3d(buf: &[u8], hdr_off: usize) -> Option<(u32, [f64; 3])> {
    if hdr_off.checked_add(40)? > buf.len() {
        return None;
    }
    let mark = read_u64_le(buf, hdr_off)?;
    let klass = read_u32_le(buf, hdr_off + 8)?;
    if !is_valid_hotspot_header(mark, klass) || !is_non_primitive_klass(klass) {
        return None;
    }
    let vals = [
        read_f64_le(buf, hdr_off + 16)?,
        read_f64_le(buf, hdr_off + 24)?,
        read_f64_le(buf, hdr_off + 32)?,
    ];
    Some((klass, vals))
}

/// HotSpot BlockPos: 12B header + 3 i32 at +12..+23 + valid +24 next-object header.
#[inline]
pub fn read_hotspot_blockpos(buf: &[u8], hdr_off: usize) -> Option<(u32, i32, i32, i32)> {
    if hdr_off.checked_add(36)? > buf.len() {
        return None;
    }
    let mark = read_u64_le(buf, hdr_off)?;
    let klass = read_u32_le(buf, hdr_off + 8)?;
    if !is_valid_hotspot_header(mark, klass) || !is_non_primitive_klass(klass) {
        return None;
    }
    if !has_valid_next_object_at(buf, hdr_off + 24) {
        return None;
    }
    let x = read_i32_le(buf, hdr_off + 12)?;
    let y = read_i32_le(buf, hdr_off + 16)?;
    let z = read_i32_le(buf, hdr_off + 20)?;
    Some((klass, x, y, z))
}

/// HotSpot BlockBox: 12B header + 6 i32 at +12..+35 + valid +40 next-object header.
#[inline]
pub fn read_hotspot_blockbox(buf: &[u8], hdr_off: usize) -> Option<(u32, [i32; 6])> {
    if hdr_off.checked_add(52)? > buf.len() {
        return None;
    }
    let mark = read_u64_le(buf, hdr_off)?;
    let klass = read_u32_le(buf, hdr_off + 8)?;
    if !is_valid_hotspot_header(mark, klass) {
        return None;
    }
    if !has_valid_next_object_at(buf, hdr_off + 40) {
        return None;
    }
    let vals = [
        read_i32_le(buf, hdr_off + 12)?,
        read_i32_le(buf, hdr_off + 16)?,
        read_i32_le(buf, hdr_off + 20)?,
        read_i32_le(buf, hdr_off + 24)?,
        read_i32_le(buf, hdr_off + 28)?,
        read_i32_le(buf, hdr_off + 32)?,
    ];
    Some((klass, vals))
}

// --- Compressed OOP & Binary-Searched Region Index ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompressedOopConfig {
    pub heap_base: usize,
    pub shift: u32,
}

impl Default for CompressedOopConfig {
    fn default() -> Self {
        Self {
            heap_base: 0,
            shift: 3,
        }
    }
}

impl CompressedOopConfig {
    #[inline]
    pub fn oop_to_addr(self, oop: u32) -> Option<usize> {
        if oop == 0 {
            return None;
        }
        let shifted = (oop as usize).checked_shl(self.shift)?;
        self.heap_base.checked_add(shifted)
    }

    #[inline]
    pub fn addr_to_oop(self, addr: usize) -> Option<u32> {
        if addr <= self.heap_base {
            return None;
        }
        let diff = addr - self.heap_base;
        let mask = (1usize << self.shift) - 1;
        if (diff & mask) != 0 {
            return None;
        }
        let oop = diff >> self.shift;
        if oop >= 1 && oop <= u32::MAX as usize {
            Some(oop as u32)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
pub struct RegionAddressIndex {
    spans: Vec<(usize, usize)>, // sorted non-overlapping (start, end)
    pub min_addr: usize,
    pub max_addr: usize,
}

impl RegionAddressIndex {
    pub fn new(raw_spans: &[(usize, usize)]) -> Self {
        let mut sorted: Vec<(usize, usize)> = raw_spans
            .iter()
            .filter(|&&(_base, size)| size > 0)
            .map(|&(base, size)| (base, base.saturating_add(size)))
            .collect();
        sorted.sort_unstable_by_key(|&(s, _)| s);

        let mut merged: Vec<(usize, usize)> = Vec::with_capacity(sorted.len());
        for (start, end) in sorted {
            if let Some(last) = merged.last_mut() {
                if start <= last.1 {
                    last.1 = last.1.max(end);
                    continue;
                }
            }
            merged.push((start, end));
        }

        let min_addr = merged.first().map(|&(s, _)| s).unwrap_or(0);
        let max_addr = merged.last().map(|&(_, e)| e).unwrap_or(0);
        Self {
            spans: merged,
            min_addr,
            max_addr,
        }
    }

    #[inline]
    pub fn contains(&self, addr: usize, size: usize) -> bool {
        if addr == 0 || self.spans.is_empty() {
            return false;
        }
        let Some(end_needed) = addr.checked_add(size) else {
            return false;
        };
        let idx = self.spans.partition_point(|&(start, _)| start <= addr);
        if idx == 0 {
            return false;
        }
        end_needed <= self.spans[idx - 1].1
    }

    #[inline]
    pub fn resolve_oop(&self, oop: u32, cfg: CompressedOopConfig, size: usize) -> Option<usize> {
        let addr = cfg.oop_to_addr(oop)?;
        if self.contains(addr, size) {
            Some(addr)
        } else {
            None
        }
    }
}

/// Auto-detect plausible Compressed OOP configs (4 MB-aligned bases + shift 3 or 0).
pub fn default_oop_configs(region_idx: &RegionAddressIndex) -> Vec<CompressedOopConfig> {
    const ALIGN_4MB: usize = 4 * 1024 * 1024;
    let mut cfgs = Vec::new();
    let mut seen: std::collections::HashSet<(usize, u32)> = std::collections::HashSet::new();
    let mut push = |heap_base: usize, shift: u32| {
        if seen.insert((heap_base, shift)) {
            cfgs.push(CompressedOopConfig { heap_base, shift });
        }
    };

    if region_idx.max_addr > 0x0008_0000_0000 {
        let aligned_min_4mb = region_idx.min_addr & !(ALIGN_4MB - 1);
        if aligned_min_4mb > 0 {
            push(aligned_min_4mb, 3);
            push(aligned_min_4mb, 0);
        }
        let aligned_2gb = region_idx.min_addr & !0x7FFF_FFFFusize;
        if aligned_2gb > 0 {
            push(aligned_2gb, 3);
        }
    }
    push(0, 3);
    push(0, 0);

    let min_4mb = region_idx.min_addr & !(ALIGN_4MB - 1);
    if min_4mb > 0 {
        push(min_4mb, 3);
        push(min_4mb, 0);
    }

    for &common_base in &[
        0x6000_0000usize,
        0x8000_0000,
        0x1_0000_0000,
        0x4_0000_0000,
        0x7_0000_0000,
        0x8_0000_0000,
    ] {
        if common_base < region_idx.max_addr {
            push(common_base, 3);
            push(common_base, 0);
        }
    }
    cfgs
}

/// Generate candidate Compressed OOP configs capable of encoding `anchor_addr` (shift 3 or 0).
pub fn oop_configs_for_anchor(
    anchor_addr: usize,
    spans: &[(usize, usize)],
) -> Vec<CompressedOopConfig> {
    const ALIGN_4MB: usize = 4 * 1024 * 1024;
    let mut out = Vec::new();
    let mut seen: std::collections::HashSet<(usize, u32)> = std::collections::HashSet::new();

    let mut push = |heap_base: usize, shift: u32| {
        let cfg = CompressedOopConfig { heap_base, shift };
        if cfg.addr_to_oop(anchor_addr).is_some() && seen.insert((heap_base, shift)) {
            out.push(cfg);
        }
    };

    push(0, 3);
    push(0, 0);

    if let Some((_, (res_start, _))) = filter_heap_spans_around_addr(spans, anchor_addr) {
        let aligned = res_start & !(ALIGN_4MB - 1);
        if aligned > 0 {
            push(aligned, 3);
            push(aligned, 0);
        }
    }

    if let Some(&(span_start, _)) = spans
        .iter()
        .find(|&&(b, sz)| anchor_addr >= b && anchor_addr < b.saturating_add(sz))
    {
        let aligned = span_start & !(ALIGN_4MB - 1);
        if aligned > 0 {
            push(aligned, 3);
            push(aligned, 0);
        }
    }

    let aligned_2gb = anchor_addr & !0x7FFF_FFFFusize;
    let aligned_1gb = anchor_addr & !0x3FFF_FFFFusize;
    for &cand_base in &[
        aligned_2gb,
        aligned_1gb,
        0x6000_0000usize,
        0x8000_0000,
        0x1_0000_0000,
        0x4_0000_0000,
        0x7_0000_0000,
        0x8_0000_0000,
    ] {
        if cand_base > 0 {
            push(cand_base, 3);
            push(cand_base, 0);
        }
    }
    out
}

/// Restrict virtual memory spans to the contiguous Java heap reservation surrounding `anchor_addr`
/// (expanding across adjacent/nearby spans while gap <= 128 MB and total window <= 8 GB).
pub fn filter_heap_spans_around_addr(
    spans: &[(usize, usize)],
    anchor_addr: usize,
) -> Option<(Vec<(usize, usize)>, (usize, usize))> {
    if spans.is_empty() || anchor_addr == 0 {
        return None;
    }
    let mut sorted = spans.to_vec();
    sorted.sort_unstable_by_key(|&(b, _)| b);

    let anchor_idx = sorted
        .iter()
        .position(|&(b, sz)| anchor_addr >= b && anchor_addr < b.saturating_add(sz))?;

    const MAX_GAP: usize = 128 * 1024 * 1024;
    const MAX_WINDOW: usize = 8usize * 1024 * 1024 * 1024;

    let mut left = anchor_idx;
    while left > 0 {
        let prev_end = sorted[left - 1].0.saturating_add(sorted[left - 1].1);
        let cur_start = sorted[left].0;
        if cur_start.saturating_sub(prev_end) > MAX_GAP {
            break;
        }
        let right_end = sorted[anchor_idx].0.saturating_add(sorted[anchor_idx].1);
        if right_end.saturating_sub(sorted[left - 1].0) > MAX_WINDOW {
            break;
        }
        left -= 1;
    }

    let mut right = anchor_idx;
    while right + 1 < sorted.len() {
        let cur_end = sorted[right].0.saturating_add(sorted[right].1);
        let next_start = sorted[right + 1].0;
        let next_end = next_start.saturating_add(sorted[right + 1].1);
        if next_start.saturating_sub(cur_end) > MAX_GAP {
            break;
        }
        if next_end.saturating_sub(sorted[left].0) > MAX_WINDOW {
            break;
        }
        right += 1;
    }

    let filtered = sorted[left..=right].to_vec();
    let res_start = filtered.first()?.0;
    let res_end = filtered.last().map(|&(b, sz)| b.saturating_add(sz))?;
    Some((filtered, (res_start, res_end)))
}

// --- Zero-Deadspace Trimmer (Cross-Platform for Tests & Live Scans) ---

#[inline]
fn is_block_all_zero(blk: &[u8]) -> bool {
    let (prefix, words, suffix) = unsafe { blk.align_to::<u64>() };
    prefix.iter().all(|&b| b == 0)
        && words.iter().all(|&w| w == 0)
        && suffix.iter().all(|&b| b == 0)
}

/// Slice raw buffer into 64 KB blocks, discard all-zero deadspace,
/// and coalesce active ranges into ~6 MB parallel chunks with 8192 B overlap.
pub fn trim_zero_deadspace(base_addr: usize, raw_buf: &[u8]) -> (Vec<(usize, Vec<u8>)>, usize) {
    let buf_len = raw_buf.len();
    let mut trimmed_bytes = 0usize;
    let mut active_ranges: Vec<(usize, usize)> = Vec::new();

    let mut off = 0usize;
    while off < buf_len {
        let end = (off + DEADSPACE_BLOCK_SIZE).min(buf_len);
        let blk = &raw_buf[off..end];
        let is_zero = is_block_all_zero(blk);
        if is_zero {
            trimmed_bytes += end - off;
        } else if let Some(last) = active_ranges.last_mut() {
            if last.1 == off {
                last.1 = end;
            } else {
                active_ranges.push((off, end));
            }
        } else {
            active_ranges.push((off, end));
        }
        off = end;
    }

    let mut chunks: Vec<(usize, Vec<u8>)> = Vec::new();
    for (r_start, r_end) in active_ranges {
        let mut pos = r_start;
        while pos < r_end {
            let c_end = (pos + ACTIVE_CHUNK_SIZE).min(r_end);
            chunks.push((base_addr + pos, raw_buf[pos..c_end].to_vec()));
            if c_end >= r_end {
                break;
            }
            pos = (pos + 1).max(c_end.saturating_sub(CHUNK_OVERLAP));
        }
    }

    (chunks, trimmed_bytes)
}

// --- Live options.txt Reader ---

/// Re-read `<gameDir>\options.txt` fresh from disk on every scan.
/// Returns `(render_distance_chunks, render_distance_chunks * 16)`.
pub fn read_render_distance_from_dir(game_dir: &Path) -> (u32, u32) {
    let options_path = game_dir.join("options.txt");
    let mut rd = DEFAULT_RENDER_DISTANCE;
    if let Ok(contents) = std::fs::read_to_string(options_path) {
        for line in contents.lines() {
            if let Some(rest) = line.strip_prefix("renderDistance:") {
                if let Ok(val) = rest.trim().parse::<u32>() {
                    if (2..=64).contains(&val) {
                        rd = val;
                    }
                }
                break;
            }
        }
    }
    (rd, rd * 16)
}

// --- MultiMC / Prism / Vanilla Java Process Discovery (pure, unit-testable) ---

/// Java processes below this private working set are treated as launcher GUIs / helpers, not game clients.
pub const MIN_GAME_WORKING_SET: usize = 400 * 1024 * 1024;

#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct ProcessInfo {
    pub pid: u32,
    pub exe_name: String,
    pub window_title: String,
    pub working_set_bytes: usize,
    pub command_line: String,
    pub cwd: Option<PathBuf>,
}

/// Visible window title belongs to a Minecraft client
/// (`Minecraft 1.16.1`, `Minecraft* 1.16.1`, custom MultiMC / Prism titles).
pub fn is_minecraft_window_title(title: &str) -> bool {
    title.to_ascii_lowercase().contains("minecraft")
}

/// Command line belongs to a Minecraft client JVM (MultiMC / Prism / Fabric / vanilla launcher).
pub fn is_minecraft_command_line(cmdline: &str) -> bool {
    let lower = cmdline.to_ascii_lowercase();
    [
        "org.multimc.entrypoint",
        "org.prismlauncher.entrypoint",
        "net.fabricmc.loader",
        "net.minecraft.client.main",
        "1.16.1",
        "lwjgl",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

/// Pick the active game JVM among all `javaw.exe` / `java.exe` processes:
/// 1. owns a visible "Minecraft" window, 2. largest private working set (> 400 MB),
/// then Minecraft command-line markers and raw working set as tie-breakers.
/// Java processes with neither a Minecraft window nor Minecraft command-line markers
/// (e.g. a Java-based launcher GUI) are only chosen when nothing better exists.
pub fn select_minecraft_candidate(mut cands: Vec<ProcessInfo>) -> Option<ProcessInfo> {
    cands.sort_by_key(|c| {
        let title = is_minecraft_window_title(&c.window_title);
        let cmd = is_minecraft_command_line(&c.command_line);
        std::cmp::Reverse((
            title || cmd,
            title,
            c.working_set_bytes > MIN_GAME_WORKING_SET,
            cmd,
            c.working_set_bytes,
        ))
    });
    cands.into_iter().next()
}

pub fn split_windows_args(cmdline: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in cmdline.chars() {
        match ch {
            '"' => in_quotes = !in_quotes,
            c if c.is_whitespace() && !in_quotes => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

/// Value of `<flag> <value>` or `<flag>=<value>` (case-insensitive flag match, quotes already stripped).
pub fn cmdline_flag_value(tokens: &[String], flag: &str) -> Option<String> {
    let flag_lower = flag.to_ascii_lowercase();
    let prefix = format!("{flag_lower}=");
    for (idx, tok) in tokens.iter().enumerate() {
        let lower = tok.to_ascii_lowercase();
        if lower == flag_lower {
            if let Some(next) = tokens.get(idx + 1) {
                if !next.is_empty() && !next.starts_with("--") {
                    return Some(next.clone());
                }
            }
        } else if lower.starts_with(&prefix) {
            let val = &tok[prefix.len()..];
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Strip whitespace / quotes and trailing path separators (keeping drive roots like `C:\`).
pub fn trim_path_str(s: &str) -> String {
    let mut out = s.trim().trim_matches('"').trim().to_string();
    while (out.ends_with('\\') || out.ends_with('/')) && out.len() > 3 {
        out.pop();
    }
    out
}

/// `-Djava.library.path=<...>\natives` -> `<instance>\.minecraft`, `<instance>\minecraft`, then the path itself.
pub fn natives_option_dirs(lib_path_value: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in lib_path_value.split(';') {
        let trimmed = trim_path_str(entry);
        if trimmed.is_empty() {
            continue;
        }
        let path = PathBuf::from(&trimmed);
        let is_natives = path
            .file_name()
            .map_or(false, |n| n.to_string_lossy().eq_ignore_ascii_case("natives"));
        if is_natives {
            if let Some(parent) = path.parent() {
                out.push(parent.join(".minecraft"));
                out.push(parent.join("minecraft"));
            }
        }
        out.push(path);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameDirSource {
    GameDirArg,
    ProcessCwd,
    NativesParent,
    AppData,
}

impl GameDirSource {
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            GameDirSource::GameDirArg => "--gameDir",
            GameDirSource::ProcessCwd => "process CWD (PEB)",
            GameDirSource::NativesParent => "java.library.path natives parent",
            GameDirSource::AppData => "%APPDATA%\\.minecraft",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GameDirResolution {
    pub dir: PathBuf,
    pub source: GameDirSource,
    #[allow(dead_code)]
    pub has_options: bool,
}

fn looks_like_minecraft_dir(dir: &Path) -> bool {
    dir.file_name()
        .map_or(false, |n| n.to_string_lossy().to_ascii_lowercase().ends_with("minecraft"))
}

/// Resolve the active instance's `.minecraft` folder (MultiMC / Prism never pass `--gameDir`):
/// 1. `--gameDir <path>` from the command line,
/// 2. the JVM's Current Working Directory read from its PEB (MultiMC sets it to `instances\<name>\.minecraft`),
/// 3. `-Djava.library.path=...\natives` -> parent `.minecraft` / `minecraft` (or the path itself),
/// 4. `%APPDATA%\.minecraft`.
///
/// Steps 2–4 require `options.txt`; if none has it, the most specific existing folder is kept
/// (render distance then defaults to 12).
pub fn resolve_game_dir_with<H, E>(
    cmdline: &str,
    cwd: Option<&Path>,
    appdata: Option<&Path>,
    has_options: H,
    dir_exists: E,
) -> GameDirResolution
where
    H: Fn(&Path) -> bool,
    E: Fn(&Path) -> bool,
{
    let tokens = split_windows_args(cmdline);

    if let Some(gd) = cmdline_flag_value(&tokens, "--gameDir") {
        let dir = PathBuf::from(trim_path_str(&gd));
        let has = has_options(&dir);
        if has || dir_exists(&dir) {
            return GameDirResolution {
                dir,
                source: GameDirSource::GameDirArg,
                has_options: has,
            };
        }
    }

    let cwd_dir = cwd.map(|c| PathBuf::from(trim_path_str(&c.to_string_lossy())));
    if let Some(dir) = &cwd_dir {
        if has_options(dir) {
            return GameDirResolution {
                dir: dir.clone(),
                source: GameDirSource::ProcessCwd,
                has_options: true,
            };
        }
    }

    if let Some(lib_path) = cmdline_flag_value(&tokens, "-Djava.library.path") {
        for dir in natives_option_dirs(&lib_path) {
            if has_options(&dir) {
                return GameDirResolution {
                    dir,
                    source: GameDirSource::NativesParent,
                    has_options: true,
                };
            }
        }
    }

    let appdata_dir = appdata.map(|a| a.join(".minecraft"));
    if let Some(dir) = &appdata_dir {
        if has_options(dir) {
            return GameDirResolution {
                dir: dir.clone(),
                source: GameDirSource::AppData,
                has_options: true,
            };
        }
    }

    if let Some(dir) = cwd_dir {
        if dir_exists(&dir) && looks_like_minecraft_dir(&dir) {
            return GameDirResolution {
                dir,
                source: GameDirSource::ProcessCwd,
                has_options: false,
            };
        }
    }

    GameDirResolution {
        dir: appdata_dir.unwrap_or_default(),
        source: GameDirSource::AppData,
        has_options: false,
    }
}

/// Short header label: `instances\<name>\.minecraft` -> `<name>`, otherwise the folder name.
pub fn instance_label_for(dir: &Path) -> String {
    let name_of = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_string());
    let last = name_of(dir).unwrap_or_else(|| dir.to_string_lossy().to_string());
    if last.eq_ignore_ascii_case(".minecraft") || last.eq_ignore_ascii_case("minecraft") {
        if let Some(parent) = dir.parent() {
            let grand_is_instances = parent
                .parent()
                .and_then(name_of)
                .map_or(false, |g| g.eq_ignore_ascii_case("instances"));
            if grand_is_instances {
                if let Some(inst) = name_of(parent) {
                    return inst;
                }
            }
        }
    }
    last
}

// --- Windows x64 PEB Reader (CWD + CommandLine without WMI) ---

pub const PEB_PROCESS_PARAMETERS_OFFSET: usize = 0x20;
pub const RUPP_CURRENT_DIRECTORY_OFFSET: usize = 0x38;
pub const RUPP_COMMAND_LINE_OFFSET: usize = 0x70;

/// Read a 64-bit `UNICODE_STRING { u16 Length; u16 MaximumLength; u32 pad; u64 Buffer; }`.
pub fn read_unicode_string_with<R>(reader: &R, us_addr: usize) -> Option<String>
where
    R: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let hdr = reader(us_addr, 16)?;
    if hdr.len() < 16 {
        return None;
    }
    let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
    let buf_ptr = read_u64_le(&hdr, 8)? as usize;
    if len == 0 || len % 2 != 0 || buf_ptr == 0 || buf_ptr > MAX_USERMODE_ADDR {
        return None;
    }
    let raw = reader(buf_ptr, len)?;
    if raw.len() < len {
        return None;
    }
    let units: Vec<u16> = raw[..len]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s = String::from_utf16_lossy(&units);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

#[derive(Debug, Clone, Default)]
pub struct PebStrings {
    pub cwd: Option<PathBuf>,
    pub command_line: Option<String>,
}

/// PEB+0x20 -> RTL_USER_PROCESS_PARAMETERS; +0x38 CurrentDirectory.DosPath, +0x70 CommandLine.
pub fn read_peb_strings_with<R>(reader: &R, peb_addr: usize) -> Option<PebStrings>
where
    R: Fn(usize, usize) -> Option<Vec<u8>>,
{
    if peb_addr == 0 {
        return None;
    }
    let pp_bytes = reader(peb_addr + PEB_PROCESS_PARAMETERS_OFFSET, 8)?;
    let params = read_u64_le(&pp_bytes, 0)? as usize;
    if params == 0 || params > MAX_USERMODE_ADDR {
        return None;
    }
    let cwd = read_unicode_string_with(reader, params + RUPP_CURRENT_DIRECTORY_OFFSET)
        .map(|s| PathBuf::from(trim_path_str(&s)));
    let command_line = read_unicode_string_with(reader, params + RUPP_COMMAND_LINE_OFFSET);
    if cwd.is_none() && command_line.is_none() {
        return None;
    }
    Some(PebStrings { cwd, command_line })
}

// --- Windows Win32 Implementation ---

#[cfg(windows)]
pub struct ProcessHandle {
    pub raw: HANDLE,
}

#[cfg(windows)]
impl Drop for ProcessHandle {
    fn drop(&mut self) {
        if !self.raw.is_null() && self.raw != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.raw);
            }
        }
    }
}

#[cfg(windows)]
fn get_window_titles_by_pid() -> HashMap<u32, Vec<String>> {
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return 1;
        }
        let mut buf = vec![0u16; (len as usize) + 1];
        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if copied > 0 {
            let title = String::from_utf16_lossy(&buf[..copied as usize]).trim().to_string();
            if !title.is_empty() {
                let mut pid: u32 = 0;
                GetWindowThreadProcessId(hwnd, &mut pid);
                if pid != 0 {
                    let map = &mut *(lparam as *mut HashMap<u32, Vec<String>>);
                    map.entry(pid).or_default().push(title);
                }
            }
        }
        1
    }

    let mut titles: HashMap<u32, Vec<String>> = HashMap::new();
    unsafe {
        let ptr = &mut titles as *mut HashMap<u32, Vec<String>> as LPARAM;
        EnumWindows(Some(enum_cb), ptr);
    }
    titles
}

#[cfg(windows)]
fn get_process_working_set_bytes(pid: u32) -> usize {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return 0;
        }
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let ok = K32GetProcessMemoryInfo(handle, &mut counters, counters.cb);
        CloseHandle(handle);
        if ok != 0 {
            counters.WorkingSetSize
        } else {
            0
        }
    }
}

/// All `javaw.exe` and `java.exe` processes (MultiMC / Prism may launch either).
#[cfg(windows)]
fn list_java_processes() -> Vec<(u32, String)> {
    let mut procs = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return procs;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let exe = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if exe.eq_ignore_ascii_case("javaw.exe") || exe.eq_ignore_ascii_case("java.exe") {
                    procs.push((entry.th32ProcessID, exe));
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    procs
}

/// `PROCESS_BASIC_INFORMATION` (x64 layout) for `NtQueryInformationProcess(ProcessBasicInformation = 0)`.
#[cfg(windows)]
#[repr(C)]
struct PebBasicInfo {
    exit_status: i32,
    peb_base: usize,
    affinity_mask: usize,
    base_priority: i32,
    unique_pid: usize,
    parent_pid: usize,
}

#[cfg(windows)]
fn query_peb_address(handle: HANDLE) -> Option<usize> {
    let mut pbi: PebBasicInfo = unsafe { std::mem::zeroed() };
    let mut ret_len: u32 = 0;
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessBasicInformation,
            &mut pbi as *mut PebBasicInfo as *mut c_void,
            std::mem::size_of::<PebBasicInfo>() as u32,
            &mut ret_len,
        )
    };
    if status >= 0 && pbi.peb_base != 0 {
        Some(pbi.peb_base)
    } else {
        None
    }
}

/// Read the target JVM's CWD + CommandLine straight from its PEB via `ReadProcessMemory`.
#[cfg(windows)]
pub fn read_process_peb_strings(handle: HANDLE) -> Option<PebStrings> {
    let peb = query_peb_address(handle)?;
    read_peb_strings_with(&|addr, size| read_process_bytes(handle, addr, size), peb)
}

#[cfg(windows)]
fn probe_java_process(pid: u32, exe: String, titles_by_pid: &HashMap<u32, Vec<String>>) -> ProcessInfo {
    let window_title = titles_by_pid
        .get(&pid)
        .map(|v| v.join(" | "))
        .unwrap_or_default();
    let working_set_bytes = get_process_working_set_bytes(pid);

    let mut raw = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if raw.is_null() {
        raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
    }
    let peb = if raw.is_null() {
        None
    } else {
        let handle = ProcessHandle { raw };
        read_process_peb_strings(handle.raw)
    }
    .unwrap_or_default();

    ProcessInfo {
        pid,
        exe_name: exe,
        window_title,
        working_set_bytes,
        command_line: peb.command_line.unwrap_or_default(),
        cwd: peb.cwd,
    }
}

#[cfg(windows)]
pub fn detect_minecraft_process(explicit_pid: Option<u32>) -> Result<ProcessInfo, String> {
    let titles_by_pid = get_window_titles_by_pid();
    let java_procs = list_java_processes();

    if let Some(pid) = explicit_pid {
        let exe = java_procs
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, e)| e.clone())
            .unwrap_or_else(|| "javaw.exe".to_string());
        let mut info = probe_java_process(pid, exe, &titles_by_pid);
        if info.window_title.is_empty() {
            info.window_title = info.exe_name.clone();
        }
        return Ok(info);
    }

    let cands: Vec<ProcessInfo> = java_procs
        .into_iter()
        .map(|(pid, exe)| probe_java_process(pid, exe, &titles_by_pid))
        .collect();

    select_minecraft_candidate(cands).ok_or_else(|| {
        "Minecraft (javaw.exe / java.exe) is not running. Launch your MultiMC / Prism / vanilla 1.16.1 instance and load a world."
            .to_string()
    })
}

/// Slow WMI fallback, only used when the PEB of the target process is unreadable.
#[cfg(windows)]
fn get_process_command_line(pid: u32) -> String {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let ps_cmd = format!("(Get-CimInstance Win32_Process -Filter 'ProcessId={pid}').CommandLine");
    if let Ok(out) = Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    String::new()
}

/// Resolve the instance `.minecraft` folder for a detected JVM (`--gameDir` -> PEB CWD -> natives -> APPDATA).
#[cfg(windows)]
pub fn detect_game_dir(info: &ProcessInfo) -> GameDirResolution {
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let cmdline = if info.command_line.is_empty() && info.cwd.is_none() {
        get_process_command_line(info.pid)
    } else {
        info.command_line.clone()
    };
    resolve_game_dir_with(
        &cmdline,
        info.cwd.as_deref(),
        appdata.as_deref(),
        |d| d.join("options.txt").is_file(),
        |d| d.is_dir(),
    )
}

#[cfg(windows)]
pub fn open_minecraft_process(explicit_pid: Option<u32>) -> Result<(ProcessHandle, ProcessInfo), String> {
    let info = detect_minecraft_process(explicit_pid)?;
    let raw = unsafe { OpenProcess(PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, 0, info.pid) };
    if raw.is_null() {
        return Err(format!("Unable to open {} (PID {}).", info.exe_name, info.pid));
    }
    Ok((ProcessHandle { raw }, info))
}

#[cfg(windows)]
pub fn collect_private_heap_spans(handle: HANDLE) -> Vec<(usize, usize)> {
    let mut addr: usize = 0;
    let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let mbi_size = std::mem::size_of::<MEMORY_BASIC_INFORMATION>();

    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut cur_base: Option<usize> = None;
    let mut cur_size: usize = 0;

    while addr < MAX_USERMODE_ADDR {
        let ret = unsafe { VirtualQueryEx(handle, addr as *const c_void, &mut mbi, mbi_size) };
        if ret == 0 {
            break;
        }
        let base = mbi.BaseAddress as usize;
        let size = mbi.RegionSize;
        if size == 0 {
            break;
        }

        let base_protect = mbi.Protect & 0xFF;
        let is_readable_rw =
            base_protect == PAGE_READWRITE || base_protect == PAGE_EXECUTE_READWRITE;
        let is_guarded_or_noaccess =
            (mbi.Protect & PAGE_GUARD) != 0 || base_protect == PAGE_NOACCESS;
        let valid = mbi.State == MEM_COMMIT
            && mbi.Type == MEM_PRIVATE
            && is_readable_rw
            && !is_guarded_or_noaccess
            && size >= MIN_REGION_SIZE;

        if valid {
            if let Some(cb) = cur_base {
                if base == cb + cur_size && cur_size + size <= MAX_READ_SIZE {
                    cur_size += size;
                } else {
                    spans.push((cb, cur_size));
                    cur_base = Some(base);
                    cur_size = size;
                }
            } else {
                cur_base = Some(base);
                cur_size = size;
            }
        } else if let Some(cb) = cur_base.take() {
            spans.push((cb, cur_size));
            cur_size = 0;
        }

        let next_addr = base.saturating_add(size);
        if next_addr <= addr {
            break;
        }
        addr = next_addr;
    }

    if let Some(cb) = cur_base {
        spans.push((cb, cur_size));
    }
    spans
}

/// Compare post-scan `VirtualQueryEx` spans against pre-scan spans and return ONLY newly
/// committed address ranges (indicating a G1GC Eden evacuation occurred during the scan).
pub fn diff_new_heap_spans(
    prev: &[(usize, usize)],
    curr: &[(usize, usize)],
) -> Vec<(usize, usize)> {
    let mut new_spans = Vec::new();
    for &(c_base, c_size) in curr {
        let c_end = c_base.saturating_add(c_size);
        let mut cursor = c_base;
        for &(p_base, p_size) in prev {
            let p_end = p_base.saturating_add(p_size);
            if p_end <= cursor {
                continue;
            }
            if p_base >= c_end {
                break;
            }
            if p_base > cursor {
                let gap = p_base - cursor;
                if gap >= MIN_REGION_SIZE {
                    new_spans.push((cursor, gap));
                }
            }
            cursor = cursor.max(p_end);
            if cursor >= c_end {
                break;
            }
        }
        if cursor < c_end {
            let rem = c_end - cursor;
            if rem >= MIN_REGION_SIZE {
                new_spans.push((cursor, rem));
            }
        }
    }
    new_spans
}

#[cfg(windows)]
pub fn read_process_bytes_by_addr(handle_addr: usize, address: usize, size: usize) -> Option<Vec<u8>> {
    read_process_bytes(handle_addr as HANDLE, address, size)
}

#[cfg(windows)]
pub fn read_process_bytes_into(
    handle: HANDLE,
    address: usize,
    size: usize,
    buf: &mut Vec<u8>,
) -> Option<usize> {
    if address == 0 || size == 0 {
        return None;
    }
    if buf.len() < size {
        buf.resize(size, 0);
    }
    let mut bytes_read: usize = 0;
    let ok = unsafe {
        ReadProcessMemory(
            handle,
            address as *const c_void,
            buf.as_mut_ptr() as *mut c_void,
            size,
            &mut bytes_read,
        )
    };
    if ok == 0 || bytes_read == 0 {
        return None;
    }
    Some(bytes_read)
}

#[cfg(windows)]
pub fn read_process_bytes(handle: HANDLE, address: usize, size: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let bytes_read = read_process_bytes_into(handle, address, size, &mut buf)?;
    buf.truncate(bytes_read);
    Some(buf)
}

/// Sample non-zero 64 KB blocks across `buf` for at least one valid HotSpot header,
/// skipping non-JVM OpenGL / LWJGL native buffers without dropping heap regions
/// that begin with large primitive arrays.
pub fn has_hotspot_header_in_prefix(buf: &[u8]) -> bool {
    let mut checked_blocks = 0usize;
    let mut blk_off = 0usize;
    while blk_off < buf.len() && checked_blocks < 16 {
        let end = (blk_off + DEADSPACE_BLOCK_SIZE).min(buf.len());
        let blk = &buf[blk_off..end];
        if !is_block_all_zero(blk) {
            checked_blocks += 1;
            let scan_len = blk.len().min(4096);
            let mut off = 0usize;
            while off + 12 <= scan_len {
                if let (Some(m), Some(k)) = (read_u64_le(blk, off), read_u32_le(blk, off + 8)) {
                    if is_valid_hotspot_header(m, k) {
                        return true;
                    }
                }
                off += 8;
            }
        }
        blk_off = end;
    }
    false
}

#[allow(dead_code)]
#[cfg(windows)]
pub fn read_active_chunks_from_spans(
    handle: HANDLE,
    spans: &[(usize, usize)],
) -> (Vec<(usize, Vec<u8>)>, usize) {
    read_active_chunks_from_spans_filtered(handle, spans, None)
}

#[cfg(windows)]
pub fn read_active_chunks_from_spans_filtered(
    handle: HANDLE,
    spans: &[(usize, usize)],
    heap_reservation: Option<(usize, usize)>,
) -> (Vec<(usize, Vec<u8>)>, usize) {
    use rayon::prelude::*;

    const PARALLEL_READ_SIZE: usize = 8 * 1024 * 1024;
    let handle_addr = handle as usize;
    let trust_heap = heap_reservation.is_some();

    let mut tasks: Vec<(usize, usize)> = Vec::new();
    for &(base, region_size) in spans {
        if let Some((res_start, res_end)) = heap_reservation {
            let span_end = base.saturating_add(region_size);
            if span_end <= res_start || base >= res_end {
                continue;
            }
        }
        let mut offset = 0usize;
        while offset < region_size {
            let chunk_addr = base + offset;
            let read_len = PARALLEL_READ_SIZE.min(region_size - offset);
            tasks.push((chunk_addr, read_len));
            if offset + read_len >= region_size {
                break;
            }
            offset += 1.max(read_len.saturating_sub(CHUNK_OVERLAP));
        }
    }

    let results: Vec<(Vec<(usize, Vec<u8>)>, usize)> = tasks
        .into_par_iter()
        .map_init(
            || Vec::with_capacity(PARALLEL_READ_SIZE),
            |scratch, (chunk_addr, read_len)| {
                let h = handle_addr as HANDLE;
                if let Some(n) = read_process_bytes_into(h, chunk_addr, read_len, scratch) {
                    let data = &scratch[..n];
                    if trust_heap || has_hotspot_header_in_prefix(data) {
                        trim_zero_deadspace(chunk_addr, data)
                    } else {
                        (Vec::new(), n)
                    }
                } else {
                    let mut local_chunks = Vec::new();
                    let mut local_trimmed = 0usize;
                    let mut sub_off = 0usize;
                    while sub_off < read_len {
                        let sub_len = FALLBACK_READ_SIZE.min(read_len - sub_off);
                        if let Some(n) =
                            read_process_bytes_into(h, chunk_addr + sub_off, sub_len, scratch)
                        {
                            let sub_data = &scratch[..n];
                            if trust_heap || has_hotspot_header_in_prefix(sub_data) {
                                let (c_list, t_bytes) =
                                    trim_zero_deadspace(chunk_addr + sub_off, sub_data);
                                local_chunks.extend(c_list);
                                local_trimmed += t_bytes;
                            } else {
                                local_trimmed += n;
                            }
                        }
                        if sub_off + sub_len >= read_len {
                            break;
                        }
                        sub_off += 1.max(sub_len.saturating_sub(CHUNK_OVERLAP));
                    }
                    (local_chunks, local_trimmed)
                }
            },
        )
        .collect();

    let mut all_chunks: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut total_trimmed = 0usize;
    for (c_list, t_bytes) in results {
        all_chunks.extend(c_list);
        total_trimmed += t_bytes;
    }
    all_chunks.sort_unstable_by_key(|(addr, _)| *addr);
    (all_chunks, total_trimmed)
}
