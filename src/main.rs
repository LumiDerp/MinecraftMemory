mod cli;
mod loot;
mod memory;
mod scanner;
mod ui;

use clap::{Parser, ValueEnum};

use crate::cli::{
    load_saved_launch_mode, prompt_launch_mode, run_cli, save_launch_mode, CliExit, LaunchMode,
};
use crate::loot::generate_loot_items;
use crate::memory::{
    instance_label_for, is_valid_hotspot_header, oop_configs_for_anchor, read_peb_strings_with,
    read_render_distance_from_dir, resolve_game_dir_with, select_minecraft_candidate,
    trim_zero_deadspace, CompressedOopConfig, GameDirSource, ProcessInfo, MIN_GAME_WORKING_SET,
    PEB_PROCESS_PARAMETERS_OFFSET, PLAYER_BOX_WIDTH_F32, RUPP_COMMAND_LINE_OFFSET,
    RUPP_CURRENT_DIRECTORY_OFFSET,
};
use crate::scanner::{
    compute_mc_pitch, compute_mc_yaw, filter_snapshot, run_world_scan, BarterQuota, ChestFilter,
    ChestResult, Dimension, JvmKlassCache, PlayerPosition, ScanSnapshot, SpawnerResult,
    StructureResult, ViewMode, WorldKnowledgeCache,
};
use crate::ui::{perform_live_scan, print_headless_summary, run_gui, GuiExit};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliView {
    All,
    Spawners,
    Structures,
    Chests,
}

impl From<CliView> for ViewMode {
    fn from(v: CliView) -> Self {
        match v {
            CliView::All => ViewMode::All,
            CliView::Spawners => ViewMode::Spawners,
            CliView::Structures => ViewMode::Structures,
            CliView::Chests => ViewMode::Chests,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "spawner_finder",
    about = "Parallel, deadspace-trimmed live world radar for Minecraft 1.16.1 Singleplayer"
)]
struct Cli {
    /// Launch directly in interactive CLI (terminal radar) mode
    #[arg(long, conflicts_with_all = ["gui", "default_mode", "toggle_default", "once", "self_test"])]
    cli: bool,

    /// Launch directly in native GUI window mode
    #[arg(long, conflicts_with_all = ["cli", "default_mode", "toggle_default", "once", "self_test"])]
    gui: bool,

    /// Skip the launch toggle prompt and start the saved default mode (GUI or CLI)
    #[arg(long = "default", conflicts_with_all = ["cli", "gui", "toggle_default", "once", "self_test"])]
    default_mode: bool,

    /// Flip the saved default launch mode (GUI <-> CLI) and launch it immediately
    #[arg(long = "toggle-default", conflicts_with_all = ["cli", "gui", "default_mode", "once", "self_test"])]
    toggle_default: bool,

    /// Start with Live Radar ON (rescans every 1.5s after previous scan finishes)
    #[arg(long, conflicts_with_all = ["once", "self_test"])]
    live: bool,

    /// Run a single scan, print tables, and exit
    #[arg(long, conflicts_with_all = ["live", "self_test"])]
    once: bool,

    /// Run offline synthetic heap verification (< 1.5s) without Minecraft open
    #[arg(long = "self-test", conflicts_with_all = ["live", "once"])]
    self_test: bool,

    /// Initial panel filter
    #[arg(long, value_enum, default_value_t = CliView::All)]
    view: CliView,

    /// Show cached structures/containers beyond render distance by default
    #[arg(long = "all-cached")]
    all_cached: bool,

    /// Show all chests in range (default)
    #[arg(long = "all-chests", conflicts_with_all = ["iron_only", "loot_only", "non_empty"])]
    all_chests: bool,

    /// Show only chests containing highlighted 18 target items or unopened loot
    #[arg(
        long = "iron-only",
        alias = "target-items",
        conflicts_with_all = ["all_chests", "loot_only", "non_empty"]
    )]
    iron_only: bool,

    /// Hide empty chests (show only populated / unopened loot chests)
    #[arg(long = "non-empty", conflicts_with_all = ["all_chests", "iron_only", "loot_only"])]
    non_empty: bool,

    /// Alias for hiding empty chests (--non-empty)
    #[arg(long = "loot-only", conflicts_with_all = ["all_chests", "iron_only", "non_empty"])]
    loot_only: bool,

    /// Optional player (X, Z) override if auto-detection is unavailable
    #[arg(long, num_args = 2, value_names = ["X", "Z"])]
    coords: Option<Vec<i32>>,

    /// Optional explicit PID of javaw.exe
    #[arg(long)]
    pid: Option<u32>,
}

fn write_u64(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

fn write_u32(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_i32(buf: &mut [u8], off: usize, val: i32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_f64(buf: &mut [u8], off: usize, val: f64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

fn build_synthetic_heap_snapshot() -> Result<(ScanSnapshot, JvmKlassCache), String> {
    let mock_base: usize = 0x2000_0000;
    // 4 MB synthetic heap: 2 MB active pseudorandom + objects, 2 MB pure 0x00 deadspace
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    for chunk in buf[..2 * 1024 * 1024].chunks_exact_mut(8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        chunk.copy_from_slice(&seed.to_le_bytes());
    }

    let mark_valid: u64 = 0x0000_0000_0000_0001;
    let mark_aged: u64 = 0x0000_0000_0000_0019;
    let klass_box: u32 = 0x2010_5550;
    let klass_player: u32 = 0x2010_5AA0;
    let klass_abilities: u32 = 0x2010_5CC0;
    let klass_vec3d: u32 = 0x2010_6110;
    let klass_blockpos: u32 = 0x2011_A4B0;
    let klass_blockbox: u32 = 0x2012_B8C0;
    let klass_be: u32 = 0x2013_1110;
    let klass_logic: u32 = 0x2014_2220;
    let klass_arr: u32 = 0x2015_3330;
    let klass_start: u32 = 0x2016_4440;
    let klass_tag: u32 = 0x2018_6660;
    let klass_str: u32 = 0x2018_7770;
    let klass_next: u32 = 0x2018_8880;

    let oop = |addr: usize| -> u32 { (addr >> 3) as u32 };
    let write_next_obj = |b: &mut [u8], off: usize| {
        write_u64(b, off, mark_valid);
        write_u32(b, off + 8, klass_next);
    };
    let write_java_str_base =
        |b: &mut [u8], base_addr: usize, str_off: usize, arr_off: usize, text: &str| {
            let raw: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            write_u64(b, arr_off, mark_aged);
            write_u32(b, arr_off + 8, klass_arr);
            write_i32(b, arr_off + 12, text.len() as i32);
            b[arr_off + 16..arr_off + 16 + raw.len()].copy_from_slice(&raw);
            let z_end = (arr_off + 16 + raw.len() + 8).min(b.len());
            b[arr_off + 16 + raw.len()..z_end].fill(0);
            write_u64(b, str_off, mark_aged);
            write_u32(b, str_off + 8, klass_str);
            write_u32(b, str_off + 12, oop(base_addr + arr_off));
        };
    let write_java_str = |b: &mut [u8], str_off: usize, arr_off: usize, text: &str| {
        write_java_str_base(b, mock_base, str_off, arr_off, text);
    };
    let write_blockpos = |b: &mut [u8], off: usize, mark: u64, x: i32, y: i32, z: i32| {
        write_u64(b, off, mark);
        write_u32(b, off + 8, klass_blockpos);
        write_i32(b, off + 12, x);
        write_i32(b, off + 16, y);
        write_i32(b, off + 20, z);
        write_next_obj(b, off + 24);
    };
    let write_blockbox = |b: &mut [u8], off: usize, mark: u64, vals: [i32; 6]| {
        write_u64(b, off, mark);
        write_u32(b, off + 8, klass_blockbox);
        for (i, &v) in vals.iter().enumerate() {
            write_i32(b, off + 12 + i * 4, v);
        }
        write_next_obj(b, off + 40);
    };

    // 1. Twin Player Boxes (+100) + Vec3d (+50) + PlayerEntity -> Box OOP calibration
    let px = 100.5_f64;
    let py = 64.0_f64;
    let pz = -200.5_f64;
    let half_w = PLAYER_BOX_WIDTH_F32 * 0.5;
    let write_box = |b: &mut [u8], off: usize, mark: u64, vals: [f64; 6]| {
        write_u64(b, off, mark);
        write_u32(b, off + 8, klass_box);
        write_u32(b, off + 12, 0);
        for (i, &v) in vals.iter().enumerate() {
            write_f64(b, off + 16 + i * 8, v);
        }
    };

    let client_box_off = 0x01_0000;
    let server_box_off = 0x01_2000;
    let vec3d_off = 0x01_4000;
    write_box(
        &mut buf,
        client_box_off,
        mark_valid,
        [px - half_w, py, pz - half_w, px + half_w, py + 1.8, pz + half_w],
    );
    write_box(
        &mut buf,
        server_box_off,
        mark_aged,
        [
            px - half_w + 0.01,
            py,
            pz - half_w,
            px + half_w + 0.01,
            py + 1.8,
            pz + half_w,
        ],
    );
    write_u64(&mut buf, vec3d_off, mark_valid);
    write_u32(&mut buf, vec3d_off + 8, klass_vec3d);
    write_u32(&mut buf, vec3d_off + 12, 0);
    write_f64(&mut buf, vec3d_off + 16, px);
    write_f64(&mut buf, vec3d_off + 24, py);
    write_f64(&mut buf, vec3d_off + 32, pz);

    // World -> RegistryKey -> Identifier("minecraft", "overworld") for live Dimension detection
    write_java_str(&mut buf, 0x01_5080, 0x01_5000, "overworld");
    buf[0x01_5100..0x01_5140].fill(0);
    write_u64(&mut buf, 0x01_5100, mark_aged);
    write_u32(&mut buf, 0x01_5108, klass_tag);
    write_u32(&mut buf, 0x01_510C, oop(mock_base + 0x17_0040));
    write_u32(&mut buf, 0x01_5110, oop(mock_base + 0x01_5080));
    buf[0x01_5200..0x01_5230].fill(0);
    write_u64(&mut buf, 0x01_5200, mark_aged);
    write_u32(&mut buf, 0x01_5208, klass_tag);
    write_u32(&mut buf, 0x01_520C, oop(mock_base + 0x01_5100));
    buf[0x01_5300..0x01_5330].fill(0);
    write_u64(&mut buf, 0x01_5300, mark_aged);
    write_u32(&mut buf, 0x01_5308, klass_tag);
    write_u32(&mut buf, 0x01_530C, oop(mock_base + 0x01_5200));

    // PlayerAbilities(flySpeed=0.05f, walkSpeed=0.1f) + Server PlayerEntity -> Box, Abilities & World
    buf[0x01_5800..0x01_5820].fill(0);
    write_u64(&mut buf, 0x01_5800, mark_aged);
    write_u32(&mut buf, 0x01_5808, klass_abilities);
    buf[0x01_580C..0x01_5810].copy_from_slice(&0.05_f32.to_le_bytes());
    buf[0x01_5810..0x01_5814].copy_from_slice(&0.1_f32.to_le_bytes());

    buf[0x01_6000..0x01_6030].fill(0);
    write_u64(&mut buf, 0x01_6000, mark_aged);
    write_u32(&mut buf, 0x01_6008, klass_player);
    write_u32(&mut buf, 0x01_600C, oop(mock_base + server_box_off));
    write_u32(&mut buf, 0x01_6010, oop(mock_base + vec3d_off));
    write_u32(&mut buf, 0x01_6014, oop(mock_base + 0x01_5800));
    write_u32(&mut buf, 0x01_6018, oop(mock_base + 0x01_5300));

    // Stale older-tick twin Player Boxes + Vec3d at (98.5, 64.0, -200.5) at HIGHER addresses
    // (0x02_4000 / 0x02_5000 / 0x02_6000) with NO PlayerEntity pointer -> live PlayerEntity must win!
    write_box(
        &mut buf,
        0x02_4000,
        mark_valid,
        [98.5 - half_w, py, -200.5 - half_w, 98.5 + half_w, py + 1.8, -200.5 + half_w],
    );
    write_box(
        &mut buf,
        0x02_5000,
        mark_aged,
        [98.5 - half_w, py, -200.5 - half_w, 98.5 + half_w, py + 1.8, -200.5 + half_w],
    );
    write_u64(&mut buf, 0x02_6000, mark_valid);
    write_u32(&mut buf, 0x02_6000 + 8, klass_vec3d);
    write_u32(&mut buf, 0x02_6000 + 12, 0);
    write_f64(&mut buf, 0x02_6000 + 16, 98.5);
    write_f64(&mut buf, 0x02_6000 + 24, py);
    write_f64(&mut buf, 0x02_6000 + 32, -200.5);

    // Decoy Blaze Boxes (0.6x1.8 twin pair at HIGHER addr 0x02_C000/0x02_E000, NO PlayerAbilities!)
    // + lone Blaze Box + 1.95F Zombie Box -> PlayerAbilities + Twin-Box must beat them all!
    write_box(
        &mut buf,
        0x02_8000,
        mark_valid,
        [150.5 - half_w, 64.0, -250.5 - half_w, 150.5 + half_w, 65.8, -250.5 + half_w],
    );
    write_box(
        &mut buf,
        0x02_A000,
        mark_valid,
        [105.5 - half_w, 64.0, -205.5 - half_w, 105.5 + half_w, 65.95, -205.5 + half_w],
    );
    write_box(
        &mut buf,
        0x02_C000,
        mark_valid,
        [-176.0 - half_w, 70.0, 180.0 - half_w, -176.0 + half_w, 71.8, 180.0 + half_w],
    );
    write_box(
        &mut buf,
        0x02_E000,
        mark_aged,
        [-176.0 - half_w, 70.0, 180.0 - half_w, -176.0 + half_w, 71.8, 180.0 + half_w],
    );

    // 2. Player-anchored BlockPos + SectionPos (1, 4, 1) noise
    write_blockpos(&mut buf, 0x03_0000, mark_valid, 100, 64, -201);
    write_blockpos(&mut buf, 0x03_6000, mark_valid, 1, 97, 0);
    write_blockpos(&mut buf, 0x03_6200, mark_valid, 16, 0, 0);
    write_blockpos(&mut buf, 0x03_6400, mark_valid, 1, 4, 1);
    let fake_sec_loot = b"\0minecraft:chests/simple_dungeon\0";
    buf[0x03_6500..0x03_6500 + fake_sec_loot.len()].copy_from_slice(fake_sec_loot);

    // 3. 1.16.1 MobSpawnerLogic layouts:
    //    - Blaze spawner at (110, 30, -190) using exact 1.16.1 forward order [4, 16, 6, 4, 800, 142, 200]
    write_java_str(&mut buf, 0x18_0100, 0x18_0000, "minecraft:blaze");
    write_u64(&mut buf, 0x18_0200, mark_aged);
    write_u32(&mut buf, 0x18_0208, klass_tag);
    write_u32(&mut buf, 0x18_020C, oop(mock_base + 0x18_0100));
    write_u64(&mut buf, 0x05_0000, mark_valid);
    write_u32(&mut buf, 0x05_0008, klass_logic);
    for (i, &v) in [4, 16, 6, 4, 800, 142, 200].iter().enumerate() {
        write_i32(&mut buf, 0x05_000C + i * 4, v);
    }
    write_u32(&mut buf, 0x05_0028, oop(mock_base + 0x18_0200));
    write_blockpos(&mut buf, 0x05_0400, mark_valid, 110, 30, -190);
    write_u64(&mut buf, 0x05_0500, mark_valid);
    write_u32(&mut buf, 0x05_0508, klass_be);
    write_u32(&mut buf, 0x05_050C, oop(mock_base + 0x05_0400));
    write_u32(&mut buf, 0x05_0510, oop(mock_base + 0x05_0000));

    // Separate G1GC/TLAB Region 2 (256 KB at 0x2400_0000) for newly placed Silverfish spawner & Old-Gen BiEntry
    let region2_base: usize = 0x2400_0000;
    let mut buf2 = vec![0u8; 256 * 1024];
    for chunk in buf2.chunks_exact_mut(8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        chunk.copy_from_slice(&seed.to_le_bytes());
    }

    //    - Newly placed Silverfish spawner at (125, 22, -180) in Region 2 using reverse layout [200, 95, 800, 4, 6, 16, 4]
    write_java_str_base(
        &mut buf2,
        region2_base,
        0x00_2100,
        0x00_2000,
        "minecraft:silverfish",
    );
    write_u64(&mut buf2, 0x00_4000, mark_valid);
    write_u32(&mut buf2, 0x00_4008, klass_logic);
    for (i, &v) in [200, 95, 800, 4, 6, 16, 4].iter().enumerate() {
        write_i32(&mut buf2, 0x00_400C + i * 4, v);
    }
    write_u32(&mut buf2, 0x00_4028, oop(region2_base + 0x00_2100));
    let mark_old_gen_age5: u64 = 0x0000_0000_0000_0029;
    write_blockpos(&mut buf2, 0x00_4400, mark_old_gen_age5, 125, 22, -180);
    write_u64(&mut buf2, 0x00_4500, mark_valid);
    write_u32(&mut buf2, 0x00_4508, klass_be);
    write_u32(&mut buf2, 0x00_450C, oop(region2_base + 0x00_4400));
    write_u32(&mut buf2, 0x00_4510, oop(region2_base + 0x00_4000));

    //    - Cross-region SimpleRegistry BiEntry(Identifier("minecraft", "obsidian"), Item Obsidian) in Region 2!
    write_java_str_base(&mut buf2, region2_base, 0x01_0040, 0x01_0000, "minecraft");
    write_java_str_base(&mut buf2, region2_base, 0x01_00C0, 0x01_0080, "obsidian");
    buf2[0x01_0100..0x01_0140].fill(0);
    write_u64(&mut buf2, 0x01_0100, mark_aged);
    write_u32(&mut buf2, 0x01_0108, klass_tag);
    write_u32(&mut buf2, 0x01_010C, oop(region2_base + 0x01_0040));
    write_u32(&mut buf2, 0x01_0110, oop(region2_base + 0x01_00C0));
    buf2[0x01_0240..0x01_0280].fill(0);
    write_u64(&mut buf2, 0x01_0240, mark_aged);
    write_u32(&mut buf2, 0x01_0248, klass_tag);
    write_u32(&mut buf2, 0x01_024C, oop(region2_base + 0x01_0100));
    write_u32(&mut buf2, 0x01_0250, oop(mock_base + 0x17_0200));

    //    - Skeleton spawner OOP-linked to "minecraft:skeleton" near stray "minecraft:blaze" -> MUST BE DISCARDED
    write_java_str(&mut buf, 0x18_2100, 0x18_2000, "minecraft:skeleton");
    write_u64(&mut buf, 0x06_0000, mark_valid);
    write_u32(&mut buf, 0x06_0008, klass_logic);
    for (i, &v) in [4, 16, 6, 4, 800, 400, 200].iter().enumerate() {
        write_i32(&mut buf, 0x06_000C + i * 4, v);
    }
    write_u32(&mut buf, 0x06_0028, oop(mock_base + 0x18_2100));
    let stray_blaze = b"\0minecraft:blaze\0";
    buf[0x06_0100..0x06_0100 + stray_blaze.len()].copy_from_slice(stray_blaze);
    write_blockpos(&mut buf, 0x06_0400, mark_valid, 108, 40, -195);
    write_u64(&mut buf, 0x06_0500, mark_valid);
    write_u32(&mut buf, 0x06_0508, klass_be);
    write_u32(&mut buf, 0x06_050C, oop(mock_base + 0x06_0400));
    write_u32(&mut buf, 0x06_0510, oop(mock_base + 0x06_0000));

    // 4. Chests:
    //    - Twin Client (empty Object[27]) + Server (DefaultedList -> Arrays$ArrayList -> Object[27])
    //      holding 32 + 32 Obsidian (resolved via cross-region SimpleRegistry BiEntry + Identifier("minecraft","obsidian")),
    //      8 Iron Ingot (via translationKey "item.minecraft.iron_ingot"), and 5 String ("item.minecraft.string") at (104, 63, -205)
    write_java_str(&mut buf, 0x17_0040, 0x17_0000, "minecraft");

    // Zero Item Obsidian so random fields don't accidentally match regexes (BiEntry lives in Region 2)
    buf[0x17_0200..0x17_0280].fill(0);
    write_u64(&mut buf, 0x17_0200, mark_aged);
    write_u32(&mut buf, 0x17_0208, klass_tag);

    buf[0x17_0300..0x17_0380].fill(0);
    write_u64(&mut buf, 0x17_0300, mark_aged);
    write_u32(&mut buf, 0x17_0308, klass_tag);
    write_i32(&mut buf, 0x17_030C, 32);
    write_u32(&mut buf, 0x17_0310, oop(mock_base + 0x17_0200)); // Stack 1: 32x Obsidian
    write_u64(&mut buf, 0x17_0340, mark_aged);
    write_u32(&mut buf, 0x17_0348, klass_tag);
    write_i32(&mut buf, 0x17_034C, 32);
    write_u32(&mut buf, 0x17_0350, oop(mock_base + 0x17_0200)); // Stack 2: 32x Obsidian

    write_java_str(&mut buf, 0x17_0500, 0x17_0400, "item.minecraft.iron_ingot");
    buf[0x17_0600..0x17_0740].fill(0);
    write_u64(&mut buf, 0x17_0600, mark_aged);
    write_u32(&mut buf, 0x17_0608, klass_tag);
    write_u32(&mut buf, 0x17_060C, oop(mock_base + 0x17_0500)); // Item Iron Ingot
    write_u64(&mut buf, 0x17_0700, mark_aged);
    write_u32(&mut buf, 0x17_0708, klass_tag);
    write_i32(&mut buf, 0x17_070C, 8);
    write_u32(&mut buf, 0x17_0710, oop(mock_base + 0x17_0600)); // Stack 3: 8x Iron Ingot

    write_java_str(&mut buf, 0x17_0900, 0x17_0800, "item.minecraft.string");
    buf[0x17_0A00..0x17_0B40].fill(0);
    write_u64(&mut buf, 0x17_0A00, mark_aged);
    write_u32(&mut buf, 0x17_0A08, klass_tag);
    write_u32(&mut buf, 0x17_0A0C, oop(mock_base + 0x17_0900)); // Item String
    write_u64(&mut buf, 0x17_0B00, mark_aged);
    write_u32(&mut buf, 0x17_0B08, klass_tag);
    write_i32(&mut buf, 0x17_0B0C, 5);
    write_u32(&mut buf, 0x17_0B10, oop(mock_base + 0x17_0A00)); // Stack 4: 5x String

    let shared_chest_pos = 0x07_0000;
    write_blockpos(&mut buf, shared_chest_pos, mark_valid, 104, 63, -205);

    // Client empty ChestBlockEntity + Object[27] appearing FIRST in memory
    let cli_arr_off = 0x07_0080;
    write_u64(&mut buf, cli_arr_off, mark_valid);
    write_u32(&mut buf, cli_arr_off + 8, klass_arr);
    write_i32(&mut buf, cli_arr_off + 12, 27);
    for slot in 0..27 {
        write_u32(&mut buf, cli_arr_off + 16 + slot * 4, 0);
    }
    write_u64(&mut buf, 0x07_0140, mark_valid);
    write_u32(&mut buf, 0x07_0148, klass_be);
    write_u32(&mut buf, 0x07_014C, oop(mock_base + shared_chest_pos));
    write_u32(&mut buf, 0x07_0150, oop(mock_base + cli_arr_off));

    // Server populated ChestBlockEntity -> DefaultedList -> Arrays$ArrayList -> Object[27]
    let srv_arr_off = 0x07_0200;
    write_u64(&mut buf, srv_arr_off, mark_valid);
    write_u32(&mut buf, srv_arr_off + 8, klass_arr);
    write_i32(&mut buf, srv_arr_off + 12, 27);
    for slot in 0..27 {
        write_u32(&mut buf, srv_arr_off + 16 + slot * 4, 0);
    }
    write_u32(&mut buf, srv_arr_off + 16, oop(mock_base + 0x17_0300));
    write_u32(&mut buf, srv_arr_off + 20, oop(mock_base + 0x17_0340));
    write_u32(&mut buf, srv_arr_off + 24, oop(mock_base + 0x17_0700));
    write_u32(&mut buf, srv_arr_off + 28, oop(mock_base + 0x17_0B00));
    let array_list_off = 0x07_02A0;
    write_u64(&mut buf, array_list_off, mark_valid);
    write_u32(&mut buf, array_list_off + 8, klass_tag);
    write_u32(&mut buf, array_list_off + 12, oop(mock_base + srv_arr_off));
    let def_list_off = 0x07_02C0;
    write_u64(&mut buf, def_list_off, mark_valid);
    write_u32(&mut buf, def_list_off + 8, klass_tag);
    write_u32(&mut buf, def_list_off + 12, oop(mock_base + array_list_off));
    write_u64(&mut buf, 0x07_0300, mark_valid);
    write_u32(&mut buf, 0x07_0308, klass_be);
    write_u32(&mut buf, 0x07_030C, oop(mock_base + shared_chest_pos));
    write_u32(&mut buf, 0x07_0310, oop(mock_base + def_list_off));

    //    - Unopened Village Weaponsmith chest at (112, 64, -190) via split Identifier(minecraft, chests/village/village_weaponsmith)
    write_java_str(&mut buf, 0x17_1080, 0x17_1000, "chests/village/village_weaponsmith");
    buf[0x17_1100..0x17_1140].fill(0);
    write_u64(&mut buf, 0x17_1100, mark_aged);
    write_u32(&mut buf, 0x17_1108, klass_tag);
    write_u32(&mut buf, 0x17_110C, oop(mock_base + 0x17_0040));
    write_u32(&mut buf, 0x17_1110, oop(mock_base + 0x17_1080));
    let ws_pos = 0x07_8000;
    write_blockpos(&mut buf, ws_pos, mark_valid, 112, 64, -190);
    buf[0x07_8100..0x07_8140].fill(0);
    write_u64(&mut buf, 0x07_8100, mark_valid);
    write_u32(&mut buf, 0x07_8108, klass_be);
    write_u32(&mut buf, 0x07_810C, oop(mock_base + ws_pos));
    write_u32(&mut buf, 0x07_8110, oop(mock_base + 0x17_1100));

    //    - Cobblestone-only chest at (95, 64, -195) -> MUST BE EXCLUDED (0 target items)
    write_java_str(&mut buf, 0x17_2100, 0x17_2000, "block.minecraft.cobblestone");
    buf[0x17_2200..0x17_2340].fill(0);
    write_u64(&mut buf, 0x17_2200, mark_aged);
    write_u32(&mut buf, 0x17_2208, klass_tag);
    write_u32(&mut buf, 0x17_220C, oop(mock_base + 0x17_2100)); // Item Cobblestone
    write_u64(&mut buf, 0x17_2300, mark_aged);
    write_u32(&mut buf, 0x17_2308, klass_tag);
    write_i32(&mut buf, 0x17_230C, 32);
    write_u32(&mut buf, 0x17_2310, oop(mock_base + 0x17_2200)); // 32x Cobblestone Stack
    let cobble_pos = 0x08_0000;
    write_blockpos(&mut buf, cobble_pos, mark_valid, 95, 64, -195);
    let cobble_arr_off = 0x08_0080;
    write_u64(&mut buf, cobble_arr_off, mark_valid);
    write_u32(&mut buf, cobble_arr_off + 8, klass_arr);
    write_i32(&mut buf, cobble_arr_off + 12, 27);
    for slot in 0..27 {
        write_u32(&mut buf, cobble_arr_off + 16 + slot * 4, 0);
    }
    write_u32(&mut buf, cobble_arr_off + 16, oop(mock_base + 0x17_2300));
    buf[0x08_0140..0x08_0180].fill(0);
    write_u64(&mut buf, 0x08_0140, mark_valid);
    write_u32(&mut buf, 0x08_0148, klass_be);
    write_u32(&mut buf, 0x08_014C, oop(mock_base + cobble_pos));
    write_u32(&mut buf, 0x08_0150, oop(mock_base + cobble_arr_off));

    //    - Empty ChestBlockEntity at (93, 64, -195) -> MUST BE EXCLUDED
    let empty_pos = 0x08_2000;
    write_blockpos(&mut buf, empty_pos, mark_valid, 93, 64, -195);
    let empty_arr_off = 0x08_2080;
    write_u64(&mut buf, empty_arr_off, mark_valid);
    write_u32(&mut buf, empty_arr_off + 8, klass_arr);
    write_i32(&mut buf, empty_arr_off + 12, 27);
    for slot in 0..27 {
        write_u32(&mut buf, empty_arr_off + 16 + slot * 4, 0);
    }
    buf[0x08_2140..0x08_2180].fill(0);
    write_u64(&mut buf, 0x08_2140, mark_valid);
    write_u32(&mut buf, 0x08_2148, klass_be);
    write_u32(&mut buf, 0x08_214C, oop(mock_base + empty_pos));
    write_u32(&mut buf, 0x08_2150, oop(mock_base + empty_arr_off));

    //    - BlockItem Chest at (106, 63, -205): BlockItem(Obsidian, translationKey=0, block_oop->Block("block.minecraft.obsidian"))
    //      holding 64x Obsidian + 12x Dirt -> MUST display strictly "Chest: 64x Obsidian" (omitting Dirt!)
    write_java_str(&mut buf, 0x17_3040, 0x17_3000, "block.minecraft.obsidian");
    buf[0x17_3100..0x17_3140].fill(0);
    write_u64(&mut buf, 0x17_3100, mark_aged); // net.minecraft.block.Block
    write_u32(&mut buf, 0x17_3108, klass_tag);
    write_u32(&mut buf, 0x17_3110, oop(mock_base + 0x17_3040));

    buf[0x17_3200..0x17_3230].fill(0);
    write_u64(&mut buf, 0x17_3200, mark_aged); // net.minecraft.item.BlockItem (translationKey = 0 at +12!)
    write_u32(&mut buf, 0x17_3208, klass_tag);
    write_u32(&mut buf, 0x17_3214, oop(mock_base + 0x17_3100));

    write_java_str(&mut buf, 0x17_3340, 0x17_3300, "block.minecraft.dirt");
    buf[0x17_3400..0x17_3440].fill(0);
    write_u64(&mut buf, 0x17_3400, mark_aged);
    write_u32(&mut buf, 0x17_3408, klass_tag);
    write_u32(&mut buf, 0x17_340C, oop(mock_base + 0x17_3340));

    buf[0x17_3500..0x17_3580].fill(0);
    write_u64(&mut buf, 0x17_3500, mark_aged);
    write_u32(&mut buf, 0x17_3508, klass_tag);
    write_i32(&mut buf, 0x17_350C, 64);
    write_u32(&mut buf, 0x17_3510, oop(mock_base + 0x17_3200)); // 64x BlockItem Obsidian
    write_u64(&mut buf, 0x17_3540, mark_aged);
    write_u32(&mut buf, 0x17_3548, klass_tag);
    write_i32(&mut buf, 0x17_354C, 12);
    write_u32(&mut buf, 0x17_3550, oop(mock_base + 0x17_3400)); // 12x Dirt

    let bi_pos = 0x08_4000;
    write_blockpos(&mut buf, bi_pos, mark_valid, 106, 63, -205);
    let bi_arr_off = 0x08_4080;
    write_u64(&mut buf, bi_arr_off, mark_valid);
    write_u32(&mut buf, bi_arr_off + 8, klass_arr);
    write_i32(&mut buf, bi_arr_off + 12, 27);
    for slot in 0..27 {
        write_u32(&mut buf, bi_arr_off + 16 + slot * 4, 0);
    }
    write_u32(&mut buf, bi_arr_off + 16, oop(mock_base + 0x17_3500));
    write_u32(&mut buf, bi_arr_off + 20, oop(mock_base + 0x17_3540));
    buf[0x08_4140..0x08_4180].fill(0);
    write_u64(&mut buf, 0x08_4140, mark_valid);
    write_u32(&mut buf, 0x08_4148, klass_be);
    write_u32(&mut buf, 0x08_414C, oop(mock_base + bi_pos));
    write_u32(&mut buf, 0x08_4150, oop(mock_base + bi_arr_off));

    //    - Unowned proximity-only Object[27] near BlockPos(114, 65, -202) (NO BlockEntity OOP) -> MUST BE EXCLUDED
    write_java_str(&mut buf, 0x17_2900, 0x17_2800, "item.minecraft.golden_carrot");
    buf[0x17_2A00..0x17_2B40].fill(0);
    write_u64(&mut buf, 0x17_2A00, mark_aged);
    write_u32(&mut buf, 0x17_2A08, klass_tag);
    write_u32(&mut buf, 0x17_2A0C, oop(mock_base + 0x17_2900));
    write_u64(&mut buf, 0x17_2B00, mark_aged);
    write_u32(&mut buf, 0x17_2B08, klass_tag);
    write_i32(&mut buf, 0x17_2B0C, 4);
    write_u32(&mut buf, 0x17_2B10, oop(mock_base + 0x17_2A00));
    let unowned_pos = 0x08_8000;
    write_blockpos(&mut buf, unowned_pos, mark_valid, 114, 65, -202);
    let unowned_arr_off = 0x08_8100;
    buf[unowned_arr_off..unowned_arr_off + 128].fill(0);
    write_u64(&mut buf, unowned_arr_off, mark_valid);
    write_u32(&mut buf, unowned_arr_off + 8, klass_arr);
    write_i32(&mut buf, unowned_arr_off + 12, 27);
    write_u32(&mut buf, unowned_arr_off + 16, oop(mock_base + 0x17_2B00));

    // 5. Structures: Village (Y=70, meeting_point -20,70,-210) + Mineshaft (Y=15) + Outpost + Fortress
    write_java_str(&mut buf, 0x19_0100, 0x19_0000, "village/plains/town_centers/plains_meeting_point_1");
    write_u64(&mut buf, 0x19_0200, mark_aged);
    write_u32(&mut buf, 0x19_0208, klass_tag);
    write_u32(&mut buf, 0x19_020C, oop(mock_base + 0x19_0100));

    let vil_core_bb = 0x0A_0000;
    write_blockbox(&mut buf, vil_core_bb, mark_aged, [-28, 70, -218, -12, 82, -202]);
    write_u64(&mut buf, 0x0A_0100, mark_aged);
    write_u32(&mut buf, 0x0A_0108, klass_start);
    write_u32(&mut buf, 0x0A_010C, oop(mock_base + vil_core_bb));
    write_u32(&mut buf, 0x0A_0110, oop(mock_base + 0x19_0200));
    write_blockbox(&mut buf, 0x0A_0400, mark_aged, [-5, 70, -210, 7, 78, -198]);
    write_blockbox(&mut buf, 0x0A_0600, mark_aged, [-20, 69, -200, 30, 71, -197]);

    // Underground 156x175m Mineshaft at Y=29 with ONLY a stray minecraft:fortress nearby (no mineshaft string)
    // MUST still be labeled "Mineshaft" in Overworld and never "Nether Fortress"!
    write_blockbox(&mut buf, 0x0A_4000, mark_aged, [-58, 29, -238, 98, 44, -63]);
    let stray_fort = b"\0minecraft:fortress\0";
    let stray_outpost = b"\0minecraft:pillager_outpost\0";
    buf[0x0A_4100..0x0A_4100 + stray_fort.len()].copy_from_slice(stray_fort);
    buf[0x0A_4140..0x0A_4140 + stray_outpost.len()].copy_from_slice(stray_outpost);

    write_blockbox(&mut buf, 0x0B_0200, mark_aged, [208, 65, -212, 232, 95, -188]);
    write_blockbox(&mut buf, 0x0B_0400, mark_aged, [256, 64, -202, 260, 68, -198]);
    buf[0x0B_0300..0x0B_0300 + stray_outpost.len()].copy_from_slice(stray_outpost);

    write_blockbox(&mut buf, 0x09_0200, mark_aged, [174, 65, -226, 186, 73, -214]);
    let rp_s = b"\0minecraft:ruined_portal\0";
    buf[0x09_0300..0x09_0300 + rp_s.len()].copy_from_slice(rp_s);

    write_blockbox(&mut buf, 0x0C_0200, mark_valid, [280, 48, -220, 320, 72, -180]);
    let fort_s = b"\0minecraft:fortress\0";
    buf[0x0C_0100..0x0C_0100 + fort_s.len()].copy_from_slice(fort_s);

    //    - Desert Temple loot chest at (60, 53, -160) via ChestBlockEntity + Identifier(minecraft, chests/desert_pyramid)
    write_java_str(&mut buf, 0x09_3E80, 0x09_3E00, "chests/desert_pyramid");
    buf[0x09_3F00..0x09_3F40].fill(0);
    write_u64(&mut buf, 0x09_3F00, mark_aged);
    write_u32(&mut buf, 0x09_3F08, klass_tag);
    write_u32(&mut buf, 0x09_3F0C, oop(mock_base + 0x17_0040));
    write_u32(&mut buf, 0x09_3F10, oop(mock_base + 0x09_3E80));
    let dt_pos = 0x09_4000;
    write_blockpos(&mut buf, dt_pos, mark_valid, 60, 53, -160);
    buf[0x09_4100..0x09_4140].fill(0);
    write_u64(&mut buf, 0x09_4100, mark_valid);
    write_u32(&mut buf, 0x09_4108, klass_be);
    write_u32(&mut buf, 0x09_410C, oop(mock_base + dt_pos));
    write_u32(&mut buf, 0x09_4110, oop(mock_base + 0x09_3F00));

    //    - 20x20m structure at [50, 71, -170, 70, 91, -150] with stray minecraft:pillager_outpost inline
    //      that MUST be labeled "Desert Temple" via loot-chest correlation!
    write_blockbox(&mut buf, 0x09_8000, mark_aged, [50, 71, -170, 70, 91, -150]);
    buf[0x09_8100..0x09_8100 + stray_outpost.len()].copy_from_slice(stray_outpost);

    let (mut active_chunks, trimmed_bytes) = trim_zero_deadspace(mock_base, &buf);
    if trimmed_bytes != 2 * 1024 * 1024 {
        return Err(format!("Expected 2 MB deadspace trimmed, got {trimmed_bytes}"));
    }
    let (r2_chunks, _) = trim_zero_deadspace(region2_base, &buf2);
    active_chunks.extend(r2_chunks);

    let reader = |addr: usize, size: usize| -> Option<Vec<u8>> {
        if let Some(start) = addr.checked_sub(mock_base) {
            if start < buf.len() {
                let end = (start + size).min(buf.len());
                return Some(buf[start..end].to_vec());
            }
        }
        if let Some(start) = addr.checked_sub(region2_base) {
            if start < buf2.len() {
                let end = (start + size).min(buf2.len());
                return Some(buf2[start..end].to_vec());
            }
        }
        None
    };

    let spans = [(mock_base, buf.len()), (region2_base, buf2.len())];
    let mut cache = JvmKlassCache {
        pid: Some(99999),
        ..Default::default()
    };

    let snap = run_world_scan(
        &active_chunks,
        &reader,
        &spans,
        99999,
        12,
        12 * 16,
        &mut cache,
        trimmed_bytes,
        None,
    );

    if snap.elapsed_sec >= 1.5 {
        return Err(format!("Self-test scan too slow: {:.3}s", snap.elapsed_sec));
    }
    let cal_cfg = cache
        .oop_cfg
        .ok_or_else(|| "OOP calibration failed".to_string())?;
    if cal_cfg.heap_base != 0 || cal_cfg.shift != 3 {
        return Err(format!("Expected (heap_base=0, shift=3), got {cal_cfg:?}"));
    }
    if !cache.item_registry.values().any(|v| v == "obsidian") {
        return Err(format!(
            "Expected PID-cached item_registry to contain obsidian: {:?}",
            cache.item_registry
        ));
    }

    // Verify fast second-pass rescan using PID-cached item_registry & heuristics
    let snap2 = run_world_scan(
        &active_chunks,
        &reader,
        &spans,
        99999,
        12,
        12 * 16,
        &mut cache,
        trimmed_bytes,
        None,
    );
    if snap2.elapsed_sec >= 1.5 {
        return Err(format!("Cached rescan too slow: {:.3}s", snap2.elapsed_sec));
    }

    let player = snap
        .player
        .as_ref()
        .ok_or_else(|| "Player detection failed".to_string())?;
    if (player.x - 100.5).abs() >= 0.02 || (player.z + 200.5).abs() >= 0.02 {
        return Err(format!("Unexpected player lock: {player:?}"));
    }

    let sp_summary: Vec<(&str, i32, i32, i32)> = snap
        .spawners
        .iter()
        .map(|s| (s.mob_type.as_str(), s.x, s.y, s.z))
        .collect();
    if sp_summary != vec![("Blaze", 110, 30, -190), ("Silverfish", 125, 22, -180)] {
        return Err(format!("Unexpected spawners: {sp_summary:?}"));
    }

    if snap.dimension != Dimension::Overworld {
        return Err(format!("Expected Overworld dimension on Scan 1, got {:?}", snap.dimension));
    }

    let (_all_sp, all_st, all_ch) = filter_snapshot(&snap, false, ChestFilter::All);
    let (_ren_sp, ren_st, ren_ch) = filter_snapshot(&snap, true, ChestFilter::All);
    let (_tg_sp, _tg_st, tgt_ch) = filter_snapshot(&snap, true, ChestFilter::TargetItems);
    let (_ne_sp, _ne_st, ne_ch) = filter_snapshot(&snap, true, ChestFilter::NonEmpty);

    if ren_st.len() != 5 || all_st.len() != 5 {
        return Err(format!(
            "Expected 5 in-range and 5 total Overworld structures (Nether Fortress excluded), got ren={}, all={}",
            ren_st.len(),
            all_st.len()
        ));
    }
    if all_st.iter().any(|s| s.structure_type == "Nether Fortress") {
        return Err(format!("Nether Fortress leaked into Overworld scan: {all_st:?}"));
    }
    let dt = ren_st
        .iter()
        .find(|s| s.center_x == 60 && s.center_z == -160)
        .ok_or_else(|| format!("Missing Desert Temple at (60, *, -160): {ren_st:?}"))?;
    if dt.structure_type != "Desert Temple" {
        return Err(format!("Expected Desert Temple at (60, *, -160), got: {dt:?}"));
    }
    let ms = ren_st
        .iter()
        .find(|s| s.center_x == 20 && s.center_z == -151)
        .ok_or_else(|| format!("Missing Mineshaft at (20, 37, -151): {ren_st:?}"))?;
    if ms.structure_type != "Mineshaft" || ms.span_str != "156×175m" {
        return Err(format!("Expected Mineshaft (156×175m) at (20, 37, -151), got: {ms:?}"));
    }
    let vil = ren_st
        .iter()
        .find(|s| s.structure_type == "Village")
        .ok_or_else(|| "Missing Village".to_string())?;
    if (vil.center_x, vil.center_y, vil.center_z) != (-20, 70, -210) {
        return Err(format!("Unexpected Village center: {vil:?}"));
    }

    if all_ch.iter().any(|c| c.x as i32 == 1 && c.y == 4 && c.z as i32 == 1) {
        return Err("SectionPos (1, 4, 1) leaked into chests".to_string());
    }
    if ren_ch.len() != 4 || tgt_ch.len() != 4 || ne_ch.len() != 4 {
        return Err(format!(
            "Unexpected chest counts: all={}, target={}, non_empty={} ({ren_ch:?})",
            ren_ch.len(),
            tgt_ch.len(),
            ne_ch.len()
        ));
    }
    if ren_ch.iter().any(|c| {
        c.label.contains("Dirt")
            || c.label.contains("Cobblestone")
            || c.label.contains("Empty")
            || c.label.contains("Golden Carrot")
            || c.x as i32 == 93
            || c.x as i32 == 95
            || c.x as i32 == 114
    }) {
        return Err(format!(
            "Excluded empty / non-target / unowned chest leaked into output: {ren_ch:?}"
        ));
    }
    let pop_chest = tgt_ch
        .iter()
        .find(|c| c.x as i32 == 104)
        .ok_or_else(|| "Missing Layer 1 chest at (104, 63, -205)".to_string())?;
    if pop_chest.label != "Chest: 8x Iron Ingot, 64x Obsidian, 5x String"
        || !pop_chest.has_target_item
    {
        return Err(format!("Unexpected Layer 1 label: {pop_chest:?}"));
    }
    let bi_chest = tgt_ch
        .iter()
        .find(|c| c.x as i32 == 106)
        .ok_or_else(|| "Missing BlockItem chest at (106, 63, -205)".to_string())?;
    if bi_chest.label != "Chest: 64x Obsidian" || !bi_chest.has_target_item {
        return Err(format!("Unexpected BlockItem chest label: {bi_chest:?}"));
    }
    let ws_chest = tgt_ch
        .iter()
        .find(|c| c.x as i32 == 112)
        .ok_or_else(|| "Missing unopened Weaponsmith chest".to_string())?;
    if ws_chest.label != "Unopened Chest (Village Weaponsmith)" || !ws_chest.is_loot {
        return Err(format!("Unexpected Weaponsmith label: {ws_chest:?}"));
    }
    let dt_chest = tgt_ch
        .iter()
        .find(|c| c.x as i32 == 60)
        .ok_or_else(|| "Missing Desert Temple chest at (60, 53, -160)".to_string())?;
    if dt_chest.label != "Unopened Chest (Desert Temple)" || !dt_chest.is_loot {
        return Err(format!("Unexpected Desert Temple chest label: {dt_chest:?}"));
    }

    Ok((snap, cache))
}

fn verify_multimc_peb_resolution() -> Result<(), String> {
    let launcher_gui = ProcessInfo {
        pid: 1001,
        exe_name: "java.exe".to_string(),
        window_title: "MultiMC 5".to_string(),
        working_set_bytes: 250 * 1024 * 1024,
        command_line: "-jar MultiMC.jar".to_string(),
        cwd: None,
    };
    let helper_jvm = ProcessInfo {
        pid: 1002,
        exe_name: "javaw.exe".to_string(),
        window_title: String::new(),
        working_set_bytes: 180 * 1024 * 1024,
        command_line: "net.fabricmc.loader 1.16.1".to_string(),
        cwd: None,
    };
    let active_client = ProcessInfo {
        pid: 1003,
        exe_name: "java.exe".to_string(),
        window_title: "Minecraft* 1.16.1".to_string(),
        working_set_bytes: MIN_GAME_WORKING_SET + 1_200 * 1024 * 1024,
        command_line: r#""C:\Java\jdk-17\bin\java.exe" -Djava.library.path=C:\MultiMC\instances\1.16.1-RSG\natives -cp ... org.multimc.EntryPoint"#.to_string(),
        cwd: Some(std::path::PathBuf::from(r"C:\MultiMC\instances\1.16.1-RSG\.minecraft")),
    };
    let picked = select_minecraft_candidate(vec![launcher_gui, helper_jvm, active_client])
        .ok_or_else(|| "select_minecraft_candidate returned None".to_string())?;
    if picked.pid != 1003 {
        return Err(format!("Expected MultiMC client PID 1003, got {}", picked.pid));
    }

    // Synthetic x64 PEB -> ProcessParameters (+0x20) -> CurrentDirectory.DosPath (+0x38) & CommandLine (+0x70)
    let mut mem = vec![0u8; 0x8000];
    let peb_addr: usize = 0x1000;
    let params_addr: usize = 0x2000;
    let cwd_buf_addr: usize = 0x3000;
    let cmd_buf_addr: usize = 0x4000;
    let cwd_text = r"C:\MultiMC\instances\1.16.1-RSG\.minecraft\";
    let cmd_text = r#""C:\Program Files\Eclipse Adoptium\jdk-17\bin\javaw.exe" -Djava.library.path=C:\MultiMC\instances\1.16.1-RSG\natives org.multimc.EntryPoint"#;

    let write_utf16_at = |buf: &mut [u8], off: usize, s: &str| -> u16 {
        let mut idx = off;
        let units: Vec<u16> = s.encode_utf16().collect();
        for u in &units {
            buf[idx..idx + 2].copy_from_slice(&u.to_le_bytes());
            idx += 2;
        }
        (units.len() * 2) as u16
    };

    write_u64(&mut mem, peb_addr + PEB_PROCESS_PARAMETERS_OFFSET, params_addr as u64);
    let cwd_len = write_utf16_at(&mut mem, cwd_buf_addr, cwd_text);
    mem[params_addr + RUPP_CURRENT_DIRECTORY_OFFSET..params_addr + RUPP_CURRENT_DIRECTORY_OFFSET + 2]
        .copy_from_slice(&cwd_len.to_le_bytes());
    write_u64(&mut mem, params_addr + RUPP_CURRENT_DIRECTORY_OFFSET + 8, cwd_buf_addr as u64);

    let cmd_len = write_utf16_at(&mut mem, cmd_buf_addr, cmd_text);
    mem[params_addr + RUPP_COMMAND_LINE_OFFSET..params_addr + RUPP_COMMAND_LINE_OFFSET + 2]
        .copy_from_slice(&cmd_len.to_le_bytes());
    write_u64(&mut mem, params_addr + RUPP_COMMAND_LINE_OFFSET + 8, cmd_buf_addr as u64);

    let peb_reader = |addr: usize, size: usize| -> Option<Vec<u8>> {
        if addr + size <= mem.len() {
            Some(mem[addr..addr + size].to_vec())
        } else {
            None
        }
    };
    let peb_strings = read_peb_strings_with(&peb_reader, peb_addr)
        .ok_or_else(|| "Failed to parse synthetic x64 PEB strings".to_string())?;
    let peb_cwd = peb_strings
        .cwd
        .as_deref()
        .ok_or_else(|| "Missing PEB CWD".to_string())?;
    if peb_cwd != std::path::Path::new(r"C:\MultiMC\instances\1.16.1-RSG\.minecraft") {
        return Err(format!("Unexpected PEB CWD: {peb_cwd:?}"));
    }

    let res_cwd = resolve_game_dir_with(
        cmd_text,
        Some(peb_cwd),
        Some(std::path::Path::new(r"C:\Users\Test\AppData\Roaming")),
        |d| d == std::path::Path::new(r"C:\MultiMC\instances\1.16.1-RSG\.minecraft"),
        |_| true,
    );
    if res_cwd.source != GameDirSource::ProcessCwd
        || res_cwd.dir != std::path::Path::new(r"C:\MultiMC\instances\1.16.1-RSG\.minecraft")
    {
        return Err(format!("Unexpected PEB CWD resolution: {res_cwd:?}"));
    }
    if instance_label_for(&res_cwd.dir) != "1.16.1-RSG" {
        return Err(format!(
            "Expected instance label '1.16.1-RSG', got '{}'",
            instance_label_for(&res_cwd.dir)
        ));
    }

    let res_natives = resolve_game_dir_with(
        cmd_text,
        None,
        Some(std::path::Path::new(r"C:\Users\Test\AppData\Roaming")),
        |d| d == std::path::Path::new(r"C:\MultiMC\instances\1.16.1-RSG\.minecraft"),
        |_| false,
    );
    if res_natives.source != GameDirSource::NativesParent
        || res_natives.dir != std::path::Path::new(r"C:\MultiMC\instances\1.16.1-RSG\.minecraft")
    {
        return Err(format!("Unexpected natives parent resolution: {res_natives:?}"));
    }

    let tmp_dir = std::env::temp_dir().join("mc_mem_selftest_multimc_1_16_1");
    let _ = std::fs::create_dir_all(&tmp_dir);
    let write_res = std::fs::write(tmp_dir.join("options.txt"), "fov:0.5\nrenderDistance:16\n");
    let rd = if write_res.is_ok() {
        read_render_distance_from_dir(&tmp_dir)
    } else {
        (0, 0)
    };
    let _ = std::fs::remove_dir_all(&tmp_dir);
    if rd != (16, 256) {
        return Err(format!("Expected options.txt renderDistance (16, 256), got {rd:?}"));
    }
    Ok(())
}

fn verify_java17_high_klass_and_seedqueue() -> Result<ScanSnapshot, String> {
    // Java 17/21 unlocked (tag 01), Java 8 biased (tag 101), lightweight stack-locked (tag 00), high narrowKlass
    for &(mark, klass) in &[
        (0x0000_0000_0000_0001u64, 0x8012_3450u32),
        (0x0000_0000_0000_0019u64, 0xF000_1234u32),
        (0x0000_0000_0000_0005u64, 0x8000_0100u32),
        (0x0000_00D4_1234_5600u64, 0x9ABC_DEF0u32),
    ] {
        if !is_valid_hotspot_header(mark, klass) {
            return Err(format!("Rejected valid Java 17/21 header ({mark:#x}, {klass:#x})"));
        }
    }
    for &(mark, klass) in &[
        (0u64, 0x8012_3450u32),
        (u64::MAX, 0x8012_3450u32),
        (1u64, 0u32),
        (1u64, u32::MAX),
    ] {
        if is_valid_hotspot_header(mark, klass) {
            return Err(format!("Accepted invalid header ({mark:#x}, {klass:#x})"));
        }
    }

    let j17_heap_base: usize = 0x7_0000_0000;
    let j17_region: usize = 0x7_0040_0000;
    let mut buf = vec![0u8; 512 * 1024];
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    for chunk in buf[..448 * 1024].chunks_exact_mut(8) {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        chunk.copy_from_slice(&seed.to_le_bytes());
    }
    let mark_j17: u64 = 0x0000_0000_0000_0001;
    let mark_j17_aged: u64 = 0x0000_0000_0000_0019;

    // All narrowKlass >= 0x8000_0000 (Java 17/21 compressed class space)
    let k_box: u32 = 0x8010_5550;
    let k_player: u32 = 0x8010_5AA0;
    let k_abilities: u32 = 0x8010_5CC0;
    let k_vec3d: u32 = 0x8010_6110;
    let k_bp: u32 = 0x8011_A4B0;
    let k_bb: u32 = 0x8012_B8C0;
    let k_be: u32 = 0x8013_1110;
    let k_logic: u32 = 0x8014_2220;
    let k_arr: u32 = 0x8015_3330;
    let k_tag: u32 = 0x8018_6660;
    let k_str: u32 = 0x8018_7770;
    let k_next: u32 = 0x8018_8880;

    let oop17 = |off: usize| -> u32 { (((j17_region + off) - j17_heap_base) >> 3) as u32 };
    let write_next = |b: &mut [u8], off: usize| {
        write_u64(b, off, mark_j17);
        write_u32(b, off + 8, k_next);
    };
    let write_jstr = |b: &mut [u8], str_off: usize, arr_off: usize, text: &str| {
        let raw: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        b[arr_off..arr_off + 16 + raw.len() + 8].fill(0);
        write_u64(b, arr_off, mark_j17_aged);
        write_u32(b, arr_off + 8, k_arr);
        write_i32(b, arr_off + 12, text.len() as i32);
        b[arr_off + 16..arr_off + 16 + raw.len()].copy_from_slice(&raw);
        b[str_off..str_off + 24].fill(0);
        write_u64(b, str_off, mark_j17_aged);
        write_u32(b, str_off + 8, k_str);
        write_u32(b, str_off + 12, oop17(arr_off));
    };
    let write_bp = |b: &mut [u8], off: usize, x: i32, y: i32, z: i32| {
        write_u64(b, off, mark_j17);
        write_u32(b, off + 8, k_bp);
        write_i32(b, off + 12, x);
        write_i32(b, off + 16, y);
        write_i32(b, off + 20, z);
        write_next(b, off + 24);
    };
    let write_bb = |b: &mut [u8], off: usize, vals: [i32; 6]| {
        write_u64(b, off, mark_j17_aged);
        write_u32(b, off + 8, k_bb);
        for (i, &v) in vals.iter().enumerate() {
            write_i32(b, off + 12 + i * 4, v);
        }
        write_next(b, off + 40);
    };

    // Player @ (-200.5, 64.0, 150.5) anchored to PlayerEntity + PlayerAbilities + Vec3d
    let (px, py, pz) = (-200.5_f64, 64.0_f64, 150.5_f64);
    let hw = PLAYER_BOX_WIDTH_F32 * 0.5;
    for &(off, m) in &[(0x0200usize, mark_j17), (0x0400usize, mark_j17_aged)] {
        write_u64(&mut buf, off, m);
        write_u32(&mut buf, off + 8, k_box);
        for (i, &v) in [px - hw, py, pz - hw, px + hw, py + 1.8, pz + hw].iter().enumerate() {
            write_f64(&mut buf, off + 16 + i * 8, v);
        }
    }
    write_u64(&mut buf, 0x0600, mark_j17);
    write_u32(&mut buf, 0x0600 + 8, k_vec3d);
    write_f64(&mut buf, 0x0610, px);
    write_f64(&mut buf, 0x0618, py);
    write_f64(&mut buf, 0x0620, pz);

    buf[0x0800..0x0830].fill(0);
    write_u64(&mut buf, 0x0800, mark_j17);
    write_u32(&mut buf, 0x0800 + 8, k_abilities);
    buf[0x080C..0x0810].copy_from_slice(&0.05_f32.to_le_bytes());
    buf[0x0810..0x0814].copy_from_slice(&0.1_f32.to_le_bytes());

    buf[0x0A00..0x0A40].fill(0);
    write_u64(&mut buf, 0x0A00, mark_j17);
    write_u32(&mut buf, 0x0A00 + 8, k_player);
    write_u32(&mut buf, 0x0A0C, oop17(0x0400));
    write_u32(&mut buf, 0x0A10, oop17(0x0600));
    write_u32(&mut buf, 0x0A14, oop17(0x0800));
    write_bp(&mut buf, 0x0C00, -201, 64, 150);

    // Active Blaze Spawner @ (-190, 32, 160)
    write_jstr(&mut buf, 0x10_100, 0x10_000, "minecraft:blaze");
    buf[0x10_200..0x10_240].fill(0);
    write_u64(&mut buf, 0x10_200, mark_j17);
    write_u32(&mut buf, 0x10_208, k_logic);
    for (i, &v) in [4, 16, 6, 4, 800, 120, 200].iter().enumerate() {
        write_i32(&mut buf, 0x10_20C + i * 4, v);
    }
    write_u32(&mut buf, 0x10_228, oop17(0x10_100));
    write_bp(&mut buf, 0x10_400, -190, 32, 160);
    buf[0x10_500..0x10_530].fill(0);
    write_u64(&mut buf, 0x10_500, mark_j17);
    write_u32(&mut buf, 0x10_508, k_be);
    write_u32(&mut buf, 0x10_50C, oop17(0x10_400));
    write_u32(&mut buf, 0x10_510, oop17(0x10_200));

    // Active Chest @ (-195, 64, 155): 10x Obsidian + 2x Iron Ingot
    write_jstr(&mut buf, 0x20_100, 0x20_000, "block.minecraft.obsidian");
    buf[0x20_200..0x20_340].fill(0);
    write_u64(&mut buf, 0x20_200, mark_j17);
    write_u32(&mut buf, 0x20_208, k_tag);
    write_u32(&mut buf, 0x20_20C, oop17(0x20_100));
    write_u64(&mut buf, 0x20_300, mark_j17);
    write_u32(&mut buf, 0x20_308, k_tag);
    write_i32(&mut buf, 0x20_30C, 10);
    write_u32(&mut buf, 0x20_310, oop17(0x20_200));

    write_jstr(&mut buf, 0x20_500, 0x20_400, "item.minecraft.iron_ingot");
    buf[0x20_600..0x20_740].fill(0);
    write_u64(&mut buf, 0x20_600, mark_j17);
    write_u32(&mut buf, 0x20_608, k_tag);
    write_u32(&mut buf, 0x20_60C, oop17(0x20_500));
    write_u64(&mut buf, 0x20_700, mark_j17);
    write_u32(&mut buf, 0x20_708, k_tag);
    write_i32(&mut buf, 0x20_70C, 2);
    write_u32(&mut buf, 0x20_710, oop17(0x20_600));

    write_bp(&mut buf, 0x21_000, -195, 64, 155);
    buf[0x21_080..0x21_240].fill(0);
    write_u64(&mut buf, 0x21_080, mark_j17);
    write_u32(&mut buf, 0x21_088, k_arr);
    write_i32(&mut buf, 0x21_08C, 27);
    write_u32(&mut buf, 0x21_090, oop17(0x20_300));
    write_u32(&mut buf, 0x21_094, oop17(0x20_700));
    write_u64(&mut buf, 0x21_200, mark_j17);
    write_u32(&mut buf, 0x21_208, k_be);
    write_u32(&mut buf, 0x21_20C, oop17(0x21_000));
    write_u32(&mut buf, 0x21_210, oop17(0x21_080));

    // SeedQueue background queued seed objects at (4000, 64, -4000) -> MUST be filtered out of RENDER ONLY
    write_jstr(&mut buf, 0x30_100, 0x30_000, "minecraft:blaze");
    buf[0x30_200..0x30_240].fill(0);
    write_u64(&mut buf, 0x30_200, mark_j17);
    write_u32(&mut buf, 0x30_208, k_logic);
    for (i, &v) in [4, 16, 6, 4, 800, 120, 200].iter().enumerate() {
        write_i32(&mut buf, 0x30_20C + i * 4, v);
    }
    write_u32(&mut buf, 0x30_228, oop17(0x30_100));
    write_bp(&mut buf, 0x30_400, 4010, 40, -4010);
    buf[0x30_500..0x30_530].fill(0);
    write_u64(&mut buf, 0x30_500, mark_j17);
    write_u32(&mut buf, 0x30_508, k_be);
    write_u32(&mut buf, 0x30_50C, oop17(0x30_400));
    write_u32(&mut buf, 0x30_510, oop17(0x30_200));

    write_bb(&mut buf, 0x31_000, [3995, 64, -4005, 4005, 76, -3995]);
    let sq_rp = b"\0minecraft:ruined_portal\0";
    buf[0x31_100..0x31_100 + sq_rp.len()].copy_from_slice(sq_rp);

    let spans = [(j17_region, buf.len())];
    let cfgs = oop_configs_for_anchor(j17_region + 0x0400, &spans);
    if !cfgs.contains(&CompressedOopConfig {
        heap_base: j17_heap_base,
        shift: 3,
    }) {
        return Err(format!("oop_configs_for_anchor missed 0x7_0000_0000: {cfgs:?}"));
    }

    let (active_chunks, trimmed) = trim_zero_deadspace(j17_region, &buf);
    let reader = |addr: usize, size: usize| -> Option<Vec<u8>> {
        let start = addr.checked_sub(j17_region)?;
        if start < buf.len() {
            Some(buf[start..(start + size).min(buf.len())].to_vec())
        } else {
            None
        }
    };

    let mut cache = JvmKlassCache {
        pid: Some(17021),
        ..Default::default()
    };
    let snap = run_world_scan(
        &active_chunks,
        &reader,
        &spans,
        17021,
        12,
        12 * 16,
        &mut cache,
        trimmed,
        None,
    );

    if cache.oop_cfg
        != Some(CompressedOopConfig {
            heap_base: j17_heap_base,
            shift: 3,
        })
    {
        return Err(format!("Expected Java 17 heap_base=0x7_0000_0000 shift=3, got {:?}", cache.oop_cfg));
    }
    let p = snap
        .player
        .as_ref()
        .ok_or_else(|| "Java 17/21 player detection failed".to_string())?;
    if (p.x + 200.5).abs() > 0.02 || (p.z - 150.5).abs() > 0.02 {
        return Err(format!("Unexpected Java 17/21 player pos: {p:?}"));
    }

    let (vis_sp, vis_st, vis_ch) = filter_snapshot(&snap, true, ChestFilter::All);
    if vis_sp.len() != 1 || (vis_sp[0].x, vis_sp[0].y, vis_sp[0].z) != (-190, 32, 160) {
        return Err(format!("Unexpected Java 17/21 spawners (SeedQueue leaked?): {vis_sp:?}"));
    }
    if !vis_st.is_empty() {
        return Err(format!("SeedQueue structure leaked into render distance: {vis_st:?}"));
    }
    if vis_ch.len() != 1 || vis_ch[0].label != "Chest: 2x Iron Ingot, 10x Obsidian" {
        return Err(format!("Unexpected Java 17/21 chest: {vis_ch:?}"));
    }

    Ok(snap)
}

fn verify_bastion_loot_barter_and_yaw() -> Result<ScanSnapshot, String> {
    // 1. Minecraft F3 Yaw (-180..+180) & Pitch (-90..+90)
    if compute_mc_yaw(0.0, 0.0, 0.0, 10.0).abs() > 1e-6 {
        return Err("Yaw South (+Z) should be 0.0".to_string());
    }
    if (compute_mc_yaw(0.0, 0.0, -10.0, 0.0) - 90.0).abs() > 1e-6 {
        return Err("Yaw West (-X) should be +90.0".to_string());
    }
    if (compute_mc_yaw(0.0, 0.0, 10.0, 0.0) + 90.0).abs() > 1e-6 {
        return Err("Yaw East (+X) should be -90.0".to_string());
    }
    if (compute_mc_yaw(0.0, 0.0, 0.0, -10.0).abs() - 180.0).abs() > 1e-6 {
        return Err("Yaw North (-Z) should be +-180.0".to_string());
    }
    if (compute_mc_yaw(0.0, 0.0, 10.0, 10.0) + 45.0).abs() > 1e-6 {
        return Err("Yaw SE (+X, +Z) should be -45.0".to_string());
    }
    if compute_mc_pitch(0.0, 64.0, 0.0, 0.0, 64.0, 10.0).abs() > 1e-6 {
        return Err("Level pitch should be 0.0".to_string());
    }
    if (compute_mc_pitch(0.0, 64.0, 0.0, 0.0, 74.0, 10.0) + 45.0).abs() > 1e-6 {
        return Err("Upward 45 deg pitch should be -45.0".to_string());
    }
    if (compute_mc_pitch(0.0, 64.0, 0.0, 0.0, 54.0, 10.0) - 45.0).abs() > 1e-6 {
        return Err("Downward 45 deg pitch should be +45.0".to_string());
    }

    // 2. Barter & Endgame Quota thresholds (20 Pearls, 20 Obby, 2 Fire Res, 6 Explosives, 1 Bonus)
    let mut q_beds = BarterQuota {
        ender_pearls: 20,
        obsidian: 20,
        fire_res_potions: 2,
        string: 72, // 6 beds, 0 bonus
        ..Default::default()
    };
    q_beds.recompute();
    if q_beds.beds_craftable != 6
        || q_beds.total_explosives != 6
        || q_beds.bonus_obby_or_crying != 0
        || q_beds.all_met
    {
        return Err(format!("Expected 72-string zero-bonus incomplete quota: {q_beds:?}"));
    }

    let mut q_mixed = BarterQuota {
        ender_pearls: 20,
        obsidian: 21,       // +1 bonus
        fire_res_potions: 2,
        string: 60,         // 5 beds
        crying_obsidian: 6, // 1 anchor
        glowstone_dust: 12,
        ..Default::default()
    };
    q_mixed.recompute();
    if q_mixed.beds_craftable != 5
        || q_mixed.anchors_craftable != 1
        || q_mixed.total_explosives != 6
        || q_mixed.bonus_obby_or_crying != 1
        || !q_mixed.all_met
    {
        return Err(format!("Expected mixed 60-string + 1-anchor quota met: {q_mixed:?}"));
    }

    let mut q_empty = BarterQuota::default();
    q_empty.recompute();
    if q_empty.bonus_obby_or_crying != 0 || q_empty.all_met {
        return Err(format!("Expected 0 bonus on empty quota, got {q_empty:?}"));
    }

    // 3. Deterministic JavaRandom + 1.16.1 Ruined Portal seed check
    let rp_seed: i64 = 0x1234_5678_9ABC_DEF1_u64 as i64;
    let rp_loot_a = generate_loot_items("chests/ruined_portal", rp_seed)
        .ok_or_else(|| "Ruined Portal loot table missing".to_string())?;
    let rp_loot_b = generate_loot_items("minecraft:chests/ruined_portal", rp_seed)
        .ok_or_else(|| "Normalized Ruined Portal loot table missing".to_string())?;
    if rp_loot_a != rp_loot_b {
        return Err("Deterministic loot generator is not repeatable".to_string());
    }

    // 4. Synthetic Nether Bastion (Treasure) + PlayerInventory + Dropped Pearls + Seeded Chest
    let base: usize = 0x2000_0000;
    let mut buf = vec![0u8; 512 * 1024];
    let mark: u64 = 0x0000_0000_0000_0001;
    let mark_aged: u64 = 0x0000_0000_0000_0019;
    let k_box: u32 = 0x2010_5550;
    let k_player: u32 = 0x2010_5AA0;
    let k_ab: u32 = 0x2010_5CC0;
    let k_vec: u32 = 0x2010_6110;
    let k_bp: u32 = 0x2011_A4B0;
    let k_bb: u32 = 0x2012_B8C0;
    let k_be: u32 = 0x2013_1110;
    let k_arr: u32 = 0x2015_3330;
    let k_tag: u32 = 0x2018_6660;
    let k_str: u32 = 0x2018_7770;
    let k_next: u32 = 0x2018_8880;
    let oop = |off: usize| -> u32 { ((base + off) >> 3) as u32 };

    let write_jstr = |b: &mut [u8], str_off: usize, arr_off: usize, text: &str| {
        let raw: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        write_u64(b, arr_off, mark_aged);
        write_u32(b, arr_off + 8, k_arr);
        write_i32(b, arr_off + 12, text.len() as i32);
        b[arr_off + 16..arr_off + 16 + raw.len()].copy_from_slice(&raw);
        write_u64(b, str_off, mark_aged);
        write_u32(b, str_off + 8, k_str);
        write_u32(b, str_off + 12, oop(arr_off));
    };
    let write_bp = |b: &mut [u8], off: usize, x: i32, y: i32, z: i32| {
        write_u64(b, off, mark);
        write_u32(b, off + 8, k_bp);
        write_i32(b, off + 12, x);
        write_i32(b, off + 16, y);
        write_i32(b, off + 20, z);
        write_u64(b, off + 24, mark);
        write_u32(b, off + 32, k_next);
    };

    let (px, py, pz) = (100.5_f64, 64.0_f64, 200.5_f64);
    let hw = PLAYER_BOX_WIDTH_F32 * 0.5;
    for &(off, m) in &[(0x0200usize, mark), (0x0400usize, mark_aged)] {
        write_u64(&mut buf, off, m);
        write_u32(&mut buf, off + 8, k_box);
        for (i, &v) in [px - hw, py, pz - hw, px + hw, py + 1.8, pz + hw]
            .iter()
            .enumerate()
        {
            write_f64(&mut buf, off + 16 + i * 8, v);
        }
    }
    write_u64(&mut buf, 0x0600, mark);
    write_u32(&mut buf, 0x0608, k_vec);
    write_f64(&mut buf, 0x0610, px);
    write_f64(&mut buf, 0x0618, py);
    write_f64(&mut buf, 0x0620, pz);

    write_u64(&mut buf, 0x0800, mark);
    write_u32(&mut buf, 0x0808, k_ab);
    buf[0x080C..0x0810].copy_from_slice(&0.05_f32.to_le_bytes());
    buf[0x0810..0x0814].copy_from_slice(&0.1_f32.to_le_bytes());

    // World -> RegistryKey -> Identifier("minecraft", "the_nether")
    write_jstr(&mut buf, 0x1040, 0x1000, "minecraft");
    write_jstr(&mut buf, 0x1140, 0x1100, "the_nether");
    write_u64(&mut buf, 0x1200, mark_aged);
    write_u32(&mut buf, 0x1208, k_tag);
    write_u32(&mut buf, 0x120C, oop(0x1040));
    write_u32(&mut buf, 0x1210, oop(0x1140));
    write_u64(&mut buf, 0x1300, mark_aged);
    write_u32(&mut buf, 0x1308, k_tag);
    write_u32(&mut buf, 0x130C, oop(0x1200));
    write_u64(&mut buf, 0x1400, mark_aged);
    write_u32(&mut buf, 0x1408, k_tag);
    write_u32(&mut buf, 0x140C, oop(0x1300));

    // Items & Stacks for PlayerInventory main[36] + Nearby Drop (stride 0x180 per item)
    write_jstr(&mut buf, 0x2080, 0x2000, "item.minecraft.ender_pearl");
    write_u64(&mut buf, 0x20A0, mark_aged);
    write_u32(&mut buf, 0x20A8, k_tag);
    write_u32(&mut buf, 0x20AC, oop(0x2080));
    write_u64(&mut buf, 0x20E0, mark);
    write_u32(&mut buf, 0x20E8, k_tag);
    write_i32(&mut buf, 0x20EC, 18); // 18 Pearls in inv (+ 2 dropped = 20 Pearls)
    write_u32(&mut buf, 0x20F0, oop(0x20A0));

    write_jstr(&mut buf, 0x2280, 0x2200, "block.minecraft.obsidian");
    write_u64(&mut buf, 0x22A0, mark_aged);
    write_u32(&mut buf, 0x22A8, k_tag);
    write_u32(&mut buf, 0x22AC, oop(0x2280));
    write_u64(&mut buf, 0x22E0, mark);
    write_u32(&mut buf, 0x22E8, k_tag);
    write_i32(&mut buf, 0x22EC, 21); // 21 Obsidian (20 portal + 1 extra)
    write_u32(&mut buf, 0x22F0, oop(0x22A0));

    write_jstr(&mut buf, 0x2480, 0x2400, "item.minecraft.potion");
    write_u64(&mut buf, 0x24A0, mark_aged);
    write_u32(&mut buf, 0x24A8, k_tag);
    write_u32(&mut buf, 0x24AC, oop(0x2480));
    write_jstr(&mut buf, 0x2540, 0x24C0, "minecraft:long_fire_resistance");
    write_u64(&mut buf, 0x2560, mark);
    write_u32(&mut buf, 0x2568, k_tag);
    write_u32(&mut buf, 0x256C, oop(0x2540));
    write_u64(&mut buf, 0x25A0, mark);
    write_u32(&mut buf, 0x25A8, k_tag);
    write_i32(&mut buf, 0x25AC, 2); // 2 Fire Res potions
    write_u32(&mut buf, 0x25B0, oop(0x24A0));
    write_u32(&mut buf, 0x25B4, oop(0x2560));

    write_jstr(&mut buf, 0x2680, 0x2600, "item.minecraft.string");
    write_u64(&mut buf, 0x26A0, mark_aged);
    write_u32(&mut buf, 0x26A8, k_tag);
    write_u32(&mut buf, 0x26AC, oop(0x2680));
    write_u64(&mut buf, 0x26E0, mark);
    write_u32(&mut buf, 0x26E8, k_tag);
    write_i32(&mut buf, 0x26EC, 36); // 36 String = 3 beds
    write_u32(&mut buf, 0x26F0, oop(0x26A0));

    write_jstr(&mut buf, 0x2880, 0x2800, "block.minecraft.crying_obsidian");
    write_u64(&mut buf, 0x28A0, mark_aged);
    write_u32(&mut buf, 0x28A8, k_tag);
    write_u32(&mut buf, 0x28AC, oop(0x2880));
    write_u64(&mut buf, 0x28E0, mark);
    write_u32(&mut buf, 0x28E8, k_tag);
    write_i32(&mut buf, 0x28EC, 18); // 18 Crying Obsidian
    write_u32(&mut buf, 0x28F0, oop(0x28A0));

    write_jstr(&mut buf, 0x2A80, 0x2A00, "block.minecraft.glowstone");
    write_u64(&mut buf, 0x2AA0, mark_aged);
    write_u32(&mut buf, 0x2AA8, k_tag);
    write_u32(&mut buf, 0x2AAC, oop(0x2A80));
    write_u64(&mut buf, 0x2AE0, mark);
    write_u32(&mut buf, 0x2AE8, k_tag);
    write_i32(&mut buf, 0x2AEC, 9); // 9 Glowstone blocks -> 3 anchors (+ 3 beds = 6 explosives)
    write_u32(&mut buf, 0x2AF0, oop(0x2AA0));

    // main: Object[36] -> Arrays$ArrayList -> DefaultedList -> PlayerInventory -> PlayerEntity
    write_u64(&mut buf, 0x3000, mark);
    write_u32(&mut buf, 0x3008, k_arr);
    write_i32(&mut buf, 0x300C, 36);
    write_u32(&mut buf, 0x3010, oop(0x20E0));
    write_u32(&mut buf, 0x3014, oop(0x22E0));
    write_u32(&mut buf, 0x3018, oop(0x25A0));
    write_u32(&mut buf, 0x301C, oop(0x26E0));
    write_u32(&mut buf, 0x3020, oop(0x28E0));
    write_u32(&mut buf, 0x3024, oop(0x2AE0));
    write_u64(&mut buf, 0x3100, mark);
    write_u32(&mut buf, 0x3108, k_tag);
    write_u32(&mut buf, 0x310C, oop(0x3000));
    write_u64(&mut buf, 0x3140, mark);
    write_u32(&mut buf, 0x3148, k_tag);
    write_u32(&mut buf, 0x314C, oop(0x3100));
    write_u64(&mut buf, 0x3180, mark);
    write_u32(&mut buf, 0x3188, k_tag);
    write_u32(&mut buf, 0x318C, oop(0x3140));

    write_u64(&mut buf, 0x3200, mark);
    write_u32(&mut buf, 0x3208, k_player);
    write_u32(&mut buf, 0x320C, oop(0x0400));
    write_u32(&mut buf, 0x3210, oop(0x0600));
    write_u32(&mut buf, 0x3214, oop(0x0800));
    write_u32(&mut buf, 0x3218, oop(0x1400));
    write_u32(&mut buf, 0x321C, oop(0x3180));
    write_bp(&mut buf, 0x3300, 100, 64, 200);

    // Dropped ItemEntity Client + Server twins (2x Ender Pearl within 3m -> must dedup to +2)
    write_u64(&mut buf, 0x4000, mark);
    write_u32(&mut buf, 0x4008, k_tag);
    write_i32(&mut buf, 0x400C, 2);
    write_u32(&mut buf, 0x4010, oop(0x20A0));
    for &(b_off, ent_off, dx) in &[(0x4200usize, 0x4300usize, 103.5_f64), (0x4400, 0x4500, 103.51)]
    {
        write_u64(&mut buf, b_off, mark);
        write_u32(&mut buf, b_off + 8, k_box);
        for (i, &v) in [dx - 0.125, 64.0, 200.5 - 0.125, dx + 0.125, 64.25, 200.5 + 0.125]
            .iter()
            .enumerate()
        {
            write_f64(&mut buf, b_off + 16 + i * 8, v);
        }
        write_u64(&mut buf, ent_off, mark);
        write_u32(&mut buf, ent_off + 8, k_tag);
        write_u32(&mut buf, ent_off + 12, oop(b_off));
        write_u32(&mut buf, ent_off + 16, oop(0x4000));
    }

    // Bastion (Treasure) cluster at [140, 48, 220, 180, 92, 260] -> center (160, 70, 240)
    write_u64(&mut buf, 0x5000, mark_aged);
    write_u32(&mut buf, 0x5008, k_bb);
    for (i, &v) in [140, 48, 220, 180, 92, 260].iter().enumerate() {
        write_i32(&mut buf, 0x500C + i * 4, v);
    }
    write_u64(&mut buf, 0x5028, mark);
    write_u32(&mut buf, 0x5030, k_next);
    let bast_str = b"\0bastion/treasure/big_air_full\0";
    buf[0x5100..0x5100 + bast_str.len()].copy_from_slice(bast_str);

    // Unopened Chest with Identifier("minecraft", "chests/ruined_portal") + lootTableSeed at +24
    write_jstr(&mut buf, 0x6040, 0x6000, "chests/ruined_portal");
    write_u64(&mut buf, 0x6100, mark_aged);
    write_u32(&mut buf, 0x6108, k_tag);
    write_u32(&mut buf, 0x610C, oop(0x1040));
    write_u32(&mut buf, 0x6110, oop(0x6040));
    write_bp(&mut buf, 0x6200, 110, 64, 210);
    write_u64(&mut buf, 0x6300, mark);
    write_u32(&mut buf, 0x6308, k_be);
    write_u32(&mut buf, 0x630C, oop(0x6200));
    write_u32(&mut buf, 0x6310, oop(0x6100));
    buf[0x6318..0x6320].copy_from_slice(&rp_seed.to_le_bytes());

    let spans = [(base, buf.len())];
    let (active_chunks, trimmed) = trim_zero_deadspace(base, &buf);
    let reader = |addr: usize, size: usize| -> Option<Vec<u8>> {
        let start = addr.checked_sub(base)?;
        if start < buf.len() {
            Some(buf[start..(start + size).min(buf.len())].to_vec())
        } else {
            None
        }
    };
    let mut cache = JvmKlassCache {
        pid: Some(44444),
        ..Default::default()
    };
    let snap = run_world_scan(
        &active_chunks,
        &reader,
        &spans,
        44444,
        12,
        192,
        &mut cache,
        trimmed,
        None,
    );

    if snap.dimension != Dimension::TheNether {
        return Err(format!("Expected TheNether, got {:?}", snap.dimension));
    }
    let bastion = snap
        .structures
        .iter()
        .find(|s| s.structure_type == "Bastion (Treasure)")
        .ok_or_else(|| format!("Expected Bastion (Treasure), got {:?}", snap.structures))?;
    if !bastion.yaw_str.ends_with('°') || !bastion.pitch_str.ends_with('°') {
        return Err(format!(
            "Missing Bastion yaw/pitch: yaw={}, pitch={}",
            bastion.yaw_str, bastion.pitch_str
        ));
    }
    let rp_chest = snap
        .chests
        .iter()
        .find(|c| c.x as i32 == 110 && c.y == 64 && c.z as i32 == 210)
        .ok_or_else(|| format!("Missing deterministic Ruined Portal chest: {:?}", snap.chests))?;
    if !rp_chest.label.starts_with("Chest: ") {
        return Err(format!(
            "Expected deterministic loot prediction 'Chest: ...', got '{}'",
            rp_chest.label
        ));
    }
    if !snap.barter_quota.all_met
        || snap.barter_quota.ender_pearls != 20
        || snap.barter_quota.obsidian != 21
        || snap.barter_quota.fire_res_potions != 2
        || snap.barter_quota.total_explosives != 6
        || snap.barter_quota.bonus_obby_or_crying != 1
    {
        return Err(format!("Unexpected barter_quota: {:?}", snap.barter_quota));
    }

    Ok(snap)
}

fn verify_knowledge_cache_and_guardrails() -> Result<(), String> {
    // 1. Overworld 150x150m Y=28 cluster with ONLY stray "minecraft:ruined_portal" -> MUST be "Mineshaft"
    let base: usize = 0x2000_0000;
    let mut buf = vec![0u8; 256 * 1024];
    let mark: u64 = 1;
    let mark_aged: u64 = 0x19;
    let k_box: u32 = 0x2010_5550;
    let k_player: u32 = 0x2010_5AA0;
    let k_ab: u32 = 0x2010_5CC0;
    let k_vec: u32 = 0x2010_6110;
    let k_bp: u32 = 0x2011_A4B0;
    let k_bb: u32 = 0x2012_B8C0;
    let k_arr: u32 = 0x2015_3330;
    let k_tag: u32 = 0x2018_6660;
    let k_str: u32 = 0x2018_7770;
    let k_next: u32 = 0x2018_8880;
    let oop = |off: usize| -> u32 { ((base + off) >> 3) as u32 };

    let hw = PLAYER_BOX_WIDTH_F32 * 0.5;
    let (px, py, pz) = (25.5_f64, 64.0_f64, 25.5_f64);
    for &(off, m) in &[(0x0200usize, mark), (0x0400usize, mark_aged)] {
        write_u64(&mut buf, off, m);
        write_u32(&mut buf, off + 8, k_box);
        for (i, &v) in [px - hw, py, pz - hw, px + hw, py + 1.8, pz + hw]
            .iter()
            .enumerate()
        {
            write_f64(&mut buf, off + 16 + i * 8, v);
        }
    }
    write_u64(&mut buf, 0x0600, mark);
    write_u32(&mut buf, 0x0608, k_vec);
    write_f64(&mut buf, 0x0610, px);
    write_f64(&mut buf, 0x0618, py);
    write_f64(&mut buf, 0x0620, pz);
    write_u64(&mut buf, 0x0800, mark);
    write_u32(&mut buf, 0x0808, k_ab);
    buf[0x080C..0x0810].copy_from_slice(&0.05_f32.to_le_bytes());
    buf[0x0810..0x0814].copy_from_slice(&0.1_f32.to_le_bytes());

    let write_jstr = |b: &mut [u8], str_off: usize, arr_off: usize, text: &str| {
        let raw: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        write_u64(b, arr_off, mark_aged);
        write_u32(b, arr_off + 8, k_arr);
        write_i32(b, arr_off + 12, text.len() as i32);
        b[arr_off + 16..arr_off + 16 + raw.len()].copy_from_slice(&raw);
        write_u64(b, str_off, mark_aged);
        write_u32(b, str_off + 8, k_str);
        write_u32(b, str_off + 12, oop(arr_off));
    };
    write_jstr(&mut buf, 0x1080, 0x1000, "minecraft");
    write_jstr(&mut buf, 0x1180, 0x1100, "overworld");
    write_u64(&mut buf, 0x1200, mark_aged);
    write_u32(&mut buf, 0x1208, k_tag);
    write_u32(&mut buf, 0x120C, oop(0x1080));
    write_u32(&mut buf, 0x1210, oop(0x1180));
    write_u64(&mut buf, 0x1300, mark_aged);
    write_u32(&mut buf, 0x1308, k_tag);
    write_u32(&mut buf, 0x130C, oop(0x1200));
    write_u64(&mut buf, 0x1400, mark_aged);
    write_u32(&mut buf, 0x1408, k_tag);
    write_u32(&mut buf, 0x140C, oop(0x1300));
    write_u64(&mut buf, 0x1500, mark);
    write_u32(&mut buf, 0x1508, k_player);
    write_u32(&mut buf, 0x150C, oop(0x0400));
    write_u32(&mut buf, 0x1510, oop(0x0600));
    write_u32(&mut buf, 0x1514, oop(0x0800));
    write_u32(&mut buf, 0x1518, oop(0x1400));

    write_u64(&mut buf, 0x1600, mark);
    write_u32(&mut buf, 0x1608, k_bp);
    write_i32(&mut buf, 0x160C, 25);
    write_i32(&mut buf, 0x1610, 64);
    write_i32(&mut buf, 0x1614, 25);
    write_u64(&mut buf, 0x1618, mark);
    write_u32(&mut buf, 0x1620, k_next);

    // 150x150m Y=28 cluster with ONLY stray minecraft:ruined_portal
    write_u64(&mut buf, 0x1_0000, mark_aged);
    write_u32(&mut buf, 0x1_0008, k_bb);
    for (i, &v) in [-50, 28, -50, 100, 42, 100].iter().enumerate() {
        write_i32(&mut buf, 0x1_000C + i * 4, v);
    }
    write_u64(&mut buf, 0x1_0028, mark);
    write_u32(&mut buf, 0x1_0030, k_next);
    let rp_str = b"\0minecraft:ruined_portal\0";
    buf[0x1_0100..0x1_0100 + rp_str.len()].copy_from_slice(rp_str);

    let spans = [(base, buf.len())];
    let (active_chunks, trimmed) = trim_zero_deadspace(base, &buf);
    let reader = |addr: usize, size: usize| -> Option<Vec<u8>> {
        let start = addr.checked_sub(base)?;
        if start < buf.len() {
            Some(buf[start..(start + size).min(buf.len())].to_vec())
        } else {
            None
        }
    };
    let mut kcache = JvmKlassCache {
        pid: Some(55555),
        ..Default::default()
    };
    let snap_ms = run_world_scan(
        &active_chunks,
        &reader,
        &spans,
        55555,
        12,
        192,
        &mut kcache,
        trimmed,
        None,
    );
    if !snap_ms
        .structures
        .iter()
        .any(|s| s.structure_type == "Mineshaft")
        || snap_ms
            .structures
            .iter()
            .any(|s| s.structure_type == "Ruined Portal")
    {
        return Err(format!(
            "Expected 150x150 Y=28 cluster with stray portal string to be Mineshaft, not Ruined Portal: {:?}",
            snap_ms.structures
        ));
    }

    // 2. WorldKnowledgeCache persistence, no-downgrade, upgrade, live vector recalc, and clear rules
    let mut wk = WorldKnowledgeCache::default();
    let base_snap = ScanSnapshot {
        pid: 777,
        instance_name: Some("RSG".to_string()),
        dimension: Dimension::Overworld,
        player: Some(PlayerPosition {
            x: 0.0,
            y: 64.0,
            z: 0.0,
            box_obj_addr: None,
            box_address: None,
        }),
        render_distance: 12,
        max_render_blocks: 192,
        spawners: vec![SpawnerResult {
            mob_type: "Silverfish".to_string(),
            x: 10,
            y: 30,
            z: 0,
            spawn_delay_ticks: Some(142),
            timer_str: "7.1s".to_string(),
            horiz_dist: None,
            dist_str: String::new(),
            vert_str: String::new(),
            dir_str: String::new(),
            yaw_str: String::new(),
            pitch_str: String::new(),
        }],
        structures: vec![StructureResult {
            structure_type: "Mineshaft".to_string(),
            center_x: -20,
            center_y: 30,
            center_z: 40,
            span_str: "150×150m".to_string(),
            horiz_dist: None,
            dist_str: String::new(),
            vert_str: String::new(),
            dir_str: String::new(),
            yaw_str: String::new(),
            pitch_str: String::new(),
        }],
        chests: vec![ChestResult {
            label: "Unopened Chest (Mineshaft)".to_string(),
            is_loot: true,
            loot_type: Some("Mineshaft".to_string()),
            has_target_item: false,
            is_non_empty: true,
            x: 0.0,
            y: 64,
            z: 10.0,
            horiz_dist: None,
            dist_str: String::new(),
            vert_str: String::new(),
            dir_str: String::new(),
            yaw_str: String::new(),
            pitch_str: String::new(),
        }],
        barter_quota: BarterQuota::default(),
        elapsed_sec: 0.01,
        timestamp_str: "00:00:00".to_string(),
        trimmed_mb: 0.0,
    };
    let _ = wk.merge_snapshot(&base_snap);

    // Follow-up empty scan where player moved to (0, 64, -10) -> all items persist & vectors recalculate
    let empty_move = ScanSnapshot {
        pid: 777,
        instance_name: Some("RSG".to_string()),
        dimension: Dimension::Overworld,
        player: Some(PlayerPosition {
            x: 0.0,
            y: 64.0,
            z: -10.0,
            box_obj_addr: None,
            box_address: None,
        }),
        render_distance: 12,
        max_render_blocks: 192,
        spawners: Vec::new(),
        structures: Vec::new(),
        chests: Vec::new(),
        barter_quota: BarterQuota::default(),
        elapsed_sec: 0.01,
        timestamp_str: "00:00:01".to_string(),
        trimmed_mb: 0.0,
    };
    let merged_empty = wk.merge_snapshot(&empty_move);
    if merged_empty.spawners.len() != 1
        || merged_empty.structures.len() != 1
        || merged_empty.chests.len() != 1
    {
        return Err("WorldKnowledgeCache failed to persist items across empty scan".to_string());
    }
    if (merged_empty.chests[0].horiz_dist.unwrap_or(0.0) - 20.5).abs() > 0.2 {
        return Err(format!(
            "Expected recalculated chest distance ~20.5m, got {:?}",
            merged_empty.chests[0].horiz_dist
        ));
    }

    // Attempt downgrade Mineshaft -> Ruined Portal & upgrade Unopened Chest -> Chest: 8x Iron Ingot
    let downgrade_attempt = ScanSnapshot {
        structures: vec![StructureResult {
            structure_type: "Ruined Portal".to_string(),
            center_x: -10,
            center_y: 30,
            center_z: 45,
            span_str: "12×12m".to_string(),
            horiz_dist: None,
            dist_str: String::new(),
            vert_str: String::new(),
            dir_str: String::new(),
            yaw_str: String::new(),
            pitch_str: String::new(),
        }],
        chests: vec![ChestResult {
            label: "Chest: 8x Iron Ingot".to_string(),
            is_loot: true,
            loot_type: Some("Mineshaft".to_string()),
            has_target_item: true,
            is_non_empty: true,
            x: 0.0,
            y: 64,
            z: 10.0,
            horiz_dist: None,
            dist_str: String::new(),
            vert_str: String::new(),
            dir_str: String::new(),
            yaw_str: String::new(),
            pitch_str: String::new(),
        }],
        ..empty_move
    };
    let merged_up = wk.merge_snapshot(&downgrade_attempt);
    if merged_up.structures.len() != 1 || merged_up.structures[0].structure_type != "Mineshaft" {
        return Err(format!(
            "WorldKnowledgeCache downgraded Mineshaft: {:?}",
            merged_up.structures
        ));
    }
    if merged_up.chests[0].label != "Chest: 8x Iron Ingot" {
        return Err(format!(
            "WorldKnowledgeCache failed to upgrade opened chest: {:?}",
            merged_up.chests[0]
        ));
    }

    // Switch dimension Overworld -> The Nether -> Overworld entries must clear
    let nether_snap = ScanSnapshot {
        pid: 777,
        instance_name: Some("RSG".to_string()),
        dimension: Dimension::TheNether,
        player: Some(PlayerPosition {
            x: 0.0,
            y: 64.0,
            z: 0.0,
            box_obj_addr: None,
            box_address: None,
        }),
        render_distance: 12,
        max_render_blocks: 192,
        spawners: Vec::new(),
        structures: Vec::new(),
        chests: Vec::new(),
        barter_quota: BarterQuota::default(),
        elapsed_sec: 0.01,
        timestamp_str: "00:00:02".to_string(),
        trimmed_mb: 0.0,
    };
    let merged_nether = wk.merge_snapshot(&nether_snap);
    if !merged_nether.structures.is_empty()
        || !merged_nether.spawners.is_empty()
        || !merged_nether.chests.is_empty()
    {
        return Err("Overworld cache did not clear on Nether dimension change".to_string());
    }

    Ok(())
}

fn run_self_test() -> i32 {
    if let Err(err) = verify_multimc_peb_resolution() {
        eprintln!("SELF-TEST FAILED (MultiMC/PEB): {err}");
        return 1;
    }
    if let Err(err) = verify_java17_high_klass_and_seedqueue() {
        eprintln!("SELF-TEST FAILED (Java17/SeedQueue): {err}");
        return 1;
    }
    if let Err(err) = verify_bastion_loot_barter_and_yaw() {
        eprintln!("SELF-TEST FAILED (Bastion/Loot/Barter/Yaw): {err}");
        return 1;
    }
    if let Err(err) = verify_knowledge_cache_and_guardrails() {
        eprintln!("SELF-TEST FAILED (KnowledgeCache/Guardrails): {err}");
        return 1;
    }
    match build_synthetic_heap_snapshot() {
        Ok((snap, _cache)) => {
            print_headless_summary(&snap, true, ChestFilter::All);
            let ms = (snap.elapsed_sec * 1000.0).round() as u64;
            println!(
                "\nSELF-TEST PASSED ({ms}ms)\n\
                 - Trimmed {:.1} MB of 0x00 deadspace; Phase 1/2 cold-start Scan 1 calibrated OOP, aged Old-Gen Silverfish BlockPos (0x29), & BlockItem 64x Obsidian without warmup.\n\
                 - Detected active dimension 'Overworld' via PlayerEntity -> World -> RegistryKey -> Identifier.\n\
                 - Excluded Nether Fortress in Overworld & classified 156x175m Y=29 cluster + 150x150m Y=28 stray-portal cluster as 'Mineshaft'.\n\
                 - Correlated 20x20m Y=71 BlockBox with OOP-owned pit chest -> 'Desert Temple' & 'Unopened Chest (Desert Temple)'.\n\
                 - Verified MultiMC PEB CWD + -Djava.library.path natives parent options.txt resolution without --gameDir.\n\
                 - Verified Java 17/21 headers (tag 01/00, narrowKlass >= 0x80000000, heap_base 0x7_0000_0000) & SeedQueue render-distance isolation.\n\
                 - Verified Bastion (Treasure) variant detection, JavaRandom deterministic chest loot, Barter & Endgame Quota (20/20/2/6/1), F3 Yaw/Pitch, Spawner timer, and WorldKnowledgeCache.",
                snap.trimmed_mb
            );
            0
        }
        Err(err) => {
            eprintln!("SELF-TEST FAILED: {err}");
            1
        }
    }
}

fn respawn_mode_process(
    cli: &Cli,
    target_mode: LaunchMode,
    override_xz: Option<(i32, i32)>,
) -> i32 {
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("Failed to resolve executable path to relaunch.");
        return 1;
    };
    let mut cmd = std::process::Command::new(exe);
    match target_mode {
        LaunchMode::Gui => cmd.arg("--gui"),
        LaunchMode::Cli => cmd.arg("--cli"),
    };
    if cli.live {
        cmd.arg("--live");
    }
    if cli.all_cached {
        cmd.arg("--all-cached");
    }
    if cli.all_chests {
        cmd.arg("--all-chests");
    } else if cli.non_empty || cli.loot_only {
        cmd.arg("--non-empty");
    } else if cli.iron_only {
        cmd.arg("--iron-only");
    }
    if let Some((x, z)) = override_xz {
        cmd.arg("--coords").arg(x.to_string()).arg(z.to_string());
    }
    if let Some(pid) = cli.pid {
        cmd.arg("--pid").arg(pid.to_string());
    }
    match cmd.status() {
        Ok(status) => status.code().unwrap_or(0),
        Err(err) => {
            eprintln!("Failed to relaunch {}: {err}", target_mode.display_label());
            1
        }
    }
}

fn main() {
    let worker_threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(4, 8))
        .unwrap_or(4);
    let _ = rayon::ThreadPoolBuilder::new()
        .num_threads(worker_threads)
        .build_global();
    let cli = Cli::parse();
    let initial_view: ViewMode = cli.view.into();
    let render_only = !cli.all_cached;
    let initial_chest_filter = if cli.all_chests {
        ChestFilter::All
    } else if cli.non_empty || cli.loot_only {
        ChestFilter::NonEmpty
    } else {
        ChestFilter::TargetItems
    };
    let override_xz = cli.coords.as_ref().map(|v| (v[0], v[1]));

    let code = if cli.self_test {
        run_self_test()
    } else if cli.once {
        let mut cache = JvmKlassCache::default();
        match perform_live_scan(cli.pid, &mut cache, override_xz) {
            Ok(snap) => {
                print_headless_summary(&snap, render_only, initial_chest_filter);
                0
            }
            Err(err) => {
                eprintln!("Scan failed: {err}");
                1
            }
        }
    } else {
        let initial_mode = if cli.cli {
            save_launch_mode(LaunchMode::Cli);
            Some(LaunchMode::Cli)
        } else if cli.gui {
            save_launch_mode(LaunchMode::Gui);
            Some(LaunchMode::Gui)
        } else if cli.toggle_default {
            let next = load_saved_launch_mode().toggle();
            save_launch_mode(next);
            Some(next)
        } else if cli.default_mode {
            Some(load_saved_launch_mode())
        } else {
            prompt_launch_mode()
        };

        let Some(mode) = initial_mode else {
            std::process::exit(0);
        };

        match mode {
            LaunchMode::Gui => match run_gui(
                cli.pid,
                override_xz,
                cli.live,
                render_only,
                initial_chest_filter,
            ) {
                GuiExit::Quit(c) => c,
                GuiExit::SwitchToCli => respawn_mode_process(&cli, LaunchMode::Cli, override_xz),
            },
            LaunchMode::Cli => match run_cli(
                cli.pid,
                override_xz,
                cli.live,
                render_only,
                initial_chest_filter,
                initial_view,
            ) {
                CliExit::Quit(c) => c,
                CliExit::SwitchToGui => respawn_mode_process(&cli, LaunchMode::Gui, override_xz),
            },
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{
        filter_heap_spans_around_addr, read_render_distance_from_dir, CompressedOopConfig,
        RegionAddressIndex,
    };

    #[test]
    fn test_oop_and_heap_reservation_filter() {
        let idx = RegionAddressIndex::new(&[(0x2000_0000, 0x0040_0000)]);
        let cfg = CompressedOopConfig {
            heap_base: 0,
            shift: 3,
        };
        assert_eq!(idx.resolve_oop(0x0400_2000, cfg, 24), Some(0x2001_0000));
        assert_eq!(idx.resolve_oop(0x0500_0000, cfg, 24), None);

        let spans = vec![
            (0x0100_0000, 0x0010_0000), // unrelated native span far below
            (0x2000_0000, 0x0040_0000), // Java heap span 1
            (0x2040_0000, 0x0040_0000), // Java heap span 2
            (0x7000_0000_0000, 0x0010_0000), // unrelated OpenGL span far above
        ];
        let (filtered, range) =
            filter_heap_spans_around_addr(&spans, 0x2001_0000).expect("heap span match");
        assert_eq!(filtered.len(), 2);
        assert_eq!(range, (0x2000_0000, 0x2080_0000));
    }

    #[test]
    fn test_render_distance_default_and_trim() {
        let missing = std::path::PathBuf::from(r"C:\nonexistent_mc_dir_for_test");
        assert_eq!(read_render_distance_from_dir(&missing), (12, 192));

        let mut buf = vec![0xAAu8; 65_536];
        buf.extend(vec![0u8; 131_072]);
        let (chunks, trimmed) = trim_zero_deadspace(0x2000_0000, &buf);
        assert_eq!(trimmed, 131_072);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn test_full_synthetic_world_scan() {
        let (snap, cache) =
            build_synthetic_heap_snapshot().expect("synthetic heap scan should succeed");
        assert_eq!(snap.dimension, Dimension::Overworld);
        assert_eq!(snap.spawners.len(), 2);
        assert_eq!(snap.spawners[0].timer_str, "7.1s");
        assert_eq!(snap.structures.len(), 5);
        assert_eq!(snap.chests.len(), 4);
        assert!(cache.heap_reservation.is_some());
        assert!(!cache.item_registry.is_empty());
    }

    #[test]
    fn test_multimc_peb_and_java17_high_klass() {
        verify_multimc_peb_resolution().expect("MultiMC PEB/natives options.txt resolution");
        verify_java17_high_klass_and_seedqueue().expect("Java 17/21 high narrowKlass & SeedQueue isolation");
    }

    #[test]
    fn test_bastion_loot_barter_and_yaw() {
        verify_bastion_loot_barter_and_yaw().expect("Bastion variant, deterministic loot, barter quota, and F3 Yaw/Pitch");
    }

    #[test]
    fn test_knowledge_cache_and_guardrails() {
        verify_knowledge_cache_and_guardrails().expect("WorldKnowledgeCache & Mineshaft geometry guardrails");
    }

    #[test]
    fn test_launch_mode_toggle_and_persistence() {
        use crate::cli::{
            load_launch_mode_from_path, render_launcher_menu, save_launch_mode_to_path, LaunchMode,
        };

        assert_eq!(LaunchMode::Gui.toggle(), LaunchMode::Cli);
        assert_eq!(LaunchMode::Cli.toggle(), LaunchMode::Gui);
        assert_eq!(LaunchMode::parse_str("cli"), Some(LaunchMode::Cli));
        assert_eq!(LaunchMode::parse_str("GUI"), Some(LaunchMode::Gui));
        assert_eq!(LaunchMode::parse_str("invalid"), None);

        let tmp = std::env::temp_dir().join("spawner_finder_test_mode.txt");
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(load_launch_mode_from_path(&tmp), LaunchMode::Gui);

        save_launch_mode_to_path(&tmp, LaunchMode::Cli).expect("write mode file");
        assert_eq!(load_launch_mode_from_path(&tmp), LaunchMode::Cli);
        save_launch_mode_to_path(&tmp, LaunchMode::Gui).expect("overwrite mode file");
        assert_eq!(load_launch_mode_from_path(&tmp), LaunchMode::Gui);
        let _ = std::fs::remove_file(&tmp);

        let gui_menu = render_launcher_menu(LaunchMode::Gui);
        assert!(gui_menu.contains("[● GUI ]"));
        assert!(gui_menu.contains("GUI (Native Window)"));
        let cli_menu = render_launcher_menu(LaunchMode::Cli);
        assert!(cli_menu.contains("[● CLI ]"));
        assert!(cli_menu.contains("CLI (Terminal Radar)"));
    }

    #[test]
    fn test_cli_frame_rendering_views_quota_and_radar() {
        use crate::cli::{render_cli_frame, CliViewState};

        let (mut snap, _cache) =
            build_synthetic_heap_snapshot().expect("synthetic heap snapshot for CLI test");
        snap.barter_quota = BarterQuota {
            ender_pearls: 20,
            obsidian: 21,
            fire_res_potions: 2,
            string: 72,
            ..Default::default()
        };
        snap.barter_quota.recompute();
        assert!(snap.barter_quota.all_met);

        let full_frame = render_cli_frame(&CliViewState {
            snapshot: Some(&snap),
            error_msg: None,
            toast_msg: None,
            is_scanning: false,
            scan_elapsed_secs: 0.0,
            live_radar: true,
            render_only: true,
            view_mode: ViewMode::All,
            chest_filter: ChestFilter::TargetItems,
            cap_rows: true,
            show_radar: true,
            term_width: 110,
        });
        assert!(full_frame.contains("MCSR HEAP RADAR — 1.16.1 (CLI)"));
        assert!(full_frame.contains("OVERWORLD"));
        assert!(full_frame.contains("Nether: (13, -25)"));
        assert!(full_frame.contains("QUOTA COMPLETE"));
        assert!(full_frame.contains("2D ASCII RADAR"));
        assert!(full_frame.contains("MOB SPAWNERS (2)"));
        assert!(full_frame.contains("STRUCTURES (5)"));
        assert!(full_frame.contains("CHESTS & LOOT (4)"));
        assert!(full_frame.contains("Blaze"));
        assert!(full_frame.contains("Silverfish"));
        assert!(full_frame.contains("Desert Temple"));

        let spawner_only = render_cli_frame(&CliViewState {
            snapshot: Some(&snap),
            error_msg: None,
            toast_msg: None,
            is_scanning: false,
            scan_elapsed_secs: 0.0,
            live_radar: false,
            render_only: true,
            view_mode: ViewMode::Spawners,
            chest_filter: ChestFilter::All,
            cap_rows: false,
            show_radar: false,
            term_width: 100,
        });
        assert!(spawner_only.contains("MOB SPAWNERS (2)"));
        assert!(!spawner_only.contains("=== STRUCTURES"));
        assert!(!spawner_only.contains("=== CHESTS & LOOT"));
        assert!(!spawner_only.contains("2D ASCII RADAR"));
    }

    #[test]
    fn test_cli_viewport_scrolling_and_top_accessibility() {
        use crate::cli::{render_cli_viewport, CliViewState};
        use crate::scanner::ChestResult;

        let (mut snap, _cache) =
            build_synthetic_heap_snapshot().expect("synthetic heap snapshot for CLI scroll test");

        // Populate many chests so the output far exceeds a standard 24-row terminal.
        for i in 0..60 {
            snap.chests.push(ChestResult {
                label: format!("Loot Chest #{:02} (Gold Ingot x4)", i),
                is_loot: false,
                loot_type: None,
                has_target_item: true,
                is_non_empty: true,
                x: 100.0 + i as f64,
                y: 64,
                z: -200.0 - i as f64,
                horiz_dist: Some(10.0 + i as f64),
                dist_str: format!("{:.1}m", 10.0 + i as f64),
                vert_str: "+0".to_string(),
                dir_str: "N".to_string(),
                yaw_str: "0.0".to_string(),
                pitch_str: "0.0".to_string(),
            });
        }

        let state = CliViewState {
            snapshot: Some(&snap),
            error_msg: None,
            toast_msg: None,
            is_scanning: false,
            scan_elapsed_secs: 0.0,
            live_radar: true,
            render_only: false,
            view_mode: ViewMode::All,
            chest_filter: ChestFilter::All,
            cap_rows: false,
            show_radar: false,
            term_width: 110,
        };

        let term_height = 24;
        let top_vp = render_cli_viewport(&state, 0, term_height);
        assert_eq!(top_vp.scroll_offset, 0);
        assert!(top_vp.max_scroll > 30);
        assert_eq!(top_vp.output.split('\n').count(), term_height);
        assert!(top_vp.output.contains("MCSR HEAP RADAR — 1.16.1 (CLI)"));
        assert!(top_vp.output.contains("• TOP]"));
        assert!(top_vp.output.contains("[Home/End]"));
        assert!(!top_vp.output.contains("Loot Chest #59"));

        let mid_vp = render_cli_viewport(&state, 20, term_height);
        assert_eq!(mid_vp.scroll_offset, 20);
        assert_eq!(mid_vp.output.split('\n').count(), term_height);
        assert!(!mid_vp.output.contains("MCSR HEAP RADAR — 1.16.1 (CLI)"));
        assert!(mid_vp.output.contains("[Home/End]"));

        // Overshooting scroll_offset clamps cleanly to max_scroll and shows the bottom items.
        let end_vp = render_cli_viewport(&state, usize::MAX, term_height);
        assert_eq!(end_vp.scroll_offset, end_vp.max_scroll);
        assert_eq!(end_vp.output.split('\n').count(), term_height);
        assert!(end_vp.output.contains("• END]"));
        assert!(end_vp.output.contains("Loot Chest #59"));

        // Scrolling back to 0 always brings the top header back into view.
        let back_to_top = render_cli_viewport(&state, 0, term_height);
        assert!(back_to_top.output.contains("MCSR HEAP RADAR — 1.16.1 (CLI)"));
        assert!(back_to_top.output.contains("• TOP]"));
    }

    #[test]
    fn test_prefix_sampling_with_large_array_and_nether_over_spawnpoint() {
        use crate::memory::has_hotspot_header_in_prefix;

        // 1. Buffer starting with a 64 KB block of non-header array data (e.g., Overworld chunk data)
        //    followed by a valid HotSpot object in the second 64 KB block must NOT be dropped!
        let mut heap_buf = vec![0u8; 256 * 1024];
        for i in (0..65_536).step_by(8) {
            heap_buf[i..i + 8].copy_from_slice(&0xFFFF_1234_5678_9ABCu64.to_le_bytes());
        }
        write_u64(&mut heap_buf, 65_536, 0x0000_0000_0000_0001);
        write_u32(&mut heap_buf, 65_536 + 8, 0x2010_5550);
        assert!(has_hotspot_header_in_prefix(&heap_buf));

        // 2. ServerPlayerEntity in The Nether with spawnPointDimension = overworld (depth 2)
        //    and world.dimensionKey = the_nether (depth 3) MUST detect Dimension::TheNether!
        let base: usize = 0x2000_0000;
        let mut buf = vec![0u8; 256 * 1024];
        let mark: u64 = 1;
        let mark_aged: u64 = 0x19;
        let k_box: u32 = 0x2010_5550;
        let k_player: u32 = 0x2010_5AA0;
        let k_ab: u32 = 0x2010_5CC0;
        let k_vec: u32 = 0x2010_6110;
        let k_arr: u32 = 0x2015_3330;
        let k_tag: u32 = 0x2018_6660;
        let k_str: u32 = 0x2018_7770;
        let oop = |off: usize| -> u32 { ((base + off) >> 3) as u32 };
        let write_jstr = |b: &mut [u8], str_off: usize, arr_off: usize, text: &str| {
            let raw: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            write_u64(b, arr_off, mark_aged);
            write_u32(b, arr_off + 8, k_arr);
            write_i32(b, arr_off + 12, text.len() as i32);
            b[arr_off + 16..arr_off + 16 + raw.len()].copy_from_slice(&raw);
            write_u64(b, str_off, mark_aged);
            write_u32(b, str_off + 8, k_str);
            write_u32(b, str_off + 12, oop(arr_off));
        };

        let hw = PLAYER_BOX_WIDTH_F32 * 0.5;
        let (px, py, pz) = (50.5_f64, 64.0_f64, 50.5_f64);
        for &(off, m) in &[(0x0200usize, mark), (0x0400usize, mark_aged)] {
            write_u64(&mut buf, off, m);
            write_u32(&mut buf, off + 8, k_box);
            for (i, &v) in [px - hw, py, pz - hw, px + hw, py + 1.8, pz + hw].iter().enumerate() {
                write_f64(&mut buf, off + 16 + i * 8, v);
            }
        }
        write_u64(&mut buf, 0x0600, mark);
        write_u32(&mut buf, 0x0608, k_vec);
        write_f64(&mut buf, 0x0610, px);
        write_f64(&mut buf, 0x0618, py);
        write_f64(&mut buf, 0x0620, pz);
        write_u64(&mut buf, 0x0800, mark);
        write_u32(&mut buf, 0x0808, k_ab);
        buf[0x080C..0x0810].copy_from_slice(&0.05_f32.to_le_bytes());
        buf[0x0810..0x0814].copy_from_slice(&0.1_f32.to_le_bytes());

        write_jstr(&mut buf, 0x1040, 0x1000, "minecraft");
        write_jstr(&mut buf, 0x1140, 0x1100, "overworld");
        write_jstr(&mut buf, 0x11C0, 0x1180, "the_nether");

        // spawnPointDimension RegistryKey -> Identifier("minecraft", "overworld") at depth 2
        write_u64(&mut buf, 0x1200, mark_aged);
        write_u32(&mut buf, 0x1208, k_tag);
        write_u32(&mut buf, 0x120C, oop(0x1040));
        write_u32(&mut buf, 0x1210, oop(0x1140));

        // world.dimensionKey RegistryKey -> Identifier("minecraft", "the_nether") at depth 3
        write_u64(&mut buf, 0x1280, mark_aged);
        write_u32(&mut buf, 0x1288, k_tag);
        write_u32(&mut buf, 0x128C, oop(0x1040));
        write_u32(&mut buf, 0x1290, oop(0x11C0));
        write_u64(&mut buf, 0x1300, mark_aged);
        write_u32(&mut buf, 0x1308, k_tag);
        write_u32(&mut buf, 0x130C, oop(0x1280));
        write_u64(&mut buf, 0x1400, mark_aged);
        write_u32(&mut buf, 0x1408, k_tag);
        write_u32(&mut buf, 0x140C, oop(0x1300));

        // PlayerEntity with spawnPointDimension (+0x18 -> 0x1200) BEFORE world (+0x20 -> 0x1400)
        write_u64(&mut buf, 0x1500, mark);
        write_u32(&mut buf, 0x1508, k_player);
        write_u32(&mut buf, 0x150C, oop(0x0400));
        write_u32(&mut buf, 0x1510, oop(0x0600));
        write_u32(&mut buf, 0x1514, oop(0x0800));
        write_u32(&mut buf, 0x1518, oop(0x1200));
        write_u32(&mut buf, 0x151C, oop(0x1400));

        let spans = [(base, buf.len())];
        let (active_chunks, trimmed) = trim_zero_deadspace(base, &buf);
        let reader = |addr: usize, size: usize| -> Option<Vec<u8>> {
            let start = addr.checked_sub(base)?;
            if start < buf.len() {
                Some(buf[start..(start + size).min(buf.len())].to_vec())
            } else {
                None
            }
        };
        let mut cache = JvmKlassCache {
            pid: Some(66666),
            ..Default::default()
        };
        let snap = run_world_scan(
            &active_chunks,
            &reader,
            &spans,
            66666,
            12,
            192,
            &mut cache,
            trimmed,
            None,
        );
        assert_eq!(snap.dimension, Dimension::TheNether);
    }
}
