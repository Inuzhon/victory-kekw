use super::*;

/// Of the line's things in order (a flight: the value signalled on the
/// host's fence behind it; a write or a signal behind a flight: `None`):
/// how many, from the front, can be landed when the card has reached
/// `completed`: everything ahead of the first flight it has not run. A
/// later flight never lands before an earlier one, and what follows a
/// flight (its bottom-of-pipe writes, signals) never before the flight.
pub(crate) fn landable(line: &[Option<u64>], completed: u64) -> usize {
    if completed == u64::MAX {
        return 0;
    }
    line.iter().position(|f| f.is_some_and(|f| f > completed)).unwrap_or(line.len())
}

/// For one plan of copies in the card's memory, with [`relay`]: `flags`
/// holds, for every piece of every range of the plan, the copy, the
/// piece's number in the copy and whether the compare flagged it there (or
/// did not run). The pieces to fetch, under whichever range, in order: all
/// of them flagged under any. Two ranges of a plan may hold parts of the same
/// 64 KiB piece; the compare hashes the whole piece for each and stores
/// the hash, so the second of them may find it stored already and not
/// flag it.
#[cfg(test)]
pub(crate) fn flagged_pieces(flags: &[(usize, u32, bool)]) -> Vec<(usize, u32)> {
    let mut pieces: Vec<(usize, u32)> = flags.iter().filter(|f| f.2).map(|f| (f.0, f.1)).collect();
    pieces.sort_unstable();
    pieces.dedup();
    pieces
}

pub(crate) fn collect_flagged_range(
    out: &mut Vec<(usize, u32)>,
    span: FlaggedSpan,
    differs: &[u32],
    suspects: Option<&torn::Suspects>,
) {
    if !span.compared {
        out.extend((0..span.pieces).map(|p| (span.copy, span.first + p)));
        return;
    }
    let start = span.at as usize;
    let count = span.pieces as usize;
    if start + count <= differs.len() {
        let slice = &differs[start..start + count];
        match suspects.filter(|s| !s.is_empty()) {
            None => {
                for (p, &d) in slice.iter().enumerate() {
                    if torn::flagged(d) {
                        out.push((span.copy, span.first + p as u32));
                    }
                }
            }
            Some(s) => {
                for (p, &d) in slice.iter().enumerate() {
                    if s.wanted((span.id, span.first + p as u32), torn::flagged(d)) {
                        out.push((span.copy, span.first + p as u32));
                    }
                }
            }
        }
        return;
    }
    for p in 0..span.pieces {
        let flagged = differs.get((span.at + p) as usize).is_none_or(|&d| torn::flagged(d));
        let wanted = suspects.map_or(flagged, |s| s.wanted((span.id, span.first + p), flagged));
        if wanted {
            out.push((span.copy, span.first + p));
        }
    }
}

pub(crate) fn flagged_in_range(fetched: &[(usize, u32)], copy: usize, first: u32, pieces: u32) -> &[(usize, u32)] {
    if fetched.is_empty() || pieces == 0 {
        return &[];
    }
    let end = first.saturating_add(pieces);
    let lo = fetched.partition_point(|&(c, p)| c < copy || (c == copy && p < first));
    let mut hi = lo;
    while hi < fetched.len() && fetched[hi].0 == copy && fetched[hi].1 < end {
        hi += 1;
    }
    &fetched[lo..hi]
}
