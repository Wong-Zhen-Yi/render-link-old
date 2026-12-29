//! Render Link: multi-machine render offload, compute pool scheduler, load guard,
//! MCP server, and desktop monitor across Linux, Windows, and macOS.

pub mod gui;
pub mod mcp;
pub mod pool;
pub mod process;
mod update;
pub mod util;

use anyhow::Result;
#[cfg(target_os = "linux")]
use clap::CommandFactory;
use clap::{Parser, Subcommand};

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Program file name, without `.exe`.
pub const PROGRAM: &str = "render-link";
/// Short CLI name installed alongside `render-link`.
pub const COMMAND: &str = "rl";

#[derive(Parser)]
#[command(
    name = COMMAND,
    version = env!("CARGO_PKG_VERSION"),
    about = "Multi-machine render offload, compute pool scheduler, load guard, and desktop monitor"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Open the Render Link desktop window.
    Gui,
    /// Start Render Link in the system tray with the monitor closed.
    Tray,
    /// Run the background load-guard daemon and HTTP snapshot server on this computer.
    Guard {
        /// TCP port for read-only load-guard JSON snapshots (GET /guard).
        #[arg(long, default_value_t = pool::guard::DEFAULT_GUARD_PORT)]
        port: u16,
    },
    /// Serve Render Link's compute-pool tools to coding agents over MCP stdio.
    Mcp,
    /// Backwards-compatible alias for `rl <subcommand>` (matches `cl pool ...`).
    #[command(hide = true)]
    Pool {
        #[command(subcommand)]
        command: pool::PoolCommand,
    },
    #[command(flatten)]
    Direct(pool::PoolCommand),
}

pub fn main() {
    init_logging();
    if let Err(e) = entry(false) {
        eprintln!("[rl ERROR] {e:#}");
        std::process::exit(1);
    }
}

/// Entry point for the console-subsystem `rl` binary.
///
/// On Windows, `rl.exe` is built with the console subsystem so PowerShell and
/// `cmd.exe` wait synchronously and receive stdout/stderr natively; when asked
/// to open the GUI (`rl` or `rl gui`), it launches sibling `render-link.exe`
/// detached so no console window stays attached.
pub fn main_cli() {
    init_logging();
    if let Err(e) = entry(true) {
        eprintln!("[rl ERROR] {e:#}");
        std::process::exit(1);
    }
}

fn init_logging() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("render_link=info"))
        .format_target(false)
        .init();
}

fn entry(prefer_gui_binary: bool) -> Result<()> {
    let cli = Cli::parse();
    #[cfg(target_os = "linux")]
    if cli.command.is_none() && !gui::display_configured() {
        eprintln!(
            "No graphical session found. These Render Link commands are available in this terminal."
        );
        Cli::command().print_help()?;
        println!();
        return Ok(());
    }
    let Some(command) = cli.command else {
        return launch_gui(prefer_gui_binary, false);
    };
    dispatch(command, prefer_gui_binary)
}

fn dispatch(command: Command, prefer_gui_binary: bool) -> Result<()> {
    match command {
        Command::Gui => launch_gui(prefer_gui_binary, false),
        Command::Tray => launch_gui(prefer_gui_binary, true),
        Command::Guard { port } => pool_runtime()?.block_on(pool::guard::run_daemon(port)),
        Command::Mcp => mcp::main(),
        Command::Pool { command } | Command::Direct(command) => {
            let code = pool_runtime()?.block_on(pool::main(command))?;
            std::process::exit(code);
        }
    }
}

fn launch_gui(prefer_gui_binary: bool, tray_only: bool) -> Result<()> {
    #[cfg(windows)]
    if prefer_gui_binary
        && let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let gui_exe = dir.join(format!("{PROGRAM}.exe"));
        if gui_exe.is_file() && gui_exe != exe {
            let mut cmd = std::process::Command::new(&gui_exe);
            cmd.arg(if tray_only { "tray" } else { "gui" })
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            util::spawn_detached_hidden(&mut cmd)?;
            return Ok(());
        }
    }
    let _ = prefer_gui_binary;
    if tray_only {
        gui::run_tray()
    } else {
        gui::run()
    }
}

fn pool_runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .thread_keep_alive(std::time::Duration::from_secs(10))
        .enable_all()
        .build()?)
}
