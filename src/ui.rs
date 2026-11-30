//! Native second-monitor dark-slate GUI (eframe / egui) with background scanner thread,
//! persistent dimension knowledge cache integration, 2D mini-radar, and headless summary output.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Align2, Color32, FontId, Layout, Pos2, Rect, Rounding, Sense, Stroke, Vec2};

use crate::memory::{
    collect_private_heap_spans, detect_game_dir, instance_label_for, open_minecraft_process,
    read_active_chunks_from_spans_filtered, read_process_bytes_by_addr,
    read_render_distance_from_dir,
};
use crate::scanner::{
    filter_snapshot, run_world_scan, BarterQuota, ChestFilter, ChestResult, Dimension,
    JvmKlassCache, ScanSnapshot, SpawnerResult, StructureResult, WorldKnowledgeCache,
};

const LIVE_REFRESH_SECS: f64 = 1.5;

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
) -> Result<ScanSnapshot, String> {
    let (handle, info) = open_minecraft_process(explicit_pid)?;
    if cache.pid != Some(info.pid) {
        cache.reset_for_pid(info.pid);
    }
    let game_dir = if let Some(dir) = &cache.game_dir {
        dir.clone()
    } else {
        let res = detect_game_dir(&info);
        cache.game_dir = Some(res.dir.clone());
        res.dir
    };
    let (rd_chunks, max_render_blocks) = read_render_distance_from_dir(&game_dir);

    let spans = collect_private_heap_spans(handle.raw);
    let (mut active_chunks, mut trimmed_bytes) =
        read_active_chunks_from_spans_filtered(handle.raw, &spans, cache.heap_reservation);
    if active_chunks.is_empty() && cache.heap_reservation.is_some() {
        cache.invalidate_heuristics();
        let (fb_chunks, fb_trimmed) =
            read_active_chunks_from_spans_filtered(handle.raw, &spans, None);
        active_chunks = fb_chunks;
        trimmed_bytes = fb_trimmed;
    }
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
    );
    let label = instance_label_for(&game_dir);
    snap.instance_name = if label.is_empty() { None } else { Some(label) };
    Ok(snap)
}

/// Clean headless summary printer for `--self-test` and `--once` (zero GUI initialization).
pub fn print_headless_summary(
    snap: &ScanSnapshot,
    render_only: bool,
    chest_filter: ChestFilter,
) {
    let (vis_sp, vis_st, vis_ch) = filter_snapshot(snap, render_only, chest_filter);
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
        "MCSR Heap Radar — 1.16.1 ({inst_str}) | {} | Player: {p_str} | Render: {} chunks ({}m) | Scan: {ms}ms",
        snap.dimension.label(),
        snap.render_distance,
        snap.max_render_blocks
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
            "  {}. {:<10} ({}, {}, {})  {}  {}  {}  Yaw {}  Timer {}",
            i + 1,
            sp.mob_type,
            sp.x,
            sp.y,
            sp.z,
            sp.dist_str,
            sp.vert_str,
            sp.dir_str,
            sp.yaw_str,
            sp.timer_str
        );
    }

    println!("\n=== STRUCTURES ({}) ===", vis_st.len());
    for (i, st) in vis_st.iter().enumerate() {
        println!(
            "  {}. {:<24} ({}, {}, {})  {}  {}  {}  Yaw {}",
            i + 1,
            st.structure_type,
            st.center_x,
            st.center_y,
            st.center_z,
            st.dist_str,
            st.vert_str,
            st.dir_str,
            st.yaw_str
        );
    }

    println!("\n=== CHESTS & LOOT ({}) ===", vis_ch.len());
    for (i, ch) in vis_ch.iter().enumerate() {
        println!(
            "  {}. {}  ({}, {}, {})  {}  {}  {}  Yaw {}",
            i + 1,
            ch.label,
            fmt_coord(ch.x),
            ch.y,
            fmt_coord(ch.z),
            ch.dist_str,
            ch.vert_str,
            ch.dir_str,
            ch.yaw_str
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiExit {
    Quit(i32),
    SwitchToCli,
}

enum WorkerCmd {
    ScanNow,
    ClearCache,
    Shutdown,
}

enum WorkerMsg {
    Snapshot(Box<ScanSnapshot>),
    Error(String),
    CacheCleared,
}

fn spawn_scanner_worker(
    explicit_pid: Option<u32>,
    override_xz: Option<(i32, i32)>,
    cmd_rx: mpsc::Receiver<WorkerCmd>,
    msg_tx: mpsc::Sender<WorkerMsg>,
    scanning_flag: Arc<AtomicBool>,
    ctx: egui::Context,
) -> thread::JoinHandle<()> {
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
                    ctx.request_repaint();
                }
                WorkerCmd::ScanNow => {
                    scanning_flag.store(true, Ordering::Relaxed);
                    ctx.request_repaint();
                    let res = perform_live_scan(explicit_pid, &mut klass_cache, override_xz);
                    match res {
                        Ok(raw_snap) => {
                            let merged = knowledge_cache.merge_snapshot(&raw_snap);
                            if merged.barter_quota.all_met && !prev_quota_met {
                                emit_completion_chime();
                            }
                            prev_quota_met = merged.barter_quota.all_met;
                            let _ = msg_tx.send(WorkerMsg::Snapshot(Box::new(merged)));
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
    })
}

struct RadarApp {
    cmd_tx: mpsc::Sender<WorkerCmd>,
    msg_rx: mpsc::Receiver<WorkerMsg>,
    worker_handle: Option<thread::JoinHandle<()>>,
    scanning: Arc<AtomicBool>,
    switch_to_cli: Arc<AtomicBool>,
    snapshot: Option<ScanSnapshot>,
    error_msg: Option<String>,
    live_radar: bool,
    render_only: bool,
    chest_filter: ChestFilter,
    last_scan_finished: Instant,
    scan_started_at: Instant,
    was_scanning: bool,
    copied_toast: Option<(String, Instant)>,
}

impl RadarApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        explicit_pid: Option<u32>,
        override_xz: Option<(i32, i32)>,
        start_live: bool,
        initial_render_only: bool,
        initial_chest_filter: ChestFilter,
        switch_to_cli: Arc<AtomicBool>,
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
        let worker_handle = spawn_scanner_worker(
            explicit_pid,
            override_xz,
            cmd_rx,
            msg_tx,
            Arc::clone(&scanning),
            cc.egui_ctx.clone(),
        );
        let _ = cmd_tx.send(WorkerCmd::ScanNow);

        Self {
            cmd_tx,
            msg_rx,
            worker_handle: Some(worker_handle),
            scanning,
            switch_to_cli,
            snapshot: None,
            error_msg: None,
            live_radar: start_live,
            render_only: initial_render_only,
            chest_filter: initial_chest_filter,
            last_scan_finished: Instant::now(),
            scan_started_at: Instant::now(),
            was_scanning: false,
            copied_toast: None,
        }
    }

    fn copy_tp(&mut self, ctx: &egui::Context, x: &str, y: i32, z: &str) {
        let cmd = format!("/tp @s {x} {y} {z}");
        ctx.copy_text(cmd.clone());
        self.copied_toast = Some((cmd, Instant::now()));
    }
}

impl Drop for RadarApp {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(WorkerCmd::Shutdown);
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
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
    let map_h = (ui.available_height() * 0.52).clamp(290.0, 380.0);
    let desired = Vec2::new(avail_w, map_h);
    let (response, painter) = ui.allocate_painter(desired, Sense::hover());
    let rect = response.rect;

    painter.rect_filled(rect, Rounding::same(6.0), INNER_BG);
    painter.rect_stroke(rect, Rounding::same(6.0), Stroke::new(1.0_f32, CARD_BORDER));

    let center = rect.center();
    let max_px = (rect.width().min(rect.height()) * 0.5) - 18.0;
    let range_blocks = snap.map(|s| s.max_render_blocks.max(64) as f64).unwrap_or(192.0);
    let scale = max_px as f64 / range_blocks;

    // Concentric range rings & compass axes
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

    // Player & heading cone (to nearest structure/spawner target)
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
                WorkerMsg::Snapshot(snap) => {
                    self.snapshot = Some(*snap);
                    self.error_msg = None;
                    self.last_scan_finished = Instant::now();
                }
                WorkerMsg::Error(err) => {
                    self.error_msg = Some(err);
                    self.last_scan_finished = Instant::now();
                }
                WorkerMsg::CacheCleared => {
                    self.snapshot = None;
                    self.copied_toast = Some(("Cache cleared".to_string(), Instant::now()));
                }
            }
        }

        let is_scanning = self.scanning.load(Ordering::Relaxed);
        if is_scanning && !self.was_scanning {
            self.scan_started_at = Instant::now();
        }
        self.was_scanning = is_scanning;

        if self.live_radar && !is_scanning && self.last_scan_finished.elapsed().as_secs_f64() >= LIVE_REFRESH_SECS {
            let _ = self.cmd_tx.send(WorkerCmd::ScanNow);
        }
        if is_scanning || self.live_radar {
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG_DARK).inner_margin(egui::Margin::same(10.0)))
            .show(ctx, |ui| {
                // 1. Top Telemetry & Control Bar
                card_frame().show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let proc_txt = match &self.snapshot {
                            Some(s) => match &s.instance_name {
                                Some(inst) => format!("MultiMC 1.16.1 (PID {} | {inst})", s.pid),
                                None => format!("Minecraft 1.16.1 (PID {})", s.pid),
                            },
                            None => "Minecraft 1.16.1 (Waiting)".to_string(),
                        };
                        badge(ui, &proc_txt, TEXT_PRIMARY, INNER_BG);

                        let dim = self.snapshot.as_ref().map_or(Dimension::Unknown, |s| s.dimension);
                        let (d_lbl, d_fg, d_bg) = dimension_colors(dim);
                        badge(ui, d_lbl, d_fg, d_bg);

                        if let Some(p) = self.snapshot.as_ref().and_then(|s| s.player.as_ref()) {
                            ui.label(
                                egui::RichText::new(format!("Player: ({:.1}, {:.1}, {:.1})", p.x, p.y, p.z))
                                    .strong()
                                    .size(13.0),
                            );
                            match dim {
                                Dimension::Overworld => {
                                    let nx = (p.x / 8.0).round() as i32;
                                    let nz = (p.z / 8.0).round() as i32;
                                    badge(ui, &format!("Nether Coords: ({nx}, {nz})"), CRIMSON, Color32::from_rgb(0x2D, 0x15, 0x1A));
                                }
                                Dimension::TheNether => {
                                    let ox = (p.x * 8.0).round() as i32;
                                    let oz = (p.z * 8.0).round() as i32;
                                    badge(ui, &format!("Overworld Coords: ({ox}, {oz})"), EMERALD, Color32::from_rgb(0x10, 0x2C, 0x22));
                                }
                                _ => {}
                            }
                        } else {
                            ui.label(egui::RichText::new("Player: Detecting...").color(TEXT_MUTED));
                        }

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui
                                .add(egui::Button::new(
                                    egui::RichText::new("Switch to CLI").color(CYAN),
                                ))
                                .clicked()
                            {
                                self.switch_to_cli.store(true, Ordering::Relaxed);
                                crate::cli::save_launch_mode(crate::cli::LaunchMode::Cli);
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            if ui.button("Clear Cache").clicked() {
                                let _ = self.cmd_tx.send(WorkerCmd::ClearCache);
                            }
                            let range_lbl = if self.render_only {
                                "Range: Render Only"
                            } else {
                                "Range: All Cached"
                            };
                            if ui.button(range_lbl).clicked() {
                                self.render_only = !self.render_only;
                            }
                            let live_lbl = if self.live_radar {
                                "Live Radar: ON"
                            } else {
                                "Live Radar: OFF"
                            };
                            if ui
                                .add(egui::Button::new(
                                    egui::RichText::new(live_lbl)
                                        .color(if self.live_radar { EMERALD } else { TEXT_PRIMARY }),
                                ))
                                .clicked()
                            {
                                self.live_radar = !self.live_radar;
                                if self.live_radar && !is_scanning {
                                    let _ = self.cmd_tx.send(WorkerCmd::ScanNow);
                                }
                            }
                            let scan_btn = ui.add_enabled(!is_scanning, egui::Button::new("Scan Now"));
                            if scan_btn.clicked() {
                                let _ = self.cmd_tx.send(WorkerCmd::ScanNow);
                            }
                            if let Some(s) = &self.snapshot {
                                let ms = (s.elapsed_sec * 1000.0).round() as u64;
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Render: {}ch ({}m) • Scan: {}ms",
                                        s.render_distance, s.max_render_blocks, ms
                                    ))
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                                );
                            }
                            if is_scanning {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "Scanning {:.1}s...",
                                        self.scan_started_at.elapsed().as_secs_f64()
                                    ))
                                    .color(CYAN),
                                );
                            }
                        });
                    });
                });

                if let Some(err) = &self.error_msg {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(format!("[!] {err}")).color(GOLD));
                }
                if let Some((msg, at)) = &self.copied_toast {
                    if at.elapsed() < Duration::from_secs(2) {
                        ui.label(egui::RichText::new(format!("Copied: {msg}")).size(11.0).color(EMERALD));
                    }
                }

                ui.add_space(6.0);

                // 2. Full-Width Barter & Endgame Quota Card
                let default_q = BarterQuota::default();
                let quota = self.snapshot.as_ref().map_or(&default_q, |s| &s.barter_quota);
                render_quota_card(ui, quota);

                ui.add_space(6.0);

                let snap_owned = self.snapshot.clone();
                let (vis_sp, vis_st, vis_ch) = match &snap_owned {
                    Some(s) => filter_snapshot(s, self.render_only, self.chest_filter),
                    None => (Vec::new(), Vec::new(), Vec::new()),
                };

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
                                ui.label(
                                    egui::RichText::new(format!("STRUCTURES ({})", vis_st.len()))
                                        .strong()
                                        .size(12.5)
                                        .color(CYAN),
                                );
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
                                                ui.label(format!("({}, {}, {})", st.center_x, st.center_y, st.center_z));
                                                ui.label(egui::RichText::new(format!("{} {} {}", st.dist_str, st.vert_str, st.dir_str)).color(TEXT_MUTED));
                                                ui.label(egui::RichText::new(format!("Yaw {}", st.yaw_str)).strong().size(13.5).color(CYAN));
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
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!("CHESTS & LOOT ({})", vis_ch.len()))
                                            .strong()
                                            .size(12.5)
                                            .color(GOLD),
                                    );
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
                                });
                                ui.add_space(4.0);
                                let chest_h = (ui.available_height() * 0.56).max(160.0);
                                egui::ScrollArea::vertical()
                                    .id_salt("chests_scroll")
                                    .max_height(chest_h)
                                    .show(ui, |ui| {
                                        if vis_ch.is_empty() {
                                            ui.label(egui::RichText::new("No matching chests in active range.").color(TEXT_MUTED));
                                        }
                                        for ch in &vis_ch {
                                            ui.horizontal_wrapped(|ui| {
                                                if let Some((_prefix, body)) = ch.label.split_once(": ") {
                                                    for pill in body.split(", ") {
                                                        let (fg, bg) = item_pill_colors(pill);
                                                        badge(ui, pill, fg, bg);
                                                    }
                                                } else {
                                                    badge(ui, &ch.label, GOLD, Color32::from_rgb(0x33, 0x24, 0x0D));
                                                }
                                                let xs = fmt_coord(ch.x);
                                                let zs = fmt_coord(ch.z);
                                                ui.label(format!("({xs}, {}, {zs})", ch.y));
                                                ui.label(egui::RichText::new(format!("{} {} {}", ch.dist_str, ch.vert_str, ch.dir_str)).color(TEXT_MUTED));
                                                ui.label(egui::RichText::new(format!("Yaw {}", ch.yaw_str)).strong().size(13.5).color(CYAN));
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
    start_live: bool,
    initial_render_only: bool,
    initial_chest_filter: ChestFilter,
) -> GuiExit {
    let native_opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1360.0, 840.0])
            .with_min_inner_size([960.0, 620.0]),
        ..Default::default()
    };
    let switch_to_cli = Arc::new(AtomicBool::new(false));
    let switch_flag = Arc::clone(&switch_to_cli);

    match eframe::run_native(
        "MCSR Heap Radar — 1.16.1",
        native_opts,
        Box::new(move |cc| {
            Ok(Box::new(RadarApp::new(
                cc,
                explicit_pid,
                override_xz,
                start_live,
                initial_render_only,
                initial_chest_filter,
                switch_flag,
            )))
        }),
    ) {
        Ok(()) => {
            if switch_to_cli.load(Ordering::Relaxed) {
                GuiExit::SwitchToCli
            } else {
                GuiExit::Quit(0)
            }
        }
        Err(err) => {
            eprintln!("GUI error: {err}");
            GuiExit::Quit(1)
        }
    }
}
