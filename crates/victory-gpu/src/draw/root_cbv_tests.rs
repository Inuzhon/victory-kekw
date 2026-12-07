use super::root_view_len;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMPUTE_PIPELINE_STATE_DESC, D3D12_SHADER_BYTECODE, ID3D12PipelineState,
    ID3D12RootSignature,
};
use windows::core::s;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc,
    VirtualFree,
};

/// End-to-end D3D12 verification for `root_view_len` on root CBVs:
/// - unaligned loose root CBVs (both inside a cell abutting an uncommitted
///   page and near a 4 MiB cell boundary, including `VICTORY_WINDOW_REACH_KB=0`)
///   allocate no `shadow::LOOSE` window for their address, return a 256-byte
///   aligned scratch GPU VA, copy exact committed bytes, and zero-fill past
///   uncommitted boundaries;
/// - small (`< 64 KiB`) registered `BUFFERS` entries still hit `BUFFERS`
///   for both aligned and unaligned offsets without touching `LOOSE`;
/// - aligned loose root CBV near a 4 MiB cell boundary binds directly through
///   the shared `shadow::find(_, 0)` loose window with exact bytes.
#[test]
fn root_cbv_scratch_small_registered_and_aligned_loose_read_exact_bytes() {
    let Some(host) = crate::host::host() else {
        return; // no host GPU
    };

    // Reserve 12 MiB of exclusive virtual address space so `[cell0, cell0 + 8 MiB)`
    // contains two complete 4 MiB cells owned exclusively by this test (isolated
    // from any unrelated concurrent test's `LOOSE` allocations).
    let window = crate::shadow::TEST_WINDOW as usize;
    let reserve_len = 3 * window;
    const PAGE: usize = 4096;
    // SAFETY: reserving fresh virtual address space for synthetic testing.
    let base = unsafe { VirtualAlloc(std::ptr::null(), reserve_len, MEM_RESERVE, PAGE_NOACCESS) } as usize;
    assert_ne!(base, 0);
    let cell0 = (base + window - 1) & !(window - 1);
    let cell1 = cell0 + window;
    assert!(cell1 + window <= base + reserve_len);

    // Commit ONLY:
    // - the first 4 KiB page of `cell0` (`cell0 + PAGE` stays uncommitted)
    // - the last 4 KiB page of `cell0` right before the 4 MiB boundary (`cell1` stays uncommitted!)
    // - a 4 KiB page at `cell0 + 0x1_0000` for the small registered buffer test
    for page in [cell0, cell1 - PAGE, cell0 + 0x1_0000] {
        // SAFETY: each page lies inside our reserved 12 MiB region.
        let p = unsafe { VirtualAlloc(page as *mut _, PAGE, MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_eq!(p, page);
    }

    const UNALIGNED_OFF: usize = 0x10;
    let unaligned = cell0 + UNALIGNED_OFF;
    let near_end_unaligned = cell1 - PAGE + UNALIGNED_OFF;
    const COMMITTED_WORDS: usize = (PAGE - UNALIGNED_OFF) / 4; // 1020 u32s = 4080 B
    const READ_WORDS: usize = 1040; // 4160 B -> crosses 80 B into the uncommitted page
    let expected_word = |i: usize| -> u32 { 0x5a00_0001u32.wrapping_add((i as u32).wrapping_mul(0x0101_0003)) };
    let expected_near_end = |i: usize| -> u32 { 0x7c00_0001u32.wrapping_add((i as u32).wrapping_mul(0x0001_0007)) };
    // SAFETY: both pages are committed read-write memory of `PAGE` bytes.
    unsafe {
        let s0 = std::slice::from_raw_parts_mut(unaligned as *mut u32, COMMITTED_WORDS);
        for (i, slot) in s0.iter_mut().enumerate() {
            *slot = expected_word(i);
        }
        let s1 = std::slice::from_raw_parts_mut(near_end_unaligned as *mut u32, COMMITTED_WORDS);
        for (i, slot) in s1.iter_mut().enumerate() {
            *slot = expected_near_end(i);
        }
        let reg_words = std::slice::from_raw_parts_mut((cell0 + 0x1_0000) as *mut u32, PAGE / 4);
        for (i, slot) in reg_words.iter_mut().enumerate() {
            *slot = 0xa300_0000u32.wrapping_add(i as u32);
        }
    }

    // Compile a tiny compute shader that copies `dword_count` (<= 1040) u32s
    // from root CBV b0 into root UAV u0, bounding GPU loads strictly to the
    // bytes available in the bound CBV for each test case.
    const SHADER: &[u8] = br#"
#define RS "RootConstants(num32BitConstants=1, b1), CBV(b0), UAV(u0)"
cbuffer Params : register(b1) { uint dword_count; };
cbuffer Cb : register(b0) { uint4 cb_data[260]; };
RWStructuredBuffer<uint> out_buf : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void cs(uint3 tid : SV_DispatchThreadID) {
uint i = tid.x;
if (i < dword_count) {
    uint4 v = cb_data[i >> 2];
    uint lane = i & 3;
    out_buf[i] = lane == 0 ? v.x : (lane == 1 ? v.y : (lane == 2 ? v.z : v.w));
}
}
"#;
    // SAFETY: compiles a valid CS_5_1 shader and creates its root signature and PSO on `host.device`.
    let (root_sig, pso) = unsafe {
        let mut blob: Option<ID3DBlob> = None;
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            s!("root_cbv"),
            None,
            None,
            s!("cs"),
            s!("cs_5_1"),
            0,
            0,
            &mut blob,
            None,
        )
        .expect("compile compute shader");
        let cs = blob.unwrap();
        let cs_bytes = std::slice::from_raw_parts(cs.GetBufferPointer().cast::<u8>(), cs.GetBufferSize());
        let root_sig: ID3D12RootSignature = host.device.CreateRootSignature(0, cs_bytes).expect("root signature");
        let pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root_sig),
            CS: D3D12_SHADER_BYTECODE {
                pShaderBytecode: cs.GetBufferPointer(),
                BytecodeLength: cs.GetBufferSize(),
            },
            ..Default::default()
        };
        let pso: ID3D12PipelineState = host.device.CreateComputePipelineState(&pso_desc).expect("compute PSO");
        (root_sig, pso)
    };

    let run_readback = |list: &crate::host::HostList, cbv_gpu: u64, dword_count: usize| -> Vec<u32> {
        assert!(dword_count > 0 && dword_count <= READ_WORDS);
        let (out_buf, out_ptr) = host.shared_buffer((dword_count * 4) as u64).expect("shared UAV");
        // SAFETY: open command list, valid root signature/PSO, 256-byte aligned CBV VA, and UAV buffer.
        unsafe {
            list.list.SetComputeRootSignature(&root_sig);
            list.list.SetPipelineState(&pso);
            list.list.SetComputeRoot32BitConstant(0, dword_count as u32, 0);
            list.list.SetComputeRootConstantBufferView(1, cbv_gpu);
            list.list.SetComputeRootUnorderedAccessView(2, out_buf.GetGPUVirtualAddress());
            list.list.Dispatch(dword_count.div_ceil(64) as u32, 1, 1);
        }
        list.close();
        host.execute(&[list]);
        assert_eq!(host.log_messages(), None);
        // SAFETY: `out_ptr` is mapped for `dword_count * 4` bytes and GPU execution has finished.
        unsafe { std::slice::from_raw_parts(out_ptr.cast::<u32>(), dword_count).to_vec() }
    };

    let is_grow = crate::shadow::is_grow_for_test();

    // 1. Unaligned loose root CBV near an uncommitted 4 KiB page boundary:
    //    when `!grow()`, must allocate no LOOSE window covering `unaligned`,
    //    return aligned scratch GPU VA, and read exact bytes + zero tail.
    assert_eq!(crate::shadow::loose_covering(unaligned as u64), None);
    let list = host.new_list().expect("host list");
    let (gpu, refreshed) = root_view_len(&list, unaligned as u64, false).expect("unaligned loose root CBV");
    assert_eq!(refreshed, None, "unaligned loose root CBV must go through scratch");
    assert_eq!(gpu % 256, 0, "scratch root CBV GPU VA must be 256-byte aligned");
    if !is_grow {
        assert_eq!(
            crate::shadow::loose_covering(unaligned as u64),
            None,
            "unaligned loose root CBV must not allocate any LOOSE window"
        );
    }
    let avail1 = crate::shadow::expected_root_cbv_scratch_len(unaligned as u64);
    let words1 = READ_WORDS.min((avail1 / 4) as usize);
    let got = run_readback(&list, gpu, words1);
    for (i, &w) in got[..COMMITTED_WORDS].iter().enumerate() {
        assert_eq!(w, expected_word(i), "committed word mismatch at index {i}");
    }
    assert!(
        got[COMMITTED_WORDS..].iter().all(|&w| w == 0),
        "bytes past uncommitted page boundary must be zero-filled"
    );

    // 2. Unaligned loose root CBV near the 4 MiB cell boundary (`cell1 - 4096 + 0x10`):
    //    preserves exact pre-patch scratch length (4080 B under VICTORY_WINDOW_REACH_KB=0,
    //    64 KiB under default 2 MiB reach), allocates no LOOSE window when `!grow()`,
    //    and bounds GPU loads strictly to the available bytes.
    if !is_grow {
        assert_eq!(crate::shadow::loose_covering(near_end_unaligned as u64), None);
    }
    let list_near = host.new_list().expect("host list near cell end");
    let (gpu_near, refreshed_near) =
        root_view_len(&list_near, near_end_unaligned as u64, false).expect("near-end unaligned loose root CBV");
    assert_eq!(refreshed_near, None);
    assert_eq!(gpu_near % 256, 0);
    if !is_grow {
        assert_eq!(crate::shadow::loose_covering(near_end_unaligned as u64), None);
    }
    let avail_near = crate::shadow::expected_root_cbv_scratch_len(near_end_unaligned as u64);
    let words_near = READ_WORDS.min((avail_near / 4) as usize);
    let got_near = run_readback(&list_near, gpu_near, words_near);
    for (i, &w) in got_near[..COMMITTED_WORDS].iter().enumerate() {
        assert_eq!(w, expected_near_end(i), "near-end committed word mismatch at index {i}");
    }
    assert!(
        got_near[COMMITTED_WORDS..].iter().all(|&w| w == 0),
        "bytes past uncommitted cell boundary must be zero-filled"
    );

    // 3. Small (< 64 KiB) registered title buffer: aligned and unaligned offsets
    //    must both hit BUFFERS (clamped to remaining length) without touching LOOSE.
    let reg_start = (cell0 + 0x1_0000) as u64;
    let reg_len = PAGE as u64;
    crate::shadow::register(0x2024_d001, reg_start, reg_len);

    let list2 = host.new_list().expect("host list 2");
    let (gpu_reg_aligned, len_reg_aligned) =
        root_view_len(&list2, reg_start, false).expect("aligned registered root CBV");
    assert_eq!(gpu_reg_aligned % 256, 0);
    assert_eq!(len_reg_aligned, Some(reg_len));
    if !is_grow {
        assert_eq!(crate::shadow::loose_covering(reg_start), None);
    }
    let got_reg = run_readback(&list2, gpu_reg_aligned, (reg_len / 4) as usize);
    assert_eq!(got_reg[0], 0xa300_0000);
    assert_eq!(got_reg[1023], 0xa300_0000 + 1023);

    let list3 = host.new_list().expect("host list 3");
    let (gpu_reg_unaligned, len_reg_unaligned) =
        root_view_len(&list3, reg_start + 0x20, false).expect("unaligned registered root CBV");
    assert_eq!(gpu_reg_unaligned % 256, 0);
    assert_eq!(len_reg_unaligned, None);
    if !is_grow {
        assert_eq!(crate::shadow::loose_covering(reg_start + 0x20), None);
    }
    let got_reg_unaligned = run_readback(&list3, gpu_reg_unaligned, ((reg_len - 0x20) / 4) as usize);
    assert_eq!(got_reg_unaligned[0], 0xa300_0000 + 8);
    assert_eq!(got_reg_unaligned[1015], 0xa300_0000 + 1023);

    crate::shadow::unregister(0x2024_d001, reg_start);

    // 4. Aligned loose root CBV starting 256 bytes before the 4 MiB cell boundary:
    //    binds directly through the shared `shadow::find(_, 0)` loose window,
    //    and bounds GPU loads strictly to the bytes left in that window
    //    (e.g. 64 dwords = 256 B under `VICTORY_WINDOW_REACH_KB=0`).
    let aligned_loose = (cell1 - 256) as u64;
    let uav_shadow = crate::shadow::find(aligned_loose, 0).expect("shared loose window");
    let expected_aligned_len = uav_shadow.left(aligned_loose).min(crate::shadow::ROOT_CBV_LEN);
    let list4 = host.new_list().expect("host list 4");
    let (gpu_aligned_loose, len_aligned_loose) =
        root_view_len(&list4, aligned_loose, false).expect("aligned loose root CBV");
    assert_eq!(gpu_aligned_loose, uav_shadow.gpu(aligned_loose));
    assert_eq!(gpu_aligned_loose % 256, 0);
    assert_eq!(len_aligned_loose, Some(expected_aligned_len));
    let words_aligned = READ_WORDS.min((expected_aligned_len / 4) as usize);
    let got_aligned_loose = run_readback(&list4, gpu_aligned_loose, words_aligned);
    // `aligned_loose = cell1 - 256` starts at word index `(PAGE - 256 - UNALIGNED_OFF) / 4` of `s1`.
    let word_start = (PAGE - 256 - UNALIGNED_OFF) / 4;
    for i in 0..64 {
        assert_eq!(
            got_aligned_loose[i],
            expected_near_end(word_start + i),
            "aligned boundary CBV mismatch at word {i}"
        );
    }
    assert!(
        got_aligned_loose[64..].iter().all(|&w| w == 0),
        "bytes past uncommitted cell1 boundary must be zero-filled"
    );

    // Clean up the test's own LOOSE window(s) and free virtual memory.
    let (win_start, win_len) = uav_shadow.span();
    drop(uav_shadow);
    crate::shadow::remove_loose_for_test(win_start, win_len);
    if let Some((s, l)) = crate::shadow::loose_covering(unaligned as u64) {
        crate::shadow::remove_loose_for_test(s, l);
    }
    // SAFETY: `base` came from `VirtualAlloc` and all GPU work has completed.
    unsafe {
        VirtualFree(base as *mut _, 0, MEM_RELEASE);
    }
}
