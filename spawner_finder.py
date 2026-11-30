#!/usr/bin/env python3
"""Parallel, deadspace-trimmed multi-panel live world radar for Minecraft 1.16.1.

Singleplayer learning only — close before launching MCSR Ranked or multiplayer.
Built strictly on Python built-ins (ctypes, re, struct, threading,
concurrent.futures, msvcrt, subprocess, shutil, bisect) plus rich>=13.0.0.
"""

from __future__ import annotations

import argparse
from bisect import bisect_right
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import ctypes
from ctypes import wintypes
from dataclasses import dataclass
from datetime import datetime
import math
import os
from pathlib import Path
import re
import shlex
import shutil
import struct
import subprocess
import sys
import threading
import time
from typing import Callable, Iterable, Iterator, Optional

from rich import box
from rich.console import Console
from rich.panel import Panel
from rich.table import Table
from rich.text import Text

if os.name == "nt":
    import msvcrt

# Minecraft 1.16.1 bounds
COORD_MIN = -30_000_000
COORD_MAX = 30_000_000
Y_MIN = 0
Y_MAX = 255
PLAYER_BOX_MIN_Y = -5.0
PLAYER_BOX_MAX_Y = 260.0
PLAYER_BOX_WIDTH_F32 = 0.6000000238418579
PLAYER_HEIGHTS = (1.7999999523162842, 1.8, 1.5, 0.6000000238418579, 0.6)

DEFAULT_RENDER_DISTANCE = 12
LIVE_REFRESH_SECONDS = 3.0
DEFAULT_ROW_CAP = 20

# Memory & deadspace trimming constants
PROCESS_VM_READ = 0x0010
PROCESS_QUERY_INFORMATION = 0x0400
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
TH32CS_SNAPPROCESS = 0x00000002
INVALID_HANDLE_VALUE = ctypes.c_void_p(-1).value
MEM_COMMIT = 0x1000
MEM_PRIVATE = 0x20000
PAGE_READWRITE = 0x04
MIN_REGION_SIZE = 65_536  # 64 KB
DEADSPACE_BLOCK_SIZE = 65_536  # 64 KB
MAX_READ_SIZE = 32 * 1024 * 1024  # 32 MB coalesced reads
FALLBACK_READ_SIZE = 4 * 1024 * 1024  # 4 MB GC fallback
ACTIVE_CHUNK_SIZE = 6 * 1024 * 1024  # ~6 MB parallel worker chunks
CHUNK_OVERLAP = 8192

# Search radii
SPAWNER_VERIFY_RADIUS = 8192
SPAWNER_BLOCKPOS_RADIUS = 16384
SPAWNER_SEARCH_RADIUS = 8192
STRUCTURE_INLINE_RADIUS = 8192
STRUCTURE_OOP_RADIUS = 16384
LOOT_FALLBACK_RADIUS = 2048

PACKED_800 = struct.pack("<i", 800)
PACKED_200 = struct.pack("<i", 200)
PACKED_16 = struct.pack("<i", 16)
PACKED_27 = struct.pack("<i", 27)

# Step 3A: Exclusive Blaze & Silverfish spawner strings + NBT verifiers
TARGET_SPAWNER_MOBS: tuple[tuple[bytes, str], ...] = (
    (b"minecraft:blaze", "Blaze"),
    ("minecraft:blaze".encode("utf-16-le"), "Blaze"),
    (b"minecraft:silverfish", "Silverfish"),
    ("minecraft:silverfish".encode("utf-16-le"), "Silverfish"),
)

SPAWNER_VERIFY_STRINGS: tuple[bytes, ...] = (
    b"SpawnData",
    "SpawnData".encode("utf-16-le"),
    b"SpawnPotentials",
    "SpawnPotentials".encode("utf-16-le"),
    b"RequiredPlayerRange",
    "RequiredPlayerRange".encode("utf-16-le"),
    b"MaxNearbyEntities",
    "MaxNearbyEntities".encode("utf-16-le"),
)

# --- Literal-Prefix C-Speed Patterns ---

_MARK_LITERALS = (
    b"\x01\x00\x00\x00\x00\x00\x00\x00",
    b"\x09\x00\x00\x00\x00\x00\x00\x00",
    b"\x11\x00\x00\x00\x00\x00\x00\x00",
    b"\x19\x00\x00\x00\x00\x00\x00\x00",
    b"\x05\x00\x00\x00\x00\x00\x00\x00",
)

# HotSpot Box: 8B mark + 4B klass + 4B pad + 6 float64 doubles at +16..+63
_BOX_BODY_RE = (
    rb".{3}[\x10-\x7f]"
    + rb".{4}"
    + rb".{7}[\x00\x38-\x41\x80\xb8-\xc1]"
    + rb".{7}[\x00\x38-\x40\x80\xb8-\xc0]"
    + rb".{7}[\x00\x38-\x41\x80\xb8-\xc1]"
    + rb".{7}[\x00\x38-\x41\x80\xb8-\xc1]"
    + rb".{7}[\x00\x38-\x40\x80\xb8-\xc0]"
    + rb".{7}[\x00\x38-\x41\x80\xb8-\xc1]"
)
PLAYER_BOX_RES = [re.compile(re.escape(ml) + _BOX_BODY_RE, re.DOTALL) for ml in _MARK_LITERALS]

# HotSpot Vec3d: 8B mark + 4B klass + 4B pad + 3 float64 doubles at +16..+39
_VEC3D_BODY_RE = (
    rb".{3}[\x10-\x7f]"
    + rb".{4}"
    + rb".{7}[\x00\x38-\x41\x80\xb8-\xc1]"
    + rb".{7}[\x00\x38-\x40\x80\xb8-\xc0]"
    + rb".{7}[\x00\x38-\x41\x80\xb8-\xc1]"
)
VEC3D_RES = [re.compile(re.escape(ml) + _VEC3D_BODY_RE, re.DOTALL) for ml in _MARK_LITERALS]

# HotSpot BlockBox: 8B mark + 4B klass + 6 int32 bounds at +12..+35
_BB_BODY_RE = (
    rb".{3}[\x10-\x7f]"
    + rb".{3}[\x00\x01\xfe\xff]"
    + rb".\x00\x00\x00"
    + rb".{3}[\x00\x01\xfe\xff]"
    + rb".{3}[\x00\x01\xfe\xff]"
    + rb".\x00\x00\x00"
    + rb".{3}[\x00\x01\xfe\xff]"
)
BLOCKBOX_RES = [re.compile(re.escape(ml) + _BB_BODY_RE, re.DOTALL) for ml in _MARK_LITERALS]

LOCAL_MARK_RE = re.compile(
    rb"[\x01\x03\x05\x09\x0b\x0d\x11\x19\x21\x29\x31\x39\x41\x49\x51\x59\x61\x69\x71\x79]\x00\x00\x00\x00\x00\x00\x00"
)

ASCII_CHEST_PREFIX = b"minecraft:chests/"
UTF16_CHEST_PREFIX = "minecraft:chests/".encode("utf-16-le")
ASCII_CHEST_LOOT_RE = re.compile(rb"minecraft:chests/([a-z0-9_/]{2,64})")
UTF16_CHEST_LOOT_RE = re.compile(
    rb"m\x00i\x00n\x00e\x00c\x00r\x00a\x00f\x00t\x00:\x00c\x00h\x00e\x00s\x00t\x00s\x00/\x00((?:[a-z0-9_/]\x00){2,64})"
)

STRUCTURE_DISPLAY_NAMES = {
    "fortress": "Nether Fortress",
    "bastion_remnant": "Bastion Remnant",
    "stronghold": "Stronghold",
    "village": "Village",
    "mineshaft": "Mineshaft",
    "monument": "Ocean Monument",
    "mansion": "Woodland Mansion",
    "endcity": "End City",
    "ruined_portal": "Ruined Portal",
    "buried_treasure": "Buried Treasure",
    "shipwreck": "Shipwreck",
    "ocean_ruin": "Ocean Ruin",
    "pillager_outpost": "Pillager Outpost",
    "desert_pyramid": "Desert Temple",
    "jungle_pyramid": "Jungle Temple",
    "igloo": "Igloo",
    "swamp_hut": "Witch Hut",
    "nether_fossil": "Nether Fossil",
}

JIGSAW_STRUCTURE_PREFIXES = {
    "village/": "Village",
    "bastion/": "Bastion Remnant",
    "ruined_portal/": "Ruined Portal",
    "pillager_outpost/": "Pillager Outpost",
    "igloo/": "Igloo",
    "shipwreck/": "Shipwreck",
    "underwater_ruin/": "Ocean Ruin",
    "end_city/": "End City",
    "woodland_mansion/": "Woodland Mansion",
    "nether_fossil/": "Nether Fossil",
}

_STRUCT_KEYS_SORTED = sorted(STRUCTURE_DISPLAY_NAMES.keys(), key=len, reverse=True)
_JIGSAW_KEYS_SORTED = sorted(JIGSAW_STRUCTURE_PREFIXES.keys(), key=len, reverse=True)

LOCAL_ASCII_STRUCT_RE = re.compile(
    rb"(?<![a-z0-9_])(?:minecraft:)?("
    + b"|".join(k.encode("ascii") for k in _STRUCT_KEYS_SORTED)
    + rb")(?![a-z0-9_])"
)
_UTF16_MC_PREFIX = "minecraft:".encode("utf-16-le")
LOCAL_UTF16_STRUCT_RE = re.compile(
    rb"(?<![a-z0-9_]\x00)(?:"
    + re.escape(_UTF16_MC_PREFIX)
    + rb")?("
    + b"|".join(re.escape(k.encode("utf-16-le")) for k in _STRUCT_KEYS_SORTED)
    + rb")(?![a-z0-9_]\x00)"
)

LOCAL_ASCII_JIGSAW_RE = re.compile(
    rb"(?<![a-z0-9_])(?:minecraft:)?("
    + b"|".join(re.escape(k.encode("ascii")) for k in _JIGSAW_KEYS_SORTED)
    + rb")"
)
LOCAL_UTF16_JIGSAW_RE = re.compile(
    rb"(?<![a-z0-9_]\x00)(?:"
    + re.escape(_UTF16_MC_PREFIX)
    + rb")?("
    + b"|".join(re.escape(k.encode("utf-16-le")) for k in _JIGSAW_KEYS_SORTED)
    + rb")"
)

LOOT_TABLE_NAMES = {
    "simple_dungeon": "Dungeon Loot",
    "bastion_treasure": "Bastion Treasure",
    "bastion_other": "Bastion Loot",
    "bastion_bridge": "Bastion Bridge",
    "bastion_hoglin_stable": "Bastion Stable",
    "nether_bridge": "Fortress Loot",
    "stronghold_corridor": "Stronghold Loot",
    "stronghold_crossing": "Stronghold Loot",
    "stronghold_library": "Stronghold Loot",
    "buried_treasure": "Buried Treasure",
    "abandoned_mineshaft": "Mineshaft Loot",
    "end_city_treasure": "End City Loot",
    "desert_pyramid": "Desert Temple Loot",
    "jungle_temple": "Jungle Temple Loot",
    "igloo_chest": "Igloo Loot",
    "pillager_outpost": "Pillager Outpost Loot",
    "ruined_portal": "Ruined Portal Loot",
    "shipwreck_treasure": "Shipwreck Loot",
    "shipwreck_supply": "Shipwreck Loot",
    "shipwreck_map": "Shipwreck Loot",
    "underwater_ruin_big": "Ocean Ruin Loot",
    "underwater_ruin_small": "Ocean Ruin Loot",
    "woodland_mansion": "Mansion Loot",
    "spawn_bonus_chest": "Bonus Chest",
}

COMPASS_DIRS = ("N", "NE", "E", "SE", "S", "SW", "W", "NW")

console = Console()


# --- Win32 ctypes bindings ---


class _PROCESSENTRY32W(ctypes.Structure):
    _fields_ = [
        ("dwSize", wintypes.DWORD),
        ("cntUsage", wintypes.DWORD),
        ("th32ProcessID", wintypes.DWORD),
        ("th32DefaultHeapID", ctypes.POINTER(ctypes.c_ulong)),
        ("th32ModuleID", wintypes.DWORD),
        ("cntThreads", wintypes.DWORD),
        ("th32ParentProcessID", wintypes.DWORD),
        ("pcPriClassBase", wintypes.LONG),
        ("dwFlags", wintypes.DWORD),
        ("szExeFile", wintypes.WCHAR * 260),
    ]


class _PROCESS_MEMORY_COUNTERS(ctypes.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("PageFaultCount", wintypes.DWORD),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
    ]


class _SYSTEM_INFO(ctypes.Structure):
    _fields_ = [
        ("wProcessorArchitecture", wintypes.WORD),
        ("wReserved", wintypes.WORD),
        ("dwPageSize", wintypes.DWORD),
        ("lpMinimumApplicationAddress", ctypes.c_void_p),
        ("lpMaximumApplicationAddress", ctypes.c_void_p),
        ("dwActiveProcessorMask", ctypes.c_size_t),
        ("dwNumberOfProcessors", wintypes.DWORD),
        ("dwProcessorType", wintypes.DWORD),
        ("dwAllocationGranularity", wintypes.DWORD),
        ("wProcessorLevel", wintypes.WORD),
        ("wProcessorRevision", wintypes.WORD),
    ]


class _MEMORY_BASIC_INFORMATION(ctypes.Structure):
    _fields_ = [
        ("BaseAddress", ctypes.c_void_p),
        ("AllocationBase", ctypes.c_void_p),
        ("AllocationProtect", wintypes.DWORD),
        ("PartitionId", wintypes.WORD),
        ("RegionSize", ctypes.c_size_t),
        ("State", wintypes.DWORD),
        ("Protect", wintypes.DWORD),
        ("Type", wintypes.DWORD),
    ]


if os.name == "nt":
    _kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _psapi = ctypes.WinDLL("psapi", use_last_error=True)
    _user32 = ctypes.WinDLL("user32", use_last_error=True)

    _kernel32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    _kernel32.OpenProcess.restype = wintypes.HANDLE

    _kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    _kernel32.CloseHandle.restype = wintypes.BOOL

    _kernel32.CreateToolhelp32Snapshot.argtypes = [wintypes.DWORD, wintypes.DWORD]
    _kernel32.CreateToolhelp32Snapshot.restype = wintypes.HANDLE

    _kernel32.Process32FirstW.argtypes = [wintypes.HANDLE, ctypes.POINTER(_PROCESSENTRY32W)]
    _kernel32.Process32FirstW.restype = wintypes.BOOL

    _kernel32.Process32NextW.argtypes = [wintypes.HANDLE, ctypes.POINTER(_PROCESSENTRY32W)]
    _kernel32.Process32NextW.restype = wintypes.BOOL

    _kernel32.VirtualQueryEx.argtypes = [
        wintypes.HANDLE,
        ctypes.c_void_p,
        ctypes.POINTER(_MEMORY_BASIC_INFORMATION),
        ctypes.c_size_t,
    ]
    _kernel32.VirtualQueryEx.restype = ctypes.c_size_t

    _kernel32.ReadProcessMemory.argtypes = [
        wintypes.HANDLE,
        ctypes.c_void_p,
        ctypes.c_void_p,
        ctypes.c_size_t,
        ctypes.POINTER(ctypes.c_size_t),
    ]
    _kernel32.ReadProcessMemory.restype = wintypes.BOOL

    _kernel32.GetSystemInfo.argtypes = [ctypes.POINTER(_SYSTEM_INFO)]
    _kernel32.GetSystemInfo.restype = None

    _psapi.GetProcessMemoryInfo.argtypes = [
        wintypes.HANDLE,
        ctypes.POINTER(_PROCESS_MEMORY_COUNTERS),
        wintypes.DWORD,
    ]
    _psapi.GetProcessMemoryInfo.restype = wintypes.BOOL


# --- Compressed OOP & Region Index ---


@dataclass(frozen=True)
class CompressedOopConfig:
    heap_base: int = 0
    shift: int = 3

    def oop_to_addr(self, oop: int) -> int:
        if oop <= 0:
            return 0
        return self.heap_base + (oop << self.shift)

    def addr_to_oop(self, addr: int) -> Optional[int]:
        if addr <= self.heap_base:
            return None
        diff = addr - self.heap_base
        if (diff & ((1 << self.shift) - 1)) != 0:
            return None
        oop = diff >> self.shift
        if 1 <= oop <= 0xFFFFFFFF:
            return oop
        return None


class RegionAddressIndex:
    def __init__(self, spans: list[tuple[int, int]]) -> None:
        merged: list[tuple[int, int]] = []
        for base, size in sorted(spans):
            end = base + size
            if merged and base <= merged[-1][1]:
                merged[-1] = (merged[-1][0], max(merged[-1][1], end))
            else:
                merged.append((base, end))
        self.starts = [s for s, _e in merged]
        self.ends = [e for _s, e in merged]
        self.min_addr = self.starts[0] if self.starts else 0
        self.max_addr = self.ends[-1] if self.ends else 0

    def contains(self, addr: int, size: int = 16) -> bool:
        if addr <= 0 or not self.starts:
            return False
        idx = bisect_right(self.starts, addr) - 1
        return idx >= 0 and (addr + size) <= self.ends[idx]


# --- Data structures & caches ---


@dataclass
class JvmKlassCache:
    """Cache game_dir & klass pointers per PID; options.txt is ALWAYS re-read fresh."""

    pid: Optional[int] = None
    game_dir: Optional[Path] = None
    player_box_addr: Optional[int] = None
    box_klass: Optional[int] = None
    blockpos_klass: Optional[int] = None
    blockbox_klass: Optional[int] = None
    oop_cfg: Optional[CompressedOopConfig] = None

    def reset_for_pid(self, new_pid: int) -> None:
        self.pid = new_pid
        self.game_dir = None
        self.player_box_addr = None
        self.box_klass = None
        self.blockpos_klass = None
        self.blockbox_klass = None
        self.oop_cfg = None

    def invalidate_heuristics(self) -> None:
        self.player_box_addr = None
        self.box_klass = None
        self.blockpos_klass = None
        self.blockbox_klass = None
        self.oop_cfg = None


@dataclass(frozen=True)
class ProcessInfo:
    pid: int
    window_title: str
    working_set_bytes: int


@dataclass(frozen=True)
class PlayerPosition:
    x: float
    y: float
    z: float
    box_address: Optional[int] = None


@dataclass(frozen=True)
class SpawnerResult:
    mob_type: str
    x: int
    y: int
    z: int
    horiz_dist: Optional[float]
    dist_str: str
    vert_str: str
    dir_str: str


@dataclass(frozen=True)
class StructureResult:
    structure_type: str
    center_x: int
    center_y: int
    center_z: int
    span_str: str
    horiz_dist: Optional[float]
    dist_str: str
    vert_str: str
    dir_str: str


@dataclass(frozen=True)
class ChestResult:
    label: str
    is_loot: bool
    x: float
    y: int
    z: float
    horiz_dist: Optional[float]
    dist_str: str
    vert_str: str
    dir_str: str


@dataclass(frozen=True)
class ScanSnapshot:
    pid: int
    player: Optional[PlayerPosition]
    render_distance: int
    max_render_blocks: int
    spawners: list[SpawnerResult]
    structures: list[StructureResult]
    chests: list[ChestResult]
    elapsed_sec: float
    timestamp_str: str
    trimmed_mb: float = 0.0


@dataclass(frozen=True)
class _PlayerBoxCand:
    x: float
    y: float
    z: float
    box_obj_addr: int
    box_addr: int
    klass_ptr: int


@dataclass(frozen=True)
class _VerifiedBlockPos:
    x: int
    y: int
    z: int
    pos_obj_addr: int
    chunk_idx: int
    hdr_off: int


@dataclass(frozen=True)
class _SpawnerStringHit:
    chunk_idx: int
    hit_addr: int
    mob_type: str


@dataclass(frozen=True)
class _RawBlockBox:
    bb_addr: int
    min_x: int
    min_y: int
    min_z: int
    max_x: int
    max_y: int
    max_z: int
    klass_ptr: int
    inline_hits: tuple[tuple[int, str], ...]
    oop_buf_base: int
    oop_buf: bytes


@dataclass(frozen=True)
class _TaggedBlockBox:
    structure_type: Optional[str]
    min_x: int
    min_y: int
    min_z: int
    max_x: int
    max_y: int
    max_z: int
    parent_key: Optional[int]


@dataclass(frozen=True)
class _ChestCand:
    x: int
    y: int
    z: int
    label: str
    is_loot: bool


@dataclass
class _ChunkScanResult:
    chunk_idx: int
    player_boxes: list[_PlayerBoxCand]
    spawner_hits: list[_SpawnerStringHit]
    raw_blockboxes: list[_RawBlockBox]


# --- HotSpot Header, Boundary & Vector Helpers ---


def format_vector(
    px: float, py: float, pz: float, tx: float, ty: float, tz: float
) -> tuple[str, str, str]:
    dx = tx - px
    dz = tz - pz
    horiz = math.hypot(dx, dz)
    dist_str = f"{horiz:.1f}m"

    dy = int(round(ty - py))
    if dy > 0:
        vert_str = f"↑{dy}"
    elif dy < 0:
        vert_str = f"↓{abs(dy)}"
    else:
        vert_str = "•0"

    if horiz < 0.05:
        dir_str = "•"
    else:
        angle = math.degrees(math.atan2(dx, -dz)) % 360.0
        dir_str = COMPASS_DIRS[int((angle + 22.5) // 45.0) % 8]

    return dist_str, vert_str, dir_str


def _vector_or_blank(
    player: Optional[PlayerPosition], tx: float, ty: float, tz: float
) -> tuple[Optional[float], str, str, str]:
    if player is None:
        return None, "-", "-", "-"
    horiz = math.hypot(tx - player.x, tz - player.z)
    d_s, v_s, dir_s = format_vector(player.x, player.y, player.z, tx, ty, tz)
    return horiz, d_s, v_s, dir_s


def _is_valid_hotspot_header(mark_word: int, klass_ptr: int) -> bool:
    if (mark_word & 0x07) not in (1, 3, 5):
        return False
    if (mark_word >> 40) != 0:
        return False
    return 0x10000000 <= klass_ptr <= 0x7FFFFFFF


def _is_non_primitive_klass(klass_ptr: int) -> bool:
    return 0x10000000 <= klass_ptr <= 0x7FFFFFFF and (klass_ptr & 0xFFFFF000) != 0x20000000


def _has_valid_next_object_at(buf: bytes, next_off: int) -> bool:
    if next_off < 0 or next_off + 12 > len(buf):
        return False
    next_mark, next_klass = struct.unpack_from("<QI", buf, next_off)
    return _is_valid_hotspot_header(next_mark, next_klass)


def is_sane_blockpos(x: int, y: int, z: int) -> bool:
    if not (COORD_MIN <= x <= COORD_MAX and Y_MIN <= y <= Y_MAX and COORD_MIN <= z <= COORD_MAX):
        return False
    if x == 0 or z == 0:
        return False
    return True


# --- Win32 Process, Fresh options.txt & Deadspace-Trimmed Memory Reader ---


def _get_max_usermode_address() -> int:
    try:
        sys_info = _SYSTEM_INFO()
        _kernel32.GetSystemInfo(ctypes.byref(sys_info))
        if sys_info.lpMaximumApplicationAddress:
            return int(sys_info.lpMaximumApplicationAddress)
    except Exception:
        pass
    return 0x7FFFFFFFFFFF


def _get_window_titles_by_pid() -> dict[int, list[str]]:
    titles: dict[int, list[str]] = defaultdict(list)
    if os.name != "nt":
        return titles

    enum_proc_type = ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)

    def _callback(hwnd: int, _lparam: int) -> bool:
        if not _user32.IsWindowVisible(hwnd):
            return True
        length = _user32.GetWindowTextLengthW(hwnd)
        if length <= 0:
            return True
        buf = ctypes.create_unicode_buffer(length + 1)
        _user32.GetWindowTextW(hwnd, buf, length + 1)
        title = buf.value.strip()
        if title:
            pid = wintypes.DWORD(0)
            _user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
            if pid.value:
                titles[int(pid.value)].append(title)
        return True

    _user32.EnumWindows(enum_proc_type(_callback), 0)
    return titles


def _get_process_working_set_bytes(pid: int) -> int:
    if os.name != "nt":
        return 0
    handle = _kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        return 0
    try:
        counters = _PROCESS_MEMORY_COUNTERS()
        counters.cb = ctypes.sizeof(counters)
        if _psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
            return int(counters.WorkingSetSize)
    finally:
        _kernel32.CloseHandle(handle)
    return 0


def _list_javaw_pids() -> list[int]:
    pids: list[int] = []
    snap = _kernel32.CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
    if snap == INVALID_HANDLE_VALUE or not snap:
        return pids
    try:
        entry = _PROCESSENTRY32W()
        entry.dwSize = ctypes.sizeof(_PROCESSENTRY32W)
        if not _kernel32.Process32FirstW(snap, ctypes.byref(entry)):
            return pids
        while True:
            if entry.szExeFile.lower() == "javaw.exe":
                pids.append(int(entry.th32ProcessID))
            if not _kernel32.Process32NextW(snap, ctypes.byref(entry)):
                break
    finally:
        _kernel32.CloseHandle(snap)
    return pids


def detect_minecraft_process(explicit_pid: Optional[int] = None) -> ProcessInfo:
    if os.name != "nt":
        raise RuntimeError("Live memory scanning requires Windows.")

    titles_by_pid = _get_window_titles_by_pid()

    if explicit_pid is not None:
        ws = _get_process_working_set_bytes(explicit_pid)
        titles = titles_by_pid.get(explicit_pid, [])
        return ProcessInfo(
            pid=explicit_pid,
            window_title=" | ".join(titles) if titles else "javaw.exe",
            working_set_bytes=ws,
        )

    candidates: list[tuple[bool, int, ProcessInfo]] = []
    for pid in _list_javaw_pids():
        titles = titles_by_pid.get(pid, [])
        joined = " | ".join(titles) if titles else ""
        lower_title = joined.lower()
        title_match = ("minecraft" in lower_title) or ("1.16.1" in lower_title)
        ws = _get_process_working_set_bytes(pid)
        candidates.append(
            (title_match, ws, ProcessInfo(pid=pid, window_title=joined, working_set_bytes=ws))
        )

    if not candidates:
        raise RuntimeError(
            "Minecraft (javaw.exe) is not running. Launch Minecraft 1.16.1 and load a world."
        )

    candidates.sort(key=lambda item: (item[0], item[1]), reverse=True)
    return candidates[0][2]


def _get_process_command_line(pid: int) -> str:
    creation_flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
    ps_cmd = f"(Get-CimInstance Win32_Process -Filter 'ProcessId={pid}').CommandLine"
    try:
        proc = subprocess.run(
            ["powershell", "-NoProfile", "-Command", ps_cmd],
            capture_output=True,
            text=True,
            timeout=3.0,
            creationflags=creation_flags,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            return proc.stdout.strip()
    except Exception:
        pass

    try:
        proc = subprocess.run(
            ["wmic", "process", "where", f"processid={pid}", "get", "commandline"],
            capture_output=True,
            text=True,
            timeout=3.0,
            creationflags=creation_flags,
        )
        if proc.returncode == 0 and proc.stdout:
            lines = [ln.strip() for ln in proc.stdout.splitlines() if ln.strip()]
            if len(lines) >= 2:
                return lines[1]
    except Exception:
        pass

    return ""


def detect_game_dir(pid: int) -> Path:
    default_dir = Path(os.environ.get("APPDATA", "")) / ".minecraft"
    cmdline = _get_process_command_line(pid)
    if not cmdline:
        return default_dir

    try:
        tokens = shlex.split(cmdline, posix=False)
    except ValueError:
        tokens = cmdline.split()

    for idx, tok in enumerate(tokens):
        clean = tok.strip("\"'")
        if clean == "--gameDir" and idx + 1 < len(tokens):
            candidate = Path(tokens[idx + 1].strip("\"'"))
            if candidate.exists():
                return candidate
        elif clean.startswith("--gameDir="):
            candidate = Path(clean.split("=", 1)[1].strip("\"'"))
            if candidate.exists():
                return candidate

    return default_dir


def read_render_distance_from_dir(game_dir: Path) -> tuple[int, int]:
    """Re-read <gameDir>\\options.txt fresh from disk (<0.2ms)."""
    options_path = game_dir / "options.txt"
    render_dist = DEFAULT_RENDER_DISTANCE
    try:
        if options_path.is_file():
            for line in options_path.read_text(encoding="utf-8", errors="ignore").splitlines():
                if line.startswith("renderDistance:"):
                    val = int(line.split(":", 1)[1].strip())
                    if 2 <= val <= 64:
                        render_dist = val
                    break
    except Exception:
        pass
    return render_dist, render_dist * 16


@contextmanager
def open_minecraft_process(explicit_pid: Optional[int] = None) -> Iterator[tuple[int, ProcessInfo]]:
    info = detect_minecraft_process(explicit_pid=explicit_pid)
    handle = _kernel32.OpenProcess(
        PROCESS_VM_READ | PROCESS_QUERY_INFORMATION, False, info.pid
    )
    if not handle:
        err = ctypes.get_last_error()
        raise PermissionError(f"Unable to read javaw.exe (PID {info.pid}, Win32 error {err}).")
    try:
        yield handle, info
    finally:
        _kernel32.CloseHandle(handle)


def collect_private_heap_spans(handle: int) -> list[tuple[int, int]]:
    max_addr = _get_max_usermode_address()
    addr = 0
    mbi = _MEMORY_BASIC_INFORMATION()
    mbi_size = ctypes.sizeof(mbi)

    spans: list[tuple[int, int]] = []
    cur_base: Optional[int] = None
    cur_size = 0

    while addr < max_addr:
        ret = _kernel32.VirtualQueryEx(handle, ctypes.c_void_p(addr), ctypes.byref(mbi), mbi_size)
        if ret == 0:
            break

        base = int(mbi.BaseAddress or addr)
        size = int(mbi.RegionSize or 0)
        if size <= 0:
            break

        valid = (
            mbi.State == MEM_COMMIT
            and mbi.Type == MEM_PRIVATE
            and mbi.Protect == PAGE_READWRITE
            and size >= MIN_REGION_SIZE
        )

        if valid:
            if (
                cur_base is not None
                and base == cur_base + cur_size
                and cur_size + size <= MAX_READ_SIZE
            ):
                cur_size += size
            else:
                if cur_base is not None:
                    spans.append((cur_base, cur_size))
                cur_base = base
                cur_size = size
        else:
            if cur_base is not None:
                spans.append((cur_base, cur_size))
                cur_base = None
                cur_size = 0

        next_addr = base + size
        if next_addr <= addr:
            break
        addr = next_addr

    if cur_base is not None:
        spans.append((cur_base, cur_size))
    return spans


def read_process_bytes(handle: int, address: int, size: int) -> Optional[bytes]:
    if address <= 0 or size <= 0:
        return None
    try:
        buf = (ctypes.c_char * size)()
        bytes_read = ctypes.c_size_t(0)
        ok = _kernel32.ReadProcessMemory(
            handle, ctypes.c_void_p(address), buf, size, ctypes.byref(bytes_read)
        )
        if not ok or bytes_read.value == 0:
            return None
        return buf.raw[: bytes_read.value]
    except Exception:
        return None


def trim_zero_deadspace(
    base_addr: int, raw_buf: bytes
) -> tuple[list[tuple[int, bytes]], int]:
    """Slice buffer into 64 KB blocks, drop all-zero sampled blocks, coalesce to ~6 MB chunks."""
    buf_len = len(raw_buf)
    trimmed_bytes = 0
    active_ranges: list[tuple[int, int]] = []

    for off in range(0, buf_len, DEADSPACE_BLOCK_SIZE):
        end = min(buf_len, off + DEADSPACE_BLOCK_SIZE)
        blk = memoryview(raw_buf)[off:end]
        sample = blk[::4096]
        if sample.tobytes() == b"\x00" * len(sample):
            trimmed_bytes += end - off
            continue
        if active_ranges and active_ranges[-1][1] == off:
            active_ranges[-1] = (active_ranges[-1][0], end)
        else:
            active_ranges.append((off, end))

    chunks: list[tuple[int, bytes]] = []
    for r_start, r_end in active_ranges:
        pos = r_start
        while pos < r_end:
            c_end = min(r_end, pos + ACTIVE_CHUNK_SIZE)
            chunks.append((base_addr + pos, raw_buf[pos:c_end]))
            if c_end >= r_end:
                break
            pos = max(pos + 1, c_end - CHUNK_OVERLAP)

    return chunks, trimmed_bytes


def read_active_chunks_from_spans(
    handle: int, spans: list[tuple[int, int]]
) -> tuple[list[tuple[int, bytes]], int]:
    """Read private RW spans up to 32 MB, trim zero deadspace, and emit ~6 MB active chunks."""
    all_chunks: list[tuple[int, bytes]] = []
    total_trimmed = 0

    for base, region_size in spans:
        offset = 0
        while offset < region_size:
            chunk_addr = base + offset
            read_len = min(MAX_READ_SIZE, region_size - offset)
            data = read_process_bytes(handle, chunk_addr, read_len)
            if data is not None:
                c_list, t_bytes = trim_zero_deadspace(chunk_addr, data)
                all_chunks.extend(c_list)
                total_trimmed += t_bytes
            else:
                sub_off = 0
                while sub_off < read_len:
                    sub_len = min(FALLBACK_READ_SIZE, read_len - sub_off)
                    sub_data = read_process_bytes(handle, chunk_addr + sub_off, sub_len)
                    if sub_data is not None:
                        c_list, t_bytes = trim_zero_deadspace(chunk_addr + sub_off, sub_data)
                        all_chunks.extend(c_list)
                        total_trimmed += t_bytes
                    if sub_off + sub_len >= read_len:
                        break
                    sub_off += max(1, sub_len - CHUNK_OVERLAP)

            if offset + read_len >= region_size:
                break
            offset += max(1, read_len - CHUNK_OVERLAP)

    return all_chunks, total_trimmed


# --- OOP & Local Window Helpers ---


def _get_sub_window(
    chunk_addr: int,
    buf: bytes,
    read_slice: Callable[[int, int], Optional[bytes]],
    center_addr: int,
    radius: int,
) -> tuple[int, Optional[bytes]]:
    raw_start = max(0, center_addr - radius)
    win_start = raw_start + ((center_addr - raw_start) % 4)
    win_end = center_addr + radius
    chunk_end = chunk_addr + len(buf)

    if win_start >= chunk_addr and win_end <= chunk_end:
        return win_start, buf[win_start - chunk_addr : win_end - chunk_addr]

    fetched = read_slice(win_start, win_end - win_start)
    if fetched is not None:
        return win_start, fetched

    fb_start = max(chunk_addr, win_start)
    fb_start += (center_addr - fb_start) % 4
    fb_end = min(chunk_end, win_end)
    if fb_end - fb_start >= 24:
        return fb_start, buf[fb_start - chunk_addr : fb_end - chunk_addr]
    return win_start, None


def _infer_oop_config_from_pair(
    target_addr: int,
    raw_oop: int,
    region_idx: RegionAddressIndex,
) -> Optional[CompressedOopConfig]:
    if raw_oop <= 0:
        return None
    if raw_oop == target_addr:
        return CompressedOopConfig(heap_base=0, shift=0)
    shifted = raw_oop << 3
    if shifted == target_addr:
        return CompressedOopConfig(heap_base=0, shift=3)
    base = target_addr - shifted
    if base > 0 and (base & 0xFFFF) == 0 and base <= region_idx.min_addr + 0x10000:
        return CompressedOopConfig(heap_base=base, shift=3)
    return None


def _default_oop_configs(region_idx: RegionAddressIndex) -> list[CompressedOopConfig]:
    cfgs = [CompressedOopConfig(heap_base=0, shift=3), CompressedOopConfig(heap_base=0, shift=0)]
    if region_idx.max_addr > 0x8_0000_0000:
        aligned_base = region_idx.min_addr & ~0x7FFF_FFFF
        if aligned_base > 0:
            cfgs.insert(0, CompressedOopConfig(heap_base=aligned_base, shift=3))
    return cfgs


def _extract_object_oop_fields(obj_bytes: bytes) -> list[int]:
    buf_len = len(obj_bytes)
    if buf_len < 16:
        return []
    mark, klass = struct.unpack_from("<QI", obj_bytes, 0)
    if not _is_valid_hotspot_header(mark, klass):
        return []

    n_words = buf_len // 4
    words = struct.unpack_from(f"<{n_words}I", obj_bytes)
    arr_len = words[3] if n_words > 4 else 0
    oops: list[int] = []

    if 1 <= arr_len <= 128 and buf_len >= 20:
        for k in range(4, min(n_words, 4 + arr_len)):
            v = words[k]
            if 0x00010000 <= v <= 0x7FFFFFFF:
                oops.append(v)

    for k in range(3, min(n_words, 32)):
        v = words[k]
        if 0x00010000 <= v <= 0x7FFFFFFF:
            oops.append(v)

    return oops


def walk_oop_graph_for_match(
    start_addrs: list[int],
    matcher: Callable[[bytes], Optional[str]],
    read_obj_cached: Callable[[int, int], Optional[bytes]],
    oop_cfg: CompressedOopConfig,
    region_idx: RegionAddressIndex,
    max_hops: int = 8,
    max_nodes: int = 256,
) -> Optional[str]:
    visited: set[int] = set()
    queue: list[tuple[int, int]] = []

    for sa in start_addrs:
        if sa > 0 and sa not in visited:
            visited.add(sa)
            queue.append((sa, 0))

    q_idx = 0
    while q_idx < len(queue) and len(visited) <= max_nodes:
        addr, depth = queue[q_idx]
        q_idx += 1
        if not region_idx.contains(addr, 24):
            continue

        obj_bytes = read_obj_cached(addr, 256)
        if not obj_bytes or len(obj_bytes) < 16:
            continue

        hit = matcher(obj_bytes)
        if hit is not None:
            return hit

        if depth >= max_hops:
            continue

        for oop in _extract_object_oop_fields(obj_bytes):
            child_addr = oop_cfg.oop_to_addr(oop)
            if child_addr <= 0 or child_addr in visited:
                continue
            if not region_idx.contains(child_addr, 24):
                continue
            visited.add(child_addr)
            queue.append((child_addr, depth + 1))

    return None


# --- Parallel Worker: Single-Pass Chunk Scanner ---


def _is_valid_player_box(vals: tuple[float, ...]) -> bool:
    min_x, min_y, min_z, max_x, max_y, max_z = vals
    if not all(math.isfinite(v) for v in vals):
        return False
    if not (COORD_MIN <= min_x <= COORD_MAX and COORD_MIN <= max_x <= COORD_MAX):
        return False
    if not (COORD_MIN <= min_z <= COORD_MAX and COORD_MIN <= max_z <= COORD_MAX):
        return False
    if not (PLAYER_BOX_MIN_Y <= min_y <= PLAYER_BOX_MAX_Y and PLAYER_BOX_MIN_Y <= max_y <= PLAYER_BOX_MAX_Y):
        return False

    dx = max_x - min_x
    dy = max_y - min_y
    dz = max_z - min_z
    if abs(dx - PLAYER_BOX_WIDTH_F32) >= 0.005 or abs(dz - PLAYER_BOX_WIDTH_F32) >= 0.005:
        return False
    return any(abs(dy - h) < 0.015 for h in PLAYER_HEIGHTS)


def _find_spawner_strings_in_chunk(
    chunk_idx: int, chunk_addr: int, buf: bytes
) -> list[_SpawnerStringHit]:
    """Step 3A: C-speed literal scan for minecraft:blaze and minecraft:silverfish only."""
    hits: list[_SpawnerStringHit] = []
    seen_offsets: set[int] = set()
    for pat, mob_name in TARGET_SPAWNER_MOBS:
        pat_len = len(pat)
        pos = 0
        while True:
            idx = buf.find(pat, pos)
            if idx == -1:
                break
            pos = idx + pat_len
            if idx in seen_offsets:
                continue
            # Ensure we didn't match a longer identifier suffix like minecraft:blaze_powder
            after_pos = idx + pat_len
            if after_pos < len(buf):
                if pat_len <= 20:  # ASCII/Latin-1
                    ch = buf[after_pos]
                    if 97 <= ch <= 122 or 48 <= ch <= 57 or ch in (95, 47):
                        continue
                elif after_pos + 1 < len(buf) and buf[after_pos + 1] == 0:  # UTF-16LE
                    ch = buf[after_pos]
                    if 97 <= ch <= 122 or 48 <= ch <= 57 or ch in (95, 47):
                        continue
            seen_offsets.add(idx)
            hits.append(
                _SpawnerStringHit(
                    chunk_idx=chunk_idx,
                    hit_addr=chunk_addr + idx,
                    mob_type=mob_name,
                )
            )
    return hits


def _match_structure_hits_in_bytes(window: bytes, center_rel: int = 0) -> tuple[tuple[int, str], ...]:
    hits: list[tuple[int, str]] = []
    for m in LOCAL_ASCII_STRUCT_RE.finditer(window):
        sid = m.group(1).decode("ascii", errors="ignore")
        if sid in STRUCTURE_DISPLAY_NAMES:
            hits.append((abs(m.start() - center_rel), STRUCTURE_DISPLAY_NAMES[sid]))

    for m in LOCAL_UTF16_STRUCT_RE.finditer(window):
        sid = m.group(1).decode("utf-16-le", errors="ignore")
        if sid in STRUCTURE_DISPLAY_NAMES:
            hits.append((abs(m.start() - center_rel), STRUCTURE_DISPLAY_NAMES[sid]))

    for m in LOCAL_ASCII_JIGSAW_RE.finditer(window):
        pref = m.group(1).decode("ascii", errors="ignore")
        if pref in JIGSAW_STRUCTURE_PREFIXES:
            hits.append((abs(m.start() - center_rel), JIGSAW_STRUCTURE_PREFIXES[pref]))

    for m in LOCAL_UTF16_JIGSAW_RE.finditer(window):
        pref = m.group(1).decode("utf-16-le", errors="ignore")
        if pref in JIGSAW_STRUCTURE_PREFIXES:
            hits.append((abs(m.start() - center_rel), JIGSAW_STRUCTURE_PREFIXES[pref]))

    if not hits:
        return ()
    hits.sort(key=lambda item: item[0])
    return tuple(hits)


def _scan_chunk_single_pass(
    chunk_idx: int,
    chunk_addr: int,
    buf: bytes,
    read_slice: Callable[[int, int], Optional[bytes]],
    need_player_scan: bool,
    cached_box_klass: Optional[int],
    cached_bb_klass: Optional[int],
) -> _ChunkScanResult:
    """Single-pass worker scanning one active chunk for Box, Blaze/Silverfish strings & BlockBox."""
    buf_len = len(buf)

    # 1. Player Boxes
    player_boxes: list[_PlayerBoxCand] = []
    if need_player_scan:
        seen_box_offs: set[int] = set()

        def _eval_box(hdr_off: int) -> None:
            box_off = hdr_off + 16
            if hdr_off < 0 or box_off + 48 > buf_len or box_off in seen_box_offs:
                return
            mark = struct.unpack_from("<Q", buf, hdr_off)[0]
            klass = struct.unpack_from("<I", buf, hdr_off + 8)[0]
            if not _is_valid_hotspot_header(mark, klass):
                return
            vals = struct.unpack_from("<6d", buf, box_off)
            if not _is_valid_player_box(vals):
                return
            cx = (vals[0] + vals[3]) * 0.5
            cy = vals[1]
            cz = (vals[2] + vals[5]) * 0.5
            if abs(cx) <= 0.5 and abs(cz) <= 0.5:
                return
            seen_box_offs.add(box_off)
            player_boxes.append(
                _PlayerBoxCand(
                    x=cx,
                    y=cy,
                    z=cz,
                    box_obj_addr=chunk_addr + hdr_off,
                    box_addr=chunk_addr + box_off,
                    klass_ptr=klass,
                )
            )

        if cached_box_klass is not None:
            packed_bk = struct.pack("<I", cached_box_klass)
            pos = 0
            while True:
                idx = buf.find(packed_bk, pos)
                if idx == -1:
                    break
                pos = idx + 1
                _eval_box(idx - 8)
        if not player_boxes:
            for regex in PLAYER_BOX_RES:
                for m in regex.finditer(buf):
                    _eval_box(m.start())

    # 2. String-first Mob Spawner candidates (strictly Blaze & Silverfish)
    spawner_hits = _find_spawner_strings_in_chunk(chunk_idx, chunk_addr, buf)

    # 3. BlockBoxes
    raw_blockboxes: list[_RawBlockBox] = []
    seen_bb_keys: set[tuple[int, int, int, int, int, int, int]] = set()

    def _inspect_bb(hdr_off: int) -> None:
        if hdr_off < 0 or hdr_off + 52 > buf_len:
            return
        mark = struct.unpack_from("<Q", buf, hdr_off)[0]
        klass = struct.unpack_from("<I", buf, hdr_off + 8)[0]
        if not _is_valid_hotspot_header(mark, klass):
            return
        if cached_bb_klass is not None and klass != cached_bb_klass:
            return
        if not _has_valid_next_object_at(buf, hdr_off + 40):
            return

        min_x, min_y, min_z, max_x, max_y, max_z = struct.unpack_from("<6i", buf, hdr_off + 12)
        if min_x == 0 and min_y == 0 and min_z == 0:
            return
        if not (COORD_MIN <= min_x < max_x <= COORD_MAX):
            return
        if not (Y_MIN <= min_y < max_y <= Y_MAX):
            return
        if not (COORD_MIN <= min_z < max_z <= COORD_MAX):
            return
        if not (
            4 <= (max_x - min_x) <= 320
            and 3 <= (max_y - min_y) <= 200
            and 4 <= (max_z - min_z) <= 320
        ):
            return

        key = (klass, min_x, min_y, min_z, max_x, max_y, max_z)
        if key in seen_bb_keys:
            return
        seen_bb_keys.add(key)

        bb_addr = chunk_addr + hdr_off
        sub_base, sub_buf = _get_sub_window(
            chunk_addr, buf, read_slice, bb_addr, STRUCTURE_OOP_RADIUS
        )
        if not sub_buf:
            return

        bb_rel = bb_addr - sub_base
        inl_start = max(0, bb_rel - STRUCTURE_INLINE_RADIUS)
        inl_end = min(len(sub_buf), bb_rel + STRUCTURE_INLINE_RADIUS)
        inline_hits = _match_structure_hits_in_bytes(
            sub_buf[inl_start:inl_end], bb_rel - inl_start
        )

        raw_blockboxes.append(
            _RawBlockBox(
                bb_addr=bb_addr,
                min_x=min_x,
                min_y=min_y,
                min_z=min_z,
                max_x=max_x,
                max_y=max_y,
                max_z=max_z,
                klass_ptr=klass,
                inline_hits=inline_hits,
                oop_buf_base=sub_base,
                oop_buf=sub_buf,
            )
        )

    if cached_bb_klass is not None:
        packed_bbk = struct.pack("<I", cached_bb_klass)
        pos = 0
        while True:
            idx = buf.find(packed_bbk, pos)
            if idx == -1:
                break
            pos = idx + 1
            _inspect_bb(idx - 8)
    else:
        for regex in BLOCKBOX_RES:
            for m in regex.finditer(buf):
                _inspect_bb(m.start())

    return _ChunkScanResult(
        chunk_idx=chunk_idx,
        player_boxes=player_boxes,
        spawner_hits=spawner_hits,
        raw_blockboxes=raw_blockboxes,
    )


# --- Player Detection (Twin-Box + Vec3d Scoring) & BlockPos Calibration ---


def _find_vec3d_matches_in_chunk(
    buf: bytes,
    targets: list[tuple[float, float, float]],
) -> set[int]:
    """Scan chunk for HotSpot Vec3d objects matching candidate (cx, cy, cz) within 1e-4."""
    buf_len = len(buf)
    matched_idx: set[int] = set()
    for regex in VEC3D_RES:
        for m in regex.finditer(buf):
            hdr_off = m.start()
            vec_off = hdr_off + 16
            if vec_off + 24 > buf_len:
                continue
            mark, klass = struct.unpack_from("<QI", buf, hdr_off)
            if not _is_valid_hotspot_header(mark, klass) or not _is_non_primitive_klass(klass):
                continue
            vx, vy, vz = struct.unpack_from("<3d", buf, vec_off)
            if not (math.isfinite(vx) and math.isfinite(vy) and math.isfinite(vz)):
                continue
            for idx, (cx, cy, cz) in enumerate(targets):
                if abs(vx - cx) <= 1e-4 and abs(vy - cy) <= 1e-4 and abs(vz - cz) <= 1e-4:
                    matched_idx.add(idx)
    return matched_idx


def _score_and_select_player(
    chunks: list[tuple[int, bytes]],
    cands: list[_PlayerBoxCand],
    workers: int,
) -> Optional[tuple[PlayerPosition, int]]:
    """Score candidate player Box centers directly without OOP hops:
    +100 Client+Server twin Box within 0.05m, +50 Vec3d match within 1e-4, higher addr tie-breaker.
    """
    if not cands:
        return None

    targets = [(c.x, c.y, c.z) for c in cands]

    # Parallel Vec3d match against candidate centers
    vec3d_matched: set[int] = set()
    if workers > 1 and len(chunks) > 1:
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = [pool.submit(_find_vec3d_matches_in_chunk, buf, targets) for _addr, buf in chunks]
            for f in futs:
                vec3d_matched.update(f.result())
    else:
        for _addr, buf in chunks:
            vec3d_matched.update(_find_vec3d_matches_in_chunk(buf, targets))

    best_rank: Optional[tuple[int, int]] = None
    best_cand: Optional[_PlayerBoxCand] = None

    for i, ci in enumerate(cands):
        # Twin check: another Box object at separate heap location within 0.05 blocks
        has_twin = any(
            j != i
            and cj.box_obj_addr != ci.box_obj_addr
            and math.sqrt((ci.x - cj.x) ** 2 + (ci.y - cj.y) ** 2 + (ci.z - cj.z) ** 2) <= 0.05
            for j, cj in enumerate(cands)
        )
        score = (100 if has_twin else 0) + (50 if i in vec3d_matched else 0)
        rank = (score, ci.box_obj_addr)
        if best_rank is None or rank > best_rank:
            best_rank = rank
            best_cand = ci

    if best_cand is None:
        return None

    return (
        PlayerPosition(
            x=best_cand.x,
            y=best_cand.y,
            z=best_cand.z,
            box_address=best_cand.box_addr,
        ),
        best_cand.klass_ptr,
    )


def _calibrate_blockpos_klass(
    chunks: list[tuple[int, bytes]],
    player: Optional[PlayerPosition],
) -> Optional[int]:
    """Calibrate BlockPos klass from objects within ±16 blocks of player (or fallback)."""
    if player is not None:
        bx, by, bz = math.floor(player.x), math.floor(player.y), math.floor(player.z)
        votes: Counter[int] = Counter()

        # 1. Exact player block (bx, by±1, bz) via C bytes.find
        patterns = [struct.pack("<iii", bx, y_try, bz) for y_try in (by, by - 1, by + 1)]
        for _chunk_addr, buf in chunks:
            for pat in patterns:
                pos = 0
                while True:
                    off = buf.find(pat, pos)
                    if off == -1:
                        break
                    pos = off + 1
                    hdr_off = off - 12
                    if hdr_off < 0:
                        continue
                    mark, klass = struct.unpack_from("<QI", buf, hdr_off)
                    if not _is_valid_hotspot_header(mark, klass) or not _is_non_primitive_klass(klass):
                        continue
                    if not _has_valid_next_object_at(buf, hdr_off + 24):
                        continue
                    votes[klass] += 1
        if votes:
            return votes.most_common(1)[0][0]

        # 2. ±16 blocks around (bx, by, bz)
        prefixes = {struct.pack("<i", bx + d)[1:] for d in (-16, 0, 16)}
        z_prefixes = {struct.pack("<i", bz + d)[1:] for d in (-16, 0, 16)}
        x_alt = b"(?:" + b"|".join(re.escape(p) for p in sorted(prefixes)) + b")"
        z_alt = b"(?:" + b"|".join(re.escape(p) for p in sorted(z_prefixes)) + b")"
        nearby_re = re.compile(
            re.escape(_MARK_LITERALS[0]) + rb".{3}[\x10-\x7f]." + x_alt + rb".\x00\x00\x00." + z_alt,
            re.DOTALL,
        )
        for _chunk_addr, buf in chunks:
            for m in nearby_re.finditer(buf):
                hdr_off = m.start()
                klass = struct.unpack_from("<I", buf, hdr_off + 8)[0]
                if not _is_non_primitive_klass(klass) or not _has_valid_next_object_at(buf, hdr_off + 24):
                    continue
                x, y, z = struct.unpack_from("<3i", buf, hdr_off + 12)
                if 1 <= y <= 254 and abs(x - bx) <= 16 and abs(y - by) <= 16 and abs(z - bz) <= 16:
                    if not ((y == 0 and z == 0) or (x == 0 and y == 0) or (x == 0 and z == 0)):
                        votes[klass] += 1
        if votes:
            return votes.most_common(1)[0][0]

    # 3. General fallback across valid non-array world coordinates
    fb_re = re.compile(
        re.escape(_MARK_LITERALS[0])
        + rb".{3}[\x10-\x7f].{3}[\x00\x01\xfe\xff].\x00\x00\x00.{3}[\x00\x01\xfe\xff]",
        re.DOTALL,
    )
    fb_votes: Counter[int] = Counter()
    for _chunk_addr, buf in chunks:
        for m in fb_re.finditer(buf):
            hdr_off = m.start()
            klass = struct.unpack_from("<I", buf, hdr_off + 8)[0]
            if not _is_non_primitive_klass(klass) or not _has_valid_next_object_at(buf, hdr_off + 24):
                continue
            x, y, z = struct.unpack_from("<3i", buf, hdr_off + 12)
            if abs(x) > 2 and abs(z) > 2 and 1 <= y <= 254:
                fb_votes[klass] += 1
    return fb_votes.most_common(1)[0][0] if fb_votes else None


def _extract_verified_blockpos_chunk(
    chunk_idx: int,
    chunk_addr: int,
    buf: bytes,
    bp_re: re.Pattern[bytes],
    bp_klass: int,
) -> list[_VerifiedBlockPos]:
    out: list[_VerifiedBlockPos] = []
    for m in bp_re.finditer(buf):
        hdr_off = m.start() - 8
        if hdr_off < 0:
            continue
        mark = struct.unpack_from("<Q", buf, hdr_off)[0]
        if not _is_valid_hotspot_header(mark, bp_klass):
            continue
        if not _has_valid_next_object_at(buf, hdr_off + 24):
            continue
        x, y, z = struct.unpack_from("<3i", buf, hdr_off + 12)
        if not is_sane_blockpos(x, y, z):
            continue
        out.append(
            _VerifiedBlockPos(
                x=x,
                y=y,
                z=z,
                pos_obj_addr=chunk_addr + hdr_off,
                chunk_idx=chunk_idx,
                hdr_off=hdr_off,
            )
        )
    return out


# --- Mob Spawners (Blaze & Silverfish Only) & Chests ---


def _has_spawner_verifier_in_window(win_buf: bytes) -> Optional[int]:
    """Verify spawner NBT strings OR (200, 800, 16) within a 64-byte window in +-8192B slice.
    Returns an anchor offset near the verified logic/NBT inside win_buf if matched.
    """
    for pat in SPAWNER_VERIFY_STRINGS:
        idx = win_buf.find(pat)
        if idx != -1:
            return idx

    win_len = len(win_buf)
    pos = 0
    while True:
        off = win_buf.find(PACKED_800, pos)
        if off == -1:
            break
        pos = off + 1
        # Check sliding 64-byte windows overlapping PACKED_800 for 200 and 16
        s = max(0, off - 60)
        e = min(win_len, off + 64)
        local = win_buf[s:e]
        if PACKED_200 in local and PACKED_16 in local:
            for base in range(s, max(s + 1, e - 63), 4):
                w = win_buf[base : base + 64]
                if PACKED_800 in w and PACKED_200 in w and PACKED_16 in w:
                    return off
    return None


def _scan_window_for_any_blockpos(
    win_start: int, win_buf: bytes
) -> list[_VerifiedBlockPos]:
    """Fallback BlockPos scan inside local +-16384B window when bp_klass wasn't calibrated."""
    found: list[_VerifiedBlockPos] = []
    win_len = len(win_buf)
    for m in LOCAL_MARK_RE.finditer(win_buf):
        hdr_off = m.start()
        if hdr_off + 36 > win_len:
            continue
        mark, klass = struct.unpack_from("<QI", win_buf, hdr_off)
        if not _is_valid_hotspot_header(mark, klass) or not _is_non_primitive_klass(klass):
            continue
        if not _has_valid_next_object_at(win_buf, hdr_off + 24):
            continue
        x, y, z = struct.unpack_from("<3i", win_buf, hdr_off + 12)
        if not is_sane_blockpos(x, y, z):
            continue
        found.append(
            _VerifiedBlockPos(
                x=x, y=y, z=z,
                pos_obj_addr=win_start + hdr_off,
                chunk_idx=0,
                hdr_off=hdr_off,
            )
        )
    return found


def _verify_and_bind_spawners(
    spawner_hits: list[_SpawnerStringHit],
    chunks: list[tuple[int, bytes]],
    read_slice: Callable[[int, int], Optional[bytes]],
    bp_by_bucket: dict[int, list[_VerifiedBlockPos]],
    oop_cfg: CompressedOopConfig,
    player: Optional[PlayerPosition],
) -> tuple[list[SpawnerResult], set[tuple[int, int, int]]]:
    """Verify each Blaze/Silverfish string hit (+-8192B verifier) and bind to BlockPos (+-16384B)."""
    raw_bound: list[tuple[_VerifiedBlockPos, str, bool, int]] = []

    for hit in spawner_hits:
        c_addr, buf = chunks[hit.chunk_idx]

        # 1. Verify within +-8,192 bytes (NBT strings or 200/800/16 constants)
        v_base, v_buf = _get_sub_window(
            c_addr, buf, read_slice, hit.hit_addr, SPAWNER_VERIFY_RADIUS
        )
        if not v_buf:
            continue
        anchor_rel = _has_spawner_verifier_in_window(v_buf)
        if anchor_rel is None:
            continue
        anchor_addr = v_base + anchor_rel

        # 2. Search +-16,384 bytes for matching BlockPos (prefer calibrated bp_klass)
        bp_base, bp_buf = _get_sub_window(
            c_addr, buf, read_slice, hit.hit_addr, SPAWNER_BLOCKPOS_RADIUS
        )
        if not bp_buf:
            continue

        center_bucket = hit.hit_addr // SPAWNER_SEARCH_RADIUS
        bucket_span = (SPAWNER_BLOCKPOS_RADIUS // SPAWNER_SEARCH_RADIUS) + 1
        nearby_bps: list[_VerifiedBlockPos] = []
        for b_idx in range(center_bucket - bucket_span, center_bucket + bucket_span + 1):
            for bp in bp_by_bucket.get(b_idx, ()):
                if abs(bp.pos_obj_addr - hit.hit_addr) <= SPAWNER_BLOCKPOS_RADIUS:
                    nearby_bps.append(bp)

        if not nearby_bps:
            nearby_bps = _scan_window_for_any_blockpos(bp_base, bp_buf)
        if not nearby_bps:
            continue

        # Prefer BlockPos OOP-referenced alongside the nearby verifier window, else closest non-chest BlockPos
        chosen_bp: Optional[_VerifiedBlockPos] = None
        chosen_oop = False
        best_dist = 1 << 30

        for bp in nearby_bps:
            oop_pos = oop_cfg.addr_to_oop(bp.pos_obj_addr)
            if oop_pos is not None:
                packed_pos = struct.pack("<I", oop_pos)
                if packed_pos in bp_buf:
                    d = abs(bp.pos_obj_addr - anchor_addr)
                    if not chosen_oop or d < best_dist:
                        chosen_bp = bp
                        chosen_oop = True
                        best_dist = d

        if chosen_bp is None:
            non_chest_bps: list[tuple[int, _VerifiedBlockPos]] = []
            for bp in nearby_bps:
                rel = bp.pos_obj_addr - bp_base
                if 0 <= rel <= len(bp_buf):
                    local_w = bp_buf[max(0, rel - 1024) : min(len(bp_buf), rel + 1024)]
                    if ASCII_CHEST_PREFIX in local_w or UTF16_CHEST_PREFIX in local_w:
                        continue
                d = min(abs(bp.pos_obj_addr - anchor_addr), abs(bp.pos_obj_addr - hit.hit_addr))
                non_chest_bps.append((d, bp))
            if non_chest_bps:
                non_chest_bps.sort(key=lambda item: item[0])
                chosen_bp = non_chest_bps[0][1]
                best_dist = non_chest_bps[0][0]

        if chosen_bp is not None:
            raw_bound.append((chosen_bp, hit.mob_type, chosen_oop, best_dist))

    # Deduplicate exact and within 4 blocks (abs(dx)<=4, abs(dy)<=4, abs(dz)<=4)
    raw_bound.sort(key=lambda item: (not item[2], item[3]))
    kept: list[tuple[_VerifiedBlockPos, str]] = []
    for bp, mob, _is_oop, _dist in raw_bound:
        if any(
            mob == kmob
            and abs(bp.x - kbp.x) <= 4
            and abs(bp.y - kbp.y) <= 4
            and abs(bp.z - kbp.z) <= 4
            for kbp, kmob in kept
        ):
            continue
        kept.append((bp, mob))

    coords = {(bp.x, bp.y, bp.z) for bp, _m in kept}
    results: list[SpawnerResult] = []
    for bp, mob in kept:
        horiz, d_s, v_s, dir_s = _vector_or_blank(player, bp.x + 0.5, float(bp.y), bp.z + 0.5)
        results.append(
            SpawnerResult(
                mob_type=mob,
                x=bp.x,
                y=bp.y,
                z=bp.z,
                horiz_dist=horiz,
                dist_str=d_s,
                vert_str=v_s,
                dir_str=dir_s,
            )
        )
    results.sort(key=lambda s: (s.horiz_dist if s.horiz_dist is not None else float("inf"), s.x, s.y, s.z))
    return results, coords


def _format_loot_name(raw_loot: str) -> str:
    leaf = raw_loot.split("/")[-1]
    if leaf in LOOT_TABLE_NAMES:
        return LOOT_TABLE_NAMES[leaf]
    if raw_loot.startswith("village/"):
        return "Village Loot"
    return leaf.replace("_", " ").title() + " Loot"


def _match_chest_loot_in_bytes(window: bytes, center_rel: int = 0) -> Optional[str]:
    hits: list[tuple[int, str]] = []
    for m in ASCII_CHEST_LOOT_RE.finditer(window):
        loot = m.group(1).decode("ascii", errors="ignore").rstrip("/")
        hits.append((abs(m.start() - center_rel), _format_loot_name(loot)))

    for m in UTF16_CHEST_LOOT_RE.finditer(window):
        loot = m.group(1).decode("utf-16-le", errors="ignore").rstrip("/")
        hits.append((abs(m.start() - center_rel), _format_loot_name(loot)))

    if not hits:
        return None
    hits.sort(key=lambda item: item[0])
    return hits[0][1]


def _has_chest_lid_or_arr27_in_slice(window: bytes) -> bool:
    pos = 0
    while True:
        idx = window.find(PACKED_27, pos)
        if idx == -1:
            break
        pos = idx + 1
        hdr_off = idx - 12
        if hdr_off >= 0:
            mark, klass = struct.unpack_from("<QI", window, hdr_off)
            if _is_valid_hotspot_header(mark, klass):
                return True

    n_words = len(window) // 4
    if n_words >= 4:
        floats = struct.unpack_from(f"<{n_words}f", window)
        ints = struct.unpack_from(f"<{n_words}i", window)
        for i in range(n_words - 2):
            f1, f2 = floats[i], floats[i + 1]
            if not (math.isfinite(f1) and math.isfinite(f2)):
                continue
            if (0.01 <= f1 <= 1.0 and 0.0 <= f2 <= 1.0) or (
                f1 == 0.0 and f2 == 0.0 and 0 <= ints[i + 2] <= 32
            ):
                for back in range(12, 65, 4):
                    if i * 4 - back >= 0:
                        m, k = struct.unpack_from("<QI", window, i * 4 - back)
                        if _is_valid_hotspot_header(m, k):
                            return True
    return False


def _classify_chests_from_verified_blockpos(
    verified_bps: list[_VerifiedBlockPos],
    chunks: list[tuple[int, bytes]],
    spawner_coords: set[tuple[int, int, int]],
    read_obj_cached: Callable[[int, int], Optional[bytes]],
    oop_cfg: CompressedOopConfig,
    region_idx: RegionAddressIndex,
    player: Optional[PlayerPosition],
) -> list[ChestResult]:
    raw_chests: list[_ChestCand] = []

    for bp in verified_bps:
        if (bp.x, bp.y, bp.z) in spawner_coords:
            continue

        chunk_addr, buf = chunks[bp.chunk_idx]
        buf_len = len(buf)
        oop_pos = oop_cfg.addr_to_oop(bp.pos_obj_addr)

        be_addr: Optional[int] = None
        be_window: bytes = b""
        if oop_pos is not None:
            packed_oop = struct.pack("<I", oop_pos)
            s_start = max(0, bp.hdr_off - 65_536)
            s_end = min(buf_len, bp.hdr_off + 65_536)
            pos = s_start
            while True:
                ref_off = buf.find(packed_oop, pos, s_end)
                if ref_off == -1:
                    break
                pos = ref_off + 1
                for back in range(12, 68, 4):
                    h_off = ref_off - back
                    if h_off < 0:
                        break
                    m, k = struct.unpack_from("<QI", buf, h_off)
                    if _is_valid_hotspot_header(m, k):
                        be_addr = chunk_addr + h_off
                        be_window = buf[h_off : min(buf_len, h_off + 160)]
                        break
                if be_addr is not None:
                    break

        fb_start = max(0, bp.hdr_off - LOOT_FALLBACK_RADIUS)
        fb_end = min(buf_len, bp.hdr_off + LOOT_FALLBACK_RADIUS)
        local_win = buf[fb_start:fb_end]

        loot_name: Optional[str] = None
        if be_addr is not None:
            loot_name = walk_oop_graph_for_match(
                [be_addr],
                lambda b: _match_chest_loot_in_bytes(b, 0),
                read_obj_cached,
                oop_cfg,
                region_idx,
                max_hops=4,
                max_nodes=64,
            )

        if loot_name is None:
            loot_name = _match_chest_loot_in_bytes(local_win, bp.hdr_off - fb_start)

        is_chest_entity = False
        if loot_name is not None:
            is_chest_entity = True
        elif be_addr is not None:
            has_arr27_oop = (
                walk_oop_graph_for_match(
                    [be_addr],
                    lambda b: "27"
                    if (len(b) >= 16 and struct.unpack_from("<I", b, 12)[0] == 27)
                    else None,
                    read_obj_cached,
                    oop_cfg,
                    region_idx,
                    max_hops=2,
                    max_nodes=24,
                )
                is not None
            )
            if has_arr27_oop or _has_chest_lid_or_arr27_in_slice(be_window) or _has_chest_lid_or_arr27_in_slice(local_win):
                is_chest_entity = True

        if not is_chest_entity:
            continue

        if loot_name is not None:
            raw_chests.append(_ChestCand(x=bp.x, y=bp.y, z=bp.z, label=loot_name, is_loot=True))
        else:
            raw_chests.append(
                _ChestCand(x=bp.x, y=bp.y, z=bp.z, label="Chest (Opened / Placed)", is_loot=False)
            )

    deduped: dict[tuple[int, int, int], _ChestCand] = {}
    for c in raw_chests:
        key = (c.x, c.y, c.z)
        prev = deduped.get(key)
        if prev is None or (c.is_loot and not prev.is_loot):
            deduped[key] = c

    items = sorted(deduped.values(), key=lambda c: (c.y, c.x, c.z))
    used = [False] * len(items)
    results: list[ChestResult] = []

    for i, a in enumerate(items):
        if used[i]:
            continue
        partner_idx: Optional[int] = None
        for j in range(i + 1, len(items)):
            if used[j]:
                continue
            b = items[j]
            if b.y != a.y:
                if b.y > a.y:
                    break
                continue
            if abs(a.x - b.x) + abs(a.z - b.z) == 1:
                partner_idx = j
                break

        if partner_idx is not None:
            used[i] = True
            used[partner_idx] = True
            b = items[partner_idx]
            mx = (a.x + b.x) / 2.0
            mz = (a.z + b.z) / 2.0
            is_loot = a.is_loot or b.is_loot
            if a.is_loot:
                label = f"Double {a.label}"
            elif b.is_loot:
                label = f"Double {b.label}"
            else:
                label = "Double Chest"
            horiz, d_s, v_s, dir_s = _vector_or_blank(player, mx + 0.5, float(a.y), mz + 0.5)
            results.append(
                ChestResult(
                    label=label,
                    is_loot=is_loot,
                    x=mx,
                    y=a.y,
                    z=mz,
                    horiz_dist=horiz,
                    dist_str=d_s,
                    vert_str=v_s,
                    dir_str=dir_s,
                )
            )
        else:
            used[i] = True
            horiz, d_s, v_s, dir_s = _vector_or_blank(player, a.x + 0.5, float(a.y), a.z + 0.5)
            results.append(
                ChestResult(
                    label=a.label,
                    is_loot=a.is_loot,
                    x=float(a.x),
                    y=a.y,
                    z=float(a.z),
                    horiz_dist=horiz,
                    dist_str=d_s,
                    vert_str=v_s,
                    dir_str=dir_s,
                )
            )

    results.sort(
        key=lambda c: (
            c.horiz_dist if c.horiz_dist is not None else float("inf"),
            c.x,
            c.y,
            c.z,
        )
    )
    return results


# --- Structures: Cluster-First + Footprint Sanity + Volume-Weighted Centroid ---


def _find_parent_start_objects(
    rb: _RawBlockBox,
    oop_cfg: CompressedOopConfig,
) -> tuple[list[int], list[int]]:
    bb_oop = oop_cfg.addr_to_oop(rb.bb_addr)
    if bb_oop is None:
        return [], []

    packed_oop = struct.pack("<I", bb_oop)
    sub_buf = rb.oop_buf
    buf_len = len(sub_buf)
    parents: list[int] = []
    siblings: list[int] = []
    pos = 0

    while True:
        ref_off = sub_buf.find(packed_oop, pos)
        if ref_off == -1:
            break
        pos = ref_off + 1

        hdr_search_start = max(0, ref_off - 64)
        for m in LOCAL_MARK_RE.finditer(sub_buf, hdr_search_start, ref_off):
            hdr_off = m.start()
            if hdr_off + 20 > buf_len or (hdr_off & 3) != 0:
                continue
            klass = struct.unpack_from("<I", sub_buf, hdr_off + 8)[0]
            if not _is_valid_hotspot_header(struct.unpack_from("<Q", sub_buf, hdr_off)[0], klass):
                continue

            parents.append(rb.oop_buf_base + hdr_off)
            f_start = hdr_off + 12
            f_end = min(buf_len - 4, hdr_off + 96)
            for f_off in range(f_start, f_end, 4):
                if f_off == ref_off:
                    continue
                v = struct.unpack_from("<I", sub_buf, f_off)[0]
                if 0x00010000 <= v <= 0x7FFFFFFF:
                    siblings.append(v)

    return parents, siblings


FORBIDDEN_SMALL_STRUCTS = frozenset(
    {"Pillager Outpost", "Village", "Stronghold", "Nether Fortress", "Bastion Remnant"}
)
PREFERRED_SMALL_STRUCTS = frozenset(
    {"Ruined Portal", "Buried Treasure", "Igloo", "Witch Hut"}
)


def _select_cluster_structure_name(
    raw_hits: list[tuple[int, str]],
    span_x: int,
    span_z: int,
    has_oop: bool,
) -> Optional[str]:
    """Resolve structure name from candidate hits with <20x20m footprint sanity rules."""
    if not raw_hits:
        return "Structure (Unidentified)" if has_oop else None

    sorted_hits = sorted(raw_hits, key=lambda item: item[0])
    if span_x < 20 and span_z < 20:
        allowed = [h for h in sorted_hits if h[1] not in FORBIDDEN_SMALL_STRUCTS]
        if not allowed:
            return "Structure (Unidentified)" if has_oop else None
        preferred = [h for h in allowed if h[1] in PREFERRED_SMALL_STRUCTS]
        return preferred[0][1] if preferred else allowed[0][1]

    return sorted_hits[0][1]


def _compute_volume_centroid(pieces: list[_RawBlockBox]) -> tuple[int, int, int, int, int, int, int, int, int]:
    """Compute 3D-volume-weighted centroid and bounding extents."""
    total_w = 0
    wx_sum = 0.0
    wy_sum = 0.0
    wz_sum = 0.0
    min_x = min(p.min_x for p in pieces)
    min_y = min(p.min_y for p in pieces)
    min_z = min(p.min_z for p in pieces)
    max_x = max(p.max_x for p in pieces)
    max_y = max(p.max_y for p in pieces)
    max_z = max(p.max_z for p in pieces)

    for p in pieces:
        vol = max(1, (p.max_x - p.min_x) * (p.max_y - p.min_y) * (p.max_z - p.min_z))
        wx_sum += ((p.min_x + p.max_x) * 0.5) * vol
        wy_sum += ((p.min_y + p.max_y) * 0.5) * vol
        wz_sum += ((p.min_z + p.max_z) * 0.5) * vol
        total_w += vol

    cx = round(wx_sum / total_w)
    cy = round(wy_sum / total_w)
    cz = round(wz_sum / total_w)
    return cx, cy, cz, min_x, min_y, min_z, max_x, max_y, max_z


def _coalesce_structures(
    raw_boxes: list[_RawBlockBox],
    read_obj_cached: Callable[[int, int], Optional[bytes]],
    oop_cfg: CompressedOopConfig,
    region_idx: RegionAddressIndex,
    player: Optional[PlayerPosition],
) -> list[StructureResult]:
    """Cluster pieces <=48 blocks first (<=320x320m), apply footprint sanity, 3D volume centroid & 24m dedupe."""
    if not raw_boxes:
        return []

    parents_per_box: list[list[int]] = []
    oop_hits_per_box: list[list[tuple[int, str]]] = []
    for rb in raw_boxes:
        parents, _siblings = _find_parent_start_objects(rb, oop_cfg)
        parents_per_box.append(parents)
        extra_hits: list[tuple[int, str]] = []
        if not rb.inline_hits and parents:
            oop_name = walk_oop_graph_for_match(
                parents,
                lambda b: (_match_structure_hits_in_bytes(b, 0) or ((0, ""),))[0][1] or None,
                read_obj_cached,
                oop_cfg,
                region_idx,
                max_hops=5,
                max_nodes=128,
            )
            if oop_name is not None:
                extra_hits.append((0, oop_name))
        oop_hits_per_box.append(extra_hits)

    # 1. Cluster BlockBox pieces FIRST within 48 blocks (and/or shared parent), bounded by 320x320m
    clusters: list[dict[str, object]] = [
        {
            "pieces": [rb],
            "hits": list(rb.inline_hits) + oop_hits,
            "parents": set(parents),
            "min_x": rb.min_x,
            "min_y": rb.min_y,
            "min_z": rb.min_z,
            "max_x": rb.max_x,
            "max_y": rb.max_y,
            "max_z": rb.max_z,
        }
        for rb, parents, oop_hits in zip(raw_boxes, parents_per_box, oop_hits_per_box)
    ]

    def _can_cluster_merge(ci: dict[str, object], cj: dict[str, object], thresh: int, require_parent: bool) -> bool:
        if require_parent:
            pi: set[int] = ci["parents"]  # type: ignore[assignment]
            pj: set[int] = cj["parents"]  # type: ignore[assignment]
            if not (pi & pj):
                return False
        else:
            if not (
                int(ci["min_x"]) - thresh <= int(cj["max_x"])  # type: ignore[arg-type]
                and int(cj["min_x"]) - thresh <= int(ci["max_x"])  # type: ignore[arg-type]
                and int(ci["min_z"]) - thresh <= int(cj["max_z"])  # type: ignore[arg-type]
                and int(cj["min_z"]) - thresh <= int(ci["max_z"])  # type: ignore[arg-type]
            ):
                return False
        new_dx = max(int(ci["max_x"]), int(cj["max_x"])) - min(int(ci["min_x"]), int(cj["min_x"]))  # type: ignore[arg-type]
        new_dz = max(int(ci["max_z"]), int(cj["max_z"])) - min(int(ci["min_z"]), int(cj["min_z"]))  # type: ignore[arg-type]
        return new_dx <= 320 and new_dz <= 320

    def _merge_cluster(ci: dict[str, object], cj: dict[str, object]) -> None:
        ci["pieces"].extend(cj["pieces"])  # type: ignore[attr-defined]
        ci["hits"].extend(cj["hits"])  # type: ignore[attr-defined]
        ci["parents"].update(cj["parents"])  # type: ignore[attr-defined]
        ci["min_x"] = min(int(ci["min_x"]), int(cj["min_x"]))  # type: ignore[arg-type]
        ci["min_y"] = min(int(ci["min_y"]), int(cj["min_y"]))  # type: ignore[arg-type]
        ci["min_z"] = min(int(ci["min_z"]), int(cj["min_z"]))  # type: ignore[arg-type]
        ci["max_x"] = max(int(ci["max_x"]), int(cj["max_x"]))  # type: ignore[arg-type]
        ci["max_y"] = max(int(ci["max_y"]), int(cj["max_y"]))  # type: ignore[arg-type]
        ci["max_z"] = max(int(ci["max_z"]), int(cj["max_z"]))  # type: ignore[arg-type]

    for require_parent, thresh in ((True, 0), (False, 0), (False, 24), (False, 48)):
        changed = True
        while changed:
            changed = False
            i = 0
            while i < len(clusters):
                j = i + 1
                while j < len(clusters):
                    if _can_cluster_merge(clusters[i], clusters[j], thresh, require_parent):
                        _merge_cluster(clusters[i], clusters[j])
                        clusters.pop(j)
                        changed = True
                        continue
                    j += 1
                i += 1

    # 2. Resolve name (with <20x20m footprint sanity rules) and filter non-structure BlockBox noise
    named_clusters: list[dict[str, object]] = []
    for cl in clusters:
        span_x = int(cl["max_x"]) - int(cl["min_x"])  # type: ignore[arg-type]
        span_z = int(cl["max_z"]) - int(cl["min_z"])  # type: ignore[arg-type]
        has_oop = len(cl["parents"]) > 0  # type: ignore[arg-type]
        raw_hits: list[tuple[int, str]] = cl["hits"]  # type: ignore[assignment]
        resolved = _select_cluster_structure_name(raw_hits, span_x, span_z, has_oop)
        if resolved is None:
            continue
        pieces: list[_RawBlockBox] = cl["pieces"]  # type: ignore[assignment]
        cx, cy, cz, min_x, min_y, min_z, max_x, max_y, max_z = _compute_volume_centroid(pieces)
        named_clusters.append(
            {
                "name": resolved,
                "pieces": pieces,
                "hits": raw_hits,
                "has_oop": has_oop,
                "cx": cx,
                "cy": cy,
                "cz": cz,
                "min_x": min_x,
                "min_y": min_y,
                "min_z": min_z,
                "max_x": max_x,
                "max_y": max_y,
                "max_z": max_z,
            }
        )

    # 3. Final 24-block horizontal coordinate deduplication pass
    merged = True
    while merged:
        merged = False
        i = 0
        while i < len(named_clusters):
            ci = named_clusters[i]
            j = i + 1
            while j < len(named_clusters):
                cj = named_clusters[j]
                if math.hypot(int(ci["cx"]) - int(cj["cx"]), int(ci["cz"]) - int(cj["cz"])) <= 24.0:  # type: ignore[arg-type]
                    ci["pieces"].extend(cj["pieces"])  # type: ignore[attr-defined]
                    ci["hits"].extend(cj["hits"])  # type: ignore[attr-defined]
                    ci["has_oop"] = bool(ci["has_oop"]) or bool(cj["has_oop"])
                    pieces_all: list[_RawBlockBox] = ci["pieces"]  # type: ignore[assignment]
                    cx, cy, cz, min_x, min_y, min_z, max_x, max_y, max_z = _compute_volume_centroid(pieces_all)
                    ci["cx"], ci["cy"], ci["cz"] = cx, cy, cz
                    ci["min_x"], ci["min_y"], ci["min_z"] = min_x, min_y, min_z
                    ci["max_x"], ci["max_y"], ci["max_z"] = max_x, max_y, max_z
                    re_name = _select_cluster_structure_name(
                        ci["hits"],  # type: ignore[arg-type]
                        max_x - min_x,
                        max_z - min_z,
                        bool(ci["has_oop"]),
                    )
                    if re_name is not None:
                        ci["name"] = re_name
                    elif ci["name"] == "Structure (Unidentified)" and cj["name"] != "Structure (Unidentified)":
                        ci["name"] = cj["name"]
                    named_clusters.pop(j)
                    merged = True
                    continue
                j += 1
            i += 1

    results: list[StructureResult] = []
    for cl in named_clusters:
        cx, cy, cz = int(cl["cx"]), int(cl["cy"]), int(cl["cz"])  # type: ignore[arg-type]
        span_str = f"{int(cl['max_x']) - int(cl['min_x'])}×{int(cl['max_z']) - int(cl['min_z'])}m"  # type: ignore[arg-type]
        horiz, d_s, v_s, dir_s = _vector_or_blank(player, cx + 0.5, float(cy), cz + 0.5)
        results.append(
            StructureResult(
                structure_type=str(cl["name"]),
                center_x=cx,
                center_y=cy,
                center_z=cz,
                span_str=span_str,
                horiz_dist=horiz,
                dist_str=d_s,
                vert_str=v_s,
                dir_str=dir_s,
            )
        )

    results.sort(
        key=lambda s: (
            s.horiz_dist if s.horiz_dist is not None else float("inf"),
            s.structure_type,
        )
    )
    return results


# --- Unified Parallel Scan Orchestrator ---


def run_world_scan(
    chunks: list[tuple[int, bytes]],
    read_slice: Callable[[int, int], Optional[bytes]],
    spans: list[tuple[int, int]],
    pid: int,
    render_distance: int,
    max_render_blocks: int,
    cache: JvmKlassCache,
    trimmed_bytes: int = 0,
    override_player: Optional[tuple[float, float, float]] = None,
) -> ScanSnapshot:
    t0 = time.perf_counter()
    region_idx = RegionAddressIndex(spans)
    obj_cache: dict[int, Optional[bytes]] = {}
    obj_cache_lock = threading.Lock()

    def _read_obj_cached(addr: int, size: int = 256) -> Optional[bytes]:
        with obj_cache_lock:
            if addr in obj_cache:
                return obj_cache[addr]
        data = read_slice(addr, size)
        with obj_cache_lock:
            obj_cache[addr] = data
        return data

    # Always scan Box objects when override_player is not given so immutable Boxes don't freeze live tracking
    player_pos: Optional[PlayerPosition] = (
        PlayerPosition(*override_player) if override_player is not None else None
    )
    need_player_scan = player_pos is None
    known_bb_klass = cache.blockbox_klass
    workers = min(12, max(1, os.cpu_count() or 4), max(1, len(chunks)))

    # Parallel single-pass scan across all active non-zero chunks
    chunk_results: list[_ChunkScanResult] = []
    if workers > 1 and len(chunks) > 1:
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futures = [
                pool.submit(
                    _scan_chunk_single_pass,
                    c_idx,
                    c_addr,
                    buf,
                    read_slice,
                    need_player_scan,
                    cache.box_klass,
                    known_bb_klass,
                )
                for c_idx, (c_addr, buf) in enumerate(chunks)
            ]
            chunk_results = [f.result() for f in futures]
    else:
        chunk_results = [
            _scan_chunk_single_pass(
                c_idx,
                c_addr,
                buf,
                read_slice,
                need_player_scan,
                cache.box_klass,
                known_bb_klass,
            )
            for c_idx, (c_addr, buf) in enumerate(chunks)
        ]

    # Aggregate parallel chunk results
    player_box_cands: list[_PlayerBoxCand] = []
    all_spawner_hits: list[_SpawnerStringHit] = []
    raw_boxes: list[_RawBlockBox] = []
    for cr in chunk_results:
        player_box_cands.extend(cr.player_boxes)
        all_spawner_hits.extend(cr.spawner_hits)
        raw_boxes.extend(cr.raw_blockboxes)

    # 1. Step 1 — Detect Live Player Position (Twin-Box + Vec3d, zero OOP hops)
    if player_pos is None and player_box_cands:
        matched_p = _score_and_select_player(chunks, player_box_cands, workers)
        if matched_p is not None:
            player_pos, box_klass = matched_p
            cache.player_box_addr = player_pos.box_address
            cache.box_klass = box_klass

    oop_cfg = cache.oop_cfg
    if oop_cfg is None:
        oop_cfg = _default_oop_configs(region_idx)[0]
        cache.oop_cfg = oop_cfg

    # Calibrate BlockPos klass within +-16 blocks of player
    bp_klass = cache.blockpos_klass
    if bp_klass is None:
        bp_klass = _calibrate_blockpos_klass(chunks, player_pos)
        if bp_klass is not None:
            cache.blockpos_klass = bp_klass

    verified_bps: list[_VerifiedBlockPos] = []
    if bp_klass is not None:
        bp_re = re.compile(re.escape(struct.pack("<I", bp_klass)))
        if workers > 1 and len(chunks) > 1:
            with ThreadPoolExecutor(max_workers=workers) as pool:
                bp_futs = [
                    pool.submit(_extract_verified_blockpos_chunk, c_idx, c_addr, buf, bp_re, bp_klass)
                    for c_idx, (c_addr, buf) in enumerate(chunks)
                ]
                for f in bp_futs:
                    verified_bps.extend(f.result())
        else:
            for c_idx, (c_addr, buf) in enumerate(chunks):
                verified_bps.extend(
                    _extract_verified_blockpos_chunk(c_idx, c_addr, buf, bp_re, bp_klass)
                )

    bp_by_bucket: dict[int, list[_VerifiedBlockPos]] = defaultdict(list)
    for bp in verified_bps:
        bp_by_bucket[bp.pos_obj_addr // SPAWNER_SEARCH_RADIUS].append(bp)

    # 3A. Mob Spawners (Blaze & Silverfish Only)
    spawner_results, spawner_coords = _verify_and_bind_spawners(
        all_spawner_hits,
        chunks,
        read_slice,
        bp_by_bucket,
        oop_cfg,
        player_pos,
    )

    # 4. Chests & Loot Containers
    chest_results = (
        _classify_chests_from_verified_blockpos(
            verified_bps,
            chunks,
            spawner_coords,
            _read_obj_cached,
            oop_cfg,
            region_idx,
            player_pos,
        )
        if verified_bps
        else []
    )

    # 5. Structures (Dominant BlockBox klass + Median Piece Centroids)
    if known_bb_klass is None and raw_boxes:
        bb_counts = Counter(b.klass_ptr for b in raw_boxes)
        known_bb_klass = bb_counts.most_common(1)[0][0]
        cache.blockbox_klass = known_bb_klass
        # Re-extract aged Old-Gen BlockBoxes with newly calibrated bb_klass in parallel
        if workers > 1 and len(chunks) > 1:
            with ThreadPoolExecutor(max_workers=workers) as pool:
                bb_futs = [
                    pool.submit(
                        _scan_chunk_single_pass,
                        c_idx,
                        c_addr,
                        buf,
                        read_slice,
                        False,
                        None,
                        known_bb_klass,
                    )
                    for c_idx, (c_addr, buf) in enumerate(chunks)
                ]
                raw_boxes = [b for f in bb_futs for b in f.result().raw_blockboxes]
        else:
            raw_boxes = [
                b
                for c_idx, (c_addr, buf) in enumerate(chunks)
                for b in _scan_chunk_single_pass(
                    c_idx, c_addr, buf, read_slice, False, None, known_bb_klass
                ).raw_blockboxes
            ]

    dominant_boxes = (
        [b for b in raw_boxes if b.klass_ptr == known_bb_klass]
        if known_bb_klass is not None
        else []
    )
    structure_results = _coalesce_structures(
        dominant_boxes, _read_obj_cached, oop_cfg, region_idx, player_pos
    )

    if (
        player_pos is None
        and not spawner_results
        and not structure_results
        and not chest_results
    ):
        cache.invalidate_heuristics()

    elapsed = time.perf_counter() - t0
    return ScanSnapshot(
        pid=pid,
        player=player_pos,
        render_distance=render_distance,
        max_render_blocks=max_render_blocks,
        spawners=spawner_results,
        structures=structure_results,
        chests=chest_results,
        elapsed_sec=elapsed,
        timestamp_str=datetime.now().strftime("%H:%M:%S"),
        trimmed_mb=trimmed_bytes / (1024 * 1024),
    )


def _perform_live_scan(
    explicit_pid: Optional[int],
    cache: JvmKlassCache,
    override_xz: Optional[tuple[int, int]],
) -> ScanSnapshot:
    with open_minecraft_process(explicit_pid=explicit_pid) as (handle, info):
        if cache.pid != info.pid:
            cache.reset_for_pid(info.pid)
        if cache.game_dir is None:
            cache.game_dir = detect_game_dir(info.pid)

        # Always re-read options.txt fresh on every scan (< 0.2ms)
        rd_chunks, max_render_blocks = read_render_distance_from_dir(cache.game_dir)

        spans = collect_private_heap_spans(handle)
        active_chunks, trimmed_bytes = read_active_chunks_from_spans(handle, spans)
        override_player = (
            (float(override_xz[0]), 64.0, float(override_xz[1]))
            if override_xz is not None
            else None
        )
        return run_world_scan(
            chunks=active_chunks,
            read_slice=lambda addr, sz: read_process_bytes(handle, addr, sz),
            spans=spans,
            pid=info.pid,
            render_distance=rd_chunks,
            max_render_blocks=max_render_blocks,
            cache=cache,
            trimmed_bytes=trimmed_bytes,
            override_player=override_player,
        )


# --- Background Scan Worker ---


class ScanWorker:
    def __init__(
        self,
        explicit_pid: Optional[int],
        override_xz: Optional[tuple[int, int]],
    ) -> None:
        self._explicit_pid = explicit_pid
        self._override_xz = override_xz
        self._cache = JvmKlassCache()
        self._lock = threading.Lock()
        self._running = False
        self._started_at = 0.0
        self._has_new_result = False
        self._snapshot: Optional[ScanSnapshot] = None
        self._error: Optional[str] = None

    @property
    def is_running(self) -> bool:
        with self._lock:
            return self._running

    @property
    def elapsed_running(self) -> float:
        with self._lock:
            return (time.monotonic() - self._started_at) if self._running else 0.0

    def trigger(self) -> bool:
        with self._lock:
            if self._running:
                return False
            self._running = True
            self._started_at = time.monotonic()

        t = threading.Thread(target=self._run_once, daemon=True)
        t.start()
        return True

    def _run_once(self) -> None:
        snap: Optional[ScanSnapshot] = None
        err: Optional[str] = None
        try:
            snap = _perform_live_scan(self._explicit_pid, self._cache, self._override_xz)
        except Exception as exc:
            err = str(exc)
            self._cache.invalidate_heuristics()

        with self._lock:
            if snap is not None:
                self._snapshot = snap
            self._error = err
            self._running = False
            self._has_new_result = True

    def consume_result(self) -> Optional[tuple[Optional[ScanSnapshot], Optional[str]]]:
        with self._lock:
            if not self._has_new_result:
                return None
            self._has_new_result = False
            return self._snapshot, self._error


# --- Native Scrollable Rich Display ---


def _fmt_coord(val: float) -> str:
    if abs(val - round(val)) < 1e-6:
        return str(int(round(val)))
    return f"{val:.1f}"


def _clear_terminal_native() -> None:
    if os.name == "nt":
        os.system("cls")
    else:
        console.clear()


def _filter_by_range(
    snapshot: ScanSnapshot, render_only: bool, loot_only: bool
) -> tuple[list[SpawnerResult], list[StructureResult], list[ChestResult]]:
    limit = snapshot.max_render_blocks
    spawners = [
        s
        for s in snapshot.spawners
        if (not render_only or s.horiz_dist is None or s.horiz_dist <= limit)
    ]
    structures = [
        st
        for st in snapshot.structures
        if (not render_only or st.horiz_dist is None or st.horiz_dist <= limit)
    ]
    chests = [
        c
        for c in snapshot.chests
        if (not loot_only or c.is_loot)
        and (not render_only or c.horiz_dist is None or c.horiz_dist <= limit)
    ]
    return spawners, structures, chests


def render_dashboard(
    snapshot: Optional[ScanSnapshot],
    view_mode: str,
    render_only: bool,
    loot_only: bool,
    show_all_rows: bool,
    live_active: bool,
    error_msg: Optional[str] = None,
    show_controls: bool = True,
    clear_screen: bool = False,
) -> None:
    if clear_screen:
        _clear_terminal_native()

    term_lines = shutil.get_terminal_size((120, 35)).lines
    row_cap = None if show_all_rows else max(5, min(DEFAULT_ROW_CAP, term_lines - 12))

    view_label = view_mode.upper()
    range_label = "RENDER ONLY" if render_only else "ALL CACHED"
    chests_label = "LOOT ONLY" if loot_only else "ALL"

    if snapshot is None:
        line1 = "[bold cyan]Minecraft 1.16.1[/bold cyan] | Waiting for scan..."
        line2 = (
            f"Found: 0 Spawners • 0 Structures • 0 Chests   |   "
            f"View: {view_label}   |   Range: {range_label}   |   Chests: {chests_label}"
        )
        vis_sp: list[SpawnerResult] = []
        vis_st: list[StructureResult] = []
        vis_ch: list[ChestResult] = []
    else:
        vis_sp, vis_st, vis_ch = _filter_by_range(snapshot, render_only, loot_only)
        p_str = (
            f"({snapshot.player.x:.1f}, {snapshot.player.y:.1f}, {snapshot.player.z:.1f})"
            if snapshot.player is not None
            else "Detecting..."
        )
        ms = int(round(snapshot.elapsed_sec * 1000))
        line1 = (
            f"[bold cyan]Minecraft 1.16.1 (PID {snapshot.pid})[/bold cyan] | "
            f"[bold]Player:[/bold] {p_str} | "
            f"[bold]Render:[/bold] {snapshot.render_distance} chunks ({snapshot.max_render_blocks}m) | "
            f"[bold]Scan:[/bold] {ms}ms ({snapshot.timestamp_str})"
        )
        line2 = (
            f"[bold]Found:[/bold] [green]{len(vis_sp)}[/green] Spawners • "
            f"[magenta]{len(vis_st)}[/magenta] Structures • "
            f"[yellow]{len(vis_ch)}[/yellow] Chests   |   "
            f"[bold]View:[/bold] {view_label}   |   "
            f"[bold]Range:[/bold] {range_label}   |   "
            f"[bold]Chests:[/bold] {chests_label}"
        )

    line3 = (
        "[dim yellow]Singleplayer learning only — close before launching MCSR Ranked or multiplayer.[/dim yellow]"
    )
    console.print(Panel(f"{line1}\n{line2}\n{line3}", border_style="cyan", box=box.ROUNDED))

    if error_msg:
        console.print(Panel(f"[yellow]{error_msg}[/yellow]", border_style="yellow"))
    elif snapshot is not None:
        if view_mode in ("all", "spawners"):
            if vis_sp:
                shown_sp = vis_sp[:row_cap] if row_cap else vis_sp
                sp_table = Table(title="MOB SPAWNERS", box=box.SIMPLE_HEAVY, title_style="bold green")
                sp_table.add_column("#", justify="right", style="cyan")
                sp_table.add_column("Mob Type", style="bold magenta")
                sp_table.add_column("X", justify="right", style="bold green")
                sp_table.add_column("Y", justify="right", style="bold yellow")
                sp_table.add_column("Z", justify="right", style="bold green")
                sp_table.add_column("Distance", justify="right", style="bold cyan")
                sp_table.add_column("Vertical", justify="right")
                sp_table.add_column("Dir", justify="center", style="bold white")
                for idx, sp in enumerate(shown_sp, start=1):
                    sp_table.add_row(
                        str(idx), sp.mob_type, str(sp.x), str(sp.y), str(sp.z),
                        sp.dist_str, sp.vert_str, sp.dir_str,
                    )
                console.print(sp_table)
                if row_cap and len(vis_sp) > row_cap:
                    console.print(
                        f"[dim]  ... showing top {row_cap} of {len(vis_sp)} spawners (press [A] to show all)[/dim]"
                    )
            else:
                console.print(
                    Panel("[dim]MOB SPAWNERS: None loaded within active range.[/dim]", border_style="dim")
                )

        if view_mode in ("all", "structures"):
            if vis_st:
                shown_st = vis_st[:row_cap] if row_cap else vis_st
                st_table = Table(
                    title="STRUCTURES (CENTER)", box=box.SIMPLE_HEAVY, title_style="bold magenta"
                )
                st_table.add_column("#", justify="right", style="cyan")
                st_table.add_column("Structure", style="bold magenta")
                st_table.add_column("Center X", justify="right", style="bold green")
                st_table.add_column("Center Y", justify="right", style="bold yellow")
                st_table.add_column("Center Z", justify="right", style="bold green")
                st_table.add_column("Span", justify="right", style="dim")
                st_table.add_column("Distance", justify="right", style="bold cyan")
                st_table.add_column("Vertical", justify="right")
                st_table.add_column("Dir", justify="center", style="bold white")
                for idx, st in enumerate(shown_st, start=1):
                    st_table.add_row(
                        str(idx), st.structure_type, str(st.center_x), str(st.center_y),
                        str(st.center_z), st.span_str, st.dist_str, st.vert_str, st.dir_str,
                    )
                console.print(st_table)
                if row_cap and len(vis_st) > row_cap:
                    console.print(
                        f"[dim]  ... showing top {row_cap} of {len(vis_st)} structures (press [A] to show all)[/dim]"
                    )
            else:
                console.print(
                    Panel("[dim]STRUCTURES (CENTER): None loaded within active range.[/dim]", border_style="dim")
                )

        if view_mode in ("all", "chests"):
            if vis_ch:
                shown_ch = vis_ch[:row_cap] if row_cap else vis_ch
                ch_table = Table(title="CHESTS & LOOT", box=box.SIMPLE_HEAVY, title_style="bold yellow")
                ch_table.add_column("#", justify="right", style="cyan")
                ch_table.add_column("Container / Loot", style="bold yellow")
                ch_table.add_column("X", justify="right", style="bold green")
                ch_table.add_column("Y", justify="right", style="bold yellow")
                ch_table.add_column("Z", justify="right", style="bold green")
                ch_table.add_column("Distance", justify="right", style="bold cyan")
                ch_table.add_column("Vertical", justify="right")
                ch_table.add_column("Dir", justify="center", style="bold white")
                for idx, ch in enumerate(shown_ch, start=1):
                    ch_table.add_row(
                        str(idx), ch.label, _fmt_coord(ch.x), str(ch.y), _fmt_coord(ch.z),
                        ch.dist_str, ch.vert_str, ch.dir_str,
                    )
                console.print(ch_table)
                if row_cap and len(vis_ch) > row_cap:
                    console.print(
                        f"[dim]  ... showing top {row_cap} of {len(vis_ch)} chests (press [A] to show all)[/dim]"
                    )
            else:
                console.print(
                    Panel("[dim]CHESTS & LOOT: None loaded matching current filter.[/dim]", border_style="dim")
                )

    if show_controls:
        live_tag = "[bold green]ON (3s)[/bold green]" if live_active else "[dim]OFF[/dim]"
        cap_tag = "[bold green]ALL[/bold green]" if show_all_rows else f"[dim]TOP {DEFAULT_ROW_CAP}[/dim]"
        console.print(
            Text.from_markup(
                f"[bold][Enter][/bold] Rescan | "
                f"[bold][L][/bold] Live ({live_tag}) | "
                f"[bold][1][/bold] All [bold][2][/bold] Spawners [bold][3][/bold] Structs [bold][4][/bold] Chests | "
                f"[bold][R][/bold] Range | "
                f"[bold][F][/bold] Loot | "
                f"[bold][A][/bold] Rows ({cap_tag}) | "
                f"[bold][Q][/bold] Quit"
            )
        )


# --- Non-Blocking Interactive Loop ---


def run_interactive_radar(
    explicit_pid: Optional[int],
    override_xz: Optional[tuple[int, int]],
    start_live: bool,
    initial_view: str,
    initial_render_only: bool,
    initial_loot_only: bool,
) -> int:
    view_mode = initial_view
    render_only = initial_render_only
    loot_only = initial_loot_only
    show_all_rows = False
    live_active = start_live

    worker = ScanWorker(explicit_pid, override_xz)
    last_snapshot: Optional[ScanSnapshot] = None
    last_error: Optional[str] = None
    last_scan_done_at = 0.0
    status_printed = False

    can_poll_keys = os.name == "nt" and sys.stdin.isatty()
    view_keys = {"1": "all", "2": "spawners", "3": "structures", "4": "chests"}

    render_dashboard(
        None, view_mode, render_only, loot_only, show_all_rows, live_active,
        error_msg="Starting parallel private-heap scan...",
        clear_screen=True,
    )
    worker.trigger()

    try:
        while True:
            res = worker.consume_result()
            if res is not None:
                last_snapshot, last_error = res
                last_scan_done_at = time.monotonic()
                if status_printed:
                    sys.stdout.write("\r" + " " * 48 + "\r")
                    sys.stdout.flush()
                    status_printed = False
                render_dashboard(
                    last_snapshot, view_mode, render_only, loot_only, show_all_rows, live_active,
                    error_msg=last_error, clear_screen=True,
                )

            if worker.is_running:
                sys.stdout.write(f"\rScanning live heap... {worker.elapsed_running:.1f}s   ")
                sys.stdout.flush()
                status_printed = True
            elif live_active and (time.monotonic() - last_scan_done_at) >= LIVE_REFRESH_SECONDS:
                worker.trigger()

            if can_poll_keys and msvcrt.kbhit():
                ch = msvcrt.getwch()
                if ch in ("q", "Q", "\x03"):
                    if status_printed:
                        sys.stdout.write("\n")
                    return 0
                elif ch in ("\r", "\n"):
                    worker.trigger()
                elif ch in view_keys:
                    view_mode = view_keys[ch]
                    status_printed = False
                    render_dashboard(
                        last_snapshot, view_mode, render_only, loot_only, show_all_rows, live_active,
                        error_msg=last_error, clear_screen=True,
                    )
                elif ch in ("r", "R"):
                    render_only = not render_only
                    status_printed = False
                    render_dashboard(
                        last_snapshot, view_mode, render_only, loot_only, show_all_rows, live_active,
                        error_msg=last_error, clear_screen=True,
                    )
                elif ch in ("f", "F"):
                    loot_only = not loot_only
                    status_printed = False
                    render_dashboard(
                        last_snapshot, view_mode, render_only, loot_only, show_all_rows, live_active,
                        error_msg=last_error, clear_screen=True,
                    )
                elif ch in ("a", "A"):
                    show_all_rows = not show_all_rows
                    status_printed = False
                    render_dashboard(
                        last_snapshot, view_mode, render_only, loot_only, show_all_rows, live_active,
                        error_msg=last_error, clear_screen=True,
                    )
                elif ch in ("l", "L"):
                    live_active = not live_active
                    status_printed = False
                    render_dashboard(
                        last_snapshot, view_mode, render_only, loot_only, show_all_rows, live_active,
                        error_msg=last_error, clear_screen=True,
                    )
                    if live_active:
                        worker.trigger()

            time.sleep(0.05)
    except KeyboardInterrupt:
        if status_printed:
            sys.stdout.write("\n")
        return 0


# --- Comprehensive Offline Self-Test (< 1.5s) ---


def run_self_test() -> int:
    """Verify twin-Box+Vec3d player, RD*16 boundary, Blaze/Silverfish exclusive spawners,
    Ruined Portal <20x20m dedupe, Outpost volume-weighted center, chests & deadspace trimming (<1.5s).
    """
    try:
        mock_base = 0x20000000
        # 4 MB mock buffer: first 2 MB active random+objects, second 2 MB pure 0x00 deadspace!
        active_part = bytearray(os.urandom(2 * 1024 * 1024))
        dead_part = bytearray(2 * 1024 * 1024)
        buf = active_part + dead_part

        mark_valid = 0x0000000000000001
        mark_aged = 0x0000000000000019
        klass_box = 0x20105550
        klass_vec3d = 0x20106110
        klass_blockpos = 0x2011A4B0
        klass_blockbox = 0x2012B8C0
        klass_be = 0x20131110
        klass_arr = 0x20153330
        klass_next = 0x20188880

        def _oop(addr: int) -> int:
            return addr >> 3

        def _write_next_obj(off: int) -> None:
            struct.pack_into("<QI", buf, off, mark_valid, klass_next)

        # 1. Step 1 Player Detection:
        #    Decoy single Box (150.5, 64.0, -250.5) at higher address than twin, vs REAL Player
        #    with Client+Server Twin Boxes (+100) + Vec3d (+50) at (100.5, 64.0, -200.5)!
        #    Plus a tall 1.95F Zombie Box at (105.5, 64.0, -205.5) that must be ignored.
        px, py, pz = 100.5, 64.0, -200.5
        half_w = PLAYER_BOX_WIDTH_F32 * 0.5

        client_box = 0x010000
        struct.pack_into("<QII", buf, client_box, mark_valid, klass_box, 0)
        struct.pack_into("<6d", buf, client_box + 16, px - half_w, py, pz - half_w, px + half_w, py + 1.8, pz + half_w)

        server_box = 0x012000
        struct.pack_into("<QII", buf, server_box, mark_aged, klass_box, 0)
        struct.pack_into("<6d", buf, server_box + 16, px - half_w + 0.01, py, pz - half_w, px + half_w + 0.01, py + 1.8, pz + half_w)

        player_vec3d = 0x014000
        struct.pack_into("<QII", buf, player_vec3d, mark_valid, klass_vec3d, 0)
        struct.pack_into("<3d", buf, player_vec3d + 16, px, py, pz)

        decoy_single_box = 0x028000
        struct.pack_into("<QII", buf, decoy_single_box, mark_valid, klass_box, 0)
        struct.pack_into("<6d", buf, decoy_single_box + 16, 150.5 - half_w, 64.0, -250.5 - half_w, 150.5 + half_w, 65.8, -250.5 + half_w)

        zombie_box = 0x02A000
        struct.pack_into("<QII", buf, zombie_box, mark_valid, klass_box, 0)
        struct.pack_into("<6d", buf, zombie_box + 16, 105.5 - half_w, 64.0, -205.5 - half_w, 105.5 + half_w, 65.95, -205.5 + half_w)

        # 2. Player-anchored BlockPos at (100, 64, -201) + array noise traps
        player_bp = 0x030000
        struct.pack_into("<QI3i", buf, player_bp, mark_valid, klass_blockpos, 100, 64, -201)
        _write_next_obj(player_bp + 24)
        for idx, (ax, ay, az) in enumerate([(1, 97, 0), (16, 0, 0)]):
            off = 0x036000 + idx * 0x200
            struct.pack_into("<QI3i", buf, off, mark_valid, klass_blockpos, ax, ay, az)
            _write_next_obj(off + 24)

        # 3. Step 3A Spawners (Blaze & Silverfish ONLY):
        #    (a) Valid Blaze Spawner at (110, 30, -190) verified by SpawnData + (200, 800, 16)
        blaze_pos = 0x050000
        struct.pack_into("<QI3i", buf, blaze_pos, mark_valid, klass_blockpos, 110, 30, -190)
        _write_next_obj(blaze_pos + 24)
        blaze_be = 0x050200
        struct.pack_into("<QII", buf, blaze_be, mark_valid, klass_be, _oop(mock_base + blaze_pos))
        struct.pack_into("<6i", buf, blaze_be + 16, 20, 200, 800, 4, 6, 16)
        buf[0x050400 : 0x050400 + 15] = b"minecraft:blaze"
        buf[0x050440 : 0x050440 + 9] = b"SpawnData"

        #    (b) Valid Silverfish Spawner (UTF-16LE + SpawnPotentials) at (125, 22, -180)
        sf_pos = 0x058000
        struct.pack_into("<QI3i", buf, sf_pos, mark_valid, klass_blockpos, 125, 22, -180)
        _write_next_obj(sf_pos + 24)
        sf_be = 0x058100
        struct.pack_into("<QII", buf, sf_be, mark_valid, klass_be, _oop(mock_base + sf_pos))
        sf_id = "minecraft:silverfish".encode("utf-16-le")
        sf_pot = "SpawnPotentials".encode("utf-16-le")
        buf[0x058200 : 0x058200 + len(sf_id)] = sf_id
        buf[0x058260 : 0x058260 + len(sf_pot)] = sf_pot

        #    (c) Decoy Zombie Spawner at (108, 40, -195) -> MUST BE IGNORED
        zmb_pos = 0x060000
        struct.pack_into("<QI3i", buf, zmb_pos, mark_valid, klass_blockpos, 108, 40, -195)
        _write_next_obj(zmb_pos + 24)
        buf[0x060200 : 0x060200 + 26] = b"minecraft:zombie\x00SpawnData"
        struct.pack_into("<3i", buf, 0x060240, 200, 800, 16)

        #    (d) Loose non-spawner Blaze entity near a BlockPos -> MUST BE REJECTED (no verifier!)
        loose_bp = 0x068000
        struct.pack_into("<QI3i", buf, loose_bp, mark_valid, klass_blockpos, 118, 64, -188)
        _write_next_obj(loose_bp + 24)
        buf[0x068200 : 0x068200 + 15] = b"minecraft:blaze"

        # 4. Double Chest (Bastion Treasure) + Dungeon Loot Chest
        loot_str = b"minecraft:chests/bastion_treasure\x00"
        dc1_pos = 0x070000
        struct.pack_into("<QI3i", buf, dc1_pos, mark_valid, klass_blockpos, 104, 63, -205)
        _write_next_obj(dc1_pos + 24)
        dc1_arr = 0x070080
        struct.pack_into("<QIi", buf, dc1_arr, mark_valid, klass_arr, 27)
        dc1_be = 0x070100
        struct.pack_into("<QIII", buf, dc1_be, mark_valid, klass_be, _oop(mock_base + dc1_pos), _oop(mock_base + dc1_arr))
        buf[dc1_be + 48 : dc1_be + 48 + len(loot_str)] = loot_str

        dc2_pos = 0x072000
        struct.pack_into("<QI3i", buf, dc2_pos, mark_valid, klass_blockpos, 105, 63, -205)
        _write_next_obj(dc2_pos + 24)
        dc2_arr = 0x072080
        struct.pack_into("<QIi", buf, dc2_arr, mark_valid, klass_arr, 27)
        dc2_be = 0x072100
        struct.pack_into("<QIII", buf, dc2_be, mark_valid, klass_be, _oop(mock_base + dc2_pos), _oop(mock_base + dc2_arr))

        dng_pos = 0x078000
        struct.pack_into("<QI3i", buf, dng_pos, mark_valid, klass_blockpos, 112, 30, -190)
        _write_next_obj(dng_pos + 24)
        dng_arr = 0x078080
        struct.pack_into("<QIi", buf, dng_arr, mark_valid, klass_arr, 27)
        dng_be = 0x078100
        struct.pack_into("<QIII", buf, dng_be, mark_valid, klass_be, _oop(mock_base + dng_pos), _oop(mock_base + dng_arr))
        dng_loot = b"minecraft:chests/simple_dungeon\x00"
        buf[dng_be + 48 : dng_be + 48 + len(dng_loot)] = dng_loot

        # 5. Step 3B Structures:
        #    (a) Small <20x20m Ruined Portal cluster near noisy Pillager Outpost string:
        #        Two nearby 11x11m BlockBoxes at (180, 69, -532) -> must NOT split and must resolve
        #        as ONE "Ruined Portal" (forbidding Pillager Outpost for <20x20m footprint)!
        #        At RD=12 -> 192m from (100.5, -200.5), (180, -532) is ~341m away (in ALL CACHED).
        #        Let's place an in-range Ruined Portal at (180, 69, -210) AND test exact (180, 69, -532) at -532 or RD=12!
        #        Better: put TWO BlockBoxes around (180, 69, -220) (~82m, inside RD=12=192m) for Ruined Portal + Outpost noise,
        #        AND put another two BlockBoxes at (180, 69, -532) (~341m) to also verify 24m dedupe & cached >192m!
        rp_in1 = 0x090200
        rp_in2 = 0x090400
        struct.pack_into("<QI6i", buf, rp_in1, mark_aged, klass_blockbox, 174, 65, -226, 186, 73, -214)
        _write_next_obj(rp_in1 + 40)
        struct.pack_into("<QI6i", buf, rp_in2, mark_aged, klass_blockbox, 175, 65, -225, 185, 73, -215)
        _write_next_obj(rp_in2 + 40)
        buf[0x090300 : 0x090300 + 26] = b"minecraft:pillager_outpost"  # closer string, MUST BE FORBIDDEN (<20x20m)
        buf[0x090380 : 0x090380 + 23] = b"minecraft:ruined_portal"

        # (180, 69, -532) out-of-range (>192m for RD=12) deduplicated Ruined Portal
        rp_far1 = 0x094200
        rp_far2 = 0x094400
        struct.pack_into("<QI6i", buf, rp_far1, mark_aged, klass_blockbox, 174, 65, -538, 186, 73, -526)
        _write_next_obj(rp_far1 + 40)
        struct.pack_into("<QI6i", buf, rp_far2, mark_aged, klass_blockbox, 175, 65, -537, 185, 73, -527)
        _write_next_obj(rp_far2 + 40)
        buf[0x094300 : 0x094300 + 23] = b"minecraft:ruined_portal"

        #    (b) 3D-Volume-Weighted Pillager Outpost within RD=12 (192m):
        #        Main Watchtower: 24x30x24 = 17,280 m^3 centered at (40, 80, -200) -> spans (28, 65, -212)..(52, 95, -188)
        #        Small Tent:       4x4x4   =     64 m^3 centered at (78, 66, -200) -> spans (76, 64, -202)..(80, 68, -198)
        #        Volume-weighted centroid = ~40, 80, -200 (anchored at watchtower, NOT dragged to 59!).
        out_tower = 0x0B0200
        out_tent = 0x0B0400
        struct.pack_into("<QI6i", buf, out_tower, mark_aged, klass_blockbox, 28, 65, -212, 52, 95, -188)
        _write_next_obj(out_tower + 40)
        struct.pack_into("<QI6i", buf, out_tent, mark_aged, klass_blockbox, 76, 64, -202, 80, 68, -198)
        _write_next_obj(out_tent + 40)
        buf[0x0B0300 : 0x0B0300 + 26] = b"minecraft:pillager_outpost"

        #    (c) Out-of-render-distance Fortress right outside RD=12 boundary (192m):
        #        Player X=100.5, Z=-200.5 -> Fortress at (300, 60, -200) is 199.5m away (> 192m = 12*16, <= 208m!)
        fort_bb = 0x0C0200
        struct.pack_into("<QI6i", buf, fort_bb, mark_valid, klass_blockbox, 280, 48, -220, 320, 72, -180)
        _write_next_obj(fort_bb + 40)
        buf[0x0C0100 : 0x0C0100 + 18] = b"minecraft:fortress"

        raw_bytes = bytes(buf)
        spans = [(mock_base, len(raw_bytes))]
        active_chunks, trimmed_bytes = trim_zero_deadspace(mock_base, raw_bytes)
        assert trimmed_bytes == 2 * 1024 * 1024, f"Expected 2 MB deadspace trimmed, got {trimmed_bytes}"

        def _reader(addr: int, size: int) -> Optional[bytes]:
            start = addr - mock_base
            if start < 0 or start >= len(raw_bytes):
                return None
            return raw_bytes[start : start + size]

        cache = JvmKlassCache(pid=99999)
        snap = run_world_scan(
            chunks=active_chunks,
            read_slice=_reader,
            spans=spans,
            pid=99999,
            render_distance=12,
            max_render_blocks=12 * 16,  # Strict RD * 16 = 192m
            cache=cache,
            trimmed_bytes=trimmed_bytes,
        )

        assert snap.elapsed_sec < 1.5, f"Self-test scan too slow: {snap.elapsed_sec:.3f}s"
        assert snap.player is not None and abs(snap.player.x - 100.5) < 0.02 and abs(snap.player.z + 200.5) < 0.02, (
            f"Twin-Box + Vec3d player detection failed: got {snap.player}"
        )
        assert cache.blockpos_klass == klass_blockpos, f"BlockPos klass mismatch: {cache.blockpos_klass}"

        # Verify ONLY Blaze and Silverfish spawners (Zombie spawner + loose Blaze entity rejected!)
        assert [(s.mob_type, s.x, s.y, s.z) for s in snap.spawners] == [
            ("Blaze", 110, 30, -190),
            ("Silverfish", 125, 22, -180),
        ], f"Unexpected spawners: {snap.spawners}"

        all_sp, all_st, all_ch = _filter_by_range(snap, render_only=False, loot_only=False)
        ren_sp, ren_st, ren_ch = _filter_by_range(snap, render_only=True, loot_only=False)

        # Verify strict RD*16 = 192m boundary excludes 199.5m Fortress and 341m Ruined Portal
        assert len(ren_st) == 2 and len(all_st) == 4, (
            f"Expected 2 in-range and 4 total structures, got ren={ren_st}, all={all_st}"
        )
        outpost = next(s for s in ren_st if s.structure_type == "Pillager Outpost")
        assert outpost.center_x == 40 and outpost.center_y == 80 and outpost.center_z == -200, (
            f"Volume-weighted Outpost center expected (40, 80, -200), got {outpost}"
        )
        rp_in = next(s for s in ren_st if s.structure_type == "Ruined Portal")
        assert rp_in.center_x == 180 and rp_in.center_y == 69 and rp_in.center_z == -220, (
            f"Expected single deduplicated Ruined Portal at (180, 69, -220), got {rp_in}"
        )
        rp_far = [s for s in all_st if s.center_z == -532]
        assert len(rp_far) == 1 and rp_far[0].structure_type == "Ruined Portal", (
            f"Expected single deduplicated Ruined Portal at (180, 69, -532), got {rp_far}"
        )
        assert [(c.label, c.x, c.y, c.z) for c in ren_ch] == [
            ("Double Bastion Treasure", 104.5, 63, -205.0),
            ("Dungeon Loot", 112.0, 30, -190.0),
        ]

        render_dashboard(
            snap,
            view_mode="all",
            render_only=True,
            loot_only=False,
            show_all_rows=False,
            live_active=False,
            show_controls=False,
            clear_screen=False,
        )
        console.print(
            Panel(
                f"[bold green]SELF-TEST PASSED ({int(round(snap.elapsed_sec * 1000))}ms)[/bold green]\n"
                f"- Trimmed {snap.trimmed_mb:.1f} MB of 0x00 deadspace & scanned active chunks in parallel.\n"
                "- Step 1: Verified Client+Server Twin Box + Vec3d player lock over decoy & 1.95F Zombie.\n"
                "- Step 2: Enforced strict render_distance * 16 (192m) boundary.\n"
                "- Step 3A: Found Blaze & Silverfish spawners exclusively (Zombie & loose Blaze rejected).\n"
                "- Step 3B: Verified <20x20m Ruined Portal sanity, 24m dedupe & 3D volume Outpost centroid.",
                border_style="green",
            )
        )
        return 0
    except AssertionError as exc:
        console.print(Panel(f"[bold red]SELF-TEST FAILED:[/bold red] {exc}", border_style="red"))
        return 1
    except Exception as exc:
        console.print(Panel(f"[bold red]SELF-TEST ERROR:[/bold red] {exc}", border_style="red"))
        return 1


# --- CLI Entry Point ---


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Parallel, deadspace-trimmed live world radar for Minecraft 1.16.1."
    )
    mode_group = parser.add_mutually_exclusive_group()
    mode_group.add_argument(
        "--live",
        action="store_true",
        help="Start with Live Radar ON (rescans 3s after previous scan finishes).",
    )
    mode_group.add_argument(
        "--once",
        action="store_true",
        help="Run a single scan, print tables, and exit.",
    )
    mode_group.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline synthetic heap verification (< 1.5s) without Minecraft open.",
    )
    parser.add_argument(
        "--all-cached",
        action="store_true",
        help="Show cached structures/containers beyond render distance by default.",
    )
    parser.add_argument(
        "--loot-only",
        action="store_true",
        help="Filter Chests & Loot table to unopened loot chests only.",
    )
    parser.add_argument(
        "--view",
        choices=["all", "spawners", "structures", "chests"],
        default="all",
        help="Initial panel filter (default: all).",
    )
    parser.add_argument(
        "--coords",
        nargs=2,
        type=int,
        metavar=("X", "Z"),
        default=None,
        help="Optional player (X, Z) override if auto-detection is unavailable.",
    )
    parser.add_argument(
        "--pid",
        type=int,
        default=None,
        help="Optional explicit PID of javaw.exe.",
    )
    return parser


def main(argv: Optional[list[str]] = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    override_xz = (args.coords[0], args.coords[1]) if args.coords else None
    render_only = not args.all_cached

    if args.self_test:
        return run_self_test()

    if args.once:
        cache = JvmKlassCache()
        try:
            snap = _perform_live_scan(args.pid, cache, override_xz)
            render_dashboard(
                snap,
                view_mode=args.view,
                render_only=render_only,
                loot_only=args.loot_only,
                show_all_rows=False,
                live_active=False,
                show_controls=False,
                clear_screen=False,
            )
            return 0
        except Exception as exc:
            render_dashboard(
                None,
                view_mode=args.view,
                render_only=render_only,
                loot_only=args.loot_only,
                show_all_rows=False,
                live_active=False,
                error_msg=str(exc),
                show_controls=False,
                clear_screen=False,
            )
            return 1

    return run_interactive_radar(
        explicit_pid=args.pid,
        override_xz=override_xz,
        start_live=args.live,
        initial_view=args.view,
        initial_render_only=render_only,
        initial_loot_only=args.loot_only,
    )


if __name__ == "__main__":
    sys.exit(main())
