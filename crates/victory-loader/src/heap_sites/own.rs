use super::*;

/// The sites [`sites`] adds to renderer port #2's.
pub(crate) const OWN: [Site; 31] = [
    // The frame allocator's node functions (+0x188430 and its copy +0x2474a90,
    // with their callees): every store into the node, the objects it names
    // and the page headers, hooked from what each register holds, not from
    // what faulted. A store that lands outside the heap is done as before.
    // +0x188493..: the node's page header noted in the caller's object, the node pushed on the header's list, the header's head set (`[rdi+10h]`, `[rbx]`, `[rcx+rax+48h]`); a `shl` sets the flags after.
    Site {
        name: "frame allocator node pushed on its page's list",
        window: 0x18848f,
        len: 33, digest: 0x3968367a553edc70, tls: &[],
        span: 4,
        insns: &[
            Insn::Store(4, Note::Other),
            Insn::Plain(5),
            Insn::Store(3, Note::Other),
            Insn::Store(5, Note::Other),
        ],
        flags_live: false,
    },
    // +0x2474af3..: the same in the copy of the function (allocator +0x4e32440).
    Site {
        name: "frame allocator node pushed on its page's list (copy)",
        window: 0x2474aef,
        len: 33, digest: 0x3968367a553edc70, tls: &[],
        span: 4,
        insns: &[
            Insn::Store(4, Note::Other),
            Insn::Plain(5),
            Insn::Store(3, Note::Other),
            Insn::Store(5, Note::Other),
        ],
        flags_live: false,
    },
    // +0x188504: the node's second word (`[rbx+8]`), after a virtual call returns; a call follows.
    Site {
        name: "frame allocator node: its object",
        window: 0x1884fe,
        len: 17, digest: 0xfe98c4f1cd697e6a, tls: &[],
        span: 3,
        insns: &[Insn::Plain(3), Insn::Store(4, Note::Other)],
        flags_live: false,
    },
    // +0x2474b64: the same in the copy.
    Site {
        name: "frame allocator node: its object (copy)",
        window: 0x2474b5e,
        len: 17, digest: 0x00f0eb99a8bee67c, tls: &[],
        span: 3,
        insns: &[Insn::Plain(3), Insn::Store(4, Note::Other)],
        flags_live: false,
    },
    // +0x18850d: the node's third word and the object noted in the caller's (`[rbx+10h]`, `[rdi+8]`), where the call returns; the span ends at a branch target.
    Site {
        name: "frame allocator node: its value",
        window: 0x18850d,
        len: 7, digest: 0x577fd2a4ebb25fba, tls: &[],
        span: 0,
        insns: &[Insn::Store(3, Note::Other), Insn::Store(4, Note::Other)],
        flags_live: false,
    },
    // +0x2474b6d: the same in the copy.
    Site {
        name: "frame allocator node: its value (copy)",
        window: 0x2474b6d,
        len: 7, digest: 0x577fd2a4ebb25fba, tls: &[],
        span: 0,
        insns: &[Insn::Store(3, Note::Other), Insn::Store(4, Note::Other)],
        flags_live: false,
    },
    // +0x188549: what +0x2474be0 or +0x2474c50 returned, noted in the caller's object (`[rdi+50h]`, `[rdi+48h]`), from the branch target where both meet; a call follows.
    Site {
        name: "frame allocator user noted",
        window: 0x18853e,
        len: 21, digest: 0x4fa3e2d367296710, tls: &[],
        span: 5,
        insns: &[
            Insn::Plain(3),
            Insn::Plain(3),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
        ],
        flags_live: false,
    },
    // +0x2474ba9: the same in the copy.
    Site {
        name: "frame allocator user noted (copy)",
        window: 0x2474b9e,
        len: 21, digest: 0xcc2fc61c5f31d946, tls: &[],
        span: 5,
        insns: &[
            Insn::Plain(3),
            Insn::Plain(3),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
        ],
        flags_live: false,
    },
    // +0x18855b: the record +0x4f202c0 returned, filled (`[rax]` to `[rax+28h]`); an `add rsp` follows.
    Site {
        name: "frame allocator record filled",
        window: 0x188554,
        len: 29, digest: 0x332512198c13c683, tls: &[],
        span: 5,
        insns: &[
            Insn::Plain(2),
            Insn::Store(2, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(3, Note::Other),
        ],
        flags_live: false,
    },
    // +0x2474bbb: the same in the copy (+0x52234f0).
    Site {
        name: "frame allocator record filled (copy)",
        window: 0x2474bb4,
        len: 29, digest: 0x0beb99769d1c7117, tls: &[],
        span: 5,
        insns: &[
            Insn::Plain(2),
            Insn::Store(2, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(3, Note::Other),
        ],
        flags_live: false,
    },
    // +0x2474a48: a loop that links the allocator's objects into a list and fills them (`[r8+8]`, `[rdi]` .. `[rdi+28h]`), from its top; a `test` follows.
    Site {
        name: "frame allocator objects linked",
        window: 0x2474a42,
        len: 34, digest: 0x6827685c1c7c0bb1, tls: &[],
        span: 0,
        insns: &[
            Insn::Plain(3),
            Insn::Plain(3),
            Insn::Store(4, Note::Other),
            Insn::Store(3, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(3, Note::Other),
            Insn::Store(3, Note::Other),
        ],
        flags_live: false,
    },
    // +0x2474a69: the list's last object pointed at its global head (`[rdx+8]`; the head itself is a global); an `add rsp` follows.
    Site {
        name: "frame allocator objects' list ended",
        window: 0x2474a62,
        len: 29, digest: 0x37a0f0ca42b45663, tls: &[],
        span: 0,
        insns: &[
            Insn::Relative(7, 3),
            Insn::Store(4, Note::Other),
            Insn::Relative(7, 3),
        ],
        flags_live: false,
    },
    // +0x2474c8e: +0x2474c50's next index (`[rdi+20h]`); an `add rsp` follows.
    Site {
        name: "frame allocator user's index",
        window: 0x2474c88,
        len: 9, digest: 0xee48ee3ac3926b32, tls: &[],
        span: 3,
        insns: &[Insn::Plain(3), Insn::Store(3, Note::Other)],
        flags_live: false,
    },
    // +0x4e9b4d2: the page's head written out (`[r14]`) and the `test` after.
    Site {
        name: "frame allocator page's head handed out",
        window: 0x4e9b4cb,
        len: 18, digest: 0x6b801a11a0b92580, tls: &[],
        span: 7,
        insns: &[Insn::Store(3, Note::Other), Insn::Plain(3)],
        flags_live: false,
    },
    // +0x4e9b4ff: the node (or none) noted in the page (`[rdi+48h]`) and the size left (`[rsi]`), from the branch target; the span ends at the next one.
    Site {
        name: "frame allocator page's node noted",
        window: 0x4e9b4fa,
        len: 18, digest: 0x767d5849a6c28ce9, tls: &[],
        span: 5,
        insns: &[Insn::Store(4, Note::Other), Insn::Store(3, Note::Other)],
        flags_live: false,
    },
    // +0x4e9b585: the count of the object a node names (`[rsi+0Ch]`), where a call returns; a `shl` sets the flags after.
    Site {
        name: "frame allocator object's count",
        window: 0x4e9b580,
        len: 18, digest: 0x6e701cbb1a07d9e4, tls: &[],
        span: 5,
        insns: &[Insn::Store(3, Note::Other), Insn::Plain(3)],
        flags_live: false,
    },
    Site {
        name: "persistent slot given back to its pool",
        window: 0x4fb05b5,
        len: 13, digest: 0x47803eed5cda4493, tls: &[],
        span: 3,
        insns: &[Insn::Store(2, Note::Freed), Insn::Plain(3)],
        flags_live: false,
    },
    Site {
        name: "frame allocator node filled, first two words",
        window: 0x4e9b4df,
        len: 21, digest: 0x5f1caf01e7f4926f, tls: &[],
        span: 3,
        insns: &[Insn::Store(7, Note::Other), Insn::Store(4, Note::Other)],
        flags_live: false,
    },
    Site {
        name: "frame allocator node filled, third word",
        window: 0x4e9b4f2,
        len: 10, digest: 0x249c6ee6a4c7dfc6, tls: &[],
        span: 0,
        insns: &[Insn::Plain(4), Insn::Store(4, Note::Other)],
        flags_live: true,
    },
    // +0x4d9f25f..+0x4d9f26e: four records of a table of 128 bytes, copied at
    // once by the graphics table filler (`vmovups [rbx + 60h, 40h, 20h, 0], ymm3..0`);
    // the movs after it are followed by an `xor`.
    Site {
        name: "records, graphics, four at once",
        window: 0x4d9f258,
        len: 37, digest: 0xade59691b91ea467, tls: &[],
        span: 7,
        insns: &[
            Insn::Store(5, Note::Record),
            Insn::Store(5, Note::Record),
            Insn::Store(5, Note::Record),
            Insn::Store(4, Note::Record),
        ],
        flags_live: false,
    },
    // +0x1228f1: an object the call before handed out, filled with constants
    // and floats (two loads relative to the instruction are moved with the
    // span), to its end at +60h.
    Site {
        name: "object filled after +0x555e570",
        window: 0x1228e4,
        len: 199, digest: 0x9eec84ed96a10080, tls: &[],
        span: 5,
        insns: &[
            Insn::Relative(8, 4),
            Insn::Store(4, Note::Other),
            Insn::Relative(8, 4),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Plain(4),
            Insn::Store(5, Note::Other),
            Insn::Plain(5),
            Insn::Store(5, Note::Other),
            Insn::Plain(5),
            // +0x12291f on: the next entries of the object, of 1Ch bytes each.
            Insn::Store(5, Note::Other),
            Insn::Plain(5),
            Insn::Store(5, Note::Other),
            Insn::Relative(8, 4),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Plain(4),
            Insn::Store(5, Note::Other),
            Insn::Plain(5),
            Insn::Store(5, Note::Other),
            Insn::Plain(5),
            Insn::Store(5, Note::Other),
            Insn::Plain(5),
            Insn::Store(5, Note::Other),
            Insn::Relative(8, 4),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Plain(4),
            // To the object's end at +60h; a `cmp` follows.
            Insn::Store(5, Note::Other),
            Insn::Plain(5),
            Insn::Store(5, Note::Other),
            Insn::Plain(5),
            Insn::Store(5, Note::Other),
            Insn::Plain(5),
            Insn::Store(5, Note::Other),
        ],
        flags_live: false,
    },
    // +0x325bbf9: three rows of a matrix (`vmovaps [rsi + 0, 10h, 20h]`); a
    // jump follows, and after it the title's load of its TLS array at +0x325bc08, of which the
    // window keeps nothing: `tls::redirect` makes it a call of a thunk of ours.
    Site {
        name: "matrix rows",
        window: 0x325bbf3,
        len: 25, digest: 0xf4b4e569ad380912, tls: &[],
        span: 6,
        insns: &[
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
        ],
        flags_live: true,
    },
    // +0x325bd6c: an entry of 12 bytes (`mov [rcx + r8*8 + 0, 4, 8]`); a
    // `shl` sets the flags after.
    Site {
        name: "entry of 12 bytes",
        window: 0x325bd69,
        len: 30, digest: 0x1169209db9d79132, tls: &[],
        span: 3,
        insns: &[
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(9, Note::Other),
        ],
        flags_live: false,
    },
    // +0x325be12: a loop's word (`mov [rax + r8*4], r9d`) and its `inc`; the
    // loop's `and` and `cmp` set the flags before its `jb`.
    Site {
        name: "words of a loop",
        window: 0x325be0c,
        len: 22, digest: 0x5b48da1c84deec80, tls: &[],
        span: 6,
        insns: &[Insn::Store(4, Note::Other), Insn::Plain(3)],
        flags_live: false,
    },
    // +0x325bef7: a loop's entry of 24 bytes (`mov [r9 + 0 .. 14h]`); an
    // `add` follows.
    Site {
        name: "entries of 24 bytes",
        window: 0x325bef5,
        len: 31, digest: 0xadd54ff805561dc7, tls: &[],
        span: 2,
        insns: &[
            Insn::Store(3, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
        ],
        flags_live: false,
    },
    // +0x399ca0: four words of an entry (`mov [r15 + 0, 4, 20h, 24h]`); a
    // `test` follows the movs after.
    Site {
        name: "entry at r15",
        window: 0x399c96,
        len: 34, digest: 0x8d8ee598a60be55e, tls: &[],
        span: 10,
        insns: &[
            Insn::Store(3, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
        ],
        flags_live: false,
    },
    // +0x5574df6: 96 bytes of a block the call before handed out, zeroed
    // (`vmovups [rax + 0, 20h, 40h], ymm0`); no flag is read before the
    // `imul` and `shr` after.
    Site {
        name: "block after +0x517a440 zeroed",
        window: 0x5574df1,
        len: 25, digest: 0xafbfddef190d0202, tls: &[],
        span: 5,
        insns: &[
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
        ],
        flags_live: false,
    },
    // +0x1263ad: an object of 48h bytes taken from a run of them
    // (`rdx = head[rax]`, `head[rax] = rdx + 48h`), filled; the store of the
    // head is hooked too (it is no heap memory as far as known: then it is
    // done as before).
    Site {
        name: "object of 48h bytes, from +0x126380",
        window: 0x12639f,
        len: 83, digest: 0x769409dc808f2a0e, tls: &[],
        span: 14,
        insns: &[
            Insn::Store(3, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Plain(4),
            Insn::Store(7, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Plain(3),
            Insn::Store(5, Note::Other),
            // The rest of the object (`vmovlps [rdx+40h]` last); a call follows.
            Insn::Store(5, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
        ],
        flags_live: false,
    },
    // +0x13b3df3: the same kind of object, from +0x13b3dc0, and the store of
    // its run's head.
    Site {
        name: "object of 48h bytes, from +0x13b3dc0",
        window: 0x13b3def,
        len: 112, digest: 0x61119196c478e2ab, tls: &[],
        span: 4,
        insns: &[
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
            // The rest of the object, the two loads of saved registers between
            // and the store of the run's head; an `add rsp` follows.
            Insn::Store(5, Note::Other),
            Insn::Plain(6),
            Insn::Plain(6),
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(4, Note::Other),
            Insn::Store(5, Note::Other),
            Insn::Store(5, Note::Other),
        ],
        flags_live: false,
    },
    // +0x555e3b1: the pool of persistent slots made (+0x555e340, once, when
    // the heap is): each slot's first word the index of the next, all given
    // back. The span is the store and the `inc` after the loop's target; the
    // loop's `cmp` sets the flags.
    Site {
        name: "persistent slots chained into their pool",
        window: 0x555e3ad,
        len: 18, digest: 0xa30b2de104063922, tls: &[],
        span: 4,
        insns: &[Insn::Store(3, Note::Freed), Insn::Plain(3)],
        flags_live: false,
    },
    // +0x555e3c2: the last slot's word, the end of the chain (-1); an `add
    // rsp` follows.
    Site {
        name: "persistent slots' chain ended",
        window: 0x555e3c0,
        len: 14, digest: 0xaa666f8c4c4c1c1b, tls: &[],
        span: 2,
        insns: &[Insn::Store(6, Note::Freed)],
        flags_live: false,
    },
];
