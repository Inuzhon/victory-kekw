use super::*;

pub(crate) fn bytes(base: usize, rva: usize, n: usize) -> Vec<u8> {
    // SAFETY: within mapped `.text`.
    unsafe { std::slice::from_raw_parts((base + rva) as *const u8, n) }.to_vec()
}

pub(crate) unsafe fn hud_comp_visible(base: usize, entries: u64, count: usize, hash: u32) -> bool {
    let mut lo = 0usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        // SAFETY: caller verified `entries` points into a `count`-entry sorted table.
        let entry = entries + (mid * 16) as u64;
        let entry_hash = unsafe { (entry as *const u32).read_unaligned() };
        match entry_hash.cmp(&hash) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                let comp = unsafe { ((entry + 8) as *const u64).read_unaligned() };
                if !ptr_ok(comp) {
                    return false;
                }
                let vtbl = unsafe { (comp as *const u64).read_unaligned() };
                if !ptr_ok(vtbl) {
                    return false;
                }
                let vfn = unsafe { ((vtbl + 0x28) as *const u64).read_unaligned() };
                if vfn != (base + HUD_STD_STATE_VFN) as u64 {
                    return false;
                }
                // Matches `0x1452295a0`: state == 2, suppress == 0, and visibility bits `((vis & 2) != 0) || ((vis & 1) == 0)`.
                let state = unsafe { ((comp + 0x3a) as *const u8).read() };
                if state != 2 {
                    return false;
                }
                let suppress = unsafe { ((comp + 0x38) as *const u16).read_unaligned() };
                if suppress != 0 {
                    return false;
                }
                let vis = unsafe { ((comp + 0x34) as *const u32).read_unaligned() };
                return (vis & 2) != 0 || (vis & 1) == 0;
            }
        }
    }
    false
}

pub(crate) unsafe fn is_map_active_at(
    base: usize,
    handler: u64,
    map_cam_override: u64,
    recent_update: bool,
) -> bool {
    if !recent_update || !unsafe { is_map_handler_bound(base, handler) } {
        return false;
    }
    // SAFETY: `handler` was validated by `is_map_handler_bound`, and `MapCam` is verified
    // as a visible `fwuiWidget*` with an active viewport context `+0x1c0`.
    unsafe {
        let map_cam = if ptr_ok(map_cam_override) && (map_cam_override & 0x0f) == 0 {
            map_cam_override
        } else {
            let Some(cam) =
                widget_from_holder(((handler + 0x30) as *const u64).read_unaligned())
            else {
                return false;
            };
            cam
        };
        is_widget_visible(map_cam) && ptr_ok(((map_cam + 0x1c0) as *const u64).read_unaligned())
    }
}

/// Returns `true` when GTA 6's interactive World Map (`MapInputHandler` + active
/// `MapCam`) is open and actively updating (and F1 is closed).
pub fn is_map_active() -> bool {
    if victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed) {
        return false;
    }
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return false;
    }
    let handler = LIVE_MAP_HANDLER.load(Ordering::Acquire) as u64;
    let map_cam = LIVE_MAP_CAM.load(Ordering::Acquire) as u64;
    let last_us = LAST_MAP_UPDATE_US.load(Ordering::Acquire);
    let recent = last_us != 0 && gameinput::monotonic_us().saturating_sub(last_us) <= MAP_UPDATE_STALE_US;
    // SAFETY: `BASE` is non-zero only after matching `game_scarlett_master.exe` 1.0.2.1.
    unsafe { is_map_active_at(base, handler, map_cam, recent) }
}

pub(crate) unsafe fn widget_from_holder(holder: u64) -> Option<u64> {
    if !ptr_ok(holder) {
        return None;
    }
    // SAFETY: `holder` is a validated widget holder (`0x14530dc70` reads `+0x10`).
    let w = unsafe { ((holder + 0x10) as *const u64).read_unaligned() };
    ptr_ok(w).then_some(w)
}

pub(crate) unsafe fn is_widget_visible(w: u64) -> bool {
    if !ptr_ok(w) {
        return false;
    }
    // SAFETY: `w` is a validated `fwuiWidget*`; checks vtable pointer and visibility bytes
    // matching `0x14530e200` and `0x142a2b0b9..0x142a2b0c9`.
    unsafe {
        let vtbl = (w as *const u64).read_unaligned();
        if !ptr_ok(vtbl) {
            return false;
        }
        let flags = ((w + 0x148) as *const u32).read_unaligned();
        (flags & 0x400) == 0
            && ((w + 0x153) as *const u8).read() == 1
            && ((w + 0x155) as *const u8).read() == 1
    }
}

pub(crate) unsafe fn is_focus_input_active(ctrl_or_mgr: u64) -> bool {
    if !ptr_ok(ctrl_or_mgr) {
        return false;
    }
    // SAFETY: matches `0x14232f2f0`: `*(ptr + 0x48)` != 0 && `u8[p48 + 0x20]` != 0.
    unsafe {
        let p48 = ((ctrl_or_mgr + 0x48) as *const u64).read_unaligned();
        ptr_ok(p48) && ((p48 + 0x20) as *const u8).read() != 0
    }
}

pub(crate) unsafe fn top_root_widget(mut w: u64) -> u64 {
    for _ in 0..16 {
        if !ptr_ok(w) {
            break;
        }
        // SAFETY: `w` is a validated `fwuiWidget*` with parent link at `+0x70`.
        let parent = unsafe { ((w + 0x70) as *const u64).read_unaligned() };
        if !ptr_ok(parent) || parent == w {
            break;
        }
        w = parent;
    }
    w
}

pub(crate) unsafe fn widget_bounds(base: usize, w: u64) -> Option<[f32; 4]> {
    if base == 0 || !ptr_ok(w) {
        return None;
    }
    let mut rect = AlignedVec4::default();
    // SAFETY: `w` is a validated `fwuiWidget*` and `FWUI_GET_BOUNDS` prologue was verified.
    unsafe {
        type GetBoundsFn = unsafe extern "C" fn(u64, *mut [f32; 4]);
        let get_bounds: GetBoundsFn = std::mem::transmute(base + FWUI_GET_BOUNDS);
        get_bounds(w, &mut rect.0);
    }
    if rect.0.iter().all(|v| v.is_finite()) && rect.0[2] > 1e-4 && rect.0[3] > 1e-4 {
        Some(rect.0)
    } else {
        None
    }
}

pub(crate) fn rect_contains(rect: [f32; 4], px: f32, py: f32) -> Option<f32> {
    let [x, y, w, h] = rect;
    if !px.is_finite()
        || !py.is_finite()
        || !x.is_finite()
        || !y.is_finite()
        || !w.is_finite()
        || !h.is_finite()
        || w <= 0.0
        || h <= 0.0
    {
        return None;
    }
    const EPS: f32 = 0.001;
    if px >= x - EPS && px <= x + w + EPS && py >= y - EPS && py <= y + h + EPS {
        Some(w * h)
    } else {
        None
    }
}

pub(crate) unsafe fn find_hovered_list_item(
    base: usize,
    root_w: u64,
    px: f32,
    py: f32,
    depth: usize,
) -> Option<(i32, f32)> {
    // SAFETY: `root_w` is validated and prologues for `FWUI_DYN_LIST_WIDGET` / `FWUI_LIST_ITEM_ID0` matched.
    unsafe {
        if depth > 5 || !is_widget_visible(root_w) {
            return None;
        }
        let count = ((root_w + 0x16c) as *const i32).read_unaligned();
        let arr = ((root_w + 0x170) as *const u64).read_unaligned();
        if !(1..=512).contains(&count) || !ptr_ok(arr) {
            return None;
        }
        type DynListFn = unsafe extern "C" fn(u64) -> u64;
        type ItemId0Fn = unsafe extern "C" fn(u64, i32) -> i32;
        let dyn_list: DynListFn = std::mem::transmute(base + FWUI_DYN_LIST_WIDGET);
        let item_id0: ItemId0Fn = std::mem::transmute(base + FWUI_LIST_ITEM_ID0);
        let is_list = dyn_list(root_w) != 0;

        let mut best: Option<(i32, f32)> = None;
        for i in 0..(count as usize) {
            let child = ((arr + (i * 8) as u64) as *const u64).read_unaligned();
            if !is_widget_visible(child) {
                continue;
            }
            if let Some((nested_id, nested_area)) =
                find_hovered_list_item(base, child, px, py, depth + 1)
                && best.is_none_or(|(_, b_area)| nested_area < b_area)
            {
                best = Some((nested_id, nested_area));
            }
            if is_list
                && let Some(bounds) = widget_bounds(base, child)
                && let Some(area) = rect_contains(bounds, px, py)
                && best.is_none_or(|(_, b_area)| area < b_area)
            {
                let id0 = item_id0(root_w, i as i32);
                if id0 != -1 {
                    best = Some((id0, area));
                }
            }
        }
        best
    }
}

pub(crate) unsafe fn walk_focus_ctrl(
    base: usize,
    root_ctrl: u64,
    node: u64,
    px: f32,
    py: f32,
    depth: usize,
    best: &mut Option<HoverBest>,
) {
    // SAFETY: caller validated `root_ctrl` and `node` as active `fwuiFocusController` instances.
    unsafe {
        if depth > 6 || !ptr_ok(node) || !is_focus_input_active(node) {
            return;
        }
        let child_count = ((node + 0x68) as *const u16).read_unaligned() as usize;
        let children = ((node + 0x60) as *const u64).read_unaligned();
        type IsFocus1Fn = unsafe extern "C" fn(u64) -> u8;
        let is_focus1: IsFocus1Fn = std::mem::transmute(base + FWUI_IS_FOCUSABLE_1);

        if child_count > 0 && child_count <= 256 && ptr_ok(children) {
            for i in 0..child_count {
                let child_ctrl = ((children + (i * 8) as u64) as *const u64).read_unaligned();
                if !ptr_ok(child_ctrl) || !is_focus_input_active(child_ctrl) {
                    continue;
                }
                let Some(cw) = widget_from_holder(((child_ctrl + 0x30) as *const u64).read_unaligned())
                else {
                    continue;
                };
                if !is_widget_visible(cw) {
                    continue;
                }
                let sub_count = ((child_ctrl + 0x68) as *const u16).read_unaligned();
                if sub_count > 0 {
                    walk_focus_ctrl(base, root_ctrl, child_ctrl, px, py, depth + 1, best);
                }
                if is_focus1(child_ctrl) == 0 {
                    continue;
                }
                if ((child_ctrl + 0x1a8) as *const u32).read_unaligned() != 0 {
                    if let Some((id0, area)) = find_hovered_list_item(base, cw, px, py, 0) {
                        let action = HoverAction::CtrlListItem {
                            root_ctrl,
                            list_ctrl: child_ctrl,
                            list_ctrl_widget: cw,
                            id0,
                        };
                        match best {
                            Some(b) => b.consider(area, action),
                            None => *best = Some(HoverBest { area, action }),
                        }
                    }
                } else if sub_count == 0
                    && let Some(bounds) = widget_bounds(base, cw)
                    && let Some(area) = rect_contains(bounds, px, py)
                {
                    let action = HoverAction::CtrlWidget {
                        root_ctrl,
                        widget: cw,
                    };
                    match best {
                        Some(b) => b.consider(area, action),
                        None => *best = Some(HoverBest { area, action }),
                    }
                }
            }
        } else if ((node + 0x1a8) as *const u32).read_unaligned() != 0
            && is_focus1(node) != 0
            && let Some(nw) = widget_from_holder(((node + 0x30) as *const u64).read_unaligned())
            && let Some((id0, area)) = find_hovered_list_item(base, nw, px, py, 0)
        {
            let action = HoverAction::CtrlListItem {
                root_ctrl,
                list_ctrl: node,
                list_ctrl_widget: nw,
                id0,
            };
            match best {
                Some(b) => b.consider(area, action),
                None => *best = Some(HoverBest { area, action }),
            }
        }
    }
}

pub(crate) unsafe fn walk_focus_mgr(
    base: usize,
    root_mgr: u64,
    node: u64,
    px: f32,
    py: f32,
    depth: usize,
    best: &mut Option<HoverBest>,
) {
    // SAFETY: caller validated `root_mgr` and `node` as active sibling focus manager instances.
    unsafe {
        if depth > 6 || !ptr_ok(node) || !is_focus_input_active(node) {
            return;
        }
        let child_count = ((node + 0x60) as *const u16).read_unaligned() as usize;
        let children = ((node + 0x58) as *const u64).read_unaligned();
        type IsFocus2Fn = unsafe extern "C" fn(u64) -> u8;
        let is_focus2: IsFocus2Fn = std::mem::transmute(base + FWUI_IS_FOCUSABLE_2);

        if child_count > 0 && child_count <= 256 && ptr_ok(children) {
            for i in 0..child_count {
                let child_mgr = ((children + (i * 8) as u64) as *const u64).read_unaligned();
                if !ptr_ok(child_mgr) || !is_focus_input_active(child_mgr) {
                    continue;
                }
                let Some(cw) = widget_from_holder(((child_mgr + 0x30) as *const u64).read_unaligned())
                else {
                    continue;
                };
                if !is_widget_visible(cw) {
                    continue;
                }
                let sub_count = ((child_mgr + 0x60) as *const u16).read_unaligned();
                if sub_count > 0 {
                    walk_focus_mgr(base, root_mgr, child_mgr, px, py, depth + 1, best);
                }
                if is_focus2(child_mgr) == 0 {
                    continue;
                }
                if ((child_mgr + 0x198) as *const u32).read_unaligned() != 0 {
                    if let Some((id0, area)) = find_hovered_list_item(base, cw, px, py, 0) {
                        let action = HoverAction::MgrListItem {
                            root_mgr,
                            list_mgr: child_mgr,
                            list_mgr_widget: cw,
                            id0,
                        };
                        match best {
                            Some(b) => b.consider(area, action),
                            None => *best = Some(HoverBest { area, action }),
                        }
                    }
                } else if sub_count == 0
                    && let Some(bounds) = widget_bounds(base, cw)
                    && let Some(area) = rect_contains(bounds, px, py)
                {
                    let action = HoverAction::MgrWidget {
                        root_mgr,
                        widget: cw,
                    };
                    match best {
                        Some(b) => b.consider(area, action),
                        None => *best = Some(HoverBest { area, action }),
                    }
                }
            }
        } else if ((node + 0x198) as *const u32).read_unaligned() != 0
            && is_focus2(node) != 0
            && let Some(nw) = widget_from_holder(((node + 0x30) as *const u64).read_unaligned())
            && let Some((id0, area)) = find_hovered_list_item(base, nw, px, py, 0)
        {
            let action = HoverAction::MgrListItem {
                root_mgr,
                list_mgr: node,
                list_mgr_widget: nw,
                id0,
            };
            match best {
                Some(b) => b.consider(area, action),
                None => *best = Some(HoverBest { area, action }),
            }
        }
    }
}

pub(crate) unsafe extern "C" fn ui_screens_before(regs: *mut Regs) {
    if victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed)
        || !gameinput::menu_mouse_enabled()
        || is_map_active()
        || gameinput::is_map_dragging()
        || is_radial_wheel_active()
        || !is_menu_or_paused()
    {
        return;
    }
    let Some([nx, ny]) = gameinput::take_menu_hover_cursor_if_moved() else {
        return;
    };
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: `callhook`'s saved volatile registers.
    let regs = unsafe { &*regs };
    let count = (regs.rcx as u32) as usize;
    let screens = regs.rdx;
    if !(1..=64).contains(&count) || !ptr_ok(screens) {
        return;
    }

    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `screens` is a validated array of `count` active screen focus wrappers,
        // and all `fwui*` prologues were verified before installing this hook.
        unsafe {
            let mut best: Option<HoverBest> = None;
            for idx in 0..count {
                let wrapper = ((screens + (idx * 8) as u64) as *const u64).read_unaligned();
                if !ptr_ok(wrapper) {
                    continue;
                }
                let kind = ((wrapper + 8) as *const u8).read();
                let obj = (wrapper as *const u64).read_unaligned();
                if !ptr_ok(obj) || !is_focus_input_active(obj) {
                    continue;
                }
                let Some(root_w) = widget_from_holder(((obj + 0x30) as *const u64).read_unaligned())
                else {
                    continue;
                };
                if !is_widget_visible(root_w) {
                    continue;
                }
                let top_w = top_root_widget(root_w);
                let (px, py) = if let Some([rx, ry, rw, rh]) = widget_bounds(base, top_w) {
                    (rx + nx * rw, ry + ny * rh)
                } else {
                    (nx, ny)
                };
                match kind {
                    0 => walk_focus_ctrl(base, obj, obj, px, py, 0, &mut best),
                    1 => walk_focus_mgr(base, obj, obj, px, py, 0, &mut best),
                    _ => {}
                }
            }

            let Some(HoverBest { action, .. }) = best else {
                return;
            };
            match action {
                HoverAction::CtrlWidget { root_ctrl, widget } => {
                    type SetTargetFn = unsafe extern "C" fn(u64, *const FwuiHitTarget, u32);
                    let set_target: SetTargetFn = std::mem::transmute(base + FWUI_CTRL_SET_TARGET);
                    let target = FwuiHitTarget::widget(widget);
                    set_target(root_ctrl, &target, 3);
                }
                HoverAction::CtrlListItem {
                    root_ctrl,
                    list_ctrl,
                    list_ctrl_widget,
                    id0,
                } => {
                    if list_ctrl != root_ctrl {
                        type SetTargetFn = unsafe extern "C" fn(u64, *const FwuiHitTarget, u32);
                        let set_target: SetTargetFn =
                            std::mem::transmute(base + FWUI_CTRL_SET_TARGET);
                        let target = FwuiHitTarget::widget(list_ctrl_widget);
                        set_target(root_ctrl, &target, 3);
                    }
                    if ((list_ctrl + 0x19c) as *const i32).read_unaligned() != id0 {
                        ((list_ctrl + 0x180) as *mut u32).write_unaligned(id0 as u32);
                        ((list_ctrl + 0x184) as *mut u32).write_unaligned(u32::MAX);
                        type ProcessFocusFn = unsafe extern "C" fn(u64, u32, u8);
                        let process_focus: ProcessFocusFn =
                            std::mem::transmute(base + FWUI_CTRL_PROCESS_FOCUS);
                        process_focus(list_ctrl, 3, 1);
                    }
                }
                HoverAction::MgrWidget { root_mgr, widget } => {
                    type SetTargetFn = unsafe extern "C" fn(u64, *const FwuiHitTarget, u32);
                    let set_target: SetTargetFn = std::mem::transmute(base + FWUI_MGR_SET_TARGET);
                    let target = FwuiHitTarget::widget(widget);
                    set_target(root_mgr, &target, 2);
                }
                HoverAction::MgrListItem {
                    root_mgr,
                    list_mgr,
                    list_mgr_widget,
                    id0,
                } => {
                    if list_mgr != root_mgr {
                        type SetTargetFn = unsafe extern "C" fn(u64, *const FwuiHitTarget, u32);
                        let set_target: SetTargetFn =
                            std::mem::transmute(base + FWUI_MGR_SET_TARGET);
                        let target = FwuiHitTarget::widget(list_mgr_widget);
                        set_target(root_mgr, &target, 2);
                    }
                    if ((list_mgr + 0x190) as *const i32).read_unaligned() != id0 {
                        ((list_mgr + 0x178) as *mut u32).write_unaligned(id0 as u32);
                        ((list_mgr + 0x17c) as *mut u32).write_unaligned(u32::MAX);
                        type ProcessFocusFn = unsafe extern "C" fn(u64, u32, u8);
                        let process_focus: ProcessFocusFn =
                            std::mem::transmute(base + FWUI_MGR_PROCESS_FOCUS);
                        process_focus(list_mgr, 2, 1);
                    }
                }
            }
        }
    });
}

/// Returns `true` when GTA 6 has `hud_quick_select` (Weapon / Equipment / Radio
/// radial wheel) visible (and the F1 settings menu, map, pause menu, or shop menu is closed).
pub fn is_radial_wheel_active() -> bool {
    if victory_gpu::SETTINGS_MENU_OPEN.load(Ordering::Relaxed) || is_map_active() {
        return false;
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
            return false;
        }
        let mgr = ((base + UI_HUD_MGR) as *const u64).read_unaligned();
        if ptr_ok(mgr) {
            let entries = ((mgr + 0x20) as *const u64).read_unaligned();
            let count = ((mgr + 0x28) as *const u16).read_unaligned() as usize;
            if (1..=4096).contains(&count) && ptr_ok(entries) {
                if hud_comp_visible(base, entries, count, HUD_PAUSE_MENU)
                    || hud_comp_visible(base, entries, count, HUD_SHOP_MENU)
                {
                    return false;
                }
                return hud_comp_visible(base, entries, count, HUD_QUICK_SELECT);
            }
        }
    }
    false
}


impl FwuiHitTarget {
pub(crate) fn widget(widget: u64) -> Self {
    Self {
        widget,
        slot_idx: -1,
        sub_idx: -1,
        item_id0: -1,
        item_id1: -1,
    }
}
}


impl HoverBest {
pub(crate) fn consider(&mut self, area: f32, action: HoverAction) {
    if area > 0.0 && area < self.area {
        self.area = area;
        self.action = action;
    }
}
}
