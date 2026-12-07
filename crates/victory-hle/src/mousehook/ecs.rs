use super::*;

/// Returns `true` when the F1 settings overlay is open, or when GTA 6 is on
/// a pause menu, map, frontend UI, modal UI, or startup screen before a
/// local player exists.
pub fn is_menu_or_paused() -> bool {
    if victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed) || is_map_active() {
        return true;
    }
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return false;
    }
    // SAFETY: `BASE` is non-zero only after matching `game_scarlett_master.exe`
    // 1.0.2.1's prologue; all RVAs lie within its mapped `.data` section.
    unsafe {
        if *((base + UI_FRONTEND_ACTIVE) as *const u8) != 0
            || *((base + USER_PAUSE) as *const u8) != 0
            || *((base + MENU_PAUSE) as *const u8) != 0
            || *((base + SYS_PAUSE) as *const u8) != 0
            || ((base + LOCAL_PLAYER) as *const u64).read_unaligned() == 0
        {
            return true;
        }
        let mgr = ((base + UI_HUD_MGR) as *const u64).read_unaligned();
        if ptr_ok(mgr) {
            let entries = ((mgr + 0x20) as *const u64).read_unaligned();
            let count = ((mgr + 0x28) as *const u16).read_unaligned() as usize;
            if (1..=4096).contains(&count) && ptr_ok(entries) {
                if hud_comp_visible(base, entries, count, HUD_PAUSE_MENU)
                    || hud_comp_visible(base, entries, count, HUD_SHOP_MENU)
                {
                    return true;
                }
                if hud_comp_visible(base, entries, count, HUD_QUICK_SELECT) {
                    return false;
                }
            }
        }
        if ((base + EXTRA_PAUSE) as *const u32).read_unaligned() != 0 {
            return true;
        }
        let modal_mgr = ((base + UI_MODAL_MGR) as *const u64).read_unaligned();
        if ptr_ok(modal_mgr) && ((modal_mgr + 0x14) as *const u32).read_unaligned() != 0 {
            return true;
        }
    }
    false
}

/// Resolves an entity's ECS component pointer from a `(stride, map, pools)` table.
///
/// Matches GTA 6 v1.0.2.1 (`0x144e63d10` / `0x14529f640` / `0x140adfb80` / `0x144fc0920`).
pub(crate) unsafe fn ecs_slot_ptr(
    ent_idx: usize,
    stride: usize,
    map: u64,
    pools: u64,
    comp_id: usize,
) -> Option<u64> {
    if ent_idx == INVALID_HANDLE_IDX as usize
        || !(1..=512).contains(&stride)
        || comp_id >= stride
        || !ptr_ok_u16(map)
        || !ptr_ok(pools)
    {
        return None;
    }
    // SAFETY: `map` and `pools` were validated with `ptr_ok_u16`/`ptr_ok`, and `comp_id < stride`.
    unsafe {
        let slot = (map as *const u16).add(ent_idx * stride + comp_id).read_unaligned();
        if slot == 0xffff {
            return None;
        }
        let pool_base = ((pools + (comp_id * 16) as u64) as *const u64).read_unaligned();
        let elem_size = ((pools + (comp_id * 16 + 8) as u64) as *const u64).read_unaligned();
        if !ptr_ok(pool_base) || !(1..=0x4_0000).contains(&elem_size) {
            return None;
        }
        let comp = pool_base.checked_add(u64::from(slot).checked_mul(elem_size)?)?;
        ptr_ok(comp).then_some(comp)
    }
}

pub(crate) unsafe fn typed_ecs_comp(
    base: usize,
    stride_rva: usize,
    map_rva: usize,
    pools_rva: usize,
    ent_handle: u32,
    expected_type_bits: u32,
    comp_id: usize,
) -> Option<u64> {
    if (ent_handle & 0x003e_0000) != expected_type_bits {
        return None;
    }
    let ent_idx = (ent_handle & INVALID_HANDLE_IDX) as usize;
    // SAFETY: `base` points to the mapped game image and the RVA triple points inside `.data`.
    unsafe {
        let stride = ((base + stride_rva) as *const u32).read_unaligned() as usize;
        let map = ((base + map_rva) as *const u64).read_unaligned();
        let pools = ((base + pools_rva) as *const u64).read_unaligned();
        ecs_slot_ptr(ent_idx, stride, map, pools, comp_id)
    }
}

pub(crate) unsafe fn ped_ecs_comp(base: usize, ped_handle: u32, comp_id: usize) -> Option<u64> {
    // SAFETY: caller ensures `base` points to the game image (or synthetic test arena).
    unsafe {
        typed_ecs_comp(
            base,
            PED_COMP_STRIDE,
            PED_COMP_MAP,
            PED_COMP_POOLS,
            ped_handle,
            0x0006_0000,
            comp_id,
        )
    }
}

pub(crate) unsafe fn ped_from_pool_ref(base: usize, ped_ref: u32) -> Option<u64> {
    let idx = ped_ref & INVALID_HANDLE_IDX;
    if idx == INVALID_HANDLE_IDX {
        return None;
    }
    // SAFETY: reads `CPed::ms_pPool` (`0x144eb3809`) or `ENTITY_POOLS[3]` guarded by `ptr_ok` & masks.
    unsafe {
        let mut pool = ((base + PED_POOL) as *const u64).read_unaligned();
        if !ptr_ok(pool) {
            pool = ((base + ENTITY_POOL_PED) as *const u64).read_unaligned();
        }
        if !ptr_ok(pool) {
            return None;
        }
        let storage = (pool as *const u64).read_unaligned();
        let elem_size = u64::from(((pool + 0x08) as *const u32).read_unaligned());
        let flags_ptr = ((pool + 0x28) as *const u64).read_unaligned();
        let occ_mask = ((pool + 0x30) as *const u32).read_unaligned();
        if !ptr_ok(storage)
            || !ptr_ok(flags_ptr)
            || occ_mask == 0
            || !(1..=0x4_0000).contains(&elem_size)
        {
            return None;
        }
        let flag = ((flags_ptr + u64::from(idx) * 4) as *const u32).read_unaligned();
        if (flag & occ_mask) != occ_mask || (flag & 0x07fe_0000) != (ped_ref & 0xfffe_0000) {
            return None;
        }
        let ped = storage.checked_add(u64::from(idx).checked_mul(elem_size)?)?;
        if ptr_ok(ped) && ((ped + 0x30) as *const u8).read() == ENTITY_TYPE_PED {
            Some(ped)
        } else {
            None
        }
    }
}

pub(crate) unsafe fn vehicle_ped_is_in(base: usize, local_player: u64, ped_handle: u32) -> Option<u64> {
    if !ptr_ok(local_player) {
        return None;
    }
    // SAFETY: verifies `local_player` entity type is `CPed` (3), then queries `0x47` (`0x144dd7540`,
    // `+0x10 & 0x20` + `+0x898`) with `0x46` (`0x144da10f0`, `+0xdb2 & 1` + `+0xda0`) fallback.
    unsafe {
        if ((local_player + 0x30) as *const u8).read() != ENTITY_TYPE_PED {
            return None;
        }
        if let Some(comp47) = ped_ecs_comp(base, ped_handle, PED_COMP_VEHICLE) {
            let flags = ((comp47 + 0x10) as *const u32).read_unaligned();
            let veh = ((comp47 + 0x898) as *const u64).read_unaligned();
            if (flags & PED_IN_VEHICLE_BIT) != 0
                && ptr_ok(veh)
                && ((veh + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE
            {
                return Some(veh);
            }
        }
        if let Some(comp46) = ped_ecs_comp(base, ped_handle, PED_COMP_VEH_ALT)
            && (((comp46 + 0xdb2) as *const u8).read() & 1) != 0
        {
            let veh = ((comp46 + 0xda0) as *const u64).read_unaligned();
            if ptr_ok(veh) && ((veh + 0x30) as *const u8).read() == ENTITY_TYPE_VEHICLE {
                return Some(veh);
            }
        }
        None
    }
}

pub(crate) unsafe fn veh_seat_comp(base: usize, veh_handle: u32) -> Option<u64> {
    if (veh_handle & 0x003e_0000) != 0x0004_0000 {
        return None;
    }
    let ent_idx = (veh_handle & INVALID_HANDLE_IDX) as usize;
    if ent_idx == INVALID_HANDLE_IDX as usize {
        return None;
    }
    let type_idx = ((veh_handle >> 17) & 0x1f) as usize;
    // SAFETY: reads `GLOBAL_COMP_REGISTRY` (`0x144eb3780`) at `base + 0x0abb_f3b0`.
    unsafe {
        let reg = base + GLOBAL_COMP_REGISTRY + type_idx * GLOBAL_COMP_REG_STRIDE;
        let stride = ((reg + 0x14) as *const u32).read_unaligned() as usize;
        let comp_slot = *((reg + VEH_SEAT_COMP_SLOT_OFF) as *const u8) as usize;
        if comp_slot == 0xff {
            return None;
        }
        let map = ((reg + 0x20) as *const u64).read_unaligned();
        let pools = ((reg + 0x30) as *const u64).read_unaligned();
        ecs_slot_ptr(ent_idx, stride, map, pools, comp_slot)
    }
}

pub(crate) unsafe fn is_ped_driver_of_vehicle(base: usize, veh: u64, local_player: u64) -> bool {
    // SAFETY: queries `0x144eb3750` + `0x144eb37f0` `CSeatManager` (`seat_comp + 0x40`)
    // and resolves the driver seat pool reference via `CPed::ms_pPool`.
    unsafe {
        let veh_handle = ((veh + 0x9c) as *const u32).read_unaligned();
        let Some(seat_comp) = veh_seat_comp(base, veh_handle) else {
            return false;
        };
        let seat_mgr = seat_comp + 0x40;
        let driver_seat = *(seat_mgr as *const u8) as usize;
        if driver_seat > 0x0f {
            return false;
        }
        let ped_ref = ((seat_mgr + 0x44 + (driver_seat * 4) as u64) as *const u32).read_unaligned();
        ped_from_pool_ref(base, ped_ref) == Some(local_player)
    }
}

pub(crate) unsafe fn is_aircraft_vehicle(veh: u64) -> bool {
    let veh_untagged = veh & !0x0f;
    if !ptr_ok(veh_untagged) {
        return false;
    }
    // SAFETY: `veh_untagged` is a validated `CVehicle` (`+0x20` = `CVehicleModelInfo*`,
    // `0x140193530` / `0x14213bce0`); `+0x99 & 7 == 5` verifies `MI_TYPE_VEHICLE` and
    // `+0x1dc` holds `eVehicleType` (`0x62` bitmask = 1 Plane, 5 Heli, 6 Blimp per `0x14031a9bb`).
    unsafe {
        let model_info = ((veh_untagged + 0x20) as *const u64).read_unaligned();
        if !ptr_ok(model_info) {
            return false;
        }
        if (((model_info + 0x99) as *const u8).read() & MODEL_TYPE_MASK) != MODEL_TYPE_VEHICLE {
            return false;
        }
        let veh_type = ((model_info + VEH_MODEL_TYPE_OFF) as *const u32).read_unaligned();
        veh_type <= 6 && ((VEH_TYPE_AIRCRAFT_MASK >> veh_type) & 1) != 0
    }
}

pub(crate) unsafe fn vehicle_seat_for_player(base: usize, local_player: u64) -> VehicleSeat {
    if !ptr_ok(local_player) {
        return VehicleSeat::None;
    }
    // SAFETY: `local_player` is pointer-validated before reading `+0x9c` handle and ECS state.
    unsafe {
        let ped_handle = ((local_player + 0x9c) as *const u32).read_unaligned();
        let Some(veh) = vehicle_ped_is_in(base, local_player, ped_handle) else {
            return VehicleSeat::None;
        };
        if is_ped_driver_of_vehicle(base, veh, local_player) {
            if is_aircraft_vehicle(veh) {
                VehicleSeat::AircraftPilot
            } else {
                VehicleSeat::Driver
            }
        } else {
            VehicleSeat::Passenger
        }
    }
}

/// Pure-memory read of the local player's current vehicle seat (`None`, `Driver`,
/// `AircraftPilot`, or `Passenger`), safe to call from the 8 ms input poll thread
/// and camera hooks.
pub fn vehicle_seat() -> VehicleSeat {
    let seat = if is_menu_or_paused() {
        VehicleSeat::None
    } else {
        let base = BASE.load(Ordering::Acquire);
        if base == 0 {
            VehicleSeat::None
        } else {
            // SAFETY: `BASE` is non-zero only after matching `game_scarlett_master.exe`
            // 1.0.2.1's prologue; `LOCAL_PLAYER` lies inside `.data`.
            unsafe {
                let local_player = ((base + LOCAL_PLAYER) as *const u64).read_unaligned();
                vehicle_seat_for_player(base, local_player)
            }
        }
    };
    let code = match seat {
        VehicleSeat::None => 0,
        VehicleSeat::Driver => 1,
        VehicleSeat::Passenger => 2,
        VehicleSeat::AircraftPilot => 3,
    };
    if LAST_LOGGED_SEAT.swap(code, Ordering::Relaxed) != code {
        tracing::info!(?seat, "vehicle seat state changed");
    }
    seat
}
