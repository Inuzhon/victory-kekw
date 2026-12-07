use super::super::*;

impl<'a> Tracer<'a> {
/// The source of a descriptor's words; `joins` are the phi blocks
/// being resolved, `known` holds in every lane that reads them.
pub(crate) fn classify(
    &self,
    words: &[Term],
    joins: &mut Vec<usize>,
    known: &mut Known,
) -> Result<Source, &'static str> {
    if let Some(source) = self.phi(words, joins, known)? {
        return Ok(source);
    }
    if let Some(source) = self.select(words, joins, known)? {
        return Ok(source);
    }
    let read = |w: &Term| match *w {
        Term::Value(v) => self.first_lane_source(v),
        Term::Const(_) => None,
    };
    if let Some(sources) = words.iter().map(read).collect::<Option<Vec<_>>>() {
        // One descriptor the code keeps per lane: the lanes agree.
        if let Some(source) = self.lane_copies(words) {
            return Ok(source);
        }
        // Read from the first active lane, as a waterfall loop does: the
        // dwords each lane holds.
        let lanes: Vec<Term> = sources.into_iter().map(Term::Value).collect();
        return self.per_lane(&lanes, joins, known);
    }
    if words.iter().any(|w| read(w).is_some()) {
        return Err("a descriptor partly read from the first lane");
    }
    if let Some(consts) = words
        .iter()
        .map(|w| match *w {
            Term::Const(c) => Some(c),
            Term::Value(_) => None,
        })
        .collect::<Option<Vec<_>>>()
    {
        return Ok(Source::Constant(consts));
    }
    if let Some(source) = self.loaded(words) {
        return Ok(source);
    }
    if let [lo, hi, Term::Const(w2), Term::Const(w3)] = *words {
        let (mut hi, mut bits) = (hi, 0);
        while let Term::Value(v) = hi
            && let Some((x, more)) = self.set_bits(v)
        {
            (hi, bits) = (x, bits | more);
        }
        let address = self.address(
            lo,
            hi,
            Sum {
                base: None,
                offset: 0,
                dynamic: None,
            },
            known,
        )?;
        return Ok(Source::Built {
            address,
            bits,
            words: [w2, w3],
        });
    }
    let loaded = |w: &Term| {
        matches!(*w, Term::Value(v)
            if self.def(v).is_some_and(|i| i.name().starts_with("s_load_")))
    };
    Err(if words.iter().any(loaded) {
        "a descriptor changed after loading"
    } else {
        "a descriptor neither loaded nor built"
    })
}

/// The one edge into the join `block` that lanes satisfying `known`
/// can have taken, if the lanes' paths ([`Structured`]) rule out every
/// other: the console compiler loads a descriptor (or clears an
/// address's high half) inside a branch that skips code when no lane
/// is left for it, and uses it after the join, where only lanes that
/// ran the branch are left (the title's
/// `CS_Alpha_Schedule`: the registers' values from before the branch,
/// which the join also sees, are what a wave with no such lane holds).
/// None at loop headers and without the lanes' paths.
pub(crate) fn only_edge(&self, block: usize, known: &mut Known) -> Option<usize> {
    let lanes = self.lanes?;
    let preds = &self.p.blocks[block].preds;
    if preds.len() < 2 || preds.iter().any(|&q| self.rpo[q] >= self.rpo[block]) {
        return None;
    }
    let mut only = None;
    for (j, &q) in preds.iter().enumerate() {
        let n = known.len();
        known.push((lanes.reach[q], true));
        if let LaneExit::Branch {
            when,
            taken,
            not_taken,
        } = lanes.exits[q]
            && taken != not_taken
        {
            known.push((when, taken == block));
        }
        let possible = self.meet(lanes, known);
        known.truncate(n);
        if possible {
            if only.is_some() {
                return None;
            }
            only = Some(j);
        }
    }
    only
}

/// Whether lowering can make a handle for `source` in any block: its
/// heap index comes from root parameters and constants alone (a table
/// offset the code computes exists only where the load is).
pub(crate) fn anywhere(&self, source: &Source) -> bool {
    match source {
        Source::Constant(_) => true,
        Source::Built { address, .. } => address.dynamic.is_none(),
        Source::Loaded { load, .. } => {
            let inst = self.inst(*load);
            match &inst.fields {
                Fields::Smem {
                    base,
                    offset,
                    soffset,
                    ..
                } => self
                    .smem_address(inst, base, *offset, soffset, &self.site_known(*load))
                    .is_ok_and(|a| a.dynamic.is_none()),
                _ => false,
            }
        }
        _ => false,
    }
}

/// `t` as the lanes that reach the access being traced hold it: through
/// joins they can have entered by one edge only ([`Self::only_edge`]).
pub(crate) fn live(&self, mut t: Term) -> Term {
    let (Some(at), Some(lanes)) = (self.at.get(), self.lanes) else {
        return t;
    };
    let mut known = vec![(lanes.reach[at.0], true)];
    if let Some(guard) = lanes.guards[at.0][at.1] {
        known.push((guard, true));
    }
    for _ in 0..MAX_JOINS {
        let Term::Value(v) = t else { break };
        let Some((block, i)) = self.phis[v.0 as usize] else {
            break;
        };
        let Some(j) = self.only_edge(block, &mut known) else {
            break;
        };
        t = self.origin(self.p.blocks[block].phis[i].args[j]);
    }
    t
}

/// Words that phis of one block join, traced per predecessor (words
/// defined before the join hold on every edge).
pub(crate) fn phi(
    &self,
    words: &[Term],
    joins: &mut Vec<usize>,
    known: &mut Known,
) -> Result<Option<Source>, &'static str> {
    let phi_of = |w: &Term| match *w {
        Term::Value(v) => self.phis[v.0 as usize],
        Term::Const(_) => None,
    };
    let Some((block, _)) = words.iter().find_map(phi_of) else {
        return Ok(None);
    };
    if words.iter().filter_map(phi_of).any(|(b, _)| b != block) {
        return Err("a descriptor joined in several blocks");
    }
    if joins.contains(&block) {
        return Err("a descriptor that changes in a loop");
    }
    // Each level multiplies the sources by the predecessor count.
    if joins.len() >= MAX_JOINS {
        return Err("a descriptor joined too often");
    }
    joins.push(block);
    let phis = &self.p.blocks[block].phis;
    let edge = |j: usize| -> Vec<Term> {
        words
            .iter()
            .map(|w| match phi_of(w) {
                Some((_, i)) => self.origin(phis[i].args[j]),
                None => *w,
            })
            .collect()
    };
    let args = (0..self.p.blocks[block].preds.len())
        .map(|j| self.classify(&edge(j), joins, known))
        .collect::<Result<_, _>>();
    let source = match args {
        Ok(args) => Ok(Source::Phi { block, args }),
        // An edge holds no descriptor. With only one edge the lanes
        // that read the descriptor can have come by, it is what the
        // registers hold on that one (a wave that took another edge
        // has no lane left that reads it), if that can be named where
        // it is read.
        Err(e) => match self.only_edge(block, known) {
            Some(j) => match self.classify(&edge(j), joins, known) {
                Ok(source) if self.anywhere(&source) => Ok(source),
                _ => Err(e),
            },
            None => Err(e),
        },
    };
    joins.pop();
    source.map(Some)
}

/// Words that `s_cselect` (or `s_cmov`) picks by one SCC value, traced
/// per outcome (other words are the same for both).
pub(crate) fn select(
    &self,
    words: &[Term],
    joins: &mut Vec<usize>,
    known: &mut Known,
) -> Result<Option<Source>, &'static str> {
    let picks: Vec<_> = words
        .iter()
        .map(|w| match *w {
            Term::Value(v) => self.picked(v),
            Term::Const(_) => None,
        })
        .collect();
    let Some(scc) = picks.iter().flatten().map(|p| p.0).next() else {
        return Ok(None);
    };
    if picks.iter().flatten().any(|p| p.0 != scc) {
        return Err("a descriptor chosen by several conditions");
    }
    // Each level doubles the sources; selects count like joins (a
    // marker no block index reaches).
    if joins.len() >= MAX_JOINS {
        return Err("a descriptor joined too often");
    }
    joins.push(usize::MAX);
    let side = |set: bool| -> Vec<Term> {
        words
            .iter()
            .zip(&picks)
            .map(|(w, p)| match p {
                Some((_, t, f)) => {
                    if set {
                        *t
                    } else {
                        *f
                    }
                }
                None => *w,
            })
            .collect()
    };
    let args = [true, false]
        .into_iter()
        .map(|set| self.classify(&side(set), joins, known))
        .collect::<Result<_, _>>();
    joins.pop();
    Ok(Some(Source::Select { scc, args: args? }))
}

/// For `v` written by `s_cselect_b32`/`_b64` or `s_cmov_b32`/`_b64`:
/// the SCC it reads and the dword it is when SCC is set, then clear.
pub(crate) fn picked(&self, v: Value) -> Option<(Value, Term, Term)> {
    let inst = self.def(v)?;
    let Fields::Sop { dst, src, .. } = &inst.fields else {
        return None;
    };
    let k = inst.writes.iter().position(|w| w.1 == v)? as u8;
    let wide = match inst.name() {
        "s_cselect_b32" | "s_cmov_b32" => false,
        "s_cselect_b64" | "s_cmov_b64" => true,
        _ => return None,
    };
    // A dword of a 32- or 64-bit operand: 64-bit inline integers are
    // sign-extended; 64-bit literals and float constants are not
    // followed.
    let dword = |op: &Operand| match *op {
        Operand::Scalar { code: NULL, .. } => Some(Term::Const(0)),
        Operand::Scalar { code, .. } => Some(self.origin(inst.read(Reg::S(code + k))?)),
        Operand::Const(c) if !wide => inline(c).map(Term::Const),
        Operand::Const(c @ 128..=208) => {
            let low = inline(c)?;
            Some(Term::Const(if k == 0 {
                low
            } else {
                ((low as i32) >> 31) as u32
            }))
        }
        Operand::Literal(x) if !wide => Some(Term::Const(x)),
        _ => None,
    };
    let set = dword(src.first()?)?;
    let clear = if inst.name().starts_with("s_cmov") {
        dword(dst.as_ref()?)?
    } else {
        dword(src.get(1)?)?
    };
    Some((inst.read(Reg::Scc)?, set, clear))
}

/// `v` as some other dword with constant bits set.
pub(crate) fn set_bits(&self, v: Value) -> Option<(Term, u32)> {
    if let Some((_, [x, Term::Const(bits)] | [Term::Const(bits), x])) =
        self.sop2(v, &["s_or_b32"])
    {
        return Some((x, bits));
    }
    let inst = self.def(v)?;
    let Fields::Sop {
        dst: Some(Operand::Scalar { code, .. }),
        src,
        ..
    } = &inst.fields
    else {
        return None;
    };
    match (inst.name(), self.term(inst, src.first()?)?) {
        ("s_bitset1_b32", Term::Const(bit)) => {
            Some((self.origin(inst.read(Reg::S(*code))?), 1 << (bit & 31)))
        }
        _ => None,
    }
}

/// The words of a buffer descriptor that `words` makes raw, as the
/// FidelityFX upscaler's compiler does before byte accesses: the stride
/// (dword 1 bits 16-29) cleared, the record count times max(stride, 1),
/// out-of-bounds checking by bytes (dword 3 bits 28-29 set). The bounds
/// are then the view's size in bytes either way.
pub(crate) fn made_raw(&self, words: &[Term]) -> Option<[Term; 4]> {
    let [w0, Term::Value(w1), Term::Value(w2), Term::Value(w3)] = *words else {
        return None;
    };
    // `x op c` with `c` either side.
    let with = |v: Value, name: &str, c: u32| match self.sop2(v, &[name])?.1 {
        [x, Term::Const(k)] | [Term::Const(k), x] if k == c => Some(x),
        _ => None,
    };
    let d1 = with(w1, "s_and_b32", 0xC000_FFFF)?;
    let Term::Value(m3) = with(w3, "s_or_b32", 0x3000_0000)? else {
        return None;
    };
    let d3 = with(m3, "s_and_b32", 0xCFFF_FFFF)?;
    let [a, b] = self.sop2(w2, &["s_mul_i32"])?.1;
    let max = |t: Term| match t {
        Term::Value(s) => with(s, "s_max_u32", 1),
        Term::Const(_) => None,
    };
    let (d2, field) = match (max(a), max(b)) {
        (_, Some(f)) => (a, f),
        (Some(f), None) => (b, f),
        (None, None) => return None,
    };
    let Term::Value(field) = field else {
        return None;
    };
    // s_bfe_u32: offset 16, width 14.
    let (_, [x, Term::Const(0x000E_0010)]) = self.sop2(field, &["s_bfe_u32"])? else {
        return None;
    };
    (x == d1).then_some([w0, d1, d2, d3])
}
}
