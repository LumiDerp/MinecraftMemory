//! High-precision 3-step Rayon parallel Minecraft 1.16.1 world scanner:
//! 1. Live Player (X, Y, Z) via Twin-Box (+100) + Vec3d (+50), PlayerEntity->Box OOP calibration & BlockPos
//! 2. Fresh Render Distance boundary (render_distance * 16)
//! 3. Spawners (1.16.1 MobSpawnerLogic layout -> MobSpawnerBlockEntity -> Blaze/Silverfish filter),
//!    Structure validation (elevation/span + Village meeting_point/building median),
//!    and Verified Chest/Barrel OOP traversal -> exact `10x Obsidian, 2x Iron Ingot` formatting.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use memchr::memmem;
use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};

use crate::loot::generate_loot_items;
use crate::memory::{
    default_oop_configs, filter_heap_spans_around_addr, is_sane_blockpos, is_valid_hotspot_header,
    is_valid_hotspot_header_at, oop_configs_for_anchor, read_f64_le, read_hotspot_blockbox,
    read_hotspot_blockpos, read_hotspot_box, read_hotspot_vec3d, read_i32_le, read_u32_le,
    read_u64_le, CompressedOopConfig, RegionAddressIndex, COORD_MAX, COORD_MIN, MARK_LITERALS,
    PLAYER_BOX_MAX_Y, PLAYER_BOX_MIN_Y, PLAYER_BOX_WIDTH_F32, PLAYER_HEIGHTS, Y_MAX, Y_MIN,
};

#[inline(always)]
fn read_i64_le(buf: &[u8], off: usize) -> Option<i64> {
    let b = buf.get(off..off.checked_add(8)?)?;
    Some(i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

const SPAWNER_SEARCH_RADIUS: usize = 16384;
const SPAWNER_MOB_FALLBACK_RADIUS: usize = 8192;
const SPAWNER_BUCKET_SIZE: usize = 8192;
const STRUCTURE_INLINE_RADIUS: usize = 8192;
const STRUCTURE_CORE_RADIUS: usize = 1024;
const STRUCTURE_OOP_RADIUS: usize = 16384;

const PACKED_800: [u8; 4] = 800i32.to_le_bytes();
const PACKED_200: [u8; 4] = 200i32.to_le_bytes();
const PACKED_27: [u8; 4] = 27u32.to_le_bytes();
const PACKED_FLY_SPEED: [u8; 4] = 0.05_f32.to_le_bytes();
const PACKED_WALK_SPEED: [u8; 4] = 0.1_f32.to_le_bytes();

const COMPASS_DIRS: [&str; 8] = ["N", "NE", "E", "SE", "S", "SW", "W", "NW"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewMode {
    All,
    Spawners,
    Structures,
    Chests,
}

impl ViewMode {
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            ViewMode::All => "ALL",
            ViewMode::Spawners => "SPAWNERS",
            ViewMode::Structures => "STRUCTURES",
            ViewMode::Chests => "CHESTS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChestFilter {
    TargetItems,
    All,
    NonEmpty,
}

impl ChestFilter {
    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            ChestFilter::TargetItems => "TARGET ITEMS",
            ChestFilter::All => "ALL",
            ChestFilter::NonEmpty => "NON-EMPTY",
        }
    }

    #[allow(dead_code)]
    pub fn next(self) -> Self {
        match self {
            ChestFilter::All => ChestFilter::TargetItems,
            ChestFilter::TargetItems => ChestFilter::NonEmpty,
            ChestFilter::NonEmpty => ChestFilter::All,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PlayerPosition {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub box_obj_addr: Option<usize>,
    pub box_address: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct SpawnerResult {
    pub mob_type: String,
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub spawn_delay_ticks: Option<i32>,
    pub timer_str: String,
    pub horiz_dist: Option<f64>,
    pub dist_str: String,
    pub vert_str: String,
    pub dir_str: String,
    pub yaw_str: String,
    pub pitch_str: String,
}

#[derive(Debug, Clone)]
pub struct StructureResult {
    pub structure_type: String,
    pub center_x: i32,
    pub center_y: i32,
    pub center_z: i32,
    pub span_str: String,
    pub horiz_dist: Option<f64>,
    pub dist_str: String,
    pub vert_str: String,
    pub dir_str: String,
    pub yaw_str: String,
    pub pitch_str: String,
}

#[derive(Debug, Clone)]
pub struct ChestResult {
    pub label: String,
    pub container_label: String,
    pub is_loot: bool,
    pub loot_type: Option<String>,
    pub has_target_item: bool,
    pub is_non_empty: bool,
    pub x: f64,
    pub y: i32,
    pub z: f64,
    pub chunk_x: i32,
    pub chunk_z: i32,
    pub rel_x: i32,
    pub rel_z: i32,
    pub chunk_str: String,
    pub horiz_dist: Option<f64>,
    pub dist_str: String,
    pub vert_str: String,
    pub dir_str: String,
    pub yaw_str: String,
    pub pitch_str: String,
}

impl ChestResult {
    pub fn display_label(&self, show_chest_loot: bool) -> &str {
        if show_chest_loot {
            &self.label
        } else {
            &self.container_label
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BarterQuota {
    pub ender_pearls: i32,
    pub obsidian: i32,
    pub fire_res_potions: i32,
    pub string: i32,
    pub wool: i32,
    pub beds: i32,
    pub crying_obsidian: i32,
    pub glowstone_dust: i32,
    pub glowstone_blocks: i32,
    pub respawn_anchors: i32,
    pub beds_craftable: i32,
    pub anchors_craftable: i32,
    pub total_explosives: i32,
    pub bonus_obby_or_crying: i32,
    pub all_met: bool,
}

impl BarterQuota {
    pub fn recompute(&mut self) {
        let wool_equiv = self.wool + (self.string / 4);
        self.beds_craftable = self.beds + (wool_equiv / 3);

        let glowstone_dust_equiv = (self.glowstone_blocks * 4) + self.glowstone_dust;
        self.anchors_craftable =
            self.respawn_anchors + (self.crying_obsidian / 6).min(glowstone_dust_equiv / 12);

        self.total_explosives = self.beds_craftable + self.anchors_craftable;

        let anchors_needed = (6 - self.beds_craftable)
            .max(0)
            .min(self.anchors_craftable);
        let crying_used_for_anchors = anchors_needed * 6;
        let remaining_crying = (self.crying_obsidian - crying_used_for_anchors).max(0);
        let extra_obsidian = (self.obsidian - 20).max(0);
        self.bonus_obby_or_crying = extra_obsidian + remaining_crying;

        self.all_met = self.ender_pearls >= 20
            && self.obsidian >= 20
            && self.fire_res_potions >= 2
            && self.total_explosives >= 6
            && self.bonus_obby_or_crying >= 1;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Dimension {
    Overworld,
    TheNether,
    TheEnd,
    #[default]
    Unknown,
}

impl Dimension {
    pub fn label(self) -> &'static str {
        match self {
            Dimension::Overworld => "Overworld",
            Dimension::TheNether => "The Nether",
            Dimension::TheEnd => "The End",
            Dimension::Unknown => "Unknown",
        }
    }
}

pub const DEFAULT_HOTKEY_VK: u32 = 0x75; // VK_F6

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScannerOptions {
    pub hotkey_enabled: bool,
    pub hotkey_vk: u32,
    pub is_binding_hotkey: bool,
    pub scan_chests: bool,
    pub show_chest_loot: bool,
    pub important_structures_only: bool,
}

impl Default for ScannerOptions {
    fn default() -> Self {
        Self {
            hotkey_enabled: true,
            hotkey_vk: DEFAULT_HOTKEY_VK,
            is_binding_hotkey: false,
            scan_chests: true,
            show_chest_loot: false,
            important_structures_only: true,
        }
    }
}

/// Returns `true` for MCSR-priority structures: Bastions (all 4 variants + Bastion Remnant),
/// Nether Fortress, Village, Shipwreck, Desert Temple, and Ruined Portal.
pub fn is_important_structure(structure_type: &str) -> bool {
    matches!(
        structure_type,
        "Bastion (Treasure)"
            | "Bastion (Bridge)"
            | "Bastion (Hoglin Stables)"
            | "Bastion (Housing)"
            | "Bastion Remnant"
            | "Nether Fortress"
            | "Village"
            | "Shipwreck"
            | "Desert Temple"
            | "Ruined Portal"
    )
}

/// Non-destructive display filter for structures (never mutates `WorldKnowledgeCache`).
pub fn filter_structures<'a>(
    structures: &[&'a StructureResult],
    important_only: bool,
) -> Vec<&'a StructureResult> {
    if !important_only {
        return structures.to_vec();
    }
    structures
        .iter()
        .copied()
        .filter(|st| is_important_structure(&st.structure_type))
        .collect()
}

#[derive(Debug, Clone)]
pub struct ScanSnapshot {
    pub pid: u32,
    pub instance_name: Option<String>,
    pub dimension: Dimension,
    pub player: Option<PlayerPosition>,
    pub render_distance: u32,
    pub max_render_blocks: u32,
    pub spawners: Vec<SpawnerResult>,
    pub structures: Vec<StructureResult>,
    pub chests: Vec<ChestResult>,
    pub barter_quota: BarterQuota,
    pub elapsed_sec: f64,
    pub timestamp_str: String,
    pub trimmed_mb: f64,
}

#[derive(Debug, Default, Clone)]
pub struct JvmKlassCache {
    pub pid: Option<u32>,
    pub game_dir: Option<PathBuf>,
    pub box_klass: Option<u32>,
    pub blockpos_klass: Option<u32>,
    pub blockbox_klass: Option<u32>,
    pub oop_cfg: Option<CompressedOopConfig>,
    pub heap_reservation: Option<(usize, usize)>,
    pub item_registry: HashMap<u32, String>,
}

impl JvmKlassCache {
    pub fn reset_for_pid(&mut self, new_pid: u32) {
        self.pid = Some(new_pid);
        self.game_dir = None;
        self.invalidate_heuristics();
    }

    pub fn invalidate_heuristics(&mut self) {
        self.box_klass = None;
        self.blockpos_klass = None;
        self.blockbox_klass = None;
        self.oop_cfg = None;
        self.heap_reservation = None;
        self.item_registry.clear();
    }
}

#[derive(Debug, Clone, Default)]
pub struct WorldKnowledgeCache {
    pub pid: Option<u32>,
    pub dimension: Dimension,
    pub last_player: Option<PlayerPosition>,
    pub spawners: HashMap<(i32, i32, i32), SpawnerResult>,
    pub structures: Vec<StructureResult>,
    pub chests: HashMap<(i32, i32, i32), ChestResult>,
}

fn structure_specificity(name: &str) -> u8 {
    match name {
        "Bastion (Treasure)"
        | "Bastion (Bridge)"
        | "Bastion (Hoglin Stables)"
        | "Bastion (Housing)" => 4,
        "Bastion Remnant" => 2,
        "Ruined Portal" => 1,
        "Structure (Unidentified)" => 0,
        _ => 3,
    }
}

fn parse_span_area(span_str: &str) -> i64 {
    let trimmed = span_str.trim_end_matches('m');
    let Some((a, b)) = trimmed.split_once('×') else {
        return 0;
    };
    let w = a.parse::<i64>().unwrap_or(0);
    let h = b.parse::<i64>().unwrap_or(0);
    w * h
}

impl WorldKnowledgeCache {
    pub fn clear(&mut self) {
        self.pid = None;
        self.dimension = Dimension::Unknown;
        self.last_player = None;
        self.spawners.clear();
        self.structures.clear();
        self.chests.clear();
    }

    pub fn merge_snapshot(&mut self, snap: &ScanSnapshot) -> ScanSnapshot {
        let pid_changed = self.pid.is_some() && self.pid != Some(snap.pid);
        let dim_changed = self.dimension != Dimension::Unknown
            && snap.dimension != Dimension::Unknown
            && self.dimension != snap.dimension;
        let teleported_new_world = match (&self.last_player, &snap.player) {
            (Some(prev), Some(cur)) => (cur.x - prev.x).hypot(cur.z - prev.z) > 2500.0,
            _ => false,
        };
        if pid_changed || dim_changed || teleported_new_world {
            self.clear();
        }

        self.pid = Some(snap.pid);
        if snap.dimension != Dimension::Unknown {
            self.dimension = snap.dimension;
        }
        if snap.player.is_some() {
            self.last_player = snap.player.clone();
        }
        let eff_dim = if snap.dimension != Dimension::Unknown {
            snap.dimension
        } else {
            self.dimension
        };
        let eff_player = snap.player.as_ref().or(self.last_player.as_ref());

        // 1. Merge Spawners keyed by (x, y, z)
        for sp in &snap.spawners {
            let key = (sp.x, sp.y, sp.z);
            self.spawners
                .entry(key)
                .and_modify(|prev| {
                    if sp.spawn_delay_ticks.is_some() {
                        prev.spawn_delay_ticks = sp.spawn_delay_ticks;
                        prev.timer_str = sp.timer_str.clone();
                    }
                })
                .or_insert_with(|| sp.clone());
        }
        let mut merged_spawners: Vec<SpawnerResult> = self
            .spawners
            .values()
            .cloned()
            .map(|mut sp| {
                let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) = vector_or_blank(
                    eff_player,
                    sp.x as f64 + 0.5,
                    sp.y as f64,
                    sp.z as f64 + 0.5,
                );
                sp.horiz_dist = horiz;
                sp.dist_str = d_s;
                sp.vert_str = v_s;
                sp.dir_str = dir_s;
                sp.yaw_str = yaw_s;
                sp.pitch_str = pitch_s;
                sp
            })
            .collect();
        merged_spawners.sort_by(|a, b| {
            let da = a.horiz_dist.unwrap_or(f64::INFINITY);
            let db = b.horiz_dist.unwrap_or(f64::INFINITY);
            da.total_cmp(&db).then((a.x, a.y, a.z).cmp(&(b.x, b.y, b.z)))
        });

        // 2. Merge Structures (within 48 blocks, never downgrade specific names)
        for st in &snap.structures {
            let mut matched_idx: Option<usize> = None;
            for (idx, ex) in self.structures.iter().enumerate() {
                let horiz = ((ex.center_x - st.center_x) as f64)
                    .hypot((ex.center_z - st.center_z) as f64);
                let dy = (ex.center_y - st.center_y).abs();
                if horiz <= 48.0 && dy <= 48 {
                    let same_family = ex.structure_type == st.structure_type
                        || (is_bastion_name(&ex.structure_type) && is_bastion_name(&st.structure_type))
                        || structure_specificity(&st.structure_type) <= 1
                        || structure_specificity(&ex.structure_type) <= 1;
                    if same_family {
                        matched_idx = Some(idx);
                        break;
                    }
                }
            }
            if let Some(idx) = matched_idx {
                let ex = &mut self.structures[idx];
                let old_spec = structure_specificity(&ex.structure_type);
                let new_spec = structure_specificity(&st.structure_type);
                if new_spec > old_spec {
                    *ex = st.clone();
                } else if new_spec == old_spec
                    && parse_span_area(&st.span_str) >= parse_span_area(&ex.span_str)
                {
                    *ex = st.clone();
                }
            } else {
                self.structures.push(st.clone());
            }
        }
        for ex in &mut self.structures {
            let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) = vector_or_blank(
                eff_player,
                ex.center_x as f64 + 0.5,
                ex.center_y as f64,
                ex.center_z as f64 + 0.5,
            );
            ex.horiz_dist = horiz;
            ex.dist_str = d_s;
            ex.vert_str = v_s;
            ex.dir_str = dir_s;
            ex.yaw_str = yaw_s;
            ex.pitch_str = pitch_s;
        }
        let mut merged_structures = self.structures.clone();
        merged_structures.sort_by(|a, b| {
            let da = a.horiz_dist.unwrap_or(f64::INFINITY);
            let db = b.horiz_dist.unwrap_or(f64::INFINITY);
            da.total_cmp(&db).then(a.structure_type.cmp(&b.structure_type))
        });

        // 3. Merge Chests keyed by quantized (x, y, z)
        for ch in &snap.chests {
            let key = ((ch.x * 2.0).round() as i32, ch.y, (ch.z * 2.0).round() as i32);
            match self.chests.get_mut(&key) {
                Some(prev) => {
                    if ch.has_target_item || (!prev.has_target_item && ch.is_non_empty) {
                        *prev = ch.clone();
                    }
                }
                None => {
                    self.chests.insert(key, ch.clone());
                }
            }
        }
        let mut merged_chests: Vec<ChestResult> = self
            .chests
            .values()
            .cloned()
            .map(|mut ch| {
                let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) =
                    vector_or_blank(eff_player, ch.x + 0.5, ch.y as f64, ch.z + 0.5);
                ch.horiz_dist = horiz;
                ch.dist_str = d_s;
                ch.vert_str = v_s;
                ch.dir_str = dir_s;
                ch.yaw_str = yaw_s;
                ch.pitch_str = pitch_s;
                ch
            })
            .collect();
        merged_chests.sort_by(|a, b| {
            let da = a.horiz_dist.unwrap_or(f64::INFINITY);
            let db = b.horiz_dist.unwrap_or(f64::INFINITY);
            da.total_cmp(&db)
                .then(a.x.total_cmp(&b.x))
                .then(a.y.cmp(&b.y))
                .then(a.z.total_cmp(&b.z))
        });

        ScanSnapshot {
            pid: snap.pid,
            instance_name: snap.instance_name.clone(),
            dimension: eff_dim,
            player: eff_player.cloned(),
            render_distance: snap.render_distance,
            max_render_blocks: snap.max_render_blocks,
            spawners: merged_spawners,
            structures: merged_structures,
            chests: merged_chests,
            barter_quota: snap.barter_quota.clone(),
            elapsed_sec: snap.elapsed_sec,
            timestamp_str: snap.timestamp_str.clone(),
            trimmed_mb: snap.trimmed_mb,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PlayerBoxCand {
    x: f64,
    y: f64,
    z: f64,
    box_obj_addr: usize,
    box_addr: usize,
    klass_ptr: u32,
}

#[derive(Debug, Clone, Copy)]
struct VerifiedBlockPos {
    x: i32,
    y: i32,
    z: i32,
    pos_obj_addr: usize,
    chunk_idx: usize,
    hdr_off: usize,
}

#[derive(Debug, Clone, Copy)]
struct RawBlockPos {
    x: i32,
    y: i32,
    z: i32,
    pos_obj_addr: usize,
    klass_ptr: u32,
    chunk_idx: usize,
    hdr_off: usize,
}

#[derive(Debug, Clone, Copy)]
struct Arr27Cand {
    arr_addr: usize,
    chunk_idx: usize,
    hdr_off: usize,
}

#[derive(Debug, Clone)]
struct LootStrHit {
    chunk_idx: usize,
    off: usize,
}

#[derive(Debug, Clone)]
struct RawBlockBox {
    bb_addr: usize,
    min_x: i32,
    min_y: i32,
    min_z: i32,
    max_x: i32,
    max_y: i32,
    max_z: i32,
    klass_ptr: u32,
    is_village_core: bool,
    inline_hits: Vec<(usize, &'static str)>,
    oop_buf_base: usize,
    oop_buf: Vec<u8>,
}

#[derive(Clone, Copy)]
struct SpawnerMobHit {
    chunk_idx: usize,
    off: usize,
    mob_id: &'static str,
}

struct ChunkScanResult {
    player_boxes: Vec<PlayerBoxCand>,
    abilities_addrs: Vec<usize>,
    spawner_sigs: Vec<usize>,
    spawner_mob_hits: Vec<SpawnerMobHit>,
    raw_blockboxes: Vec<RawBlockBox>,
    raw_blockpos: Vec<RawBlockPos>,
    arr27_cands: Vec<Arr27Cand>,
    loot_str_hits: Vec<LootStrHit>,
}

// --- Compiled Byte Finders & Regexes ---

fn utf16le_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

fn escape_bytes_regex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 4);
    for &b in bytes {
        let _ = write!(&mut s, "\\x{:02x}", b);
    }
    s
}

struct CompiledPatterns {
    packed_800: memmem::Finder<'static>,
    packed_200: memmem::Finder<'static>,
    packed_27: memmem::Finder<'static>,
    packed_fly_speed: memmem::Finder<'static>,
    packed_walk_speed: memmem::Finder<'static>,
    ascii_chests_slash: memmem::Finder<'static>,
    u16_chests_slash: memmem::Finder<'static>,
    village_core_finders: Vec<memmem::Finder<'static>>,
    bastion_variant_finders: Vec<(memmem::Finder<'static>, &'static str)>,
    fire_res_finders: Vec<memmem::Finder<'static>>,
    ascii_mob_re: Regex,
    u16_mob_re: Regex,
    ascii_struct_re: Regex,
    u16_struct_re: Regex,
    ascii_jigsaw_re: Regex,
    u16_jigsaw_re: Regex,
}

fn patterns() -> &'static CompiledPatterns {
    static PATS: OnceLock<CompiledPatterns> = OnceLock::new();
    PATS.get_or_init(|| {
        let core_markers = [
            b"meeting_point".to_vec(),
            utf16le_bytes("meeting_point"),
            b"town_center".to_vec(),
            utf16le_bytes("town_center"),
            b"/well".to_vec(),
            utf16le_bytes("/well"),
        ];

        let struct_keys = [
            "bastion_remnant",
            "buried_treasure",
            "pillager_outpost",
            "woodland_mansion",
            "desert_pyramid",
            "jungle_pyramid",
            "nether_fossil",
            "ruined_portal",
            "ocean_ruin",
            "stronghold",
            "mineshaft",
            "shipwreck",
            "swamp_hut",
            "fortress",
            "monument",
            "endcity",
            "village",
            "igloo",
        ];
        let jigsaw_keys = [
            "woodland_mansion/",
            "pillager_outpost/",
            "underwater_ruin/",
            "ruined_portal/",
            "nether_fossil/",
            "shipwreck/",
            "end_city/",
            "bastion/",
            "village/",
            "igloo/",
        ];

        let u16_mc = escape_bytes_regex(&utf16le_bytes("minecraft:"));
        let ascii_struct_pat = format!("(?:minecraft:)?({})", struct_keys.join("|"));
        let u16_struct_alts: Vec<String> = struct_keys
            .iter()
            .map(|k| escape_bytes_regex(&utf16le_bytes(k)))
            .collect();
        let u16_struct_pat = format!("(?:{u16_mc})?({})", u16_struct_alts.join("|"));

        let ascii_jigsaw_pat = format!("(?:minecraft:)?({})", jigsaw_keys.join("|"));
        let u16_jigsaw_alts: Vec<String> = jigsaw_keys
            .iter()
            .map(|k| escape_bytes_regex(&utf16le_bytes(k)))
            .collect();
        let u16_jigsaw_pat = format!("(?:{u16_mc})?({})", u16_jigsaw_alts.join("|"));

        let build_re = |pat: &str| {
            RegexBuilder::new(pat)
                .unicode(false)
                .build()
                .expect("valid byte regex")
        };

        let bastion_markers: [(&str, &'static str); 8] = [
            ("bastion/treasure", "Bastion (Treasure)"),
            ("chests/bastion_treasure", "Bastion (Treasure)"),
            ("bastion/bridge", "Bastion (Bridge)"),
            ("chests/bastion_bridge", "Bastion (Bridge)"),
            ("bastion/hoglin_stable", "Bastion (Hoglin Stables)"),
            ("chests/bastion_hoglin_stable", "Bastion (Hoglin Stables)"),
            ("bastion/units", "Bastion (Housing)"),
            ("chests/bastion_other", "Bastion (Housing)"),
        ];
        let mut bastion_variant_finders = Vec::with_capacity(bastion_markers.len() * 2);
        for (pat, label) in bastion_markers {
            bastion_variant_finders.push((memmem::Finder::new(pat.as_bytes()).into_owned(), label));
            bastion_variant_finders.push((memmem::Finder::new(&utf16le_bytes(pat)).into_owned(), label));
        }
        let fire_res_finders = vec![
            memmem::Finder::new(b"fire_resistance").into_owned(),
            memmem::Finder::new(&utf16le_bytes("fire_resistance")).into_owned(),
        ];

        CompiledPatterns {
            packed_800: memmem::Finder::new(&PACKED_800).into_owned(),
            packed_200: memmem::Finder::new(&PACKED_200).into_owned(),
            packed_27: memmem::Finder::new(&PACKED_27).into_owned(),
            packed_fly_speed: memmem::Finder::new(&PACKED_FLY_SPEED).into_owned(),
            packed_walk_speed: memmem::Finder::new(&PACKED_WALK_SPEED).into_owned(),
            ascii_chests_slash: memmem::Finder::new(b"chests/").into_owned(),
            u16_chests_slash: memmem::Finder::new(&utf16le_bytes("chests/")).into_owned(),
            village_core_finders: core_markers
                .into_iter()
                .map(|m| memmem::Finder::new(&m).into_owned())
                .collect(),
            bastion_variant_finders,
            fire_res_finders,
            ascii_mob_re: build_re(r"minecraft:([a-z0-9_]{2,32})"),
            u16_mob_re: build_re(&format!("{u16_mc}((?:[a-z0-9_]\\x00){{2,32}})")),
            ascii_struct_re: build_re(&ascii_struct_pat),
            u16_struct_re: build_re(&u16_struct_pat),
            ascii_jigsaw_re: build_re(&ascii_jigsaw_pat),
            u16_jigsaw_re: build_re(&u16_jigsaw_pat),
        }
    })
}

fn is_non_mob_id(eid: &str) -> bool {
    matches!(
        eid,
        "spawner"
            | "mob_spawner"
            | "air"
            | "stone"
            | "cobblestone"
            | "mossy_cobblestone"
            | "chest"
            | "chests"
            | "barrel"
            | "entities"
            | "blocks"
            | "items"
            | "structures"
            | "loot_tables"
            | "textures"
            | "sounds"
            | "nether_bricks"
            | "overworld"
            | "the_nether"
            | "the_end"
            | "empty"
            | "default"
            | "block"
            | "item"
            | "tile"
            | "player"
            | "iron_ingot"
            | "gold_ingot"
            | "diamond"
            | "bread"
            | "emerald"
            | "obsidian"
            | "flint_and_steel"
            | "ender_pearl"
            | "fortress"
            | "bastion_remnant"
            | "stronghold"
            | "village"
            | "mineshaft"
            | "monument"
            | "mansion"
            | "endcity"
            | "ruined_portal"
            | "buried_treasure"
            | "shipwreck"
            | "ocean_ruin"
            | "pillager_outpost"
            | "desert_pyramid"
            | "jungle_pyramid"
            | "igloo"
            | "swamp_hut"
            | "nether_fossil"
    )
}

fn format_title_id(raw: &str) -> String {
    raw.split('_')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let mut cs = p.chars();
            match cs.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), cs.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_target_item(id: &str) -> bool {
    matches!(
        id,
        "iron_ingot"
            | "obsidian"
            | "gold_ingot"
            | "cooked_cod"
            | "cooked_salmon"
            | "tnt"
            | "diamond"
            | "arrow"
            | "iron_nugget"
            | "gold_nugget"
            | "string"
            | "spectral_arrow"
            | "crying_obsidian"
            | "crossbow"
            | "gold_block"
            | "cooked_porkchop"
            | "iron_block"
            | "golden_carrot"
    )
}

fn format_item_display_name(id: &str) -> String {
    match id {
        "tnt" => "TNT".to_string(),
        "gold_block" => "Block of Gold".to_string(),
        "iron_block" => "Block of Iron".to_string(),
        "flint_and_steel" => "Flint and Steel".to_string(),
        _ => format_title_id(id),
    }
}

fn structure_display_name(sid: &str) -> Option<&'static str> {
    Some(match sid {
        "fortress" => "Nether Fortress",
        "bastion_remnant" => "Bastion Remnant",
        "stronghold" => "Stronghold",
        "village" => "Village",
        "mineshaft" => "Mineshaft",
        "monument" => "Ocean Monument",
        "mansion" => "Woodland Mansion",
        "endcity" => "End City",
        "ruined_portal" => "Ruined Portal",
        "buried_treasure" => "Buried Treasure",
        "shipwreck" => "Shipwreck",
        "ocean_ruin" => "Ocean Ruin",
        "pillager_outpost" => "Pillager Outpost",
        "desert_pyramid" => "Desert Temple",
        "jungle_pyramid" => "Jungle Temple",
        "igloo" => "Igloo",
        "swamp_hut" => "Witch Hut",
        "nether_fossil" => "Nether Fossil",
        _ => return None,
    })
}

fn jigsaw_display_name(pref: &str) -> Option<&'static str> {
    Some(match pref {
        "village/" => "Village",
        "bastion/" => "Bastion Remnant",
        "ruined_portal/" => "Ruined Portal",
        "pillager_outpost/" => "Pillager Outpost",
        "igloo/" => "Igloo",
        "shipwreck/" => "Shipwreck",
        "underwater_ruin/" => "Ocean Ruin",
        "end_city/" => "End City",
        "woodland_mansion/" => "Woodland Mansion",
        "nether_fossil/" => "Nether Fossil",
        _ => return None,
    })
}

#[inline]
fn is_ident_byte(b: u8) -> bool {
    matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_')
}

#[inline]
fn is_u16_ident_at(buf: &[u8], off: usize) -> bool {
    off + 1 < buf.len() && buf[off + 1] == 0 && is_ident_byte(buf[off])
}

fn decode_u16le_ascii(raw: &[u8]) -> String {
    let mut s = String::with_capacity(raw.len() / 2);
    for pair in raw.chunks_exact(2) {
        s.push(pair[0] as char);
    }
    s
}

// --- Distance, Compass & F3 Yaw/Pitch Formatting ---

/// Compute Euclidean chunk coordinates `(chunk_x, chunk_z)`, local chunk-relative `(rel_x, rel_z)` in `0..=15`,
/// and formatted `"C: <chunk_x>, <chunk_z> (<rel_x>, <rel_z>)"`.
pub fn compute_chunk_coords(x: i32, z: i32) -> (i32, i32, i32, i32, String) {
    let chunk_x = x.div_euclid(16);
    let chunk_z = z.div_euclid(16);
    let rel_x = x.rem_euclid(16);
    let rel_z = z.rem_euclid(16);
    let chunk_str = format!("C: {chunk_x}, {chunk_z} ({rel_x}, {rel_z})");
    (chunk_x, chunk_z, rel_x, rel_z, chunk_str)
}

/// Compute Minecraft F3 Yaw (`-180°` to `+180°`) from `(px, pz)` toward `(tx, tz)`:
/// South (`+Z`) = `0°`, West (`-X`) = `+90°`, East (`+X`) = `-90°`, North (`-Z`) = `±180°`.
pub fn compute_mc_yaw(px: f64, pz: f64, tx: f64, tz: f64) -> f64 {
    (-(tx - px)).atan2(tz - pz).to_degrees()
}

/// Compute Minecraft F3 Pitch (`-90°` to `+90°`) from `(px, py, pz)` toward `(tx, ty, tz)`:
/// looking down is positive, looking up is negative.
pub fn compute_mc_pitch(px: f64, py: f64, pz: f64, tx: f64, ty: f64, tz: f64) -> f64 {
    (-(ty - py)).atan2((tx - px).hypot(tz - pz)).to_degrees()
}

pub fn format_vector(
    px: f64,
    py: f64,
    pz: f64,
    tx: f64,
    ty: f64,
    tz: f64,
) -> (String, String, String, String, String) {
    let dx = tx - px;
    let dz = tz - pz;
    let horiz = dx.hypot(dz);
    let dist_str = format!("{horiz:.1}m");

    let dy = (ty - py).round() as i32;
    let vert_str = if dy > 0 {
        format!("↑{dy}")
    } else if dy < 0 {
        format!("↓{}", dy.abs())
    } else {
        "•0".to_string()
    };

    let (dir_str, yaw_str) = if horiz < 0.05 {
        ("•".to_string(), "•".to_string())
    } else {
        let angle = dx.atan2(-dz).to_degrees().rem_euclid(360.0);
        let dir = COMPASS_DIRS[(((angle + 22.5) / 45.0) as usize) % 8].to_string();
        let yaw = compute_mc_yaw(px, pz, tx, tz);
        let y_str = if yaw.abs() < 0.05 {
            "0.0°".to_string()
        } else {
            format!("{yaw:+.1}°")
        };
        (dir, y_str)
    };

    let pitch_str = if horiz < 0.05 && (ty - py).abs() < 0.05 {
        "•".to_string()
    } else {
        let pitch = compute_mc_pitch(px, py, pz, tx, ty, tz);
        if pitch.abs() < 0.05 {
            "0.0°".to_string()
        } else {
            format!("{pitch:+.1}°")
        }
    };

    (dist_str, vert_str, dir_str, yaw_str, pitch_str)
}

fn vector_or_blank(
    player: Option<&PlayerPosition>,
    tx: f64,
    ty: f64,
    tz: f64,
) -> (Option<f64>, String, String, String, String, String) {
    let Some(p) = player else {
        return (None, "-".into(), "-".into(), "-".into(), "-".into(), "-".into());
    };
    let horiz = (tx - p.x).hypot(tz - p.z);
    let (d_s, v_s, dir_s, yaw_s, pitch_s) = format_vector(p.x, p.y, p.z, tx, ty, tz);
    (Some(horiz), d_s, v_s, dir_s, yaw_s, pitch_s)
}

// --- Sub-window & OOP Graph Traversal ---

fn read_slice_from_chunks<'a>(
    chunks: &'a [(usize, Vec<u8>)],
    chunk_starts: &[usize],
    addr: usize,
    size: usize,
) -> Option<&'a [u8]> {
    let c_pos = chunk_starts.partition_point(|&s| s <= addr);
    if c_pos == 0 {
        return None;
    }
    let (c_addr, ref buf) = chunks[c_pos - 1];
    let off = addr.checked_sub(c_addr)?;
    let end = off.checked_add(size)?;
    if end <= buf.len() {
        Some(&buf[off..end])
    } else {
        None
    }
}

fn get_sub_window<F>(
    chunk_addr: usize,
    buf: &[u8],
    read_slice: &F,
    center_addr: usize,
    radius: usize,
) -> (usize, Vec<u8>)
where
    F: Fn(usize, usize) -> Option<Vec<u8>> + Sync,
{
    let raw_start = center_addr.saturating_sub(radius);
    let win_start = raw_start + ((center_addr - raw_start) % 4);
    let win_end = center_addr.saturating_add(radius);
    let chunk_end = chunk_addr.saturating_add(buf.len());

    if win_start >= chunk_addr && win_end <= chunk_end {
        let s = win_start - chunk_addr;
        let e = win_end - chunk_addr;
        return (win_start, buf[s..e].to_vec());
    }

    if let Some(fetched) = read_slice(win_start, win_end.saturating_sub(win_start)) {
        return (win_start, fetched);
    }

    let mut fb_start = chunk_addr.max(win_start);
    fb_start += (center_addr.wrapping_sub(fb_start)) % 4;
    let fb_end = chunk_end.min(win_end);
    if fb_end >= fb_start + 24 {
        return (
            fb_start,
            buf[(fb_start - chunk_addr)..(fb_end - chunk_addr)].to_vec(),
        );
    }
    (win_start, Vec::new())
}

fn extract_object_oop_fields(obj_bytes: &[u8]) -> Vec<u32> {
    if obj_bytes.len() < 16 {
        return Vec::new();
    }
    let Some(mark) = read_u64_le(obj_bytes, 0) else {
        return Vec::new();
    };
    let Some(klass) = read_u32_le(obj_bytes, 8) else {
        return Vec::new();
    };
    if !is_valid_hotspot_header(mark, klass) {
        return Vec::new();
    }

    let n_words = obj_bytes.len() / 4;
    let arr_len = if n_words > 4 {
        read_u32_le(obj_bytes, 12).unwrap_or(0)
    } else {
        0
    };
    let mut oops = Vec::new();

    if (1..=128).contains(&arr_len) && obj_bytes.len() >= 20 {
        let limit = n_words.min(4 + arr_len as usize);
        for k in 4..limit {
            let v = read_u32_le(obj_bytes, k * 4).unwrap_or(0);
            if v >= 0x0001_0000 {
                oops.push(v);
            }
        }
    }

    for k in 3..n_words.min(32) {
        let v = read_u32_le(obj_bytes, k * 4).unwrap_or(0);
        if v >= 0x0001_0000 {
            oops.push(v);
        }
    }
    oops
}

fn walk_oop_graph_for_match<F, M>(
    start_addrs: &[usize],
    matcher: M,
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
    max_hops: usize,
    max_nodes: usize,
) -> Option<String>
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
    M: Fn(&[u8]) -> Option<String>,
{
    let mut visited: HashSet<usize> = HashSet::new();
    let mut queue: Vec<(usize, usize)> = Vec::new();

    for &sa in start_addrs {
        if sa > 0 && visited.insert(sa) {
            queue.push((sa, 0));
        }
    }

    let mut q_idx = 0usize;
    while q_idx < queue.len() && visited.len() <= max_nodes {
        let (addr, depth) = queue[q_idx];
        q_idx += 1;
        if !region_idx.contains(addr, 24) {
            continue;
        }
        let Some(obj_bytes) = read_slice(addr, 256) else {
            continue;
        };
        if obj_bytes.len() < 16 {
            continue;
        }
        if let Some(hit) = matcher(&obj_bytes) {
            return Some(hit);
        }
        if depth >= max_hops {
            continue;
        }
        for oop in extract_object_oop_fields(&obj_bytes) {
            let Some(child_addr) = region_idx.resolve_oop(oop, oop_cfg, 24) else {
                continue;
            };
            if visited.insert(child_addr) {
                queue.push((child_addr, depth + 1));
            }
        }
    }
    None
}

// --- Parallel Pass 1: Box, 1.16.1 MobSpawnerLogic Layout & BlockBox ---

fn is_valid_player_box(vals: &[f64; 6]) -> bool {
    let [min_x, min_y, min_z, max_x, max_y, max_z] = *vals;
    if !vals.iter().all(|v| v.is_finite()) {
        return false;
    }
    if !(COORD_MIN as f64..=COORD_MAX as f64).contains(&min_x)
        || !(COORD_MIN as f64..=COORD_MAX as f64).contains(&max_x)
        || !(COORD_MIN as f64..=COORD_MAX as f64).contains(&min_z)
        || !(COORD_MIN as f64..=COORD_MAX as f64).contains(&max_z)
    {
        return false;
    }
    if !(PLAYER_BOX_MIN_Y..=PLAYER_BOX_MAX_Y).contains(&min_y)
        || !(PLAYER_BOX_MIN_Y..=PLAYER_BOX_MAX_Y).contains(&max_y)
    {
        return false;
    }

    let dx = max_x - min_x;
    let dy = max_y - min_y;
    let dz = max_z - min_z;
    if (dx - PLAYER_BOX_WIDTH_F32).abs() >= 0.005 || (dz - PLAYER_BOX_WIDTH_F32).abs() >= 0.005 {
        return false;
    }
    PLAYER_HEIGHTS.iter().any(|&h| (dy - h).abs() < 0.015)
}

fn contains_spawner_multiset(words: &[i32]) -> bool {
    let mut c200 = 0u32;
    let mut c800 = 0u32;
    let mut c4 = 0u32;
    let mut c6 = 0u32;
    let mut c16 = 0u32;
    for &w in words {
        match w {
            200 => c200 += 1,
            800 => c800 += 1,
            4 => c4 += 1,
            6 => c6 += 1,
            16 => c16 += 1,
            _ => {}
        }
    }
    c200 >= 1 && c800 >= 1 && c4 >= 2 && c6 >= 1 && c16 >= 1
}

/// Match 1.16.1 MobSpawnerLogic field layout:
/// 1) Forward exact: [4, 16, 6, 4, 800, spawnDelay (0..=800), 200]
/// 2) Reverse layout: [200, spawnDelay (0..=800), 800, 4, 6, 16, 4]
/// 3) General HotSpot reordered multiset fallback within 10-i32 window
fn find_spawner_signatures_in_chunk(chunk_addr: usize, buf: &[u8]) -> Vec<usize> {
    let pats = patterns();
    let mut hits = Vec::new();
    let buf_len = buf.len();

    for offset in pats.packed_800.find_iter(buf) {
        // Quick presence check for minSpawnDelay = 200 within [-48, +52]
        let q_start = offset.saturating_sub(48);
        let q_end = (offset + 52).min(buf_len);
        if pats.packed_200.find(&buf[q_start..q_end]).is_none() {
            continue;
        }

        // Check 1: True 1.16.1 intermediary order [4, 16, 6, 4, 800, spawnDelay(0..=800), 200]
        if offset >= 16 && offset + 12 <= buf_len {
            let f0 = read_i32_le(buf, offset - 16).unwrap_or(-1);
            let f1 = read_i32_le(buf, offset - 12).unwrap_or(-1);
            let f2 = read_i32_le(buf, offset - 8).unwrap_or(-1);
            let f3 = read_i32_le(buf, offset - 4).unwrap_or(-1);
            let delay = read_i32_le(buf, offset + 4).unwrap_or(-1);
            let min_delay = read_i32_le(buf, offset + 8).unwrap_or(-1);
            if f0 == 4
                && f1 == 16
                && f2 == 6
                && f3 == 4
                && (0..=800).contains(&delay)
                && min_delay == 200
            {
                hits.push(chunk_addr + offset);
                continue;
            }
        }

        // Check 2: Reverse order [200, spawnDelay(0..=800), 800, 4, 6, 16, 4]
        if offset >= 8 && offset + 20 <= buf_len {
            let min_delay = read_i32_le(buf, offset - 8).unwrap_or(-1);
            let delay = read_i32_le(buf, offset - 4).unwrap_or(-1);
            let r0 = read_i32_le(buf, offset + 4).unwrap_or(-1);
            let r1 = read_i32_le(buf, offset + 8).unwrap_or(-1);
            let r2 = read_i32_le(buf, offset + 12).unwrap_or(-1);
            let r3 = read_i32_le(buf, offset + 16).unwrap_or(-1);
            if min_delay == 200
                && (0..=800).contains(&delay)
                && r0 == 4
                && r1 == 6
                && r2 == 16
                && r3 == 4
            {
                hits.push(chunk_addr + offset);
                continue;
            }
        }

        // Check 3: HotSpot custom reordered int32 window fallback
        let mut win_start = offset.saturating_sub(36);
        win_start += (offset - win_start) % 4;
        let win_end = (offset + 40).min(buf_len);
        let n_words = (win_end.saturating_sub(win_start)) / 4;
        if n_words >= 6 {
            let mut words = Vec::with_capacity(n_words);
            for k in 0..n_words {
                words.push(read_i32_le(buf, win_start + k * 4).unwrap_or(0));
            }
            let matched = if words.len() <= 10 {
                contains_spawner_multiset(&words)
            } else {
                words.windows(10).any(contains_spawner_multiset)
            };
            if matched {
                hits.push(chunk_addr + offset);
            }
        }
    }

    hits
}

fn match_structure_hits_in_bytes(window: &[u8], center_rel: usize) -> Vec<(usize, &'static str)> {
    let pats = patterns();
    let mut hits: Vec<(usize, &'static str)> = Vec::new();

    for cap in pats.ascii_struct_re.captures_iter(window) {
        let whole = cap.get(0).unwrap();
        let g = cap.get(1).unwrap();
        if (whole.start() > 0 && is_ident_byte(window[whole.start() - 1]))
            || (whole.end() < window.len() && is_ident_byte(window[whole.end()]))
        {
            continue;
        }
        let sid = std::str::from_utf8(g.as_bytes()).unwrap_or("");
        if let Some(name) = structure_display_name(sid) {
            hits.push((whole.start().abs_diff(center_rel), name));
        }
    }

    for cap in pats.u16_struct_re.captures_iter(window) {
        let whole = cap.get(0).unwrap();
        let g = cap.get(1).unwrap();
        if (whole.start() >= 2 && is_u16_ident_at(window, whole.start() - 2))
            || is_u16_ident_at(window, whole.end())
        {
            continue;
        }
        let sid = decode_u16le_ascii(g.as_bytes());
        if let Some(name) = structure_display_name(&sid) {
            hits.push((whole.start().abs_diff(center_rel), name));
        }
    }

    for cap in pats.ascii_jigsaw_re.captures_iter(window) {
        let whole = cap.get(0).unwrap();
        let g = cap.get(1).unwrap();
        if whole.start() > 0 && is_ident_byte(window[whole.start() - 1]) {
            continue;
        }
        let pref = std::str::from_utf8(g.as_bytes()).unwrap_or("");
        if let Some(name) = jigsaw_display_name(pref) {
            hits.push((whole.start().abs_diff(center_rel), name));
        }
    }

    for cap in pats.u16_jigsaw_re.captures_iter(window) {
        let whole = cap.get(0).unwrap();
        let g = cap.get(1).unwrap();
        if whole.start() >= 2 && is_u16_ident_at(window, whole.start() - 2) {
            continue;
        }
        let pref = decode_u16le_ascii(g.as_bytes());
        if let Some(name) = jigsaw_display_name(&pref) {
            hits.push((whole.start().abs_diff(center_rel), name));
        }
    }

    hits.sort_unstable_by_key(|&(d, _)| d);
    hits
}

fn has_village_core_marker(window: &[u8]) -> bool {
    let pats = patterns();
    pats.village_core_finders
        .iter()
        .any(|f| f.find(window).is_some())
}

fn try_eval_player_box(
    chunk_addr: usize,
    buf: &[u8],
    hdr_off: usize,
    seen_box_offs: &mut HashSet<usize>,
    player_boxes: &mut Vec<PlayerBoxCand>,
) {
    let box_off = hdr_off + 16;
    if !seen_box_offs.insert(box_off) {
        return;
    }
    let Some((klass, vals)) = read_hotspot_box(buf, hdr_off) else {
        return;
    };
    if !is_valid_player_box(&vals) {
        return;
    }
    let cx = (vals[0] + vals[3]) * 0.5;
    let cy = vals[1];
    let cz = (vals[2] + vals[5]) * 0.5;
    if cx.abs() <= 0.5 && cz.abs() <= 0.5 {
        return;
    }
    player_boxes.push(PlayerBoxCand {
        x: cx,
        y: cy,
        z: cz,
        box_obj_addr: chunk_addr + hdr_off,
        box_addr: chunk_addr + box_off,
        klass_ptr: klass,
    });
}

fn find_player_abilities_in_chunk(chunk_addr: usize, buf: &[u8]) -> Vec<usize> {
    let pats = patterns();
    let mut abilities = Vec::new();
    let buf_len = buf.len();
    for idx in pats.packed_fly_speed.find_iter(buf) {
        let win_s = idx.saturating_sub(32);
        let win_e = (idx + 36).min(buf_len);
        if pats.packed_walk_speed.find(&buf[win_s..win_e]).is_none() {
            continue;
        }
        let mut back = 12usize;
        while back <= 48 {
            let Some(h_off) = idx.checked_sub(back) else {
                break;
            };
            if let (Some(m), Some(k)) = (read_u64_le(buf, h_off), read_u32_le(buf, h_off + 8)) {
                if is_valid_hotspot_header_at(chunk_addr + h_off, m, k) {
                    abilities.push(chunk_addr + h_off);
                    break;
                }
            }
            back += 4;
        }
    }
    abilities
}

fn find_arr27_in_chunk(chunk_idx: usize, chunk_addr: usize, buf: &[u8]) -> Vec<Arr27Cand> {
    let pats = patterns();
    let mut out = Vec::new();
    let mut seen: HashSet<usize> = HashSet::new();
    let buf_len = buf.len();
    for idx in pats.packed_27.find_iter(buf) {
        let Some(hdr_off) = idx.checked_sub(12) else {
            continue;
        };
        if hdr_off + 124 > buf_len || !seen.insert(hdr_off) {
            continue;
        }
        let (Some(m), Some(k)) = (read_u64_le(buf, hdr_off), read_u32_le(buf, hdr_off + 8)) else {
            continue;
        };
        if !is_valid_hotspot_header_at(chunk_addr + hdr_off, m, k) {
            continue;
        }
        let valid_slots = (0..27).all(|s| {
            let v = read_u32_le(buf, hdr_off + 16 + s * 4).unwrap_or(0);
            v == 0 || v >= 0x0001_0000
        });
        if valid_slots {
            out.push(Arr27Cand {
                arr_addr: chunk_addr + hdr_off,
                chunk_idx,
                hdr_off,
            });
        }
    }
    out
}

fn find_chest_loot_hits_in_chunk(chunk_idx: usize, _chunk_addr: usize, buf: &[u8]) -> Vec<LootStrHit> {
    let pats = patterns();
    let mut out = Vec::new();
    let mut last_ascii: Option<usize> = None;

    for off in pats.ascii_chests_slash.find_iter(buf) {
        if last_ascii.map_or(false, |prev| off.saturating_sub(prev) <= 32) {
            continue;
        }
        out.push(LootStrHit { chunk_idx, off });
        last_ascii = Some(off);
    }

    let mut last_u16: Option<usize> = None;
    for off in pats.u16_chests_slash.find_iter(buf) {
        if last_u16.map_or(false, |prev| off.saturating_sub(prev) <= 32) {
            continue;
        }
        out.push(LootStrHit { chunk_idx, off });
        last_u16 = Some(off);
    }

    out
}

fn try_eval_blockbox_at(
    chunk_addr: usize,
    buf: &[u8],
    hdr_off: usize,
    expected_klass: Option<u32>,
    seen_bb_keys: &mut HashSet<(u32, [i32; 6])>,
    out: &mut Vec<RawBlockBox>,
) {
    let Some((klass, vals)) = read_hotspot_blockbox(buf, hdr_off) else {
        return;
    };
    if let Some(expected_k) = expected_klass {
        if klass != expected_k {
            return;
        }
    }
    let [min_x, min_y, min_z, max_x, max_y, max_z] = vals;
    if min_x == 0 && min_y == 0 && min_z == 0 {
        return;
    }
    if !(COORD_MIN <= min_x && min_x < max_x && max_x <= COORD_MAX)
        || !(Y_MIN <= min_y && min_y < max_y && max_y <= Y_MAX)
        || !(COORD_MIN <= min_z && min_z < max_z && max_z <= COORD_MAX)
    {
        return;
    }
    let dx = max_x - min_x;
    let dy = max_y - min_y;
    let dz = max_z - min_z;
    if !(4..=320).contains(&dx) || !(3..=200).contains(&dy) || !(4..=320).contains(&dz) {
        return;
    }
    if !seen_bb_keys.insert((klass, vals)) {
        return;
    }

    out.push(RawBlockBox {
        bb_addr: chunk_addr + hdr_off,
        min_x,
        min_y,
        min_z,
        max_x,
        max_y,
        max_z,
        klass_ptr: klass,
        is_village_core: false,
        inline_hits: Vec::new(),
        oop_buf_base: 0,
        oop_buf: Vec::new(),
    });
}

fn populate_blockbox_metadata<F>(
    boxes: &mut Vec<RawBlockBox>,
    chunks: &[(usize, Vec<u8>)],
    chunk_starts: &[usize],
    read_slice: &F,
) where
    F: Fn(usize, usize) -> Option<Vec<u8>> + Sync,
{
    boxes.par_iter_mut().for_each(|rb| {
        let c_pos = chunk_starts.partition_point(|&s| s <= rb.bb_addr);
        let (sub_base, sub_buf) = if c_pos > 0 {
            let (c_addr, ref buf) = chunks[c_pos - 1];
            if rb.bb_addr >= c_addr && rb.bb_addr < c_addr + buf.len() {
                get_sub_window(c_addr, buf, read_slice, rb.bb_addr, STRUCTURE_OOP_RADIUS)
            } else {
                let win_start = rb.bb_addr.saturating_sub(STRUCTURE_OOP_RADIUS);
                let win = read_slice(win_start, STRUCTURE_OOP_RADIUS * 2).unwrap_or_default();
                (win_start, win)
            }
        } else {
            let win_start = rb.bb_addr.saturating_sub(STRUCTURE_OOP_RADIUS);
            let win = read_slice(win_start, STRUCTURE_OOP_RADIUS * 2).unwrap_or_default();
            (win_start, win)
        };
        if sub_buf.is_empty() {
            return;
        }
        let bb_rel = rb.bb_addr.saturating_sub(sub_base);
        let inl_start = bb_rel.saturating_sub(STRUCTURE_INLINE_RADIUS);
        let inl_end = (bb_rel + STRUCTURE_INLINE_RADIUS).min(sub_buf.len());
        rb.inline_hits =
            match_structure_hits_in_bytes(&sub_buf[inl_start..inl_end], bb_rel - inl_start);
        let core_start = bb_rel.saturating_sub(STRUCTURE_CORE_RADIUS);
        let core_end = (bb_rel + STRUCTURE_CORE_RADIUS).min(sub_buf.len());
        rb.is_village_core = has_village_core_marker(&sub_buf[core_start..core_end]);
        rb.oop_buf_base = sub_base;
        rb.oop_buf = sub_buf;
    });
    boxes.retain(|rb| !rb.oop_buf.is_empty());
}

fn scan_chunk_single_pass(
    chunk_idx: usize,
    chunk_addr: usize,
    buf: &[u8],
    need_player_scan: bool,
    cached_box_klass: Option<u32>,
    cached_bb_klass: Option<u32>,
    cached_bp_klass: Option<u32>,
    scan_chests: bool,
) -> ChunkScanResult {
    let mut player_boxes: Vec<PlayerBoxCand> = Vec::new();
    let mut seen_box_offs: HashSet<usize> = HashSet::new();
    let mut abilities_addrs: Vec<usize> = Vec::new();

    let mut raw_blockboxes: Vec<RawBlockBox> = Vec::new();
    let mut seen_bb_keys: HashSet<(u32, [i32; 6])> = HashSet::new();

    let mut raw_blockpos: Vec<RawBlockPos> = Vec::new();
    let mut seen_bp_offs: HashSet<usize> = HashSet::new();

    let try_eval_bp = |hdr_off: usize, expected: Option<u32>, out: &mut Vec<RawBlockPos>, seen: &mut HashSet<usize>| {
        let Some((klass, x, y, z)) = read_hotspot_blockpos(buf, hdr_off) else {
            return;
        };
        if let Some(ek) = expected {
            if klass != ek {
                return;
            }
        }
        if !is_sane_blockpos(x, y, z) || !seen.insert(hdr_off) {
            return;
        }
        out.push(RawBlockPos {
            x,
            y,
            z,
            pos_obj_addr: chunk_addr + hdr_off,
            klass_ptr: klass,
            chunk_idx,
            hdr_off,
        });
    };

    if need_player_scan {
        if let Some(bk) = cached_box_klass {
            let needle = bk.to_le_bytes();
            for idx in memmem::find_iter(buf, &needle) {
                if let Some(hdr_off) = idx.checked_sub(8) {
                    try_eval_player_box(
                        chunk_addr,
                        buf,
                        hdr_off,
                        &mut seen_box_offs,
                        &mut player_boxes,
                    );
                }
            }
        }
        abilities_addrs = find_player_abilities_in_chunk(chunk_addr, buf);
    }

    if let Some(bbk) = cached_bb_klass {
        let needle = bbk.to_le_bytes();
        for idx in memmem::find_iter(buf, &needle) {
            if let Some(hdr_off) = idx.checked_sub(8) {
                try_eval_blockbox_at(
                    chunk_addr,
                    buf,
                    hdr_off,
                    Some(bbk),
                    &mut seen_bb_keys,
                    &mut raw_blockboxes,
                );
            }
        }
    }

    if let Some(bpk) = cached_bp_klass {
        let needle = bpk.to_le_bytes();
        for idx in memmem::find_iter(buf, &needle) {
            if let Some(hdr_off) = idx.checked_sub(8) {
                try_eval_bp(hdr_off, Some(bpk), &mut raw_blockpos, &mut seen_bp_offs);
            }
        }
    }

    let need_uncached_box = need_player_scan && player_boxes.is_empty();
    let need_uncached_bb = cached_bb_klass.is_none();
    let need_uncached_bp = cached_bp_klass.is_none();

    if need_uncached_box || need_uncached_bb || need_uncached_bp {
        // Single 8-byte-aligned pass matching all 5 HotSpot mark literals (0x01, 0x09, 0x11, 0x19, 0x05)
        // instead of 5 separate full-chunk memmem scans.
        let mut hdr_off = (8 - (chunk_addr & 7)) & 7;
        let limit = buf.len().saturating_sub(12);
        while hdr_off <= limit {
            let mark = u64::from_le_bytes([
                buf[hdr_off],
                buf[hdr_off + 1],
                buf[hdr_off + 2],
                buf[hdr_off + 3],
                buf[hdr_off + 4],
                buf[hdr_off + 5],
                buf[hdr_off + 6],
                buf[hdr_off + 7],
            ]);
            if matches!(mark, 1 | 9 | 17 | 25 | 5) {
                if need_uncached_box {
                    try_eval_player_box(
                        chunk_addr,
                        buf,
                        hdr_off,
                        &mut seen_box_offs,
                        &mut player_boxes,
                    );
                }
                if need_uncached_bb {
                    try_eval_blockbox_at(
                        chunk_addr,
                        buf,
                        hdr_off,
                        None,
                        &mut seen_bb_keys,
                        &mut raw_blockboxes,
                    );
                }
                if need_uncached_bp {
                    try_eval_bp(hdr_off, None, &mut raw_blockpos, &mut seen_bp_offs);
                }
            }
            hdr_off += 8;
        }
    }

    let spawner_sigs = find_spawner_signatures_in_chunk(chunk_addr, buf);
    let spawner_mob_hits = find_spawner_mob_hits_in_chunk(chunk_idx, buf);
    let (arr27_cands, loot_str_hits) = if scan_chests {
        (
            find_arr27_in_chunk(chunk_idx, chunk_addr, buf),
            find_chest_loot_hits_in_chunk(chunk_idx, chunk_addr, buf),
        )
    } else {
        (Vec::new(), Vec::new())
    };

    ChunkScanResult {
        player_boxes,
        abilities_addrs,
        spawner_sigs,
        spawner_mob_hits,
        raw_blockboxes,
        raw_blockpos,
        arr27_cands,
        loot_str_hits,
    }
}

fn extract_all_blockpos_by_klass(
    chunks: &[(usize, Vec<u8>)],
    bp_klass: u32,
) -> Vec<VerifiedBlockPos> {
    let needle = bp_klass.to_le_bytes();
    chunks
        .par_iter()
        .enumerate()
        .flat_map(|(c_idx, (c_addr, buf))| {
            let mut out = Vec::new();
            let mut seen: HashSet<usize> = HashSet::new();
            for idx in memmem::find_iter(buf, &needle) {
                let Some(hdr_off) = idx.checked_sub(8) else {
                    continue;
                };
                let Some((klass, x, y, z)) = read_hotspot_blockpos(buf, hdr_off) else {
                    continue;
                };
                if klass == bp_klass && is_sane_blockpos(x, y, z) && seen.insert(hdr_off) {
                    out.push(VerifiedBlockPos {
                        x,
                        y,
                        z,
                        pos_obj_addr: *c_addr + hdr_off,
                        chunk_idx: c_idx,
                        hdr_off,
                    });
                }
            }
            out
        })
        .collect()
}

fn extract_all_blockboxes_by_klass(
    chunks: &[(usize, Vec<u8>)],
    bb_klass: u32,
) -> Vec<RawBlockBox> {
    let needle = bb_klass.to_le_bytes();
    let mut boxes: Vec<RawBlockBox> = chunks
        .par_iter()
        .flat_map(|(c_addr, buf)| {
            let mut out = Vec::new();
            let mut seen = HashSet::new();
            for idx in memmem::find_iter(buf, &needle) {
                if let Some(hdr_off) = idx.checked_sub(8) {
                    try_eval_blockbox_at(
                        *c_addr,
                        buf,
                        hdr_off,
                        Some(bb_klass),
                        &mut seen,
                        &mut out,
                    );
                }
            }
            out
        })
        .collect();
    boxes.sort_by_key(|b| b.bb_addr);
    boxes
}

// --- Step 1: O(1) Direct OOP Calibration, Player Twin-Box + PlayerAbilities & BlockPos ---

fn read_clamped_window<F>(
    center: usize,
    radius: usize,
    spans: &[(usize, usize)],
    cached_read: &F,
) -> Option<(usize, Vec<u8>)>
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let (win_start, win_len) = if let Some(&(s_base, s_size)) = spans
        .iter()
        .find(|&&(b, sz)| center >= b && center < b.saturating_add(sz))
    {
        let start = center.saturating_sub(radius).max(s_base);
        let end = center.saturating_add(radius).min(s_base.saturating_add(s_size));
        (start, end.saturating_sub(start))
    } else {
        let start = center.saturating_sub(radius);
        (start, radius.saturating_mul(2))
    };
    if win_len == 0 {
        return None;
    }
    cached_read(win_start, win_len).map(|w| (win_start, w))
}

fn direct_oop_configs_for_anchor(
    anchor_addr: usize,
    spans: &[(usize, usize)],
) -> Vec<CompressedOopConfig> {
    oop_configs_for_anchor(anchor_addr, spans)
}

fn score_and_select_player<F>(
    chunks: &[(usize, Vec<u8>)],
    cands: &[PlayerBoxCand],
    abilities_addrs: &HashSet<usize>,
    spans: &[(usize, usize)],
    region_idx: &RegionAddressIndex,
    cached_read: &F,
) -> Option<(PlayerPosition, u32, Option<CompressedOopConfig>, Vec<usize>)>
where
    F: Fn(usize, usize) -> Option<Vec<u8>> + Sync,
{
    if cands.is_empty() {
        return None;
    }

    let check_entity_pos_match = |obj_slice: &[u8], bx: f64, by: f64, bz: f64, cfg: CompressedOopConfig| -> bool {
        let mut off = 12usize;
        while off + 24 <= obj_slice.len() {
            if let (Some(fx), Some(fy), Some(fz)) = (
                read_f64_le(obj_slice, off),
                read_f64_le(obj_slice, off + 8),
                read_f64_le(obj_slice, off + 16),
            ) {
                if fx.is_finite()
                    && fy.is_finite()
                    && fz.is_finite()
                    && (fx - bx).abs() <= 0.05
                    && (fy - by).abs() <= 0.05
                    && (fz - bz).abs() <= 0.05
                {
                    return true;
                }
            }
            off += 4;
        }
        for f_oop in extract_object_oop_fields(obj_slice) {
            if let Some(v_addr) = region_idx.resolve_oop(f_oop, cfg, 40) {
                if let Some(vb) = cached_read(v_addr, 40) {
                    if let Some((_vk, [vx, vy, vz])) = read_hotspot_vec3d(&vb, 0) {
                        if vx.is_finite()
                            && vy.is_finite()
                            && vz.is_finite()
                            && (vx - bx).abs() <= 0.05
                            && (vy - by).abs() <= 0.05
                            && (vz - bz).abs() <= 0.05
                        {
                            return true;
                        }
                    }
                }
            }
        }
        let mut p_off = 16usize;
        while p_off + 8 <= obj_slice.len().min(256) {
            if let Some(ptr) = read_u64_le(obj_slice, p_off).map(|v| v as usize) {
                if region_idx.contains(ptr, 40) {
                    if let Some(vb) = cached_read(ptr, 40) {
                        if let Some((_vk, [vx, vy, vz])) = read_hotspot_vec3d(&vb, 0) {
                            if vx.is_finite()
                                && vy.is_finite()
                                && vz.is_finite()
                                && (vx - bx).abs() <= 0.05
                                && (vy - by).abs() <= 0.05
                                && (vz - bz).abs() <= 0.05
                            {
                                return true;
                            }
                        }
                    }
                }
            }
            p_off += 8;
        }
        false
    };

    // Proof B: Lock onto live PlayerEntity holding both Box OOP and PlayerAbilities OOP
    let mut live_entity_matched: HashMap<usize, (CompressedOopConfig, bool, Vec<usize>)> =
        HashMap::new();
    if !abilities_addrs.is_empty() {
        let mut cfgs: Vec<CompressedOopConfig> = Vec::new();
        let mut seen_cfgs: HashSet<(usize, u32)> = HashSet::new();
        let mut seen_4mb_anchors: HashSet<usize> = HashSet::new();
        for ci in cands {
            let bucket_4mb = ci.box_obj_addr & !((4 * 1024 * 1024) - 1);
            if !seen_4mb_anchors.insert(bucket_4mb) {
                continue;
            }
            for cfg in direct_oop_configs_for_anchor(ci.box_obj_addr, spans) {
                if seen_cfgs.insert((cfg.heap_base, cfg.shift)) {
                    cfgs.push(cfg);
                }
            }
        }

        let mut centers: Vec<usize> = abilities_addrs.iter().copied().collect();
        centers.sort_unstable();
        centers.dedup();

        let windows: Vec<(usize, Vec<u8>)> = centers
            .iter()
            .filter_map(|&ctr| read_clamped_window(ctr, 65_536, spans, cached_read))
            .collect();

        for &cfg in &cfgs {
            let mut box_oop_to_idx: HashMap<u32, Vec<usize>> = HashMap::new();
            for (idx, ci) in cands.iter().enumerate() {
                if let Some(o) = cfg.addr_to_oop(ci.box_obj_addr) {
                    box_oop_to_idx.entry(o).or_default().push(idx);
                }
            }
            let ab_oop_set: HashSet<u32> = abilities_addrs
                .iter()
                .filter_map(|&a| cfg.addr_to_oop(a))
                .collect();
            if box_oop_to_idx.is_empty() || ab_oop_set.is_empty() {
                continue;
            }

            for (win_base, win) in &windows {
                let mut checked_hdrs: HashSet<usize> = HashSet::new();
                let mut off = 0usize;
                while off + 4 <= win.len() {
                    let v = read_u32_le(win, off).unwrap_or(0);
                    if ab_oop_set.contains(&v) || box_oop_to_idx.contains_key(&v) {
                        let mut back = 12usize;
                        while back <= 128 {
                            let Some(hdr_off) = off.checked_sub(back) else {
                                break;
                            };
                            if let (Some(m), Some(k)) =
                                (read_u64_le(win, hdr_off), read_u32_le(win, hdr_off + 8))
                            {
                                if is_valid_hotspot_header_at(*win_base + hdr_off, m, k) {
                                    if checked_hdrs.insert(hdr_off) {
                                        let end = (hdr_off + 512).min(win.len());
                                        let obj_slice = &win[hdr_off..end];
                                        let mut found_ab = false;
                                        let mut found_boxes: Vec<usize> = Vec::new();
                                        let mut f_off = 12usize;
                                        while f_off + 4 <= obj_slice.len() {
                                            if let Some(fv) = read_u32_le(obj_slice, f_off) {
                                                if ab_oop_set.contains(&fv) {
                                                    found_ab = true;
                                                }
                                                if let Some(idxs) = box_oop_to_idx.get(&fv) {
                                                    found_boxes.extend_from_slice(idxs);
                                                }
                                            }
                                            f_off += 4;
                                        }
                                        if found_ab && !found_boxes.is_empty() {
                                            let ent_addr = *win_base + hdr_off;
                                            for idx in found_boxes {
                                                let ci = &cands[idx];
                                                let pos_match = check_entity_pos_match(
                                                    obj_slice, ci.x, ci.y, ci.z, cfg,
                                                );
                                                let entry = live_entity_matched
                                                    .entry(idx)
                                                    .or_insert((cfg, false, Vec::new()));
                                                entry.1 |= pos_match;
                                                if !entry.2.contains(&ent_addr) {
                                                    entry.2.push(ent_addr);
                                                }
                                            }
                                        }
                                    }
                                    break;
                                }
                            }
                            back += 4;
                        }
                    }
                    off += 4;
                }
            }
        }

        // Cross-region fallback if PlayerAbilities is in a different GC region (>64 KB away from PlayerEntity).
        // Uses a single parallel pass over `chunks` with a 64K-bit L1-resident filter covering all (cfg, ab_oop)
        // pairs simultaneously instead of scanning the heap separately for every cfg x needle.
        if live_entity_matched.is_empty() {
            let mut ab_map: HashMap<u32, Vec<usize>> = HashMap::new();
            let mut filter_bits = [0u64; 1024];
            #[inline(always)]
            fn oop_hash16(v: u32) -> usize {
                ((v ^ (v >> 16)) & 0xFFFF) as usize
            }

            for (cfg_idx, &cfg) in cfgs.iter().enumerate() {
                for &ab_addr in abilities_addrs.iter().take(16) {
                    if let Some(ab_oop) = cfg.addr_to_oop(ab_addr) {
                        if ab_oop >= 0x0001_0000 {
                            let h = oop_hash16(ab_oop);
                            filter_bits[h >> 6] |= 1u64 << (h & 63);
                            ab_map.entry(ab_oop).or_default().push(cfg_idx);
                        }
                    }
                }
            }

            if !ab_map.is_empty() {
                let mut box_maps: Vec<HashMap<u32, Vec<usize>>> = vec![HashMap::new(); cfgs.len()];
                for (cfg_idx, &cfg) in cfgs.iter().enumerate() {
                    for (idx, ci) in cands.iter().enumerate() {
                        if let Some(o) = cfg.addr_to_oop(ci.box_obj_addr) {
                            box_maps[cfg_idx].entry(o).or_default().push(idx);
                        }
                    }
                }

                let found_hits: Vec<(usize, usize, bool, usize)> = chunks
                    .par_iter()
                    .flat_map(|(c_addr, buf)| {
                        let mut local = Vec::new();
                        let mut seen_hdrs: HashSet<usize> = HashSet::new();
                        let mut off = 0usize;
                        let limit = buf.len().saturating_sub(4);
                        while off <= limit {
                            let v = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
                            let h = oop_hash16(v);
                            if (filter_bits[h >> 6] & (1u64 << (h & 63))) != 0 {
                                if let Some(cfg_idxs) = ab_map.get(&v) {
                                    let mut back = 12usize;
                                    while back <= 128 {
                                        let Some(hdr_off) = off.checked_sub(back) else {
                                            break;
                                        };
                                        if let (Some(m), Some(k)) =
                                            (read_u64_le(buf, hdr_off), read_u32_le(buf, hdr_off + 8))
                                        {
                                            if is_valid_hotspot_header_at(*c_addr + hdr_off, m, k) {
                                                if seen_hdrs.insert(hdr_off) {
                                                    let end = (hdr_off + 512).min(buf.len());
                                                    let obj_slice = &buf[hdr_off..end];
                                                    let ent_addr = *c_addr + hdr_off;
                                                    for &cfg_idx in cfg_idxs {
                                                        let bmap = &box_maps[cfg_idx];
                                                        if bmap.is_empty() {
                                                            continue;
                                                        }
                                                        let cfg = cfgs[cfg_idx];
                                                        let mut f_off = 12usize;
                                                        while f_off + 4 <= obj_slice.len() {
                                                            if let Some(fv) = read_u32_le(obj_slice, f_off) {
                                                                if let Some(idxs) = bmap.get(&fv) {
                                                                    for &idx in idxs {
                                                                        let ci = &cands[idx];
                                                                        let pos_match = check_entity_pos_match(
                                                                            obj_slice, ci.x, ci.y, ci.z, cfg,
                                                                        );
                                                                        local.push((cfg_idx, idx, pos_match, ent_addr));
                                                                    }
                                                                }
                                                            }
                                                            f_off += 4;
                                                        }
                                                    }
                                                }
                                                break;
                                            }
                                        }
                                        back += 4;
                                    }
                                }
                            }
                            off += 4;
                        }
                        local
                    })
                    .collect();

                let mut chosen_cfg_idx: Option<usize> = None;
                for (cfg_idx, idx, pos_match, ent_addr) in found_hits {
                    if chosen_cfg_idx.is_none() {
                        chosen_cfg_idx = Some(cfg_idx);
                    }
                    if Some(cfg_idx) == chosen_cfg_idx {
                        let entry = live_entity_matched
                            .entry(idx)
                            .or_insert((cfgs[cfg_idx], false, Vec::new()));
                        entry.1 |= pos_match;
                        if !entry.2.contains(&ent_addr) {
                            entry.2.push(ent_addr);
                        }
                    }
                }
            }
        }

        // Uncompressed 64-bit pointer fallback (-XX:-UseCompressedOops / ZGC / Shenandoah)
        if live_entity_matched.is_empty() {
            let mut box_addr_to_idx: HashMap<usize, Vec<usize>> = HashMap::new();
            for (idx, ci) in cands.iter().enumerate() {
                box_addr_to_idx.entry(ci.box_obj_addr).or_default().push(idx);
            }
            let fb_cfg = CompressedOopConfig::default();
            for (win_base, win) in &windows {
                let mut checked_hdrs: HashSet<usize> = HashSet::new();
                let mut off = 0usize;
                while off + 8 <= win.len() {
                    let v = read_u64_le(win, off).unwrap_or(0) as usize;
                    if abilities_addrs.contains(&v) || box_addr_to_idx.contains_key(&v) {
                        let mut back = 12usize;
                        while back <= 128 {
                            let Some(hdr_off) = off.checked_sub(back) else {
                                break;
                            };
                            if let (Some(m), Some(k)) =
                                (read_u64_le(win, hdr_off), read_u32_le(win, hdr_off + 8))
                            {
                                if is_valid_hotspot_header_at(*win_base + hdr_off, m, k) {
                                    if checked_hdrs.insert(hdr_off) {
                                        let end = (hdr_off + 512).min(win.len());
                                        let obj_slice = &win[hdr_off..end];
                                        let mut found_ab = false;
                                        let mut found_boxes: Vec<usize> = Vec::new();
                                        let mut f_off = 16usize;
                                        while f_off + 8 <= obj_slice.len() {
                                            if let Some(fv) =
                                                read_u64_le(obj_slice, f_off).map(|p| p as usize)
                                            {
                                                if abilities_addrs.contains(&fv) {
                                                    found_ab = true;
                                                }
                                                if let Some(idxs) = box_addr_to_idx.get(&fv) {
                                                    found_boxes.extend_from_slice(idxs);
                                                }
                                            }
                                            f_off += 8;
                                        }
                                        if found_ab && !found_boxes.is_empty() {
                                            let ent_addr = *win_base + hdr_off;
                                            for idx in found_boxes {
                                                let ci = &cands[idx];
                                                let pos_match = check_entity_pos_match(
                                                    obj_slice, ci.x, ci.y, ci.z, fb_cfg,
                                                );
                                                let entry = live_entity_matched
                                                    .entry(idx)
                                                    .or_insert((fb_cfg, false, Vec::new()));
                                                entry.1 |= pos_match;
                                                if !entry.2.contains(&ent_addr) {
                                                    entry.2.push(ent_addr);
                                                }
                                            }
                                        }
                                    }
                                    break;
                                }
                            }
                            back += 4;
                        }
                    }
                    off += 8;
                }
            }
        }
    }

    let mut qualified_indices: Vec<(usize, bool)> = Vec::new();
    for (i, ci) in cands.iter().enumerate() {
        let has_twin = cands.iter().enumerate().any(|(j, cj)| {
            j != i
                && cj.box_obj_addr != ci.box_obj_addr
                && ((ci.x - cj.x).powi(2) + (ci.y - cj.y).powi(2) + (ci.z - cj.z).powi(2)).sqrt()
                    < 2.0
        });
        let is_live_entity_ref = live_entity_matched.contains_key(&i);
        // Hard rejection of lone 0.6x1.8 Blaze / Zombie / Skeleton mob Boxes!
        if !has_twin && !is_live_entity_ref {
            continue;
        }
        qualified_indices.push((i, has_twin));
    }

    // Only check ±16,384 B local window for Vec3d on qualified player/twin candidates
    let mut vec3d_matched: HashSet<usize> = HashSet::new();
    for &(idx, _) in &qualified_indices {
        let ci = &cands[idx];
        if let Some((_wb, win)) = read_clamped_window(ci.box_obj_addr, 16_384, spans, cached_read) {
            'vec_search: for mark_pat in &MARK_LITERALS {
                for hdr_off in memmem::find_iter(&win, mark_pat) {
                    if let Some((_klass, [vx, vy, vz])) = read_hotspot_vec3d(&win, hdr_off) {
                        if vx.is_finite()
                            && vy.is_finite()
                            && vz.is_finite()
                            && (vx - ci.x).abs() <= 1e-4
                            && (vy - ci.y).abs() <= 1e-4
                            && (vz - ci.z).abs() <= 1e-4
                        {
                            vec3d_matched.insert(idx);
                            break 'vec_search;
                        }
                    }
                }
            }
        }
    }

    let mut best_rank: Option<(bool, bool, bool, u32, usize)> = None;
    let mut best_cand: Option<&PlayerBoxCand> = None;
    let mut best_cfg: Option<CompressedOopConfig> = None;
    let mut best_ent_addrs: Vec<usize> = Vec::new();

    for &(i, has_twin) in &qualified_indices {
        let ci = &cands[i];
        let live_entry = live_entity_matched.get(&i);
        let is_live_entity_ref = live_entry.is_some();
        let entity_pos_match = live_entry.map_or(false, |(_, m, _)| *m);

        let score = (if is_live_entity_ref { 200 } else { 0 })
            + (if has_twin { 100 } else { 0 })
            + (if vec3d_matched.contains(&i) { 50 } else { 0 });
        // Active ClientPlayerEntity + ServerPlayerEntity twin pair (< 2.0 blocks) beats lone stale post-portal entities
        let rank = (
            is_live_entity_ref,
            has_twin,
            entity_pos_match,
            score,
            ci.box_obj_addr,
        );
        if best_rank.map_or(true, |r| rank > r) {
            best_rank = Some(rank);
            best_cand = Some(ci);
            best_cfg = live_entry.map(|(c, _, _)| *c);
            best_ent_addrs = live_entry.map_or_else(Vec::new, |(_, _, addrs)| addrs.clone());
        }
    }

    // Merge entity addresses of active twin PlayerEntities within < 2.0 blocks of the winning player
    if let Some(bc) = best_cand {
        for &(i, _) in &qualified_indices {
            let ci = &cands[i];
            let dist =
                ((ci.x - bc.x).powi(2) + (ci.y - bc.y).powi(2) + (ci.z - bc.z).powi(2)).sqrt();
            if dist < 2.0 {
                if let Some((_, _, addrs)) = live_entity_matched.get(&i) {
                    for &ea in addrs {
                        if !best_ent_addrs.contains(&ea) {
                            best_ent_addrs.push(ea);
                        }
                    }
                }
            }
        }
    }

    best_cand.map(|c| {
        (
            PlayerPosition {
                x: c.x,
                y: c.y,
                z: c.z,
                box_obj_addr: Some(c.box_obj_addr),
                box_address: Some(c.box_addr),
            },
            c.klass_ptr,
            best_cfg,
            best_ent_addrs,
        )
    })
}

/// Instant O(1) Compressed OOP verification in local ±16,384 B anchor windows (zero full-heap scans).
fn calibrate_oop_config_from_live_objects<F>(
    addr_box: Option<usize>,
    spawner_logic_addrs: &[usize],
    spans: &[(usize, usize)],
    region_idx: &RegionAddressIndex,
    cached_read: &F,
) -> Option<CompressedOopConfig>
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let mut anchors: Vec<usize> = Vec::new();
    if let Some(ab) = addr_box {
        anchors.push(ab);
    }
    anchors.extend(spawner_logic_addrs.iter().take(4).copied());
    if anchors.is_empty() {
        return None;
    }

    let anchor_windows: Vec<(usize, usize, Vec<u8>)> = anchors
        .iter()
        .filter_map(|&anc| {
            read_clamped_window(anc, 16_384, spans, cached_read).map(|(wb, w)| (anc, wb, w))
        })
        .collect();

    let mut cand_cfgs: Vec<(CompressedOopConfig, u32)> = Vec::new();
    let mut seen: HashSet<(usize, u32)> = HashSet::new();
    for &anc in &anchors {
        for (mode_idx, cfg) in direct_oop_configs_for_anchor(anc, spans).into_iter().enumerate() {
            if seen.insert((cfg.heap_base, cfg.shift)) {
                let bonus = (3usize.saturating_sub(mode_idx)) as u32;
                cand_cfgs.push((cfg, bonus));
            }
        }
    }

    let mut best_score: Option<(usize, u32, CompressedOopConfig)> = None;
    for (cfg, mode_bonus) in cand_cfgs {
        let mut ref_score = 0usize;
        for (anc, win_base, win) in &anchor_windows {
            let Some(expected_oop) = cfg.addr_to_oop(*anc) else {
                continue;
            };
            let needle = expected_oop.to_le_bytes();
            for ref_off in memmem::find_iter(win, &needle) {
                let mut back = 12usize;
                while back <= 128 {
                    let Some(hdr_off) = ref_off.checked_sub(back) else {
                        break;
                    };
                    if let (Some(m), Some(k)) =
                        (read_u64_le(win, hdr_off), read_u32_le(win, hdr_off + 8))
                    {
                        if is_valid_hotspot_header_at(*win_base + hdr_off, m, k) {
                            let end = (hdr_off + 128).min(win.len());
                            let mut valid_children = 1usize;
                            for f_oop in extract_object_oop_fields(&win[hdr_off..end]) {
                                if f_oop == expected_oop {
                                    continue;
                                }
                                if let Some(child_addr) = region_idx.resolve_oop(f_oop, cfg, 16) {
                                    if let Some(cb) = cached_read(child_addr, 16) {
                                        if let (Some(cm), Some(ck)) =
                                            (read_u64_le(&cb, 0), read_u32_le(&cb, 8))
                                        {
                                            if is_valid_hotspot_header(cm, ck) {
                                                valid_children += 2;
                                            }
                                        }
                                    }
                                }
                            }
                            ref_score = ref_score.max(valid_children);
                            break;
                        }
                    }
                    back += 4;
                }
            }
        }

        if ref_score > 0 {
            let cand_rank = (ref_score, mode_bonus);
            if best_score
                .as_ref()
                .map_or(true, |&(bs, bm, _)| cand_rank > (bs, bm))
            {
                best_score = Some((ref_score, mode_bonus, cfg));
            }
        }
    }

    best_score.map(|(_, _, cfg)| cfg)
}

fn calibrate_blockpos_klass_from_raw(
    raw_bps: &[RawBlockPos],
    player: Option<&PlayerPosition>,
) -> Option<u32> {
    if let Some(p) = player {
        let bx = p.x.floor() as i32;
        let by = p.y.floor() as i32;
        let bz = p.z.floor() as i32;
        let mut votes: HashMap<u32, usize> = HashMap::new();

        for bp in raw_bps {
            if bp.x == bx && bp.z == bz && (bp.y == by || bp.y == by - 1 || bp.y == by + 1) {
                *votes.entry(bp.klass_ptr).or_insert(0) += 1;
            }
        }
        if let Some((&k, _)) = votes.iter().max_by_key(|&(_, &c)| c) {
            return Some(k);
        }

        for bp in raw_bps {
            if !is_sectionpos_noise(bp.x, bp.y, bp.z, player)
                && (bp.x - bx).abs() <= 24
                && (bp.y - by).abs() <= 24
                && (bp.z - bz).abs() <= 24
            {
                *votes.entry(bp.klass_ptr).or_insert(0) += 1;
            }
        }
        if let Some((&k, _)) = votes.iter().max_by_key(|&(_, &c)| c) {
            return Some(k);
        }
    }

    let mut fb_votes: HashMap<u32, usize> = HashMap::new();
    for bp in raw_bps {
        if bp.x.abs() > 2
            && bp.z.abs() > 2
            && (1..=254).contains(&bp.y)
            && !is_sectionpos_noise(bp.x, bp.y, bp.z, player)
        {
            *fb_votes.entry(bp.klass_ptr).or_insert(0) += 1;
        }
    }
    fb_votes.into_iter().max_by_key(|&(_, c)| c).map(|(k, _)| k)
}

// --- Fix #2: Mob Spawners (1.16.1 Field Order -> MobSpawnerBlockEntity OOP -> Blaze/Silverfish Only) ---

fn match_closest_mob_id_in_bytes(window: &[u8], center_rel: usize) -> Option<String> {
    let pats = patterns();
    let mut found: Vec<(usize, String)> = Vec::new();

    for cap in pats.ascii_mob_re.captures_iter(window) {
        let whole = cap.get(0).unwrap();
        let g = cap.get(1).unwrap();
        if whole.end() < window.len() {
            let ch = window[whole.end()];
            if is_ident_byte(ch) || ch == b'/' {
                continue;
            }
        }
        let eid = std::str::from_utf8(g.as_bytes()).unwrap_or("");
        if eid.is_empty() || is_non_mob_id(eid) {
            continue;
        }
        found.push((whole.start().abs_diff(center_rel), eid.to_string()));
    }

    for cap in pats.u16_mob_re.captures_iter(window) {
        let whole = cap.get(0).unwrap();
        let g = cap.get(1).unwrap();
        if whole.end() + 1 < window.len() && window[whole.end() + 1] == 0 {
            let ch = window[whole.end()];
            if is_ident_byte(ch) || ch == b'/' {
                continue;
            }
        }
        let eid = decode_u16le_ascii(g.as_bytes());
        if eid.is_empty() || is_non_mob_id(&eid) {
            continue;
        }
        found.push((whole.start().abs_diff(center_rel), eid));
    }

    found.sort_unstable_by_key(|item| item.0);
    found.into_iter().next().map(|(_, eid)| eid)
}

fn find_logic_object_header(sub_buf: &[u8], sub_base: usize, sig_addr: usize) -> usize {
    let sig_rel = sig_addr.saturating_sub(sub_base);
    let s_start = sig_rel.saturating_sub(64);
    let s_end = sig_rel.saturating_sub(8);
    let mut best = sig_addr.saturating_sub(12);

    let mut off = s_start;
    while off + 12 <= s_end && off + 12 <= sub_buf.len() {
        if let (Some(m), Some(k)) = (read_u64_le(sub_buf, off), read_u32_le(sub_buf, off + 8)) {
            if is_valid_hotspot_header_at(sub_base + off, m, k) {
                best = sub_base + off;
            }
        }
        off += 4;
    }
    best
}

fn find_spawner_mob_hits_in_chunk(chunk_idx: usize, buf: &[u8]) -> Vec<SpawnerMobHit> {
    static U16_BLAZE: OnceLock<Vec<u8>> = OnceLock::new();
    static U16_SILVERFISH: OnceLock<Vec<u8>> = OnceLock::new();
    let u16_blaze = U16_BLAZE.get_or_init(|| utf16le_bytes("minecraft:blaze"));
    let u16_silverfish = U16_SILVERFISH.get_or_init(|| utf16le_bytes("minecraft:silverfish"));

    let mut hits = Vec::new();
    let specs: [(&[u8], &'static str, bool); 4] = [
        (b"minecraft:blaze", "blaze", false),
        (b"minecraft:silverfish", "silverfish", false),
        (u16_blaze.as_slice(), "blaze", true),
        (u16_silverfish.as_slice(), "silverfish", true),
    ];

    for (needle, mob_id, is_u16) in specs {
        let step = if is_u16 { 2 } else { 1 };
        for off in memmem::find_iter(buf, needle) {
            let end = off + needle.len();
            // Reject compound item IDs like "minecraft:blaze_rod" / "minecraft:blaze_powder"
            if end + step <= buf.len() {
                let next_b = buf[end];
                let next_hi = if is_u16 { buf[end + 1] } else { 0 };
                if next_hi == 0 && is_ident_byte(next_b) {
                    continue;
                }
            }
            hits.push(SpawnerMobHit {
                chunk_idx,
                off,
                mob_id,
            });
        }
    }
    hits
}

fn bind_and_resolve_spawners<F>(
    raw_sigs: &[usize],
    spawner_mob_hits: &[SpawnerMobHit],
    chunks: &[(usize, Vec<u8>)],
    read_slice: &F,
    bp_by_bucket: &HashMap<usize, Vec<VerifiedBlockPos>>,
    bp_by_oop: &HashMap<u32, VerifiedBlockPos>,
    bp_by_addr: &HashMap<usize, VerifiedBlockPos>,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
    player: Option<&PlayerPosition>,
) -> (Vec<SpawnerResult>, HashSet<(i32, i32, i32)>)
where
    F: Fn(usize, usize) -> Option<Vec<u8>> + Sync,
{
    let mut sorted_sigs = raw_sigs.to_vec();
    sorted_sigs.sort_unstable();

    let mut seen_sigs: Vec<usize> = Vec::new();
    let chunk_starts: Vec<usize> = chunks.iter().map(|c| c.0).collect();

    struct RawSpawnerBound {
        bp: VerifiedBlockPos,
        mob_id: String,
        spawn_delay: Option<i32>,
        is_oop: bool,
        delta: usize,
    }

    let mut bound: Vec<RawSpawnerBound> = Vec::new();

    // Path A: Direct MobSpawnerBlockEntity / MobSpawnerLogic scan (tolerates Fabric/Lithium mixin shifts & idle spawnDelay == 20)
    for sig_addr in sorted_sigs {
        if let Some(&prev) = seen_sigs.last() {
            if sig_addr - prev <= 64 {
                continue;
            }
        }
        seen_sigs.push(sig_addr);

        let c_pos = chunk_starts.partition_point(|&s| s <= sig_addr);
        if c_pos == 0 {
            continue;
        }
        let c_idx = c_pos - 1;
        let (c_addr, ref buf) = chunks[c_idx];

        let (sub_base, sub_buf) =
            get_sub_window(c_addr, buf, read_slice, sig_addr, SPAWNER_SEARCH_RADIUS);
        if sub_buf.len() < 36 {
            continue;
        }

        let sig_rel_ticks = sig_addr.saturating_sub(sub_base);
        let spawn_delay = if sig_rel_ticks + 12 <= sub_buf.len()
            && read_i32_le(&sub_buf, sig_rel_ticks) == Some(800)
            && read_i32_le(&sub_buf, sig_rel_ticks + 8) == Some(200)
        {
            read_i32_le(&sub_buf, sig_rel_ticks + 4).filter(|&d| (0..=800).contains(&d))
        } else if sig_rel_ticks >= 8
            && sig_rel_ticks + 4 <= sub_buf.len()
            && read_i32_le(&sub_buf, sig_rel_ticks) == Some(800)
            && read_i32_le(&sub_buf, sig_rel_ticks - 8) == Some(200)
        {
            read_i32_le(&sub_buf, sig_rel_ticks - 4).filter(|&d| (0..=800).contains(&d))
        } else {
            None
        };

        let logic_obj_addr = find_logic_object_header(&sub_buf, sub_base, sig_addr);

        // 1. Bind 1-to-1 via MobSpawnerBlockEntity OOP pointers (offsets +12..+128 to tolerate mixin shifts)
        let mut chosen_bp: Option<VerifiedBlockPos> = None;
        let mut chosen_oop = false;
        let mut best_delta = usize::MAX;

        if let Some(oop_logic) = oop_cfg.addr_to_oop(logic_obj_addr) {
            let logic_bytes = oop_logic.to_le_bytes();
            for logic_ref in memmem::find_iter(&sub_buf, &logic_bytes) {
                let mut back = 12usize;
                while back <= 96 {
                    if let Some(h_off) = logic_ref.checked_sub(back) {
                        if let (Some(m), Some(k)) =
                            (read_u64_le(&sub_buf, h_off), read_u32_le(&sub_buf, h_off + 8))
                        {
                            if k >= 0x0001_0000
                                && is_valid_hotspot_header_at(sub_base + h_off, m, k)
                            {
                                let be_end = (h_off + 128).min(sub_buf.len());
                                for f_oop in extract_object_oop_fields(&sub_buf[h_off..be_end]) {
                                    if let Some(&bp) = bp_by_oop.get(&f_oop) {
                                        if (0..=255).contains(&bp.y) {
                                            let d = bp.pos_obj_addr.abs_diff(sig_addr);
                                            if !chosen_oop || d < best_delta {
                                                chosen_bp = Some(bp);
                                                chosen_oop = true;
                                                best_delta = d;
                                            }
                                        }
                                    }
                                }
                                break;
                            }
                        }
                    }
                    back += 4;
                }
            }
        }

        if chosen_bp.is_none() {
            let logic_ptr_bytes = (logic_obj_addr as u64).to_le_bytes();
            for logic_ref in memmem::find_iter(&sub_buf, &logic_ptr_bytes) {
                let mut back = 12usize;
                while back <= 80 {
                    if let Some(h_off) = logic_ref.checked_sub(back) {
                        if let (Some(m), Some(k)) =
                            (read_u64_le(&sub_buf, h_off), read_u32_le(&sub_buf, h_off + 8))
                        {
                            if k >= 0x0001_0000
                                && is_valid_hotspot_header_at(sub_base + h_off, m, k)
                            {
                                let be_end = (h_off + 128).min(sub_buf.len());
                                let mut f_off = h_off + 16;
                                while f_off + 8 <= be_end {
                                    if let Some(ptr) =
                                        read_u64_le(&sub_buf, f_off).map(|v| v as usize)
                                    {
                                        if let Some(&bp) = bp_by_addr.get(&ptr) {
                                            let d = bp.pos_obj_addr.abs_diff(sig_addr);
                                            if !chosen_oop || d < best_delta {
                                                chosen_bp = Some(bp);
                                                chosen_oop = true;
                                                best_delta = d;
                                            }
                                        }
                                    }
                                    f_off += 8;
                                }
                                break;
                            }
                        }
                    }
                    back += 4;
                }
            }
        }

        let center_bucket = sig_addr / SPAWNER_BUCKET_SIZE;
        let bucket_span = (SPAWNER_SEARCH_RADIUS / SPAWNER_BUCKET_SIZE) + 1;
        let mut nearby_bps: Vec<VerifiedBlockPos> = Vec::new();
        for b_idx in center_bucket.saturating_sub(bucket_span)..=(center_bucket + bucket_span) {
            if let Some(list) = bp_by_bucket.get(&b_idx) {
                for &bp in list {
                    if bp.pos_obj_addr.abs_diff(sig_addr) <= SPAWNER_SEARCH_RADIUS {
                        nearby_bps.push(bp);
                    }
                }
            }
        }

        if chosen_bp.is_none() {
            for &bp in &nearby_bps {
                let d = bp.pos_obj_addr.abs_diff(sig_addr);
                if d <= 4096 && d > 36 && d < best_delta {
                    chosen_bp = Some(bp);
                    best_delta = d;
                }
            }
        }

        let Some(bp) = chosen_bp else {
            continue;
        };

        // 2. Resolve ACTUAL mob type FIRST: OOP walk -> closest any-entity within +-4096B
        let oop_mob = walk_oop_graph_for_match(
            &[logic_obj_addr],
            |b| match_closest_mob_id_in_bytes(b, 0),
            read_slice,
            oop_cfg,
            region_idx,
            8,
            256,
        );

        let true_mob = oop_mob.or_else(|| {
            let sig_rel = sig_addr.saturating_sub(sub_base);
            let m_start = sig_rel.saturating_sub(SPAWNER_MOB_FALLBACK_RADIUS);
            let m_end = (sig_rel + SPAWNER_MOB_FALLBACK_RADIUS).min(sub_buf.len());
            match_closest_mob_id_in_bytes(&sub_buf[m_start..m_end], sig_rel - m_start)
        });

        let Some(mob_id) = true_mob else {
            continue;
        };

        bound.push(RawSpawnerBound {
            bp,
            mob_id,
            spawn_delay,
            is_oop: chosen_oop,
            delta: best_delta,
        });
    }

    // Path B: "minecraft:blaze" / "minecraft:silverfish" TLAB Proximity Anchor (±16,384 bytes)
    // Walks back-references (byte[]/char[] -> String -> CompoundTag/MobSpawnerEntry -> MobSpawnerLogic -> MobSpawnerBlockEntity)
    // so spawners with shifted Fabric/Lithium mixin layouts or idle spawnDelay == 20 are caught on Scan 1.
    const PATH_B_TLAB_RADIUS: usize = 16_384;
    for hit in spawner_mob_hits {
        let (c_addr, ref buf) = chunks[hit.chunk_idx];
        let hit_addr = c_addr + hit.off;
        let win_s = hit.off.saturating_sub(PATH_B_TLAB_RADIUS);
        let win_e = (hit.off + PATH_B_TLAB_RADIUS).min(buf.len());
        let win = &buf[win_s..win_e];
        let win_base = c_addr + win_s;

        // 1. Find the backing array header for the mob ID string
        let mut seed_oops: Vec<u32> = Vec::new();
        let mut back = 16usize;
        while back <= 40 {
            if let Some(arr_hdr) = hit.off.checked_sub(back) {
                if let (Some(m), Some(k)) =
                    (read_u64_le(buf, arr_hdr), read_u32_le(buf, arr_hdr + 8))
                {
                    if is_valid_hotspot_header_at(c_addr + arr_hdr, m, k) {
                        if let Some(aoop) = oop_cfg.addr_to_oop(c_addr + arr_hdr) {
                            seed_oops.push(aoop);
                        }
                        break;
                    }
                }
            }
            back += 4;
        }
        if seed_oops.is_empty() {
            continue;
        }

        // 2. Walk up to 5 hops of OOP back-references within the ±16,384B TLAB window
        let mut frontier: Vec<u32> = seed_oops;
        let mut visited_oops: HashSet<u32> = frontier.iter().copied().collect();
        let mut path_b_bp: Option<VerifiedBlockPos> = None;
        let mut path_b_delay: Option<i32> = None;
        let mut path_b_delta: usize = usize::MAX;

        for hop in 0..5usize {
            if frontier.is_empty() || path_b_bp.is_some() {
                break;
            }
            let mut next_frontier: Vec<u32> = Vec::new();
            for &cur_oop in &frontier {
                let needle = cur_oop.to_le_bytes();
                for ref_off in memmem::find_iter(win, &needle) {
                    let mut ob = 12usize;
                    while ob <= 96 {
                        let Some(h_off) = ref_off.checked_sub(ob) else {
                            break;
                        };
                        if let (Some(m), Some(k)) =
                            (read_u64_le(win, h_off), read_u32_le(win, h_off + 8))
                        {
                            let obj_addr = win_base + h_off;
                            if k >= 0x0001_0000 && is_valid_hotspot_header_at(obj_addr, m, k) {
                                let obj_end = (h_off + 128).min(win.len());
                                let obj_slice = &win[h_off..obj_end];
                                // Extract spawnDelay if this object looks like MobSpawnerLogic (has 200 and 800)
                                if path_b_delay.is_none() {
                                    let mut has_200 = false;
                                    let mut has_800 = false;
                                    let mut cand_delay: Option<i32> = None;
                                    let mut io = 12usize;
                                    while io + 4 <= obj_slice.len().min(96) {
                                        if let Some(iv) = read_i32_le(obj_slice, io) {
                                            if iv == 200 {
                                                has_200 = true;
                                            } else if iv == 800 {
                                                has_800 = true;
                                            } else if (1..=800).contains(&iv)
                                                && !matches!(iv, 4 | 6 | 16)
                                                && cand_delay.is_none()
                                            {
                                                cand_delay = Some(iv);
                                            }
                                        }
                                        io += 4;
                                    }
                                    if has_200 && has_800 {
                                        path_b_delay = cand_delay.or(Some(20));
                                    }
                                }
                                // Check if this owning object is a MobSpawnerBlockEntity pointing to a verified BlockPos (y in 0..=255)
                                if hop >= 1 {
                                    for f_oop in extract_object_oop_fields(obj_slice) {
                                        if let Some(&bp) = bp_by_oop.get(&f_oop) {
                                            if (0..=255).contains(&bp.y) {
                                                let d = bp.pos_obj_addr.abs_diff(hit_addr);
                                                if d < path_b_delta {
                                                    path_b_bp = Some(bp);
                                                    path_b_delta = d;
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Some(parent_oop) = oop_cfg.addr_to_oop(obj_addr) {
                                    if visited_oops.insert(parent_oop) && next_frontier.len() < 32 {
                                        next_frontier.push(parent_oop);
                                    }
                                }
                                break;
                            }
                        }
                        ob += 4;
                    }
                }
            }
            frontier = next_frontier;
        }

        if let Some(bp) = path_b_bp {
            bound.push(RawSpawnerBound {
                bp,
                mob_id: hit.mob_id.to_string(),
                spawn_delay: path_b_delay,
                is_oop: true,
                delta: path_b_delta,
            });
        }
    }

    // Deduplicate identical BlockPos keeping highest-confidence OOP binding first
    let mut by_xyz: HashMap<(i32, i32, i32), RawSpawnerBound> = HashMap::new();
    for item in bound {
        let key = (item.bp.x, item.bp.y, item.bp.z);
        match by_xyz.get(&key) {
            Some(prev)
                if (prev.is_oop, usize::MAX - prev.delta)
                    >= (item.is_oop, usize::MAX - item.delta) => {}
            _ => {
                by_xyz.insert(key, item);
            }
        }
    }

    let mut all_resolved: Vec<RawSpawnerBound> = by_xyz.into_values().collect();
    all_resolved.sort_by_key(|item| (!item.is_oop, item.delta));

    // 3. Filter AFTER resolving true mob ID: keep ONLY Blaze and Silverfish spawners!
    let mut kept: Vec<(VerifiedBlockPos, &'static str, Option<i32>)> = Vec::new();
    for item in all_resolved {
        let display_mob = match item.mob_id.as_str() {
            "blaze" => "Blaze",
            "silverfish" => "Silverfish",
            _ => continue,
        };
        if kept.iter().any(|&(kbp, kmob, _)| {
            kmob == display_mob
                && (item.bp.x - kbp.x).abs() <= 4
                && (item.bp.y - kbp.y).abs() <= 4
                && (item.bp.z - kbp.z).abs() <= 4
        }) {
            continue;
        }
        kept.push((item.bp, display_mob, item.spawn_delay));
    }

    let coords: HashSet<(i32, i32, i32)> =
        kept.iter().map(|&(bp, _, _)| (bp.x, bp.y, bp.z)).collect();
    let mut results: Vec<SpawnerResult> = kept
        .into_iter()
        .map(|(bp, mob, spawn_delay)| {
            let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) =
                vector_or_blank(player, bp.x as f64 + 0.5, bp.y as f64, bp.z as f64 + 0.5);
            let timer_str = spawn_delay
                .map(|t| format!("{:.1}s", t as f64 / 20.0))
                .unwrap_or_else(|| "-".to_string());
            SpawnerResult {
                mob_type: mob.to_string(),
                x: bp.x,
                y: bp.y,
                z: bp.z,
                spawn_delay_ticks: spawn_delay,
                timer_str,
                horiz_dist: horiz,
                dist_str: d_s,
                vert_str: v_s,
                dir_str: dir_s,
                yaw_str: yaw_s,
                pitch_str: pitch_s,
            }
        })
        .collect();

    results.sort_by(|a, b| {
        let da = a.horiz_dist.unwrap_or(f64::INFINITY);
        let db = b.horiz_dist.unwrap_or(f64::INFINITY);
        da.total_cmp(&db).then((a.x, a.y, a.z).cmp(&(b.x, b.y, b.z)))
    });

    (results, coords)
}

// --- Structures (Strict Elevation/Span + Village Meeting-Point/Building Median) ---

fn is_forbidden_small_struct(name: &str) -> bool {
    matches!(
        name,
        "Pillager Outpost" | "Village" | "Stronghold" | "Nether Fortress" | "Bastion Remnant"
    )
}

fn is_preferred_small_struct(name: &str) -> bool {
    matches!(name, "Ruined Portal" | "Buried Treasure" | "Igloo" | "Witch Hut")
}

fn is_valid_structure_for_geometry(
    name: &str,
    elev_y: i32,
    span_x: i32,
    span_z: i32,
    piece_count: usize,
) -> bool {
    if span_x < 20 && span_z < 20 && is_forbidden_small_struct(name) {
        return false;
    }
    match name {
        "Ruined Portal" => {
            span_x <= 28
                && span_z <= 28
                && piece_count <= 4
                && !(elev_y < 45 && span_x.max(span_z) > 28)
        }
        "Buried Treasure" | "Igloo" | "Witch Hut" => span_x <= 24 && span_z <= 24 && elev_y >= 38,
        "Desert Temple" | "Jungle Temple" | "Pillager Outpost" | "Shipwreck" => {
            span_x <= 96 && span_z <= 96 && elev_y >= 35
        }
        "Village" => elev_y >= 45 && span_x <= 180 && span_z <= 180,
        "Mineshaft" => elev_y <= 55,
        "Stronghold" => elev_y <= 60 && span_x.max(span_z) >= 60,
        _ => true,
    }
}

fn find_parent_start_objects(rb: &RawBlockBox, oop_cfg: CompressedOopConfig) -> Vec<usize> {
    let Some(bb_oop) = oop_cfg.addr_to_oop(rb.bb_addr) else {
        return Vec::new();
    };
    let needle = bb_oop.to_le_bytes();
    let sub_buf = &rb.oop_buf;
    let mut parents = Vec::new();

    for ref_off in memmem::find_iter(sub_buf, &needle) {
        let start = ref_off.saturating_sub(64);
        let mut off = start + ((ref_off - start) % 4);
        while off < ref_off {
            if off + 20 <= sub_buf.len() {
                if let (Some(mark), Some(klass)) =
                    (read_u64_le(sub_buf, off), read_u32_le(sub_buf, off + 8))
                {
                    if is_valid_hotspot_header_at(rb.oop_buf_base + off, mark, klass) {
                        parents.push(rb.oop_buf_base + off);
                    }
                }
            }
            off += 4;
        }
    }
    parents
}

fn median_i32(vals: &mut [i32]) -> i32 {
    if vals.is_empty() {
        return 0;
    }
    vals.sort_unstable();
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        ((vals[mid - 1] as f64 + vals[mid] as f64) * 0.5).round() as i32
    }
}

fn is_bastion_name(name: &str) -> bool {
    matches!(
        name,
        "Bastion Remnant"
            | "Bastion (Treasure)"
            | "Bastion (Bridge)"
            | "Bastion (Hoglin Stables)"
            | "Bastion (Housing)"
    )
}

fn bastion_variant_priority(name: &str) -> u8 {
    match name {
        "Bastion (Treasure)" => 4,
        "Bastion (Bridge)" => 3,
        "Bastion (Hoglin Stables)" => 2,
        "Bastion (Housing)" => 1,
        _ => 0,
    }
}

fn detect_bastion_variant_in_bytes(buf: &[u8]) -> Option<&'static str> {
    let pats = patterns();
    let mut best: Option<&'static str> = None;
    for (finder, label) in &pats.bastion_variant_finders {
        if finder.find(buf).is_some()
            && best.map_or(true, |b| bastion_variant_priority(label) > bastion_variant_priority(b))
        {
            best = Some(*label);
        }
    }
    best
}

fn bastion_variant_from_loot_type(loot_type: &str) -> Option<&'static str> {
    Some(match loot_type {
        "Bastion Treasure" => "Bastion (Treasure)",
        "Bastion Bridge" => "Bastion (Bridge)",
        "Bastion Stable" => "Bastion (Hoglin Stables)",
        "Bastion Loot" => "Bastion (Housing)",
        _ => return None,
    })
}

fn resolve_bastion_variant<F>(
    pieces: &[RawBlockBox],
    parents: &HashSet<usize>,
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
    min_z: i32,
    max_z: i32,
    chests: &[ChestResult],
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
) -> &'static str
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let mut best: Option<&'static str> = None;
    let update_best = |best: &mut Option<&'static str>, cand: &'static str| {
        if best.map_or(true, |b| bastion_variant_priority(cand) > bastion_variant_priority(b)) {
            *best = Some(cand);
        }
    };

    // 1. Corroborating Bastion loot chests inside/near the cluster bounding box
    for ch in chests {
        if !ch.is_loot || ch.y < min_y - 24 || ch.y > max_y + 8 {
            continue;
        }
        let Some(ref lt) = ch.loot_type else {
            continue;
        };
        let Some(variant) = bastion_variant_from_loot_type(lt) else {
            continue;
        };
        let cx = ch.x + 0.5;
        let cz = ch.z + 0.5;
        let dx = if cx < min_x as f64 {
            min_x as f64 - cx
        } else if cx > max_x as f64 {
            cx - max_x as f64
        } else {
            0.0
        };
        let dz = if cz < min_z as f64 {
            min_z as f64 - cz
        } else if cz > max_z as f64 {
            cz - max_z as f64
        } else {
            0.0
        };
        if dx.hypot(dz) <= 24.0 {
            update_best(&mut best, variant);
        }
    }

    // 2. Scan ±8,192 B (and full ±16,384 B oop_buf) around each piece
    for p in pieces {
        if let Some(variant) = detect_bastion_variant_in_bytes(&p.oop_buf) {
            update_best(&mut best, variant);
        }
    }
    if best == Some("Bastion (Treasure)") {
        return "Bastion (Treasure)";
    }

    // 3. Walk StructureStart / StructurePiece OOPs for template or chest table identifiers
    if !parents.is_empty() {
        let start_addrs: Vec<usize> = parents.iter().take(16).copied().collect();
        if let Some(found) = walk_oop_graph_for_match(
            &start_addrs,
            |b| {
                if let Some(v) = detect_bastion_variant_in_bytes(b) {
                    return Some(v.to_string());
                }
                for f_oop in extract_object_oop_fields(b) {
                    if let Some(f_addr) = region_idx.resolve_oop(f_oop, oop_cfg, 24) {
                        if let Some((_ns, path)) =
                            read_identifier_pair(f_addr, read_slice, oop_cfg, region_idx)
                        {
                            if let Some(v) = detect_bastion_variant_in_bytes(path.as_bytes()) {
                                return Some(v.to_string());
                            }
                        }
                    }
                }
                None
            },
            read_slice,
            oop_cfg,
            region_idx,
            5,
            128,
        ) {
            if let Some(static_v) = to_static_structure_name(&found) {
                update_best(&mut best, static_v);
            }
        }
    }

    best.unwrap_or("Bastion Remnant")
}

fn is_structure_allowed_in_dimension(name: &str, dim: Dimension) -> bool {
    if is_bastion_name(name) {
        return !matches!(dim, Dimension::Overworld | Dimension::TheEnd);
    }
    match dim {
        Dimension::Overworld => {
            !matches!(name, "Nether Fortress" | "Nether Fossil" | "End City")
        }
        Dimension::TheNether => matches!(
            name,
            "Nether Fortress" | "Nether Fossil" | "Ruined Portal" | "Structure (Unidentified)"
        ),
        Dimension::TheEnd => {
            matches!(name, "End City" | "Ruined Portal" | "Structure (Unidentified)")
        }
        Dimension::Unknown => true,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PlayerEntityCandidate {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub removed: bool,
    pub is_client: bool,
    pub dimension: Dimension,
}

/// Select the active player's dimension while discarding `Entity.removed == true` stale entities
/// and preferring `ClientPlayerEntity` or `ServerPlayerEntity` paired within `< 2.0` blocks of it.
pub fn select_active_player_dimension(cands: &[PlayerEntityCandidate]) -> Dimension {
    let active: Vec<&PlayerEntityCandidate> = cands
        .iter()
        .filter(|c| !c.removed && c.dimension != Dimension::Unknown)
        .collect();
    if active.is_empty() {
        return Dimension::Unknown;
    }
    if let Some(client) = active.iter().find(|c| c.is_client) {
        return client.dimension;
    }
    // Prefer an entity that has a twin within < 2.0 blocks
    for (i, a) in active.iter().enumerate() {
        let has_twin = active.iter().enumerate().any(|(j, b)| {
            j != i
                && ((a.x - b.x).powi(2) + (a.y - b.y).powi(2) + (a.z - b.z).powi(2)).sqrt() < 2.0
        });
        if has_twin {
            return a.dimension;
        }
    }
    active[0].dimension
}

/// Inspect a `net.minecraft.world.dimension.DimensionType` object for Nether physical signatures:
/// `coordinateScale: f64 == 8.0` (exact IEEE-754) or `ultrawarm: bool` + `hasCeiling: bool` + `logicalHeight == 128`.
fn classify_dimension_type_obj(dt_addr: usize, dt_bytes: &[u8]) -> Option<Dimension> {
    if dt_bytes.len() < 24 {
        return None;
    }
    let (m, k) = (read_u64_le(dt_bytes, 0)?, read_u32_le(dt_bytes, 8)?);
    if !is_valid_hotspot_header_at(dt_addr, m, k) {
        return None;
    }
    // Skip arrays
    if let Some(arr_len) = read_i32_le(dt_bytes, 12) {
        if (16..=65_536).contains(&arr_len) {
            return None;
        }
    }
    let mut off = 12usize;
    while off + 8 <= dt_bytes.len().min(96) {
        if let Some(val) = read_f64_le(dt_bytes, off) {
            if val == 8.0_f64 {
                return Some(Dimension::TheNether);
            }
        }
        off += 4;
    }
    None
}

fn dim_from_identifier_path(path: &str) -> Option<Dimension> {
    match path {
        "overworld" | "minecraft:overworld" => Some(Dimension::Overworld),
        "the_nether" | "minecraft:the_nether" => Some(Dimension::TheNether),
        "the_end" | "minecraft:the_end" => Some(Dimension::TheEnd),
        _ => None,
    }
}

/// Inspect a `World` object directly (`World.registryKey` and `World.dimension` (`DimensionType`))
/// without recursing into `IntegratedServer.worlds`.
fn read_world_dimension_direct<F>(
    world_addr: usize,
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
) -> Option<(Dimension, u32)>
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    if !region_idx.contains(world_addr, 24) {
        return None;
    }
    let world_bytes = read_slice(world_addr, 384)?;
    // Skip arrays (e.g., PlayerInventory Object[36])
    if let Some(arr_len) = read_i32_le(&world_bytes, 12) {
        if (9..=4096).contains(&arr_len) {
            let looks_like_oop_arr = (0..4).all(|s| {
                let o = read_u32_le(&world_bytes, 16 + s * 4).unwrap_or(0);
                o == 0 || region_idx.resolve_oop(o, oop_cfg, 16).is_some()
            });
            if looks_like_oop_arr {
                return None;
            }
        }
    }

    let mut best: Option<(Dimension, u32)> = None;
    let mut seen_children: HashSet<usize> = HashSet::new();

    for oop in extract_object_oop_fields(&world_bytes) {
        let Some(child_addr) = region_idx.resolve_oop(oop, oop_cfg, 24) else {
            continue;
        };
        if !seen_children.insert(child_addr) {
            continue;
        }
        let Some(child_bytes) = read_slice(child_addr, 96) else {
            continue;
        };

        // Cross-check 1: World.dimension (DimensionType) -> coordinateScale == 8.0 => The Nether
        if let Some(Dimension::TheNether) = classify_dimension_type_obj(child_addr, &child_bytes) {
            return Some((Dimension::TheNether, 12));
        }

        // Cross-check 2: World.registryKey (RegistryKey<World>) -> registry("dimension") + value("overworld"|"the_nether"|"the_end")
        let mut has_dim_registry = false;
        let mut key_dim: Option<Dimension> = None;
        for rk_oop in extract_object_oop_fields(&child_bytes[..child_bytes.len().min(48)]) {
            let Some(id_addr) = region_idx.resolve_oop(rk_oop, oop_cfg, 24) else {
                continue;
            };
            if let Some((_ns, path)) = read_identifier_pair(id_addr, read_slice, oop_cfg, region_idx)
            {
                if path == "dimension" {
                    has_dim_registry = true;
                } else if let Some(d) = dim_from_identifier_path(&path) {
                    key_dim = Some(d);
                }
            } else if let Some(s) = read_java_string_content(id_addr, read_slice, oop_cfg, region_idx)
            {
                if s == "dimension" || s == "minecraft:dimension" {
                    has_dim_registry = true;
                } else if let Some(d) = dim_from_identifier_path(&s) {
                    key_dim = Some(d);
                }
            }
        }
        if let Some(d) = key_dim {
            let weight = if has_dim_registry { 8 } else { 4 };
            if best.map_or(true, |(_, bw)| weight > bw) {
                best = Some((d, weight));
            }
        }
    }

    best
}

fn detect_active_dimension<F>(
    player_entity_addrs: &[usize],
    dominant_boxes: &[RawBlockBox],
    chests: &[ChestResult],
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
) -> Dimension
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    // Primary: Strictly follow active PlayerEntity -> World -> { DimensionType, RegistryKey<World> }.
    // Never traverses IntegratedServer.worlds and never picks a standalone ServerWorld in heap order.
    if !player_entity_addrs.is_empty() {
        let mut world_votes: [u32; 3] = [0, 0, 0]; // [Overworld, TheNether, TheEnd]
        let mut shallow_votes: [u32; 3] = [0, 0, 0];

        let add_vote = |d: Dimension, w: u32, votes: &mut [u32; 3]| match d {
            Dimension::Overworld => votes[0] += w,
            Dimension::TheNether => votes[1] += w,
            Dimension::TheEnd => votes[2] += w,
            Dimension::Unknown => {}
        };

        for &ea in player_entity_addrs {
            if ea == 0 || !region_idx.contains(ea, 24) {
                continue;
            }
            let Some(ent_bytes) = read_slice(ea, 512) else {
                continue;
            };
            let mut seen_d1: HashSet<usize> = HashSet::new();
            for oop in extract_object_oop_fields(&ent_bytes) {
                let Some(d1_addr) = region_idx.resolve_oop(oop, oop_cfg, 24) else {
                    continue;
                };
                if !seen_d1.insert(d1_addr) {
                    continue;
                }
                // Direct PlayerEntity -> World inspection (DimensionType + RegistryKey)
                if let Some((dim, w)) =
                    read_world_dimension_direct(d1_addr, read_slice, oop_cfg, region_idx)
                {
                    add_vote(dim, w, &mut world_votes);
                    continue;
                }
                // Shallow fallback (e.g., direct Identifier on simplified synthetic PlayerEntity)
                if let Some((_ns, path)) =
                    read_identifier_pair(d1_addr, read_slice, oop_cfg, region_idx)
                {
                    if let Some(d) = dim_from_identifier_path(&path) {
                        add_vote(d, 1, &mut shallow_votes);
                    }
                }
            }
        }

        let pick_vote = |v: [u32; 3]| -> Option<Dimension> {
            let total = v[0] + v[1] + v[2];
            if total == 0 {
                return None;
            }
            if v[1] >= v[0] && v[1] >= v[2] && v[1] > 0 {
                Some(Dimension::TheNether)
            } else if v[2] > v[0] && v[2] > v[1] {
                Some(Dimension::TheEnd)
            } else if v[0] > 0 {
                Some(Dimension::Overworld)
            } else {
                None
            }
        };
        if let Some(d) = pick_vote(world_votes) {
            return d;
        }
        if let Some(d) = pick_vote(shallow_votes) {
            return d;
        }
    }

    // Secondary Corroboration: Active structure & loot chest environment clues
    let mut ow_votes = 0usize;
    let mut nether_votes = 0usize;
    let mut end_votes = 0usize;

    for rb in dominant_boxes {
        for &(_, name) in &rb.inline_hits {
            if is_bastion_name(name) || name == "Nether Fossil" || name == "Nether Fortress" {
                nether_votes += 1;
                continue;
            }
            match name {
                "Village" | "Desert Temple" | "Pillager Outpost" | "Mineshaft" | "Shipwreck"
                | "Jungle Temple" | "Igloo" | "Witch Hut" | "Ocean Monument"
                | "Woodland Mansion" | "Buried Treasure" | "Ocean Ruin" | "Stronghold" => {
                    ow_votes += 1;
                }
                "End City" => end_votes += 1,
                _ => {}
            }
        }
    }
    for ch in chests {
        if let Some(ref lt) = ch.loot_type {
            if let Some(st) = loot_type_to_structure_name(lt) {
                if is_bastion_name(st) || st == "Nether Fortress" {
                    nether_votes += 2;
                    continue;
                }
                match st {
                    "Village" | "Desert Temple" | "Pillager Outpost" | "Mineshaft"
                    | "Shipwreck" | "Jungle Temple" | "Igloo" | "Buried Treasure"
                    | "Ocean Ruin" | "Stronghold" | "Woodland Mansion" => ow_votes += 2,
                    "End City" => end_votes += 2,
                    _ => {}
                }
            }
        }
    }

    if ow_votes > 0 && ow_votes >= nether_votes && ow_votes >= end_votes {
        Dimension::Overworld
    } else if nether_votes > 0 && nether_votes >= end_votes {
        Dimension::TheNether
    } else if end_votes > 0 {
        Dimension::TheEnd
    } else {
        Dimension::Unknown
    }
}

fn select_cluster_structure_name(
    raw_hits: &[(usize, &'static str)],
    elev_y: i32,
    span_x: i32,
    span_z: i32,
    piece_count: usize,
    has_oop: bool,
    dimension: Dimension,
) -> Option<&'static str> {
    let mut sorted = raw_hits.to_vec();
    sorted.sort_unstable_by_key(|&(d, _)| d);

    let allowed: Vec<(usize, &'static str)> = sorted
        .into_iter()
        .filter(|&(_, name)| {
            is_structure_allowed_in_dimension(name, dimension)
                && is_valid_structure_for_geometry(name, elev_y, span_x, span_z, piece_count)
        })
        .collect();

    if !allowed.is_empty() {
        if dimension == Dimension::Overworld && elev_y <= 55 {
            if let Some(&(_, strong)) = allowed
                .iter()
                .find(|&&(_, n)| n == "Stronghold" || n == "Ocean Monument")
            {
                return Some(strong);
            }
            if let Some(&(_, ms)) = allowed.iter().find(|&&(_, n)| n == "Mineshaft") {
                return Some(ms);
            }
        }
        if span_x < 20 && span_z < 20 {
            if let Some(&(_, pref)) = allowed.iter().find(|&&(_, n)| is_preferred_small_struct(n)) {
                return Some(pref);
            }
        }
        return Some(allowed[0].1);
    }

    if dimension == Dimension::Overworld
        && elev_y <= 55
        && (span_x.max(span_z) >= 45 || piece_count >= 5)
    {
        return Some("Mineshaft");
    }

    if raw_hits.is_empty() && has_oop {
        Some("Structure (Unidentified)")
    } else {
        None
    }
}

fn compute_structure_center(
    name: &str,
    pieces: &[RawBlockBox],
) -> (i32, i32, i32, i32, i32, i32, i32, i32, i32) {
    let min_x = pieces.iter().map(|p| p.min_x).min().unwrap_or(0);
    let min_y = pieces.iter().map(|p| p.min_y).min().unwrap_or(0);
    let min_z = pieces.iter().map(|p| p.min_z).min().unwrap_or(0);
    let max_x = pieces.iter().map(|p| p.max_x).max().unwrap_or(0);
    let max_y = pieces.iter().map(|p| p.max_y).max().unwrap_or(0);
    let max_z = pieces.iter().map(|p| p.max_z).max().unwrap_or(0);

    if name == "Village" {
        if let Some(core) = pieces.iter().find(|p| p.is_village_core) {
            let cx = ((core.min_x + core.max_x) as f64 * 0.5).round() as i32;
            let cz = ((core.min_z + core.max_z) as f64 * 0.5).round() as i32;
            return (cx, core.min_y, cz, min_x, min_y, min_z, max_x, max_y, max_z);
        }

        let buildings: Vec<&RawBlockBox> = pieces
            .iter()
            .filter(|p| (p.max_x - p.min_x) > 4 && (p.max_z - p.min_z) > 4)
            .collect();
        let chosen: Vec<&RawBlockBox> = if buildings.is_empty() {
            pieces.iter().collect()
        } else {
            buildings
        };

        let mut xs: Vec<i32> = chosen
            .iter()
            .map(|p| ((p.min_x + p.max_x) as f64 * 0.5).round() as i32)
            .collect();
        let mut ys: Vec<i32> = chosen.iter().map(|p| p.min_y).collect();
        let mut zs: Vec<i32> = chosen
            .iter()
            .map(|p| ((p.min_z + p.max_z) as f64 * 0.5).round() as i32)
            .collect();
        return (
            median_i32(&mut xs),
            median_i32(&mut ys),
            median_i32(&mut zs),
            min_x,
            min_y,
            min_z,
            max_x,
            max_y,
            max_z,
        );
    }

    let mut total_w = 0.0_f64;
    let mut wx_sum = 0.0_f64;
    let mut wy_sum = 0.0_f64;
    let mut wz_sum = 0.0_f64;
    for p in pieces {
        let vol = ((p.max_x - p.min_x) as f64
            * (p.max_y - p.min_y) as f64
            * (p.max_z - p.min_z) as f64)
            .max(1.0);
        wx_sum += ((p.min_x + p.max_x) as f64 * 0.5) * vol;
        wy_sum += ((p.min_y + p.max_y) as f64 * 0.5) * vol;
        wz_sum += ((p.min_z + p.max_z) as f64 * 0.5) * vol;
        total_w += vol;
    }

    (
        (wx_sum / total_w).round() as i32,
        (wy_sum / total_w).round() as i32,
        (wz_sum / total_w).round() as i32,
        min_x,
        min_y,
        min_z,
        max_x,
        max_y,
        max_z,
    )
}

fn cluster_max_span_for_hits(hits: &[(usize, &'static str)]) -> i32 {
    if hits.iter().any(|&(_, n)| n == "Ruined Portal") {
        28
    } else if hits.iter().any(|&(_, n)| n == "Pillager Outpost") {
        96
    } else if hits.iter().any(|&(_, n)| n == "Village") {
        180
    } else {
        320
    }
}

fn loot_type_to_structure_name(loot_type: &str) -> Option<&'static str> {
    Some(match loot_type {
        "Desert Temple" => "Desert Temple",
        "Buried Treasure" => "Buried Treasure",
        "End City" => "End City",
        "Bastion Treasure" => "Bastion (Treasure)",
        "Bastion Bridge" => "Bastion (Bridge)",
        "Bastion Stable" => "Bastion (Hoglin Stables)",
        "Bastion Loot" => "Bastion (Housing)",
        "Fortress" => "Nether Fortress",
        "Stronghold" => "Stronghold",
        "Shipwreck" => "Shipwreck",
        "Ruined Portal" => "Ruined Portal",
        "Igloo" => "Igloo",
        "Jungle Temple" => "Jungle Temple",
        "Pillager Outpost" => "Pillager Outpost",
        "Woodland Mansion" => "Woodland Mansion",
        "Mineshaft" => "Mineshaft",
        "Ocean Ruin" => "Ocean Ruin",
        "Village Weaponsmith" | "Village Toolsmith" | "Village Armorer" | "Village House" => {
            "Village"
        }
        _ => return None,
    })
}

fn find_corroborating_loot_structure(
    min_x: i32,
    min_y: i32,
    max_x: i32,
    max_y: i32,
    min_z: i32,
    max_z: i32,
    elev_y: i32,
    piece_count: usize,
    dimension: Dimension,
    chests: &[ChestResult],
) -> Option<&'static str> {
    let span_x = max_x - min_x;
    let span_z = max_z - min_z;
    let mut best_by_name: HashMap<&'static str, (usize, f64)> = HashMap::new();
    for ch in chests {
        if !ch.is_loot {
            continue;
        }
        let Some(ref lt) = ch.loot_type else {
            continue;
        };
        let Some(st_name) = loot_type_to_structure_name(lt) else {
            continue;
        };
        if !is_structure_allowed_in_dimension(st_name, dimension)
            || !is_valid_structure_for_geometry(st_name, elev_y, span_x, span_z, piece_count)
        {
            continue;
        }
        if ch.y < min_y - 24 || ch.y > max_y + 8 {
            continue;
        }
        let cx = ch.x + 0.5;
        let cz = ch.z + 0.5;
        let dx = if cx < min_x as f64 {
            min_x as f64 - cx
        } else if cx > max_x as f64 {
            cx - max_x as f64
        } else {
            0.0
        };
        let dz = if cz < min_z as f64 {
            min_z as f64 - cz
        } else if cz > max_z as f64 {
            cz - max_z as f64
        } else {
            0.0
        };
        let horiz = dx.hypot(dz);
        if horiz <= 24.0 {
            let entry = best_by_name.entry(st_name).or_insert((0, f64::INFINITY));
            entry.0 += 1;
            entry.1 = entry.1.min(horiz);
        }
    }

    best_by_name
        .into_iter()
        .max_by(|(na, (ca, da)), (nb, (cb, db))| {
            ca.cmp(cb).then_with(|| db.total_cmp(da)).then_with(|| nb.cmp(na))
        })
        .map(|(name, _)| name)
}

fn coalesce_structures<F>(
    raw_boxes: &[RawBlockBox],
    chests: &[ChestResult],
    dimension: Dimension,
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
    player: Option<&PlayerPosition>,
) -> Vec<StructureResult>
where
    F: Fn(usize, usize) -> Option<Vec<u8>> + Sync,
{
    if raw_boxes.is_empty() {
        return Vec::new();
    }

    struct Cluster {
        pieces: Vec<RawBlockBox>,
        hits: Vec<(usize, &'static str)>,
        parents: HashSet<usize>,
        min_x: i32,
        min_y: i32,
        min_z: i32,
        max_x: i32,
        max_y: i32,
        max_z: i32,
    }

    let parents_per_box: Vec<Vec<usize>> = raw_boxes
        .par_iter()
        .map(|rb| find_parent_start_objects(rb, oop_cfg))
        .collect();
    let mut parent_freq: HashMap<usize, usize> = HashMap::new();
    for ps in &parents_per_box {
        for &p in ps {
            *parent_freq.entry(p).or_insert(0) += 1;
        }
    }

    let mut clusters: Vec<Cluster> = raw_boxes
        .par_iter()
        .zip(parents_per_box.into_par_iter())
        .map(|(rb, parents)| {
            let mut piece = rb.clone();
            let mut hits = piece.inline_hits.clone();

            let unique_parents: Vec<usize> = parents
                .iter()
                .copied()
                .filter(|p| parent_freq.get(p).copied().unwrap_or(0) == 1)
                .collect();
            let check_parents = if unique_parents.is_empty() {
                &parents
            } else {
                &unique_parents
            };

            if !piece.is_village_core && !unique_parents.is_empty() {
                if walk_oop_graph_for_match(
                    &unique_parents,
                    |b| {
                        if has_village_core_marker(b) {
                            Some("core".to_string())
                        } else {
                            None
                        }
                    },
                    read_slice,
                    oop_cfg,
                    region_idx,
                    4,
                    48,
                )
                .is_some()
                {
                    piece.is_village_core = true;
                }
            }

            if hits.is_empty() && !check_parents.is_empty() {
                if let Some(oop_name) = walk_oop_graph_for_match(
                    check_parents,
                    |b| {
                        if let Some(hit) = match_structure_hits_in_bytes(b, 0)
                            .first()
                            .map(|&(_, s)| s.to_string())
                        {
                            return Some(hit);
                        }
                        for f_oop in extract_object_oop_fields(b) {
                            if let Some(f_addr) = region_idx.resolve_oop(f_oop, oop_cfg, 24) {
                                if let Some((_ns, path)) =
                                    read_identifier_pair(f_addr, read_slice, oop_cfg, region_idx)
                                {
                                    if let Some(st) = structure_display_name(&path) {
                                        return Some(st.to_string());
                                    }
                                }
                            }
                        }
                        None
                    },
                    read_slice,
                    oop_cfg,
                    region_idx,
                    5,
                    128,
                ) {
                    if let Some(static_name) = to_static_structure_name(&oop_name) {
                        hits.push((0, static_name));
                    }
                }
            }

            Cluster {
                min_x: piece.min_x,
                min_y: piece.min_y,
                min_z: piece.min_z,
                max_x: piece.max_x,
                max_y: piece.max_y,
                max_z: piece.max_z,
                pieces: vec![piece],
                hits,
                parents: parents.into_iter().collect(),
            }
        })
        .collect();

    for &(require_parent, thresh) in &[(true, 0i32), (false, 0), (false, 24), (false, 48)] {
        let mut changed = true;
        while changed {
            changed = false;
            let mut i = 0;
            while i < clusters.len() {
                let mut j = i + 1;
                while j < clusters.len() {
                    let can_merge = {
                        let ci = &clusters[i];
                        let cj = &clusters[j];
                        let vertical_ok = ci.min_y <= cj.max_y + 24 && cj.min_y <= ci.max_y + 24;
                        if !vertical_ok {
                            false
                        } else if thresh >= 48
                            && (cluster_max_span_for_hits(&ci.hits) < 320
                                || cluster_max_span_for_hits(&cj.hits) < 320)
                        {
                            false
                        } else {
                            let geom_or_parent = if require_parent {
                                !ci.parents.is_disjoint(&cj.parents)
                            } else {
                                ci.min_x - thresh <= cj.max_x
                                    && cj.min_x - thresh <= ci.max_x
                                    && ci.min_z - thresh <= cj.max_z
                                    && cj.min_z - thresh <= ci.max_z
                            };
                            if !geom_or_parent {
                                false
                            } else {
                                let new_dx = ci.max_x.max(cj.max_x) - ci.min_x.min(cj.min_x);
                                let new_dz = ci.max_z.max(cj.max_z) - ci.min_z.min(cj.min_z);
                                let cap = cluster_max_span_for_hits(&ci.hits)
                                    .min(cluster_max_span_for_hits(&cj.hits));
                                new_dx <= cap && new_dz <= cap
                            }
                        }
                    };
                    if can_merge {
                        let cj = clusters.remove(j);
                        let ci = &mut clusters[i];
                        ci.pieces.extend(cj.pieces);
                        ci.hits.extend(cj.hits);
                        ci.parents.extend(cj.parents);
                        ci.min_x = ci.min_x.min(cj.min_x);
                        ci.min_y = ci.min_y.min(cj.min_y);
                        ci.min_z = ci.min_z.min(cj.min_z);
                        ci.max_x = ci.max_x.max(cj.max_x);
                        ci.max_y = ci.max_y.max(cj.max_y);
                        ci.max_z = ci.max_z.max(cj.max_z);
                        changed = true;
                        continue;
                    }
                    j += 1;
                }
                i += 1;
            }
        }
    }

    struct NamedCluster {
        name: &'static str,
        pieces: Vec<RawBlockBox>,
        hits: Vec<(usize, &'static str)>,
        parents: HashSet<usize>,
        has_oop: bool,
        cx: i32,
        cy: i32,
        cz: i32,
        min_x: i32,
        max_x: i32,
        min_z: i32,
        max_z: i32,
    }

    let mut named: Vec<NamedCluster> = Vec::new();
    for cl in clusters {
        let span_x = cl.max_x - cl.min_x;
        let span_z = cl.max_z - cl.min_z;
        let mut ys: Vec<i32> = cl.pieces.iter().map(|p| p.min_y).collect();
        let elev_y = median_i32(&mut ys);
        let has_oop = !cl.parents.is_empty();

        let loot_override = find_corroborating_loot_structure(
            cl.min_x,
            cl.min_y,
            cl.max_x,
            cl.max_y,
            cl.min_z,
            cl.max_z,
            elev_y,
            cl.pieces.len(),
            dimension,
            chests,
        );
        let Some(mut name) = loot_override.or_else(|| {
            select_cluster_structure_name(
                &cl.hits,
                elev_y,
                span_x,
                span_z,
                cl.pieces.len(),
                has_oop,
                dimension,
            )
        }) else {
            continue;
        };
        if is_bastion_name(name) {
            name = resolve_bastion_variant(
                &cl.pieces,
                &cl.parents,
                cl.min_x,
                cl.min_y,
                cl.max_x,
                cl.max_y,
                cl.min_z,
                cl.max_z,
                chests,
                read_slice,
                oop_cfg,
                region_idx,
            );
        }
        let (cx, cy, cz, min_x, _min_y, min_z, max_x, _max_y, max_z) =
            compute_structure_center(name, &cl.pieces);
        named.push(NamedCluster {
            name,
            pieces: cl.pieces,
            hits: cl.hits,
            parents: cl.parents,
            has_oop,
            cx,
            cy,
            cz,
            min_x,
            max_x,
            min_z,
            max_z,
        });
    }

    // Final 24-block horizontal & vertical coordinate deduplication pass
    let mut merged = true;
    while merged {
        merged = false;
        let mut i = 0;
        while i < named.len() {
            let mut j = i + 1;
            while j < named.len() {
                let dist = ((named[i].cx - named[j].cx) as f64)
                    .hypot((named[i].cz - named[j].cz) as f64);
                let dy = (named[i].cy - named[j].cy).abs();
                if dist <= 24.0 && dy <= 24 {
                    let cj = named.remove(j);
                    let ci = &mut named[i];
                    ci.pieces.extend(cj.pieces);
                    ci.hits.extend(cj.hits);
                    ci.parents.extend(cj.parents);
                    ci.has_oop = ci.has_oop || cj.has_oop;

                    let min_x_m = ci.min_x.min(cj.min_x);
                    let min_y_m = ci.pieces.iter().map(|p| p.min_y).min().unwrap_or(0);
                    let max_x_m = ci.max_x.max(cj.max_x);
                    let max_y_m = ci.pieces.iter().map(|p| p.max_y).max().unwrap_or(255);
                    let min_z_m = ci.min_z.min(cj.min_z);
                    let max_z_m = ci.max_z.max(cj.max_z);
                    let span_x = max_x_m - min_x_m;
                    let span_z = max_z_m - min_z_m;
                    let mut ys: Vec<i32> = ci.pieces.iter().map(|p| p.min_y).collect();
                    let elev_y = median_i32(&mut ys);
                    if let Some(loot_st) = find_corroborating_loot_structure(
                        min_x_m,
                        min_y_m,
                        max_x_m,
                        max_y_m,
                        min_z_m,
                        max_z_m,
                        elev_y,
                        ci.pieces.len(),
                        dimension,
                        chests,
                    ) {
                        ci.name = loot_st;
                    } else if let Some(re_name) = select_cluster_structure_name(
                        &ci.hits,
                        elev_y,
                        span_x,
                        span_z,
                        ci.pieces.len(),
                        ci.has_oop,
                        dimension,
                    ) {
                        ci.name = re_name;
                    } else if ci.name == "Structure (Unidentified)"
                        && cj.name != "Structure (Unidentified)"
                    {
                        ci.name = cj.name;
                    }
                    if is_bastion_name(ci.name) {
                        ci.name = resolve_bastion_variant(
                            &ci.pieces,
                            &ci.parents,
                            min_x_m,
                            min_y_m,
                            max_x_m,
                            max_y_m,
                            min_z_m,
                            max_z_m,
                            chests,
                            read_slice,
                            oop_cfg,
                            region_idx,
                        );
                    }

                    let (cx, cy, cz, min_x, _min_y, min_z, max_x, _max_y, max_z) =
                        compute_structure_center(ci.name, &ci.pieces);
                    ci.cx = cx;
                    ci.cy = cy;
                    ci.cz = cz;
                    ci.min_x = min_x;
                    ci.max_x = max_x;
                    ci.min_z = min_z;
                    ci.max_z = max_z;
                    merged = true;
                    continue;
                }
                j += 1;
            }
            i += 1;
        }
    }

    let mut results: Vec<StructureResult> = named
        .into_iter()
        .map(|cl| {
            let span_str = format!("{}×{}m", cl.max_x - cl.min_x, cl.max_z - cl.min_z);
            let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) =
                vector_or_blank(player, cl.cx as f64 + 0.5, cl.cy as f64, cl.cz as f64 + 0.5);
            StructureResult {
                structure_type: cl.name.to_string(),
                center_x: cl.cx,
                center_y: cl.cy,
                center_z: cl.cz,
                span_str,
                horiz_dist: horiz,
                dist_str: d_s,
                vert_str: v_s,
                dir_str: dir_s,
                yaw_str: yaw_s,
                pitch_str: pitch_s,
            }
        })
        .collect();

    results.sort_by(|a, b| {
        let da = a.horiz_dist.unwrap_or(f64::INFINITY);
        let db = b.horiz_dist.unwrap_or(f64::INFINITY);
        da.total_cmp(&db).then(a.structure_type.cmp(&b.structure_type))
    });
    results
}

fn to_static_structure_name(s: &str) -> Option<&'static str> {
    Some(match s {
        "Nether Fortress" => "Nether Fortress",
        "Bastion Remnant" => "Bastion Remnant",
        "Bastion (Treasure)" => "Bastion (Treasure)",
        "Bastion (Bridge)" => "Bastion (Bridge)",
        "Bastion (Hoglin Stables)" => "Bastion (Hoglin Stables)",
        "Bastion (Housing)" => "Bastion (Housing)",
        "Stronghold" => "Stronghold",
        "Village" => "Village",
        "Mineshaft" => "Mineshaft",
        "Ocean Monument" => "Ocean Monument",
        "Woodland Mansion" => "Woodland Mansion",
        "End City" => "End City",
        "Ruined Portal" => "Ruined Portal",
        "Buried Treasure" => "Buried Treasure",
        "Shipwreck" => "Shipwreck",
        "Ocean Ruin" => "Ocean Ruin",
        "Pillager Outpost" => "Pillager Outpost",
        "Desert Temple" => "Desert Temple",
        "Jungle Temple" => "Jungle Temple",
        "Igloo" => "Igloo",
        "Witch Hut" => "Witch Hut",
        "Nether Fossil" => "Nether Fossil",
        _ => return None,
    })
}

// --- Fix #3: Verified Chest/Barrel OOP Traversal & Exact ItemStack Formatting ---

fn format_loot_name(raw_loot: &str) -> String {
    let trimmed = raw_loot.strip_prefix("chests/").unwrap_or(raw_loot);
    let leaf = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let known = match leaf {
        "village_weaponsmith" => Some("Village Weaponsmith"),
        "village_toolsmith" => Some("Village Toolsmith"),
        "village_armorer" => Some("Village Armorer"),
        "simple_dungeon" => Some("Dungeon"),
        "bastion_treasure" => Some("Bastion Treasure"),
        "bastion_other" => Some("Bastion Loot"),
        "bastion_bridge" => Some("Bastion Bridge"),
        "bastion_hoglin_stable" => Some("Bastion Stable"),
        "nether_bridge" => Some("Fortress"),
        "stronghold_corridor" | "stronghold_crossing" | "stronghold_library" => Some("Stronghold"),
        "buried_treasure" => Some("Buried Treasure"),
        "abandoned_mineshaft" => Some("Mineshaft"),
        "end_city_treasure" => Some("End City"),
        "desert_pyramid" => Some("Desert Temple"),
        "jungle_temple" => Some("Jungle Temple"),
        "igloo_chest" => Some("Igloo"),
        "pillager_outpost" => Some("Pillager Outpost"),
        "ruined_portal" => Some("Ruined Portal"),
        "shipwreck_treasure" | "shipwreck_supply" | "shipwreck_map" => Some("Shipwreck"),
        "underwater_ruin_big" | "underwater_ruin_small" => Some("Ocean Ruin"),
        "woodland_mansion" => Some("Woodland Mansion"),
        "spawn_bonus_chest" => Some("Bonus Chest"),
        _ => None,
    };
    if let Some(name) = known {
        return name.to_string();
    }
    if trimmed.starts_with("village/") {
        return "Village House".to_string();
    }
    format_title_id(leaf)
}

fn read_java_string_content<F>(
    str_addr: usize,
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
) -> Option<String>
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let str_bytes = read_slice(str_addr, 32)?;
    let (mark, klass) = (read_u64_le(&str_bytes, 0)?, read_u32_le(&str_bytes, 8)?);
    if !is_valid_hotspot_header(mark, klass) {
        return None;
    }

    for off in (12usize..=20).step_by(4) {
        let arr_oop = read_u32_le(&str_bytes, off).unwrap_or(0);
        if arr_oop < 0x0001_0000 {
            continue;
        }
        let Some(arr_addr) = region_idx.resolve_oop(arr_oop, oop_cfg, 20) else {
            continue;
        };
        let Some(arr_hdr) = read_slice(arr_addr, 16) else {
            continue;
        };
        let (Some(am), Some(ak)) = (read_u64_le(&arr_hdr, 0), read_u32_le(&arr_hdr, 8)) else {
            continue;
        };
        if !is_valid_hotspot_header(am, ak) {
            continue;
        }
        let arr_len = read_u32_le(&arr_hdr, 12).unwrap_or(0) as usize;
        if !(2..=96).contains(&arr_len) {
            continue;
        }

        let need = 16 + arr_len * 2;
        let full = read_slice(arr_addr, need).unwrap_or(arr_hdr);
        if full.len() >= 16 + arr_len * 2 {
            let u16_slice = &full[16..16 + arr_len * 2];
            if u16_slice
                .chunks_exact(2)
                .all(|p| p[1] == 0 && (0x20..=0x7E).contains(&p[0]))
            {
                return Some(decode_u16le_ascii(u16_slice));
            }
        }
        if full.len() >= 16 + arr_len {
            let b_slice = &full[16..16 + arr_len];
            if b_slice
                .chunks_exact(2)
                .all(|p| p[1] == 0 && (0x20..=0x7E).contains(&p[0]))
                && arr_len % 2 == 0
                && arr_len >= 4
            {
                return Some(decode_u16le_ascii(b_slice));
            }
            if b_slice.iter().all(|&c| (0x20..=0x7E).contains(&c)) {
                return std::str::from_utf8(b_slice).ok().map(|s| s.to_string());
            }
        }
    }
    None
}

fn is_valid_mc_path(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 80
        && s != "minecraft"
        && s.bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'/' | b'.'))
}

/// Read split `net.minecraft.util.Identifier(namespace, path)` where namespace == "minecraft".
fn read_identifier_pair<F>(
    id_addr: usize,
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
) -> Option<(String, String)>
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let bytes = read_slice(id_addr, 40)?;
    let (mark, klass) = (read_u64_le(&bytes, 0)?, read_u32_le(&bytes, 8)?);
    if !is_valid_hotspot_header(mark, klass) {
        return None;
    }

    let mut strs: Vec<String> = Vec::new();
    for off in (12usize..=28).step_by(4) {
        let oop = read_u32_le(&bytes, off).unwrap_or(0);
        if oop < 0x0001_0000 {
            continue;
        }
        if let Some(s_addr) = region_idx.resolve_oop(oop, oop_cfg, 20) {
            if let Some(s) = read_java_string_content(s_addr, read_slice, oop_cfg, region_idx) {
                strs.push(s);
            }
        }
    }

    if strs.iter().any(|s| s == "minecraft") {
        if let Some(path) = strs.into_iter().find(|s| is_valid_mc_path(s)) {
            return Some(("minecraft".to_string(), path));
        }
    }
    None
}

fn parse_translation_key_id(s: &str) -> Option<String> {
    let id = s
        .strip_prefix("item.minecraft.")
        .or_else(|| s.strip_prefix("block.minecraft."))?;
    if is_valid_mc_path(id)
        && !id.contains('/')
        && !id.contains('.')
        && !matches!(id, "air" | "item" | "block" | "chests")
    {
        Some(id.to_string())
    } else {
        None
    }
}

fn format_items_summary(counts: &HashMap<String, i32>) -> (String, bool) {
    let mut items: Vec<(String, i32)> = counts
        .iter()
        .filter(|(id, _)| is_target_item(id))
        .map(|(id, &cnt)| (format_item_display_name(id), cnt))
        .collect();
    if items.is_empty() {
        return (String::new(), false);
    }
    items.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));

    let summary = items
        .into_iter()
        .map(|(disp, cnt)| format!("{cnt}x {disp}"))
        .collect::<Vec<_>>()
        .join(", ");
    (summary, true)
}

fn resolve_item_oop_forward<F>(
    item_oop: u32,
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
) -> Option<String>
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let item_addr = region_idx.resolve_oop(item_oop, oop_cfg, 16)?;
    let obj_bytes = read_slice(item_addr, 48)?;
    let fields = extract_object_oop_fields(&obj_bytes);

    // 1. Direct Item translationKey field (`+12..+48 B`): "item.minecraft.<id>" / "block.minecraft.<id>"
    for &f_oop in &fields {
        if let Some(f_addr) = region_idx.resolve_oop(f_oop, oop_cfg, 24) {
            if let Some(s) = read_java_string_content(f_addr, read_slice, oop_cfg, region_idx) {
                if let Some(id) = parse_translation_key_id(&s) {
                    return Some(id);
                }
            }
        }
    }

    // 2. 1-Hop BlockItem -> Block (+12..+64 B) -> translationKey ("block.minecraft.<id>")
    for &b_oop in &fields {
        let Some(b_addr) = region_idx.resolve_oop(b_oop, oop_cfg, 24) else {
            continue;
        };
        let Some(block_bytes) = read_slice(b_addr, 64) else {
            continue;
        };
        for bf_oop in extract_object_oop_fields(&block_bytes) {
            if let Some(bf_addr) = region_idx.resolve_oop(bf_oop, oop_cfg, 24) {
                if let Some(s) = read_java_string_content(bf_addr, read_slice, oop_cfg, region_idx)
                {
                    if let Some(id) = parse_translation_key_id(&s) {
                        return Some(id);
                    }
                }
            }
        }
    }

    None
}

/// Resolve unresolved Item / BlockItem OOPs via Registry.ITEM HashBiMap / SimpleRegistry entries
/// pairing `(Identifier("minecraft", "<id>"), item_oop)` (local ±4,096 B first, then bloom-filtered parallel pass).
fn resolve_item_oops_via_registry<F>(
    unresolved_oops: &[u32],
    chunks: &[(usize, Vec<u8>)],
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
) -> HashMap<u32, String>
where
    F: Fn(usize, usize) -> Option<Vec<u8>> + Sync,
{
    if unresolved_oops.is_empty() {
        return HashMap::new();
    }

    let is_clean_item_path = |path: &str| -> bool {
        is_valid_mc_path(path)
            && !path.contains('/')
            && !path.contains('.')
            && !matches!(path, "air" | "item" | "block" | "chests")
    };

    let mut out: HashMap<u32, String> = unresolved_oops
        .par_iter()
        .filter_map(|&item_oop| {
            let item_addr = region_idx.resolve_oop(item_oop, oop_cfg, 16)?;
            let win_s = item_addr.saturating_sub(4096);
            let win = read_slice(win_s, 8192)?;
            let needle = item_oop.to_le_bytes();
            for ref_off in memmem::find_iter(&win, &needle) {
                let mut back = 12usize;
                while back <= 48 {
                    let Some(hdr_off) = ref_off.checked_sub(back) else {
                        break;
                    };
                    if let (Some(m), Some(k)) =
                        (read_u64_le(&win, hdr_off), read_u32_le(&win, hdr_off + 8))
                    {
                        if is_valid_hotspot_header_at(win_s + hdr_off, m, k) {
                            let entry_end = (hdr_off + 64).min(win.len());
                            for sib_oop in extract_object_oop_fields(&win[hdr_off..entry_end]) {
                                if sib_oop == item_oop {
                                    continue;
                                }
                                if let Some(id_addr) = region_idx.resolve_oop(sib_oop, oop_cfg, 24)
                                {
                                    if let Some((_ns, path)) = read_identifier_pair(
                                        id_addr, read_slice, oop_cfg, region_idx,
                                    ) {
                                        if is_clean_item_path(&path) {
                                            return Some((item_oop, path));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    back += 4;
                }
            }
            None
        })
        .collect();

    let still_unresolved: HashSet<u32> = unresolved_oops
        .iter()
        .copied()
        .filter(|o| !out.contains_key(o))
        .collect();
    if still_unresolved.is_empty() {
        return out;
    }

    let mut bloom = [0u64; 1024];
    for &o in &still_unresolved {
        let b_idx = ((o >> 2) & 0xFFFF) as usize;
        bloom[b_idx >> 6] |= 1u64 << (b_idx & 63);
    }

    let cross_hits: Vec<(u32, String)> = chunks
        .par_iter()
        .flat_map(|(c_addr, buf)| {
            let mut local = Vec::new();
            let mut off = 0usize;
            while off + 4 <= buf.len() {
                let v = read_u32_le(buf, off).unwrap_or(0);
                if v >= 0x0001_0000 {
                    let b_idx = ((v >> 2) & 0xFFFF) as usize;
                    if (bloom[b_idx >> 6] & (1u64 << (b_idx & 63))) != 0
                        && still_unresolved.contains(&v)
                    {
                        let mut back = 12usize;
                        while back <= 48 {
                            let Some(hdr_off) = off.checked_sub(back) else {
                                break;
                            };
                            if let (Some(m), Some(k)) =
                                (read_u64_le(buf, hdr_off), read_u32_le(buf, hdr_off + 8))
                            {
                                if is_valid_hotspot_header_at(c_addr + hdr_off, m, k) {
                                    let entry_end = (hdr_off + 64).min(buf.len());
                                    for sib_oop in
                                        extract_object_oop_fields(&buf[hdr_off..entry_end])
                                    {
                                        if sib_oop == v {
                                            continue;
                                        }
                                        if let Some(id_addr) =
                                            region_idx.resolve_oop(sib_oop, oop_cfg, 24)
                                        {
                                            if let Some((_ns, path)) = read_identifier_pair(
                                                id_addr, read_slice, oop_cfg, region_idx,
                                            ) {
                                                if is_clean_item_path(&path) {
                                                    local.push((v, path));
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    break;
                                }
                            }
                            back += 4;
                        }
                    }
                }
                off += 4;
            }
            local
        })
        .collect();

    for (oop, name) in cross_hits {
        out.entry(oop).or_insert(name);
    }
    out
}

fn is_sectionpos_noise(x: i32, y: i32, z: i32, player: Option<&PlayerPosition>) -> bool {
    if !(x.abs() <= 32 && (0..=16).contains(&y) && z.abs() <= 32) {
        return false;
    }
    match player {
        Some(p) => p.x.hypot(p.z) > 48.0,
        None => true,
    }
}

fn parse_arr27_slots<F>(
    arr_bytes: &[u8],
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
    out_slots: &mut Vec<(i32, Vec<u32>)>,
) where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    if arr_bytes.len() < 124 || read_u32_le(arr_bytes, 12) != Some(27) {
        return;
    }
    for slot in 0..27 {
        let slot_oop = read_u32_le(arr_bytes, 16 + slot * 4).unwrap_or(0);
        if slot_oop == 0 {
            continue;
        }
        let Some(stack_addr) = region_idx.resolve_oop(slot_oop, oop_cfg, 24) else {
            continue;
        };
        let Some(stack_bytes) = read_slice(stack_addr, 64) else {
            continue;
        };
        let (Some(sm), Some(sk)) = (read_u64_le(&stack_bytes, 0), read_u32_le(&stack_bytes, 8))
        else {
            continue;
        };
        if !is_valid_hotspot_header(sm, sk) {
            continue;
        }
        let mut stack_count: Option<i32> = None;
        let mut off = 12usize;
        while off + 4 <= stack_bytes.len().min(40) {
            let v = read_i32_le(&stack_bytes, off).unwrap_or(0);
            if (1..=64).contains(&v) {
                stack_count = Some(v);
                break;
            }
            off += 4;
        }
        if let Some(cnt) = stack_count {
            let item_oops = extract_object_oop_fields(&stack_bytes);
            if !item_oops.is_empty() {
                out_slots.push((cnt, item_oops));
            }
        }
    }
}

fn extract_loot_table_seed<F>(
    obj_bytes: &[u8],
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
    read_slice: &F,
    excluded_oops: &[u32],
) -> Option<i64>
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let mut limit = obj_bytes.len().min(56);
    let mut scan = 24usize;
    while scan + 12 <= limit {
        if let (Some(m), Some(k)) = (read_u64_le(obj_bytes, scan), read_u32_le(obj_bytes, scan + 8))
        {
            if (m & 0x07 == 0x01 || m & 0x07 == 0x05) && is_valid_hotspot_header(m, k) {
                limit = scan;
                break;
            }
        }
        scan += 8;
    }

    let is_heap_oop = |oop: u32| -> bool {
        if excluded_oops.contains(&oop) {
            return true;
        }
        if oop < 0x0001_0000 {
            return false;
        }
        let Some(addr) = region_idx.resolve_oop(oop, oop_cfg, 16) else {
            return false;
        };
        read_slice(addr, 16)
            .and_then(|b| {
                Some(is_valid_hotspot_header(
                    read_u64_le(&b, 0)?,
                    read_u32_le(&b, 8)?,
                ))
            })
            .unwrap_or(false)
    };

    let mut off = 16usize;
    while off + 8 <= limit {
        if let Some(raw) = read_i64_le(obj_bytes, off) {
            if raw != 0 && raw != -1 {
                let u = raw as u64;
                let lo = (u & 0xFFFF_FFFF) as u32;
                let hi = (u >> 32) as u32;
                if lo != 0
                    && hi != 0
                    && hi != u32::MAX
                    && !(lo <= 4096 && hi <= 4096)
                    && !is_heap_oop(lo)
                    && !is_heap_oop(hi)
                {
                    return Some(raw);
                }
            }
        }
        off += 8;
    }
    None
}

fn classify_chests_from_verified_blockpos<F>(
    verified_bps: &[VerifiedBlockPos],
    bp_by_oop: &HashMap<u32, VerifiedBlockPos>,
    bp_by_addr: &HashMap<usize, VerifiedBlockPos>,
    arr27_cands: &[Arr27Cand],
    loot_str_hits: &[LootStrHit],
    chunks: &[(usize, Vec<u8>)],
    spawner_coords: &HashSet<(i32, i32, i32)>,
    spawner_logic_addrs: &[usize],
    item_registry: &mut HashMap<u32, String>,
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
    player: Option<&PlayerPosition>,
    show_chest_loot: bool,
) -> Vec<ChestResult>
where
    F: Fn(usize, usize) -> Option<Vec<u8>> + Sync,
{
    #[derive(Clone)]
    struct RawStackSlot {
        count: i32,
        candidate_item_oops: Vec<u32>,
    }

    #[derive(Clone)]
    struct RawChestEntry {
        x: i32,
        y: i32,
        z: i32,
        slots: Vec<RawStackSlot>,
        loot_path: Option<String>,
        loot_name: Option<String>,
        loot_seed: Option<i64>,
    }

    let spawner_logic_oops: HashSet<u32> = spawner_logic_addrs
        .iter()
        .filter_map(|&a| oop_cfg.addr_to_oop(a))
        .collect();

    let mut discovered: Vec<RawChestEntry> = Vec::new();
    let mut loot_id_by_oop: HashMap<u32, (String, String)> = HashMap::new();

    // Stage B: Around each "chests/" hit (±4,096 B) -> Identifier("minecraft", "chests/...") OOP map
    for hit in loot_str_hits {
        let (_c_addr, ref buf) = chunks[hit.chunk_idx];
        let mut back = 16usize;
        let mut arr_oop: Option<u32> = None;
        while back <= 40 {
            if let Some(arr_hdr) = hit.off.checked_sub(back) {
                if let (Some(m), Some(k)) =
                    (read_u64_le(buf, arr_hdr), read_u32_le(buf, arr_hdr + 8))
                {
                    if is_valid_hotspot_header_at(chunks[hit.chunk_idx].0 + arr_hdr, m, k) {
                        arr_oop = oop_cfg.addr_to_oop(chunks[hit.chunk_idx].0 + arr_hdr);
                        break;
                    }
                }
            }
            back += 4;
        }
        if let Some(aoop) = arr_oop {
            let win_s = hit.off.saturating_sub(4096);
            let win_e = (hit.off + 4096).min(buf.len());
            let mut str_oops: HashSet<u32> = HashSet::new();
            let a_needle = aoop.to_le_bytes();
            for rel in memmem::find_iter(&buf[win_s..win_e], &a_needle) {
                let ref_off = win_s + rel;
                let mut sb = 12usize;
                while sb <= 24 {
                    if let Some(sh) = ref_off.checked_sub(sb) {
                        if let (Some(sm), Some(sk)) =
                            (read_u64_le(buf, sh), read_u32_le(buf, sh + 8))
                        {
                            if is_valid_hotspot_header_at(chunks[hit.chunk_idx].0 + sh, sm, sk) {
                                if let Some(soop) = oop_cfg.addr_to_oop(chunks[hit.chunk_idx].0 + sh)
                                {
                                    str_oops.insert(soop);
                                }
                                break;
                            }
                        }
                    }
                    sb += 4;
                }
            }
            for soop in str_oops {
                let s_needle = soop.to_le_bytes();
                for rel in memmem::find_iter(&buf[win_s..win_e], &s_needle) {
                    let ref_off = win_s + rel;
                    let mut ib = 12usize;
                    while ib <= 32 {
                        if let Some(ih) = ref_off.checked_sub(ib) {
                            if let (Some(im), Some(ik)) =
                                (read_u64_le(buf, ih), read_u32_le(buf, ih + 8))
                            {
                                if is_valid_hotspot_header_at(chunks[hit.chunk_idx].0 + ih, im, ik) {
                                    let id_addr = chunks[hit.chunk_idx].0 + ih;
                                    if let Some(id_oop) = oop_cfg.addr_to_oop(id_addr) {
                                        if let Some((_ns, path)) = read_identifier_pair(
                                            id_addr, read_slice, oop_cfg, region_idx,
                                        ) {
                                            if path.starts_with("chests/") {
                                                let fmt = format_loot_name(&path);
                                                loot_id_by_oop
                                                    .entry(id_oop)
                                                    .or_insert_with(|| (path, fmt));
                                            }
                                        }
                                    }
                                    break;
                                }
                            }
                        }
                        ib += 4;
                    }
                }
            }
        }
    }

    // Stage A: Strict OOP-owned BlockEntity (+12..+80 B -> bp_by_oop) around each Object[27]
    let stage_a_entries: Vec<RawChestEntry> = arr27_cands
        .par_iter()
        .flat_map(|&cand| {
            let (chunk_addr, ref buf) = chunks[cand.chunk_idx];
            let win_s = cand.hdr_off.saturating_sub(4096);
            let win_e = (cand.hdr_off + 4096).min(buf.len());
            let win = &buf[win_s..win_e];

            let mut local_entries: Vec<RawChestEntry> = Vec::new();
            let mut raw_slots_opt: Option<Vec<(i32, Vec<u32>)>> = None;

            if let Some(arr_oop) = oop_cfg.addr_to_oop(cand.arr_addr) {
                let mut frontier_oops: HashSet<u32> = HashSet::new();
                frontier_oops.insert(arr_oop);
                let mut visited_objs: HashSet<usize> = HashSet::new();
                visited_objs.insert(cand.arr_addr);
                let mut parent_objs: Vec<usize> = Vec::new();

                for hop in 0..4 {
                    if frontier_oops.is_empty() {
                        break;
                    }
                    let mut next_frontier: HashSet<u32> = HashSet::new();
                    let mut off = 0usize;
                    while off + 4 <= win.len() {
                        let v = read_u32_le(win, off).unwrap_or(0);
                        if v >= 0x0001_0000 && frontier_oops.contains(&v) {
                            let mut back = 12usize;
                            while back <= 128 {
                                let Some(h_off) = off.checked_sub(back) else {
                                    break;
                                };
                                if let (Some(m), Some(k)) =
                                    (read_u64_le(win, h_off), read_u32_le(win, h_off + 8))
                                {
                                    if is_valid_hotspot_header_at(chunk_addr + win_s + h_off, m, k) {
                                        let obj_addr = chunk_addr + win_s + h_off;
                                        if visited_objs.insert(obj_addr) {
                                            parent_objs.push(obj_addr);
                                            if hop + 1 < 4 {
                                                if let Some(p_oop) = oop_cfg.addr_to_oop(obj_addr) {
                                                    next_frontier.insert(p_oop);
                                                }
                                            }
                                        }
                                        break;
                                    }
                                }
                                back += 4;
                            }
                        }
                        off += 4;
                    }
                    frontier_oops = next_frontier;
                }

                for &be_addr in &parent_objs {
                    let be_rel = be_addr - (chunk_addr + win_s);
                    let be_end = (be_rel + 80).min(win.len());
                    let fields = extract_object_oop_fields(&win[be_rel..be_end]);
                    if !spawner_logic_oops.is_empty()
                        && fields.iter().any(|o| spawner_logic_oops.contains(o))
                    {
                        continue;
                    }
                    let loot_hit = fields.iter().find_map(|&o| {
                        loot_id_by_oop.get(&o).map(|(p, n)| (o, p.clone(), n.clone()))
                    });
                    let (loot_oop_opt, loot_path, loot_name) = match loot_hit {
                        Some((o, p, n)) => (Some(o), Some(p), Some(n)),
                        None => (None, None, None),
                    };

                    for &f_oop in &fields {
                        if let Some(&bp) = bp_by_oop.get(&f_oop) {
                            if !spawner_coords.contains(&(bp.x, bp.y, bp.z))
                                && !is_sectionpos_noise(bp.x, bp.y, bp.z, player)
                            {
                                if !show_chest_loot {
                                    local_entries.push(RawChestEntry {
                                        x: bp.x,
                                        y: bp.y,
                                        z: bp.z,
                                        slots: Vec::new(),
                                        loot_path: None,
                                        loot_name: loot_name.clone(),
                                        loot_seed: None,
                                    });
                                    break;
                                }
                                let slots = raw_slots_opt.get_or_insert_with(|| {
                                    let mut s = Vec::new();
                                    if cand.hdr_off + 124 <= buf.len() {
                                        parse_arr27_slots(
                                            &buf[cand.hdr_off..cand.hdr_off + 124],
                                            read_slice,
                                            oop_cfg,
                                            region_idx,
                                            &mut s,
                                        );
                                    }
                                    s
                                });
                                let loot_seed = if slots.is_empty() && loot_path.is_some() {
                                    let mut ex = vec![f_oop, arr_oop];
                                    if let Some(lo) = loot_oop_opt {
                                        ex.push(lo);
                                    }
                                    extract_loot_table_seed(
                                        &win[be_rel..be_end],
                                        oop_cfg,
                                        region_idx,
                                        read_slice,
                                        &ex,
                                    )
                                } else {
                                    None
                                };
                                local_entries.push(RawChestEntry {
                                    x: bp.x,
                                    y: bp.y,
                                    z: bp.z,
                                    slots: slots
                                        .iter()
                                        .map(|(count, candidate_item_oops)| RawStackSlot {
                                            count: *count,
                                            candidate_item_oops: candidate_item_oops.clone(),
                                        })
                                        .collect(),
                                    loot_path: loot_path.clone(),
                                    loot_name: loot_name.clone(),
                                    loot_seed,
                                });
                                break;
                            }
                        }
                    }
                }
            }

            if local_entries.is_empty() {
                let spawner_logic_addr_set: HashSet<usize> =
                    spawner_logic_addrs.iter().copied().collect();
                let arr_ptr_bytes = (cand.arr_addr as u64).to_le_bytes();
                for ref_off in memmem::find_iter(win, &arr_ptr_bytes) {
                    let mut back = 12usize;
                    while back <= 128 {
                        let Some(h_off) = ref_off.checked_sub(back) else {
                            break;
                        };
                        if let (Some(m), Some(k)) =
                            (read_u64_le(win, h_off), read_u32_le(win, h_off + 8))
                        {
                            if is_valid_hotspot_header_at(chunk_addr + win_s + h_off, m, k) {
                                let be_end = (h_off + 128).min(win.len());
                                let mut has_spawner_logic = false;
                                let mut matched_bp: Option<VerifiedBlockPos> = None;
                                let mut f_off = h_off + 16;
                                while f_off + 8 <= be_end {
                                    if let Some(ptr) = read_u64_le(win, f_off).map(|v| v as usize) {
                                        if spawner_logic_addr_set.contains(&ptr) {
                                            has_spawner_logic = true;
                                            break;
                                        }
                                        if matched_bp.is_none() {
                                            if let Some(&bp) = bp_by_addr.get(&ptr) {
                                                matched_bp = Some(bp);
                                            }
                                        }
                                    }
                                    f_off += 8;
                                }
                                if !has_spawner_logic {
                                    if let Some(bp) = matched_bp {
                                        if !spawner_coords.contains(&(bp.x, bp.y, bp.z))
                                            && !is_sectionpos_noise(bp.x, bp.y, bp.z, player)
                                        {
                                            if !show_chest_loot {
                                                local_entries.push(RawChestEntry {
                                                    x: bp.x,
                                                    y: bp.y,
                                                    z: bp.z,
                                                    slots: Vec::new(),
                                                    loot_path: None,
                                                    loot_name: None,
                                                    loot_seed: None,
                                                });
                                                break;
                                            }
                                            let slots = raw_slots_opt.get_or_insert_with(|| {
                                                let mut s = Vec::new();
                                                if cand.hdr_off + 124 <= buf.len() {
                                                    parse_arr27_slots(
                                                        &buf[cand.hdr_off..cand.hdr_off + 124],
                                                        read_slice,
                                                        oop_cfg,
                                                        region_idx,
                                                        &mut s,
                                                    );
                                                }
                                                s
                                            });
                                            local_entries.push(RawChestEntry {
                                                x: bp.x,
                                                y: bp.y,
                                                z: bp.z,
                                                slots: slots
                                                    .iter()
                                                    .map(|(count, candidate_item_oops)| {
                                                        RawStackSlot {
                                                            count: *count,
                                                            candidate_item_oops:
                                                                candidate_item_oops.clone(),
                                                        }
                                                    })
                                                    .collect(),
                                                loot_path: None,
                                                loot_name: None,
                                                loot_seed: None,
                                            });
                                            break;
                                        }
                                    }
                                }
                                break;
                            }
                        }
                        back += 4;
                    }
                }
            }

            local_entries
        })
        .collect();
    discovered.extend(stage_a_entries);

    // Stage C: Strict OOP-owned BlockEntity (+12..+80 B) for Unopened Structure Loot Identifiers
    if !loot_id_by_oop.is_empty() {
        let stage_c_entries: Vec<RawChestEntry> = verified_bps
            .par_iter()
            .flat_map(|&bp| {
                if spawner_coords.contains(&(bp.x, bp.y, bp.z))
                    || is_sectionpos_noise(bp.x, bp.y, bp.z, player)
                {
                    return Vec::new();
                }
                let Some(oop_pos) = oop_cfg.addr_to_oop(bp.pos_obj_addr) else {
                    return Vec::new();
                };
                let (chunk_addr, ref buf) = chunks[bp.chunk_idx];
                let s_start = bp.hdr_off.saturating_sub(1024);
                let s_end = (bp.hdr_off + 1024).min(buf.len());
                let needle = oop_pos.to_le_bytes();

                let mut seen_objs: HashSet<usize> = HashSet::new();
                let mut local_entries: Vec<RawChestEntry> = Vec::new();

                for rel_off in memmem::find_iter(&buf[s_start..s_end], &needle) {
                    let ref_off = s_start + rel_off;
                    let mut back = 12usize;
                    while back < 80 {
                        let Some(h_off) = ref_off.checked_sub(back) else {
                            break;
                        };
                        if let (Some(m), Some(k)) =
                            (read_u64_le(buf, h_off), read_u32_le(buf, h_off + 8))
                        {
                            if is_valid_hotspot_header_at(chunk_addr + h_off, m, k) {
                                let obj_addr = chunk_addr + h_off;
                                if seen_objs.insert(obj_addr) {
                                    let obj_end = (h_off + 80).min(buf.len());
                                    let fields = extract_object_oop_fields(&buf[h_off..obj_end]);
                                    if !spawner_logic_oops.is_empty()
                                        && fields.iter().any(|o| spawner_logic_oops.contains(o))
                                    {
                                        break;
                                    }
                                    if let Some((loot_oop, lp, ln)) = fields.iter().find_map(|&o| {
                                        loot_id_by_oop
                                            .get(&o)
                                            .map(|(lp, ln)| (o, lp.clone(), ln.clone()))
                                    }) {
                                        let (loot_path, loot_seed) = if show_chest_loot {
                                            let ex = [oop_pos, loot_oop];
                                            let seed = extract_loot_table_seed(
                                                &buf[h_off..obj_end],
                                                oop_cfg,
                                                region_idx,
                                                read_slice,
                                                &ex,
                                            );
                                            (Some(lp), seed)
                                        } else {
                                            (None, None)
                                        };
                                        local_entries.push(RawChestEntry {
                                            x: bp.x,
                                            y: bp.y,
                                            z: bp.z,
                                            slots: Vec::new(),
                                            loot_path,
                                            loot_name: Some(ln),
                                            loot_seed,
                                        });
                                    }
                                }
                                break;
                            }
                        }
                        back += 4;
                    }
                }
                local_entries
            })
            .collect();
        discovered.extend(stage_c_entries);
    }

    // Stage 1 + Stage 2: Build/reuse PID-cached `item_oop -> ItemInfo` lookup only when reading loot
    if show_chest_loot {
        let mut negative_misses: HashSet<u32> = HashSet::new();
        let mut unresolved_for_registry: Vec<u32> = Vec::new();
        for entry in &discovered {
            for slot in &entry.slots {
                let mut slot_resolved = false;
                for &oop in &slot.candidate_item_oops {
                    if item_registry.contains_key(&oop) {
                        slot_resolved = true;
                        break;
                    }
                    if !negative_misses.contains(&oop) {
                        if let Some(name) =
                            resolve_item_oop_forward(oop, read_slice, oop_cfg, region_idx)
                        {
                            item_registry.insert(oop, name);
                            slot_resolved = true;
                            break;
                        } else {
                            negative_misses.insert(oop);
                        }
                    }
                }
                if !slot_resolved {
                    for &oop in &slot.candidate_item_oops {
                        if !item_registry.contains_key(&oop) {
                            unresolved_for_registry.push(oop);
                        }
                    }
                }
            }
        }
        unresolved_for_registry.sort_unstable();
        unresolved_for_registry.dedup();
        if !unresolved_for_registry.is_empty() {
            let reg_map = resolve_item_oops_via_registry(
                &unresolved_for_registry,
                chunks,
                read_slice,
                oop_cfg,
                region_idx,
            );
            for (oop, name) in reg_map {
                item_registry.insert(oop, name);
            }
        }
    }

    #[derive(Clone)]
    struct ChestCand {
        x: i32,
        y: i32,
        z: i32,
        items: HashMap<String, i32>,
        loot_name: Option<String>,
    }

    impl ChestCand {
        fn rank(&self) -> (bool, bool, i32) {
            let target_total: i32 = self
                .items
                .iter()
                .filter(|(id, _)| is_target_item(id))
                .map(|(_, &c)| c)
                .sum();
            let total: i32 = self.items.values().sum();
            (target_total > 0 || !self.items.is_empty(), self.loot_name.is_some(), total)
        }
    }

    let mut deduped: HashMap<(i32, i32, i32), ChestCand> = HashMap::new();
    for entry in discovered {
        let mut items: HashMap<String, i32> = HashMap::new();
        if show_chest_loot {
            for slot in &entry.slots {
                for &oop in &slot.candidate_item_oops {
                    if let Some(name) = item_registry.get(&oop) {
                        *items.entry(name.clone()).or_insert(0) += slot.count;
                        break;
                    }
                }
            }
            if items.is_empty() {
                if let (Some(ref lp), Some(seed)) = (&entry.loot_path, entry.loot_seed) {
                    if let Some(gen_items) = generate_loot_items(lp, seed) {
                        items = gen_items;
                    }
                }
            }
        }
        let cand = ChestCand {
            x: entry.x,
            y: entry.y,
            z: entry.z,
            items,
            loot_name: entry.loot_name,
        };
        let key = (cand.x, cand.y, cand.z);
        match deduped.get_mut(&key) {
            Some(prev) if cand.rank() > prev.rank() => *prev = cand,
            None => {
                deduped.insert(key, cand);
            }
            _ => {}
        }
    }

    let mut singles: Vec<ChestCand> = deduped.into_values().collect();
    singles.sort_by_key(|c| (c.y, c.x, c.z));
    let mut used = vec![false; singles.len()];
    let mut results: Vec<ChestResult> = Vec::new();

    for i in 0..singles.len() {
        if used[i] {
            continue;
        }
        let mut partner_idx: Option<usize> = None;
        for j in (i + 1)..singles.len() {
            if used[j] {
                continue;
            }
            if singles[j].y != singles[i].y {
                if singles[j].y > singles[i].y {
                    break;
                }
                continue;
            }
            if (singles[i].x - singles[j].x).abs() + (singles[i].z - singles[j].z).abs() == 1 {
                partner_idx = Some(j);
                break;
            }
        }

        if let Some(j) = partner_idx {
            used[i] = true;
            used[j] = true;
            let a = &singles[i];
            let b = &singles[j];
            let mx = (a.x + b.x) as f64 / 2.0;
            let mz = (a.z + b.z) as f64 / 2.0;

            let mut combined_items = a.items.clone();
            for (k, &v) in &b.items {
                *combined_items.entry(k.clone()).or_insert(0) += v;
            }

            let loot_type = a.loot_name.clone().or_else(|| b.loot_name.clone());
            let is_non_empty = !combined_items.is_empty() || loot_type.is_some();
            let (s, has_tgt) = format_items_summary(&combined_items);
            let container_label = if let Some(ref ln) = loot_type {
                format!("Unopened Chest ({ln})")
            } else {
                "Double Chest".to_string()
            };
            let (label, is_loot, has_target_item) = if has_tgt {
                let prefix = if let Some(ref ln) = loot_type {
                    format!("Unopened ({ln})")
                } else {
                    "Double Chest".to_string()
                };
                (format!("{prefix}: {s}"), is_loot_opt(&loot_type), true)
            } else if let Some(ref ln) = loot_type {
                (format!("Unopened Chest ({ln})"), true, false)
            } else {
                ("Double Chest".to_string(), false, false)
            };

            let (chunk_x, chunk_z, rel_x, rel_z, chunk_str) =
                compute_chunk_coords(mx.floor() as i32, mz.floor() as i32);
            let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) =
                vector_or_blank(player, mx + 0.5, a.y as f64, mz + 0.5);
            results.push(ChestResult {
                label,
                container_label,
                is_loot,
                loot_type,
                has_target_item,
                is_non_empty,
                x: mx,
                y: a.y,
                z: mz,
                chunk_x,
                chunk_z,
                rel_x,
                rel_z,
                chunk_str,
                horiz_dist: horiz,
                dist_str: d_s,
                vert_str: v_s,
                dir_str: dir_s,
                yaw_str: yaw_s,
                pitch_str: pitch_s,
            });
        } else {
            used[i] = true;
            let a = &singles[i];
            let loot_type = a.loot_name.clone();
            let is_non_empty = !a.items.is_empty() || loot_type.is_some();
            let (s, has_tgt) = format_items_summary(&a.items);
            let container_label = if let Some(ref ln) = loot_type {
                format!("Unopened Chest ({ln})")
            } else {
                "Chest".to_string()
            };
            let (label, is_loot, has_target_item) = if has_tgt {
                let prefix = if let Some(ref ln) = loot_type {
                    format!("Unopened ({ln})")
                } else {
                    "Chest".to_string()
                };
                (format!("{prefix}: {s}"), loot_type.is_some(), true)
            } else if let Some(ref ln) = loot_type {
                (format!("Unopened Chest ({ln})"), true, false)
            } else {
                ("Chest".to_string(), false, false)
            };

            let (chunk_x, chunk_z, rel_x, rel_z, chunk_str) =
                compute_chunk_coords(a.x, a.z);
            let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) =
                vector_or_blank(player, a.x as f64 + 0.5, a.y as f64, a.z as f64 + 0.5);
            results.push(ChestResult {
                label,
                container_label,
                is_loot,
                loot_type,
                has_target_item,
                is_non_empty,
                x: a.x as f64,
                y: a.y,
                z: a.z as f64,
                chunk_x,
                chunk_z,
                rel_x,
                rel_z,
                chunk_str,
                horiz_dist: horiz,
                dist_str: d_s,
                vert_str: v_s,
                dir_str: dir_s,
                yaw_str: yaw_s,
                pitch_str: pitch_s,
            });
        }
    }

    results.sort_by(|a, b| {
        let da = a.horiz_dist.unwrap_or(f64::INFINITY);
        let db = b.horiz_dist.unwrap_or(f64::INFINITY);
        da.total_cmp(&db)
            .then(a.x.total_cmp(&b.x))
            .then(a.y.cmp(&b.y))
            .then(a.z.total_cmp(&b.z))
    });
    results
}

#[inline]
fn is_loot_opt(loot: &Option<String>) -> bool {
    loot.is_some()
}

// --- Unified Scan Orchestrator & Range Filter ---

// --- Live Barter & Endgame Quota Tracker (PlayerInventory + Nearby Dropped ItemEntity) ---

fn is_tracked_barter_item(id: &str) -> bool {
    matches!(
        id,
        "ender_pearl"
            | "obsidian"
            | "potion"
            | "splash_potion"
            | "string"
            | "crying_obsidian"
            | "glowstone_dust"
            | "glowstone"
            | "respawn_anchor"
    ) || id.ends_with("_wool")
        || id.ends_with("_bed")
}

fn item_stack_is_fire_res_potion<F>(
    stack_bytes: &[u8],
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
) -> bool
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let pats = patterns();
    if pats.fire_res_finders.iter().any(|f| f.find(stack_bytes).is_some()) {
        return true;
    }

    let mut visited: HashSet<usize> = HashSet::new();
    let mut queue: Vec<(usize, usize)> = Vec::new();
    for oop in extract_object_oop_fields(stack_bytes) {
        if let Some(addr) = region_idx.resolve_oop(oop, oop_cfg, 16) {
            if visited.insert(addr) {
                queue.push((addr, 0));
            }
        }
    }

    let mut idx = 0usize;
    while idx < queue.len() && visited.len() <= 24 {
        let (addr, depth) = queue[idx];
        idx += 1;
        let Some(bytes) = read_slice(addr, 128) else {
            continue;
        };
        if pats.fire_res_finders.iter().any(|f| f.find(&bytes).is_some()) {
            return true;
        }
        if let Some(text) = read_java_string_content(addr, read_slice, oop_cfg, region_idx) {
            if text.contains("fire_resistance") {
                return true;
            }
        }
        if depth >= 3 {
            continue;
        }
        for oop in extract_object_oop_fields(&bytes) {
            if let Some(child_addr) = region_idx.resolve_oop(oop, oop_cfg, 16) {
                if visited.insert(child_addr) {
                    queue.push((child_addr, depth + 1));
                }
            }
        }
    }
    false
}

fn try_parse_tracked_item_stack<F>(
    stack_bytes: &[u8],
    item_registry: &mut HashMap<u32, String>,
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
) -> Option<(i32, String, bool)>
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    if stack_bytes.len() < 24 {
        return None;
    }
    let (sm, sk) = (read_u64_le(stack_bytes, 0)?, read_u32_le(stack_bytes, 8)?);
    if !is_valid_hotspot_header(sm, sk) {
        return None;
    }
    let mut count = None;
    let mut off = 12usize;
    while off + 4 <= stack_bytes.len().min(40) {
        let v = read_i32_le(stack_bytes, off).unwrap_or(0);
        if (1..=64).contains(&v) {
            count = Some(v);
            break;
        }
        off += 4;
    }
    let cnt = count?;
    let oops = extract_object_oop_fields(stack_bytes);
    if oops.is_empty() {
        return None;
    }
    let mut item_id: Option<String> = None;
    for &oop in &oops {
        if let Some(cached) = item_registry.get(&oop) {
            item_id = Some(cached.clone());
            break;
        }
        if let Some(resolved) = resolve_item_oop_forward(oop, read_slice, oop_cfg, region_idx) {
            item_registry.insert(oop, resolved.clone());
            item_id = Some(resolved);
            break;
        }
    }
    let id = item_id?;
    if !is_tracked_barter_item(&id) {
        return None;
    }
    let is_fire_res = if id == "potion" || id == "splash_potion" {
        item_stack_is_fire_res_potion(stack_bytes, read_slice, oop_cfg, region_idx)
    } else {
        false
    };
    Some((cnt, id, is_fire_res))
}

fn apply_barter_item(quota: &mut BarterQuota, id: &str, count: i32, is_fire_res: bool) {
    match id {
        "ender_pearl" => quota.ender_pearls += count,
        "obsidian" => quota.obsidian += count,
        "potion" | "splash_potion" if is_fire_res => quota.fire_res_potions += count,
        "string" => quota.string += count,
        "crying_obsidian" => quota.crying_obsidian += count,
        "glowstone_dust" => quota.glowstone_dust += count,
        "glowstone" => quota.glowstone_blocks += count,
        "respawn_anchor" => quota.respawn_anchors += count,
        _ if id.ends_with("_wool") => quota.wool += count,
        _ if id.ends_with("_bed") => quota.beds += count,
        _ => {}
    }
}

fn collect_barter_quota<F>(
    chunks: &[(usize, Vec<u8>)],
    read_slice: &F,
    player_entity_addrs: &[usize],
    player: Option<&PlayerPosition>,
    box_klass: Option<u32>,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
    item_registry: &mut HashMap<u32, String>,
) -> BarterQuota
where
    F: Fn(usize, usize) -> Option<Vec<u8>> + Sync,
{
    let mut quota = BarterQuota::default();

    // 1. Live PlayerInventory (main Object[36], armor Object[4], offHand Object[1]):
    //    Inspect each matched PlayerEntity independently and pick the single highest-total
    //    inventory so ClientPlayerEntity and ServerPlayerEntity are never double-counted.
    let mut best_inv_items: Vec<(i32, String, bool)> = Vec::new();
    let mut best_inv_score: i32 = 0;

    for &ent_addr in player_entity_addrs {
        let mut visited: HashSet<usize> = HashSet::new();
        let mut queue: Vec<(usize, usize)> = Vec::new();
        if visited.insert(ent_addr) {
            queue.push((ent_addr, 0));
        }

        let mut seen_36 = false;
        let mut seen_4 = false;
        let mut seen_1 = false;
        let mut ent_items: Vec<(i32, String, bool)> = Vec::new();

        let mut q_idx = 0usize;
        while q_idx < queue.len() && visited.len() <= 192 {
            let (addr, depth) = queue[q_idx];
            q_idx += 1;
            if !region_idx.contains(addr, 20) {
                continue;
            }
            let Some(hdr_bytes) = read_slice(addr, 128) else {
                continue;
            };
            let (Some(m), Some(k)) = (read_u64_le(&hdr_bytes, 0), read_u32_le(&hdr_bytes, 8))
            else {
                continue;
            };
            if !is_valid_hotspot_header(m, k) {
                continue;
            }

            let arr_len = read_i32_le(&hdr_bytes, 12).unwrap_or(-1);
            let target_len = match arr_len {
                36 if !seen_36 => Some(36usize),
                4 if !seen_4 => Some(4usize),
                1 if !seen_1 && (seen_36 || seen_4) => Some(1usize),
                _ => None,
            };
            if let Some(len) = target_len {
                if let Some(arr_full) = read_slice(addr, 16 + len * 4) {
                    if arr_full.len() >= 16 + len * 4 {
                        let valid_slots = (0..len).all(|s| {
                            let o = read_u32_le(&arr_full, 16 + s * 4).unwrap_or(0);
                            o == 0 || region_idx.resolve_oop(o, oop_cfg, 24).is_some()
                        });
                        if valid_slots {
                            let mut parsed_stacks = Vec::new();
                            for s in 0..len {
                                let o = read_u32_le(&arr_full, 16 + s * 4).unwrap_or(0);
                                if o == 0 {
                                    continue;
                                }
                                if let Some(s_addr) = region_idx.resolve_oop(o, oop_cfg, 24) {
                                    if let Some(s_bytes) = read_slice(s_addr, 64) {
                                        if let Some(parsed) = try_parse_tracked_item_stack(
                                            &s_bytes,
                                            item_registry,
                                            read_slice,
                                            oop_cfg,
                                            region_idx,
                                        ) {
                                            parsed_stacks.push(parsed);
                                        }
                                    }
                                }
                            }
                            if !parsed_stacks.is_empty() || len == 36 || len == 4 {
                                match len {
                                    36 => seen_36 = true,
                                    4 => seen_4 = true,
                                    1 => seen_1 = true,
                                    _ => {}
                                }
                                ent_items.extend(parsed_stacks);
                                continue;
                            }
                        }
                    }
                }
            }

            if depth >= 5 {
                continue;
            }
            for oop in extract_object_oop_fields(&hdr_bytes) {
                if let Some(child_addr) = region_idx.resolve_oop(oop, oop_cfg, 20) {
                    if visited.insert(child_addr) {
                        queue.push((child_addr, depth + 1));
                    }
                }
            }
        }

        let score: i32 = ent_items.iter().map(|(c, _, _)| *c).sum();
        if score > best_inv_score {
            best_inv_score = score;
            best_inv_items = ent_items;
        }
    }

    for (cnt, id, is_fire_res) in best_inv_items {
        apply_barter_item(&mut quota, &id, cnt, is_fire_res);
    }

    // 2. Dropped ItemEntity objects within 16 blocks horizontally & vertically of player
    if let (Some(p), Some(bk)) = (player, box_klass) {
        let needle = bk.to_le_bytes();
        let nearby_item_boxes: Vec<(usize, usize, f64, f64, f64)> = chunks
            .par_iter()
            .enumerate()
            .flat_map(|(c_idx, (c_addr, buf))| {
                let mut local = Vec::new();
                for idx in memmem::find_iter(buf, &needle) {
                    let Some(hdr_off) = idx.checked_sub(8) else {
                        continue;
                    };
                    let Some((klass, vals)) = read_hotspot_box(buf, hdr_off) else {
                        continue;
                    };
                    if klass != bk || !vals.iter().all(|v| v.is_finite()) {
                        continue;
                    }
                    let dx = vals[3] - vals[0];
                    let dy = vals[4] - vals[1];
                    let dz = vals[5] - vals[2];
                    if (dx - 0.25).abs() >= 0.03
                        || (dy - 0.25).abs() >= 0.03
                        || (dz - 0.25).abs() >= 0.03
                    {
                        continue;
                    }
                    let cx = (vals[0] + vals[3]) * 0.5;
                    let cy = vals[1];
                    let cz = (vals[2] + vals[5]) * 0.5;
                    if (cx - p.x).hypot(cz - p.z) <= 16.0 && (cy - p.y).abs() <= 16.0 {
                        local.push((c_idx, c_addr + hdr_off, cx, cy, cz));
                    }
                }
                local
            })
            .collect();

        let mut counted_drops: Vec<(f64, f64, f64, i32, String, bool)> = Vec::new();
        for (c_idx, box_addr, cx, cy, cz) in nearby_item_boxes {
            let Some(box_oop) = oop_cfg.addr_to_oop(box_addr) else {
                continue;
            };
            let (c_addr, ref buf) = chunks[c_idx];
            let Some(hdr_off) = box_addr.checked_sub(c_addr) else {
                continue;
            };
            let win_s = hdr_off.saturating_sub(4096);
            let win_e = (hdr_off + 4096).min(buf.len());
            let box_needle = box_oop.to_le_bytes();

            let mut owner_addrs: Vec<usize> = Vec::new();
            for rel in memmem::find_iter(&buf[win_s..win_e], &box_needle) {
                let ref_off = win_s + rel;
                let mut back = 12usize;
                while back <= 128 {
                    let Some(h_off) = ref_off.checked_sub(back) else {
                        break;
                    };
                    if let (Some(m), Some(k)) =
                        (read_u64_le(buf, h_off), read_u32_le(buf, h_off + 8))
                    {
                        if is_valid_hotspot_header_at(c_addr + h_off, m, k) {
                            owner_addrs.push(c_addr + h_off);
                            break;
                        }
                    }
                    back += 4;
                }
            }

            let mut visited: HashSet<usize> = HashSet::new();
            let mut queue: Vec<(usize, usize)> = Vec::new();
            for oa in owner_addrs {
                if visited.insert(oa) {
                    queue.push((oa, 0));
                }
            }

            let mut found_stack: Option<(i32, String, bool)> = None;
            let mut q_idx = 0usize;
            while q_idx < queue.len() && visited.len() <= 32 {
                let (addr, depth) = queue[q_idx];
                q_idx += 1;
                let Some(obj_bytes) = read_slice(addr, 128) else {
                    continue;
                };
                if depth > 0 {
                    if let Some(parsed) = try_parse_tracked_item_stack(
                        &obj_bytes,
                        item_registry,
                        read_slice,
                        oop_cfg,
                        region_idx,
                    ) {
                        found_stack = Some(parsed);
                        break;
                    }
                }
                if depth >= 4 {
                    continue;
                }
                for oop in extract_object_oop_fields(&obj_bytes) {
                    if let Some(child_addr) = region_idx.resolve_oop(oop, oop_cfg, 24) {
                        if visited.insert(child_addr) {
                            queue.push((child_addr, depth + 1));
                        }
                    }
                }
            }

            if let Some((cnt, id, is_fire_res)) = found_stack {
                let is_twin = counted_drops.iter().any(|(px, py, pz, pc, pid, pf)| {
                    *pc == cnt
                        && *pid == id
                        && *pf == is_fire_res
                        && (px - cx).hypot(pz - cz) <= 0.15
                        && (py - cy).abs() <= 0.15
                });
                if !is_twin {
                    apply_barter_item(&mut quota, &id, cnt, is_fire_res);
                    counted_drops.push((cx, cy, cz, cnt, id, is_fire_res));
                }
            }
        }
    }

    quota.recompute();
    quota
}

fn current_hms_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!(
        "{:02}:{:02}:{:02}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60
    )
}

/// Bounded (< 15ms) direct pointer walk from active `PlayerEntity -> ServerWorld` through
/// `ServerChunkManager -> ThreadedAnvilChunkStorage -> chunkHolders -> ChunkHolder -> WorldChunk/ProtoChunk`
/// to read `structureStarts` and `blockEntities` directly via live JVM OOP pointers on Scan #1.
fn walk_server_world_chunks_direct<F>(
    player_entity_addrs: &[usize],
    dimension: Dimension,
    bp_klass: Option<u32>,
    bb_klass: Option<u32>,
    read_slice: &F,
    oop_cfg: CompressedOopConfig,
    region_idx: &RegionAddressIndex,
    player: Option<&PlayerPosition>,
    options: ScannerOptions,
) -> (Vec<SpawnerResult>, Vec<StructureResult>, Vec<ChestResult>)
where
    F: Fn(usize, usize) -> Option<Vec<u8>>,
{
    let mut direct_spawners: Vec<SpawnerResult> = Vec::new();
    let mut direct_structures: Vec<StructureResult> = Vec::new();
    let mut direct_chests: Vec<ChestResult> = Vec::new();

    if player_entity_addrs.is_empty() {
        return (direct_spawners, direct_structures, direct_chests);
    }

    let deadline = Instant::now() + std::time::Duration::from_millis(14);
    let mut world_roots: Vec<usize> = Vec::new();
    let mut seen_roots: HashSet<usize> = HashSet::new();

    for &ea in player_entity_addrs {
        if ea == 0 || !region_idx.contains(ea, 24) {
            continue;
        }
        let Some(ent_bytes) = read_slice(ea, 512) else {
            continue;
        };
        for oop in extract_object_oop_fields(&ent_bytes) {
            let Some(w_addr) = region_idx.resolve_oop(oop, oop_cfg, 24) else {
                continue;
            };
            if seen_roots.insert(w_addr)
                && read_world_dimension_direct(w_addr, read_slice, oop_cfg, region_idx).is_some()
            {
                world_roots.push(w_addr);
            }
        }
    }

    if world_roots.is_empty() {
        return (direct_spawners, direct_structures, direct_chests);
    }

    let read_direct_bb = |addr: usize| -> Option<[i32; 6]> {
        let b = read_slice(addr, 40)?;
        let (m, k) = (read_u64_le(&b, 0)?, read_u32_le(&b, 8)?);
        if k < 0x0001_0000 || !is_valid_hotspot_header_at(addr, m, k) {
            return None;
        }
        if let Some(bk) = bb_klass {
            if k != bk {
                return None;
            }
        }
        let min_x = read_i32_le(&b, 12)?;
        let min_y = read_i32_le(&b, 16)?;
        let min_z = read_i32_le(&b, 20)?;
        let max_x = read_i32_le(&b, 24)?;
        let max_y = read_i32_le(&b, 28)?;
        let max_z = read_i32_le(&b, 32)?;
        let w = max_x.checked_sub(min_x)?;
        let h = max_y.checked_sub(min_y)?;
        let d = max_z.checked_sub(min_z)?;
        if (4..=400).contains(&w)
            && (2..=180).contains(&h)
            && (4..=400).contains(&d)
            && (0..=255).contains(&min_y)
            && (0..=255).contains(&max_y)
            && is_sane_blockpos(min_x, min_y, min_z)
        {
            Some([min_x, min_y, min_z, max_x, max_y, max_z])
        } else {
            None
        }
    };

    let read_direct_bp = |addr: usize| -> Option<(i32, i32, i32)> {
        let b = read_slice(addr, 24)?;
        let (m, k) = (read_u64_le(&b, 0)?, read_u32_le(&b, 8)?);
        if k < 0x0001_0000
            || !is_valid_hotspot_header_at(addr, m, k)
            || !crate::memory::is_non_primitive_klass(k)
        {
            return None;
        }
        if let Some(pk) = bp_klass {
            if k != pk {
                return None;
            }
        }
        let x = read_i32_le(&b, 12)?;
        let y = read_i32_le(&b, 16)?;
        let z = read_i32_le(&b, 20)?;
        if (0..=255).contains(&y)
            && is_sane_blockpos(x, y, z)
            && !is_sectionpos_noise(x, y, z, player)
        {
            Some((x, y, z))
        } else {
            None
        }
    };

    let mut visited: HashSet<usize> = HashSet::new();
    let mut queue: Vec<(usize, usize)> = Vec::new();
    for &wr in &world_roots {
        if visited.insert(wr) {
            queue.push((wr, 0));
        }
    }

    let mut seen_spawner_xyz: HashSet<(i32, i32, i32)> = HashSet::new();
    let mut seen_struct_keys: HashSet<(&'static str, i32, i32)> = HashSet::new();
    let mut seen_chest_xyz: HashSet<(i32, i32, i32)> = HashSet::new();

    let mut q_idx = 0usize;
    while q_idx < queue.len() && visited.len() <= 2048 && Instant::now() < deadline {
        let (addr, depth) = queue[q_idx];
        q_idx += 1;
        if !region_idx.contains(addr, 24) {
            continue;
        }
        let Some(obj_bytes) = read_slice(addr, 192) else {
            continue;
        };
        let (Some(m), Some(k)) = (read_u64_le(&obj_bytes, 0), read_u32_le(&obj_bytes, 8)) else {
            continue;
        };
        if k < 0x0001_0000 || !is_valid_hotspot_header_at(addr, m, k) {
            continue;
        }

        // Check if this object is an Object[] array (e.g., chunkHolders.value, HashMap.table, ArrayList.elementData)
        if let Some(arr_len) = read_i32_le(&obj_bytes, 12) {
            if (1..=4096).contains(&arr_len) && depth < 9 {
                let sample_n = (arr_len as usize).min(4);
                let looks_like_oop_arr = (0..sample_n).all(|s| {
                    let o = read_u32_le(&obj_bytes, 16 + s * 4).unwrap_or(0);
                    o == 0 || region_idx.resolve_oop(o, oop_cfg, 16).is_some()
                });
                if looks_like_oop_arr {
                    let slots = (arr_len as usize).min(512);
                    let arr_read_len = 16 + slots * 4;
                    if let Some(full_arr) = read_slice(addr, arr_read_len) {
                        for s in 0..slots {
                            let o = read_u32_le(&full_arr, 16 + s * 4).unwrap_or(0);
                            if o >= 0x0001_0000 {
                                if let Some(child_addr) = region_idx.resolve_oop(o, oop_cfg, 24) {
                                    if visited.insert(child_addr) && visited.len() <= 2048 {
                                        queue.push((child_addr, depth + 1));
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
            }
        }

        let field_oops = extract_object_oop_fields(&obj_bytes);
        if depth >= 2 && !field_oops.is_empty() {
            // 1. Check if this object is a StructureStart (holds a BlockBox + structure type / feature)
            let mut found_bb: Option<[i32; 6]> = None;
            let mut found_bp: Option<(i32, i32, i32)> = None;
            let mut child_addrs: Vec<usize> = Vec::new();
            for &fo in &field_oops {
                if let Some(ca) = region_idx.resolve_oop(fo, oop_cfg, 24) {
                    if !child_addrs.contains(&ca) {
                        child_addrs.push(ca);
                    }
                    if found_bb.is_none() {
                        found_bb = read_direct_bb(ca);
                    }
                    if found_bp.is_none() {
                        found_bp = read_direct_bp(ca);
                    }
                }
            }

            if let Some([min_x, min_y, min_z, max_x, max_y, max_z]) = found_bb {
                if let Some(st_name) = walk_oop_graph_for_match(
                    &child_addrs,
                    |b| {
                        match_structure_hits_in_bytes(b, 0)
                            .into_iter()
                            .next()
                            .map(|(_, s)| s.to_string())
                    },
                    read_slice,
                    oop_cfg,
                    region_idx,
                    3,
                    48,
                ) {
                    let st_static: &'static str = match st_name.as_str() {
                        "Bastion (Treasure)" => "Bastion (Treasure)",
                        "Bastion (Bridge)" => "Bastion (Bridge)",
                        "Bastion (Hoglin Stables)" => "Bastion (Hoglin Stables)",
                        "Bastion (Housing)" => "Bastion (Housing)",
                        "Bastion Remnant" => "Bastion Remnant",
                        "Nether Fortress" => "Nether Fortress",
                        "Village" => "Village",
                        "Shipwreck" => "Shipwreck",
                        "Desert Temple" => "Desert Temple",
                        "Ruined Portal" => "Ruined Portal",
                        "Mineshaft" => "Mineshaft",
                        "Stronghold" => "Stronghold",
                        "Buried Treasure" => "Buried Treasure",
                        "Ocean Monument" => "Ocean Monument",
                        "Ocean Ruin" => "Ocean Ruin",
                        "Jungle Temple" => "Jungle Temple",
                        "Pillager Outpost" => "Pillager Outpost",
                        "Igloo" => "Igloo",
                        "Witch Hut" => "Witch Hut",
                        "Woodland Mansion" => "Woodland Mansion",
                        "Nether Fossil" => "Nether Fossil",
                        "End City" => "End City",
                        _ => "",
                    };
                    if !st_static.is_empty()
                        && is_structure_allowed_in_dimension(st_static, dimension)
                    {
                        let cx = (min_x + max_x) / 2;
                        let cy = (min_y + max_y) / 2;
                        let cz = (min_z + max_z) / 2;
                        let w = max_x - min_x;
                        let d = max_z - min_z;
                        if seen_struct_keys.insert((st_static, cx / 16, cz / 16)) {
                            let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) =
                                vector_or_blank(player, cx as f64 + 0.5, cy as f64, cz as f64 + 0.5);
                            direct_structures.push(StructureResult {
                                structure_type: st_static.to_string(),
                                center_x: cx,
                                center_y: cy,
                                center_z: cz,
                                span_str: format!("{w}×{d}m"),
                                horiz_dist: horiz,
                                dist_str: d_s,
                                vert_str: v_s,
                                dir_str: dir_s,
                                yaw_str: yaw_s,
                                pitch_str: pitch_s,
                            });
                        }
                    }
                }
            }

            // 2. Check if this object is a BlockEntity (MobSpawnerBlockEntity or ChestBlockEntity)
            if let Some((bx, by, bz)) = found_bp {
                // Check for MobSpawnerLogic child (has 200 & 800 or resolves to blaze/silverfish)
                let mut spawner_delay: Option<i32> = None;
                let mut logic_children: Vec<usize> = Vec::new();
                for &ca in &child_addrs {
                    if let Some(cb) = read_slice(ca, 96) {
                        let mut has_200 = false;
                        let mut has_800 = false;
                        let mut cand_delay: Option<i32> = None;
                        let mut io = 12usize;
                        while io + 4 <= cb.len() {
                            if let Some(iv) = read_i32_le(&cb, io) {
                                if iv == 200 {
                                    has_200 = true;
                                } else if iv == 800 {
                                    has_800 = true;
                                } else if (1..=800).contains(&iv)
                                    && !matches!(iv, 4 | 6 | 16)
                                    && cand_delay.is_none()
                                {
                                    cand_delay = Some(iv);
                                }
                            }
                            io += 4;
                        }
                        if has_200 && has_800 {
                            spawner_delay = cand_delay.or(Some(20));
                            logic_children.push(ca);
                        }
                    }
                }
                if !logic_children.is_empty() {
                    if let Some(mob_id) = walk_oop_graph_for_match(
                        &logic_children,
                        |b| match_closest_mob_id_in_bytes(b, 0),
                        read_slice,
                        oop_cfg,
                        region_idx,
                        5,
                        64,
                    ) {
                        let display_mob = match mob_id.as_str() {
                            "blaze" => Some("Blaze"),
                            "silverfish" => Some("Silverfish"),
                            _ => None,
                        };
                        if let Some(dmob) = display_mob {
                            if seen_spawner_xyz.insert((bx, by, bz)) {
                                let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) = vector_or_blank(
                                    player,
                                    bx as f64 + 0.5,
                                    by as f64,
                                    bz as f64 + 0.5,
                                );
                                let timer_str = spawner_delay
                                    .map(|t| format!("{:.1}s", t as f64 / 20.0))
                                    .unwrap_or_else(|| "-".to_string());
                                direct_spawners.push(SpawnerResult {
                                    mob_type: dmob.to_string(),
                                    x: bx,
                                    y: by,
                                    z: bz,
                                    spawn_delay_ticks: spawner_delay,
                                    timer_str,
                                    horiz_dist: horiz,
                                    dist_str: d_s,
                                    vert_str: v_s,
                                    dir_str: dir_s,
                                    yaw_str: yaw_s,
                                    pitch_str: pitch_s,
                                });
                            }
                        }
                    }
                } else if options.scan_chests {
                    // Check for ChestBlockEntity lootTable Identifier("minecraft", "chests/...")
                    for &ca in &child_addrs {
                        if let Some((_ns, path)) =
                            read_identifier_pair(ca, read_slice, oop_cfg, region_idx)
                        {
                            if let Some(raw_loot) = path.strip_prefix("chests/") {
                                let ln = format_loot_name(raw_loot);
                                if seen_chest_xyz.insert((bx, by, bz)) {
                                    let container_label = format!("Unopened Chest ({ln})");
                                    let (chunk_x, chunk_z, rel_x, rel_z, chunk_str) =
                                        compute_chunk_coords(bx, bz);
                                    let (horiz, d_s, v_s, dir_s, yaw_s, pitch_s) = vector_or_blank(
                                        player,
                                        bx as f64 + 0.5,
                                        by as f64,
                                        bz as f64 + 0.5,
                                    );
                                    direct_chests.push(ChestResult {
                                        label: container_label.clone(),
                                        container_label,
                                        is_loot: true,
                                        loot_type: Some(ln),
                                        has_target_item: false,
                                        is_non_empty: true,
                                        x: bx as f64,
                                        y: by,
                                        z: bz as f64,
                                        chunk_x,
                                        chunk_z,
                                        rel_x,
                                        rel_z,
                                        chunk_str,
                                        horiz_dist: horiz,
                                        dist_str: d_s,
                                        vert_str: v_s,
                                        dir_str: dir_s,
                                        yaw_str: yaw_s,
                                        pitch_str: pitch_s,
                                    });
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }

        if depth < 8 {
            for &fo in &field_oops {
                if let Some(ca) = region_idx.resolve_oop(fo, oop_cfg, 24) {
                    if visited.insert(ca) && visited.len() <= 2048 {
                        queue.push((ca, depth + 1));
                    }
                }
            }
        }
    }

    (direct_spawners, direct_structures, direct_chests)
}

pub fn run_world_scan<F>(
    chunks: &[(usize, Vec<u8>)],
    read_slice: &F,
    spans: &[(usize, usize)],
    pid: u32,
    render_distance: u32,
    max_render_blocks: u32,
    cache: &mut JvmKlassCache,
    trimmed_bytes: usize,
    override_player: Option<(f64, f64, f64)>,
    options: ScannerOptions,
) -> ScanSnapshot
where
    F: Fn(usize, usize) -> Option<Vec<u8>> + Sync,
{
    let t0 = Instant::now();
    let region_idx = RegionAddressIndex::new(spans);

    let chunk_starts: Vec<usize> = chunks.iter().map(|c| c.0).collect();
    let cached_read = |addr: usize, size: usize| -> Option<Vec<u8>> {
        if let Some(slice) = read_slice_from_chunks(chunks, &chunk_starts, addr, size) {
            return Some(slice.to_vec());
        }
        read_slice(addr, size)
    };

    // === PHASE 1: Calibration & Complete Table Initialization (Zero Repeat Win32 Reads) ===
    let cold_bp = cache.blockpos_klass.is_none();
    let cold_bb = cache.blockbox_klass.is_none();

    let mut player_pos: Option<PlayerPosition> = override_player.map(|(x, y, z)| PlayerPosition {
        x,
        y,
        z,
        box_obj_addr: None,
        box_address: None,
    });
    let mut player_entity_addrs: Vec<usize> = Vec::new();
    let need_player_scan = player_pos.is_none();
    let cached_box_klass = cache.box_klass;
    let mut known_bb_klass = cache.blockbox_klass;
    let cached_bp_klass = cache.blockpos_klass;

    let chunk_results: Vec<ChunkScanResult> = chunks
        .par_iter()
        .enumerate()
        .map(|(c_idx, (c_addr, buf))| {
            scan_chunk_single_pass(
                c_idx,
                *c_addr,
                buf,
                need_player_scan,
                cached_box_klass,
                known_bb_klass,
                cached_bp_klass,
                options.scan_chests,
            )
        })
        .collect();

    let mut player_box_cands = Vec::new();
    let mut abilities_addrs: HashSet<usize> = HashSet::new();
    let mut all_spawner_sigs = Vec::new();
    let mut all_spawner_mob_hits = Vec::new();
    let mut raw_boxes = Vec::new();
    let mut raw_bps = Vec::new();
    let mut arr27_cands = Vec::new();
    let mut loot_str_hits = Vec::new();
    for cr in chunk_results {
        player_box_cands.extend(cr.player_boxes);
        abilities_addrs.extend(cr.abilities_addrs);
        all_spawner_sigs.extend(cr.spawner_sigs);
        all_spawner_mob_hits.extend(cr.spawner_mob_hits);
        raw_boxes.extend(cr.raw_blockboxes);
        raw_bps.extend(cr.raw_blockpos);
        arr27_cands.extend(cr.arr27_cands);
        loot_str_hits.extend(cr.loot_str_hits);
    }

    // Re-validate cached narrowKlass IDs on every scan so stale klasses across world reloads recover in Pass 1
    let mut cold_bp = cold_bp;
    let mut cached_bp_klass = cached_bp_klass;
    if cached_bp_klass.is_some() && raw_bps.is_empty() {
        cache.blockpos_klass = None;
        cached_bp_klass = None;
        cold_bp = true;
    }
    let mut cold_bb = cold_bb;
    if known_bb_klass.is_some() && raw_boxes.is_empty() {
        cache.blockbox_klass = None;
        known_bb_klass = None;
        cold_bb = true;
    }
    if cached_box_klass.is_some() && need_player_scan && player_box_cands.is_empty() {
        cache.box_klass = None;
    }
    if cold_bp && raw_bps.is_empty() && cache.blockpos_klass.is_none() {
        // Recover raw BlockPos candidates immediately in this same scan pass
        let recovered: Vec<RawBlockPos> = chunks
            .par_iter()
            .enumerate()
            .flat_map(|(c_idx, (c_addr, buf))| {
                scan_chunk_single_pass(c_idx, *c_addr, buf, false, None, None, None, false)
                    .raw_blockpos
            })
            .collect();
        raw_bps = recovered;
    }

    // Derive MobSpawnerLogic header anchors early (for O(1) OOP calibration & chest exclusion)
    all_spawner_sigs.sort_unstable();
    let mut spawner_logic_addrs: Vec<usize> = Vec::new();
    let mut prev_sig = 0usize;
    for &sig_addr in &all_spawner_sigs {
        if prev_sig != 0 && sig_addr - prev_sig <= 64 {
            continue;
        }
        prev_sig = sig_addr;
        let c_pos = chunk_starts.partition_point(|&s| s <= sig_addr);
        if c_pos > 0 {
            let (c_addr, ref buf) = chunks[c_pos - 1];
            let (sub_base, sub_buf) =
                get_sub_window(c_addr, buf, &cached_read, sig_addr, SPAWNER_SEARCH_RADIUS);
            if sub_buf.len() >= 36 {
                spawner_logic_addrs.push(find_logic_object_header(&sub_buf, sub_base, sig_addr));
            }
        }
    }

    // Step 1: Blaze-proof Live PlayerEntity + Twin-Box + PlayerAbilities disambiguation & O(1) OOP calibration
    if player_pos.is_none() && !player_box_cands.is_empty() {
        if let Some((p, box_klass, ab_cfg, ent_addrs)) = score_and_select_player(
            chunks,
            &player_box_cands,
            &abilities_addrs,
            spans,
            &region_idx,
            &cached_read,
        ) {
            cache.box_klass = Some(box_klass);
            player_entity_addrs = ent_addrs;
            if let Some(cfg) = ab_cfg {
                cache.oop_cfg = Some(cfg);
            }
            if let Some(addr_box) = p.box_obj_addr {
                if cache.oop_cfg.is_none() {
                    if let Some(cal_cfg) = calibrate_oop_config_from_live_objects(
                        Some(addr_box),
                        &spawner_logic_addrs,
                        spans,
                        &region_idx,
                        &cached_read,
                    ) {
                        cache.oop_cfg = Some(cal_cfg);
                    }
                }
                if cache.heap_reservation.is_none() {
                    cache.heap_reservation =
                        filter_heap_spans_around_addr(spans, addr_box).map(|(_, res)| res);
                }
            }
            player_pos = Some(p);
        }
    }

    if cache.oop_cfg.is_none() && !spawner_logic_addrs.is_empty() {
        if let Some(cal_cfg) = calibrate_oop_config_from_live_objects(
            player_pos.as_ref().and_then(|p| p.box_obj_addr),
            &spawner_logic_addrs,
            spans,
            &region_idx,
            &cached_read,
        ) {
            cache.oop_cfg = Some(cal_cfg);
        }
    }

    let oop_cfg = *cache
        .oop_cfg
        .get_or_insert_with(|| default_oop_configs(&region_idx)[0]);

    // Calibrate BlockPos & BlockBox klass IDs in Phase 1; on cold start, re-extract all GC ages in RAM
    let mut bp_klass = cached_bp_klass;
    if bp_klass.is_none() {
        bp_klass = calibrate_blockpos_klass_from_raw(&raw_bps, player_pos.as_ref());
        cache.blockpos_klass = bp_klass;
    }

    let verified_bps: Vec<VerifiedBlockPos> = if let Some(bpk) = bp_klass {
        if cold_bp {
            extract_all_blockpos_by_klass(chunks, bpk)
        } else {
            raw_bps
                .into_iter()
                .filter(|bp| bp.klass_ptr == bpk)
                .map(|bp| VerifiedBlockPos {
                    x: bp.x,
                    y: bp.y,
                    z: bp.z,
                    pos_obj_addr: bp.pos_obj_addr,
                    chunk_idx: bp.chunk_idx,
                    hdr_off: bp.hdr_off,
                })
                .collect()
        }
    } else {
        Vec::new()
    };

    if known_bb_klass.is_none() && !raw_boxes.is_empty() {
        let mut counts: HashMap<u32, usize> = HashMap::new();
        for b in &raw_boxes {
            *counts.entry(b.klass_ptr).or_insert(0) += 1;
        }
        known_bb_klass = counts.into_iter().max_by_key(|&(_, c)| c).map(|(k, _)| k);
        cache.blockbox_klass = known_bb_klass;
    }

    let mut dominant_boxes: Vec<RawBlockBox> = if let Some(bbk) = known_bb_klass {
        if cold_bb {
            extract_all_blockboxes_by_klass(chunks, bbk)
        } else {
            let mut boxes: Vec<RawBlockBox> =
                raw_boxes.into_iter().filter(|b| b.klass_ptr == bbk).collect();
            boxes.sort_by_key(|b| b.bb_addr);
            boxes
        }
    } else {
        Vec::new()
    };
    if !dominant_boxes.is_empty() {
        populate_blockbox_metadata(&mut dominant_boxes, chunks, &chunk_starts, &cached_read);
    }

    // === PHASE 2: Entity, Spawner, Chest/Loot & Dimension-Aware Structure Extraction ===
    let mut bp_by_bucket: HashMap<usize, Vec<VerifiedBlockPos>> = HashMap::new();
    let mut bp_by_oop: HashMap<u32, VerifiedBlockPos> =
        HashMap::with_capacity(verified_bps.len());
    let mut bp_by_addr: HashMap<usize, VerifiedBlockPos> =
        HashMap::with_capacity(verified_bps.len());
    for &bp in &verified_bps {
        bp_by_bucket
            .entry(bp.pos_obj_addr / SPAWNER_BUCKET_SIZE)
            .or_default()
            .push(bp);
        bp_by_addr.insert(bp.pos_obj_addr, bp);
        if let Some(oop_pos) = oop_cfg.addr_to_oop(bp.pos_obj_addr) {
            bp_by_oop.insert(oop_pos, bp);
        }
    }

    // Step 3A: Mob Spawners (Dual-Path: Path A MobSpawnerBlockEntity/Logic + Path B TLAB Mob ID Anchor)
    let (mut spawner_results, spawner_coords) = bind_and_resolve_spawners(
        &all_spawner_sigs,
        &all_spawner_mob_hits,
        chunks,
        &cached_read,
        &bp_by_bucket,
        &bp_by_oop,
        &bp_by_addr,
        oop_cfg,
        &region_idx,
        player_pos.as_ref(),
    );

    // Step 3C: Strict OOP-Owned Chest/Barrel + Optional Loot/Item Resolution (short-circuited via options)
    let mut chest_results = if options.scan_chests && !verified_bps.is_empty() {
        classify_chests_from_verified_blockpos(
            &verified_bps,
            &bp_by_oop,
            &bp_by_addr,
            &arr27_cands,
            &loot_str_hits,
            chunks,
            &spawner_coords,
            &spawner_logic_addrs,
            &mut cache.item_registry,
            &cached_read,
            oop_cfg,
            &region_idx,
            player_pos.as_ref(),
            options.show_chest_loot,
        )
    } else {
        Vec::new()
    };

    let dimension = detect_active_dimension(
        &player_entity_addrs,
        &dominant_boxes,
        &chest_results,
        &cached_read,
        oop_cfg,
        &region_idx,
    );

    // Step 3B: Structures (dimension-validated + loot-chest correlation + Mineshaft fix)
    let mut structure_results = coalesce_structures(
        &dominant_boxes,
        &chest_results,
        dimension,
        &cached_read,
        oop_cfg,
        &region_idx,
        player_pos.as_ref(),
    );

    // Direct WorldChunk Pointer Walk (< 15ms): ServerWorld -> chunkHolders -> WorldChunk/ProtoChunk -> structureStarts & blockEntities
    let (wc_spawners, wc_structures, wc_chests) = walk_server_world_chunks_direct(
        &player_entity_addrs,
        dimension,
        bp_klass,
        known_bb_klass,
        &cached_read,
        oop_cfg,
        &region_idx,
        player_pos.as_ref(),
        options,
    );
    for sp in wc_spawners {
        if !spawner_results.iter().any(|e| {
            e.mob_type == sp.mob_type
                && (e.x - sp.x).abs() <= 4
                && (e.y - sp.y).abs() <= 4
                && (e.z - sp.z).abs() <= 4
        }) {
            spawner_results.push(sp);
        }
    }
    for st in wc_structures {
        if !structure_results.iter().any(|e| {
            e.structure_type == st.structure_type
                && (e.center_x - st.center_x).abs() <= 24
                && (e.center_z - st.center_z).abs() <= 24
        }) {
            structure_results.push(st);
        }
    }
    if options.scan_chests {
        for ch in wc_chests {
            if !chest_results.iter().any(|e| {
                (e.x.round() as i32 - ch.x.round() as i32).abs() <= 1
                    && e.y == ch.y
                    && (e.z.round() as i32 - ch.z.round() as i32).abs() <= 1
            }) {
                chest_results.push(ch);
            }
        }
    }

    let barter_quota = collect_barter_quota(
        chunks,
        &cached_read,
        &player_entity_addrs,
        player_pos.as_ref(),
        cache.box_klass,
        oop_cfg,
        &region_idx,
        &mut cache.item_registry,
    );

    if player_pos.is_none()
        && spawner_results.is_empty()
        && structure_results.is_empty()
        && chest_results.is_empty()
    {
        cache.invalidate_heuristics();
    }

    ScanSnapshot {
        pid,
        instance_name: None,
        dimension,
        player: player_pos,
        render_distance,
        max_render_blocks,
        spawners: spawner_results,
        structures: structure_results,
        chests: chest_results,
        barter_quota,
        elapsed_sec: t0.elapsed().as_secs_f64(),
        timestamp_str: current_hms_timestamp(),
        trimmed_mb: trimmed_bytes as f64 / (1024.0 * 1024.0),
    }
}

pub fn filter_snapshot<'a>(
    snapshot: &'a ScanSnapshot,
    render_only: bool,
    chest_filter: ChestFilter,
) -> (
    Vec<&'a SpawnerResult>,
    Vec<&'a StructureResult>,
    Vec<&'a ChestResult>,
) {
    let limit = snapshot.max_render_blocks as f64;
    let spawners = snapshot
        .spawners
        .iter()
        .filter(|s| !render_only || s.horiz_dist.map_or(true, |d| d <= limit))
        .collect();
    let structures = snapshot
        .structures
        .iter()
        .filter(|st| !render_only || st.horiz_dist.map_or(true, |d| d <= limit))
        .collect();
    let chests = snapshot
        .chests
        .iter()
        .filter(|c| match chest_filter {
            ChestFilter::TargetItems => c.has_target_item || c.is_loot,
            ChestFilter::All => true,
            ChestFilter::NonEmpty => c.is_non_empty,
        })
        .filter(|c| !render_only || c.horiz_dist.map_or(true, |d| d <= limit))
        .collect();
    (spawners, structures, chests)
}
