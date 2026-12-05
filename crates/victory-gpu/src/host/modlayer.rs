//! Mod pictures sit above the statistics panel and below the host's notices and
//! settings. Captures of the unmodified game are recorded earlier in this list.

use super::{Host, HostList};
use victory_mods_hud::OverlayTarget;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

struct Target<'a> {
    host: &'a Host,
    list: &'a HostList,
}

impl OverlayTarget for Target<'_> {
    fn device(&self) -> &ID3D12Device {
        &self.host.device
    }

    fn list(&self) -> &ID3D12GraphicsCommandList {
        &self.list.list
    }

    fn keep(&self, object: &impl Interface) {
        self.list.keep(object);
    }

    fn rtv(&self, back: &ID3D12Resource) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        self.host.rtv(Some(back), None)
    }

    fn upload(&self, bytes: u64) -> Option<(ID3D12Resource, *mut u8)> {
        self.host.upload_buffer(bytes)
    }
}

pub(super) fn draw(
    mods: &mut victory_mods_hud::ModLayer,
    host: &Host,
    list: &HostList,
    back: &ID3D12Resource,
    size: (u32, u32),
    format: DXGI_FORMAT,
) {
    let state = D3D12_RESOURCE_STATE_COPY_DEST;
    mods.draw(&Target { host, list }, back, size, format, (state, state));
}
