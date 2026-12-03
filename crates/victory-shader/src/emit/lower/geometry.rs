//! A single-stream triangle GS. Each legacy RDNA2 GS lane is one input
//! primitive. Its ESGS inputs arrive as three dword offsets packed into
//! VGPRs 0 and 1 (the GFX9+ merged-stage ABI). A non-NGG GS writes its own
//! GSVS export record and sends emit/cut messages. DXIL gives each invocation
//! the input vertices and its own output stream directly.
//!
//! The current path takes the straight-line three-vertex form. The addresses
//! are represented by private vertex offsets, and only the stores to one
//! export record are accepted. LDS used as shared memory is a different ABI.

use super::{Attr, Bin, Cast, EXEC, Fields, Inst, Lower, Operand, Program, Reg, V, Value, Why};
use crate::emit::container::SigElement;
use crate::ir::Exit;

const INPUT_STRIDE_DWORDS: u32 = 16;
const INPUT_STRIDE_BYTES_SHIFT: u32 = 6;
const VERTICES: usize = 3;
const EMIT_STREAM_ZERO: u16 = 0x22;
const CUT_STREAM_ZERO: u16 = 0x12;
const GEOMETRY_DONE: u16 = 0x03;

pub(super) fn primitive_masks(program: &Program) -> Result<[Value; 2], Why> {
    let [block] = program.blocks.as_slice() else {
        return Err("geometry control flow beyond one straight-line triangle");
    };
    if block.exit != Exit::End || !block.phis.is_empty() {
        return Err("geometry control flow beyond one straight-line triangle");
    }
    let s0 = Operand::Scalar { code: 0, dwords: 1 };
    let info = Operand::Scalar { code: 3, dwords: 1 };
    let exec = Operand::Scalar {
        code: EXEC as u8,
        dwords: 2,
    };
    let prologue: [(&str, Option<Operand>, &[Operand]); 4] = [
        (
            "s_bfe_i32",
            Some(s0),
            &[info, Operand::Literal(0x0008_0008)],
        ),
        ("s_bfm_b64", Some(exec), &[s0, Operand::Const(128)]),
        ("s_cmp_eq_u32", None, &[s0, Operand::Const(192)]),
        ("s_cselect_b64", Some(exec), &[Operand::Const(193), exec]),
    ];
    let mut entry = block
        .insts
        .iter()
        .skip_while(|i| matches!(i.name(), "v_nop" | "s_inst_prefetch"));
    for (name, dst, src) in prologue {
        let Some(inst) = entry.next() else {
            return Err("a geometry program without its primitive count prologue");
        };
        if inst.name() != name
            || inst.fields
                != (Fields::Sop {
                    dst,
                    src: src.to_vec(),
                    imm: None,
                })
        {
            return Err("a geometry EXEC prologue other than the primitive count");
        }
    }
    let mut messages = Vec::new();
    for inst in &block.insts {
        if inst.name() == "s_sendmsg"
            && let Fields::Sopp { imm } = inst.fields
        {
            messages.push(imm);
        }
    }
    let masks: Vec<_> = block
        .insts
        .iter()
        .filter(|i| i.write(Reg::S(EXEC)).is_some() || i.write(Reg::S(EXEC + 1)).is_some())
        .collect();
    let [partial, selected] = masks.as_slice() else {
        return Err("a geometry stream or EXEC pattern beyond one triangle");
    };
    if messages
        != [
            EMIT_STREAM_ZERO,
            EMIT_STREAM_ZERO,
            EMIT_STREAM_ZERO,
            CUT_STREAM_ZERO,
            GEOMETRY_DONE,
        ]
    {
        return Err("a geometry stream beyond one triangle");
    }
    let mask = |i: &Inst| {
        i.write(Reg::S(EXEC))
            .ok_or("a geometry program without a primitive mask")
    };
    Ok([mask(partial)?, mask(selected)?])
}

/// The hardware's primitive offsets are dwords. Use independent slots of
/// 16 dwords and recover the vertex index after the guest's shift to bytes.
pub(super) fn input(reg: Reg, wave64: bool) -> Option<u32> {
    match reg {
        Reg::V(0) => Some(INPUT_STRIDE_DWORDS << 16),
        Reg::V(1) => Some(2 * INPUT_STRIDE_DWORDS),
        Reg::S(2) => Some(0), // the base of the output ring, private in DXIL
        Reg::S(3) => Some(if wave64 { 64 << 8 } else { 32 << 8 }),
        _ => None,
    }
}

pub(super) struct Stream {
    pub(super) primitive_masks: [Value; 2],
    row_words: usize,
    words: Vec<Option<V>>,
    base: Option<Value>,
    emitted: usize,
}

impl Stream {
    pub(super) fn new(outputs: &[SigElement], primitive_masks: [Value; 2]) -> Self {
        let rows = outputs
            .iter()
            .filter_map(|e| e.row)
            .max()
            .map_or(0, |row| row as usize + 1);
        let row_words = 4 * rows;
        Self {
            primitive_masks,
            row_words,
            words: vec![None; VERTICES * row_words],
            base: None,
            emitted: 0,
        }
    }
}

impl Lower<'_> {
    pub(super) fn geometry_lds(&mut self, inst: &Inst) -> Result<(), Why> {
        let Fields::Ds {
            dst,
            addr: Some(addr),
            data,
            offset0,
            offset1,
            gds: false,
        } = &inst.fields
        else {
            return Err("a geometry ring access without an LDS address");
        };
        let block = self.cur;
        match inst.name() {
            "ds_read_b32" | "ds_read2_b32" => {
                let Some(Operand::Vector { reg, .. }) = dst else {
                    return Err("a geometry input without a VGPR destination");
                };
                let base = self.vgprs(inst, addr, 1)?[0];
                let shift = self.s.m.i32(INPUT_STRIDE_BYTES_SHIFT);
                let vertex = self.s.m.bin(block, Bin::LShr, base, shift);
                // Single-address DS offsets are bytes; READ2 offsets are
                // scaled by the addressed type (RDNA2 ISA, 10.4.3).
                if inst.name() == "ds_read_b32" {
                    let bytes = u32::from(*offset0) | u32::from(*offset1) << 8;
                    if bytes % 4 != 0 {
                        return Err("an unaligned geometry input");
                    }
                    self.geometry_read(inst, *reg, vertex, bytes / 4)?;
                } else {
                    self.geometry_read(inst, *reg, vertex, u32::from(*offset0))?;
                    self.geometry_read(inst, *reg + 1, vertex, u32::from(*offset1))?;
                }
            }
            "ds_write2_b32" => {
                let Operand::Vector { reg, .. } = addr else {
                    return Err("a geometry output without a VGPR address");
                };
                let base = inst
                    .reads
                    .iter()
                    .find(|r| r.0 == Reg::V(*reg))
                    .ok_or("a geometry output address without a definition")?
                    .1;
                let [a, b] = data.as_slice() else {
                    return Err("a geometry ring write without both dwords");
                };
                let a = self.vgprs(inst, a, 1)?[0];
                let b = self.vgprs(inst, b, 1)?[0];
                let stream = self
                    .geometry
                    .as_mut()
                    .ok_or("a geometry write without a stream")?;
                if *stream.base.get_or_insert(base) != base {
                    return Err("a geometry program using more than one output record");
                }
                for (offset, value) in [(*offset0, a), (*offset1, b)] {
                    *stream
                        .words
                        .get_mut(usize::from(offset))
                        .ok_or("a geometry store outside the output record")? = Some(value);
                }
            }
            _ => return Err("an LDS access outside the geometry ring ABI"),
        }
        Ok(())
    }

    fn geometry_read(&mut self, inst: &Inst, dst: u16, vertex: V, dword: u32) -> Result<(), Why> {
        let (row, column) = (dword / 4, (dword % 4) as u8);
        let (id, element) = self
            .s
            .inputs
            .iter_mut()
            .enumerate()
            .find(|(_, e)| e.row == Some(row) && (e.col..e.col + e.cols).contains(&column))
            .ok_or("an ESGS input outside its signature")?;
        let (col, float) = (column - element.col, element.comp == 9);
        element.usage |= 1 << col;
        let args = [
            self.s.m.i32(id as u32),
            self.s.m.i32(0),
            self.s.m.i8(col),
            vertex,
        ];
        let block = self.cur;
        let v = if float {
            let f = self.s.op(
                block,
                "loadInput.f32",
                Attr::ReadNone,
                self.s.t.f32,
                4,
                &args,
            );
            self.s.m.cast(block, Cast::Bitcast, f, self.s.t.i32)
        } else {
            self.s.op(
                block,
                "loadInput.i32",
                Attr::ReadNone,
                self.s.t.i32,
                4,
                &args,
            )
        };
        self.write(inst, Reg::V(dst), v, None);
        Ok(())
    }

    pub(super) fn geometry_message(&mut self, message: u16) -> Result<(), Why> {
        let stream = self
            .geometry
            .as_mut()
            .ok_or("a geometry message without a stream")?;
        let block = self.cur;
        let stream_zero = self.s.m.i8(0);
        match message {
            EMIT_STREAM_ZERO => {
                let vertex = stream.emitted * stream.row_words;
                for id in 0..self.s.outputs.len() {
                    let e = &self.s.outputs[id];
                    let row = e.row.ok_or("a geometry output without a signature row")? as usize;
                    let (column, count, float) = (e.col, e.cols, e.comp == 9);
                    self.s.outputs[id].usage = (1 << count) - 1;
                    for col in 0..count {
                        let address = vertex + 4 * row + usize::from(column + col);
                        let v = stream
                            .words
                            .get(address)
                            .and_then(|v| *v)
                            .ok_or("an emitted geometry output was not written")?;
                        let (name, value) = if float {
                            (
                                "storeOutput.f32",
                                self.s.m.cast(block, Cast::Bitcast, v, self.s.t.f32),
                            )
                        } else {
                            ("storeOutput.i32", v)
                        };
                        let args = [
                            self.s.m.i32(id as u32),
                            self.s.m.i32(0),
                            self.s.m.i8(col),
                            value,
                        ];
                        self.s
                            .op(block, name, Attr::NoUnwind, self.s.t.void, 5, &args);
                    }
                }
                self.s.op(
                    block,
                    "emitStream",
                    Attr::NoUnwind,
                    self.s.t.void,
                    97,
                    &[stream_zero],
                );
                stream.emitted += 1;
            }
            CUT_STREAM_ZERO => {
                self.s.op(
                    block,
                    "cutStream",
                    Attr::NoUnwind,
                    self.s.t.void,
                    98,
                    &[stream_zero],
                );
            }
            GEOMETRY_DONE => {}
            _ => return Err("an unsupported geometry stream message"),
        }
        Ok(())
    }
}
