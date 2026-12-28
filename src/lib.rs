//! Render Link: multi-machine render offload, compute pool scheduler, load guard,
//! MCP server, and desktop monitor across Linux, Windows, and macOS.

pub mod gui;
pub mod mcp;
pub mod pool;
pub mod process;
pub mod util;

use anyhow::Result;
#[cfg(target_os = "linux")]
use clap::CommandFactory;
use clap::{Parser, Subcommand};

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Program file name, without `.exe`.
pub const PROGRAM: &str = "render-link";
/// Short CLI name.
pub const COMMAND: &str = "render-link";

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
    /// Run the background load-guard daemon and HTTP snapshot server on this computer.
    Guard {
        /// TCP port for read-only load-guard JSON snapshots (GET /guard).
        #[arg(long, default_value_t = pool::guard::DEFAULT_GUARD_PORT)]
        port: u16,
    },
    /// Parallelize commands, item fan-outs, and DAG pipelines across your computers.
    Pool {
        #[command(subcommand)]
        command: pool::PoolCommand,
    },
    /// Fan out a command over items, files, globs, or numeric ranges across your computers.
    Map(pool::PoolMapArgs),
    /// Execute a multi-stage parallel DAG pipeline JSON across your computers.
    Pipeline(pool::PoolPipelineArgs),
    /// Serve Render Link's compute-pool tools to coding agents over MCP stdio.
    Mcp,
}

pub fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("render_link=info"))
        .format_target(false)
        .init();
    if let Err(e) = entry() {
        eprintln!("[render-link ERROR] {e:#}");
        std::process::exit(1);
    }
}

fn entry() -> Result<()> {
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
        return gui::run();
    };
    dispatch(command)
}

fn dispatch(command: Command) -> Result<()> {
    match command {
        Command::Gui => gui::run(),
        Command::Guard { port } => pool_runtime()?.block_on(pool::guard::run_daemon(port)),
        Command::Pool { command } => {
            let code = pool_runtime()?.block_on(pool::main(command))?;
            std::process::exit(code);
        }
        Command::Map(args) => {
            let code = pool_runtime()?.block_on(pool::cmd_map(args))?;
            std::process::exit(code);
        }
        Command::Pipeline(args) => {
            let code = pool_runtime()?.block_on(pool::cmd_pipeline(args))?;
            std::process::exit(code);
        }
        Command::Mcp => mcp::main(),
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
