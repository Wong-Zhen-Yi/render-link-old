#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn attach_console_for_cli() {
    // Double-clicking the app or starting its GUI or tray needs no console.
    let mut args = std::env::args_os().skip(1);
    let wants_gui = match args.next() {
        None => true,
        Some(first) => {
            (first.eq_ignore_ascii_case("gui") || first.eq_ignore_ascii_case("tray"))
                && args.next().is_none()
        }
    };
    if !wants_gui {
        // SAFETY: AttachConsole is a standard Win32 call taking a process ID.
        // If no parent console exists (or stdio is already redirected to pipes),
        // failure is harmless and ignored.
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(
                windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
}

fn main() {
    #[cfg(windows)]
    attach_console_for_cli();
    render_link::main();
}
