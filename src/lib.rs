//! Render Link: multi-machine render offload, compute pool scheduler, load guard,
//! MCP server, and desktop monitor across Linux, Windows, and macOS.

mod cli;
pub mod gui;
pub mod mcp;
pub mod pool;
pub mod process;
pub mod transport;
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
    bin_name = COMMAND,
    version = env!("CARGO_PKG_VERSION"),
    about = "Run render and compute jobs across your computers. Run without a command to open Render Link",
    after_help = "Examples:\n  rl devices\n  rl run local ffmpeg -version\n  rl submit --job preview --sync-in ./scene auto blender -b {in}/scene.blend -f 1\n  rl jobs --json"
)]
struct Cli {
    /// Skip the startup update check for this launch. RENDER_LINK_SKIP_CHECKS=1 does the same.
    #[arg(long)]
    skip_checks: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Check Render Link, SSH/Tailscale transport, and load guards across the pool.
    Health {
        #[arg(long, default_value_t = pool::guard::DEFAULT_GUARD_PORT)]
        port: u16,
        #[arg(long)]
        json: bool,
    },
    /// Open the app window or bring the open one forward.
    Gui {
        /// Keep the desktop attached to this terminal and show its logs.
        #[arg(long)]
        foreground: bool,
    },
    /// Close and reopen the desktop without stopping the guard or jobs.
    Restart,
    /// Install the latest signed release (or build from a local checkout with --local) when local jobs are idle, and sync peer computers running a different version.
    Update {
        /// Check for a newer signed version and peer version differences without installing.
        #[arg(long, conflicts_with = "local")]
        check: bool,
        /// Build and install from a local Render Link checkout (defaults to the current repo or ~/Documents/GitHub/render-link).
        #[arg(long, value_name = "DIR", num_args = 0..=1)]
        local: Option<Option<std::path::PathBuf>>,
        /// Target installation directory for --local (defaults to the installed rl directory).
        #[arg(long, value_name = "DIR", requires = "local")]
        dir: Option<std::path::PathBuf>,
        /// Skip checking and updating remote peer computers.
        #[arg(long, conflicts_with = "local")]
        no_peers: bool,
        #[arg(long)]
        json: bool,
    },
    /// Start in the system tray with the monitor closed.
    Tray,
    /// Run the load guard and serve resource snapshots on this computer.
    Guard {
        /// TCP port for read-only load-guard JSON snapshots (GET /guard).
        #[arg(long, default_value_t = pool::guard::DEFAULT_GUARD_PORT)]
        port: u16,
    },
    /// Serve Render Link tools to coding agents over MCP on stdin and stdout.
    Mcp,
    /// Internal Windows sleep helper spawned in a short-lived child process.
    #[cfg(windows)]
    #[command(hide = true)]
    WindowsSuspend,
    /// Backwards-compatible alias for `rl <subcommand>`.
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
    let skip_checks =
        cli.skip_checks || std::env::var_os("RENDER_LINK_SKIP_CHECKS").is_some_and(|v| v == "1");
    match cli.command.unwrap_or(Command::Gui { foreground: false }) {
        launch @ (Command::Gui { .. } | Command::Tray | Command::Restart) => {
            launch_gui(launch, prefer_gui_binary, skip_checks)
        }
        Command::Health { port, json } => pool_runtime()?.block_on(cli::health(port, json)),
        Command::Update {
            check,
            local,
            dir,
            no_peers,
            json,
        } => cli::update(check, local, dir, no_peers, json),
        Command::Guard { port } => guard_runtime()?.block_on(pool::guard::run_daemon(port)),
        Command::Mcp => mcp::main(),
        #[cfg(windows)]
        Command::WindowsSuspend => util::suspend_windows(),
        Command::Pool { command } | Command::Direct(command) => {
            let code = pool_runtime()?.block_on(pool::main(command))?;
            std::process::exit(code);
        }
    }
}

fn launch_gui(launch: Command, prefer_gui_binary: bool, skip_checks: bool) -> Result<()> {
    use std::{io::IsTerminal, process::Stdio};

    let foreground = matches!(launch, Command::Gui { foreground: true });
    let restart = matches!(launch, Command::Restart);
    let tray = matches!(launch, Command::Tray);
    #[cfg(target_os = "linux")]
    anyhow::ensure!(
        gui::display_configured(),
        "No graphical session found. Run rl --help for terminal commands."
    );
    let terminal = std::io::stdin().is_terminal() || std::io::stderr().is_terminal();
    let console = cfg!(windows) && prefer_gui_binary;
    if !foreground && (restart || console || (terminal && !tray)) {
        let mut exe = std::env::current_exe()?;
        if console {
            let desktop = exe.with_file_name("render-link.exe");
            if desktop.is_file() {
                exe = desktop;
            } else if tray {
                return gui::start(true, skip_checks);
            }
        }
        if restart {
            gui::close_for_restart()?;
        }
        let mut cmd = std::process::Command::new(exe);
        if skip_checks {
            cmd.arg("--skip-checks");
        }
        if tray {
            cmd.arg("tray");
        } else {
            cmd.args(["gui", "--foreground"]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = util::spawn_detached_hidden(&mut cmd)?;
        return gui::wait_for_desktop(&mut child);
    }
    gui::start(tray, skip_checks)
}

fn guard_runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(4)
        .thread_keep_alive(std::time::Duration::from_secs(60))
        .enable_all()
        .build()?)
}

fn pool_runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(8)
        .thread_keep_alive(std::time::Duration::from_secs(10))
        .enable_all()
        .build()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_args(args: &[&str]) -> pool::PoolRunArgs {
        let cli = Cli::try_parse_from(args).unwrap();
        let cmd = match cli.command.unwrap() {
            Command::Direct(command) | Command::Pool { command } => command,
            _ => panic!("expected a pool command"),
        };
        match cmd {
            pool::PoolCommand::Run(args) | pool::PoolCommand::Submit(args) => args,
            _ => panic!("expected run or submit"),
        }
    }

    #[test]
    fn positional_device_syntax_forwards_child_options() {
        for action in ["run", "submit"] {
            let args = run_args(&[
                "rl", action, "--job", "preview", "room-pc", "tool", "--json", "--target", "test",
                "--", "-x",
            ]);
            assert_eq!(args.device.as_deref(), Some("room-pc"));
            assert_eq!(args.job.as_deref(), Some("preview"));
            assert!(!args.json);
            assert_eq!(
                args.command,
                ["tool", "--json", "--target", "test", "--", "-x"]
            );
            assert!(Cli::try_parse_from(["rl", action, "room-pc"]).is_err());
            assert!(
                Cli::try_parse_from(["rl", action, "--target", "local", "room-pc", "tool"])
                    .is_err()
            );
        }
    }

    #[test]
    fn explicit_separator_preserves_legacy_commands_and_defaults() {
        let args = run_args(&[
            "render-link",
            "pool",
            "run",
            "--target",
            "local",
            "--",
            "room-pc",
            "--help",
        ]);
        assert_eq!(args.device, None);
        assert_eq!(args.target, "local");
        assert_eq!(args.command, ["room-pc", "--help"]);
        let args = run_args(&["rl", "submit", "--", "tool", "--json"]);
        assert_eq!(args.device, None);
        assert_eq!(args.target, "auto");
        assert_eq!(args.command, ["tool", "--json"]);
    }

    #[test]
    fn update_command_supports_local_checkout_and_target_dir() {
        let cli = Cli::try_parse_from(["rl", "update", "--local"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Update {
                check: false,
                local: Some(None),
                dir: None,
                no_peers: false,
                json: false,
            })
        ));

        let cli = Cli::try_parse_from([
            "rl",
            "update",
            "--local",
            "/tmp/repo",
            "--dir",
            "/tmp/bin",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Update {
                check: false,
                local: Some(Some(ref p)),
                dir: Some(ref d),
                no_peers: false,
                json: true,
            }) if p == std::path::Path::new("/tmp/repo") && d == std::path::Path::new("/tmp/bin")
        ));

        let cli = Cli::try_parse_from(["rl", "update", "--check", "--no-peers"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Update {
                check: true,
                local: None,
                dir: None,
                no_peers: true,
                json: false,
            })
        ));

        assert!(Cli::try_parse_from(["rl", "update", "--check", "--local"]).is_err());
        assert!(Cli::try_parse_from(["rl", "update", "--no-peers", "--local"]).is_err());
        assert!(Cli::try_parse_from(["rl", "update", "--dir", "/tmp/bin"]).is_err());
    }
}
