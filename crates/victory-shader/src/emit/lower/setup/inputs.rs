use super::super::*;

impl<'a> Lower<'a> {
/// Values of the program's input registers.
pub(crate) fn inputs(&mut self) -> Result<(), Stop> {
    let io_inputs: HashMap<Value, Input> = self.x.io.inputs.iter().copied().collect();
    for &(reg, v) in &self.x.p.inputs {
        if self.geometry.is_some() && let Some(n) = geometry::input(reg, self.x.native.wave64) {
            self.vals.insert(v, Val::I32(self.s.m.i32(n)));
            continue;
        }
        let val = match reg {
            Reg::S(_) if self.params.contains_key(&v) => continue, // loaded on first use
            // Most programs only interpolate with them: loaded on first
            // use as a value (`get`).
            Reg::V(_) if matches!(io_inputs.get(&v), Some(Input::Barycentric { .. })) => {
                continue;
            }
            Reg::S(n) => match io_inputs.get(&v) {
                Some(&input) => self.input(input),
                // Above the SGPRs the hardware initializes, a register
                // holds what the last wave left, so no program depends
                // on it: a read the paths only seem to allow (a branch
                // past the write, taken only with one past the read)
                // reads zero, as VGPRs do.
                None if n <= 105 && self.x.io.initialized_sgprs.is_some_and(|k| n >= k) => {
                    Val::I32(self.s.m.i32(0))
                }
                // A scalar parked in a VGPR lane (`ir::unspill`), read where the
                // paths only seem to allow it before any save: the lane of a VGPR
                // nobody wrote, and VGPRs nobody set read as zero.
                None if n >= crate::ir::PARKED => Val::I32(self.s.m.i32(0)),
                // The ordered section's collision id (overlap bit 31 clear,
                // wave id 1 in bits 16..25, collision id 0 in bits 0..9)
                // and (`operand`) the exiting wave id (0): wave id !=
                // collision id so `wave_id + ~collision_id` is 0 rather
                // than 0xffff_ffff and the wrap-around wait test
                // (`s_cmp_lt_u32 s5, s0`) exits immediately even if an
                // inactive lane falls through `s_cbranch_vccnz`; the host's
                // rasterizer-ordered views order the accesses instead
                // (see `ordered_section`).
                None if self.pops_collision(v) => Val::I32(self.s.m.i32(1 << 16)),
                None => Val::Missing("a hardware SGPR input"),
            },
            Reg::Scc => Val::Missing("SCC on entry"),
            Reg::V(_) => match io_inputs.get(&v) {
                Some(&input) => self.input(input),
                // Registers no one set read as zero (the validator
                // refuses reads of undef).
                None => Val::I32(self.s.m.i32(0)),
            },
        };
        self.vals.insert(v, val);
    }
    if matches!(self.title_adjustment, TitleAdjustment::ParticleKnee(_)) {
        self.small_particle_weight = Some(self.particle_footprint().map_err(|why| unsupported(0, why))?);
    }
    Ok(())
}

/// Whether the input SGPR `v` is the POPS collision wave id: a program
/// with an ordered section only takes its fields apart (bit 31 says
/// that the wave overlaps another, the others which packer and waves).
pub(crate) fn pops_collision(&self, v: Value) -> bool {
    if self.ordered.is_empty() {
        return false;
    }
    let mut packer = false;
    for block in &self.x.p.blocks {
        if block.phis.iter().any(|p| p.args.contains(&v)) {
            return false;
        }
        for i in &block.insts {
            if !i.reads.iter().any(|r| r.1 == v) {
                continue;
            }
            let Fields::Sop { src, .. } = &i.fields else {
                return false;
            };
            match (i.name(), src.get(1)) {
                // bits 28 and 29: the packer
                ("s_bfe_u32", Some(Operand::Literal(0x0002_001C))) => packer = true,
                ("s_bfe_u32" | "s_lshr_b32", _) => {}
                _ => return false,
            }
        }
    }
    packer
}

pub(crate) fn input(&mut self, input: Input) -> Val {
    let (kind, col) = match input {
        Input::VertexId => (1, 0),
        Input::InstanceId => (2, 0),
        Input::Position(c) => (3, c),
        Input::Attribute { row, channel } => {
            return match self.find_input(row, channel) {
                Some((id, col)) => self.load_input(id, col),
                None => Val::Missing("a vertex input the signature lacks"),
            };
        }
        Input::Barycentric { kind, index } => return self.barycentric(kind, index),
        Input::PrimitiveId => return Val::Missing("the primitive id"),
        // The console code tests it against 0 (`v_cmp_ne_u32`), as the
        // host's value can be.
        Input::FrontFace => (13, 0),
        Input::ThreadIdInGroup(c) => return self.thread_id(c),
        Input::GroupId(c) => return self.compute_id("groupId.i32", 94, c),
        Input::GroupInfo => return Val::Missing("the thread-group info SGPR"),
        Input::MeshGroup => {
            let Val::I32(g) = self.compute_id("groupId.i32", 94, 0) else {
                unreachable!()
            };
            let n = self.s.m.i32(self.x.mesh_stride);
            return Val::I32(self.s.m.bin(self.s.entry, Bin::Mul, g, n));
        }
        Input::MergedWaveInfo => {
            // shortcut: only the wave index (bits 24-27) is set; the
            // console's other bits (lane counts) are read by no program.
            let f = self.mesh_thread();
            let shift = self.s.m.i32(self.wave().trailing_zeros());
            let w = self.s.m.bin(self.s.entry, Bin::LShr, f, shift);
            let k24 = self.s.m.i32(24);
            return Val::I32(self.s.m.bin(self.s.entry, Bin::Shl, w, k24));
        }
        _ => return Val::Missing("a pixel system input"),
    };
    let free = self
        .s
        .inputs
        .iter()
        .filter_map(|e| e.row)
        .map(|r| r + 1)
        .max()
        .unwrap_or(0);
    let id = match self.s.inputs.iter().position(|e| e.kind == kind) {
        Some(id) => {
            if kind != 3 {
                self.s.inputs[id].row.get_or_insert(free);
            }
            id
        }
        None if kind >= 3 => return Val::Missing("a pixel system input the signature lacks"),
        None => {
            // The console signature leaves out vertex and instance ids; PC
            // gives them a row after the others.
            let row = self
                .s
                .inputs
                .iter()
                .filter_map(|e| e.row)
                .map(|r| r + 1)
                .max()
                .unwrap_or(0);
            self.s.inputs.push(SigElement {
                name: ["", "SV_VertexID", "SV_InstanceID"][kind as usize].into(),
                index: 0,
                kind,
                comp: 5,
                interp: 0,
                row: Some(row),
                col: 0,
                cols: 1,
                usage: 0,
                half: false,
            });
            self.s.inputs.len() - 1
        }
    };
    self.load_input(id, col)
}

/// The sample mask's test at entry ([`with_pixel_mask`]): the pixel's
/// place in its quad from `SV_Position` (an input the program is given
/// when its signature lacks one), its bit in the host's dword, and a
/// discard when it is clear.
pub(crate) fn pixel_mask(&mut self) -> Result<(), Why> {
    self.s.flags &= !flags::EARLY_DEPTH_STENCIL;
    if !self.s.inputs.iter().any(|e| e.kind == 3) {
        let row = self
            .s
            .inputs
            .iter()
            .filter_map(|e| e.row)
            .map(|r| r + 1)
            .max()
            .unwrap_or(0);
        self.s.inputs.push(SigElement {
            name: "SV_Position".into(),
            index: 0,
            kind: 3,
            comp: 9,
            interp: 4,
            row: Some(row),
            col: 0,
            cols: 4,
            usage: 0,
            half: false,
        });
    }
    let entry = self.s.entry;
    let mut quad = Vec::new();
    for c in 0..2 {
        let Val::I32(bits) = self.input(Input::Position(c)) else {
            return Err("the pixel position for the sample mask");
        };
        let f = self.s.m.cast(entry, Cast::Bitcast, bits, self.s.t.f32);
        let i = self.s.m.cast(entry, Cast::FpToUi, f, self.s.t.i32);
        let one = self.s.m.i32(1);
        quad.push(self.s.m.bin(entry, Bin::And, i, one));
    }
    let one = self.s.m.i32(1);
    let y = self.s.m.bin(entry, Bin::Shl, quad[1], one);
    let place = self.s.m.bin(entry, Bin::Or, quad[0], y);
    let mask = self.host_word(RootType::Other(super::super::shader::USER_PIXEL_MASK), 0, 0);
    let bit = self.s.m.bin(entry, Bin::LShr, mask, place);
    let bit = self.s.m.bin(entry, Bin::And, bit, one);
    let zero = self.s.m.i32(0);
    let kill = self.s.m.cmp(entry, pred::EQ, bit, zero);
    self.s.op(entry, "discard", Attr::NoUnwind, self.s.t.void, 82, &[kill]);
    Ok(())
}

/// A component of a compute thread or group id, read in the entry block.
pub(crate) fn compute_id(&mut self, name: &str, opcode: u32, c: u8) -> Val {
    let (entry, c) = (self.s.entry, self.s.m.i32(u32::from(c)));
    Val::I32(
        self.s
            .op(entry, name, Attr::ReadNone, self.s.t.i32, opcode, &[c]),
    )
}
}
