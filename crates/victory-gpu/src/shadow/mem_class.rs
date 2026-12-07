/// No protection known for the address (not the title's XMem memory).
pub const UNKNOWN: usize = 0;
/// `PAGE_GRAPHICS_READONLY` / `EXECUTE` / `EXECUTE_READ`: shaders cannot write it.
pub const GPU_READONLY: usize = 1;
/// `PAGE_WRITECOMBINE` with a GPU-writable bit ("garlic"): the CPU writes
/// it and reads it only uncached, which titles avoid.
pub const WRITE_COMBINED: usize = 2;
/// `PAGE_GRAPHICS_COHERENT` ("onion"): CPU cached and GPU coherent, the
/// memory made for the CPU to read what the GPU wrote.
pub const COHERENT: usize = 3;
/// CPU cached, GPU-writable, not coherent ("cached garlic", 0x2004): the
/// CPU may read GPU writes only after the title's own GPU L2 write-back.
pub const NONCOHERENT: usize = 4;
/// No GPU bits (`PAGE_READWRITE` alone, `PAGE_GRAPHICS_NOACCESS`): the
/// GPU reaches it only through another mapping of the same pages.
pub const CPU_ONLY: usize = 5;
pub const COUNT: usize = 6;
pub const NAMES: [&str; COUNT] = ["unknown", "gpu-ro", "wc", "coherent", "noncoherent", "cpu-only"];

pub fn of_protection(p: u32) -> usize {
    const RO: u32 = 0x1000 | 0x4000 | 0x8000;
    const RW: u32 = 0x2000 | 0x1_0000;
    if p & RW != 0 {
        if p & 0x2_0000 != 0 {
            COHERENT
        } else if p & 0x400 != 0 {
            WRITE_COMBINED
        } else {
            NONCOHERENT
        }
    } else if p & RO != 0 {
        GPU_READONLY
    } else {
        CPU_ONLY
    }
}
