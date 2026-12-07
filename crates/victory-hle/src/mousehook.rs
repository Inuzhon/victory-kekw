//! Native 1:1 mouse camera aiming hook for Grand Theft Auto VI
//! (build 1.0.2.1; RVAs from the preferred base `0x140000000`), enabled by
//! default (`VICTORY_NATIVE_MOUSE=0` disables it).
//!
//! Hooks `look_pull_140e4e3d0` (`0x140e4e3d0`), the single unified consumer
//! that populates the `LookInputBlock` `(dHeading, dPitch)` radian deltas for
//! both consumer cameras (`camOrbitAimRigNode::Update` at `0x14420a0e0` and
//! `camFirstPersonOrFreeCam::Update` at `0x143220c70`). On return from
//! `0x140e4e3d0`, accumulated raw mouse deltas `(dx, dy)` are scaled by
//! sensitivity and the engine's own zoom/FOV scale (`[this + 0x30]`,
//! `[this + 0x34]`) and added directly into the output radian deltas
//! `[this + 0x00]` (`Heading`) and `[this + 0x04]` (`Pitch`).

#![allow(dead_code)] // switches used by the look/map paths behind their own gates

mod look;
mod map;
mod ui;
mod ecs;
mod install;

pub use install::*;

pub(crate) use look::*;
pub(crate) use map::*;
pub(crate) use ui::*;
pub(crate) use ecs::*;

use std::cell::RefCell;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use victory_loader::callhook::{self, Regs};

use crate::modules::gameinput;

const PREFERRED: usize = 0x1_4000_0000;
const LOOK_PULL: usize = 0x00e4_e3d0;
const LOOK_PULL_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];
/// Engine millisecond timestamp (`u32`) read by `look_pull_140e4e3d0` at `+0xe4e5fb`.
const ENGINE_TIME_MS: usize = 0x0abb_ef40;
/// UI / Frontend / Pause / Radial wheel globals (RVAs from preferred base `0x140000000`).
const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
const USER_PAUSE: usize = 0x0abb_e2e0;
const MENU_PAUSE: usize = 0x0abb_e2e1;
const SYS_PAUSE: usize = 0x0744_6278;
const EXTRA_PAUSE: usize = 0x0745_3ed0;
const UI_MODAL_MGR: usize = 0x09e2_4df8;
const LOCAL_PLAYER: usize = 0x0ab5_6e38;
const UI_HUD_MGR: usize = 0x0999_abd8;
const HUD_STD_STATE_VFN: usize = 0x04df_8430;

/// Entity & ECS globals for pure-memory vehicle/seat detection (v1.0.2.1, base `0x140000000`).
const ENTITY_TYPE_VEHICLE: u8 = 2; // pool[2] (`0x0abb_e7d0`), handle bits `0x0004_0000`
const ENTITY_TYPE_PED: u8 = 3; // pool[3] (`0x0abb_6918`), handle bits `0x0006_0000`
const INVALID_HANDLE_IDX: u32 = 0x0001_ffff;

/// `CVehicleModelInfo` (`[veh + 0x20]`) aircraft check (`0x140193530`, `0x14213bce0`, `0x14031a9bb`).
const MODEL_TYPE_MASK: u8 = 0x07;
const MODEL_TYPE_VEHICLE: u8 = 5; // `(u8 [model_info + 0x99] & 7) == 5` (`MI_TYPE_VEHICLE`)
const VEH_MODEL_TYPE_OFF: u64 = 0x1dc; // `u32` `eVehicleType`: 0=car, 1=plane, 2=quad, 5=heli, 6=blimp, 7=bike, 8=bicycle, 9..=11=boat, 12..=13=train
const VEH_TYPE_AIRCRAFT_MASK: u32 = 0x62; // `(1 << 1) | (1 << 5) | (1 << 6)`: plane, heli, blimp

/// `CPed` (`0x60000`) ECS component table (`0x144dd7540`, `0x144da10f0`).
const PED_COMP_STRIDE: usize = 0x0abb_eecc; // u32 stride per ped index
const PED_COMP_MAP: usize = 0x0abb_eed8; // *const u16 (0xffff = absent)
const PED_COMP_POOLS: usize = 0x0abb_eee8; // *const u8: +comp*16 = base ptr (u64), +comp*16+8 = elem size (u64)
const PED_COMP_VEH_ALT: usize = 0x46; // fallback seated vehicle ptr (`+0xdb2 & 1`, `+0xda0`)
const PED_COMP_VEHICLE: usize = 0x47; // primary ped-vehicle state (`+0x10 & 0x20`, `+0x898`)
const PED_IN_VEHICLE_BIT: u32 = 0x20;

/// `CPed::ms_pPool` (`0x144eb3809`) & `ENTITY_POOLS[3]` (`0x0abb_e7c0 + 3 * 8`) fallback.
const PED_POOL: usize = 0x0abb_6918;
const ENTITY_POOL_PED: usize = 0x0abb_e7d8;

/// Global per-entity-type ECS registry (`0x144eb3780`, inline table at `base + 0x0abb_f3b0`, stride `0x238`).
/// Offset `+0x77` holds the `CSeatComponent` slot index (`0xff` = absent); `seat_comp + 0x40` is `CSeatManager`.
const GLOBAL_COMP_REGISTRY: usize = 0x0abb_f3b0;
const GLOBAL_COMP_REG_STRIDE: usize = 0x238;
const VEH_SEAT_COMP_SLOT_OFF: usize = 0x77;

/// `camFollowAutoCenter::Update` call site (`0x1407c5ee1 -> 0x140b69900`).
const AUTO_CENTER_CALL_SITE: usize = 0x007c_5ee1;
const AUTO_CENTER_TARGET: usize = 0x00b6_9900;

/// Verified RAGE `joaat` HUD component hashes (`0x14012ac20`, `0x1427899c7`, `0x1427899e9`).
const HUD_QUICK_SELECT: u32 = 0x2c79_0e9c; // joaat("hud_quick_select"): Weapon / Equipment / Radio wheel
const HUD_PAUSE_MENU: u32 = 0x01c4_6ad2; // joaat("pause_menu")
const HUD_SHOP_MENU: u32 = 0x4ce0_2008; // joaat("shop_menu")

/// Interactive Map UI / InputHandler / MapCam globals & hooks (v1.0.2.1, base `0x140000000`).
const MAP_MGR: usize = 0x074f_c260;
const MAP_INPUT_HANDLER_VTABLE: usize = 0x061b_ae50;
const MAP_UPDATE_ENTRY: usize = 0x0232_2ea0;
const MAP_UPDATE_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const MAP_BIND_INPUT: usize = 0x0232_3df0;
const MAP_BIND_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x40];
const MAP_UNBIND_INPUT: usize = 0x0232_2a20;
const MAP_UNBIND_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x20];
const MAP_UNBIND_CHECK: [u8; 10] = [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x83, 0x79, 0x48, 0x00];
const MAP_DTOR_ENTRY: usize = 0x0232_2dc0;
const MAP_DTOR_PROLOGUE: [u8; 6] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28];
const MAP_GET_CAM_SITE: usize = 0x0232_2ec3;
const MAP_GET_CAM_TARGET: usize = 0x0232_4020;
const MAP_CENTER_CURSOR_SITE: usize = 0x0232_3392;
const MAP_ADD_TARGET_DELTA: usize = 0x022d_aac0;
const MAP_ADD_TARGET_DELTA_PROLOGUE: [u8; 5] = [0x56, 0x48, 0x83, 0xec, 0x60];
const MAP_ZOOM_STEP_PIVOT: usize = 0x022d_af20;
const MAP_ZOOM_STEP_PIVOT_PROLOGUE: [u8; 12] = [0x48, 0x83, 0xec, 0x28, 0x48, 0x83, 0xb9, 0xc0, 0x01, 0x00, 0x00, 0x00];
const MAP_SCREEN_NORM_TO_WORLD: usize = 0x022d_a8c0;
const MAP_SCREEN_NORM_TO_WORLD_PROLOGUE: [u8; 8] = [0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x89, 0xce];
const MAP_SET_INTERIOR_MODE: usize = 0x022d_a980;
const MAP_SET_INTERIOR_MODE_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48];
const MAP_ON_DRAG_POST: usize = 0x022c_9be0;
const MAP_ON_DRAG_POST_PROLOGUE: [u8; 8] = [0x56, 0x48, 0x83, 0xec, 0x40, 0xc4, 0xe2, 0x79];
const MAP_SET_CURSOR_NORM: usize = 0x0232_46d0;
const MAP_SET_CURSOR_NORM_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x50, 0xc5];
const MAP_INIT_CURSOR: usize = 0x0232_4060;
const MAP_INIT_CURSOR_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x48, 0x48, 0x89];
const MAP_SET_CURSOR_ACTIVE: usize = 0x0232_40c0;
const MAP_SET_CURSOR_ACTIVE_PROLOGUE: [u8; 8] = [0x48, 0x81, 0xc1, 0x59, 0x01, 0x00, 0x00, 0x45];
const MAP_MARK_PANNED: usize = 0x0232_4120;
const MAP_MARK_PANNED_PROLOGUE: [u8; 8] = [0x38, 0x91, 0x5b, 0x01, 0x00, 0x00, 0x75, 0x01];
const MAP_MGR_RESET_IDLE: usize = 0x022d_dfc0;
const MAP_MGR_RESET_IDLE_PROLOGUE: [u8; 8] = [0xc7, 0x81, 0xb8, 0x04, 0x00, 0x00, 0x00, 0x00];
const MAP_UPDATE_STALE_US: u64 = 250_000;

/// UI focus & hover hit-test RVAs & prologues (v1.0.2.1, base `0x140000000`).
const UI_SCREENS_LOOP: usize = 0x022b_f310;
const UI_SCREENS_LOOP_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];
const FWUI_GET_BOUNDS: usize = 0x0108_abf0;
const FWUI_GET_BOUNDS_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x40, 0x48];
const FWUI_IS_FOCUSABLE_1: usize = 0x0232_f250;
const FWUI_IS_FOCUSABLE_1_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
const FWUI_IS_FOCUSABLE_2: usize = 0x02a2_95f0;
const FWUI_IS_FOCUSABLE_2_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
const FWUI_DYN_LIST_WIDGET: usize = 0x008e_84e0;
const FWUI_DYN_LIST_WIDGET_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
const FWUI_LIST_ITEM_ID0: usize = 0x02a2_bc50;
const FWUI_LIST_ITEM_ID0_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x89, 0xd6];
const FWUI_CTRL_PROCESS_FOCUS: usize = 0x0232_e580;
const FWUI_CTRL_PROCESS_FOCUS_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57];
const FWUI_CTRL_SET_TARGET: usize = 0x0232_f300;
const FWUI_CTRL_SET_TARGET_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const FWUI_MGR_PROCESS_FOCUS: usize = 0x02a2_8670;
const FWUI_MGR_PROCESS_FOCUS_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];
const FWUI_MGR_SET_TARGET: usize = 0x02a2_8820;
const FWUI_MGR_SET_TARGET_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57];

static BASE: AtomicUsize = AtomicUsize::new(0);
static AFTER: AtomicUsize = AtomicUsize::new(0);
static AUTO_CENTER_AFTER: AtomicUsize = AtomicUsize::new(0);
static MAP_CAM_AFTER: AtomicUsize = AtomicUsize::new(0);
static LIVE_MAP_HANDLER: AtomicUsize = AtomicUsize::new(0);
static LIVE_MAP_CAM: AtomicUsize = AtomicUsize::new(0);
static LAST_MAP_UPDATE_US: AtomicU64 = AtomicU64::new(0);
static MAP_DRAG_HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
static MAP_ZOOM_HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
static MAP_HELPERS_OK: AtomicBool = AtomicBool::new(false);
static MAP_RAYCAST_OK: AtomicBool = AtomicBool::new(false);
static LOGGED_MAP_ACTIVE: AtomicBool = AtomicBool::new(false);
static LOGGED_MAP_DRAG: AtomicBool = AtomicBool::new(false);
static LOGGED_MAP_ZOOM: AtomicBool = AtomicBool::new(false);
static LAST_LOGGED_SEAT: AtomicU8 = AtomicU8::new(0);

static AUTO_CENTER_DISABLED: LazyLock<AtomicBool> =
    LazyLock::new(|| AtomicBool::new(env_auto_center_disabled()));

thread_local! {
    /// Active `look_pull` calls on this thread: `(real_ret, look_block_ptr)`.
    static LOOK_CALLS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
    /// Active `camFollowAutoCenter::Update` calls bypassed on this thread:
    /// `(real_ret, auto_center_ptr, cur_heading, cur_pitch)`.
    static AUTO_CENTER_CALLS: RefCell<Vec<(u64, u64, f32, f32)>> = const { RefCell::new(Vec::new()) };
    /// Active `MapInputHandler::Update -> get_map_cam` calls on this thread: `real_ret`.
    static MAP_CAM_CALLS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Player's current vehicle seat resolved from RAGE entity/ECS state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VehicleSeat {
    #[default]
    None,
    Driver,
    AircraftPilot,
    Passenger,
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Default)]
struct AlignedVec4([f32; 4]);

#[repr(C)]
#[derive(Clone, Copy)]
struct FwuiHitTarget {
    widget: u64,
    slot_idx: i32,
    sub_idx: i32,
    item_id0: i32,
    item_id1: i32,
}

impl FwuiHitTarget {
}

#[derive(Clone, Copy)]
pub(crate) enum HoverAction {
    CtrlWidget {
        root_ctrl: u64,
        widget: u64,
    },
    CtrlListItem {
        root_ctrl: u64,
        list_ctrl: u64,
        list_ctrl_widget: u64,
        id0: i32,
    },
    MgrWidget {
        root_mgr: u64,
        widget: u64,
    },
    MgrListItem {
        root_mgr: u64,
        list_mgr: u64,
        list_mgr_widget: u64,
        id0: i32,
    },
}

pub(crate) struct HoverBest {
    area: f32,
    action: HoverAction,
}

impl HoverBest {
}

#[cfg(test)]
mod tests;
