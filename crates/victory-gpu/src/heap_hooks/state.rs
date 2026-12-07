use super::*;

/// The watch's unit, and the stubs'.
pub(crate) const BLOCK: usize = 64 << 10;
/// Bytes of a view record.
pub(crate) const SLOT: usize = 32;
/// Bytes between two blocks' marks (`victory_loader::heap_sites::LINE`): a
/// cache line each, so that threads writing different blocks do not pass one
/// line around.
pub(crate) const LINE: usize = 64;
pub(crate) const SLOTS_A_BLOCK: usize = BLOCK / SLOT;

/// The cells the stubs read (`victory_loader::heap_sites`, `CELLS_LEN`
/// bytes): the heap's first byte, its length (0: nothing is hooked), what to
/// add to a title address for ours per block (0: not known, 1: none), the
/// note per slot, a mark per block for the sync and one for the watch ([`LINE`]
/// bytes apart), and whether any block's mark for the watch was set since it
/// was last told.
#[repr(C)]
pub struct Cells {
    pub(crate) base: AtomicU64,
    pub(crate) len: AtomicU64,
    pub(crate) deltas: AtomicPtr<AtomicU64>,
    pub(crate) slots: AtomicPtr<AtomicU8>,
    pub(crate) blocks: AtomicPtr<AtomicU8>,
    pub(crate) told: AtomicPtr<AtomicU8>,
    pub(crate) any: AtomicU8,
    pub(crate) _pad: [u8; 7],
}

const _: () = assert!(size_of::<Cells>() == 56);

pub(crate) static CELLS: Cells = Cells {
    base: AtomicU64::new(0),
    len: AtomicU64::new(0),
    deltas: AtomicPtr::new(std::ptr::null_mut()),
    slots: AtomicPtr::new(std::ptr::null_mut()),
    blocks: AtomicPtr::new(std::ptr::null_mut()),
    told: AtomicPtr::new(std::ptr::null_mut()),
    any: AtomicU8::new(0),
    _pad: [0; 7],
};

/// Where the stubs' cells are, for `heap_sites::apply`.
pub fn cells_address() -> usize {
    std::ptr::from_ref(&CELLS) as usize
}

/// What the stubs call for a block's way to our view, for `heap_sites::apply`.
pub fn resolve_address() -> usize {
    resolve as *const () as usize
}

/// The title's image and the hooked stores' stubs: (span in the image, stub,
/// its bytes).
pub(crate) struct Image {
    pub(crate) base: usize,
    pub(crate) size: usize,
    pub(crate) stubs: Vec<(usize, usize, usize)>,
}

pub(crate) static IMAGE: std::sync::RwLock<Option<Image>> = std::sync::RwLock::new(None);
pub(crate) static HOOKED: AtomicBool = AtomicBool::new(false);

/// The heap's first byte and length as the stubs compare them before they
/// save anything (16 bytes beside the stubs, given by the launcher): kept with
/// the cells' own.
pub(crate) static MIRROR: AtomicPtr<AtomicU64> = AtomicPtr::new(std::ptr::null_mut());

/// Sets the mirror (when the cells' base and length are set: the length last;
/// when the heap goes: the length first).
pub(crate) fn mirror(base: u64, len: u64) {
    let at = MIRROR.load(Acquire);
    if at.is_null() {
        return;
    }
    // SAFETY: 16 bytes of the stubs' memory, which stays for the run.
    unsafe {
        if len == 0 {
            (*at.add(1)).store(0, Release);
        }
        (*at).store(base, Release);
        (*at.add(1)).store(len, Release);
    }
}

/// Told by the launcher: every site of `victory_loader::heap_sites` in the
/// image at `base` (`size` bytes) is hooked, with these stubs, and the mirror
/// of the heap's place they compare is at `mirror_at`.
pub fn hooked(base: usize, size: usize, stubs: Vec<(usize, usize, usize)>, mirror_at: usize) {
    MIRROR.store(mirror_at as *mut AtomicU64, Release);
    let n = stubs.len();
    stubs_made(base, size, stubs);
    HOOKED.store(true, Release);
    tracing::info!(
        stores = n,
        "heap hooks: the title's stores into its view heap are hooked; the heap's memory is guarded, a write no hook takes is traced (VICTORY_HEAP_HOOKS; VICTORY_HEAP_HOOKS_STRICT=1 stops the process there)"
    );
}

/// The image at `base` (`size` bytes) and stubs of hooked stores in it (span, stub, its
/// bytes), for the names of places ([`place`]): the heap hooks', `crate::pool_hooks`'.
pub(crate) fn stubs_made(base: usize, size: usize, stubs: Vec<(usize, usize, usize)>) {
    let mut image = IMAGE.write().unwrap_or_else(|e| e.into_inner());
    match image.as_mut() {
        Some(image) => image.stubs.extend(stubs),
        None => *image = Some(Image { base, size, stubs }),
    }
}

/// Told by the launcher: the title's stores were not hooked, and why (a site
/// whose bytes differ: another build of the title). The heaps are synced by
/// their pages, as without the switch.
pub fn refused(why: &str) {
    tracing::warn!(
        why,
        "heap hooks: off for this executable, the view heap is synced by its pages (VICTORY_HEAP_HOOKS=1)"
    );
}

/// Whether a heap may be adopted: asked for, and the title's stores hooked.
pub(crate) fn working() -> bool {
    on() && HOOKED.load(Acquire)
}
