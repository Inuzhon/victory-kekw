use super::*;

impl Threads {
    pub(crate) fn now() -> Threads {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LocalFree};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcessId, GetThreadDescription, OpenThread, THREAD_QUERY_INFORMATION,
        };
        /// `ThreadQuerySetWin32StartAddress`.
        const START: i32 = 9;
        let mut threads = Threads::default();
        // SAFETY: a snapshot of our own, walked with a sized entry; handles
        // opened here are closed; the name is the system's, freed as asked.
        unsafe {
            let own = GetCurrentProcessId();
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return threads;
            }
            let mut entry = THREADENTRY32 {
                dwSize: size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            let mut more = Thread32First(snapshot, &mut entry) != 0;
            while more {
                if entry.th32OwnerProcessID == own {
                    let thread = OpenThread(THREAD_QUERY_INFORMATION, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        let (mut cycles, mut start, mut name) = (0, 0usize, std::ptr::null_mut());
                        QueryThreadCycleTime(thread, &mut cycles);
                        NtQueryInformationThread(thread, START, (&raw mut start).cast(), 8, std::ptr::null_mut());
                        let mut text = String::new();
                        if GetThreadDescription(thread, &mut name) >= 0 && !name.is_null() {
                            let len = (0..).take_while(|&i| *name.add(i) != 0).count();
                            text = String::from_utf16_lossy(std::slice::from_raw_parts(name, len));
                            LocalFree(name.cast());
                        }
                        CloseHandle(thread);
                        threads.all.insert(entry.th32ThreadID, (cycles, text, start));
                    }
                }
                more = Thread32Next(snapshot, &mut entry) != 0;
            }
            CloseHandle(snapshot);
            threads.cycles = std::arch::x86_64::_rdtsc();
        }
        threads.ticks = super::super::record::ticks();
        threads
    }
}
