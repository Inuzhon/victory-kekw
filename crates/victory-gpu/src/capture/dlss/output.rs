use super::*;

impl Submission {
    pub(crate) fn metadata(self) -> String {
        format!("submission={}\nsubmission_list={}\nsubmission_queue={:#x}\n", self.number, self.list, self.queue)
    }
}

/// Paired colour and depth captures retain the recent Present boundaries so
/// another readback on the same queue can be matched by its submission.
pub(crate) fn paired_window(frame: u64) -> bool {
    let until = PRESENT_LOG_UNTIL.load(Relaxed);
    until != 0 && frame <= until
}

pub(crate) fn present_boundary(frame: u64, last_submission: u64, queue: usize) {
    let window_boundary = matches!(Mode::from_env(), Mode::Region(_) | Mode::SlotsOnly(_))
        && SELECTION.lock().unwrap_or_else(|e| e.into_inner())
        .third_windows.iter().any(|&[first, last]| (first.saturating_sub(1)..=last).contains(&frame));
    if window_boundary || paired_window(frame) {
        tracing::info!(frame, last_submission, queue = format_args!("{queue:#x}"), "DLSS capture: host present boundary");
    }
}

pub(crate) struct Pair {
    pub(crate) id: u64,
    pub(crate) near_present: u64,
    pub(crate) utc_us: u128,
    pub(crate) capture_order: u64,
    pub(crate) submission: Option<Submission>,
    pub(crate) render: [u32; 2],
    pub(crate) display: [u32; 2],
    pub(crate) pre_exposure: f32,
    pub(crate) input: Readback,
    pub(crate) output: Readback,
    pub(crate) depth: Option<(Readback, bool)>,
}

impl Pair {
    pub(crate) fn new(
        id: u64, render: [u32; 2], display: [u32; 2], pre_exposure: f32,
        input: Readback, output: Readback, depth: Option<(Readback, bool)>,
    ) -> Self {
        Self {
            id,
            near_present: crate::queue::presented() + 1,
            utc_us: SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default().as_micros(),
            capture_order: CAPTURE_ORDER.fetch_add(1, Relaxed) + 1,
            submission: None,
            render,
            display,
            pre_exposure,
            input,
            output,
            depth,
        }
    }

    pub(crate) fn submitted(&mut self, submission: Submission) {
        self.submission = Some(submission);
    }
}

impl Readback {
    pub(crate) fn extent(&self) -> [u32; 2] {
        [self.footprint.Footprint.Width, self.footprint.Footprint.Height]
    }

    pub(crate) fn pixels(&self) -> windows::core::Result<Vec<u8>> {
        self.pixels_prefix(self.bytes_per_pixel)
    }

    pub(crate) fn pixels_prefix(&self, stored_bytes: usize) -> windows::core::Result<Vec<u8>> {
        let f = self.footprint.Footprint;
        let offset = self.footprint.Offset as usize;
        let pitch = f.RowPitch as usize;
        let row = f.Width as usize * self.bytes_per_pixel;
        let height = f.Height as usize;
        let end = offset + (height - 1) * pitch + row;
        let range = D3D12_RANGE { Begin: offset, End: end };
        let mut data = std::ptr::null_mut();
        let mut pixels = Vec::with_capacity(f.Width as usize * stored_bytes * height);
        // SAFETY: called after the list's fence. GetCopyableFootprints describes
        // exactly the allocation. Only actual row bytes, including in the last
        // row, belong to the texture; the final padding may not be allocated.
        unsafe {
            self.buffer.Map(0, Some(&range), Some(&mut data))?;
            let bytes = data.cast::<u8>();
            for y in 0..height {
                let source = std::slice::from_raw_parts(bytes.add(offset + y * pitch), row);
                if stored_bytes == self.bytes_per_pixel {
                    pixels.extend_from_slice(source);
                } else {
                    for pixel in source.chunks_exact(self.bytes_per_pixel) {
                        pixels.extend_from_slice(&pixel[..stored_bytes]);
                    }
                }
            }
            self.buffer.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        }
        Ok(pixels)
    }
}

pub(crate) struct ImageCapture {
    pub(crate) stage: &'static str,
    pub(crate) id: u64,
    pub(crate) metadata: String,
    pub(crate) first: (&'static str, Vec<u8>),
    pub(crate) second: Option<(&'static str, Vec<u8>)>,
    pub(crate) extra: Vec<(&'static str, Vec<u8>)>,
    pub(crate) arguments: Option<[u8; MESH_ARGUMENT_BYTES]>,
}

pub(crate) fn publish(pair: ImageCapture) {
    let Some(folder) = folder() else { return };
    static WRITER: OnceLock<mpsc::SyncSender<ImageCapture>> = OnceLock::new();
    let writer = WRITER.get_or_init(|| {
        // A slow disk may enqueue the entire regional window. The queue is
        // bounded by the two bursts and their byte budgets and need not block
        // the fence thread or drop a consecutive frame because it is full.
        let capacity = match Mode::from_env() {
            Mode::Region(region) => 2 * region.frames,
            _ => 24,
        };
        let (send, receive) = mpsc::sync_channel::<ImageCapture>(capacity);
        std::thread::Builder::new().name("victory-dlss-capture".into()).spawn(move || {
            while let Ok(pair) = receive.recv() {
                if let Err(error) = write_capture(folder, &pair) {
                    tracing::warn!(stage = pair.stage, id = pair.id, %error, "DLSS capture: write failed");
                }
            }
        }).ok();
        send
    });
    let (stage, id) = (pair.stage, pair.id);
    if let Err(error) = writer.try_send(pair) {
        let reason = match error {
            mpsc::TrySendError::Full(_) => "writer queue full",
            mpsc::TrySendError::Disconnected(_) => "writer unavailable",
        };
        tracing::warn!(stage, id, reason, "DLSS capture: pair skipped");
    }
}

/// Called once the GPU has executed this list. Own the bytes before allowing
/// that list and its readback allocations to be reused.
pub(crate) fn finished(pair: Pair) {
    let id = pair.id;
    if let Err(error) = (|| {
        let [iw, ih] = pair.input.extent();
        let [ow, oh] = pair.output.extent();
        let [rw, rh] = pair.render;
        let [dw, dh] = pair.display;
        let mut metadata = format!(
            "id={id}\nnear_present={}\nutc_us={}\npre_exposure={}\nformat=RGBA16F_LE\ninput={iw}x{ih}\noutput={ow}x{oh}\nrender={rw}x{rh}\ndisplay={dw}x{dh}\n",
            pair.near_present, pair.utc_us, pair.pre_exposure,
        );
        if let Some(submission) = pair.submission {
            metadata.push_str(&format!("capture_order={}\n", pair.capture_order));
            metadata.push_str(&submission.metadata());
        }
        let mut extra = Vec::new();
        if let Some((depth, inverted)) = &pair.depth {
            let [width, height] = depth.extent();
            match depth.pixels_prefix(4) {
                Ok(pixels) => {
                    metadata.push_str(&format!("depth={width}x{height}\ndepth_format=R32_FLOAT_LE\ndepth_inverted={inverted}\n"));
                    extra.push(("depth.f32le", pixels));
                }
                Err(error) => tracing::warn!(id, %error, "DLSS capture: input depth readback failed"),
            }
        }
        publish(ImageCapture {
            stage: "dlss",
            id,
            metadata,
            first: ("in.rgba16f", pair.input.pixels()?),
            second: Some(("out.rgba16f", pair.output.pixels()?)),
            extra,
            arguments: None,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, %error, "DLSS capture: readback failed");
    }
}

pub(crate) fn finished_gbuffer(samples: Vec<GBufferSample>) {
    let Ok([rt0, rt1]) = <[GBufferSample; 2]>::try_from(samples) else { return };
    let Some(submission) = rt0.submission.filter(|&order| Some(order) == rt1.submission) else { return };
    let [width, height] = rt0.readback.extent();
    if rt1.readback.extent() != [width, height] {
        return;
    }
    let id = rt0.capture_order;
    if let Err(error) = (|| {
        let [serial0, serial1] = rt0.targets.serials;
        let mut metadata = format!(
            "id={id}\nstage=intermediate_copy_source\nburst={}\nnear_present={}\nrt1_near_present={}\nrt0_capture_order={id}\nrt1_capture_order={}\nskin_pixel_shader={}\nsize={width}x{height}\nrt0_format={}\nrt1_format={}\nrt0_serial={serial0}\nrt1_serial={serial1}\n",
            rt0.burst, rt0.near_present, rt1.near_present, rt1.capture_order, rt0.targets.shader,
            rt0.readback.footprint.Footprint.Format.0, rt1.readback.footprint.Footprint.Format.0,
        );
        if let Some(serial) = rt0.targets.depth_serial {
            metadata.push_str(&format!("depth_serial={serial}\n"));
        }
        metadata.push_str(&submission.metadata());
        publish(ImageCapture {
            stage: "gbuffer",
            id,
            metadata,
            first: ("rt0.rgba8", rt0.readback.pixels()?),
            second: Some(("rt1.rgba8", rt1.readback.pixels()?)),
            extra: Vec::new(),
            arguments: None,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, %error, "G-buffer capture: readback failed");
    }
}

pub(crate) fn finished_gbuffer_depth(sample: DepthSample) {
    let Some(submission) = sample.submission else { return };
    let id = sample.capture_order;
    if let Err(error) = (|| {
        let [width, height] = sample.readback.extent();
        let [rt0, rt1] = sample.probe.targets.serials;
        let footprint = sample.readback.footprint.Footprint;
        let mut metadata = format!(
            "id={id}\nstage=depth_after_dsv_to_srv\nburst={}\nnear_present={}\ncapture_order={id}\nconsumer={DEPTH_CONSUMER}\nsize={width}x{height}\nformat=R32_FLOAT_LE\nsubresource=0\nsource_format={}\nfootprint_format={}\nrow_size_bytes={}\nrow_pitch_bytes={}\nfootprint_bytes_per_texel={}\ndepth_serial={}\nrt0_serial={rt0}\nrt1_serial={rt1}\n",
            sample.probe.burst, sample.near_present, sample.source_format, footprint.Format.0,
            sample.row_bytes, footprint.RowPitch, sample.readback.bytes_per_pixel, sample.probe.texture.serial,
        );
        metadata.push_str(&submission.metadata());
        publish(ImageCapture {
            stage: "gbuffer-depth",
            id,
            metadata,
            // Some D32S8 footprints include four more bytes per texel. The
            // first four hold the depth in both supported layouts.
            first: ("depth.f32le", sample.readback.pixels_prefix(4)?),
            second: None,
            extra: Vec::new(),
            arguments: None,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, %error, "G-buffer depth capture: readback failed");
    }
}

pub(crate) fn finished_gbuffer_pre_resolve(sample: PreResolveSample) {
    let Some(submission) = sample.submission else { return };
    let id = sample.capture_order;
    let ResolveConsumer { shader, stage, prefix } = *sample.consumer;
    if let Err(error) = (|| {
        let [width, height] = sample.readback.extent();
        let [rt0, rt1] = sample.targets.serials;
        let mut metadata = format!(
            "id={id}\nstage={stage}\nburst={}\nnear_present={}\ncapture_order={id}\nconsumer={shader}\nsize={width}x{height}\nformat=RGBA8_UNORM\nrt0_serial={rt0}\nrt1_serial={rt1}\n",
            sample.burst, sample.near_present,
        );
        if let Some([first, second, third]) = sample.draw_orders {
            metadata.push_str(&format!(
                "mesh={CBV_MESH}\nselected_draws=3\ndraw_orders={first},{second},{third}\nstate_before_copy=RENDER_TARGET\n",
            ));
        }
        metadata.push_str(&submission.metadata());
        publish(ImageCapture {
            stage: prefix,
            id,
            metadata,
            first: ("rt1.rgba8", sample.readback.pixels()?),
            second: None,
            extra: Vec::new(),
            arguments: None,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, consumer = shader, %error, "G-buffer pre-resolve capture: readback failed");
    }
}

pub(crate) fn finished_third_draw(sample: ThirdDrawSample) {
    let (Some((submission, [first, second, third])), Some([after_rt0, after_rt1])) = (sample.submission, sample.after)
        else { return };
    let id = sample.before_order;
    let ThirdDrawPrefix { burst, near_present, ordinal, .. } = sample.prefix;
    let (file_stage, metadata_stage) = if ordinal == 3 {
        ("gbuffer-third-draw", "rt01_around_third_execute_indirect")
    } else {
        ("gbuffer-early-draw", "rt01_around_early_execute_indirect")
    };
    if let Err(error) = (|| {
        use std::fmt::Write as _;

        let [before_rt0, before_rt1] = sample.before;
        let [width, height] = before_rt0.extent();
        let [rt0, rt1] = sample.serials;
        let [rt0_resource, rt1_resource] = sample.resource_formats;
        let [rt0_view, rt1_view] = sample.view_formats;
        let (rt0_footprint, rt1_footprint) = (before_rt0.footprint.Footprint.Format.0, before_rt1.footprint.Footprint.Format.0);
        let mut metadata = format!(
            "id={id}\nstage={metadata_stage}\nburst={burst}\nnear_present={}\n\
             capture_order={id}\nbefore_capture_order={id}\nnative_capture_order={}\nafter_capture_order={}\n\
             mesh={CBV_MESH}\nconsumer={CBV_PIXEL}\nnative_ordinal={ordinal}\nselected_draws=3\ndraw_orders={first},{second},{third}\n\
             size={width}x{height}\nformat=RGBA8_RAW\nsubresource=0\nrt0_serial={rt0}\nrt1_serial={rt1}\n\
             rt0_resource_format={rt0_resource}\nrt1_resource_format={rt1_resource}\nrt0_rtv_format={rt0_view}\nrt1_rtv_format={rt1_view}\n\
             rt0_footprint_format={rt0_footprint}\nrt1_footprint_format={rt1_footprint}\n",
            near_present.saturating_add(1), sample.native_order, sample.after_order,
        );
        if let Some(ThirdRegionSample { bounds: [x0, y0, x1, y1], source: [sw, sh], presents: [first, last] }) = sample.region {
            let _ = write!(metadata,
                "source_size={sw}x{sh}\nregion={x0},{y0},{x1},{y1}\nfirst_present={first}\nlast_present={last}\n");
            if slots::enabled() {
                let _ = writeln!(metadata, "view_heap_id={}", sample.arguments.view_heap_id);
            }
        }
        let args = sample.arguments;
        let _ = write!(metadata,
            "cmd_kind=DISPATCH_MESH\ncmd_argument_layout=XYZ_U32_LE\ncmd_max_count={}\ncmd_signature_stride={}\ncmd_scratch_step={}\n\
             cmd_argument_offset={:#x}\ncmd_argument_gpu_va={:#x}\nguest_arguments={:#x}\n\
             clamp_recorded_for_call={}\ncmd_depth_always={}\n",
            args.max_count, args.stride, args.scratch_step, args.offset, args.gpu_va, args.guest, u8::from(args.clamped),
            u8::from(sample.depth_always),
        );
        let mut arguments = None;
        let argument_status = match sample.argument_readback {
            None => "off",
            Some(Err(reason)) => reason,
            Some(Ok((buffer, order))) => match read_mesh_arguments(&buffer) {
                Some(bytes) => {
                    let [x, y, z] = std::array::from_fn(|i| u32::from_le_bytes(bytes[i * 4..][..4].try_into().unwrap()));
                    let _ = write!(metadata,
                        "cmd_argument_capture_order={order}\ncmd_argument_bytes={MESH_ARGUMENT_BYTES}\n\
                         cmd_argument_source_state=INDIRECT_ARGUMENT\ncmd_actual_groups={x},{y},{z}\ncmd_argument_raw_le=",
                    );
                    for byte in bytes {
                        let _ = write!(metadata, "{byte:02x}");
                    }
                    metadata.push('\n');
                    if ordinal != 3 {
                        arguments = Some(bytes);
                        let _ = writeln!(metadata, "cmd_argument_sidecar={file_stage}-{id:08}-args.u32le");
                    }
                    "post_execute"
                }
                None => "map_failed",
            },
        };
        let _ = writeln!(metadata, "cmd_argument_readback={argument_status}");
        if argument_status != "post_execute" {
            metadata.push_str("cmd_actual_groups=GPU_ONLY\n");
        }
        if let (Some((address, offset)), Some(guest)) = (args.counter, args.guest_count) {
            let _ = write!(metadata, "cmd_counter_present=1\ncmd_counter_gpu_va={address:#x}\ncmd_counter_offset={offset:#x}\nguest_count={guest:#x}\n");
        } else {
            metadata.push_str("cmd_counter_present=0\ncmd_counter_gpu_va=none\ncmd_counter_offset=none\nguest_count=none\n");
        }
        metadata.push_str(&submission.metadata());
        publish(ImageCapture {
            stage: file_stage,
            id,
            metadata,
            first: ("before-rt0.rgba8", before_rt0.pixels()?),
            second: Some(("before-rt1.rgba8", before_rt1.pixels()?)),
            extra: vec![("after-rt0.rgba8", after_rt0.pixels()?), ("after-rt1.rgba8", after_rt1.pixels()?)],
            arguments,
        });
        Ok::<(), windows::core::Error>(())
    })() {
        tracing::warn!(id, %error, "G-buffer third draw capture: readback failed");
    }
}

pub(crate) fn write_capture(folder: &Path, pair: &ImageCapture) -> io::Result<()> {
    let base = format!("{}-{:08}", pair.stage, pair.id);
    let second = pair.second.as_ref().map(|(suffix, pixels)| (*suffix, pixels.as_slice()));
    let extra = pair.extra.iter().map(|(suffix, pixels)| (*suffix, pixels.as_slice()));
    let arguments = pair.arguments.as_ref().map(|bytes| ("args.u32le", bytes.as_slice()));
    for (suffix, bytes) in [(pair.first.0, pair.first.1.as_slice())]
        .into_iter().chain(second).chain(extra).chain(arguments).chain([("txt", pair.metadata.as_bytes())])
    {
        std::fs::File::create_new(folder.join(format!("{base}-{suffix}")))?.write_all(bytes)?;
    }
    Ok(())
}
