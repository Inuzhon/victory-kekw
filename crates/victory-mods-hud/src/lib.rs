//! Palmhook's pictures on VIctory's D3D12 back buffer, after frame capture.
//! Adapted from [Palmhook's D3D12 overlay](https://github.com/ifBars/palmhook/tree/36dc523d1f6cfae6d94fe9be61ae6f90f3e84a37/crates/palmhook-overlay-d3d12),
//! originally from ZigZagBoi1's ScarlettPort, under GPL-3.0-or-later.
//! Each recorded list owns its immutable descriptor table until the GPU completes it.
//! A new texture layout gets a new table. Moving a picture or updating its pixels
//! keeps its texture and table. Each present draws the layers in their ABI order.
//! A present with nothing shown needs no lock or GPU work.
#![cfg(windows)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, PCSTR, s};

use palmhook_host::overlay::{self, Picture};

/// What the runtime lends the overlay for one present.
pub trait OverlayTarget {
    /// The device the back buffer belongs to.
    fn device(&self) -> &ID3D12Device;
    /// An open command list that runs before the present.
    fn list(&self) -> &ID3D12GraphicsCommandList;
    /// Keep this object alive until the GPU finishes executing the recorded list.
    fn keep(&self, object: &impl Interface);
    /// A render target view of `back`, valid until the list is recorded.
    fn rtv(&self, back: &ID3D12Resource) -> D3D12_CPU_DESCRIPTOR_HANDLE;
    /// A mapped upload buffer of at least `bytes`, kept by the caller
    /// through [`OverlayTarget::keep`].
    fn upload(&self, bytes: u64) -> Option<(ID3D12Resource, *mut u8)>;
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0, visibility=SHADER_VISIBILITY_VERTEX), DescriptorTable(SRV(t0), visibility=SHADER_VISIBILITY_PIXEL), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_CLAMP, addressV=TEXTURE_ADDRESS_CLAMP)"
cbuffer Place : register(b0) { float4 rect; };
Texture2D<float4> picture : register(t0);
SamplerState exact : register(s0);
struct V { float4 at : SV_Position; float2 uv : TEXCOORD0; };
[RootSignature(RS)]
V vs(uint id : SV_VertexID) {
    V v;
    v.uv = float2(id & 1, id >> 1);
    v.at = float4(lerp(rect.xy, rect.zw, v.uv), 0, 1);
    return v;
}
[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    return picture.SampleLevel(exact, v.uv, 0);
}
"#;

struct Shown {
    picture: Arc<Picture>,
    texture: ID3D12Resource,
}

/// The mods' pictures as textures, and the pipeline that blends them.
pub struct ModLayer {
    root: Option<ID3D12RootSignature>,
    pso: Option<(DXGI_FORMAT, ID3D12PipelineState)>,
    views: Option<ID3D12DescriptorHeap>,
    step: u32,
    shown: BTreeMap<(u32, u32), Shown>,
    /// The overlay generation last brought up to date.
    synced: u64,
    retry_after: Option<Instant>,
}

impl Default for ModLayer {
    fn default() -> Self {
        Self::new()
    }
}

fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<ID3DBlob> {
    let mut code: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call.
    unsafe {
        D3DCompile(
            SOURCE.as_ptr().cast(),
            SOURCE.len(),
            s!("modlayer"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            None,
        )?;
    }
    code.ok_or_else(windows::core::Error::empty)
}

/// A transition barrier for all of `resource`.
pub fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

impl ModLayer {
    pub fn new() -> ModLayer {
        ModLayer {
            root: None,
            pso: None,
            views: None,
            step: 0,
            shown: BTreeMap::new(),
            synced: u64::MAX,
            retry_after: None,
        }
    }

    /// How many pictures have a texture.
    pub fn textures(&self) -> usize {
        self.shown.len()
    }

    fn pipeline(
        &mut self,
        device: &ID3D12Device,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<()> {
        if self.pso.as_ref().is_some_and(|(f, _)| *f == format) {
            return Ok(());
        }
        let (vs, ps) = (
            compile(s!("vs"), s!("vs_5_1"))?,
            compile(s!("ps"), s!("ps_5_1"))?,
        );
        // SAFETY: the blobs' own bytes, alive through the calls.
        unsafe {
            let bytes = |b: &ID3DBlob| {
                std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())
            };
            if self.root.is_none() {
                self.root = Some(device.CreateRootSignature(0, bytes(&vs))?);
                self.step =
                    device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            }
            let code = |b: &ID3DBlob| D3D12_SHADER_BYTECODE {
                pShaderBytecode: b.GetBufferPointer(),
                BytecodeLength: b.GetBufferSize(),
            };
            let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(self.root.as_ref().unwrap()),
                VS: code(&vs),
                PS: code(&ps),
                SampleMask: u32::MAX,
                RasterizerState: D3D12_RASTERIZER_DESC {
                    FillMode: D3D12_FILL_MODE_SOLID,
                    CullMode: D3D12_CULL_MODE_NONE,
                    ..Default::default()
                },
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                ..Default::default()
            };
            desc.RTVFormats[0] = format;
            // Premultiplied alpha over the title's picture.
            desc.BlendState.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D12_BLEND_ONE,
                DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D12_BLEND_OP_ADD,
                SrcBlendAlpha: D3D12_BLEND_ONE,
                DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D12_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
                ..Default::default()
            };
            let pso = device.CreateGraphicsPipelineState(&desc)?;
            self.pso = Some((format, pso));
        }
        Ok(())
    }

    /// Only changed pictures cost an upload. A publisher may submit from several
    /// threads; two different pictures can carry the same numeric generation in
    /// Palmhook 0.3. The Arc identifies the actual immutable publication.
    fn sync(
        &mut self,
        target: &impl OverlayTarget,
        pictures: Vec<Arc<Picture>>,
    ) -> windows::core::Result<()> {
        let mut layout_changed = pictures.len() != self.shown.len();
        let mut shown = BTreeMap::new();
        for picture in pictures {
            let key = (picture.owner, picture.layer);
            let reusable = self.shown.get(&key).filter(|old| {
                (old.picture.width, old.picture.height) == (picture.width, picture.height)
            });
            let texture = match reusable {
                Some(old) => old.texture.clone(),
                None => {
                    layout_changed = true;
                    Self::make_texture(target.device(), &picture)?
                }
            };
            if reusable.is_none_or(|old| !Arc::ptr_eq(&old.picture, &picture)) {
                upload(target, &texture, &picture, reusable.is_none())?;
            }
            shown.insert(key, Shown { picture, texture });
        }
        if layout_changed {
            self.views = if shown.is_empty() {
                None
            } else {
                Some(self.make_views(target.device(), &shown)?)
            };
        }
        self.shown = shown;
        Ok(())
    }

    fn make_texture(
        device: &ID3D12Device,
        picture: &Picture,
    ) -> windows::core::Result<ID3D12Resource> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(picture.width),
            Height: picture.height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let mut texture: Option<ID3D12Resource> = None;
        // SAFETY: a fully specified RGBA texture, owned by the returned resource.
        unsafe {
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_DEFAULT,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut texture,
            )?;
        }
        texture.ok_or_else(windows::core::Error::empty)
    }

    /// Immutable shader-visible table in the same order used to draw. Replacing
    /// one never edits the heap that earlier command lists still reference.
    fn make_views(
        &self,
        device: &ID3D12Device,
        shown: &BTreeMap<(u32, u32), Shown>,
    ) -> windows::core::Result<ID3D12DescriptorHeap> {
        let count = u32::try_from(shown.len()).map_err(|_| {
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_OUTOFMEMORY)
        })?;
        // SAFETY: the heap has exactly one slot for each texture. These RGBA8
        // textures have one mip and their default SRV has the required format.
        unsafe {
            let heap: ID3D12DescriptorHeap =
                device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: count,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })?;
            let mut at = heap.GetCPUDescriptorHandleForHeapStart();
            for entry in shown.values() {
                device.CreateShaderResourceView(&entry.texture, None, at);
                at.ptr += self.step as usize;
            }
            Ok(heap)
        }
    }

    /// Record the pictures onto `back` (a swap chain buffer `width` by
    /// `height` of `format`), which is in state `before` and is left in
    /// state `after`. Also reports the presented size to the mods. Does
    /// nothing else, and takes no lock, when no mod shows anything.
    pub fn draw(
        &mut self,
        target: &impl OverlayTarget,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        (before, after): (D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES),
    ) {
        overlay::set_display_size(width, height);
        let drew = self.record(target, back, (width, height), format, before);
        let now = if drew {
            D3D12_RESOURCE_STATE_RENDER_TARGET
        } else {
            before
        };
        if now != after {
            // SAFETY: an open list; `back` is in `now` per the above.
            unsafe {
                target
                    .list()
                    .ResourceBarrier(&[transition(back, now, after)])
            };
        }
    }

    /// Whether anything was drawn, which leaves `back` a render target.
    fn record(
        &mut self,
        target: &impl OverlayTarget,
        back: &ID3D12Resource,
        (width, height): (u32, u32),
        format: DXGI_FORMAT,
        before: D3D12_RESOURCE_STATES,
    ) -> bool {
        if !overlay::any() && self.shown.is_empty() {
            return false;
        }
        if self.retry_after.is_some_and(|at| Instant::now() < at) {
            return false;
        }
        if let Err(error) = self.pipeline(target.device(), format) {
            tracing::warn!(%error, format = format.0, "could not create the mod HUD pipeline");
            self.retry_after = Some(Instant::now() + Duration::from_secs(1));
            return false;
        }
        let generation = overlay::generation();
        if generation != self.synced {
            if let Err(error) = self.sync(target, overlay::current()) {
                tracing::warn!(%error, "could not update the mod HUD");
                self.retry_after = Some(Instant::now() + Duration::from_secs(1));
                return false;
            }
            self.synced = generation;
        }
        self.retry_after = None;
        if self.shown.is_empty() {
            return false;
        }
        let (Some(root), Some((_, pso)), Some(views)) = (&self.root, &self.pso, &self.views) else {
            return false;
        };
        let list = target.list();
        target.keep(views);
        target.keep(root);
        target.keep(pso);
        // SAFETY: an open list; our live textures in the shader-resource
        // state; `back` per the caller.
        unsafe {
            if before != D3D12_RESOURCE_STATE_RENDER_TARGET {
                list.ResourceBarrier(&[transition(
                    back,
                    before,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                )]);
            }
            let rtv = target.rtv(back);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetGraphicsRootSignature(root);
            list.SetPipelineState(pso);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[windows::Win32::Foundation::RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            }]);
            let gpu = views.GetGPUDescriptorHandleForHeapStart();
            for (index, shown) in self.shown.values().enumerate() {
                let p = &shown.picture;
                let x0 = p.x as f32 / width as f32 * 2.0 - 1.0;
                let y0 = 1.0 - p.y as f32 / height as f32 * 2.0;
                let x1 = (p.x as f32 + p.width as f32) / width as f32 * 2.0 - 1.0;
                let y1 = 1.0 - (p.y as f32 + p.height as f32) / height as f32 * 2.0;
                let rect = [x0, y0, x1, y1];
                list.SetGraphicsRoot32BitConstants(0, 4, rect.as_ptr().cast(), 0);
                list.SetGraphicsRootDescriptorTable(
                    1,
                    D3D12_GPU_DESCRIPTOR_HANDLE {
                        ptr: gpu.ptr + index as u64 * u64::from(self.step),
                    },
                );
                list.DrawInstanced(4, 1, 0, 0);
                target.keep(&shown.texture);
            }
        }
        true
    }
}

/// Copy `picture` into `texture` through an upload buffer the target keeps.
/// A `fresh` texture starts in the copy-destination state; an existing one
/// is in the shader-resource state.
fn upload(
    target: &impl OverlayTarget,
    texture: &ID3D12Resource,
    picture: &Picture,
    fresh: bool,
) -> windows::core::Result<()> {
    let row = picture.width as usize * 4;
    let pitch = row.next_multiple_of(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT as usize);
    let (buffer, mapped) = target
        .upload((pitch * picture.height as usize) as u64)
        .ok_or_else(windows::core::Error::empty)?;
    // SAFETY: a mapped upload buffer of `pitch * height` bytes; the picture
    // holds `row * height`.
    unsafe {
        for y in 0..picture.height as usize {
            std::ptr::copy_nonoverlapping(
                picture.pixels.as_ptr().add(y * row),
                mapped.add(y * pitch),
                row,
            );
        }
    }
    let list = target.list();
    // SAFETY: an open list, live resources, a footprint inside the buffer.
    unsafe {
        if !fresh {
            list.ResourceBarrier(&[transition(
                texture,
                D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
                D3D12_RESOURCE_STATE_COPY_DEST,
            )]);
        }
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: 0,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Width: picture.width,
                        Height: picture.height,
                        Depth: 1,
                        RowPitch: pitch as u32,
                    },
                },
            },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        list.ResourceBarrier(&[transition(
            texture,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE,
        )]);
    }
    // Both resources have already been recorded on the list, even if a later
    // texture or descriptor heap fails to allocate before this frame is drawn.
    target.keep(texture);
    target.keep(&buffer);
    Ok(())
}

#[cfg(test)]
mod tests;
