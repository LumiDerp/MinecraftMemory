//! Native second-monitor dark-slate GUI (eframe / egui) with background scanner thread,
//! rising-edge Windows global hotkey listener, persistent dimension cache, 2D mini-radar,
//! container-only / loot chest toggle, and headless summary output.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, FontId, Layout, Pos2, Rect, Rounding, Sense, Stroke, Vec2,
};

use crate::memory::{
    collect_private_heap_spans, detect_game_dir, diff_new_heap_spans, instance_label_for,
    open_minecraft_process, read_active_chunks_from_spans, read_process_bytes_by_addr,
    read_render_distance_from_dir,
};
use crate::scanner::{
    filter_snapshot, filter_structures, run_world_scan, BarterQuota, ChestFilter, ChestResult,
    Dimension, JvmKlassCache, ScanSnapshot, ScannerOptions, SpawnerResult, StructureResult,
    WorldKnowledgeCache,
};

const BG_DARK: Color32 = Color32::from_rgb(0x0F, 0x11, 0x17);
const CARD_BG: Color32 = Color32::from_rgb(0x18, 0x1B, 0x24);
const CARD_BORDER: Color32 = Color32::from_rgb(0x26, 0x2B, 0x38);
const INNER_BG: Color32 = Color32::from_rgb(0x12, 0x15, 0x1E);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(0xE6, 0xEC, 0xF5);
const TEXT_MUTED: Color32 = Color32::from_rgb(0x8E, 0x99, 0xB0);
const EMERALD: Color32 = Color32::from_rgb(0x10, 0xB9, 0x81);
const CRIMSON: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);
const VIOLET: Color32 = Color32::from_rgb(0xA8, 0x55, 0xF7);
const GOLD: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
const CYAN: Color32 = Color32::from_rgb(0x38, 0xBD, 0xF8);
const ORANGE: Color32 = Color32::from_rgb(0xFB, 0x92, 0x3C);

pub const VK_ESCAPE_CODE: u32 = 0x1B;

/// Human-readable display name for any Windows Virtual-Key code.
pub fn vk_display_name(vk: u32) -> String {
    match vk {
        0x04 => "Middle Mouse".to_string(),
        0x05 => "Mouse 4".to_string(),
        0x06 => "Mouse 5".to_string(),
        0x08 => "Backspace".to_string(),
        0x09 => "Tab".to_string(),
        0x0D => "Enter".to_string(),
        0x10 | 0xA0 | 0xA1 => "Shift".to_string(),
        0x11 | 0xA2 | 0xA3 => "Ctrl".to_string(),
        0x12 | 0xA4 | 0xA5 => "Alt".to_string(),
        0x13 => "Pause".to_string(),
        0x14 => "CapsLock".to_string(),
        0x1B => "Esc".to_string(),
        0x20 => "Space".to_string(),
        0x21 => "PgUp".to_string(),
        0x22 => "PgDn".to_string(),
        0x23 => "End".to_string(),
        0x24 => "Home".to_string(),
        0x25 => "Left".to_string(),
        0x26 => "Up".to_string(),
        0x27 => "Right".to_string(),
        0x28 => "Down".to_string(),
        0x2D => "Insert".to_string(),
        0x2E => "Delete".to_string(),
        0x30..=0x39 => format!("{}", (vk as u8) as char),
        0x41..=0x5A => format!("{}", (vk as u8) as char),
        0x60..=0x69 => format!("Num {}", vk - 0x60),
        0x6A => "Num *".to_string(),
        0x6B => "Num +".to_string(),
        0x6D => "Num -".to_string(),
        0x6E => "Num .".to_string(),
        0x6F => "Num /".to_string(),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x90 => "NumLock".to_string(),
        0x91 => "ScrollLock".to_string(),
        0xBA => ";".to_string(),
        0xBB => "=".to_string(),
        0xBC => ",".to_string(),
        0xBD => "-".to_string(),
        0xBE => ".".to_string(),
        0xBF => "/".to_string(),
        0xC0 => "`".to_string(),
        0xDB => "[".to_string(),
        0xDC => "\\".to_string(),
        0xDD => "]".to_string(),
        0xDE => "'".to_string(),
        _ => format!("VK_{vk:02X}"),
    }
}

/// Bindable Windows Virtual-Key codes in `0x04..=0xFE` (explicitly excludes `VK_LBUTTON` 0x01,
/// `VK_RBUTTON` 0x02, `VK_CANCEL` 0x03, `VK_ESCAPE` 0x1B, and raw Shift/Ctrl/Alt duplicates).
pub fn is_bindable_vk(vk: u32) -> bool {
    (0x04..=0xFE).contains(&vk)
        && !matches!(
            vk,
            0x07 | 0x0A | 0x0B | 0x0E..=0x12 | 0x15..=0x1F | 0xA0..=0xA5
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    None,
    TriggerScan(u32),
    Bound(u32),
    BindCancelled,
}

/// Pure, OS-free rising-edge & rebind state machine shared by GUI, CLI, and unit tests.
#[derive(Debug, Clone)]
pub struct HotkeyStateMachine {
    was_pressed: bool,
    was_binding: bool,
    bind_baseline: [bool; 256],
}

impl Default for HotkeyStateMachine {
    fn default() -> Self {
        Self {
            was_pressed: false,
            was_binding: false,
            bind_baseline: [false; 256],
        }
    }
}

impl HotkeyStateMachine {
    /// Snapshot currently held keys when entering bind mode so pre-held keys (and mouse clicks) are ignored.
    pub fn begin_bind(&mut self, baseline: &[bool; 256]) {
        self.bind_baseline = *baseline;
        self.was_binding = true;
    }

    /// Process a focused `egui::Event::Key` while `options.is_binding_hotkey` is active.
    pub fn apply_focused_bind(&mut self, options: &mut ScannerOptions, vk: u32) -> HotkeyAction {
        if !options.is_binding_hotkey {
            return HotkeyAction::None;
        }
        if vk == VK_ESCAPE_CODE {
            options.is_binding_hotkey = false;
            self.was_binding = false;
            return HotkeyAction::BindCancelled;
        }
        if is_bindable_vk(vk) {
            options.hotkey_vk = vk;
            options.is_binding_hotkey = false;
            self.was_binding = false;
            // Suppress immediate scan firing while the newly bound key is still held.
            self.was_pressed = true;
            return HotkeyAction::Bound(vk);
        }
        HotkeyAction::None
    }

    /// Advance the state machine one tick using a snapshot of key states (`0x04..=0xFE`).
    pub fn step(&mut self, options: &mut ScannerOptions, key_states: &[bool; 256]) -> HotkeyAction {
        if options.is_binding_hotkey {
            if !self.was_binding {
                self.bind_baseline = *key_states;
                self.was_binding = true;
                return HotkeyAction::None;
            }
            // Check Escape first to cancel cleanly without modifying hotkey_vk.
            let esc_down = key_states[VK_ESCAPE_CODE as usize];
            if esc_down && !self.bind_baseline[VK_ESCAPE_CODE as usize] {
                options.is_binding_hotkey = false;
                self.was_binding = false;
                self.was_pressed = key_states
                    .get(options.hotkey_vk as usize)
                    .copied()
                    .unwrap_or(false);
                return HotkeyAction::BindCancelled;
            }
            if !esc_down {
                self.bind_baseline[VK_ESCAPE_CODE as usize] = false;
            }

            for vk in 0x04usize..=0xFEusize {
                let down = key_states[vk];
                let rising = down && !self.bind_baseline[vk];
                if !down {
                    self.bind_baseline[vk] = false;
                }
                if rising && is_bindable_vk(vk as u32) {
                    options.hotkey_vk = vk as u32;
                    options.is_binding_hotkey = false;
                    self.was_binding = false;
                    // Mark newly bound key as held so it never triggers a scan on bind press.
                    self.was_pressed = true;
                    return HotkeyAction::Bound(vk as u32);
                }
            }
            return HotkeyAction::None;
        }

        self.was_binding = false;
        let cur_down = key_states
            .get(options.hotkey_vk as usize)
            .copied()
            .unwrap_or(false);
        let rising = cur_down && !self.was_pressed;
        self.was_pressed = cur_down;
        if options.hotkey_enabled && rising {
            HotkeyAction::TriggerScan(options.hotkey_vk)
        } else {
            HotkeyAction::None
        }
    }
}

pub struct SharedHotkeyState {
    pub options: ScannerOptions,
    pub sm: HotkeyStateMachine,
}

impl SharedHotkeyState {
    pub fn new(options: ScannerOptions) -> Self {
        Self {
            options,
            sm: HotkeyStateMachine::default(),
        }
    }

    pub fn begin_rebind(&mut self) {
        let baseline = poll_all_vk_states();
        self.options.is_binding_hotkey = true;
        self.sm.begin_bind(&baseline);
    }

    pub fn cancel_rebind(&mut self) {
        self.options.is_binding_hotkey = false;
    }
}

#[cfg(windows)]
pub fn poll_all_vk_states() -> [bool; 256] {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    let mut states = [false; 256];
    for vk in 0x04usize..=0xFEusize {
        let down = unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
        states[vk] = down;
    }
    states
}

#[cfg(not(windows))]
pub fn poll_all_vk_states() -> [bool; 256] {
    [false; 256]
}

/// Shared 25ms background global hotkey listener used identically by both GUI and CLI modes.
pub fn spawn_global_hotkey_listener<F>(
    shared: Arc<Mutex<SharedHotkeyState>>,
    stop_flag: Arc<AtomicBool>,
    on_action: F,
) where
    F: Fn(HotkeyAction) + Send + 'static,
{
    #[cfg(windows)]
    thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(25));
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            let states = poll_all_vk_states();
            let action = {
                let Ok(mut st) = shared.lock() else {
                    continue;
                };
                let SharedHotkeyState {
                    ref mut options,
                    ref mut sm,
                } = *st;
                sm.step(options, &states)
            };
            if action != HotkeyAction::None {
                on_action(action);
            }
        }
    });
    #[cfg(not(windows))]
    {
        let _ = (shared, stop_flag, on_action);
    }
}

fn egui_key_to_vk(key: egui::Key) -> Option<u32> {
    use egui::Key;
    Some(match key {
        Key::Escape => VK_ESCAPE_CODE,
        Key::Tab => 0x09,
        Key::Backspace => 0x08,
        Key::Enter => 0x0D,
        Key::Space => 0x20,
        Key::Insert => 0x2D,
        Key::Delete => 0x2E,
        Key::Home => 0x24,
        Key::End => 0x23,
        Key::PageUp => 0x21,
        Key::PageDown => 0x22,
        Key::ArrowLeft => 0x25,
        Key::ArrowUp => 0x26,
        Key::ArrowRight => 0x27,
        Key::ArrowDown => 0x28,
        Key::Num0 => 0x30,
        Key::Num1 => 0x31,
        Key::Num2 => 0x32,
        Key::Num3 => 0x33,
        Key::Num4 => 0x34,
        Key::Num5 => 0x35,
        Key::Num6 => 0x36,
        Key::Num7 => 0x37,
        Key::Num8 => 0x38,
        Key::Num9 => 0x39,
        Key::A => 0x41,
        Key::B => 0x42,
        Key::C => 0x43,
        Key::D => 0x44,
        Key::E => 0x45,
        Key::F => 0x46,
        Key::G => 0x47,
        Key::H => 0x48,
        Key::I => 0x49,
        Key::J => 0x4A,
        Key::K => 0x4B,
        Key::L => 0x4C,
        Key::M => 0x4D,
        Key::N => 0x4E,
        Key::O => 0x4F,
        Key::P => 0x50,
        Key::Q => 0x51,
        Key::R => 0x52,
        Key::S => 0x53,
        Key::T => 0x54,
        Key::U => 0x55,
        Key::V => 0x56,
        Key::W => 0x57,
        Key::X => 0x58,
        Key::Y => 0x59,
        Key::Z => 0x5A,
        Key::F1 => 0x70,
        Key::F2 => 0x71,
        Key::F3 => 0x72,
        Key::F4 => 0x73,
        Key::F5 => 0x74,
        Key::F6 => 0x75,
        Key::F7 => 0x76,
        Key::F8 => 0x77,
        Key::F9 => 0x78,
        Key::F10 => 0x79,
        Key::F11 => 0x7A,
        Key::F12 => 0x7B,
        Key::F13 => 0x7C,
        Key::F14 => 0x7D,
        Key::F15 => 0x7E,
        Key::F16 => 0x7F,
        Key::F17 => 0x80,
        Key::F18 => 0x81,
        Key::F19 => 0x82,
        Key::F20 => 0x83,
        Key::F21 => 0x84,
        Key::F22 => 0x85,
        Key::F23 => 0x86,
        Key::F24 => 0x87,
        Key::Semicolon => 0xBA,
        Key::Equals | Key::Plus => 0xBB,
        Key::Comma => 0xBC,
        Key::Minus => 0xBD,
        Key::Period => 0xBE,
        Key::Slash => 0xBF,
        Key::Backtick => 0xC0,
        Key::OpenBracket => 0xDB,
        Key::Backslash => 0xDC,
        Key::CloseBracket => 0xDD,
        Key::Quote => 0xDE,
        _ => return None,
    })
}

pub fn fmt_coord(val: f64) -> String {
    if (val - val.round()).abs() < 1e-6 {
        format!("{}", val.round() as i64)
    } else {
        format!("{val:.1}")
    }
}

pub fn perform_live_scan(
    explicit_pid: Option<u32>,
    cache: &mut JvmKlassCache,
    override_xz: Option<(i32, i32)>,
    options: ScannerOptions,
) -> Result<ScanSnapshot, String> {
    let (handle, info) = open_minecraft_process(explicit_pid)?;
    if cache.pid != Some(info.pid) {
        cache.reset_for_pid(info.pid);
    }
    let game_dir_res = detect_game_dir(&info);
    cache.game_dir = Some(game_dir_res.dir.clone());
    let (rd_chunks, max_render_blocks) = read_render_distance_from_dir(&game_dir_res.dir);

    let spans = collect_private_heap_spans(handle.raw);
    let (active_chunks, trimmed_bytes) = read_active_chunks_from_spans(handle.raw, &spans);
    let override_player = override_xz.map(|(x, z)| (x as f64, 64.0, z as f64));
    let raw_handle_addr = handle.raw as usize;

    let mut snap = run_world_scan(
        &active_chunks,
        &|addr, size| read_process_bytes_by_addr(raw_handle_addr, addr, size),
        &spans,
        info.pid,
        rd_chunks,
        max_render_blocks,
        cache,
        trimmed_bytes,
        override_player,
        options,
    );

    // Lightweight G1GC Tail Check: re-query VirtualQueryEx for newly committed Eden regions only
    let post_spans = collect_private_heap_spans(handle.raw);
    let new_spans = diff_new_heap_spans(&spans, &post_spans);
    if !new_spans.is_empty() {
        let (tail_chunks, tail_trimmed) = read_active_chunks_from_spans(handle.raw, &new_spans);
        if !tail_chunks.is_empty() {
            let tail_player = snap
                .player
                .as_ref()
                .map(|p| (p.x, p.y, p.z))
                .or(override_player);
            let tail_snap = run_world_scan(
                &tail_chunks,
                &|addr, size| read_process_bytes_by_addr(raw_handle_addr, addr, size),
                &post_spans,
                info.pid,
                rd_chunks,
                max_render_blocks,
                cache,
                tail_trimmed,
                tail_player,
                options,
            );
            for sp in tail_snap.spawners {
                if !snap.spawners.iter().any(|e| {
                    e.mob_type == sp.mob_type
                        && (e.x - sp.x).abs() <= 4
                        && (e.y - sp.y).abs() <= 4
                        && (e.z - sp.z).abs() <= 4
                }) {
                    snap.spawners.push(sp);
                }
            }
            for st in tail_snap.structures {
                if !snap.structures.iter().any(|e| {
                    e.structure_type == st.structure_type
                        && (e.center_x - st.center_x).abs() <= 24
                        && (e.center_z - st.center_z).abs() <= 24
                }) {
                    snap.structures.push(st);
                }
            }
            if options.scan_chests {
                for ch in tail_snap.chests {
                    if !snap.chests.iter().any(|e| {
                        (e.x.round() as i32 - ch.x.round() as i32).abs() <= 1
                            && e.y == ch.y
                            && (e.z.round() as i32 - ch.z.round() as i32).abs() <= 1
                    }) {
                        snap.chests.push(ch);
                    }
                }
            }
            snap.elapsed_sec += tail_snap.elapsed_sec;
        }
    }

    let label = instance_label_for(&game_dir_res.dir);
    snap.instance_name = if label.is_empty() { None } else { Some(label) };
    Ok(snap)
}

/// Clean headless summary printer for `--self-test` and `--once` (zero GUI initialization).
pub fn print_headless_summary(
    snap: &ScanSnapshot,
    render_only: bool,
    chest_filter: ChestFilter,
    show_chest_loot: bool,
) {
    let eff_chest_filter = if show_chest_loot {
        chest_filter
    } else {
        ChestFilter::All
    };
    let (vis_sp, vis_st, vis_ch) = filter_snapshot(snap, render_only, eff_chest_filter);
    let p_str = match &snap.player {
        Some(p) => format!("({:.1}, {:.1}, {:.1})", p.x, p.y, p.z),
        None => "Detecting...".to_string(),
    };
    let inst_str = match &snap.instance_name {
        Some(inst) => format!("PID {} | {inst}", snap.pid),
        None => format!("PID {}", snap.pid),
    };
    let ms = (snap.elapsed_sec * 1000.0).round() as u64;
    let q = &snap.barter_quota;

    println!(
        "MCSR Heap Radar — 1.16.1 ({inst_str}) | {} | Player: {p_str} | Render: {} chunks ({}m) | Scan: {ms}ms | Chest Loot: {}",
        snap.dimension.label(),
        snap.render_distance,
        snap.max_render_blocks,
        if show_chest_loot { "ON" } else { "OFF" }
    );
    println!(
        "Barter Quota: Pearls {}/20 | Obby {}/20 | FireRes {}/2 | Explosives {}/6 ({} beds + {} anchors) | Bonus {}/1 | Met: {}",
        q.ender_pearls,
        q.obsidian,
        q.fire_res_potions,
        q.total_explosives,
        q.beds_craftable,
        q.anchors_craftable,
        q.bonus_obby_or_crying,
        q.all_met
    );

    println!("\n=== MOB SPAWNERS ({}) ===", vis_sp.len());
    for (i, sp) in vis_sp.iter().enumerate() {
        println!(
            "  {}. {:<10} ({}, {}, {})  {}  {}  {}  Yaw {}  Pitch {}  Timer {}",
            i + 1,
            sp.mob_type,
            sp.x,
            sp.y,
            sp.z,
            sp.dist_str,
            sp.vert_str,
            sp.dir_str,
            sp.yaw_str,
            sp.pitch_str,
            sp.timer_str
        );
    }

    println!("\n=== STRUCTURES ({}) ===", vis_st.len());
    for (i, st) in vis_st.iter().enumerate() {
        println!(
            "  {}. {:<24} ({}, {}, {})  {}  {}  {}  {}  Yaw {}  Pitch {}",
            i + 1,
            st.structure_type,
            st.center_x,
            st.center_y,
            st.center_z,
            st.span_str,
            st.dist_str,
            st.vert_str,
            st.dir_str,
            st.yaw_str,
            st.pitch_str
        );
    }

    println!("\n=== CHESTS & LOOT ({}) ===", vis_ch.len());
    for (i, ch) in vis_ch.iter().enumerate() {
        println!(
            "  {}. {}  ({}, {}, {})  [{}]  {}  {}  {}  Yaw {}  Pitch {}",
            i + 1,
            ch.display_label(show_chest_loot),
            fmt_coord(ch.x),
            ch.y,
            fmt_coord(ch.z),
            ch.chunk_str,
            ch.dist_str,
            ch.vert_str,
            ch.dir_str,
            ch.yaw_str,
            ch.pitch_str
        );
    }
}

pub fn emit_completion_chime() {
    use std::io::{stdout, Write};
    print!("\x07");
    let _ = stdout().flush();
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::MessageBeep(0x0000_0040);
    }
}

enum WorkerCmd {
    ScanNow {
        trigger_hotkey: Option<String>,
        options: ScannerOptions,
    },
    ClearCache,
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

fn spawn_scanner_worker(
    explicit_pid: Option<u32>,
    override_xz: Option<(i32, i32)>,
    cmd_rx: mpsc::Receiver<WorkerCmd>,
    msg_tx: mpsc::Sender<WorkerMsg>,
    scanning_flag: Arc<AtomicBool>,
    ctx: egui::Context,
) {
    thread::spawn(move || {
        let mut klass_cache = JvmKlassCache::default();
        let mut knowledge_cache = WorldKnowledgeCache::default();
        let mut prev_quota_met = false;

        while let Ok(cmd) = cmd_rx.recv() {
            match cmd {
                WorkerCmd::ClearCache => {
                    knowledge_cache.clear();
                    prev_quota_met = false;
                    let _ = msg_tx.send(WorkerMsg::CacheCleared);
                    ctx.request_repaint();
                }
                WorkerCmd::ScanNow {
                    trigger_hotkey,
                    options,
                } => {
                    scanning_flag.store(true, Ordering::Relaxed);
                    ctx.request_repaint();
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
                    ctx.request_repaint();
                }
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiExit {
    Quit(i32),
    SwitchToCli,
}

struct RadarApp {
    cmd_tx: mpsc::Sender<WorkerCmd>,
    msg_rx: mpsc::Receiver<WorkerMsg>,
    scanning: Arc<AtomicBool>,
    hotkey_shared: Arc<Mutex<SharedHotkeyState>>,
    stop_hotkey: Arc<AtomicBool>,
    snapshot: Option<ScanSnapshot>,
    error_msg: Option<String>,
    render_only: bool,
    chest_filter: ChestFilter,
    last_trigger_label: Option<String>,
    scan_started_at: Instant,
    was_scanning: bool,
    copied_toast: Option<(String, Instant)>,
    exit_action: Arc<Mutex<GuiExit>>,
}

impl Drop for RadarApp {
    fn drop(&mut self) {
        self.stop_hotkey.store(true, Ordering::Relaxed);
    }
}

impl RadarApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        explicit_pid: Option<u32>,
        override_xz: Option<(i32, i32)>,
        initial_render_only: bool,
        initial_chest_filter: ChestFilter,
        initial_options: ScannerOptions,
        exit_action: Arc<Mutex<GuiExit>>,
    ) -> Self {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG_DARK;
        visuals.window_fill = CARD_BG;
        visuals.extreme_bg_color = INNER_BG;
        visuals.widgets.noninteractive.bg_fill = CARD_BG;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, CARD_BORDER);
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(0x21, 0x26, 0x34);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x2C, 0x33, 0x45);
        visuals.widgets.active.bg_fill = Color32::from_rgb(0x36, 0x40, 0x57);
        visuals.override_text_color = Some(TEXT_PRIMARY);
        cc.egui_ctx.set_visuals(visuals);

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel();
        let scanning = Arc::new(AtomicBool::new(false));
        let stop_hotkey = Arc::new(AtomicBool::new(false));
        let hotkey_shared = Arc::new(Mutex::new(SharedHotkeyState::new(initial_options)));

        spawn_scanner_worker(
            explicit_pid,
            override_xz,
            cmd_rx,
            msg_tx.clone(),
            Arc::clone(&scanning),
            cc.egui_ctx.clone(),
        );

        let hk_shared_cb = Arc::clone(&hotkey_shared);
        let cmd_tx_cb = cmd_tx.clone();
        let msg_tx_cb = msg_tx;
        let scanning_cb = Arc::clone(&scanning);
        let ctx_cb = cc.egui_ctx.clone();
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
                    ctx_cb.request_repaint();
                }
                HotkeyAction::BindCancelled => {
                    let _ = msg_tx_cb.send(WorkerMsg::HotkeyBindCancelled);
                    ctx_cb.request_repaint();
                }
                HotkeyAction::None => {}
            },
        );
        let _ = cmd_tx.send(WorkerCmd::ScanNow {
            trigger_hotkey: None,
            options: initial_options,
        });

        Self {
            cmd_tx,
            msg_rx,
            scanning,
            hotkey_shared,
            stop_hotkey,
            snapshot: None,
            error_msg: None,
            render_only: initial_render_only,
            chest_filter: initial_chest_filter,
            last_trigger_label: None,
            scan_started_at: Instant::now(),
            was_scanning: false,
            copied_toast: None,
            exit_action,
        }
    }

    fn copy_tp(&mut self, ctx: &egui::Context, x: &str, y: i32, z: &str) {
        let cmd = format!("/tp @s {x} {y} {z}");
        ctx.copy_text(cmd.clone());
        self.copied_toast = Some((cmd, Instant::now()));
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(CARD_BG)
        .stroke(Stroke::new(1.0_f32, CARD_BORDER))
        .rounding(Rounding::same(8.0))
        .inner_margin(egui::Margin::same(10.0))
}

fn badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    egui::Frame::none()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, fg.gamma_multiply(0.5)))
        .rounding(Rounding::same(4.0))
        .inner_margin(egui::Margin::symmetric(7.0, 2.0))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(text)
                    .size(11.5)
                    .strong()
                    .color(fg),
            );
        });
}

fn dimension_colors(dim: Dimension) -> (&'static str, Color32, Color32) {
    match dim {
        Dimension::Overworld => ("OVERWORLD", EMERALD, Color32::from_rgb(0x0D, 0x2E, 0x24)),
        Dimension::TheNether => ("THE NETHER", CRIMSON, Color32::from_rgb(0x36, 0x12, 0x16)),
        Dimension::TheEnd => ("THE END", VIOLET, Color32::from_rgb(0x28, 0x15, 0x3D)),
        Dimension::Unknown => ("UNKNOWN", TEXT_MUTED, Color32::from_rgb(0x20, 0x25, 0x31)),
    }
}

fn structure_color(name: &str) -> (Color32, Color32) {
    if name.starts_with("Bastion") {
        (GOLD, Color32::from_rgb(0x36, 0x26, 0x0C))
    } else if name == "Nether Fortress" || name == "Stronghold" {
        (CRIMSON, Color32::from_rgb(0x34, 0x14, 0x18))
    } else if name == "Mineshaft" || name == "Village" || name == "Desert Temple" {
        (VIOLET, Color32::from_rgb(0x27, 0x17, 0x3C))
    } else if name == "Ruined Portal" {
        (Color32::from_rgb(0xC0, 0x84, 0xFC), Color32::from_rgb(0x2A, 0x18, 0x3C))
    } else {
        (CYAN, Color32::from_rgb(0x12, 0x29, 0x3B))
    }
}

fn item_pill_colors(pill: &str) -> (Color32, Color32) {
    let lower = pill.to_ascii_lowercase();
    if lower.contains("obsidian") || lower.contains("crying") {
        (Color32::from_rgb(0xC0, 0x84, 0xFC), Color32::from_rgb(0x26, 0x16, 0x38))
    } else if lower.contains("gold") || lower.contains("carrot") {
        (GOLD, Color32::from_rgb(0x33, 0x24, 0x0D))
    } else if lower.contains("diamond") {
        (Color32::from_rgb(0x22, 0xD3, 0xEE), Color32::from_rgb(0x10, 0x2E, 0x36))
    } else if lower.contains("iron") {
        (CYAN, Color32::from_rgb(0x13, 0x29, 0x3A))
    } else if lower.contains("tnt") || lower.contains("crossbow") {
        (Color32::from_rgb(0xFB, 0x71, 0x85), Color32::from_rgb(0x36, 0x14, 0x1D))
    } else {
        (Color32::from_rgb(0x6E, 0xE7, 0xB7), Color32::from_rgb(0x10, 0x2B, 0x22))
    }
}

fn render_quota_bar(ui: &mut egui::Ui, label: &str, val: i32, target: i32, subtext: Option<&str>) {
    let met = val >= target;
    let frac = (val.max(0) as f32 / target.max(1) as f32).clamp(0.0, 1.0);
    let accent = if met { EMERALD } else { CYAN };

    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(label).size(12.0).color(TEXT_MUTED));
            ui.label(
                egui::RichText::new(format!("{val} / {target}"))
                    .size(12.5)
                    .strong()
                    .color(if met { EMERALD } else { TEXT_PRIMARY }),
            );
        });
        let bar = egui::ProgressBar::new(frac)
            .desired_width(170.0)
            .desired_height(8.0)
            .fill(accent);
        ui.add(bar);
        if let Some(sub) = subtext {
            ui.label(egui::RichText::new(sub).size(10.5).color(TEXT_MUTED));
        }
    });
}

fn render_quota_card(ui: &mut egui::Ui, q: &BarterQuota) {
    card_frame().show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            render_quota_bar(ui, "Pearls:", q.ender_pearls, 20, None);
            render_quota_bar(ui, "Obsidian:", q.obsidian, 20, None);
            render_quota_bar(ui, "Fire Res:", q.fire_res_potions, 2, None);
            let dust_equiv = q.glowstone_blocks * 4 + q.glowstone_dust;
            let exp_sub = format!(
                "{} Beds + {} Anchors | Str:{} Wool:{} Cry:{} Glow:{}/12d",
                q.beds_craftable,
                q.anchors_craftable,
                q.string,
                q.wool,
                q.crying_obsidian,
                dust_equiv
            );
            render_quota_bar(ui, "Explosives:", q.total_explosives, 6, Some(&exp_sub));
            render_quota_bar(ui, "Bonus Obby/Cry:", q.bonus_obby_or_crying, 1, None);
        });
        if q.all_met {
            ui.add_space(6.0);
            egui::Frame::none()
                .fill(Color32::from_rgb(0x0D, 0x35, 0x27))
                .stroke(Stroke::new(1.0_f32, EMERALD))
                .rounding(Rounding::same(6.0))
                .inner_margin(egui::Margin::symmetric(10.0, 5.0))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("QUOTA COMPLETE — READY TO LEAVE BASTION")
                                .size(13.0)
                                .strong()
                                .color(EMERALD),
                        );
                    });
                });
        }
    });
}

fn draw_mini_radar(
    ui: &mut egui::Ui,
    snap: Option<&ScanSnapshot>,
    spawners: &[&SpawnerResult],
    structures: &[&StructureResult],
    chests: &[&ChestResult],
) {
    let avail_w = ui.available_width().max(260.0);
    let desired = Vec2::new(avail_w, 220.0);
    let (response, painter) = ui.allocate_painter(desired, Sense::hover());
    let rect = response.rect;

    painter.rect_filled(rect, Rounding::same(6.0), INNER_BG);
    painter.rect_stroke(rect, Rounding::same(6.0), Stroke::new(1.0_f32, CARD_BORDER));

    let center = rect.center();
    let max_px = (rect.width().min(rect.height()) * 0.5) - 18.0;
    let range_blocks = snap.map(|s| s.max_render_blocks.max(64) as f64).unwrap_or(192.0);
    let scale = max_px as f64 / range_blocks;

    for frac in [0.33_f32, 0.66, 1.0] {
        painter.circle_stroke(
            center,
            max_px * frac,
            Stroke::new(1.0_f32, Color32::from_rgb(0x23, 0x29, 0x36)),
        );
    }
    painter.line_segment(
        [Pos2::new(center.x - max_px, center.y), Pos2::new(center.x + max_px, center.y)],
        Stroke::new(1.0_f32, Color32::from_rgb(0x20, 0x25, 0x31)),
    );
    painter.line_segment(
        [Pos2::new(center.x, center.y - max_px), Pos2::new(center.x, center.y + max_px)],
        Stroke::new(1.0_f32, Color32::from_rgb(0x20, 0x25, 0x31)),
    );
    for (label, pos, align) in [
        ("N (-Z)", Pos2::new(center.x, rect.top() + 4.0), Align2::CENTER_TOP),
        ("S (+Z)", Pos2::new(center.x, rect.bottom() - 4.0), Align2::CENTER_BOTTOM),
        ("W", Pos2::new(rect.left() + 6.0, center.y), Align2::LEFT_CENTER),
        ("E", Pos2::new(rect.right() - 6.0, center.y), Align2::RIGHT_CENTER),
    ] {
        painter.text(pos, align, label, FontId::proportional(10.5), TEXT_MUTED);
    }

    painter.circle_filled(center, 4.5, Color32::WHITE);
    if let Some(p) = snap.and_then(|s| s.player.as_ref()) {
        let to_screen = |wx: f64, wz: f64| -> Pos2 {
            let dx = ((wx - p.x) * scale).clamp(-(max_px as f64), max_px as f64) as f32;
            let dz = ((wz - p.z) * scale).clamp(-(max_px as f64), max_px as f64) as f32;
            Pos2::new(center.x + dx, center.y + dz)
        };

        for st in structures {
            let pos = to_screen(st.center_x as f64 + 0.5, st.center_z as f64 + 0.5);
            let (fg, _) = structure_color(&st.structure_type);
            let sq = Rect::from_center_size(pos, Vec2::splat(9.0));
            painter.rect_filled(sq, Rounding::same(2.0), fg);
            painter.text(
                pos + Vec2::new(7.0, -5.0),
                Align2::LEFT_TOP,
                &st.structure_type,
                FontId::proportional(10.0),
                fg,
            );
        }

        for ch in chests {
            let pos = to_screen(ch.x + 0.5, ch.z + 0.5);
            let c = if ch.has_target_item { EMERALD } else { GOLD };
            painter.circle_filled(pos, 3.5, c);
        }

        for sp in spawners {
            let pos = to_screen(sp.x as f64 + 0.5, sp.z as f64 + 0.5);
            let c = if sp.mob_type == "Blaze" { ORANGE } else { CYAN };
            painter.circle_filled(pos, 4.5, c);
            painter.circle_stroke(pos, 6.5, Stroke::new(1.0_f32, c));
            painter.text(
                pos + Vec2::new(7.0, -5.0),
                Align2::LEFT_TOP,
                &sp.mob_type,
                FontId::proportional(10.0),
                c,
            );
        }
    }
}

impl eframe::App for RadarApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.msg_rx.try_recv() {
            match msg {
                WorkerMsg::Snapshot {
                    snap,
                    trigger_hotkey,
                } => {
                    self.last_trigger_label = trigger_hotkey;
                    self.snapshot = Some(*snap);
                    self.error_msg = None;
                }
                WorkerMsg::Error(err) => {
                    self.error_msg = Some(err);
                }
                WorkerMsg::CacheCleared => {
                    self.snapshot = None;
                    self.copied_toast = Some(("Cache cleared".to_string(), Instant::now()));
                }
                WorkerMsg::HotkeyBound(vk) => {
                    self.copied_toast = Some((
                        format!("Hotkey bound to [{}]", vk_display_name(vk)),
                        Instant::now(),
                    ));
                }
                WorkerMsg::HotkeyBindCancelled => {
                    self.copied_toast =
                        Some(("Hotkey rebind cancelled".to_string(), Instant::now()));
                }
            }
        }

        let mut opts = self
            .hotkey_shared
            .lock()
            .map(|st| st.options)
            .unwrap_or_default();

        // Capture focused egui key events on the exact frame pressed while binding a hotkey.
        if opts.is_binding_hotkey {
            ctx.request_repaint_after(Duration::from_millis(25));
            let pressed_keys: Vec<egui::Key> = ctx.input(|i| {
                i.events
                    .iter()
                    .filter_map(|ev| match ev {
                        egui::Event::Key {
                            key,
                            pressed: true,
                            repeat: false,
                            ..
                        } => Some(*key),
                        _ => None,
                    })
                    .collect()
            });
            for key in pressed_keys {
                if let Some(vk) = egui_key_to_vk(key) {
                    let action = if let Ok(mut st) = self.hotkey_shared.lock() {
                        let SharedHotkeyState {
                            ref mut options,
                            ref mut sm,
                        } = *st;
                        let act = sm.apply_focused_bind(options, vk);
                        opts = *options;
                        act
                    } else {
                        HotkeyAction::None
                    };
                    match action {
                        HotkeyAction::Bound(bound_vk) => {
                            self.copied_toast = Some((
                                format!("Hotkey bound to [{}]", vk_display_name(bound_vk)),
                                Instant::now(),
                            ));
                            break;
                        }
                        HotkeyAction::BindCancelled => {
                            self.copied_toast =
                                Some(("Hotkey rebind cancelled".to_string(), Instant::now()));
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }

        let is_scanning = self.scanning.load(Ordering::Relaxed);
        if is_scanning && !self.was_scanning {
            self.scan_started_at = Instant::now();
        }
        self.was_scanning = is_scanning;

        if is_scanning {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG_DARK).inner_margin(egui::Margin::same(10.0)))
            .show(ctx, |ui| {
                // 1. Two-Row Top Telemetry & Controls Panel (Zero Overlap at Any Window Width)
                card_frame().show(ui, |ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(10.0, 6.0);

                    // Row 1: Live Telemetry Strip
                    ui.horizontal_wrapped(|ui| {
                        let proc_txt = match &self.snapshot {
                            Some(s) => match &s.instance_name {
                                Some(inst) => format!("MultiMC 1.16.1 • PID {} • {inst}", s.pid),
                                None => format!("Minecraft 1.16.1 • PID {}", s.pid),
                            },
                            None => "Minecraft 1.16.1 • Waiting".to_string(),
                        };
                        badge(ui, &proc_txt, TEXT_PRIMARY, INNER_BG);

                        let dim = self.snapshot.as_ref().map_or(Dimension::Unknown, |s| s.dimension);
                        let (d_lbl, d_fg, d_bg) = dimension_colors(dim);
                        badge(ui, d_lbl, d_fg, d_bg);

                        if let Some(p) = self.snapshot.as_ref().and_then(|s| s.player.as_ref()) {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Player: {:.1}, {:.1}, {:.1}",
                                    p.x, p.y, p.z
                                ))
                                .strong()
                                .size(13.0),
                            );
                            match dim {
                                Dimension::Overworld => {
                                    let nx = (p.x / 8.0).round() as i32;
                                    let nz = (p.z / 8.0).round() as i32;
                                    badge(
                                        ui,
                                        &format!("Nether: {nx}, {nz}"),
                                        CRIMSON,
                                        Color32::from_rgb(0x2D, 0x15, 0x1A),
                                    );
                                }
                                Dimension::TheNether => {
                                    let ox = (p.x * 8.0).round() as i32;
                                    let oz = (p.z * 8.0).round() as i32;
                                    badge(
                                        ui,
                                        &format!("Overworld: {ox}, {oz}"),
                                        EMERALD,
                                        Color32::from_rgb(0x10, 0x2C, 0x22),
                                    );
                                }
                                _ => {}
                            }
                        } else {
                            ui.label(egui::RichText::new("Player: Detecting...").color(TEXT_MUTED));
                        }

                        if let Some(s) = &self.snapshot {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Render: {} ch ({}m)",
                                    s.render_distance, s.max_render_blocks
                                ))
                                .size(12.0)
                                .color(TEXT_MUTED),
                            );
                            let ms = (s.elapsed_sec * 1000.0).round() as u64;
                            let status_txt = if let Some(ref hk) = self.last_trigger_label {
                                format!("Last Scan: {ms}ms [{hk}]")
                            } else {
                                format!("Last Scan: {ms}ms")
                            };
                            badge(
                                ui,
                                &status_txt,
                                EMERALD,
                                Color32::from_rgb(0x0D, 0x2E, 0x24),
                            );
                        }
                        if is_scanning {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Scanning {:.1}s...",
                                    self.scan_started_at.elapsed().as_secs_f64()
                                ))
                                .strong()
                                .color(CYAN),
                            );
                        }
                    });

                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(4.0);

                    // Row 2: Controls & Toggles Strip
                    ui.horizontal_wrapped(|ui| {
                        let scan_btn = ui.add_enabled(!is_scanning, egui::Button::new("Scan Now"));
                        if scan_btn.clicked() {
                            let _ = self.cmd_tx.send(WorkerCmd::ScanNow {
                                trigger_hotkey: None,
                                options: opts,
                            });
                        }

                        let hk_lbl = if opts.hotkey_enabled {
                            "Hotkey Scan: ON"
                        } else {
                            "Hotkey Scan: OFF"
                        };
                        if ui
                            .add(egui::Button::new(
                                egui::RichText::new(hk_lbl).color(if opts.hotkey_enabled {
                                    EMERALD
                                } else {
                                    TEXT_MUTED
                                }),
                            ))
                            .clicked()
                        {
                            if let Ok(mut st) = self.hotkey_shared.lock() {
                                st.options.hotkey_enabled = !st.options.hotkey_enabled;
                                opts = st.options;
                            }
                        }

                        let bind_lbl = if opts.is_binding_hotkey {
                            "Press any key (Esc = cancel)...".to_string()
                        } else {
                            format!("Bind Hotkey [{}]", vk_display_name(opts.hotkey_vk))
                        };
                        if ui
                            .add(egui::Button::new(
                                egui::RichText::new(bind_lbl).color(if opts.is_binding_hotkey {
                                    GOLD
                                } else {
                                    TEXT_PRIMARY
                                }),
                            ))
                            .clicked()
                        {
                            if let Ok(mut st) = self.hotkey_shared.lock() {
                                if st.options.is_binding_hotkey {
                                    st.cancel_rebind();
                                } else {
                                    st.begin_rebind();
                                }
                                opts = st.options;
                            }
                        }

                        let scan_chests_lbl = if opts.scan_chests {
                            "Scan Chests: ON"
                        } else {
                            "Scan Chests: OFF"
                        };
                        if ui
                            .add(egui::Button::new(
                                egui::RichText::new(scan_chests_lbl).color(if opts.scan_chests {
                                    EMERALD
                                } else {
                                    TEXT_MUTED
                                }),
                            ))
                            .clicked()
                        {
                            if let Ok(mut st) = self.hotkey_shared.lock() {
                                st.options.scan_chests = !st.options.scan_chests;
                                opts = st.options;
                            }
                            if opts.scan_chests && !is_scanning {
                                let _ = self.cmd_tx.send(WorkerCmd::ScanNow {
                                    trigger_hotkey: None,
                                    options: opts,
                                });
                            }
                        }

                        let loot_lbl = if opts.show_chest_loot {
                            "Chest Loot: ON"
                        } else {
                            "Chest Loot: OFF"
                        };
                        let loot_col = if !opts.scan_chests {
                            TEXT_MUTED
                        } else if opts.show_chest_loot {
                            GOLD
                        } else {
                            TEXT_PRIMARY
                        };
                        if ui
                            .add_enabled(
                                opts.scan_chests,
                                egui::Button::new(egui::RichText::new(loot_lbl).color(loot_col)),
                            )
                            .clicked()
                        {
                            if let Ok(mut st) = self.hotkey_shared.lock() {
                                st.options.show_chest_loot = !st.options.show_chest_loot;
                                opts = st.options;
                            }
                            if !is_scanning {
                                let _ = self.cmd_tx.send(WorkerCmd::ScanNow {
                                    trigger_hotkey: None,
                                    options: opts,
                                });
                            }
                        }

                        let range_lbl = if self.render_only {
                            "Range: Render"
                        } else {
                            "Range: All"
                        };
                        if ui.button(range_lbl).clicked() {
                            self.render_only = !self.render_only;
                        }

                        if ui.button("Clear Cache").clicked() {
                            let _ = self.cmd_tx.send(WorkerCmd::ClearCache);
                        }

                        if ui
                            .add(egui::Button::new(
                                egui::RichText::new("Switch to CLI").color(CYAN),
                            ))
                            .clicked()
                        {
                            self.stop_hotkey.store(true, Ordering::Relaxed);
                            if let Ok(mut act) = self.exit_action.lock() {
                                *act = GuiExit::SwitchToCli;
                            }
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    });
                });

                if let Some(err) = &self.error_msg {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(format!("[!] {err}")).color(GOLD));
                }
                if let Some((msg, at)) = &self.copied_toast {
                    if at.elapsed() < Duration::from_secs(2) {
                        ui.label(egui::RichText::new(msg).size(11.0).color(EMERALD));
                    }
                }

                ui.add_space(6.0);

                // 2. Full-Width Barter & Endgame Quota Card
                let default_q = BarterQuota::default();
                let quota = self.snapshot.as_ref().map_or(&default_q, |s| &s.barter_quota);
                render_quota_card(ui, quota);

                ui.add_space(6.0);

                let snap_owned = self.snapshot.clone();
                let eff_chest_filter = if opts.show_chest_loot {
                    self.chest_filter
                } else {
                    ChestFilter::All
                };
                let (vis_sp, all_st, mut vis_ch) = match &snap_owned {
                    Some(s) => filter_snapshot(s, self.render_only, eff_chest_filter),
                    None => (Vec::new(), Vec::new(), Vec::new()),
                };
                let vis_st = filter_structures(&all_st, opts.important_structures_only);
                if !opts.scan_chests {
                    vis_ch.clear();
                }

                // 3. Split Columns: Left 45% (Mini-Radar + Structures), Right 55% (Chests + Spawners)
                let avail = ui.available_size();
                let left_w = (avail.x * 0.44).max(340.0);
                let right_w = (avail.x - left_w - 8.0).max(360.0);

                ui.horizontal_top(|ui| {
                    // Left Column
                    ui.allocate_ui_with_layout(
                        Vec2::new(left_w, avail.y),
                        Layout::top_down(Align::Min),
                        |ui| {
                            card_frame().show(ui, |ui| {
                                ui.label(egui::RichText::new("2D MINI-RADAR").strong().size(12.0).color(TEXT_MUTED));
                                ui.add_space(4.0);
                                draw_mini_radar(ui, snap_owned.as_ref(), &vis_sp, &vis_st, &vis_ch);
                            });

                            ui.add_space(6.0);

                            card_frame().show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!("STRUCTURES ({})", vis_st.len()))
                                            .strong()
                                            .size(12.5)
                                            .color(CYAN),
                                    );
                                    if opts.important_structures_only && vis_st.len() < all_st.len() {
                                        badge(
                                            ui,
                                            &format!("Showing {} / {}", vis_st.len(), all_st.len()),
                                            TEXT_MUTED,
                                            INNER_BG,
                                        );
                                    }
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        let imp_lbl = if opts.important_structures_only {
                                            "Important Only: ON"
                                        } else {
                                            "Important Only: OFF"
                                        };
                                        if ui
                                            .add(egui::Button::new(
                                                egui::RichText::new(imp_lbl).color(
                                                    if opts.important_structures_only {
                                                        EMERALD
                                                    } else {
                                                        TEXT_MUTED
                                                    },
                                                ),
                                            ))
                                            .clicked()
                                        {
                                            if let Ok(mut st) = self.hotkey_shared.lock() {
                                                st.options.important_structures_only =
                                                    !st.options.important_structures_only;
                                            }
                                        }
                                    });
                                });
                                ui.add_space(4.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("structures_scroll")
                                    .max_height((ui.available_height() - 8.0).max(140.0))
                                    .show(ui, |ui| {
                                        if vis_st.is_empty() {
                                            ui.label(egui::RichText::new("No structures detected in range.").color(TEXT_MUTED));
                                        }
                                        for st in &vis_st {
                                            ui.horizontal_wrapped(|ui| {
                                                let (fg, bg) = structure_color(&st.structure_type);
                                                badge(ui, &st.structure_type, fg, bg);
                                                ui.label(format!("({}, {}, {}) {}", st.center_x, st.center_y, st.center_z, st.span_str));
                                                ui.label(egui::RichText::new(format!("{} {} {}", st.dist_str, st.vert_str, st.dir_str)).color(TEXT_MUTED));
                                                ui.label(egui::RichText::new(format!("Yaw {}", st.yaw_str)).strong().size(13.5).color(CYAN));
                                                ui.label(egui::RichText::new(format!("Pitch {}", st.pitch_str)).size(12.0).color(TEXT_MUTED));
                                                if ui.small_button("Copy /tp").clicked() {
                                                    self.copy_tp(ctx, &st.center_x.to_string(), st.center_y, &st.center_z.to_string());
                                                }
                                            });
                                            ui.separator();
                                        }
                                    });
                            });
                        },
                    );

                    // Right Column
                    ui.allocate_ui_with_layout(
                        Vec2::new(right_w, avail.y),
                        Layout::top_down(Align::Min),
                        |ui| {
                            card_frame().show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    let chest_hdr = if opts.scan_chests {
                                        format!("CHESTS & LOOT ({})", vis_ch.len())
                                    } else {
                                        "CHESTS & LOOT (OFF)".to_string()
                                    };
                                    ui.label(
                                        egui::RichText::new(chest_hdr)
                                            .strong()
                                            .size(12.5)
                                            .color(if opts.scan_chests { GOLD } else { TEXT_MUTED }),
                                    );

                                    if opts.scan_chests && opts.show_chest_loot {
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            if ui.selectable_label(self.chest_filter == ChestFilter::All, "All Chests").clicked() {
                                                self.chest_filter = ChestFilter::All;
                                            }
                                            if ui.selectable_label(self.chest_filter == ChestFilter::NonEmpty, "All Non-Empty").clicked() {
                                                self.chest_filter = ChestFilter::NonEmpty;
                                            }
                                            if ui.selectable_label(self.chest_filter == ChestFilter::TargetItems, "Target 18 Items").clicked() {
                                                self.chest_filter = ChestFilter::TargetItems;
                                            }
                                        });
                                    }
                                });
                                ui.add_space(4.0);
                                let chest_h = (ui.available_height() * 0.56).max(160.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("chests_scroll")
                                    .max_height(chest_h)
                                    .show(ui, |ui| {
                                        if !opts.scan_chests {
                                            ui.label(
                                                egui::RichText::new(
                                                    "Chest scanning disabled (Scan Chests: OFF).",
                                                )
                                                .color(TEXT_MUTED),
                                            );
                                        } else if vis_ch.is_empty() {
                                            ui.label(egui::RichText::new("No chests detected in active range.").color(TEXT_MUTED));
                                        }
                                        for ch in &vis_ch {
                                            ui.horizontal_wrapped(|ui| {
                                                let disp = ch.display_label(opts.show_chest_loot);
                                                if opts.show_chest_loot {
                                                    if let Some((prefix, body)) = disp.split_once(": ") {
                                                        if prefix.starts_with("Unopened") {
                                                            badge(ui, prefix, GOLD, Color32::from_rgb(0x33, 0x24, 0x0D));
                                                        }
                                                        for pill in body.split(", ") {
                                                            let (fg, bg) = item_pill_colors(pill);
                                                            badge(ui, pill, fg, bg);
                                                        }
                                                    } else {
                                                        badge(ui, disp, GOLD, Color32::from_rgb(0x33, 0x24, 0x0D));
                                                    }
                                                } else {
                                                    let (fg, bg) = if ch.is_loot {
                                                        (GOLD, Color32::from_rgb(0x33, 0x24, 0x0D))
                                                    } else {
                                                        (TEXT_PRIMARY, INNER_BG)
                                                    };
                                                    badge(ui, disp, fg, bg);
                                                }

                                                let xs = fmt_coord(ch.x);
                                                let zs = fmt_coord(ch.z);
                                                ui.label(format!("({xs}, {}, {zs})", ch.y));
                                                badge(ui, &ch.chunk_str, VIOLET, Color32::from_rgb(0x23, 0x16, 0x36));
                                                ui.label(egui::RichText::new(format!("{} {} {}", ch.dist_str, ch.vert_str, ch.dir_str)).color(TEXT_MUTED));
                                                ui.label(egui::RichText::new(format!("Yaw {}", ch.yaw_str)).strong().size(13.5).color(CYAN));
                                                ui.label(egui::RichText::new(format!("Pitch {}", ch.pitch_str)).size(12.0).color(TEXT_MUTED));
                                                if ui.small_button("Copy /tp").clicked() {
                                                    self.copy_tp(ctx, &xs, ch.y, &zs);
                                                }
                                            });
                                            ui.separator();
                                        }
                                    });
                            });

                            ui.add_space(6.0);

                            card_frame().show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(format!("MOB SPAWNERS ({})", vis_sp.len()))
                                        .strong()
                                        .size(12.5)
                                        .color(ORANGE),
                                );
                                ui.add_space(4.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("spawners_scroll")
                                    .max_height((ui.available_height() - 8.0).max(120.0))
                                    .show(ui, |ui| {
                                        if vis_sp.is_empty() {
                                            ui.label(egui::RichText::new("No Blaze or Silverfish spawners in range.").color(TEXT_MUTED));
                                        }
                                        for sp in &vis_sp {
                                            ui.horizontal_wrapped(|ui| {
                                                let (fg, bg) = if sp.mob_type == "Blaze" {
                                                    (ORANGE, Color32::from_rgb(0x36, 0x20, 0x0E))
                                                } else {
                                                    (CYAN, Color32::from_rgb(0x12, 0x29, 0x3A))
                                                };
                                                badge(ui, &sp.mob_type, fg, bg);
                                                ui.label(format!("({}, {}, {})", sp.x, sp.y, sp.z));
                                                ui.label(egui::RichText::new(format!("{} {} {}", sp.dist_str, sp.vert_str, sp.dir_str)).color(TEXT_MUTED));
                                                ui.label(egui::RichText::new(format!("Yaw {}", sp.yaw_str)).strong().size(13.5).color(CYAN));
                                                ui.label(egui::RichText::new(format!("Timer: {}", sp.timer_str)).color(GOLD));
                                                if ui.small_button("Copy /tp").clicked() {
                                                    self.copy_tp(ctx, &sp.x.to_string(), sp.y, &sp.z.to_string());
                                                }
                                            });
                                            ui.separator();
                                        }
                                    });
                            });
                        },
                    );
                });
            });
    }
}

pub fn run_gui(
    explicit_pid: Option<u32>,
    override_xz: Option<(i32, i32)>,
    initial_render_only: bool,
    initial_chest_filter: ChestFilter,
    initial_options: ScannerOptions,
) -> GuiExit {
    let exit_action = Arc::new(Mutex::new(GuiExit::Quit(0)));
    let exit_clone = Arc::clone(&exit_action);
    let native_opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 840.0])
            .with_min_inner_size([960.0, 620.0]),
        ..Default::default()
    };

    match eframe::run_native(
        "MCSR Heap Radar — 1.16.1",
        native_opts,
        Box::new(move |cc| {
            Ok(Box::new(RadarApp::new(
                cc,
                explicit_pid,
                override_xz,
                initial_render_only,
                initial_chest_filter,
                initial_options,
                exit_clone,
            )))
        }),
    ) {
        Ok(()) => *exit_action.lock().unwrap_or_else(|p| p.into_inner()),
        Err(err) => {
            eprintln!("GUI error: {err}");
            GuiExit::Quit(1)
        }
    }
}
