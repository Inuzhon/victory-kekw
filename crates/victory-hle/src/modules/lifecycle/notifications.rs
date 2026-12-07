use super::*;

/// Registered routines and the invocations currently running outside the lock.
pub(crate) struct NotificationState {
    pub(crate) entries: Vec<Registration>,
    running: Vec<(usize, ThreadId)>,
}

/// A notification list whose unregistration waits for any in-flight invocation
/// of that registration on another thread to return, matching Windows PSM.
pub(crate) struct Notifications {
    state: Mutex<NotificationState>,
    done: Condvar,
}

impl Notifications {
    pub(crate) const fn new() -> Self {
        Self {
            state: Mutex::new(NotificationState {
                entries: Vec::new(),
                running: Vec::new(),
            }),
            done: Condvar::new(),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, NotificationState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Adds `routine` and writes its registration id before publishing it.
    pub(crate) fn register(
        &self,
        routine: Option<Routine>,
        context: *mut c_void,
        registration: *mut usize,
    ) -> u32 {
        let Some(routine) = routine else {
            return ERROR_INVALID_PARAMETER;
        };
        if registration.is_null() {
            return ERROR_INVALID_PARAMETER;
        }
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut state = self.lock();
        // SAFETY: checked non-null; the title passes room for its registration.
        unsafe { registration.write(id) };
        state.entries.push((id, routine, context as usize));
        0
    }

    /// Removes `registration` and waits for any in-flight invocation on
    /// another thread to finish before returning.
    pub(crate) fn unregister(&self, registration: usize) {
        let me = std::thread::current().id();
        let mut state = self.lock();
        state.entries.retain(|&(id, ..)| id != registration);
        while state
            .running
            .iter()
            .any(|&(id, thread)| id == registration && thread != me)
        {
            state = self.done.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Invokes each registered routine with `flag`, re-checking registration
    /// before each call so routines unregistered mid-dispatch are skipped.
    pub(crate) fn notify(&self, flag: u8) {
        let ids: Vec<usize> = self.lock().entries.iter().map(|&(id, ..)| id).collect();
        let me = std::thread::current().id();
        for id in ids {
            let target = {
                let mut state = self.lock();
                let found = state
                    .entries
                    .iter()
                    .find(|&&(entry_id, ..)| entry_id == id)
                    .map(|&(_, routine, context)| (routine, context));
                if found.is_some() {
                    state.running.push((id, me));
                }
                found
            };
            let Some((routine, context)) = target else {
                continue;
            };
            let _active = Active {
                notifications: self,
                id,
                thread: me,
            };
            routine(flag, context as *mut c_void);
        }
    }
}

/// RAII guard marking an in-flight callback finished even on unwind.
pub(crate) struct Active<'a> {
    notifications: &'a Notifications,
    id: usize,
    thread: ThreadId,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        let mut state = self.notifications.lock();
        if let Some(pos) = state
            .running
            .iter()
            .rposition(|&(id, thread)| id == self.id && thread == self.thread)
        {
            state.running.swap_remove(pos);
        }
        drop(state);
        self.notifications.done.notify_all();
    }
}

/// Each suspend routine.
pub(crate) static ROUTINES: Notifications = Notifications::new();

/// Each constrained-change routine.
pub(crate) static CONSTRAINED: Notifications = Notifications::new();

/// How long the console lets suspend routines run before it ends the title.
pub(crate) const SUSPEND_DEADLINE: Duration = Duration::from_secs(1);

pub(crate) const ERROR_INVALID_PARAMETER: u32 = 87;

pub extern "system" fn RegisterAppStateChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    ROUTINES.register(routine, context, registration)
}

pub extern "system" fn UnregisterAppStateChangeNotification(registration: usize) {
    ROUTINES.unregister(registration);
}

/// The host's own version never calls the routine (a desktop app is never
/// constrained), so a title waiting for it would never suspend.
pub extern "system" fn RegisterAppConstrainedChangeNotification(
    routine: Option<Routine>,
    context: *mut c_void,
    registration: *mut usize,
) -> u32 {
    CONSTRAINED.register(routine, context, registration)
}

pub extern "system" fn UnregisterAppConstrainedChangeNotification(registration: usize) {
    CONSTRAINED.unregister(registration);
}

/// The window procedure a title window had before ours. `victory_gpu`'s
/// `title_window` looks for this property by its name too, to know the
/// title's window from the others of the process.
pub(crate) const TITLE_PROC: PCWSTR = w!("victory.wndproc");
/// An owned black backdrop window placed behind an aspect-fitted fullscreen window.
pub(crate) const BACKDROP_PROP: PCWSTR = w!("victory.backdrop");

/// Fullscreen, the English keyboard and the mouse capture are asked for
/// (`=1`, or the F1 menu): left unset, the window and input stay as before.
pub(crate) fn enabled(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|v| v == "1" || (name == "VICTORY_FULLSCREEN" && v == "stretch"))
}
