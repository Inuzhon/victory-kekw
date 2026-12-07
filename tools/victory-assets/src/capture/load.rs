use super::*;

impl Capture {
    pub fn open(folder: &Path) -> Result<Capture> {
        let folder = find(folder)?;
        let bytes = std::fs::read(folder.join("frame.bin")).with_context(|| format!("reading {}", folder.display()))?;
        let mut d = Dec::new(&bytes);
        if d.take(8)? != MAGIC {
            bail!("{} is not a frame capture", folder.display());
        }
        if d.u32()? != VERSION {
            bail!(
                "{} was made by another version of the recorder (this tool reads version {VERSION})",
                folder.display()
            );
        }
        let frame = frame(&mut d)?;
        if d.left() != 0 {
            bail!("bytes after the end of the frame");
        }
        let mut commands = Vec::with_capacity(frame.lists.len());
        for (n, list) in frame.lists.iter().enumerate() {
            commands.push(Cmd::all(&list.commands).with_context(|| format!("list {n} of {}", folder.display()))?);
        }
        let mut places = Vec::new();
        for (s, submit) in frame.submits.iter().enumerate() {
            for &l in submit.lists.iter().filter(|&&l| l != MISSING) {
                places.push((s, l as usize));
            }
        }
        Ok(Capture { folder, frame, commands, places })
    }

    pub fn resource(&self, id: u32) -> Option<&Resource> {
        self.frame.resources.iter().find(|r| r.id == id)
    }

    pub fn pipeline(&self, id: u32) -> Option<&Pipeline> {
        self.frame.pipelines.iter().find(|p| p.id == id)
    }

    pub fn signature(&self, id: u32) -> Option<&Signature> {
        self.frame.signatures.iter().find(|s| s.id == id)
    }

    pub fn root(&self, id: u32) -> Option<&[u8]> {
        self.frame.roots.iter().find(|(r, _)| *r == id).map(|(_, b)| b.as_slice())
    }

    /// The view in a descriptor heap slot as it was for a submission.
    pub fn slot_at(&self, heap: u32, at: u32, submit: usize) -> Slot {
        let late = self.frame.submits[..=submit].iter().rev().find_map(|s| {
            s.views.iter().rev().find(|(h, i, _)| *h == heap && *i == at).map(|v| v.2)
        });
        late.or_else(|| {
            let h = self.frame.descriptor_heaps.iter().find(|h| h.id == heap)?;
            let after = h.runs.partition_point(|r| r.0 <= at);
            match after.checked_sub(1).map(|n| &h.runs[n]) {
                Some((first, count, s)) if at - first < *count => Some(*s),
                _ => None,
            }
        })
        .unwrap_or(Slot::EMPTY)
    }

    /// The shader bytes of a pipeline's code blob (`shaders.bin`): the host's
    /// translated code, not the title's container.
    #[allow(dead_code)]
    pub fn code(&self, blob: u32) -> Result<Vec<u8>> {
        let code = self.frame.codes.get(blob as usize).with_context(|| format!("code blob {blob} is not in the capture"))?;
        read_at(&self.folder.join("shaders.bin"), code.at, code.len)
    }

    /// Writes a piece exactly as the recorder saved it, including texture row padding.
    pub fn write_saved_piece(&self, piece: &Content, to: &Path) -> Result<()> {
        if piece.file == ZERO {
            std::fs::File::create_new(to)?.set_len(piece.len)?;
            return Ok(());
        }
        let mut data = std::fs::File::open(self.folder.join("contents.bin"))?;
        let length = data.metadata()?.len();
        if piece.file.checked_add(piece.len).is_none_or(|end| end > length) {
            bail!("saved contents of resource {} are truncated", piece.res);
        }
        data.seek(SeekFrom::Start(piece.file))?;
        let mut file = std::fs::File::create_new(to)?;
        let written = std::io::copy(&mut data.take(piece.len), &mut file)?;
        if written != piece.len {
            bail!("saved contents of resource {} are truncated", piece.res);
        }
        Ok(())
    }

    /// A buffer's bytes as they were for the command `at` (`<place>:<command>`;
    /// the end of the frame when not given): what it held at the start of the
    /// frame, what the CPU put into it before each submission up to that one,
    /// and what earlier commands of the frame copied into it. What the card
    /// itself wrote into a buffer by other means is not in a capture.
    pub fn buffer(&self, res: u32, at: Option<(usize, usize)>) -> Result<Vec<u8>> {
        let size_of = |id: u32| -> Result<usize> {
            let r = self.resource(id).with_context(|| format!("resource {id} is not in the capture"))?;
            if !r.is_buffer() {
                bail!("resource {id} is not a buffer");
            }
            Ok(r.desc.width as usize)
        };
        let (last_place, last_command) = at.unwrap_or((self.places.len(), 0));
        let submit = self.places.get(last_place).map_or(self.frame.submits.len().saturating_sub(1), |p| p.0);

        // The copies and writes the frame makes before that command, and the
        // buffers they need: this one and what is copied into it.
        enum Change {
            Copy { dst: u32, dst_at: u64, src: u32, src_at: u64, len: u64 },
            Write { res: u32, at: u64, value: u32 },
        }
        let mut changes: Vec<(usize, usize, Change)> = Vec::new();
        let mut wanted: BTreeSet<u32> = BTreeSet::from([res]);
        for (place, (s, l)) in self.places.iter().enumerate() {
            if place > last_place || *s > submit {
                break;
            }
            for (n, c) in self.commands[*l].iter().enumerate() {
                if place == last_place && n >= last_command {
                    break;
                }
                match c {
                    Cmd::CopyBuffer { dst, dst_at, src, src_at, len } => {
                        changes.push((place, n, Change::Copy { dst: *dst, dst_at: *dst_at, src: *src, src_at: *src_at, len: *len }));
                        if wanted.contains(dst) {
                            wanted.insert(*src);
                        }
                    }
                    Cmd::CopyResource { dst, src } => {
                        changes.push((place, n, Change::Copy { dst: *dst, dst_at: 0, src: *src, src_at: 0, len: u64::MAX }));
                        if wanted.contains(dst) {
                            wanted.insert(*src);
                        }
                    }
                    Cmd::WriteImmediate { all } => {
                        for (va, value, _) in all {
                            if let Va::At { res, offset } = va {
                                changes.push((place, n, Change::Write { res: *res, at: *offset, value: *value }));
                                wanted.insert(*res);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // A copy's source may itself be filled by a copy.
        loop {
            let before = wanted.len();
            for (_, _, c) in &changes {
                if let Change::Copy { dst, src, .. } = c
                    && wanted.contains(dst)
                {
                    wanted.insert(*src);
                }
            }
            if wanted.len() == before {
                break;
            }
        }

        let mut state: HashMap<u32, Vec<u8>> = HashMap::new();
        for id in &wanted {
            state.insert(*id, vec![0u8; size_of(*id)?]);
        }
        let contents = self.folder.join("contents.bin");
        for c in self.frame.contents.iter().filter(|c| wanted.contains(&c.res) && c.file != ZERO) {
            let bytes = read_at(&contents, c.file, c.len)?;
            put(&mut state, c.res, c.first, &bytes);
        }
        let deltas = self.folder.join("deltas.bin");
        let mut next = 0;
        for (s, submission) in self.frame.submits.iter().enumerate().take(submit + 1) {
            for d in submission.deltas.iter().filter(|d| wanted.contains(&d.res) && d.file != ZERO) {
                let bytes = read_at(&deltas, d.file, d.len)?;
                put(&mut state, d.res, d.at, &bytes);
            }
            let here = self.places.iter().enumerate().filter(|(_, (ps, _))| *ps == s).map(|(p, _)| p);
            for place in here {
                while let Some((p, _, change)) = changes.get(next) {
                    if *p != place {
                        break;
                    }
                    match change {
                        Change::Copy { dst, dst_at, src, src_at, len } => {
                            let from = state.get(src).cloned().unwrap_or_default();
                            let len = (*len).min(from.len() as u64) as usize;
                            let (src_at, dst_at) = (*src_at as usize, *dst_at as usize);
                            if src_at + len <= from.len() {
                                put(&mut state, *dst, dst_at as u64, &from[src_at..src_at + len]);
                            }
                        }
                        Change::Write { res, at, value } => put(&mut state, *res, *at, &value.to_le_bytes()),
                    }
                    next += 1;
                }
            }
        }
        state.remove(&res).with_context(|| format!("resource {res} is not in the capture"))
    }
}
