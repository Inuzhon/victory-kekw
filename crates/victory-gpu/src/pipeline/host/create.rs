use super::*;

impl HostPipeline {
    /// The library name [`HostPipeline::new`] would give this pipeline (the
    /// hash of its translated code, root signature and state), found without
    /// asking the driver for anything but the root signature; `None` where it
    /// would have none.
    pub(crate) fn name_of(shaders: &[Arc<Shader>], g: Option<&GraphicsState>) -> Option<String> {
        super::super::library::name_only(|| {
            let _ = HostPipeline::new(shaders, g);
        })
    }
}

impl HostPipeline {
    #[inline]
    pub(crate) fn trace_recorded(&self) {
        if let Some(trace) = crate::run_trace::recorder() {
            for stage in &self.stages {
                if let Some(counter) = &stage.trace { counter.recorded(trace); }
            }
        }
    }

    /// A host graphics pipeline with the state `g`, or one compute shader.
    pub(crate) fn new(shaders: &[Arc<Shader>], g: Option<&GraphicsState>) -> Option<HostPipeline> {
        Self::build(shaders, g, None)
    }

    /// Only a queued game pipeline has a later demand on which to retry.
    /// Offline warmers and direct callers retain their usual failure diagnostics.
    pub(crate) fn build(
        shaders: &[Arc<Shader>],
        g: Option<&GraphicsState>,
        mut driver_oom: Option<&mut bool>,
    ) -> Option<HostPipeline> {
        // For the report when the host device is removed: what this thread
        // has in the library from here on.
        super::super::library::label(format!("{shaders:?}"));
        let find = |stage| shaders.iter().find(|s| s.stage == stage);
        let compute = match shaders {
            [cs] if cs.stage == "compute" => Some(cs),
            _ => None,
        };
        if compute.is_none()
            && shaders
                .iter()
                .any(|s| !matches!(s.stage, "vertex" | "pixel" | "mesh" | "geometry"))
        {
            return refuse(
                "only vertex, mesh, geometry, pixel and compute stages are translated",
                shaders,
            );
        }
        let mesh = find("mesh");
        let geometry = find("geometry");
        let pixel = find("pixel");
        if mesh.is_some() && geometry.is_some() {
            return refuse("mesh and geometry stages in the same pipeline", shaders);
        }
        let stages = if let Some(cs) = compute {
            vec![(cs, D3D12_SHADER_VISIBILITY_ALL)]
        } else {
            let first = match (mesh, find("vertex")) {
                (Some(ms), _) => (ms, D3D12_SHADER_VISIBILITY_MESH),
                (None, Some(vs)) => (vs, D3D12_SHADER_VISIBILITY_VERTEX),
                (None, None) => return refuse("no vertex or mesh shader", shaders),
            };
            let mut stages = vec![first];
            stages.extend(pixel.map(|ps| (ps, D3D12_SHADER_VISIBILITY_PIXEL)));
            stages.extend(geometry.map(|gs| (gs, D3D12_SHADER_VISIBILITY_GEOMETRY)));
            stages
        };
        if mesh.is_some() && !host()?.mesh_shaders() {
            return refuse("the host GPU has no mesh shaders (or no shader model 6.6)", shaders);
        }
        for (s, _) in &stages {
            s.translated()?;
        }
        let host = host()?;

        let aniso_point_mip_supported = crate::sampler::aniso_point_mip(&host.device);

        // The root signature the translated shaders' bindings define.
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
        // The ranges table parameters point at, alive until the root
        // signature is made.
        let mut ranges: Vec<Box<D3D12_DESCRIPTOR_RANGE1>> = Vec::new();
        let mut samplers = Vec::new();
        let mut bound = Vec::new();
        for &(shader, visibility) in &stages {
            let t = &shader.translated()?.host;
            let mut stage = Stage {
                shader: shader.clone(),
                trace: crate::run_trace::recorder().and_then(|r| r.register(shader.stage, &shader.hash)),
                user_data: None,
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
            };
            let dwords = t.user_data_dwords();
            if dwords > 0 {
                stage.user_data = Some((params.len() as u32, dwords));
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Constants: D3D12_ROOT_CONSTANTS {
                            ShaderRegister: 0,
                            RegisterSpace: USER_DATA_SPACE,
                            Num32BitValues: dwords,
                        },
                    },
                    ShaderVisibility: visibility,
                });
            }
            for (slots, kind, out) in [
                (
                    &t.root_cbvs,
                    D3D12_ROOT_PARAMETER_TYPE_CBV,
                    &mut stage.root_cbvs,
                ),
                (
                    &t.root_srvs,
                    D3D12_ROOT_PARAMETER_TYPE_SRV,
                    &mut stage.root_srvs,
                ),
                (
                    &t.root_uavs,
                    D3D12_ROOT_PARAMETER_TYPE_UAV,
                    &mut stage.root_uavs,
                ),
            ] {
                for &slot in slots {
                    out.push(RootViewBinding::new(
                        slot, params.len() as u32, kind, &t.user_data,
                    ));
                    let uav = kind == D3D12_ROOT_PARAMETER_TYPE_UAV;
                    // Ours, not the title's, stay root descriptors: the
                    // table of strides, the directory of title memory by
                    // address and its fault notes.
                    let ours = if uav {
                        slot == victory_shader::emit::SLOT_FAULTS || slot == victory_shader::emit::SLOT_SAMPLED
                            || slot == victory_shader::emit::SLOT_MEET
                            || slot == victory_shader::emit::SLOT_PAIR_MISSES
                    } else {
                        slot == victory_shader::emit::SLOT_STRIDES
                            || slot == victory_shader::emit::SLOT_TABLE_STRIDES
                            || slot == victory_shader::emit::SLOT_VIEW_ADDRESSES
                            || slot == victory_shader::emit::SLOT_MEMORY
                            // (a hardware ray tracing structure, `VICTORY_HW_RT`)
                            || (victory_shader::emit::SLOT_TLAS_BASE..=victory_shader::emit::SLOT_TLAS_MAX)
                                .contains(&slot)
                    };
                    if (uav || kind == D3D12_ROOT_PARAMETER_TYPE_SRV) && !ours && bounded_root_srvs() {
                        // A one-view table: the view's size bounds the
                        // reads (and a root UAV's writes), which a root
                        // descriptor leaves unbounded.
                        // (Our own table of strides stays a descriptor.)
                        ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                            RangeType: if uav {
                                D3D12_DESCRIPTOR_RANGE_TYPE_UAV
                            } else {
                                D3D12_DESCRIPTOR_RANGE_TYPE_SRV
                            },
                            NumDescriptors: 1,
                            BaseShaderRegister: u32::from(slot),
                            RegisterSpace: ROOT_CBV_SPACE,
                            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                                | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                            OffsetInDescriptorsFromTableStart: 0,
                        }));
                        let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last()?;
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                                    NumDescriptorRanges: 1,
                                    pDescriptorRanges: range,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                        continue;
                    }
                    params.push(D3D12_ROOT_PARAMETER1 {
                        ParameterType: kind,
                        Anonymous: D3D12_ROOT_PARAMETER1_0 {
                            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                ShaderRegister: u32::from(slot),
                                RegisterSpace: ROOT_CBV_SPACE,
                                Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                            },
                        },
                        ShaderVisibility: visibility,
                    });
                }
            }
            super::super::samplers::know(&t.static_samplers);
            for (n, s) in t.static_samplers.iter().enumerate() {
                samplers.push(D3D12_STATIC_SAMPLER_DESC {
                    Filter: D3D12_FILTER(s.filter_for_host(aniso_point_mip_supported) as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                    MipLODBias: s.mip_lod_bias_for_host(),
                    MaxAnisotropy: s.max_anisotropy,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
                    BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
                    MinLOD: s.min_lod,
                    MaxLOD: s.max_lod,
                    ShaderRegister: n as u32,
                    RegisterSpace: SAMPLER_SPACE,
                    ShaderVisibility: visibility,
                });
            }
            bound.push(stage);
        }
        let signature = |params: &[D3D12_ROOT_PARAMETER1]| root_signature(&host.device, params, &samplers, compute.is_some());
        let mut launch_roots = None;
        let made = if mesh.is_some() && crate::launch::on() {
            let first = params.len();
            params.extend(crate::launch::params());
            match signature(&params) {
                Ok(root) => {
                    let first = first as u32;
                    launch_roots = Some([first, first + 1, first + 2]);
                    Ok(root)
                }
                Err(_) => signature(&params[..first]),
            }
        } else {
            signature(&params)
        };
        let (root, root_blob) = match made {
            Ok(root) => root,
            Err(e) => {
                let dxils: Vec<&[u8]> = stages.iter().filter_map(|(s, _)| s.translated()).map(|t| t.host.dxil.as_slice()).collect();
                super::super::refused::failed("root signature", shaders, &e, &dxils, driver_oom.as_deref_mut());
                return None;
            }
        };
        // Not from the library if it has static samplers whose places in the
        // driver's table may differ between runs; those `samplers::prime` made
        // hold theirs (`library::with_static_samplers`).
        let places = if samplers.is_empty() {
            None
        } else {
            let all: Vec<_> = stages.iter().filter_map(|(s, _)| s.translated()).flat_map(|t| t.host.static_samplers.iter().copied()).collect();
            super::super::samplers::primed_places(&all)
        };
        let _samplers = super::super::library::with_static_samplers(!samplers.is_empty(), places.as_deref());
        let stage_code = |shader: Option<&Arc<Shader>>| {
            shader.and_then(|s| s.translated()).map_or(
                D3D12_SHADER_BYTECODE::default(),
                |t| D3D12_SHADER_BYTECODE {
                    pShaderBytecode: t.host.dxil.as_ptr().cast(),
                    BytecodeLength: t.host.dxil.len(),
                },
            )
        };
        let code = |i: usize| stage_code(stages.get(i).map(|(s, _)| *s));
        if compute.is_some() {
            let original = code(0);
            let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                // SAFETY: a borrowed pointer the description never releases.
                pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                CS: original,
                ..Default::default()
            };
            let (_, made) = with_replacements(original, compute.and_then(replacement_code), shaders, |code| {
                desc.CS = code;
                let name = super::super::library::name("compute", &root_blob, &[&code_bytes(&code)], "");
                super::super::library::pipeline(
                    &name,
                    // SAFETY: the description points at live data.
                    |library, name| unsafe { library.LoadComputePipeline(name, &desc) },
                    // SAFETY: as above.
                    || unsafe { host.device.CreateComputePipelineState(&desc) },
                )
            });
            let pso = match made {
                Ok(pso) => pso,
                Err(_) if super::super::library::naming_only() => return None,
                Err(e) => {
                    let dxils: Vec<&[u8]> = stages.iter().filter_map(|(s, _)| s.translated()).map(|t| t.host.dxil.as_slice()).collect();
                    if super::super::refused::failed("compute", shaders, &e, &dxils, driver_oom.as_deref_mut()) {
                        return None;
                    }
                    // SAFETY: as above.
                    super::super::refused::retry(shaders, &dxils, || unsafe { host.device.CreateComputePipelineState(&desc) })?
                }
            };
            tracing::info!(?shaders, "host pipeline");
            crate::host::name(&pso, || format!("{shaders:?}"));
            return Some(HostPipeline {
                compute: true,
                mesh: false,
                launch: None,
                pso,
                #[cfg(feature = "diagnostics")]
                early_skin_depth_always: None,
                root,
                stages: bound,
                name: format!("{shaders:?}"),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                state: String::new(),
            });
        }
        let Some(g) = g else {
            return refuse("graphics state not kept (plain description)", shaders);
        };
        let depth_bounds = if g.depth_bounds {
            if host.depth_bounds() {
                true
            } else {
                static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                    tracing::warn!(
                        "a pipeline enables the depth bounds test, which the host GPU does not support: its draws pass at every depth"
                    );
                }
                false
            }
        } else {
            false
        };
        let state = g.describe();
        if mesh.is_some() {
            // "triangles": the stream names its topology since it did not
            // load from the library without one (see `mesh_pipeline`); a
            // new name keeps such entries, stored before, from being
            // looked up again.
            let mesh_shader = stages[0].0;
            let original_ms = code(0);
            let original_ps = code(1);
            let requires_link = mesh_shader.translated()?.mesh_requires_link;
            let linked = if requires_link {
                use crate::shader_cache::{linked_shader, MeshLink};
                let try_link = || {
                    let pixel = stages.get(1).map(|(pixel, _)| {
                        linked_shader(
                            &pixel.container,
                            MeshLink::Pixel { masked: pixel.masked },
                        )
                    }).transpose()?;
                    let pixel_dxil = pixel.as_ref().map(|pixel| pixel.dxil.as_slice());
                    let mesh = linked_shader(&mesh_shader.container, MeshLink::Mesh(pixel_dxil))?;
                    Ok::<_, String>((mesh, pixel))
                };
                match try_link() {
                    Ok(pair) => Some(pair),
                    Err(error) if victory_shader::emit::mesh_link_is_automatic() => {
                        tracing::warn!(%error, ?shaders, "mesh signature link failed; trying the original pipeline");
                        None
                    }
                    Err(error) => {
                        tracing::warn!(%error, ?shaders, "mesh signature link failed");
                        return None;
                    }
                }
            } else {
                None
            };
            let (mut ms, mut ps) = linked.as_ref().map_or((original_ms, original_ps), |(mesh, pixel)| {
                (bytecode(&mesh.dxil), pixel.as_ref().map_or(original_ps, |pixel| bytecode(&pixel.dxil)))
            });
            let mut signature_linked = linked.is_some();
            let none = D3D12_SHADER_BYTECODE::default();
            let make_mesh = |mesh, pixel| {
                let name = super::super::library::name(
                    "mesh triangles with AS subobject",
                    &root_blob,
                    &[&code_bytes(&mesh), &code_bytes(&pixel)],
                    &state,
                );
                mesh_pipeline(&host.device, &root, [none, mesh, pixel], g, depth_bounds, &name)
            };
            #[cfg(feature = "diagnostics")]
            let early_skin = mesh_shader.hash == crate::capture::dlss::CBV_MESH
                && stages.get(1).is_some_and(|(shader, _)| shader.hash == crate::capture::dlss::CBV_PIXEL);
            #[cfg(feature = "diagnostics")]
            let marked = early_skin
                .then(|| early_skin_normal_probe(&ms, &ps))
                .flatten()
                .and_then(|(mesh, pixel)| {
                    let replacement_mesh = mesh.map_or(ms, bytecode);
                    let replacement_pixel = bytecode(pixel);
                    match make_mesh(replacement_mesh, replacement_pixel) {
                        Ok(pso) => {
                            ms = replacement_mesh;
                            ps = replacement_pixel;
                            if let Some(bytes) = mesh {
                                tracing::info!(hash = %blake3::hash(bytes), "early skin normal probe: marked mesh shader accepted");
                            }
                            tracing::info!(hash = %blake3::hash(pixel), "early skin normal probe: marked pixel shader accepted");
                            Some(pso)
                        }
                        Err(error) => {
                            tracing::warn!(%error, "early skin normal probe: marked pipeline refused; using the original");
                            None
                        }
                    }
                });
            #[cfg(not(feature = "diagnostics"))]
            let marked = None;
            let made = if let Some(marked) = marked {
                Ok(marked)
            } else {
                let replacements = (!requires_link)
                    .then(|| replacement_pair((ms, ps), Some(mesh_shader), pixel)).flatten();
                let (effective, made) = with_replacements((ms, ps), replacements, shaders, |(ms, ps)| make_mesh(ms, ps));
                (ms, ps) = effective;
                made
            }.or_else(|error| {
                if !signature_linked || !victory_shader::emit::mesh_link_is_automatic() || super::super::library::naming_only() {
                    return Err(error);
                }
                tracing::warn!(%error, ?shaders, "linked mesh pipeline refused; trying the original pipeline");
                let pso = make_mesh(original_ms, original_ps)?;
                ms = original_ms;
                ps = original_ps;
                signature_linked = false;
                Ok(pso)
            });
            let pso = match made {
                Ok(pso) => pso,
                Err(_) if super::super::library::naming_only() => return None,
                Err(e) => {
                    let dxils: Vec<&[u8]> = stages.iter().filter_map(|(s, _)| s.translated()).map(|t| t.host.dxil.as_slice()).collect();
                    super::super::refused::failed("mesh", shaders, &e, &dxils, driver_oom.as_deref_mut());
                    return None;
                }
            };
            #[cfg(feature = "diagnostics")]
            let early_skin_depth_always = if early_skin && g.depth.DepthEnable.as_bool()
                && g.depth.DepthFunc == D3D12_COMPARISON_FUNC_GREATER_EQUAL && early_skin_depth_always_enabled()
            {
                let mut always = g.clone();
                always.depth.DepthFunc = D3D12_COMPARISON_FUNC_ALWAYS;
                let name = super::super::library::name(
                    "mesh triangles with depth always probe",
                    &root_blob,
                    &[&code_bytes(&ms), &code_bytes(&ps)],
                    &always.describe(),
                );
                match mesh_pipeline(&host.device, &root, [none, ms, ps], &always, depth_bounds, &name) {
                    Ok(variant) => {
                        tracing::info!(?shaders, "early skin depth probe: ALWAYS pipeline ready");
                        Some(variant)
                    }
                    Err(error) => {
                        tracing::warn!(%error, "early skin depth probe: ALWAYS pipeline refused");
                        None
                    }
                }
            } else {
                None
            };
            let launched = launch_roots.and_then(|roots| {
                let name = super::super::library::name(
                    "mesh launch",
                    &root_blob,
                    &[&code_bytes(&ms), &code_bytes(&ps), crate::launch::bytes()],
                    &state,
                );
                let stages = [crate::launch::code(), ms, ps];
                match mesh_pipeline(&host.device, &root, stages, g, depth_bounds, &name) {
                    Ok(launched) => Some((roots, launched)),
                    Err(e) => {
                        tracing::warn!(error = %e, ?shaders, "mesh launch pipeline refused; using the ordinary mesh pipeline");
                        None
                    }
                }
            });
            let (pso, launch) = match launched {
                Some((roots, launched)) => (launched, Some((roots, pso))),
                None => (pso, None),
            };
            tracing::info!(?shaders, signature_linked, launch = launch.is_some(), "host mesh pipeline");
            crate::host::name(&pso, || format!("{shaders:?}"));
            return Some(HostPipeline {
                compute: false,
                mesh: true,
                launch,
                pso,
                #[cfg(feature = "diagnostics")]
                early_skin_depth_always,
                root,
                stages: bound,
                name: format!("{shaders:?}"),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                state: String::new(),
            });
        }

        // A pipeline the title makes for rectangles gets a geometry stage
        // that completes each one from the three vertices the vertex
        // shader made. Without it (refused here or by the host) the draws
        // fall back on what `draw` does for rectangles.
        let mut rect_gs = None;
        if g.topology.0 == RECTANGLES {
            if geometry.is_some() {
                return refuse("a rectangle pipeline with a guest geometry stage", shaders);
            }
            let ps = pixel.and_then(|s| s.translated());
            let vs = &stages[0].0.translated()?.host.dxil;
            match victory_shader::emit::rect_list_gs(vs, ps.map(|t| &t.host.dxil[..])) {
                Ok(gs) => rect_gs = Some(gs),
                Err(e) => tracing::warn!(error = %e, ?shaders, "no rectangle geometry stage"),
            }
        }
        let vs = code(0);
        let ps = stage_code(pixel);
        let gs = stage_code(geometry);
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer the description never releases.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: vs,
            PS: ps,
            GS: rect_gs.as_ref().map_or(gs, |gs| {
                D3D12_SHADER_BYTECODE {
                    pShaderBytecode: gs.as_ptr().cast(),
                    BytecodeLength: gs.len(),
                }
            }),
            BlendState: host_blend(&g.blend, &g.targets),
            SampleMask: g.sample_mask,
            RasterizerState: g.rasterizer,
            DepthStencilState: g.depth,
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: g.inputs.as_ptr(),
                NumElements: g.inputs.len() as u32,
            },
            IBStripCutValue: g.strip_cut,
            // The console's rectangle and quad types draw as triangles on
            // the host (see `draw`).
            PrimitiveTopologyType: match g.topology.0 {
                RECTANGLES | QUADS => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                _ => g.topology,
            },
            NumRenderTargets: g.targets.NumRenderTargets,
            RTVFormats: g.targets.RTFormats,
            DSVFormat: g.depth_format,
            SampleDesc: g.samples,
            ..Default::default()
        };
        // A pipeline with the geometry stage has a name of its own in the
        // library; the others keep theirs.
        let name = |desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC, rectangle: Option<&Vec<u8>>| match rectangle {
            Some(rectangle) => super::super::library::name(
                "graphics rectangles",
                &root_blob,
                &[&code_bytes(&desc.VS), &code_bytes(&desc.PS), rectangle],
                &state,
            ),
            None if geometry.is_some() => super::super::library::name(
                "graphics geometry",
                &root_blob,
                &[&code_bytes(&desc.VS), &code_bytes(&desc.PS), &code_bytes(&desc.GS)],
                &state,
            ),
            None => super::super::library::name(
                "graphics",
                &root_blob,
                &[&code_bytes(&desc.VS), &code_bytes(&desc.PS)],
                &state,
            ),
        };
        let make = |desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC, name: &str| {
            if depth_bounds {
                return graphics_depth_bounds_pipeline(&host.device, &root, desc, g.depth1(), name);
            }
            super::super::library::pipeline(
                name,
                // SAFETY: the description points at live data.
                |library, name| unsafe { library.LoadGraphicsPipeline(name, desc) },
                // SAFETY: as above.
                || unsafe { host.device.CreateGraphicsPipelineState(desc) },
            )
        };
        let replacements = replacement_pair((vs, ps), Some(stages[0].0), pixel);
        let (_, mut made) = with_replacements((vs, ps), replacements, shaders, |(vs, ps)| {
            (desc.VS, desc.PS) = (vs, ps);
            make(&desc, &name(&desc, rect_gs.as_ref()))
        });
        if made.is_err() && super::super::library::naming_only() {
            return None;
        }
        if made.as_ref().is_err_and(|e| driver_oom.is_none() || e.code() != windows::Win32::Foundation::E_OUTOFMEMORY)
            && rect_gs.is_some() && !crate::memguard::deferred()
        {
            // The host refused the geometry stage: once more without it.
            tracing::warn!(?shaders, "host pipeline refused with the rectangle geometry stage");
            host.log_messages();
            desc.GS = D3D12_SHADER_BYTECODE::default();
            rect_gs = None;
            made = make(&desc, &name(&desc, None));
        }
        let pso = match made {
            Ok(pso) => pso,
            Err(e) => {
                let dxils: Vec<&[u8]> = stages.iter().filter_map(|(s, _)| s.translated()).map(|t| t.host.dxil.as_slice()).collect();
                if super::super::refused::failed("graphics", shaders, &e, &dxils, driver_oom) {
                    return None;
                }
                if depth_bounds {
                    return None;
                }
                // SAFETY: as above.
                super::super::refused::retry(shaders, &dxils, || unsafe { host.device.CreateGraphicsPipelineState(&desc) })?
            }
        };
        tracing::info!(?shaders, "host pipeline");
        crate::host::name(&pso, || format!("{shaders:?}"));
        tracing::debug!(
            ?shaders,
            depth = ?g.depth,
            depth_bounds,
            dsv = g.depth_format.0,
            targets = ?&g.targets.RTFormats[..g.targets.NumRenderTargets.min(8) as usize],
            blend = ?g.blend.RenderTarget[0],
            cull = g.rasterizer.CullMode.0,
            "host graphics state"
        );
        Some(HostPipeline {
            compute: false,
            mesh: false,
            launch: None,
            pso,
            #[cfg(feature = "diagnostics")]
            early_skin_depth_always: None,
            root,
            stages: bound,
            name: format!("{shaders:?}"),
            slots: g.slots(),
            inputs: g.elements(),
            rects: rect_gs.is_some(),
            state: {
                let (d, r, b) = (&g.depth, &g.rasterizer, &g.blend.RenderTarget[0]);
                let face = |f: &D3D12_DEPTH_STENCILOP_DESC| {
                    format!(
                        "fail {} depth-fail {} pass {} func {}",
                        f.StencilFailOp.0, f.StencilDepthFailOp.0, f.StencilPassOp.0, f.StencilFunc.0
                    )
                };
                let bounds = if depth_bounds { " bounds true" } else { "" };
                format!(
                    "depth {} write {} func {}{bounds}; stencil {} read {:#x} write {:#x} front [{}] back [{}]; cull {} front-ccw {}; blend {} src {} dst {} op {} mask {:#x}",
                    d.DepthEnable.as_bool(),
                    d.DepthWriteMask.0,
                    d.DepthFunc.0,
                    d.StencilEnable.as_bool(),
                    d.StencilReadMask,
                    d.StencilWriteMask,
                    face(&d.FrontFace),
                    face(&d.BackFace),
                    r.CullMode.0,
                    r.FrontCounterClockwise.as_bool(),
                    b.BlendEnable.as_bool(),
                    b.SrcBlend.0,
                    b.DestBlend.0,
                    b.BlendOp.0,
                    b.RenderTargetWriteMask
                )
            },
        })
    }
}

