use super::*;

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    pub(crate) size: usize,
    pub(crate) stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
pub(crate) fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    #[cfg(windows)]
    let mut graphics = host::GraphicsState::default();
    #[cfg(windows)]
    let mut has_depth_stencil = false;
    #[cfg(windows)]
    let event = loose_trace::begin(loose_trace::Operation::Stream);
    #[cfg(windows)]
    let mut root = 0;
    let mut at = 0;
    while desc.size.saturating_sub(at) >= 8 {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject of unknown size; the rest is ignored"
            );
            break;
        };
        if at.checked_add(size).is_none_or(|end| end > desc.size) {
            tracing::warn!(
                kind,
                at,
                size,
                stream = desc.size,
                "truncated pipeline subobject; the rest is ignored"
            );
            break;
        }
        if let Some(stage) = stage {
            // SAFETY: a shader subobject has its bytecode at +8 (may be unaligned).
            let code = unsafe { desc.stream.add(at + 8).cast::<Bytecode>().read_unaligned() };
            shaders.extend(copy(stage, &code));
        }
        #[cfg(windows)]
        if kind == 0 && event.is_some() && size <= desc.size - at {
            root = loose_trace::stream_root(desc.stream, at + 8);
        }
        #[cfg(windows)]
        {
            // SAFETY: a whole subobject of this kind lies at `at`.
            unsafe {
                graphics.read(kind, desc.stream.add(at))
            };
            has_depth_stencil |= matches!(kind, 11 | 21);
        }
        at += size;
    }
    #[cfg(windows)]
    graphics.apply_stream_defaults(has_depth_stencil);
    #[cfg(windows)]
    let trace = event.map(|event| loose_trace::Created::new(event, root, &shaders));
    hand_out(
        shaders,
        #[cfg(windows)]
        Some(Box::new(graphics)),
        #[cfg(windows)]
        trace,
        iid,
        out,
    )
}

#[cfg(all(test, windows))]
pub(crate) fn read_stream_graphics(stream: &[u8]) -> host::GraphicsState {
    let desc = StreamDesc {
        size: stream.len(),
        stream: stream.as_ptr(),
    };
    let mut out = std::ptr::null();
    assert_eq!(create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut out), object::S_OK);
    // SAFETY: `create_stream` returned one of our `Pipeline` objects.
    let g = unsafe { &*out.cast::<Pipeline>() }
        .host
        .graphics
        .as_deref()
        .expect("stream pipeline has graphics state")
        .clone();
    assert_eq!(release(out), 0);
    g
}

pub(crate) extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
pub(crate) extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// `GetInformationX(type, options, blob)` (0x58): the console
/// driver's facts about the pipeline's own native shader, its scratch size
/// per wave (type 0) or its symbol table (type 1). The host's translated
/// shaders have neither, so this fails with the blob null, as `_Out_`
/// asks (the generic stub left it as the caller had it); each type is
/// logged once. AMD's upscaler asks on Series S.
pub(crate) extern "system" fn information_x(
    _: This,
    kind: u32,
    _options: u64,
    out: *mut *mut std::ffi::c_void,
) -> HRESULT {
    use std::sync::atomic::{AtomicU32, Ordering};
    static ASKED: AtomicU32 = AtomicU32::new(0);
    if !out.is_null() {
        // SAFETY: the caller's out pointer.
        unsafe { out.write(std::ptr::null_mut()) };
    }
    if kind < 32 && ASKED.fetch_or(1 << kind, Ordering::Relaxed) & (1 << kind) == 0 {
        tracing::info!(
            kind,
            "GetInformationX: the console shader's information is not known here"
        );
    }
    object::E_NOTIMPL
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
pub(crate) static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[11] = information_x as *const (); // 0x58
    Table(f)
};
const _: () = assert!(object::slots(&FUNCTIONS) >= object::console_slots::PIPELINE);
