use super::*;

impl Host {
/// With `VICTORY_D3D12_DRED`: the faulting address and the allocations
/// it lies in (by the names we give them) or the title memory copy just
/// below it; for each list that did not finish, the command it stopped
/// at and what the draws and dispatches in flight there run (or, in
/// lists that never started, the pipelines they bind).
pub(crate) fn removal_data(&self, runs: &[&HostList]) -> String {
    let Ok(dred) = self.device.cast::<ID3D12DeviceRemovedExtendedData1>() else {
        return String::new();
    };
    let mut text = String::new();
    let mut fault_va = None;
    // SAFETY: the outputs are the runtime's, valid while the device
    // lives; nodes are walked as linked, histories have their counts.
    unsafe {
        if let Ok(fault) = dred.GetPageFaultAllocationOutput1()
            && fault.PageFaultVA != 0
        {
            let va = fault.PageFaultVA;
            fault_va = Some(va);
            text.push_str(&format!("; page fault at {va:#x}"));
            for (what, head) in [
                ("inside", fault.pHeadExistingAllocationNode),
                ("inside freed", fault.pHeadRecentFreedAllocationNode),
            ] {
                let mut names = Vec::new();
                let mut node = head;
                while let Some(n) = node.as_ref()
                    && names.len() < 8
                {
                    let name = if n.ObjectNameW.is_null() {
                        "unnamed".to_owned()
                    } else {
                        n.ObjectNameW.to_string().unwrap_or_default()
                    };
                    names.push(format!("{name} (type {})", n.AllocationType.0));
                    node = n.pNext;
                }
                if !names.is_empty() {
                    text.push_str(&format!("; {what} {names:?}"));
                }
            }
            text.push_str(&crate::shadow::near(va));
            text.push_str(&crate::descriptor::host::near_heaps(va));
            #[cfg(feature = "diagnostics")]
            text.push_str(&crate::book::at_loss(va));
        }
        // The plain output: the extended one (with marker texts) came
        // back without stopped lists on this host.
        if dred_faults() {
            return text;
        }
        let crumbs = match dred.GetAutoBreadcrumbsOutput() {
            Ok(crumbs) => crumbs,
            Err(e) => {
                text.push_str(&format!("; no breadcrumbs ({e})"));
                return text;
            }
        };
        // Every list's progress (done/count), in the runtime's order.
        let mut progress = Vec::new();
        let mut node = crumbs.pHeadAutoBreadcrumbNode;
        while let Some(p) = node.as_ref() {
            let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
            let ours = p.pCommandList.as_ref().map(|l| l.as_raw());
            let index = runs.iter().position(|r| Some(r.list.as_raw()) == ours);
            progress.push(format!("{done}/{} {index:?}", p.BreadcrumbCount));
            node = p.pNext;
        }
        text.push_str(&format!("; breadcrumbs (done/count, list) {progress:?}"));
        let mut plain = crumbs.pHeadAutoBreadcrumbNode;
        while let Some(p) = plain.as_ref() {
            let done = p.pLastBreadcrumbValue.as_ref().copied().unwrap_or(0);
            if done < p.BreadcrumbCount && !p.pCommandHistory.is_null() {
                let history =
                    std::slice::from_raw_parts(p.pCommandHistory, p.BreadcrumbCount as usize);
                text.push_str(&format!(
                    "; a list stopped at command {done} of {} (op {})",
                    p.BreadcrumbCount, history[done as usize].0
                ));
                let list = p.pCommandList.as_ref().map(|l| l.as_raw());
                let run = runs.iter().find(|r| Some(r.list.as_raw()) == list);
                let named = [
                    (!p.pCommandListDebugNameW.is_null()).then(|| p.pCommandListDebugNameW.to_string().unwrap_or_default()),
                    (!p.pCommandListDebugNameA.is_null()).then(|| {
                        std::ffi::CStr::from_ptr(p.pCommandListDebugNameA.cast()).to_string_lossy().into_owned()
                    }),
                ]
                .into_iter()
                .flatten()
                .next()
                .unwrap_or_default();
                text.push_str(&format!(" of \"{named}\""));
                // Not one of the caller's: by the name.
                #[cfg(feature = "diagnostics")]
                let by_name = list_number(&named).and_then(|n| {
                    let all = LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner());
                    all.get(&n).map(|(notes, pipelines, _)| (notes.upgrade(), pipelines.upgrade()))
                });
                #[cfg(feature = "diagnostics")]
                let indirects = run.map(|r| r.indirects.clone()).or_else(|| {
                    let n = list_number(&named)?;
                    LIST_NOTES.lock().unwrap_or_else(|e| e.into_inner()).get(&n)?.2.upgrade()
                });
                #[cfg(not(feature = "diagnostics"))]
                #[allow(clippy::type_complexity)]
                let by_name: Option<(Option<()>, Option<std::sync::Arc<Mutex<std::collections::BTreeSet<String>>>>)> = None;
                #[cfg(feature = "diagnostics")]
                let noted = run.map(|r| r.notes.clone()).or_else(|| by_name.as_ref().and_then(|b| b.0.clone()));
                let bound = run.map(|r| r.pipelines.clone()).or_else(|| by_name.as_ref().and_then(|b| b.1.clone()));
                // The k-th marker command is the k-th note.
                #[cfg(feature = "diagnostics")]
                let markers: Vec<(u32, String)> = noted.map_or_else(Vec::new, |notes| {
                    let notes = notes.lock().unwrap_or_else(|e| e.into_inner());
                    history
                        .iter()
                        .enumerate()
                        .filter(|(_, op)| **op == D3D12_AUTO_BREADCRUMB_OP_SETMARKER)
                        .zip(notes.iter())
                        .map(|((at, _), (note, range))| {
                            let place = fault_va.zip(*range).map(|(va, r)| fault_in(va, r));
                            (at as u32, format!("{note}{}", place.unwrap_or_default()))
                        })
                        .collect()
                });
                #[cfg(not(feature = "diagnostics"))]
                let markers: Vec<(u32, String)> = Vec::new();
                #[cfg(not(feature = "diagnostics"))]
                let _ = fault_va;
                if done > 0 {
                    text.push_str(&in_flight(history, &markers, done as usize));
                }
                #[cfg(feature = "diagnostics")]
                if let Some(indirects) = indirects {
                    text.push_str(&indirects_around(history, done as usize, &indirects));
                }
                // (Without markers a list that stopped midway says what
                // it may have been at only by what it binds.)
                if (done == 0 || markers.is_empty())
                    && let Some(bound) = bound
                {
                    let pipelines = bound.lock().unwrap_or_else(|e| e.into_inner());
                    text.push_str(&format!(", its pipelines {pipelines:?}"));
                }
            }
            plain = p.pNext;
        }
    }
    text
}
}
