use super::*;

/// Kept for the whole run: the title holds on to the pointers.
pub(crate) fn title_argv(program: &str, args: &[String]) -> TitleArgv {
    let list: Vec<*mut c_char> = std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .filter_map(|a| std::ffi::CString::new(a).ok())
        .map(std::ffi::CString::into_raw)
        .collect();
    let count = list.len() as i32;
    // `argv[argc]` is null.
    let list: Box<[*mut c_char]> = list.into_iter().chain(Some(std::ptr::null_mut())).collect();
    TitleArgv {
        count: count.into(),
        list: Box::leak(list).as_mut_ptr().into(),
    }
}

pub(crate) fn argv() -> &'static TitleArgv {
    static ARGV: std::sync::OnceLock<TitleArgv> = std::sync::OnceLock::new();
    ARGV.get_or_init(|| {
        // The program's name stays what the host says (as it was before).
        let program = std::env::args_os().next().unwrap_or_default();
        let args = runtime::title_args();
        tracing::info!(?args, "the title's arguments");
        title_argv(&program.to_string_lossy(), args)
    })
}

/// See [`TitleArgv`].
pub extern "C" fn __p___argc() -> *mut i32 {
    argv().count.get()
}

/// See [`TitleArgv`].
pub extern "C" fn __p___argv() -> *mut *mut *mut c_char {
    argv().list.get()
}

/// One argument as `CommandLineToArgvW` and the C runtime read it back:
/// quoted when empty or holding a blank or quote, a quote escaped, and the
/// backslashes before a quote (or the closing one) doubled.
pub(crate) fn quote_arg(arg: &str, line: &mut String) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\x0b', '"']) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut slashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => slashes += 1,
            '"' => {
                line.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
                slashes = 0;
            }
            _ => {
                line.extend(std::iter::repeat_n('\\', slashes));
                slashes = 0;
            }
        }
        if c != '\\' {
            line.push(c);
        }
    }
    line.extend(std::iter::repeat_n('\\', slashes * 2));
    line.push('"');
}

/// The program and the title's arguments as one command line. The program
/// is read without escapes (up to the first blank, or between quotes), so
/// it is only quoted, which a path without quotes survives.
pub(crate) fn command_line(program: &str, args: &[String]) -> String {
    let mut line = if program.contains([' ', '\t']) {
        format!("\"{program}\"")
    } else {
        program.to_owned()
    };
    for arg in args {
        line.push(' ');
        quote_arg(arg, &mut line);
    }
    line
}

/// The title's command line, both widths, kept for the whole run: the
/// title may hold on to the pointer.
pub(crate) fn title_command_line() -> &'static (std::ffi::CString, Vec<u16>) {
    static LINE: std::sync::OnceLock<(std::ffi::CString, Vec<u16>)> = std::sync::OnceLock::new();
    LINE.get_or_init(|| {
        let program = std::env::args_os().next().unwrap_or_default();
        let line = command_line(&program.to_string_lossy(), runtime::title_args());
        tracing::info!(%line, "the title's command line");
        let wide: Vec<u16> = line.encode_utf16().chain(Some(0)).collect();
        (host::ansi(&wide), wide)
    })
}

/// The command line that matches [`__p___argv`]: the host's is ours
/// (`victory play <exe> --res ...`), options the title must not see. The
/// narrow line is the wide one in the ANSI code page, as Windows gives it
/// (a character the code page lacks becomes its default character); a NUL
/// inside an argument ends it there, as in [`title_argv`].
pub extern "system" fn GetCommandLineA() -> *const c_char {
    title_command_line().0.as_ptr()
}

/// See [`GetCommandLineA`].
pub extern "system" fn GetCommandLineW() -> *const u16 {
    title_command_line().1.as_ptr()
}
