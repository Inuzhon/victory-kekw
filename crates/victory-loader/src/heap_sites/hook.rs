use super::*;

/// The hooked form of `store` into `asm`: its address `a`; inside the heap,
/// the same store through our view, then the notes; outside, the store as it
/// was. `slow` is the code that asks for a block's way to our view. Every
/// register is put back; the flags too if `flags`.
#[allow(clippy::too_many_arguments)] // the cells, the slow call and the mirror each come from the caller
pub(crate) fn hooked(
    asm: &mut Asm,
    store: &Store,
    note: Note,
    flags: bool,
    cells: usize,
    slow: usize,
    mirror: usize,
    link: usize,
) -> Option<()> {
    if note == Note::Link {
        return link_call(asm, store, link);
    }
    // Three of rax, rcx, rdx, rbx, rsi, rdi that the store does not read.
    let free: Vec<u8> = [0u8, 1, 2, 3, 6, 7]
        .into_iter()
        .filter(|&r| Some(r) != store.source)
        .collect();
    let (a, c, d) = (free[0], free[1], free[2]);
    debug_assert!(a < 2);
    let (outside, have, add, end) = (asm.label(), asm.label(), asm.label(), asm.label());
    // Outside the heap (most of the title's stores at these places), one
    // register and the mirror of the heap's place by the stubs: compared and
    // gone before the rest is saved.
    if flags {
        asm.put(&[0x9c]); // pushfq
    }
    asm.put(&[0x50 | a]);
    asm.put(&store.lea(a));
    asm.rip(&[0x48, SUB_LOAD, 0x05 | a << 3], mirror)?; // sub a, [heap's first byte]: the offset
    asm.rip(&[0x48, CMP_LOAD, 0x05 | a << 3], mirror + 8)?; // cmp a, [its length]
    asm.jcc(JAE, outside);
    asm.put(&[0x50 | c, 0x50 | d]);
    asm.put(&[0x48, 0xb8 | c]); // mov c, cells
    asm.put(&(cells as u64).to_le_bytes());
    let pop = |asm: &mut Asm| {
        asm.put(&[0x58 | d, 0x58 | c]);
    };
    let pop_a = |asm: &mut Asm| {
        asm.put(&[0x58 | a]);
        if flags {
            asm.put(&[0x9d]); // popfq
        }
    };
    // d: what to add, from the block's entry.
    asm.put(&rr(MOV, a, d));
    asm.put(&shift(SHR, d, 16));
    asm.put(&shift(SHL, d, 3));
    asm.put(&rm(ADD_LOAD, d, c, DELTAS));
    asm.put(&rm(MOV_LOAD, d, d, 0));
    asm.put(&rr(TEST, d, d));
    asm.jcc(JNE, have);
    // Not known yet: asked for, the block's number in and the answer out on the stack.
    asm.put(&rr(MOV, a, d));
    asm.put(&shift(SHR, d, 16));
    asm.put(&[0x50 | d]);
    asm.rel(&[0xe8], slow)?;
    asm.put(&[0x58 | d]);
    asm.here(have);
    // 1: no view of ours, the title's address.
    asm.put(&[0x48, 0x83, 0xf8 | d, 1]); // cmp d, 1
    asm.jcc(JNE, add);
    asm.put(&rr(XOR, d, d));
    asm.here(add);
    asm.put(&rr(ADD, a, d));
    asm.put(&rm(ADD_LOAD, d, c, BASE));
    asm.put(&store.to(d));
    // The notes, after the bytes: the slot of the first byte and of the last.
    for last in [0, store.size - 1] {
        asm.put(&rr(MOV, a, d));
        if last != 0 {
            asm.put(&[0x48, 0x83, 0xc0 | d, last as u8]); // add d, last
        }
        asm.put(&shift(SHR, d, 5));
        asm.put(&rm(ADD_LOAD, d, c, SLOTS));
        asm.put(&[0xc6, d, note as u8]); // mov byte [d], note
    }
    // The block's marks: for the sync; for the watch by an exchange (a full
    // barrier: the bytes are seen before the mark is), and if that was not
    // set, the flag that some is.
    let told = asm.label();
    for table in [BLOCKS, TOLD] {
        asm.put(&rr(MOV, a, d));
        asm.put(&shift(SHR, d, 16));
        asm.put(&shift(SHL, d, LINE.trailing_zeros() as u8));
        asm.put(&rm(ADD_LOAD, d, c, table));
        if table == BLOCKS {
            asm.put(&[0xc6, d, 1]);
        }
    }
    // (`a` is rax or rcx, whose low byte needs no prefix.)
    asm.put(&[0xb8 | a, 1, 0, 0, 0]); // mov a32, 1
    asm.put(&[0x86, a << 3 | d]); // xchg [d], a8
    asm.put(&[0x84, 0xc0 | a << 3 | a]); // test a8, a8
    asm.jcc(JNE, told);
    asm.put(&[0xc6, 0x40 | c, ANY, 1]);
    asm.here(told);
    pop(asm);
    pop_a(asm);
    asm.jmp(end);
    asm.here(outside);
    pop_a(asm);
    asm.put(store.code);
    asm.here(end);
    Some(())
}

/// `vmovdqu` of ymm0 to ymm15 to (`op` 7Fh) or from (6Fh) `[rsp + 32 + 32k]`.
pub(crate) fn ymm_all(asm: &mut Asm, op: u8) {
    for k in 0..16u8 {
        asm.put(&[
            0xc5,
            if k < 8 { 0xfe } else { 0x7e },
            op,
            0x84 | (k & 7) << 3,
            0x24,
        ]);
        asm.put(&(32 + 32 * u32::from(k)).to_le_bytes());
    }
}

/// A store of 4 bytes made a call of `link(address, value)` (`extern "system"`),
/// every register, the vector registers whole and the flags put back. Not
/// for an address made with rdx, rbp or the stack pointer (the call's frame
/// changes them before the address is taken).
pub(crate) fn link_call(asm: &mut Asm, store: &Store, link: usize) -> Option<()> {
    let source = store.source?;
    let (base, index) = store.regs();
    if store.size != 4
        || link == 0
        || [base, index]
            .into_iter()
            .flatten()
            .any(|r| matches!(r, 2 | 4 | 5))
    {
        return None;
    }
    asm.put(&[0x9c]); // pushfq
    asm.put(&[0x55, 0x48, 0x89, 0xe5]); // push rbp ; mov rbp, rsp
    asm.put(&[
        0x50, 0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53,
    ]); // push rax, rcx, rdx, r8-r11
    asm.put(&[0x48, 0x83, 0xe4, 0xe0]); // and rsp, -32
    asm.put(&[0x48, 0x81, 0xec, 0x20, 0x02, 0, 0]); // sub rsp, 32 + 16 * 32
    ymm_all(asm, 0x7f);
    // The value in edx (rbp's from where it was pushed), then the address in rcx.
    if source == 5 {
        asm.put(&[0x8b, 0x55, 0x00]); // mov edx, [rbp]
    } else {
        let rex = if source >= 8 { vec![0x44] } else { vec![] };
        asm.put(&rex);
        asm.put(&[0x89, 0xc0 | (source & 7) << 3 | 2]); // mov edx, source
    }
    asm.put(&store.lea(1));
    asm.put(&[0x48, 0xb8]); // mov rax, link
    asm.put(&(link as u64).to_le_bytes());
    asm.put(&[0xff, 0xd0]); // call rax
    ymm_all(asm, 0x6f);
    asm.put(&[0x48, 0x8d, 0x65, 0xc8]); // lea rsp, [rbp-56]
    asm.put(&[
        0x41, 0x5b, 0x41, 0x5a, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59, 0x58,
    ]); // pop r11-r8, rdx, rcx, rax
    asm.put(&[0x5d, 0x9d]); // pop rbp ; popfq
    Some(())
}

/// The code the stubs call for a block's way to our view: the block's number
/// is on the stack above the return address, and what to add comes back in
/// its place. It calls `resolve` (`extern "system" fn(u64) -> u64`) with every
/// register but the flags put back, the vector registers whole.
pub(crate) fn slow(at: usize, resolve: usize) -> Option<Vec<u8>> {
    let mut asm = Asm::new(at);
    asm.put(&[0x55]); // push rbp
    asm.put(&[0x48, 0x89, 0xe5]); // mov rbp, rsp
    asm.put(&[
        0x50, 0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x41, 0x52, 0x41, 0x53,
    ]); // push rax, rcx, rdx, r8-r11
    asm.put(&[0x48, 0x83, 0xe4, 0xe0]); // and rsp, -32
    asm.put(&[0x48, 0x81, 0xec, 0x20, 0x02, 0, 0]); // sub rsp, 32 + 16 * 32
    let ymm = |asm: &mut Asm, op: u8| {
        for k in 0..16u8 {
            // vmovdqu [rsp + 32 + 32k], ymmk (or back)
            asm.put(&[
                0xc5,
                if k < 8 { 0xfe } else { 0x7e },
                op,
                0x84 | (k & 7) << 3,
                0x24,
            ]);
            asm.put(&(32 + 32 * u32::from(k)).to_le_bytes());
        }
    };
    ymm(&mut asm, 0x7f);
    asm.put(&[0x48, 0x8b, 0x4d, 0x10]); // mov rcx, [rbp+16]
    asm.put(&[0x48, 0xb8]); // mov rax, resolve
    asm.put(&(resolve as u64).to_le_bytes());
    asm.put(&[0xff, 0xd0]); // call rax
    asm.put(&[0x48, 0x89, 0x45, 0x10]); // mov [rbp+16], rax
    ymm(&mut asm, 0x6f);
    asm.put(&[0x48, 0x8d, 0x65, 0xc8]); // lea rsp, [rbp-56]
    asm.put(&[
        0x41, 0x5b, 0x41, 0x5a, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59, 0x58,
    ]); // pop r11-r8, rdx, rcx, rax
    asm.put(&[0x5d, 0xc3]); // pop rbp ; ret
    asm.done()
}

/// The code at `to` for `site`, whose span the title has at `at`: the span's
/// instructions, each store hooked, then back to the title's code. `mirror`:
/// the heap's first byte and length as the stubs compare them (16 bytes near
/// the stubs, kept by `victory-gpu` beside the cells). (The tests'; `apply` makes them from
/// the bytes it finds.)
#[cfg(test)]
pub(crate) fn stub(
    site: &Site,
    window: &[u8],
    at: usize,
    to: usize,
    cells: usize,
    slow: usize,
    mirror: usize,
) -> Option<Vec<u8>> {
    stub_with(site, window, window, at, to, cells, slow, mirror, 0)
}

/// The register a `mov r64, gs:[58h]` at the start of `code` loads: the title's load of its
/// thread's TLS array, as `crate::tls` finds them (the same bytes).
pub(crate) fn tls_load(code: &[u8]) -> Option<u8> {
    let c = code.get(..9)?;
    let reg = c[3] >> 3 & 7 | (c[1] & 4) << 1;
    (c[0] == 0x65
        && matches!(c[1], 0x48 | 0x4c)
        && c[2] == 0x8b
        && c[3] & 0xc7 == 0x04
        && c[4..] == [0x25, 0x58, 0, 0, 0]
        && reg != 4)
        .then_some(reg)
}

/// What `crate::tls` makes of such a load (when the image's TLS index is not 0): `call thunk;
/// nop dword [rax]`. The thunk's address, `code` being at `at`.
pub(crate) fn tls_call(code: &[u8], at: usize) -> Option<usize> {
    let c = code.get(..9)?;
    (c[0] == 0xe8 && c[5..] == [0x0f, 0x1f, 0x40, 0x00]).then(|| {
        (at + 5).wrapping_add_signed(i32::from_le_bytes(c[1..5].try_into().unwrap()) as isize)
    })
}

/// [`stub`], with `table` the window as the site's row describes it (its bytes, read back by
/// [`Site::window`]) and `found` the image's bytes at the same place (the title's, but for the
/// TLS-array loads `crate::tls` redirected, which the stub calls the same thunk for), and
/// `link` the function [`Note::Link`] stores call.
#[allow(clippy::too_many_arguments)] // `stub`'s, and what the pool hooks and the TLS add
pub(crate) fn stub_with(
    site: &Site,
    table: &[u8],
    found: &[u8],
    at: usize,
    to: usize,
    cells: usize,
    slow: usize,
    mirror: usize,
    link: usize,
) -> Option<Vec<u8>> {
    let span = table.get(site.span..site.span + site.span_len())?;
    let now = found.get(site.span..site.span + site.span_len())?;
    let mut asm = Asm::new(to);
    let mut offset = 0;
    for insn in site.insns {
        match *insn {
            Insn::Plain(n) => match (
                n,
                tls_load(&span[offset..]),
                tls_call(&now[offset..], at + offset),
            ) {
                // A redirected TLS-array load: the same thunk, called through the register it
                // loads (which the thunk sets without reading); the flags and the stack as
                // the call in the image leaves them.
                (9, Some(reg), Some(thunk)) => {
                    asm.put(&[0x48 | reg >> 3, 0xb8 | reg & 7]);
                    asm.put(&(thunk as u64).to_le_bytes());
                    if reg >= 8 {
                        asm.put(&[0x41]);
                    }
                    asm.put(&[0xff, 0xd0 | reg & 7]);
                }
                _ => asm.put(span.get(offset..offset + n)?),
            },
            Insn::Relative(n, disp) => {
                let code = span.get(offset..offset + n)?;
                let old = i32::from_le_bytes(code.get(disp..disp + 4)?.try_into().ok()?);
                let target = (at + offset + n) as i64 + i64::from(old);
                let new = i32::try_from(target - (asm.at + asm.code.len() + n) as i64).ok()?;
                asm.put(&code[..disp]);
                asm.put(&new.to_le_bytes());
                asm.put(&code[disp + 4..]);
            }
            Insn::Store(n, note) => {
                let store = decode(span.get(offset..offset + n)?)?;
                if store.code.len() != n {
                    return None;
                }
                hooked(
                    &mut asm,
                    &store,
                    note,
                    site.flags_live,
                    cells,
                    slow,
                    mirror,
                    link,
                )?;
            }
        }
        offset += insn.len();
    }
    asm.rel(&[0xe9], at + offset)?;
    asm.done()
}
