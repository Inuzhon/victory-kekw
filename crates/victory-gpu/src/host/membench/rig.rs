use super::*;


pub(crate) fn release(object: This) -> u32 {
    slot::<extern "system" fn(This) -> u32>(object, 0x10)(object)
}

/// A title queue, called through its table (newer layouts have signal and
/// wait two slots later).
pub(crate) struct Queue {
    pub(crate) this: This,
    pub(crate) newer: bool,
}

impl Queue {
pub(crate) fn new(kind: u32) -> Queue {
        // The title's description: type, priority, flags, node mask.
        let desc: [u32; 4] = [kind, 0, 0, 1];
        let mut this = std::ptr::null();
        assert_eq!(
            crate::queue::create(std::ptr::null(), desc.as_ptr().cast(), &IUNKNOWN, &mut this),
            S_OK
        );
        Queue {
            this,
            newer: crate::device::newer(),
        }
    }

pub(crate) fn execute(&self, lists: &[This]) {
        slot::<extern "system" fn(This, u32, *const This)>(self.this, 0x50)(
            self.this,
            lists.len() as u32,
            lists.as_ptr(),
        );
    }

pub(crate) fn signal(&self, fence: This, value: u64) {
        let at = if self.newer { 0x80 } else { 0x70 };
        assert_eq!(
            slot::<extern "system" fn(This, This, u64) -> HRESULT>(self.this, at)(
                self.this, fence, value
            ),
            S_OK
        );
    }

pub(crate) fn wait(&self, fence: This, value: u64) {
        let at = if self.newer { 0x88 } else { 0x78 };
        assert_eq!(
            slot::<extern "system" fn(This, This, u64) -> HRESULT>(self.this, at)(
                self.this, fence, value
            ),
            S_OK
        );
    }
}

/// A title list with an allocator of its own, open after it is made.
pub(crate) struct List {
    pub(crate) this: This,
    pub(crate) allocator: This,
    pub(crate) open: bool,
}

impl List {
pub(crate) fn new(kind: u32) -> List {
        let null = std::ptr::null();
        let (mut allocator, mut this) = (null, null);
        assert_eq!(
            crate::list::create_allocator(null, kind, &IUNKNOWN, &mut allocator),
            S_OK
        );
        assert_eq!(
            crate::list::create_list(null, 0, kind, allocator, null, &IUNKNOWN, &mut this),
            S_OK
        );
        List {
            this,
            allocator,
            open: true,
        }
    }

    /// The title's reset, before it records the list again.
pub(crate) fn begin(&mut self) {
        if !self.open {
            let reset = slot::<extern "system" fn(This, This, This) -> HRESULT>(self.this, 0x50);
            assert_eq!(reset(self.this, self.allocator, std::ptr::null()), S_OK);
            self.open = true;
        }
    }

pub(crate) fn copy(&self, dst: This, dst_offset: usize, src: This, src_offset: usize, len: usize) {
        let copy = slot::<extern "system" fn(This, This, u64, This, u64, u64)>(self.this, 0x78);
        copy(
            self.this,
            dst,
            dst_offset as u64,
            src,
            src_offset as u64,
            len as u64,
        );
    }

    /// A draw's read of title memory through a root view, as
    /// `draw::root_view` does it for a view without a length.
pub(crate) fn draw_reads(&self, address: usize) {
        crate::list::with_state(self.this, |list, _| {
            let shadow =
                crate::shadow::find(address as u64, 1).expect("a host copy of title memory");
            shadow.refresh(list, address as u64, READ.min(shadow.left(address as u64)));
        });
    }

pub(crate) fn end(&mut self) {
        assert_eq!(
            slot::<extern "system" fn(This) -> HRESULT>(self.this, 0x48)(self.this),
            S_OK
        );
        self.open = false;
    }
}

impl Drop for List {
    fn drop(&mut self) {
        release(self.this);
        release(self.allocator);
    }
}

/// The title of the bench: its queues, fence, lists and memory.
pub(crate) struct Rig {
    pub(crate) graphics: Queue,
    pub(crate) compute: Queue,
    pub(crate) fence: This,
    pub(crate) drawn: Vec<List>,
    pub(crate) computed: Vec<List>,
    /// Title buffers: the resource and the address of its memory.
    pub(crate) src: (This, usize),
    pub(crate) dst: (This, usize),
    pub(crate) big: (This, usize),
    /// The heap's first window (the reservation is kept for the process:
    /// host copies of its windows outlive the rig).
    pub(crate) heap: usize,
    pub(crate) frame: u64,
}
