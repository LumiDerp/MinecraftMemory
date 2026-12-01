//! Interactive terminal radar (CLI mode) and persistent GUI/CLI launch mode toggle.

use std::fmt::Write as FmtWrite;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::scanner::{
    filter_snapshot, filter_structures, BarterQuota, ChestFilter, ChestResult, Dimension,
    JvmKlassCache, ScanSnapshot, ScannerOptions, SpawnerResult, StructureResult, ViewMode,
    WorldKnowledgeCache,
};
use crate::ui::{
    emit_completion_chime, fmt_coord, perform_live_scan, spawn_global_hotkey_listener,
    vk_display_name, HotkeyAction, SharedHotkeyState,
};

const DEFAULT_ROW_CAP: usize = 20;
const MODE_CONFIG_FILENAME: &str = "spawner_finder_mode.txt";

// ANSI color helpers (24-bit TrueColor matching the dark-slate GUI palette)
const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const FG_PRIMARY: &str = "\x1b[38;2;230;236;245m";
const FG_MUTED: &str = "\x1b[38;2;142;153;176m";
const FG_EMERALD: &str = "\x1b[38;2;16;185;129m";
const FG_CRIMSON: &str = "\x1b[38;2;239;68;68m";
const FG_VIOLET: &str = "\x1b[38;2;168;85;247m";
const FG_GOLD: &str = "\x1b[38;2;245;158;11m";
const FG_CYAN: &str = "\x1b[38;2;56;189;248m";
const FG_ORANGE: &str = "\x1b[38;2;251;146;60m";
const FG_PINK: &str = "\x1b[38;2;251;113;133m";
const BG_EMERALD_DARK: &str = "\x1b[48;2;13;53;39m";
const BG_SELECTED: &str = "\x1b[48;2;24;54;78m";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    Gui,
    Cli,
}

impl LaunchMode {
    pub fn toggle(self) -> Self {
        match self {
            LaunchMode::Gui => LaunchMode::Cli,
            LaunchMode::Cli => LaunchMode::Gui,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            LaunchMode::Gui => "gui",
            LaunchMode::Cli => "cli",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            LaunchMode::Gui => "GUI (Native Window)",
            LaunchMode::Cli => "CLI (Terminal Radar)",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "gui" | "window" | "ui" | "1" | "g" => Some(LaunchMode::Gui),
            "cli" | "tui" | "terminal" | "console" | "2" | "c" => Some(LaunchMode::Cli),
            _ => None,
        }
    }
}

pub fn mode_config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join(MODE_CONFIG_FILENAME);
        }
    }
    PathBuf::from(MODE_CONFIG_FILENAME)
}

pub fn load_launch_mode_from_path(path: &Path) -> LaunchMode {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| LaunchMode::parse_str(&s))
        .unwrap_or(LaunchMode::Gui)
}

pub fn save_launch_mode_to_path(path: &Path, mode: LaunchMode) -> io::Result<()> {
    std::fs::write(path, format!("{}\n", mode.as_str()))
}

pub fn load_saved_launch_mode() -> LaunchMode {
    load_launch_mode_from_path(&mode_config_path())
}

pub fn save_launch_mode(mode: LaunchMode) {
    let _ = save_launch_mode_to_path(&mode_config_path(), mode);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliExit {
    Quit(i32),
    SwitchToGui,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyEvent {
    Char(char),
    Enter,
    Esc,
    Tab,
    Left,
    Right,
    Up,
    Down,
    CtrlC,
}

// --- Windows Console Raw Input & VT100 Output Guard ---

#[cfg(windows)]
mod console {
    use super::KeyEvent;
    use std::ptr;
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetConsoleScreenBufferInfo, GetNumberOfConsoleInputEvents, GetStdHandle,
        ReadConsoleInputW, SetConsoleMode, SetConsoleOutputCP, SetConsoleTitleW,
        CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
        ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, INPUT_RECORD, KEY_EVENT,
        STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };

    const VK_TAB: u16 = 0x09;
    const VK_RETURN: u16 = 0x0D;
    const VK_ESCAPE: u16 = 0x1B;
    const VK_LEFT: u16 = 0x25;
    const VK_UP: u16 = 0x26;
    const VK_RIGHT: u16 = 0x27;
    const VK_DOWN: u16 = 0x28;
    const LEFT_CTRL_PRESSED: u32 = 0x0008;
    const RIGHT_CTRL_PRESSED: u32 = 0x0004;

    pub struct ConsoleGuard {
        in_handle: HANDLE,
        out_handle: HANDLE,
        orig_in_mode: Option<u32>,
        orig_out_mode: Option<u32>,
        alt_screen: bool,
        pub is_tty: bool,
    }

    impl ConsoleGuard {
        pub fn enter(alt_screen: bool, title: Option<&str>) -> Self {
            unsafe {
                let _ = SetConsoleOutputCP(65001);
                let in_handle = GetStdHandle(STD_INPUT_HANDLE);
                let out_handle = GetStdHandle(STD_OUTPUT_HANDLE);

                let mut orig_in_mode = None;
                let mut orig_out_mode = None;
                let mut is_tty = false;

                if in_handle != INVALID_HANDLE_VALUE && !in_handle.is_null() {
                    let mut mode: u32 = 0;
                    if GetConsoleMode(in_handle, &mut mode) != 0 {
                        orig_in_mode = Some(mode);
                        is_tty = true;
                        let raw_mode =
                            mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT);
                        let _ = SetConsoleMode(in_handle, raw_mode);
                    }
                }

                if out_handle != INVALID_HANDLE_VALUE && !out_handle.is_null() {
                    let mut mode: u32 = 0;
                    if GetConsoleMode(out_handle, &mut mode) != 0 {
                        orig_out_mode = Some(mode);
                        let vt_mode =
                            mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING | ENABLE_PROCESSED_OUTPUT;
                        let _ = SetConsoleMode(out_handle, vt_mode);
                    }
                }

                if let Some(t) = title {
                    let wide: Vec<u16> = t.encode_utf16().chain(std::iter::once(0)).collect();
                    let _ = SetConsoleTitleW(wide.as_ptr());
                }

                if alt_screen && is_tty {
                    print!("\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H");
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                }

                Self {
                    in_handle,
                    out_handle,
                    orig_in_mode,
                    orig_out_mode,
                    alt_screen: alt_screen && is_tty,
                    is_tty,
                }
            }
        }

        pub fn size(&self) -> (usize, usize) {
            unsafe {
                if self.out_handle != INVALID_HANDLE_VALUE && !self.out_handle.is_null() {
                    let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
                    if GetConsoleScreenBufferInfo(self.out_handle, &mut info) != 0 {
                        let w = (info.srWindow.Right - info.srWindow.Left + 1).max(60) as usize;
                        let h = (info.srWindow.Bottom - info.srWindow.Top + 1).max(20) as usize;
                        return (w, h);
                    }
                }
            }
            (110, 34)
        }

        pub fn poll_key(&self) -> Option<KeyEvent> {
            if !self.is_tty || self.in_handle == INVALID_HANDLE_VALUE || self.in_handle.is_null() {
                return None;
            }
            unsafe {
                loop {
                    let mut pending: u32 = 0;
                    if GetNumberOfConsoleInputEvents(self.in_handle, &mut pending) == 0
                        || pending == 0
                    {
                        return None;
                    }
                    let mut rec: INPUT_RECORD = std::mem::zeroed();
                    let mut read: u32 = 0;
                    if ReadConsoleInputW(self.in_handle, &mut rec, 1, &mut read) == 0 || read == 0 {
                        return None;
                    }
                    if rec.EventType != KEY_EVENT as u16 {
                        continue;
                    }
                    let ke = rec.Event.KeyEvent;
                    if ke.bKeyDown == 0 {
                        continue;
                    }
                    let ctrl = (ke.dwControlKeyState & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED)) != 0;
                    let u = ke.uChar.UnicodeChar;
                    if ctrl && (u == 3 || u == b'c' as u16 || u == b'C' as u16) {
                        return Some(KeyEvent::CtrlC);
                    }
                    match ke.wVirtualKeyCode {
                        VK_RETURN => return Some(KeyEvent::Enter),
                        VK_ESCAPE => return Some(KeyEvent::Esc),
                        VK_TAB => return Some(KeyEvent::Tab),
                        VK_LEFT => return Some(KeyEvent::Left),
                        VK_RIGHT => return Some(KeyEvent::Right),
                        VK_UP => return Some(KeyEvent::Up),
                        VK_DOWN => return Some(KeyEvent::Down),
                        _ => {}
                    }
                    if u != 0 {
                        if let Some(ch) = char::from_u32(u as u32) {
                            return Some(KeyEvent::Char(ch));
                        }
                    }
                    let _ = ptr::null::<u8>();
                }
            }
        }
    }

    impl Drop for ConsoleGuard {
        fn drop(&mut self) {
            if self.alt_screen {
                print!("\x1b[0m\x1b[?25h\x1b[?1049l");
                let _ = std::io::Write::flush(&mut std::io::stdout());
            } else if self.is_tty {
                print!("\x1b[0m\x1b[?25h");
                let _ = std::io::Write::flush(&mut std::io::stdout());
            }
            unsafe {
                if let Some(mode) = self.orig_in_mode {
                    let _ = SetConsoleMode(self.in_handle, mode);
                }
                if let Some(mode) = self.orig_out_mode {
                    let _ = SetConsoleMode(self.out_handle, mode);
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod console {
    use super::KeyEvent;

    pub struct ConsoleGuard {
        pub is_tty: bool,
    }

    impl ConsoleGuard {
        pub fn enter(_alt_screen: bool, _title: Option<&str>) -> Self {
            Self { is_tty: false }
        }

        pub fn size(&self) -> (usize, usize) {
            (110, 34)
        }

        pub fn poll_key(&self) -> Option<KeyEvent> {
            None
        }
    }
}

// --- Interactive Launch Mode Toggle Screen ---

pub fn render_launcher_menu(selected: LaunchMode) -> String {
    let gui_pill = if selected == LaunchMode::Gui {
        format!("{BG_SELECTED}{BOLD}{FG_EMERALD} [● GUI ] {RESET}")
    } else {
        format!("{FG_MUTED} [  GUI ] {RESET}")
    };
    let cli_pill = if selected == LaunchMode::Cli {
        format!("{BG_SELECTED}{BOLD}{FG_CYAN} [● CLI ] {RESET}")
    } else {
        format!("{FG_MUTED} [  CLI ] {RESET}")
    };

    let mut out = String::new();
    let _ = writeln!(out, "{FG_CYAN}{BOLD}╔══════════════════════════════════════════════════════════╗{RESET}");
    let _ = writeln!(out, "{FG_CYAN}{BOLD}║{RESET}         {BOLD}{FG_PRIMARY}MCSR Heap Radar — 1.16.1  Mode Launcher{RESET}          {FG_CYAN}{BOLD}║{RESET}");
    let _ = writeln!(out, "{FG_CYAN}{BOLD}╠══════════════════════════════════════════════════════════╣{RESET}");
    let _ = writeln!(
        out,
        "{FG_CYAN}{BOLD}║{RESET}  Launch Toggle:   {gui_pill}  {FG_MUTED}<──>{RESET}  {cli_pill}           {FG_CYAN}{BOLD}║{RESET}"
    );
    let _ = writeln!(
        out,
        "{FG_CYAN}{BOLD}║{RESET}  Active Choice:   {BOLD}{FG_PRIMARY}{:<38}{RESET} {FG_CYAN}{BOLD}║{RESET}",
        selected.display_label()
    );
    let _ = writeln!(out, "{FG_CYAN}{BOLD}╟──────────────────────────────────────────────────────────╢{RESET}");
    let _ = writeln!(
        out,
        "{FG_CYAN}{BOLD}║{RESET}   {BOLD}{FG_GOLD}[T] / [Tab] / [←→]{RESET}  {FG_PRIMARY}Toggle launch mode (GUI <-> CLI){RESET}   {FG_CYAN}{BOLD}║{RESET}"
    );
    let _ = writeln!(
        out,
        "{FG_CYAN}{BOLD}║{RESET}   {BOLD}{FG_EMERALD}[Enter] / [Space]{RESET}   {FG_PRIMARY}Launch selected mode{RESET}               {FG_CYAN}{BOLD}║{RESET}"
    );
    let _ = writeln!(
        out,
        "{FG_CYAN}{BOLD}║{RESET}   {BOLD}{FG_CYAN}[1] / [G]{RESET}           {FG_PRIMARY}Launch GUI immediately{RESET}             {FG_CYAN}{BOLD}║{RESET}"
    );
    let _ = writeln!(
        out,
        "{FG_CYAN}{BOLD}║{RESET}   {BOLD}{FG_CYAN}[2] / [C]{RESET}           {FG_PRIMARY}Launch CLI immediately{RESET}             {FG_CYAN}{BOLD}║{RESET}"
    );
    let _ = writeln!(
        out,
        "{FG_CYAN}{BOLD}║{RESET}   {BOLD}{FG_MUTED}[Q] / [Esc]{RESET}         {FG_MUTED}Quit{RESET}                               {FG_CYAN}{BOLD}║{RESET}"
    );
    let _ = writeln!(out, "{FG_CYAN}{BOLD}╚══════════════════════════════════════════════════════════╝{RESET}");
    let _ = writeln!(
        out,
        "{FG_MUTED}Tip: Skip this menu anytime with --gui, --cli, or --default.{RESET}"
    );
    out
}

/// Shows the interactive launch mode toggle prompt and persists the chosen mode.
/// Returns `None` if the user quits.
pub fn prompt_launch_mode() -> Option<LaunchMode> {
    let mut selected = load_saved_launch_mode();
    let guard = console::ConsoleGuard::enter(false, Some("MCSR Heap Radar — Launcher"));

    if !guard.is_tty {
        // Fallback for piped / non-interactive stdin
        println!("MCSR Heap Radar — 1.16.1 Mode Launcher");
        println!("Current default: {}", selected.display_label());
        print!("Enter [g]ui, [c]li, [t]oggle, [Enter] for default, or [q]uit: ");
        let _ = io::stdout().flush();
        let mut line = String::new();
        if io::stdin().read_line(&mut line).is_ok() {
            let trimmed = line.trim().to_ascii_lowercase();
            let chosen = match trimmed.as_str() {
                "" => Some(selected),
                "t" | "toggle" => Some(selected.toggle()),
                "q" | "quit" | "exit" => None,
                other => LaunchMode::parse_str(other).or(Some(selected)),
            };
            if let Some(m) = chosen {
                save_launch_mode(m);
            }
            return chosen;
        }
        return Some(selected);
    }

    let draw = |sel: LaunchMode| {
        print!("\x1b[2J\x1b[H{}", render_launcher_menu(sel));
        let _ = io::stdout().flush();
    };
    draw(selected);

    loop {
        if let Some(ev) = guard.poll_key() {
            match ev {
                KeyEvent::Tab
                | KeyEvent::Left
                | KeyEvent::Right
                | KeyEvent::Up
                | KeyEvent::Down
                | KeyEvent::Char('t')
                | KeyEvent::Char('T') => {
                    selected = selected.toggle();
                    save_launch_mode(selected);
                    draw(selected);
                }
                KeyEvent::Enter | KeyEvent::Char(' ') => {
                    save_launch_mode(selected);
                    return Some(selected);
                }
                KeyEvent::Char('1') | KeyEvent::Char('g') | KeyEvent::Char('G') => {
                    save_launch_mode(LaunchMode::Gui);
                    return Some(LaunchMode::Gui);
                }
                KeyEvent::Char('2') | KeyEvent::Char('c') | KeyEvent::Char('C') => {
                    save_launch_mode(LaunchMode::Cli);
                    return Some(LaunchMode::Cli);
                }
                KeyEvent::Esc | KeyEvent::CtrlC | KeyEvent::Char('q') | KeyEvent::Char('Q') => {
                    return None;
                }
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
}

// --- Interactive CLI Radar Renderer & Runtime ---

enum WorkerCmd {
    ScanNow {
        trigger_hotkey: Option<String>,
        options: ScannerOptions,
    },
    ClearCache,
    Shutdown,
}

enum WorkerMsg {
    Snapshot {
        snap: Box<ScanSnapshot>,
        trigger_hotkey: Option<String>,
    },
    Error(String),
    CacheCleared,
    HotkeyBound(u32),
    HotkeyBindCancelled,
}

fn spawn_cli_scanner_worker(
    explicit_pid: Option<u32>,
    override_xz: Option<(i32, i32)>,
    cmd_rx: mpsc::Receiver<WorkerCmd>,
    msg_tx: mpsc::Sender<WorkerMsg>,
    scanning_flag: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut klass_cache = JvmKlassCache::default();
        let mut knowledge_cache = WorldKnowledgeCache::default();
        let mut prev_quota_met = false;

        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                WorkerCmd::Shutdown => break,
                WorkerCmd::ClearCache => {
                    knowledge_cache.clear();
                    prev_quota_met = false;
                    let _ = msg_tx.send(WorkerMsg::CacheCleared);
                }
                WorkerCmd::ScanNow {
                    trigger_hotkey,
                    options,
                } => {
                    scanning_flag.store(true, Ordering::Relaxed);
                    let res =
                        perform_live_scan(explicit_pid, &mut klass_cache, override_xz, options);
                    match res {
                        Ok(raw_snap) => {
                            let mut merged = knowledge_cache.merge_snapshot(&raw_snap);
                            if !options.scan_chests {
                                merged.chests.clear();
                            }
                            if merged.barter_quota.all_met && !prev_quota_met {
                                emit_completion_chime();
                            }
                            prev_quota_met = merged.barter_quota.all_met;
                            let _ = msg_tx.send(WorkerMsg::Snapshot {
                                snap: Box::new(merged),
                                trigger_hotkey,
                            });
                        }
                        Err(err) => {
                            let _ = msg_tx.send(WorkerMsg::Error(err));
                        }
                    }
                    scanning_flag.store(false, Ordering::Relaxed);
                }
            }
        }
    });
}

pub struct CliViewState<'a> {
    pub snapshot: Option<&'a ScanSnapshot>,
    pub error_msg: Option<&'a str>,
    pub toast_msg: Option<&'a str>,
    pub is_scanning: bool,
    pub scan_elapsed_secs: f64,
    pub options: ScannerOptions,
    pub last_trigger_label: Option<&'a str>,
    pub render_only: bool,
    pub view_mode: ViewMode,
    pub chest_filter: ChestFilter,
    pub cap_rows: bool,
    pub show_radar: bool,
    pub term_width: usize,
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

fn dim_ansi(dim: Dimension) -> (&'static str, &'static str) {
    match dim {
        Dimension::Overworld => ("OVERWORLD", FG_EMERALD),
        Dimension::TheNether => ("THE NETHER", FG_CRIMSON),
        Dimension::TheEnd => ("THE END", FG_VIOLET),
        Dimension::Unknown => ("UNKNOWN", FG_MUTED),
    }
}

fn structure_ansi(name: &str) -> &'static str {
    if name.starts_with("Bastion") {
        FG_GOLD
    } else if name == "Nether Fortress" || name == "Stronghold" {
        FG_CRIMSON
    } else if name == "Mineshaft" || name == "Village" || name == "Desert Temple" || name == "Ruined Portal" {
        FG_VIOLET
    } else {
        FG_CYAN
    }
}

fn chest_ansi(label: &str, has_target: bool) -> &'static str {
    let lower = label.to_ascii_lowercase();
    if lower.contains("diamond") {
        FG_CYAN
    } else if lower.contains("obsidian") || lower.contains("crying") {
        FG_VIOLET
    } else if lower.contains("tnt") || lower.contains("crossbow") {
        FG_PINK
    } else if lower.contains("gold") || lower.contains("carrot") || !has_target {
        FG_GOLD
    } else {
        FG_EMERALD
    }
}

fn progress_bar(val: i32, target: i32, width: usize) -> String {
    let met = val >= target;
    let filled = ((val.max(0) as f64 / target.max(1) as f64).clamp(0.0, 1.0) * width as f64).round()
        as usize;
    let empty = width.saturating_sub(filled);
    let color = if met { FG_EMERALD } else { FG_CYAN };
    format!(
        "{color}{}{FG_MUTED}{}{RESET}",
        "█".repeat(filled),
        "░".repeat(empty)
    )
}

fn render_quota_section(out: &mut String, q: &BarterQuota) {
    let dust_equiv = q.glowstone_blocks * 4 + q.glowstone_dust;
    let _ = writeln!(
        out,
        "{BOLD}{FG_MUTED}BARTER QUOTA{RESET}  \
         Pearls {BOLD}{}{}/{}{RESET} [{}]  \
         Obby {BOLD}{}{}/{}{RESET} [{}]  \
         FireRes {BOLD}{}{}/{}{RESET} [{}]  \
         Bonus {BOLD}{}{}/{}{RESET} [{}]",
        if q.ender_pearls >= 20 { FG_EMERALD } else { FG_PRIMARY },
        q.ender_pearls,
        20,
        progress_bar(q.ender_pearls, 20, 6),
        if q.obsidian >= 20 { FG_EMERALD } else { FG_PRIMARY },
        q.obsidian,
        20,
        progress_bar(q.obsidian, 20, 6),
        if q.fire_res_potions >= 2 { FG_EMERALD } else { FG_PRIMARY },
        q.fire_res_potions,
        2,
        progress_bar(q.fire_res_potions, 2, 4),
        if q.bonus_obby_or_crying >= 1 { FG_EMERALD } else { FG_PRIMARY },
        q.bonus_obby_or_crying,
        1,
        progress_bar(q.bonus_obby_or_crying, 1, 3),
    );
    let _ = writeln!(
        out,
        "              \
         Explosives {BOLD}{}{}/{}{RESET} [{}]  \
         {FG_MUTED}({} Beds + {} Anchors | Str:{} Wool:{} Cry:{} Glow:{}/12d){RESET}",
        if q.total_explosives >= 6 { FG_EMERALD } else { FG_PRIMARY },
        q.total_explosives,
        6,
        progress_bar(q.total_explosives, 6, 6),
        q.beds_craftable,
        q.anchors_craftable,
        q.string,
        q.wool,
        q.crying_obsidian,
        dust_equiv,
    );
    if q.all_met {
        let _ = writeln!(
            out,
            "{BG_EMERALD_DARK}{BOLD}{FG_EMERALD} ★ QUOTA COMPLETE — READY TO LEAVE BASTION ★ {RESET}"
        );
    }
}

fn render_ascii_radar(
    out: &mut String,
    snap: Option<&ScanSnapshot>,
    spawners: &[&SpawnerResult],
    structures: &[&StructureResult],
    chests: &[&ChestResult],
) {
    const W: usize = 37;
    const H: usize = 11;
    let cx = W / 2;
    let cy = H / 2;
    let mut grid = vec![vec![('·', FG_MUTED); W]; H];

    for x in 0..W {
        grid[cy][x] = ('─', FG_MUTED);
    }
    for y in 0..H {
        grid[y][cx] = ('│', FG_MUTED);
    }
    grid[cy][cx] = ('@', FG_PRIMARY);

    let range_blocks = snap.map(|s| s.max_render_blocks.max(64) as f64).unwrap_or(192.0);
    if let Some(p) = snap.and_then(|s| s.player.as_ref()) {
        let plot = |grid: &mut [Vec<(char, &'static str)>], wx: f64, wz: f64, sym: char, color: &'static str| {
            let nx = ((wx - p.x) / range_blocks).clamp(-1.0, 1.0);
            let nz = ((wz - p.z) / range_blocks).clamp(-1.0, 1.0);
            let gx = (cx as f64 + nx * (cx as f64 - 1.0)).round() as isize;
            let gy = (cy as f64 + nz * (cy as f64 - 1.0)).round() as isize;
            let ux = gx.clamp(0, (W - 1) as isize) as usize;
            let uy = gy.clamp(0, (H - 1) as isize) as usize;
            if !(ux == cx && uy == cy) {
                grid[uy][ux] = (sym, color);
            }
        };

        for ch in chests {
            let c = if ch.has_target_item { FG_EMERALD } else { FG_GOLD };
            plot(&mut grid, ch.x + 0.5, ch.z + 0.5, '$', c);
        }
        for st in structures {
            plot(
                &mut grid,
                st.center_x as f64 + 0.5,
                st.center_z as f64 + 0.5,
                'S',
                structure_ansi(&st.structure_type),
            );
        }
        for sp in spawners {
            let (sym, c) = if sp.mob_type == "Blaze" {
                ('B', FG_ORANGE)
            } else {
                ('F', FG_CYAN)
            };
            plot(&mut grid, sp.x as f64 + 0.5, sp.z as f64 + 0.5, sym, c);
        }
    }

    let _ = writeln!(
        out,
        "{BOLD}{FG_MUTED}2D ASCII RADAR{RESET} {FG_MUTED}(range ±{:.0}m | {FG_PRIMARY}@{FG_MUTED} You  {FG_VIOLET}S{FG_MUTED} Structure  {FG_ORANGE}B{FG_MUTED} Blaze  {FG_CYAN}F{FG_MUTED} Silverfish  {FG_EMERALD}${FG_MUTED} Chest){RESET}",
        range_blocks
    );
    let _ = writeln!(out, "                 {FG_MUTED}N (-Z){RESET}");
    for (row_idx, row) in grid.iter().enumerate() {
        let left_lbl = if row_idx == cy { "W " } else { "  " };
        let right_lbl = if row_idx == cy { " E" } else { "" };
        let _ = write!(out, "{FG_MUTED}{left_lbl}{RESET}");
        for &(ch, color) in row {
            let _ = write!(out, "{color}{ch}{RESET}");
        }
        let _ = writeln!(out, "{FG_MUTED}{right_lbl}{RESET}");
    }
    let _ = writeln!(out, "                 {FG_MUTED}S (+Z){RESET}");
}

/// Pure terminal frame renderer for live CLI display and unit tests.
pub fn render_cli_frame(state: &CliViewState<'_>) -> String {
    let width = state.term_width.clamp(78, 160);
    let rule = "─".repeat(width);
    let mut out = String::with_capacity(4096);

    // 1. Header Telemetry Bar
    let proc_txt = match state.snapshot {
        Some(s) => match &s.instance_name {
            Some(inst) => format!("PID {} | {inst}", s.pid),
            None => format!("PID {}", s.pid),
        },
        None => "Waiting for Minecraft 1.16.1".to_string(),
    };
    let dim = state.snapshot.map_or(Dimension::Unknown, |s| s.dimension);
    let (dim_lbl, dim_col) = dim_ansi(dim);

    let scan_meta = if state.is_scanning {
        format!("{FG_CYAN}{BOLD}Scanning {:.1}s...{RESET}", state.scan_elapsed_secs)
    } else if let Some(s) = state.snapshot {
        let ms = (s.elapsed_sec * 1000.0).round() as u64;
        format!(
            "{FG_MUTED}Render: {}ch ({}m) • Scan: {}ms • {}",
            s.render_distance, s.max_render_blocks, ms, s.timestamp_str
        )
    } else {
        format!("{FG_MUTED}Initializing...{RESET}")
    };

    let _ = writeln!(
        out,
        "{BOLD}{FG_CYAN}MCSR HEAP RADAR — 1.16.1 (CLI){RESET}  {FG_PRIMARY}[{proc_txt}]{RESET}  {BOLD}{dim_col}[{dim_lbl}]{RESET}  {scan_meta}{RESET}"
    );

    // Player coordinates + Nether/Overworld portal conversion
    if let Some(p) = state.snapshot.and_then(|s| s.player.as_ref()) {
        let portal_str = match dim {
            Dimension::Overworld => {
                let nx = (p.x / 8.0).round() as i32;
                let nz = (p.z / 8.0).round() as i32;
                format!("  {FG_CRIMSON}[Nether: ({nx}, {nz})]{RESET}")
            }
            Dimension::TheNether => {
                let ox = (p.x * 8.0).round() as i32;
                let oz = (p.z * 8.0).round() as i32;
                format!("  {FG_EMERALD}[Overworld: ({ox}, {oz})]{RESET}")
            }
            _ => String::new(),
        };
        let _ = writeln!(
            out,
            "{FG_PRIMARY}Player: {BOLD}({:.1}, {:.1}, {:.1}){RESET}{portal_str}",
            p.x, p.y, p.z
        );
    } else {
        let _ = writeln!(out, "{FG_MUTED}Player: Detecting...{RESET}");
    }

    // Active mode pills
    let hk_name = vk_display_name(state.options.hotkey_vk);
    let hk_pill = if state.options.is_binding_hotkey {
        format!("{FG_GOLD}{BOLD}BIND: Press any key to bind (Esc to cancel)...{RESET}")
    } else if state.options.hotkey_enabled {
        format!("{FG_EMERALD}{BOLD}HOTKEY: ON [{hk_name}]{RESET}")
    } else {
        format!("{FG_MUTED}HOTKEY: OFF [{hk_name}]{RESET}")
    };
    let chests_pill = if state.options.scan_chests {
        format!("{FG_EMERALD}SCAN CHESTS: ON{RESET}")
    } else {
        format!("{FG_MUTED}SCAN CHESTS: OFF{RESET}")
    };
    let loot_pill = if !state.options.scan_chests {
        format!("{FG_MUTED}CHEST LOOT: OFF{RESET}")
    } else if state.options.show_chest_loot {
        format!("{FG_GOLD}{BOLD}CHEST LOOT: ON{RESET}")
    } else {
        format!("{FG_PRIMARY}CHEST LOOT: OFF{RESET}")
    };
    let structs_pill = if state.options.important_structures_only {
        format!("{FG_EMERALD}STRUCTS: IMPORTANT{RESET}")
    } else {
        format!("{FG_PRIMARY}STRUCTS: ALL{RESET}")
    };
    let range_pill = if state.render_only {
        "RANGE: RENDER"
    } else {
        "RANGE: ALL"
    };
    let radar_pill = if state.show_radar {
        "RADAR: ON"
    } else {
        "RADAR: OFF"
    };
    let trig_suffix = match state.last_trigger_label {
        Some(lbl) => format!("  {FG_MUTED}|{RESET}  {FG_EMERALD}VIA [{lbl}]{RESET}"),
        None => String::new(),
    };
    let _ = writeln!(
        out,
        "{hk_pill}  {FG_MUTED}|{RESET}  {chests_pill}  {FG_MUTED}|{RESET}  {loot_pill}  {FG_MUTED}|{RESET}  {structs_pill}  {FG_MUTED}|{RESET}  {FG_CYAN}VIEW: {}{RESET}  {FG_MUTED}|{RESET}  {FG_PRIMARY}{range_pill}{RESET}  {FG_MUTED}|{RESET}  {FG_PRIMARY}{radar_pill}{RESET}{trig_suffix}",
        state.view_mode.label(),
    );

    if let Some(err) = state.error_msg {
        let _ = writeln!(out, "{FG_GOLD}{BOLD}[!] {err}{RESET}");
    }
    if let Some(toast) = state.toast_msg {
        let _ = writeln!(out, "{FG_EMERALD}[i] {toast}{RESET}");
    }

    let _ = writeln!(out, "{FG_MUTED}{rule}{RESET}");

    // 2. Barter Quota
    let default_q = BarterQuota::default();
    let quota = state.snapshot.map_or(&default_q, |s| &s.barter_quota);
    render_quota_section(&mut out, quota);
    let _ = writeln!(out, "{FG_MUTED}{rule}{RESET}");

    let eff_chest_filter = if state.options.show_chest_loot {
        state.chest_filter
    } else {
        ChestFilter::All
    };
    let (vis_sp, all_st, mut vis_ch) = match state.snapshot {
        Some(s) => filter_snapshot(s, state.render_only, eff_chest_filter),
        None => (Vec::new(), Vec::new(), Vec::new()),
    };
    let vis_st = filter_structures(&all_st, state.options.important_structures_only);
    if !state.options.scan_chests {
        vis_ch.clear();
    }

    // Optional 2D ASCII Radar
    if state.show_radar {
        render_ascii_radar(&mut out, state.snapshot, &vis_sp, &vis_st, &vis_ch);
        let _ = writeln!(out, "{FG_MUTED}{rule}{RESET}");
    }

    let cap = if state.cap_rows {
        DEFAULT_ROW_CAP
    } else {
        usize::MAX
    };

    // 3. Mob Spawners Panel
    if matches!(state.view_mode, ViewMode::All | ViewMode::Spawners) {
        let shown = vis_sp.len().min(cap);
        let _ = writeln!(
            out,
            "{BOLD}{FG_ORANGE}=== MOB SPAWNERS ({}{}) ==={RESET}",
            vis_sp.len(),
            if shown < vis_sp.len() {
                format!(", showing top {shown}")
            } else {
                String::new()
            }
        );
        if vis_sp.is_empty() {
            let _ = writeln!(out, "  {FG_MUTED}No Blaze or Silverfish spawners in range.{RESET}");
        } else {
            let _ = writeln!(
                out,
                "  {DIM}{FG_MUTED}{:<12} {:<20} {:>7} {:>8} {:>4} {:>8} {:>8} {:>8}{RESET}",
                "MOB", "COORDS (X, Y, Z)", "DIST", "VERT", "DIR", "YAW", "PITCH", "TIMER"
            );
            for sp in vis_sp.iter().take(cap) {
                let col = if sp.mob_type == "Blaze" {
                    FG_ORANGE
                } else {
                    FG_CYAN
                };
                let coords = format!("({}, {}, {})", sp.x, sp.y, sp.z);
                let _ = writeln!(
                    out,
                    "  {BOLD}{col}{:<12}{RESET} {FG_PRIMARY}{:<20}{RESET} {FG_MUTED}{:>7} {:>8} {:>4}{RESET} {BOLD}{FG_CYAN}{:>8}{RESET} {FG_MUTED}{:>8}{RESET} {FG_GOLD}{:>8}{RESET}",
                    truncate_str(&sp.mob_type, 12),
                    coords,
                    sp.dist_str,
                    sp.vert_str,
                    sp.dir_str,
                    sp.yaw_str,
                    sp.pitch_str,
                    sp.timer_str,
                );
            }
        }
        let _ = writeln!(out);
    }

    // 4. Structures Panel
    if matches!(state.view_mode, ViewMode::All | ViewMode::Structures) {
        let shown = vis_st.len().min(cap);
        let count_str = if state.options.important_structures_only && vis_st.len() < all_st.len() {
            format!("{} / {}", vis_st.len(), all_st.len())
        } else {
            format!("{}", vis_st.len())
        };
        let _ = writeln!(
            out,
            "{BOLD}{FG_CYAN}=== STRUCTURES ({count_str}{}) ==={RESET}",
            if shown < vis_st.len() {
                format!(", showing top {shown}")
            } else {
                String::new()
            }
        );
        if vis_st.is_empty() {
            let _ = writeln!(out, "  {FG_MUTED}No structures detected in range.{RESET}");
        } else {
            let _ = writeln!(
                out,
                "  {DIM}{FG_MUTED}{:<24} {:<20} {:<10} {:>7} {:>8} {:>4} {:>8} {:>8}{RESET}",
                "STRUCTURE", "COORDS (X, Y, Z)", "SPAN", "DIST", "VERT", "DIR", "YAW", "PITCH"
            );
            for st in vis_st.iter().take(cap) {
                let col = structure_ansi(&st.structure_type);
                let coords = format!("({}, {}, {})", st.center_x, st.center_y, st.center_z);
                let _ = writeln!(
                    out,
                    "  {BOLD}{col}{:<24}{RESET} {FG_PRIMARY}{:<20}{RESET} {FG_MUTED}{:<10} {:>7} {:>8} {:>4}{RESET} {BOLD}{FG_CYAN}{:>8}{RESET} {FG_MUTED}{:>8}{RESET}",
                    truncate_str(&st.structure_type, 24),
                    coords,
                    truncate_str(&st.span_str, 10),
                    st.dist_str,
                    st.vert_str,
                    st.dir_str,
                    st.yaw_str,
                    st.pitch_str,
                );
            }
        }
        let _ = writeln!(out);
    }

    // 5. Chests & Loot Panel
    if matches!(state.view_mode, ViewMode::All | ViewMode::Chests) {
        if !state.options.scan_chests {
            let _ = writeln!(out, "{BOLD}{FG_MUTED}=== CHESTS & LOOT (OFF) ==={RESET}");
            let _ = writeln!(
                out,
                "  {FG_MUTED}Chest scanning disabled (press [C] to enable).{RESET}"
            );
        } else {
            let shown = vis_ch.len().min(cap);
            let _ = writeln!(
                out,
                "{BOLD}{FG_GOLD}=== CHESTS & LOOT ({}{}) ==={RESET}",
                vis_ch.len(),
                if shown < vis_ch.len() {
                    format!(", showing top {shown}")
                } else {
                    String::new()
                }
            );
            if vis_ch.is_empty() {
                let _ = writeln!(out, "  {FG_MUTED}No matching chests in active range.{RESET}");
            } else {
                let label_w = width.saturating_sub(74).clamp(18, 48);
                let _ = writeln!(
                    out,
                    "  {DIM}{FG_MUTED}{:<label_w$} {:<20} {:<20} {:>7} {:>8} {:>4} {:>8}{RESET}",
                    "CONTAINER / LOOT", "COORDS (X, Y, Z)", "CHUNK", "DIST", "VERT", "DIR", "YAW"
                );
                for ch in vis_ch.iter().take(cap) {
                    let disp = ch.display_label(state.options.show_chest_loot);
                    let col = chest_ansi(disp, ch.has_target_item);
                    let coords = format!("({}, {}, {})", fmt_coord(ch.x), ch.y, fmt_coord(ch.z));
                    let _ = writeln!(
                        out,
                        "  {col}{:<label_w$}{RESET} {FG_PRIMARY}{:<20}{RESET} {FG_VIOLET}{:<20}{RESET} {FG_MUTED}{:>7} {:>8} {:>4}{RESET} {BOLD}{FG_CYAN}{:>8}{RESET}",
                        truncate_str(disp, label_w),
                        coords,
                        ch.chunk_str,
                        ch.dist_str,
                        ch.vert_str,
                        ch.dir_str,
                        ch.yaw_str,
                    );
                }
            }
        }
        let _ = writeln!(out);
    }

    // 6. Footer Hotkey Bar
    let _ = writeln!(out, "{FG_MUTED}{rule}{RESET}");
    let _ = write!(
        out,
        "{BOLD}{FG_PRIMARY}[Enter/S]{RESET}{FG_MUTED} Scan  \
         {BOLD}{FG_PRIMARY}[H]{RESET}{FG_MUTED} Hotkey  \
         {BOLD}{FG_PRIMARY}[B]{RESET}{FG_MUTED} Bind  \
         {BOLD}{FG_PRIMARY}[C]{RESET}{FG_MUTED} Chests  \
         {BOLD}{FG_PRIMARY}[L]{RESET}{FG_MUTED} Loot  \
         {BOLD}{FG_PRIMARY}[I]{RESET}{FG_MUTED} Important  \
         {BOLD}{FG_PRIMARY}[K]{RESET}{FG_MUTED} Clear  \
         {BOLD}{FG_PRIMARY}[1-4]{RESET}{FG_MUTED} View  \
         {BOLD}{FG_PRIMARY}[R]{RESET}{FG_MUTED} Range  \
         {BOLD}{FG_PRIMARY}[F]{RESET}{FG_MUTED} Filter  \
         {BOLD}{FG_PRIMARY}[M]{RESET}{FG_MUTED} Radar  \
         {BOLD}{FG_CYAN}[G]{RESET}{FG_MUTED} GUI  \
         {BOLD}{FG_CRIMSON}[Q]{RESET}{FG_MUTED} Quit{RESET}"
    );
    out
}

pub fn run_cli(
    explicit_pid: Option<u32>,
    override_xz: Option<(i32, i32)>,
    initial_render_only: bool,
    initial_chest_filter: ChestFilter,
    initial_view: ViewMode,
    initial_options: ScannerOptions,
) -> CliExit {
    let guard = console::ConsoleGuard::enter(true, Some("MCSR Heap Radar — 1.16.1 (CLI)"));

    if !guard.is_tty {
        // Non-interactive terminal fallback: run a single live scan and print summary
        let mut cache = JvmKlassCache::default();
        return match perform_live_scan(explicit_pid, &mut cache, override_xz, initial_options) {
            Ok(snap) => {
                crate::ui::print_headless_summary(
                    &snap,
                    initial_render_only,
                    initial_chest_filter,
                    initial_options.show_chest_loot,
                );
                CliExit::Quit(0)
            }
            Err(err) => {
                eprintln!("Scan failed: {err}");
                CliExit::Quit(1)
            }
        };
    }

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (msg_tx, msg_rx) = mpsc::channel();
    let scanning = Arc::new(AtomicBool::new(false));
    let stop_hotkey = Arc::new(AtomicBool::new(false));
    let hotkey_shared = Arc::new(Mutex::new(SharedHotkeyState::new(initial_options)));

    spawn_cli_scanner_worker(
        explicit_pid,
        override_xz,
        cmd_rx,
        msg_tx.clone(),
        Arc::clone(&scanning),
    );

    let hk_shared_cb = Arc::clone(&hotkey_shared);
    let cmd_tx_cb = cmd_tx.clone();
    let msg_tx_cb = msg_tx;
    let scanning_cb = Arc::clone(&scanning);
    spawn_global_hotkey_listener(
        Arc::clone(&hotkey_shared),
        Arc::clone(&stop_hotkey),
        move |action| match action {
            HotkeyAction::TriggerScan(vk) => {
                if !scanning_cb.load(Ordering::Relaxed) {
                    let opts = hk_shared_cb
                        .lock()
                        .map(|st| st.options)
                        .unwrap_or_default();
                    let _ = cmd_tx_cb.send(WorkerCmd::ScanNow {
                        trigger_hotkey: Some(vk_display_name(vk)),
                        options: opts,
                    });
                }
            }
            HotkeyAction::Bound(vk) => {
                let _ = msg_tx_cb.send(WorkerMsg::HotkeyBound(vk));
            }
            HotkeyAction::BindCancelled => {
                let _ = msg_tx_cb.send(WorkerMsg::HotkeyBindCancelled);
            }
            HotkeyAction::None => {}
        },
    );

    let _ = cmd_tx.send(WorkerCmd::ScanNow {
        trigger_hotkey: None,
        options: initial_options,
    });

    let mut snapshot: Option<ScanSnapshot> = None;
    let mut error_msg: Option<String> = None;
    let mut toast: Option<(String, Instant)> = None;
    let mut last_trigger_label: Option<String> = None;
    let mut render_only = initial_render_only;
    let mut chest_filter = initial_chest_filter;
    let mut view_mode = initial_view;
    let mut cap_rows = true;
    let mut show_radar = false;

    let mut scan_started_at = Instant::now();
    let mut was_scanning = false;
    let mut last_draw = Instant::now() - Duration::from_secs(10);
    let mut last_size = guard.size();
    let mut dirty = true;

    let exit = loop {
        while let Ok(msg) = msg_rx.try_recv() {
            match msg {
                WorkerMsg::Snapshot {
                    snap,
                    trigger_hotkey,
                } => {
                    last_trigger_label = trigger_hotkey;
                    snapshot = Some(*snap);
                    error_msg = None;
                    dirty = true;
                }
                WorkerMsg::Error(err) => {
                    error_msg = Some(err);
                    dirty = true;
                }
                WorkerMsg::CacheCleared => {
                    snapshot = None;
                    toast = Some(("World knowledge cache cleared.".to_string(), Instant::now()));
                    dirty = true;
                }
                WorkerMsg::HotkeyBound(vk) => {
                    toast = Some((
                        format!("Global hotkey bound to [{}].", vk_display_name(vk)),
                        Instant::now(),
                    ));
                    dirty = true;
                }
                WorkerMsg::HotkeyBindCancelled => {
                    toast = Some(("Hotkey rebind cancelled.".to_string(), Instant::now()));
                    dirty = true;
                }
            }
        }

        let is_scanning = scanning.load(Ordering::Relaxed);
        if is_scanning && !was_scanning {
            scan_started_at = Instant::now();
            dirty = true;
        } else if !is_scanning && was_scanning {
            dirty = true;
        }
        was_scanning = is_scanning;

        if let Some((_, at)) = &toast {
            if at.elapsed() >= Duration::from_secs(2) {
                toast = None;
                dirty = true;
            }
        }

        let cur_size = guard.size();
        if cur_size != last_size {
            last_size = cur_size;
            dirty = true;
        }

        let mut opts = hotkey_shared
            .lock()
            .map(|st| st.options)
            .unwrap_or_default();

        if let Some(ev) = guard.poll_key() {
            // While capturing a new global hotkey, drain console keys without triggering CLI shortcuts.
            if !opts.is_binding_hotkey {
                match ev {
                    KeyEvent::Esc
                    | KeyEvent::CtrlC
                    | KeyEvent::Char('q')
                    | KeyEvent::Char('Q') => {
                        break CliExit::Quit(0);
                    }
                    KeyEvent::Char('g') | KeyEvent::Char('G') => {
                        save_launch_mode(LaunchMode::Gui);
                        break CliExit::SwitchToGui;
                    }
                    KeyEvent::Enter | KeyEvent::Char('s') | KeyEvent::Char('S') => {
                        if !is_scanning {
                            let _ = cmd_tx.send(WorkerCmd::ScanNow {
                                trigger_hotkey: None,
                                options: opts,
                            });
                            dirty = true;
                        }
                    }
                    KeyEvent::Char('h') | KeyEvent::Char('H') => {
                        if let Ok(mut st) = hotkey_shared.lock() {
                            st.options.hotkey_enabled = !st.options.hotkey_enabled;
                            opts = st.options;
                        }
                        dirty = true;
                    }
                    KeyEvent::Char('b') | KeyEvent::Char('B') => {
                        if let Ok(mut st) = hotkey_shared.lock() {
                            st.begin_rebind();
                            opts = st.options;
                        }
                        dirty = true;
                    }
                    KeyEvent::Char('c') | KeyEvent::Char('C') => {
                        if let Ok(mut st) = hotkey_shared.lock() {
                            st.options.scan_chests = !st.options.scan_chests;
                            opts = st.options;
                        }
                        if opts.scan_chests && !is_scanning {
                            let _ = cmd_tx.send(WorkerCmd::ScanNow {
                                trigger_hotkey: None,
                                options: opts,
                            });
                        }
                        dirty = true;
                    }
                    KeyEvent::Char('l') | KeyEvent::Char('L') => {
                        if let Ok(mut st) = hotkey_shared.lock() {
                            st.options.show_chest_loot = !st.options.show_chest_loot;
                            opts = st.options;
                        }
                        if opts.scan_chests && !is_scanning {
                            let _ = cmd_tx.send(WorkerCmd::ScanNow {
                                trigger_hotkey: None,
                                options: opts,
                            });
                        }
                        dirty = true;
                    }
                    KeyEvent::Char('i') | KeyEvent::Char('I') => {
                        if let Ok(mut st) = hotkey_shared.lock() {
                            st.options.important_structures_only =
                                !st.options.important_structures_only;
                            opts = st.options;
                        }
                        dirty = true;
                    }
                    KeyEvent::Char('k') | KeyEvent::Char('K') => {
                        let _ = cmd_tx.send(WorkerCmd::ClearCache);
                        dirty = true;
                    }
                    KeyEvent::Char('1') => {
                        view_mode = ViewMode::All;
                        dirty = true;
                    }
                    KeyEvent::Char('2') => {
                        view_mode = ViewMode::Spawners;
                        dirty = true;
                    }
                    KeyEvent::Char('3') => {
                        view_mode = ViewMode::Structures;
                        dirty = true;
                    }
                    KeyEvent::Char('4') => {
                        view_mode = ViewMode::Chests;
                        dirty = true;
                    }
                    KeyEvent::Char('r') | KeyEvent::Char('R') => {
                        render_only = !render_only;
                        dirty = true;
                    }
                    KeyEvent::Char('f') | KeyEvent::Char('F') => {
                        chest_filter = chest_filter.next();
                        dirty = true;
                    }
                    KeyEvent::Char('a') | KeyEvent::Char('A') => {
                        cap_rows = !cap_rows;
                        dirty = true;
                    }
                    KeyEvent::Char('m') | KeyEvent::Char('M') => {
                        show_radar = !show_radar;
                        dirty = true;
                    }
                    _ => {}
                }
            }
        }

        if dirty || (is_scanning && last_draw.elapsed() >= Duration::from_millis(150)) {
            let state = CliViewState {
                snapshot: snapshot.as_ref(),
                error_msg: error_msg.as_deref(),
                toast_msg: toast.as_ref().map(|(s, _)| s.as_str()),
                is_scanning,
                scan_elapsed_secs: scan_started_at.elapsed().as_secs_f64(),
                options: opts,
                last_trigger_label: last_trigger_label.as_deref(),
                render_only,
                view_mode,
                chest_filter,
                cap_rows,
                show_radar,
                term_width: cur_size.0,
            };
            let frame = render_cli_frame(&state);
            print!("\x1b[H\x1b[2J{frame}");
            let _ = io::stdout().flush();
            dirty = false;
            last_draw = Instant::now();
        }

        thread::sleep(Duration::from_millis(30));
    };

    stop_hotkey.store(true, Ordering::Relaxed);
    let _ = cmd_tx.send(WorkerCmd::Shutdown);
    exit
}
