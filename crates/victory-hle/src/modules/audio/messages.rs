#[cfg(feature = "diagnostics")]
use victory_formats::xma;
use super::*;

/// `VICTORY_XMA_DUMP=<dir>`: saves the context words (`<n>-<index>.ctx`)
/// and input buffer 0 (`.xma`) of the first 32 voices enabled, to test
/// the decoder on a title's streams outside the title.
#[cfg(feature = "diagnostics")]
pub(crate) fn dump_input(index: u32, context: Context) {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(dir) = std::env::var_os("VICTORY_XMA_DUMP") else {
        return;
    };
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n >= 32 {
        return;
    }
    let dir = std::path::PathBuf::from(dir);
    let words: Vec<u8> = (0..16).flat_map(|w| context.get(w).to_le_bytes()).collect();
    let input = heap_bytes(
        context.get(5) & !0x7ff,
        context.field(0, 0, 12) as usize * xma::PACKET_BYTES,
    );
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(format!("{n:02}-{index}.ctx")), words);
    let _ = std::fs::write(dir.join(format!("{n:02}-{index}.xma")), input.unwrap_or_default());
}

/// The ms of `VICTORY_VOICE_LOG=<ms>`, shared with the Opus decoder's log.
#[cfg(feature = "diagnostics")]
pub(crate) fn voice_log_ms() -> Option<u128> {
    static MS: OnceLock<Option<u128>> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_VOICE_LOG")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&ms| ms > 0)
    })
}

/// `VICTORY_VOICE_LOG=<ms>`: every `ms`, a line per enabled voice with the
/// samples per channel decoded into its ring and taken from it by the title
/// since it was enabled. A voice heard while these stand still would hold a
/// lip sync clip that follows its play position.
#[cfg(feature = "diagnostics")]
pub(crate) fn voice_log(xma: &Xma) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let Some(ms) = voice_log_ms() else {
        return;
    };
    let mut last = lock(&LAST);
    if last.is_some_and(|t| t.elapsed().as_millis() < ms) {
        return;
    }
    *last = Some(Instant::now());
    drop(last);
    for (index, slot) in xma.voices.iter().enumerate() {
        let Some(context) = xma.context(index as u32) else {
            continue;
        };
        let voice = lock(slot);
        let Some(voice) = voice.as_ref() else {
            continue;
        };
        let taken = voice.trace.taken * SAMPLES_PER_BLOCK / context.channels();
        tracing::info!(
            index,
            ms = voice.trace.since.elapsed().as_millis(),
            produced = voice.trace.produced,
            taken,
            read_bit = context.field(2, 0, 26),
            ended = voice.ended,
            "XMA voice position"
        );
    }
}

/// Starts the decoding thread on the first enabled voice, and has it fill
/// rings now: a voice just enabled or read from. The thread runs at
/// `VICTORY_XMA_PRIORITY=<-2..2>` (not given: above normal). The GPU's
/// helper and submission threads run above normal too
/// (`VICTORY_HELPER_PRIORITY=1`), and on a CPU of 8 cores their ten-odd
/// threads starved the decoder: a voice's output ring ran dry under a
/// submission's load and the audio lagged and stuttered (#1970). At the
/// helpers' level it takes its turn again; a user of many cores who
/// rather keeps the decoder out of the way of everything sets 0.
pub(crate) fn wake_decoder() {
    static DECODER: OnceLock<std::thread::Thread> = OnceLock::new();
    DECODER
        .get_or_init(|| {
            let priority = std::env::var("VICTORY_XMA_PRIORITY")
                .ok()
                .and_then(|v| v.trim().parse::<i32>().ok())
                .map_or(1, |p| p.clamp(-2, 2));
            tracing::info!(priority, "XMA decoder: thread (VICTORY_XMA_PRIORITY)");
            std::thread::Builder::new()
                .name("victory XMA decoder".into())
                .spawn(move || {
                    #[cfg(windows)]
                    if priority != 0 {
                        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
                        // SAFETY: this thread's own priority.
                        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
                    }
                    loop {
                        #[cfg(feature = "diagnostics")]
                        voice_log(&xma());
                        xma().pump();
                        // A 256-byte output block lasts 2.7 ms at 48 kHz mono.
                        std::thread::park_timeout(std::time::Duration::from_millis(2));
                    }
                })
                .map_or_else(|_| std::thread::current(), |h| h.thread().clone())
        })
        .unpark();
}

/// Runs an XMA command; false for one this does not know.
pub(crate) fn xma_command(command: u32, word: impl Fn(usize) -> Option<u32>) -> bool {
    let xma = xma();
    match command {
        ENABLE_XMA => xma.enable(word(0).unwrap_or(u32::MAX)),
        DISABLE_XMA => xma.disable(word(0).unwrap_or(u32::MAX)),
        ENABLE_XMAS | DISABLE_XMAS => {
            for i in 0..xma.voices.len() as u32 {
                if word(i as usize / 32).unwrap_or(0) & (1 << (i % 32)) != 0 {
                    match command {
                        ENABLE_XMAS => xma.enable(i),
                        _ => xma.disable(i),
                    }
                }
            }
        }
        ADVANCE_XMA_READ => xma.advance_read(word(0).unwrap_or(u32::MAX), word(1).unwrap_or(0)),
        _ => return false,
    }
    true
}

// The audio coprocessor.

pub(crate) const LOAD_FLOWGRAPH: u32 = 1;
pub(crate) const REGISTER_MESSAGES: u32 = 2;
pub(crate) const UNREGISTER_MESSAGES: u32 = 3;

pub(crate) const FLOWGRAPH_COMPLETED: u32 = 0x02;
pub(crate) const COMMAND_COMPLETED: u32 = 0x10;
pub(crate) const DISCONNECTED: u32 = 0x80;

/// Audio frames of 128 samples at 48 kHz.
pub(crate) const FRAMES_PER_SECOND: u64 = 375;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub(crate) struct Message {
    pub(crate) kind: u32,
    pub(crate) dropped: u32,
    pub(crate) usec: u32,
    pub(crate) data: [u8; 16],
}

pub(crate) struct State {
    pub(crate) connected: bool,
    /// Message kinds the title registered for.
    pub(crate) mask: u32,
    pub(crate) messages: VecDeque<Message>,
    /// Queue size given to `connect`.
    pub(crate) capacity: usize,
    /// Messages lost to a full queue since the last one queued.
    pub(crate) dropped: u32,
    pub(crate) since: Instant,
}

impl State {
    fn usec(&self) -> u64 {
        self.since.elapsed().as_micros() as u64
    }

    fn frame(&self) -> u32 {
        (self.usec() * FRAMES_PER_SECOND / 1_000_000) as u32
    }

    /// Queues a registered message; a full queue drops it and counts it in
    /// the next one that fits.
    fn post(&mut self, kind: u32, data: &[u8]) {
        if self.mask & kind == 0 {
            return;
        }
        if self.messages.len() >= self.capacity {
            self.dropped = self.dropped.saturating_add(1);
            tracing::debug!(kind, dropped = self.dropped, "coprocessor message dropped");
            return;
        }
        let mut message = Message {
            kind,
            dropped: std::mem::take(&mut self.dropped),
            usec: self.usec() as u32,
            data: [0; 16],
        };
        message.data[..data.len()].copy_from_slice(data);
        self.messages.push_back(message);
    }
}

/// The interface object: its method table, then our state.
#[repr(C)]
pub struct Acp {
    pub(crate) vtable: &'static AcpMethods,
    pub(crate) state: Mutex<State>,
}

/// Past the methods we know: a newer title's.
extern "system" fn beyond<const SLOT: usize>(_: *mut Acp) -> HRESULT {
    tracing::warn!(
        slot = format_args!("{SLOT:#x}"),
        "audio coprocessor method not implemented"
    );
    E_NOTIMPL
}

#[repr(C)]
pub(crate) struct AcpMethods {
    pub(crate) connect: extern "system" fn(*mut Acp, u32, u32) -> HRESULT,
    pub(crate) disconnect: extern "system" fn(*mut Acp) -> HRESULT,
    pub(crate) submit: extern "system" fn(*mut Acp, u32, u64, u32, *const c_void, u32) -> HRESULT,
    pub(crate) pop_message: extern "system" fn(*mut Acp, *mut Message) -> bool,
    pub(crate) message_count: extern "system" fn(*mut Acp) -> u32,
    pub(crate) release: extern "system" fn(*mut Acp),
    /// So that a method a newer title adds logs instead of jumping into
    /// whatever follows the table.
    pub(crate) spare: [extern "system" fn(*mut Acp) -> HRESULT; 8],
}

pub(crate) static ACP_METHODS: AcpMethods = AcpMethods {
    connect,
    disconnect,
    submit,
    pop_message,
    message_count,
    release,
    spare: [
        beyond::<0x30>,
        beyond::<0x38>,
        beyond::<0x40>,
        beyond::<0x48>,
        beyond::<0x50>,
        beyond::<0x58>,
        beyond::<0x60>,
        beyond::<0x68>,
    ],
};

pub(crate) fn state(this: *mut Acp) -> MutexGuard<'static, State> {
    // SAFETY: title code calls methods on the object `AcpHalCreate` made,
    // which lives until `release`.
    lock(unsafe { &(*this).state })
}

extern "system" fn connect(this: *mut Acp, commands: u32, messages: u32) -> HRESULT {
    if commands == 0 {
        return E_INVALIDARG;
    }
    let mut state = state(this);
    state.connected = true;
    state.capacity = messages as usize;
    S_OK
}

extern "system" fn disconnect(this: *mut Acp) -> HRESULT {
    let mut state = state(this);
    if !state.connected {
        return E_FAIL;
    }
    state.post(DISCONNECTED, &[]);
    state.connected = false;
    S_OK
}

/// Done at once: message registrations take effect, a flowgraph completes
/// unprocessed, a command with an id is acknowledged, and its notification
/// word is set.
extern "system" fn submit(
    this: *mut Acp,
    command: u32,
    id: u64,
    _frame: u32,
    data: *const c_void,
    notification: u32,
) -> HRESULT {
    static SEEN: Mutex<u64> = Mutex::new(0);
    if command < 64 && *lock(&SEEN) & 1 << command == 0 {
        *lock(&SEEN) |= 1 << command;
        tracing::info!(command, "first coprocessor command of this kind");
    }
    let mut state = state(this);
    let word = |at: usize| -> Option<u32> {
        // SAFETY: the command's data starts with these u32 fields.
        (!data.is_null()).then(|| unsafe { data.cast::<u32>().add(at).read_unaligned() })
    };
    match command {
        REGISTER_MESSAGES => state.mask |= word(0).unwrap_or(0),
        UNREGISTER_MESSAGES => state.mask &= !word(0).unwrap_or(0),
        LOAD_FLOWGRAPH => {
            let flowgraph = word(1).unwrap_or(0);
            state.post(FLOWGRAPH_COMPLETED, &flowgraph.to_le_bytes());
        }
        _ if xma_command(command, word) => {}
        // shortcut: context updates and the other SHAPE units' commands are
        // acknowledged but not carried out; add them when a title sends
        // them (each kind is logged once above).
        _ => {}
    }
    if id != 0 {
        let mut done = [0u8; 16];
        done[..4].copy_from_slice(&command.to_le_bytes());
        done[4..12].copy_from_slice(&id.to_le_bytes());
        done[12..].copy_from_slice(&state.frame().to_le_bytes());
        state.post(COMMAND_COMPLETED, &done);
    }
    if notification != 0
        && let Some(word) = heap_unmap(notification)
    {
        // SAFETY: a u32 in a heap block, which the title reads as volatile.
        unsafe { word.cast::<u32>().write_volatile(1) };
    }
    S_OK
}

extern "system" fn pop_message(this: *mut Acp, out: *mut Message) -> bool {
    let Some(message) = state(this).messages.pop_front() else {
        return false;
    };
    if !out.is_null() {
        // SAFETY: the title passes room for one message.
        unsafe { out.write_unaligned(message) };
    }
    true
}

extern "system" fn message_count(this: *mut Acp) -> u32 {
    state(this).messages.len() as u32
}

extern "system" fn release(this: *mut Acp) {
    // SAFETY: made by `AcpHalCreate` with `Box::into_raw`; released once.
    drop(unsafe { Box::from_raw(this) });
}

pub extern "system" fn AcpHalCreate(out: *mut *mut Acp) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    let acp = Box::new(Acp {
        vtable: &ACP_METHODS,
        state: Mutex::new(State {
            connected: false,
            mask: 0,
            messages: VecDeque::new(),
            capacity: 0,
            dropped: 0,
            since: Instant::now(),
        }),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(acp)) };
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "audio",
        dlls: &["acphal.dll"],
        exports: vec![
            hle_export!(AcpHalAllocateShapeContexts),
            hle_export!(AcpHalReleaseShapeContexts),
            hle_export!(AcpHalCreate),
            hle_export!(ApuAlloc),
            hle_export!(ApuCreateHeap),
            hle_export!(ApuFree),
            hle_export!(ApuHeapGetState),
            hle_export!(ApuIsVirtualAddressValid),
            hle_export!(ApuMapApuAddress),
            hle_export!(ApuMapVirtualAddress),
        ],
    }
}
