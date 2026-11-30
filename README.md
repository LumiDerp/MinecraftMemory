# Minecraft 1.16.1 Live World Radar (`spawner_finder`)

> **Singleplayer learning only** — close completely before launching MCSR Ranked, multiplayer servers, or anticheat-protected games.

A fast, zero-configuration, native-scrolling Rust memory radar for **Minecraft 1.16.1 Singleplayer** built on Win32 `VirtualQueryEx` / `ReadProcessMemory`, a 4-thread `rayon` worker pool (keeping CPU usage moderate alongside Minecraft), strict single-pass `O(N)` chunk extraction + `HashMap` reverse indexing, `memchr` + `regex::bytes`, `comfy-table`, `crossterm`, and `clap`.

## Architecture (3-Step Pipeline)

1. **Step 1 — Two-Stage Cold-Start Calibration, Live `PlayerEntity` Lock & Active Dimension:** Reads all committed private read/write JVM heap regions once per scan, then runs **Phase 1** (calibrating `(heap_base, shift)`, live `PlayerEntity` holding `PlayerAbilities` + `Box`, full-age `BlockPos`/`BlockBox` extraction, and static `Item` + `BlockItem` registries in RAM so Scan 1 is complete without needing a manual second scan) followed by **Phase 2** (extracting spawners, chests, active dimension `Overworld` / `The Nether` / `The End` via `PlayerEntity -> World -> RegistryKey`, and dimension-valid structures).
2. **Step 2 — Fresh Render Distance Boundary (`render_distance * 16`):** Re-reads `<gameDir>\options.txt` fresh on every scan and strictly enforces `horiz_dist <= render_distance * 16` when `Range: RENDER ONLY` is active (`[R]` toggles `ALL CACHED`).
3. **Step 3 — Filtered Spawners, Loot-Corroborated Structures & PID-Cached Multi-Item Chest Engine:**
   - **Blaze & Silverfish Spawners Only:** Matches the 1.16.1 `MobSpawnerLogic` field layout (`[4, 16, 6, 4, 800, spawnDelay, 200]` & reverse), binds cross-region via `MobSpawnerBlockEntity` OOPs to verified `BlockPos`, resolves the true mob ID first, and keeps only `Blaze` & `Silverfish`.
   - **Dimension-Validated & Loot-Corroborated Structures:** Enforces dimension-valid rules (e.g. excluding `Nether Fortress`/`Bastion Remnant` in `Overworld`, classifying underground `Overworld` spans `>= 60m` below `Y=52` cleanly as `Mineshaft`), correlates clusters with nearby `Unopened Chest (...)` containers within `24` horizontal blocks (`Desert Temple`, `Bastion Remnant`, `End City`, etc.), and centers `Village` clusters on `meeting_point` / `well` / `town_center`.
   - **Strict OOP-Owned Chest & `BlockItem` Target Engine:** Requires a live `ChestBlockEntity`/`TrappedChestBlockEntity`/`BarrelBlockEntity` OOP owning both `BlockPos` (`+12..+80 B`) and `DefaultedList -> Object[27]` or an unopened `Identifier("minecraft", "chests/...")` (zero proximity guessing). Resolves items via direct `translationKey`, 1-hop `BlockItem -> Block -> translationKey` (`block.minecraft.obsidian`, `block.minecraft.tnt`, etc.), and `Registry.ITEM` `HashBiMap`/`SimpleRegistry` entries cached per `PID`. Displays `Unopened Chest (<Structure>)` or opened `Chest:` / `Double Chest:` rows filtered strictly to the **18 whitelisted target items** (`Obsidian`, `Iron Ingot`, `Gold Ingot`, `Diamond`, etc.), completely hiding empty and non-target chests.

## Build, Test & Run

```powershell
cargo test
cargo run --release -- --self-test
```

Launch Minecraft 1.16.1 singleplayer and run the interactive radar:

```powershell
cargo run --release
```

### Hotkeys

- **`[Enter]`** — Rescan Now (background thread)
- **`[L]`** — Toggle Live Radar (`2s` interval)
- **`[1]`** — All Panels
- **`[2]`** — Spawners Only
- **`[3]`** — Structures Only
- **`[4]`** — Chests Only
- **`[R]`** — Toggle Range Filter (`RENDER ONLY` vs `ALL CACHED`)
- **`[F]`** — Cycle Chests Filter (`ALL` (default) -> `TARGET ITEMS` (18 items) -> `NON-EMPTY`)
- **`[A]`** — Toggle Row Cap (`Top 20` vs `All`)
- **`[Q]`** — Quit Immediately

### CLI Flags

```powershell
cargo run --release -- --once               # Run one scan, print tables, and exit
cargo run --release -- --live               # Start with Live Radar ON (2s auto-rescan)
cargo run --release -- --all-cached         # Show cached structures beyond render distance
cargo run --release -- --iron-only          # Filter chests to 18 highlighted target items / loot
cargo run --release -- --non-empty          # Hide empty chests (only populated or loot chests)
cargo run --release -- --view spawners      # Start filtered (all/spawners/structures/chests)
cargo run --release -- --self-test          # Run offline synthetic heap verification
```
