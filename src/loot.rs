//! Exact `java.util.Random` PRNG and Minecraft 1.16.1 deterministic chest loot tables.

use std::collections::HashMap;

const MULTIPLIER: u64 = 0x5DEEC_E66D;
const ADDEND: u64 = 0xB;
const MASK: u64 = (1u64 << 48) - 1;

/// Bit-exact port of `java.util.Random`.
#[derive(Debug, Clone)]
pub struct JavaRandom {
    state: u64,
}

impl JavaRandom {
    pub fn new(seed: i64) -> Self {
        Self {
            state: ((seed as u64) ^ MULTIPLIER) & MASK,
        }
    }

    #[inline]
    pub fn next(&mut self, bits: u32) -> i32 {
        self.state = (self.state.wrapping_mul(MULTIPLIER).wrapping_add(ADDEND)) & MASK;
        (self.state >> (48 - bits)) as i32
    }

    #[inline]
    pub fn next_int(&mut self, bound: i32) -> i32 {
        debug_assert!(bound > 0);
        if (bound & -bound) == bound {
            return (((bound as i64).wrapping_mul(self.next(31) as i64)) >> 31) as i32;
        }
        loop {
            let bits = self.next(31);
            let val = bits % bound;
            if bits - val + (bound - 1) >= 0 {
                return val;
            }
        }
    }

    #[allow(dead_code)]
    #[inline]
    pub fn next_float(&mut self) -> f32 {
        (self.next(24) as f32) / ((1u32 << 24) as f32)
    }

    #[inline]
    pub fn next_int_range(&mut self, min: i32, max: i32) -> i32 {
        if min >= max {
            min
        } else {
            self.next_int(max - min + 1) + min
        }
    }
}

#[derive(Clone, Copy)]
enum RollSpec {
    Constant(i32),
    Uniform(i32, i32),
}

#[derive(Clone, Copy)]
enum CountSpec {
    One,
    Uniform(i32, i32),
}

#[derive(Clone, Copy)]
struct LootEntry {
    item: &'static str, // "" represents loot-table empty entry
    weight: i32,
    count: CountSpec,
    has_random_func: bool,
}

impl LootEntry {
    const fn item(item: &'static str, weight: i32, min: i32, max: i32) -> Self {
        Self {
            item,
            weight,
            count: if min == max && min == 1 {
                CountSpec::One
            } else {
                CountSpec::Uniform(min, max)
            },
            has_random_func: min != max || min != 1,
        }
    }

    const fn one(item: &'static str, weight: i32) -> Self {
        Self {
            item,
            weight,
            count: CountSpec::One,
            has_random_func: false,
        }
    }

    const fn damaged_or_enchanted(item: &'static str, weight: i32) -> Self {
        Self {
            item,
            weight,
            count: CountSpec::One,
            has_random_func: true,
        }
    }

    const fn empty(weight: i32) -> Self {
        Self {
            item: "",
            weight,
            count: CountSpec::One,
            has_random_func: false,
        }
    }
}

#[derive(Clone, Copy)]
struct LootPool {
    rolls: RollSpec,
    bonus_rolls: bool,
    entries: &'static [LootEntry],
}

fn eval_rolls(spec: RollSpec, rng: &mut JavaRandom) -> i32 {
    match spec {
        RollSpec::Constant(n) => n,
        RollSpec::Uniform(min, max) => rng.next_int_range(min, max),
    }
}

fn eval_count(entry: &LootEntry, rng: &mut JavaRandom) -> i32 {
    match entry.count {
        CountSpec::One => {
            if entry.has_random_func {
                let _ = rng.next_int(16);
            }
            1
        }
        CountSpec::Uniform(min, max) => rng.next_int_range(min, max),
    }
}

// Minecraft 1.16.1 Chest Loot Tables

static RUINED_PORTAL_POOLS: &[LootPool] = &[LootPool {
    rolls: RollSpec::Uniform(4, 8),
    bonus_rolls: false,
    entries: &[
        LootEntry::item("obsidian", 40, 1, 2),
        LootEntry::item("flint", 40, 1, 4),
        LootEntry::item("iron_nugget", 40, 9, 18),
        LootEntry::one("flint_and_steel", 40),
        LootEntry::one("fire_charge", 40),
        LootEntry::one("golden_apple", 15),
        LootEntry::item("gold_nugget", 15, 4, 24),
        LootEntry::damaged_or_enchanted("golden_sword", 15),
        LootEntry::damaged_or_enchanted("golden_axe", 15),
        LootEntry::damaged_or_enchanted("golden_hoe", 15),
        LootEntry::damaged_or_enchanted("golden_shovel", 15),
        LootEntry::damaged_or_enchanted("golden_pickaxe", 15),
        LootEntry::damaged_or_enchanted("golden_boots", 15),
        LootEntry::damaged_or_enchanted("golden_chestplate", 15),
        LootEntry::damaged_or_enchanted("golden_helmet", 15),
        LootEntry::damaged_or_enchanted("golden_leggings", 15),
        LootEntry::item("glistering_melon_slice", 5, 4, 12),
        LootEntry::one("golden_horse_armor", 5),
        LootEntry::one("light_weighted_pressure_plate", 5),
        LootEntry::item("golden_carrot", 5, 4, 12),
        LootEntry::one("clock", 5),
        LootEntry::item("gold_ingot", 5, 2, 8),
        LootEntry::one("bell", 1),
        LootEntry::one("enchanted_golden_apple", 1),
        LootEntry::item("gold_block", 1, 1, 2),
    ],
}];

static BURIED_TREASURE_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Constant(1),
        bonus_rolls: false,
        entries: &[LootEntry::one("heart_of_the_sea", 1)],
    },
    LootPool {
        rolls: RollSpec::Uniform(5, 8),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("iron_ingot", 20, 1, 4),
            LootEntry::item("gold_ingot", 10, 1, 4),
            LootEntry::item("tnt", 5, 1, 2),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(1, 3),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("emerald", 5, 4, 8),
            LootEntry::item("diamond", 5, 1, 2),
            LootEntry::item("prismarine_crystals", 5, 1, 5),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(0, 1),
        bonus_rolls: false,
        entries: &[
            LootEntry::one("leather_chestplate", 1),
            LootEntry::one("iron_sword", 1),
        ],
    },
    LootPool {
        rolls: RollSpec::Constant(2),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("cooked_cod", 1, 2, 4),
            LootEntry::item("cooked_salmon", 1, 2, 4),
        ],
    },
];

static SHIPWRECK_TREASURE_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Uniform(3, 6),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("iron_ingot", 90, 1, 5),
            LootEntry::item("gold_ingot", 10, 1, 5),
            LootEntry::item("emerald", 40, 1, 5),
            LootEntry::item("diamond", 5, 1, 1),
            LootEntry::one("experience_bottle", 5),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(2, 5),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("iron_nugget", 50, 1, 10),
            LootEntry::item("gold_nugget", 10, 1, 10),
            LootEntry::item("lapis_lazuli", 20, 1, 10),
        ],
    },
];

static SHIPWRECK_SUPPLY_POOLS: &[LootPool] = &[LootPool {
    rolls: RollSpec::Uniform(3, 10),
    bonus_rolls: false,
    entries: &[
        LootEntry::item("paper", 8, 1, 12),
        LootEntry::item("potato", 7, 2, 6),
        LootEntry::item("moss_block", 7, 1, 4),
        LootEntry::item("carrot", 7, 4, 8),
        LootEntry::item("wheat", 7, 8, 21),
        LootEntry::item("suspicious_stew", 10, 1, 1),
        LootEntry::item("coal", 6, 2, 8),
        LootEntry::item("rotten_flesh", 5, 5, 24),
        LootEntry::item("pumpkin", 2, 1, 3),
        LootEntry::item("bamboo", 2, 1, 3),
        LootEntry::item("gunpowder", 3, 1, 5),
        LootEntry::item("tnt", 1, 1, 2),
        LootEntry::damaged_or_enchanted("leather_helmet", 3),
        LootEntry::damaged_or_enchanted("leather_chestplate", 3),
        LootEntry::damaged_or_enchanted("leather_leggings", 3),
        LootEntry::damaged_or_enchanted("leather_boots", 3),
    ],
}];

static SHIPWRECK_MAP_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Constant(1),
        bonus_rolls: false,
        entries: &[LootEntry::one("filled_map", 1)],
    },
    LootPool {
        rolls: RollSpec::Constant(3),
        bonus_rolls: false,
        entries: &[
            LootEntry::one("compass", 1),
            LootEntry::one("map", 1),
            LootEntry::one("clock", 1),
            LootEntry::item("paper", 20, 1, 10),
            LootEntry::item("feather", 10, 1, 5),
            LootEntry::item("book", 5, 1, 5),
        ],
    },
];

static DESERT_PYRAMID_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Uniform(2, 4),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("diamond", 5, 1, 3),
            LootEntry::item("iron_ingot", 15, 1, 5),
            LootEntry::item("gold_ingot", 15, 2, 7),
            LootEntry::item("emerald", 15, 1, 3),
            LootEntry::item("bone", 25, 4, 6),
            LootEntry::item("spider_eye", 25, 1, 3),
            LootEntry::item("rotten_flesh", 25, 3, 7),
            LootEntry::one("saddle", 20),
            LootEntry::one("iron_horse_armor", 15),
            LootEntry::one("golden_horse_armor", 10),
            LootEntry::one("diamond_horse_armor", 5),
            LootEntry::damaged_or_enchanted("enchanted_book", 20),
            LootEntry::one("golden_apple", 20),
            LootEntry::one("enchanted_golden_apple", 2),
            LootEntry::empty(15),
        ],
    },
    LootPool {
        rolls: RollSpec::Constant(4),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("bone", 10, 1, 8),
            LootEntry::item("gunpowder", 10, 1, 8),
            LootEntry::item("rotten_flesh", 10, 1, 8),
            LootEntry::item("string", 10, 1, 8),
            LootEntry::item("sand", 10, 1, 8),
        ],
    },
];

static NETHER_BRIDGE_POOLS: &[LootPool] = &[LootPool {
    rolls: RollSpec::Uniform(2, 4),
    bonus_rolls: false,
    entries: &[
        LootEntry::item("diamond", 5, 1, 3),
        LootEntry::item("iron_ingot", 5, 1, 5),
        LootEntry::item("gold_ingot", 15, 1, 3),
        LootEntry::one("golden_sword", 5),
        LootEntry::one("golden_chestplate", 5),
        LootEntry::one("flint_and_steel", 5),
        LootEntry::item("nether_wart", 5, 3, 7),
        LootEntry::one("saddle", 10),
        LootEntry::one("golden_horse_armor", 8),
        LootEntry::one("iron_horse_armor", 5),
        LootEntry::one("diamond_horse_armor", 3),
        LootEntry::item("obsidian", 2, 2, 4),
    ],
}];

static BASTION_TREASURE_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Constant(3),
        bonus_rolls: false,
        entries: &[
            LootEntry::one("netherite_ingot", 15),
            LootEntry::one("ancient_debris", 10),
            LootEntry::item("netherite_scrap", 8, 1, 1),
            LootEntry::item("ancient_debris", 4, 2, 2),
            LootEntry::damaged_or_enchanted("diamond_sword", 6),
            LootEntry::damaged_or_enchanted("diamond_chestplate", 6),
            LootEntry::damaged_or_enchanted("diamond_helmet", 6),
            LootEntry::damaged_or_enchanted("diamond_leggings", 6),
            LootEntry::damaged_or_enchanted("diamond_boots", 6),
            LootEntry::one("diamond_sword", 6),
            LootEntry::one("diamond_chestplate", 5),
            LootEntry::one("diamond_helmet", 5),
            LootEntry::one("diamond_boots", 5),
            LootEntry::one("diamond_leggings", 5),
            LootEntry::item("diamond", 5, 2, 6),
            LootEntry::one("enchanted_golden_apple", 2),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(3, 4),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("spectral_arrow", 1, 12, 25),
            LootEntry::item("gold_block", 1, 2, 5),
            LootEntry::item("iron_block", 1, 2, 5),
            LootEntry::item("gold_ingot", 1, 3, 9),
            LootEntry::item("iron_ingot", 1, 3, 9),
            LootEntry::item("crying_obsidian", 1, 3, 5),
            LootEntry::item("quartz", 1, 8, 23),
            LootEntry::item("gilded_blackstone", 1, 5, 15),
            LootEntry::item("magma_cream", 1, 3, 8),
        ],
    },
];

static BASTION_BRIDGE_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Constant(1),
        bonus_rolls: false,
        entries: &[LootEntry::one("lodestone", 1)],
    },
    LootPool {
        rolls: RollSpec::Uniform(1, 2),
        bonus_rolls: false,
        entries: &[
            LootEntry::damaged_or_enchanted("crossbow", 1),
            LootEntry::one("spectral_arrow", 1),
            LootEntry::item("gilded_blackstone", 1, 8, 12),
            LootEntry::item("crying_obsidian", 1, 3, 8),
            LootEntry::item("gold_block", 1, 1, 2),
            LootEntry::item("gold_ingot", 1, 4, 9),
            LootEntry::item("iron_ingot", 1, 4, 9),
            LootEntry::one("golden_sword", 1),
            LootEntry::damaged_or_enchanted("golden_chestplate", 1),
            LootEntry::damaged_or_enchanted("golden_helmet", 1),
            LootEntry::damaged_or_enchanted("golden_leggings", 1),
            LootEntry::damaged_or_enchanted("golden_boots", 1),
            LootEntry::damaged_or_enchanted("golden_axe", 1),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(2, 4),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("string", 1, 1, 6),
            LootEntry::item("leather", 1, 1, 3),
            LootEntry::item("arrow", 1, 5, 17),
            LootEntry::item("iron_nugget", 1, 2, 6),
            LootEntry::item("gold_nugget", 1, 2, 6),
        ],
    },
];

static BASTION_HOGLIN_STABLE_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Constant(1),
        bonus_rolls: false,
        entries: &[
            LootEntry::damaged_or_enchanted("diamond_shovel", 15),
            LootEntry::damaged_or_enchanted("diamond_pickaxe", 12),
            LootEntry::item("netherite_scrap", 8, 1, 1),
            LootEntry::item("ancient_debris", 12, 1, 1),
            LootEntry::item("ancient_debris", 4, 2, 2),
            LootEntry::one("saddle", 12),
            LootEntry::item("gold_block", 16, 2, 4),
            LootEntry::damaged_or_enchanted("golden_hoe", 10),
            LootEntry::empty(11),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(3, 4),
        bonus_rolls: false,
        entries: &[
            LootEntry::damaged_or_enchanted("golden_axe", 1),
            LootEntry::item("crying_obsidian", 1, 1, 5),
            LootEntry::item("glowstone", 1, 3, 6),
            LootEntry::item("gilded_blackstone", 1, 2, 5),
            LootEntry::item("soul_sand", 1, 2, 7),
            LootEntry::item("crimson_nylium", 1, 2, 7),
            LootEntry::item("gold_nugget", 1, 2, 8),
            LootEntry::item("leather", 1, 1, 3),
            LootEntry::item("arrow", 1, 5, 17),
            LootEntry::item("string", 1, 3, 8),
            LootEntry::item("porkchop", 1, 2, 5),
            LootEntry::item("cooked_porkchop", 1, 2, 5),
            LootEntry::item("crimson_fungus", 1, 2, 7),
            LootEntry::item("crimson_roots", 1, 2, 7),
        ],
    },
];

static BASTION_OTHER_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Constant(1),
        bonus_rolls: false,
        entries: &[
            LootEntry::damaged_or_enchanted("diamond_pickaxe", 6),
            LootEntry::one("diamond_shovel", 6),
            LootEntry::damaged_or_enchanted("crossbow", 6),
            LootEntry::one("ancient_debris", 12),
            LootEntry::one("netherite_scrap", 4),
            LootEntry::item("spectral_arrow", 10, 10, 22),
            LootEntry::one("pigstep", 5),
            LootEntry::item("golden_carrot", 12, 6, 17),
            LootEntry::one("golden_apple", 9),
            LootEntry::damaged_or_enchanted("book", 10),
            LootEntry::empty(20),
        ],
    },
    LootPool {
        rolls: RollSpec::Constant(2),
        bonus_rolls: false,
        entries: &[
            LootEntry::damaged_or_enchanted("golden_boots", 2),
            LootEntry::one("golden_axe", 1),
            LootEntry::one("gold_block", 1),
            LootEntry::one("crossbow", 1),
            LootEntry::item("gold_ingot", 2, 1, 6),
            LootEntry::item("iron_ingot", 2, 1, 6),
            LootEntry::damaged_or_enchanted("golden_sword", 1),
            LootEntry::one("golden_chestplate", 1),
            LootEntry::one("golden_helmet", 1),
            LootEntry::one("golden_leggings", 1),
            LootEntry::one("golden_boots", 1),
            LootEntry::item("crying_obsidian", 2, 1, 5),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(3, 5),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("gilded_blackstone", 2, 1, 5),
            LootEntry::item("chain", 1, 2, 10),
            LootEntry::item("obsidian", 2, 4, 6),
            LootEntry::item("arrow", 2, 5, 17),
            LootEntry::item("cooked_porkchop", 1, 1, 1),
            LootEntry::item("iron_nugget", 1, 2, 8),
            LootEntry::item("string", 1, 4, 6),
        ],
    },
];

static VILLAGE_WEAPONSMITH_POOLS: &[LootPool] = &[LootPool {
    rolls: RollSpec::Uniform(3, 8),
    bonus_rolls: false,
    entries: &[
        LootEntry::item("diamond", 3, 1, 3),
        LootEntry::item("iron_ingot", 10, 1, 5),
        LootEntry::item("gold_ingot", 5, 1, 3),
        LootEntry::item("bread", 15, 1, 3),
        LootEntry::item("apple", 15, 1, 3),
        LootEntry::one("iron_pickaxe", 5),
        LootEntry::one("iron_sword", 5),
        LootEntry::one("iron_chestplate", 5),
        LootEntry::one("iron_helmet", 5),
        LootEntry::one("iron_leggings", 5),
        LootEntry::one("iron_boots", 5),
        LootEntry::item("obsidian", 5, 3, 7),
        LootEntry::item("oak_sapling", 5, 3, 7),
        LootEntry::one("saddle", 3),
        LootEntry::one("iron_horse_armor", 1),
        LootEntry::one("golden_horse_armor", 1),
        LootEntry::one("diamond_horse_armor", 1),
    ],
}];

static VILLAGE_ARMORER_POOLS: &[LootPool] = &[LootPool {
    rolls: RollSpec::Uniform(1, 5),
    bonus_rolls: false,
    entries: &[
        LootEntry::item("iron_ingot", 2, 1, 3),
        LootEntry::item("bread", 4, 1, 4),
        LootEntry::one("iron_helmet", 1),
        LootEntry::one("emerald", 1),
    ],
}];

static VILLAGE_TOOLSMITH_POOLS: &[LootPool] = &[LootPool {
    rolls: RollSpec::Uniform(3, 8),
    bonus_rolls: false,
    entries: &[
        LootEntry::item("diamond", 1, 1, 3),
        LootEntry::item("iron_ingot", 5, 1, 5),
        LootEntry::item("gold_ingot", 1, 1, 3),
        LootEntry::item("bread", 10, 1, 3),
        LootEntry::one("iron_pickaxe", 5),
        LootEntry::one("iron_shovel", 5),
    ],
}];

static SIMPLE_DUNGEON_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Uniform(1, 3),
        bonus_rolls: false,
        entries: &[
            LootEntry::one("saddle", 20),
            LootEntry::one("golden_apple", 15),
            LootEntry::one("enchanted_golden_apple", 2),
            LootEntry::one("music_disc_13", 15),
            LootEntry::one("music_disc_cat", 15),
            LootEntry::one("name_tag", 20),
            LootEntry::one("golden_horse_armor", 10),
            LootEntry::one("iron_horse_armor", 15),
            LootEntry::one("diamond_horse_armor", 5),
            LootEntry::damaged_or_enchanted("book", 10),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(1, 4),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("iron_ingot", 10, 1, 4),
            LootEntry::item("gold_ingot", 5, 1, 4),
            LootEntry::item("bread", 20, 1, 1),
            LootEntry::item("wheat", 20, 1, 4),
            LootEntry::one("bucket", 10),
            LootEntry::item("redstone", 15, 1, 4),
            LootEntry::item("coal", 15, 1, 4),
            LootEntry::item("melon_seeds", 10, 2, 4),
            LootEntry::item("pumpkin_seeds", 10, 2, 4),
            LootEntry::item("beetroot_seeds", 10, 2, 4),
        ],
    },
    LootPool {
        rolls: RollSpec::Constant(3),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("bone", 10, 1, 8),
            LootEntry::item("gunpowder", 10, 1, 8),
            LootEntry::item("rotten_flesh", 10, 1, 8),
            LootEntry::item("string", 10, 1, 8),
        ],
    },
];

static ABANDONED_MINESHAFT_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Constant(1),
        bonus_rolls: false,
        entries: &[
            LootEntry::one("golden_apple", 20),
            LootEntry::one("enchanted_golden_apple", 1),
            LootEntry::one("name_tag", 30),
            LootEntry::damaged_or_enchanted("book", 10),
            LootEntry::one("iron_pickaxe", 5),
            LootEntry::empty(5),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(2, 4),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("iron_ingot", 10, 1, 5),
            LootEntry::item("gold_ingot", 5, 1, 3),
            LootEntry::item("redstone", 5, 4, 9),
            LootEntry::item("lapis_lazuli", 5, 4, 9),
            LootEntry::item("diamond", 3, 1, 2),
            LootEntry::item("coal", 10, 3, 8),
            LootEntry::item("bread", 15, 1, 3),
            LootEntry::item("melon_seeds", 10, 2, 4),
            LootEntry::item("pumpkin_seeds", 10, 2, 4),
            LootEntry::item("beetroot_seeds", 10, 2, 4),
        ],
    },
    LootPool {
        rolls: RollSpec::Constant(3),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("rail", 20, 4, 8),
            LootEntry::item("powered_rail", 5, 1, 4),
            LootEntry::item("detector_rail", 5, 1, 4),
            LootEntry::item("activator_rail", 5, 1, 4),
            LootEntry::item("torch", 15, 1, 16),
        ],
    },
];

static IGLOO_CHEST_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Uniform(2, 8),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("apple", 15, 1, 3),
            LootEntry::item("coal", 15, 1, 4),
            LootEntry::item("gold_nugget", 10, 1, 3),
            LootEntry::one("stone_axe", 2),
            LootEntry::one("rotten_flesh", 10),
            LootEntry::one("emerald", 1),
            LootEntry::item("wheat", 10, 2, 3),
        ],
    },
    LootPool {
        rolls: RollSpec::Constant(1),
        bonus_rolls: false,
        entries: &[LootEntry::one("golden_apple", 1)],
    },
];

static PILLAGER_OUTPOST_POOLS: &[LootPool] = &[
    LootPool {
        rolls: RollSpec::Uniform(0, 1),
        bonus_rolls: false,
        entries: &[LootEntry::one("crossbow", 1)],
    },
    LootPool {
        rolls: RollSpec::Uniform(2, 3),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("wheat", 7, 3, 5),
            LootEntry::item("potato", 5, 2, 5),
            LootEntry::item("carrot", 5, 3, 5),
        ],
    },
    LootPool {
        rolls: RollSpec::Uniform(1, 3),
        bonus_rolls: false,
        entries: &[LootEntry::item("dark_oak_log", 1, 2, 3)],
    },
    LootPool {
        rolls: RollSpec::Uniform(2, 3),
        bonus_rolls: false,
        entries: &[
            LootEntry::item("experience_bottle", 7, 1, 1),
            LootEntry::item("string", 4, 1, 6),
            LootEntry::item("arrow", 4, 2, 7),
            LootEntry::item("iron_ingot", 3, 1, 3),
            LootEntry::one("tripwire_hook", 3),
            LootEntry::one("bottle", 3),
            LootEntry::damaged_or_enchanted("book", 1),
        ],
    },
];

static STRONGHOLD_CORRIDOR_POOLS: &[LootPool] = &[LootPool {
    rolls: RollSpec::Uniform(2, 3),
    bonus_rolls: false,
    entries: &[
        LootEntry::one("ender_pearl", 10),
        LootEntry::item("diamond", 3, 1, 3),
        LootEntry::item("iron_ingot", 10, 1, 5),
        LootEntry::item("gold_ingot", 5, 1, 3),
        LootEntry::item("redstone", 5, 4, 9),
        LootEntry::item("bread", 15, 1, 3),
        LootEntry::item("apple", 15, 1, 3),
        LootEntry::one("iron_pickaxe", 5),
        LootEntry::one("iron_sword", 5),
        LootEntry::one("iron_chestplate", 5),
        LootEntry::one("iron_helmet", 5),
        LootEntry::one("iron_leggings", 5),
        LootEntry::one("iron_boots", 5),
        LootEntry::one("golden_apple", 1),
        LootEntry::one("saddle", 1),
        LootEntry::one("iron_horse_armor", 1),
        LootEntry::one("golden_horse_armor", 1),
        LootEntry::one("diamond_horse_armor", 1),
        LootEntry::damaged_or_enchanted("book", 1),
    ],
}];

static STRONGHOLD_CROSSING_POOLS: &[LootPool] = &[LootPool {
    rolls: RollSpec::Uniform(1, 4),
    bonus_rolls: false,
    entries: &[
        LootEntry::item("iron_ingot", 10, 1, 5),
        LootEntry::item("gold_ingot", 5, 1, 3),
        LootEntry::item("redstone", 5, 4, 9),
        LootEntry::item("coal", 10, 3, 8),
        LootEntry::item("bread", 15, 1, 3),
        LootEntry::item("apple", 15, 1, 3),
        LootEntry::one("iron_pickaxe", 1),
        LootEntry::damaged_or_enchanted("book", 1),
        LootEntry::item("ink_sac", 15, 1, 3),
    ],
}];

fn pools_for_table(loot_path: &str) -> Option<&'static [LootPool]> {
    let norm = loot_path.strip_prefix("minecraft:").unwrap_or(loot_path);
    Some(match norm {
        "chests/ruined_portal" => RUINED_PORTAL_POOLS,
        "chests/buried_treasure" => BURIED_TREASURE_POOLS,
        "chests/shipwreck_treasure" => SHIPWRECK_TREASURE_POOLS,
        "chests/shipwreck_supply" => SHIPWRECK_SUPPLY_POOLS,
        "chests/shipwreck_map" => SHIPWRECK_MAP_POOLS,
        "chests/desert_pyramid" => DESERT_PYRAMID_POOLS,
        "chests/nether_bridge" => NETHER_BRIDGE_POOLS,
        "chests/bastion_treasure" => BASTION_TREASURE_POOLS,
        "chests/bastion_bridge" => BASTION_BRIDGE_POOLS,
        "chests/bastion_hoglin_stable" => BASTION_HOGLIN_STABLE_POOLS,
        "chests/bastion_other" => BASTION_OTHER_POOLS,
        "chests/village/village_weaponsmith" => VILLAGE_WEAPONSMITH_POOLS,
        "chests/village/village_armorer" => VILLAGE_ARMORER_POOLS,
        "chests/village/village_toolsmith" => VILLAGE_TOOLSMITH_POOLS,
        "chests/simple_dungeon" => SIMPLE_DUNGEON_POOLS,
        "chests/abandoned_mineshaft" => ABANDONED_MINESHAFT_POOLS,
        "chests/igloo_chest" => IGLOO_CHEST_POOLS,
        "chests/pillager_outpost" => PILLAGER_OUTPOST_POOLS,
        "chests/stronghold_corridor" => STRONGHOLD_CORRIDOR_POOLS,
        "chests/stronghold_crossing" => STRONGHOLD_CROSSING_POOLS,
        _ => return None,
    })
}

/// Deterministically execute a Minecraft 1.16.1 chest loot table using `java.util.Random(seed)`.
pub fn generate_loot_items(loot_path: &str, seed: i64) -> Option<HashMap<String, i32>> {
    let pools = pools_for_table(loot_path)?;
    let mut rng = JavaRandom::new(seed);
    let mut items: HashMap<String, i32> = HashMap::new();

    for pool in pools {
        let total_weight: i32 = pool.entries.iter().map(|e| e.weight).sum();
        if total_weight <= 0 {
            continue;
        }
        let mut rolls = eval_rolls(pool.rolls, &mut rng);
        if pool.bonus_rolls {
            // In 1.16.1 singleplayer without Luck potion, bonus rolls add 0.
            rolls += 0;
        }
        for _ in 0..rolls.max(0) {
            let mut roll_w = rng.next_int(total_weight);
            for entry in pool.entries {
                roll_w -= entry.weight;
                if roll_w < 0 {
                    if !entry.item.is_empty() {
                        let cnt = eval_count(entry, &mut rng).max(1);
                        *items.entry(entry.item.to_string()).or_insert(0) += cnt;
                    }
                    break;
                }
            }
        }
    }

    Some(items)
}
