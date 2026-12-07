use super::*;

impl<'a> Lower<'a> {
pub(super) fn find_input(&self, row: u8, channel: u8) -> Option<(usize, u8)> {
    self.s.inputs.iter().enumerate().find_map(|(id, e)| {
        let r = e.row?;
        // `then`, not `then_some`: the channel is only past `col` when
        // the condition holds.
        (r == u32::from(row) && channel >= e.col && channel < e.col + e.cols)
            .then(|| (id, channel - e.col))
    })
}

pub(super) fn load_input(&mut self, id: usize, col: u8) -> Val {
    if self.s.inputs[id].half {
        // shortcut: 16-bit vertex inputs (the fetch routine's) are not
        // unpacked; pixel inputs are (`interp`).
        return Val::Missing("a 16-bit input");
    }
    self.load_any_input(id, col)
}

/// An input element's channel as declared (16-bit ones as 32-bit floats).
pub(super) fn load_any_input(&mut self, id: usize, col: u8) -> Val {
    let e = &mut self.s.inputs[id];
    e.usage |= 1 << col;
    let (int, bit) = (e.comp != 9, e.comp == 1);
    let ty = if bit {
        self.s.t.i1
    } else if int {
        self.s.t.i32
    } else {
        self.s.t.f32
    };
    let suffix = if bit {
        ".i1"
    } else if int {
        ".i32"
    } else {
        ".f32"
    };
    let entry = self.s.entry;
    let args = [
        self.s.m.i32(id as u32),
        self.s.m.i32(0),
        self.s.m.i8(col),
        self.s.m.undef(self.s.t.i32),
    ];
    let v = self.s.op(
        entry,
        &format!("loadInput{suffix}"),
        Attr::ReadNone,
        ty,
        4,
        &args,
    );
    if bit {
        let z = self.s.m.cast(entry, Cast::ZExt, v, self.s.t.i32);
        Val::I32(z)
    } else if int {
        Val::I32(v)
    } else {
        Val::I32(self.s.m.cast(entry, Cast::Bitcast, v, self.s.t.i32))
    }
}

/// The DXIL form of an IR value.
pub(super) fn get(&mut self, v: Value) -> Result<Val, Why> {
    if self.phi_at.contains_key(&v) {
        self.read_phis.insert(v);
    }
    let is_mask = self.x.st.masks.contains_key(&v) || self.x.st.highs.contains_key(&v);
    match self.vals.get(&v) {
        Some(&Val::Missing(_)) | None if self.mask_ok && is_mask => {
            return self.mask_dword(v).map(Val::I32);
        }
        Some(&Val::Missing(w)) => return Err(w),
        Some(&val) => return Ok(val),
        None => {}
    }
    if let Some(&(param, dword)) = self.params.get(&v) {
        let val = self.user(param, dword);
        self.vals.insert(v, val);
        return Ok(val);
    }
    if let Some(loaded) = self.lazy_barycentric(v) {
        loaded?;
        return Ok(self.vals[&v]);
    }
    Err("a value defined after its use")
}

/// Loads `v` if it is a barycentric input VGPR not loaded yet (see
/// `inputs`): `None` if it is not one.
pub(super) fn lazy_barycentric(&mut self, v: Value) -> Option<Result<(), Why>> {
    let (kind, index) = self.x.io.inputs.iter().find_map(|&(w, i)| match i {
        Input::Barycentric { kind, index } if w == v => Some((kind, index)),
        _ => None,
    })?;
    let val = self.barycentric(kind, index);
    self.vals.insert(v, val);
    Some(match val {
        Val::Missing(w) => Err(w),
        _ => Ok(()),
    })
}

/// Barycentric `index` (0 i, 1 j) of `kind` as a value: a channel of
/// `SV_Barycentrics` declared with the same interpolation mode.
///
/// GFX10 interpolates P0 + i (P1 - P0) + j (P2 - P0), so i and j are
/// the weights of vertices 1 and 2. The host's weights (x, y, z) are
/// those of vertices 0, 1 and 2, vertex 0 being the provoking vertex,
/// which is the console's P0 (`v_interp_mov` P0 is lowered to a flat
/// input): i is y and j is z.
/// shortcut: triangles only; on lines and points the console's i and j
/// are not checked against the host's weights.
pub(super) fn barycentric(&mut self, kind: Barycentric, index: u8) -> Val {
    let Some(mode) = interp_mode(kind) else {
        return Val::Missing("pull-model barycentrics");
    };
    if index > 1 {
        return Val::Missing("pull-model barycentrics");
    }
    // One element per interpolation mode (the console's own, if its
    // signature declares one): DXIL allows two.
    let bary = |e: &SigElement| e.kind == 28;
    let id = match self
        .s
        .inputs
        .iter()
        .position(|e| bary(e) && (e.interp == mode || e.usage == 0))
    {
        Some(id) => id,
        None => {
            let index = self.s.inputs.iter().filter(|e| bary(e)).count() as u32;
            if index >= 2 {
                return Val::Missing("barycentrics of a third interpolation mode");
            }
            // A system value the validator wants unpacked (packing
            // location -1), like other non-packed system values.
            self.s.inputs.push(SigElement {
                name: "SV_Barycentrics".into(),
                index,
                kind: 28,
                comp: 9,
                interp: mode,
                row: None,
                col: 0,
                cols: 3,
                usage: 0,
                half: false,
            });
            self.s.inputs.len() - 1
        }
    };
    let e = &mut self.s.inputs[id];
    if e.col != 0 || e.cols < 3 {
        return Val::Missing("a console barycentrics element without i and j");
    }
    e.row = None;
    e.interp = mode;
    self.s.flags |= flags::BARYCENTRICS;
    self.load_any_input(id, index + 1)
}

pub(super) fn interp(&mut self, inst: &Inst, site: Site) -> Result<(), Why> {
    let Some(&interp) = self.interps.get(&site) else {
        // The first half of a pair: its second half interpolates the
        // attribute itself, so nothing needs this half's partial sum.
        // But an f16 second half that writes the high half of the
        // register this one wrote keeps the low half as it was (the
        // console compiler reuses the register; the low half is not
        // read), so the register needs a value: 0.
        let name = inst.name();
        if name == "v_interp_p1_f32" || name == "v_interp_p1ll_f16" {
            let dst = match &inst.fields {
                Fields::Vintrp { dst, .. } => Some(*dst),
                Fields::Valu(v) => v.dst,
                _ => None,
            };
            if let Some(Operand::Vector { reg, .. }) = dst {
                let zero = self.s.m.i32(0);
                self.write(inst, Reg::V(reg), zero, None);
                return Ok(());
            }
        }
        return Err(FIRST_HALF);
    };
    let name = inst.name();
    let (dst, src) = match &inst.fields {
        Fields::Vintrp { dst, src, .. } => (*dst, Some(*src)),
        Fields::Valu(v) => {
            if v.abs != 0 || v.neg != 0 {
                return Err("interpolation operand modifiers");
            }
            (v.dst.ok_or("an interpolation")?, v.src.get(1).copied())
        }
        _ => unreachable!(),
    };
    let Operand::Vector { reg, .. } = dst else {
        return Err("an interpolation");
    };
    // A float operand of the instruction.
    let float = |l: &mut Self, op: Option<Operand>| -> Result<V, Why> {
        let x = l.operand(inst, &op.ok_or("an interpolation operand")?)?;
        Ok(l.as_float(x))
    };
    // What the result adds to the evaluated channel (a second half's
    // first half, when the halves evaluate on their own).
    let mut add = None;
    let (attribute, eval) = match *interp {
        Interp::Interpolated {
            attribute,
            barycentric,
            ..
        } => {
            let mode = interp_mode(barycentric).ok_or("pull-model interpolation")?;
            let eval = if self.per_vertex(attribute.row) {
                // The element is read per vertex elsewhere, so it is
                // constant: weigh its vertices with SV_Barycentrics.
                let mut ij = [None; 2];
                for (index, w) in ij.iter_mut().enumerate() {
                    let x = match self.barycentric(barycentric, index as u8) {
                        Val::I32(x) => x,
                        Val::Missing(w) => return Err(w),
                        Val::Bit(_) => unreachable!(),
                    };
                    *w = Some(self.as_float(x));
                }
                Eval::Weights {
                    p0: true,
                    i: ij[0],
                    j: ij[1],
                }
            } else {
                Eval::Mode(mode)
            };
            (attribute, eval)
        }
        // P0, the provoking vertex: a flat (nointerpolation) input.
        Interp::Vertex {
            attribute,
            vertex: 2,
        } => (attribute, Eval::Mode(1)),
        // P10 and P20: what the first and second halves weigh, P1 - P0
        // and P2 - P0, which is what the hardware holds for an
        // attribute the program also interpolates.
        Interp::Vertex { attribute, vertex } if self.interpolated(attribute.row) => {
            let one = Some(self.s.m.f32(1f32.to_bits()));
            let (i, j) = if vertex == 0 {
                (one, None)
            } else {
                (None, one)
            };
            (attribute, Eval::Weights { p0: false, i, j })
        }
        Interp::Vertex { .. } => return Err("a non-provoking vertex value"),
        // A half of an interpolation with computed i or j: P0 + i P10,
        // or the old dst (f16: the third operand) + j P20.
        Interp::Weighted { attribute } if name.starts_with("v_interp_p1") => {
            let i = Some(float(self, src)?);
            (
                attribute,
                Eval::Weights {
                    p0: true,
                    i,
                    j: None,
                },
            )
        }
        Interp::Weighted { attribute } => {
            let old = match &inst.fields {
                Fields::Valu(v) => v.src.get(2).copied(),
                _ => Some(dst),
            };
            add = Some(float(self, old)?);
            let j = Some(float(self, src)?);
            (
                attribute,
                Eval::Weights {
                    p0: false,
                    i: None,
                    j,
                },
            )
        }
    };
    let packing = match &self.x.native.io {
        StageIo::Ps { inputs, .. } => inputs
            .iter()
            .find(|i| i.row == attribute.row && i.fp16)
            .map(|i| {
                let packs = if i.pack2 {
                    input_packs(&self.x.native.io, &self.s.inputs)
                } else {
                    Vec::new()
                };
                (i.pack2, packs)
            }),
        _ => None,
    };
    let f16 = name.ends_with("_f16");
    // The evaluated channel plus `add`, as a float.
    let total = |l: &mut Self, row: u8, ch: u8| -> Result<V, Why> {
        let x = l.eval_channel(row, ch, eval)?;
        let x = l.as_float(x);
        Ok(match add {
            Some(a) => l.s.m.bin(l.cur, Bin::Add, a, x),
            None => x,
        })
    };
    let x = match packing {
        None if f16 || attribute.high => return Err("a 16-bit read of a 32-bit input"),
        None => {
            let x = total(self, attribute.row, attribute.channel)?;
            self.as_int(x)
        }
        Some((pack2, packs)) => {
            // 16-bit values: one in the low half of each dword, or two
            // per dword (`packed_half`); the host's are 32-bit floats.
            let half = |l: &mut Self, h: u8| -> Result<Option<V>, Why> {
                let src = if pack2 {
                    packed_half(&l.s.inputs, &packs, attribute.row, h)
                } else {
                    h.is_multiple_of(2).then_some((attribute.row, h / 2))
                };
                match src {
                    Some((row, ch)) => total(l, row, ch).map(Some),
                    None => Ok(None),
                }
            };
            let to_f16 = |l: &mut Self, f: V| {
                let i32t = l.s.t.i32;
                l.s.op(l.cur, "legacyF32ToF16", Attr::ReadNone, i32t, 130, &[f])
            };
            let h = 2 * attribute.channel + u8::from(attribute.high);
            let c = self.cur;
            if name == "v_interp_p1ll_f16" {
                // An f32 result from 16-bit vertex values.
                let f = half(self, h)?.ok_or("a packed input half no element holds")?;
                self.as_int(f)
            } else if f16 {
                let mut f = half(self, h)?.ok_or("a packed input half no element holds")?;
                if let Fields::Valu(v) = &inst.fields {
                    // omod, then clamp, before the one rounding to 16 bits; op_sel[3]
                    // picks the destination half (VIctory e29391f: the low half was
                    // always written, the high one's value never arrived).
                    let (omod, clamp) = (v.omod, v.clamp);
                    if omod != 0 {
                        let factor = [1.0f32, 2.0, 4.0, 0.5][usize::from(omod)];
                        let k = self.s.m.f32(factor.to_bits());
                        f = self.s.m.bin(c, Bin::Mul, f, k);
                    }
                    if clamp {
                        f = self.unary(7, f);
                    }
                    let lo = to_f16(self, f);
                    return self.write_half(inst, lo, None);
                }
                let lo = to_f16(self, f);
                self.low_half(inst, reg, lo)
            } else if matches!(eval, Eval::Mode(1)) {
                // The whole dword of a flat input: both halves.
                let h = 2 * attribute.channel;
                let z = self.s.m.i32(0);
                let lo = match half(self, h)? {
                    Some(f) => to_f16(self, f),
                    None => z,
                };
                let hi = match half(self, h + 1)? {
                    Some(f) => to_f16(self, f),
                    None => z,
                };
                let k16 = self.s.m.i32(16);
                let hi = self.s.m.bin(c, Bin::Shl, hi, k16);
                self.s.m.bin(c, Bin::Or, lo, hi)
            } else {
                return Err("32-bit interpolation of a 16-bit input");
            }
        }
    };
    // A pixel interpolates in every lane; guards only hide inactive ones.
    self.write(inst, Reg::V(reg), x, None);
    Ok(())
}

/// Whether the program reads attribute row `row` per vertex (an
/// interpolation with computed barycentrics, or P10 or P20): then its
/// element is declared constant and read with `attributeAtVertex`.
pub(super) fn per_vertex(&self, row: u8) -> bool {
    self.x.io.interps.iter().any(|(_, i)| match *i {
        Interp::Weighted { attribute } => attribute.row == row,
        Interp::Vertex { attribute, vertex } => {
            attribute.row == row && vertex != 2 && self.interpolated(row)
        }
        Interp::Interpolated { .. } => false,
    })
}

/// Whether the program interpolates attribute row `row` (so the
/// hardware holds P1 - P0 and P2 - P0 for it).
pub(super) fn interpolated(&self, row: u8) -> bool {
    self.x.io.interps.iter().any(|(_, i)| match *i {
        Interp::Interpolated { attribute, .. } | Interp::Weighted { attribute } => {
            attribute.row == row
        }
        Interp::Vertex { .. } => false,
    })
}

pub(super) fn plan_interp_modes(&mut self) {
    if self.interps.is_empty() {
        return;
    }
    let mut modes = vec![0u8; self.s.inputs.len()];
    for &((b, i), ref interp) in &self.x.io.interps {
        if self.block[b].is_none()
            || self.sections.get(&b).is_some_and(|sections| {
                sections.iter().any(|(&start, s)| start < i && i < s.end)
            })
        {
            continue;
        }
        let (attribute, mode) = match *interp {
            Interp::Interpolated {
                attribute,
                barycentric,
                ..
            } => {
                if self.per_vertex(attribute.row) {
                    (attribute, 1)
                } else if let Some(mode) = interp_mode(barycentric) {
                    (attribute, mode)
                } else {
                    continue;
                }
            }
            Interp::Vertex {
                attribute,
                vertex: 2,
            } => (attribute, 1),
            Interp::Vertex { attribute, .. } if self.interpolated(attribute.row) => {
                (attribute, 1)
            }
            Interp::Weighted { attribute } => (attribute, 1),
            Interp::Vertex { .. } => continue,
        };
        for (row, ch) in self
            .interp_planned_channels(&self.x.p.blocks[b].insts[i], attribute, mode)
            .into_iter()
            .flatten()
        {
            if let Some((id, _)) = self.find_input(row, ch) {
                modes[id] |= 1 << mode;
            }
        }
    }
    // Declare a mixed float input at center before emitting any of its reads.
    for (id, (e, modes)) in self.s.inputs.iter_mut().zip(modes).enumerate() {
        if e.comp == 9 {
            e.interp = match modes {
                m if m == (1 << 2 | 1 << 3) => 2,
                m if m == (1 << 4 | 1 << 5) => 4,
                _ => continue,
            };
            self.centroid_inputs.insert(id);
        }
    }
}

pub(super) fn interp_planned_channels(
    &self,
    inst: &Inst,
    attribute: Attribute,
    mode: u8,
) -> [Option<(u8, u8)>; 2] {
    let packing = match &self.x.native.io {
        StageIo::Ps { inputs, .. } => inputs
            .iter()
            .find(|i| i.row == attribute.row && i.fp16)
            .map(|i| {
                let packs = if i.pack2 {
                    input_packs(&self.x.native.io, &self.s.inputs)
                } else {
                    Vec::new()
                };
                (i.pack2, packs)
            }),
        _ => None,
    };
    let f16 = inst.name().ends_with("_f16");
    let Some((pack2, packs)) = packing else {
        return if f16 || attribute.high {
            [None, None]
        } else {
            [Some((attribute.row, attribute.channel)), None]
        };
    };
    let half = |h: u8| {
        if pack2 {
            packed_half(&self.s.inputs, &packs, attribute.row, h)
        } else {
            h.is_multiple_of(2).then_some((attribute.row, h / 2))
        }
    };
    let h = 2 * attribute.channel;
    if f16 {
        [half(h + u8::from(attribute.high)), None]
    } else if mode == 1 {
        [half(h), half(h + 1)]
    } else {
        [None, None]
    }
}

/// Channel `ch` of input row `row` evaluated as `eval` says, as raw bits.
pub(super) fn eval_channel(&mut self, row: u8, ch: u8, eval: Eval) -> Result<V, Why> {
    let (id, col) = self
        .find_input(row, ch)
        .ok_or("an input the signature lacks")?;
    let mode = match eval {
        Eval::Mode(mode) => mode,
        Eval::Weights { .. } => 1,
    };
    let e = &mut self.s.inputs[id];
    if e.interp != mode {
        let at_centroid = self.centroid_inputs.contains(&id);
        if at_centroid
            && matches!(eval, Eval::Mode(_))
            && matches!((e.interp, mode), (2, 3) | (4, 5))
        {
            e.usage |= 1 << col;
            let entry = self.s.entry;
            let args = [self.s.m.i32(id as u32), self.s.m.i32(0), self.s.m.i8(col)];
            let v = self.s.op(
                entry,
                "evalCentroid.f32",
                Attr::ReadNone,
                self.s.t.f32,
                89,
                &args,
            );
            return Ok(self.s.m.cast(entry, Cast::Bitcast, v, self.s.t.i32));
        }
        if e.usage != 0 || at_centroid {
            return Err("one input interpolated two ways");
        }
        e.interp = mode;
    }
    let Eval::Weights { p0, i, j } = eval else {
        return match self.load_any_input(id, col) {
            Val::I32(x) => Ok(x),
            _ => Err("an input"),
        };
    };
    let v0 = self.vertex_input(id, col, 0);
    let c = self.cur;
    let mut acc = p0.then_some(v0);
    for (k, w) in [(1, i), (2, j)] {
        let Some(w) = w else { continue };
        let vk = self.vertex_input(id, col, k);
        let d = self.s.m.bin(c, Bin::Sub, vk, v0);
        acc = Some(match acc {
            Some(a) => self.fmad(w, d, a),
            None => self.s.m.bin(c, Bin::Mul, w, d),
        });
    }
    let acc = acc.ok_or("an interpolation")?;
    Ok(self.as_int(acc))
}

/// Vertex `k` (0 the provoking vertex, as `barycentric` orders them)
/// of a constant input element's channel, as a float.
pub(super) fn vertex_input(&mut self, id: usize, col: u8, k: u8) -> V {
    let e = &mut self.s.inputs[id];
    e.usage |= 1 << col;
    let int = e.comp != 9;
    let (ty, suffix) = if int {
        (self.s.t.i32, ".i32")
    } else {
        (self.s.t.f32, ".f32")
    };
    self.s.flags |= flags::BARYCENTRICS;
    let entry = self.s.entry;
    let args = [
        self.s.m.i32(id as u32),
        self.s.m.i32(0),
        self.s.m.i8(col),
        self.s.m.i8(k),
    ];
    let v = self.s.op(
        entry,
        &format!("attributeAtVertex{suffix}"),
        Attr::ReadNone,
        ty,
        137,
        &args,
    );
    if int {
        self.s.m.cast(entry, Cast::Bitcast, v, self.s.t.f32)
    } else {
        v
    }
}
}
