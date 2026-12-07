use super::*;

impl Tells<'_> {
pub(super) fn tell(&mut self, index: u32, write: u64, what: crate::descriptor::host::Told) {
    use crate::descriptor::host::Told;
    let host = self.host;
    if !queue_batch() {
        rest(0, || match what {
            Told::Done(again) => host.texture_slot_done(index, write, again),
            Told::Recheck(due, at, print, looks, uploaded) => {
                host.texture_slot_recheck(index, write, due, at, print, looks, uploaded);
            }
            Told::Later(frame, most) => host.texture_slot_later(index, write, frame, most),
            Told::Held(due) => host.texture_slot_held(index, write, due),
        });
        return;
    }
    self.told.push((index, write, crate::frame::current(), what));
    if self.told.len() >= Self::BATCH {
        self.flush();
    }
}

pub(super) fn flush(&mut self) {
    if !self.told.is_empty() {
        let host = self.host;
        rest(0, || host.texture_slots_told(&mut self.told));
    }
    self.rechecks.clear();
}
}


impl BoundTargets {
pub(super) fn restore(&self, list: &HostList, host: &crate::host::Host) {
    let handles = self.colour.iter().map(|(texture, desc)| {
        if let Some(texture) = texture {
            list.keep(texture);
        }
        host.rtv(texture.as_ref(), desc.as_ref())
    });
    let mut inline = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); 8];
    let overflow;
    let rtvs = if handles.len() <= inline.len() {
        let len = handles.len();
        for (to, from) in inline.iter_mut().zip(handles) {
            *to = from;
        }
        &inline[..len]
    } else {
        overflow = handles.collect::<Vec<_>>();
        &overflow
    };
    let dsv = self.depth.as_ref().map(|(texture, desc)| {
        list.keep(texture);
        host.dsv(texture, desc.as_ref())
    });
    // SAFETY: an open list and descriptors that still name the original attachments.
    unsafe {
        list.list.OMSetRenderTargets(
            rtvs.len() as u32,
            (!rtvs.is_empty()).then_some(rtvs.as_ptr()),
            false,
            dsv.as_ref().map(std::ptr::from_ref),
        )
    };
}
}
