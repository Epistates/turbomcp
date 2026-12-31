//! The `turbomcp` command: serve the servers in an mcpServers configuration
//! as one MCP server, and run protocol operations against any server.
#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

mod config;
mod ops;
mod proxy;
mod target;

use target::Target;

/// Bound the read itself, including pipes and files that grow while being read.
/// One extra byte distinguishes an exact fit from truncated input.
fn read_limited(input: impl std::io::Read, max_bytes: u64) -> Result<String> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    input.take(max_bytes + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= max_bytes,
        "input exceeds {max_bytes} byte limit"
    );
    Ok(String::from_utf8(bytes)?)
}

#[test]
fn limited_input_rejects_truncation_and_stops_after_one_extra_byte() {
    let mut input = &b"abcdef"[..];
    assert!(read_limited(&mut input, 3).is_err());
    assert_eq!(input, b"ef");
    assert_eq!(read_limited(input, 2).unwrap(), "ef");
}

/// What ended a command, for its exit status: `1` a tool that reported an
/// error, `2` a usage error, `3` a server that couldn't be reached or
/// started, `4` a server that answered with an error, `130` a signal, and
/// [`UNCLASSIFIED`] anything else. Attached as context, so the message keeps
/// its detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The arguments or the configuration don't describe a usable command.
    Usage,
    /// The connection, the process or the handshake failed.
    Connect,
    /// A request was answered with an error.
    Protocol,
    /// The tool ran and reported an error.
    Tool,
    /// `SIGINT` (Ctrl-C) or `SIGTERM` stopped the command.
    Interrupted,
}

/// A suggestion for what to do about a failure, attached as its outermost
/// context: printed on its own line after the error, not as part of it.
#[derive(Debug, Clone, Copy)]
pub struct Hint(pub &'static str);

impl std::fmt::Display for Hint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// The exit status of a failure none of [`Failure`] names: `EX_SOFTWARE`
/// from `sysexits.h`, kept apart from a tool's own error (`1`) so a script
/// can tell "the tool said no" from "this command broke".
const UNCLASSIFIED: u8 = 70;

impl Failure {
    fn code(self) -> u8 {
        match self {
            Self::Tool => 1,
            Self::Usage => 2,
            Self::Connect => 3,
            Self::Protocol => 4,
            // 128 + SIGINT, as a shell reports a command Ctrl-C stopped.
            Self::Interrupted => 130,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Usage => "usage",
            Self::Connect => "could not connect",
            Self::Protocol => "the server answered with an error",
            Self::Tool => "the tool reported an error",
            Self::Interrupted => "interrupted",
        })
    }
}

/// MCP from the command line: a gateway over an mcpServers configuration,
/// and protocol operations against any server (a URL, or a command to run
/// over stdio).
#[derive(Parser)]
#[command(name = "turbomcp", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the servers in an mcpServers configuration as one MCP server.
    Proxy(proxy::ProxyArgs),
    /// List a server's tools.
    Tools {
        /// Print the protocol's JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: Target,
    },
    /// List a server's resources and resource templates.
    Resources {
        /// Print the protocol's JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: Target,
    },
    /// List a server's prompts.
    Prompts {
        /// Print the protocol's JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: Target,
    },
    /// Call a tool.
    Call {
        /// The tool.
        tool: String,
        /// An argument, as `key=value` (a value that parses as JSON is JSON;
        /// repeatable).
        #[arg(short = 'a', long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,
        /// A verbatim string argument, as `key=value` (never parsed as JSON;
        /// repeatable).
        #[arg(long = "arg-str", value_name = "KEY=VALUE")]
        str_args: Vec<String>,
        /// All the arguments, as a JSON object (`--arg`/`--arg-str` add to it).
        #[arg(long = "args-json", value_name = "JSON")]
        json_args: Option<String>,
        /// Print the protocol's JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: Target,
    },
    /// Read a resource.
    Read {
        /// The resource's URI.
        uri: String,
        /// Print the protocol's JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: Target,
    },
    /// Get a prompt.
    Prompt {
        /// The prompt.
        name: String,
        /// An argument, as `key=value` (repeatable).
        #[arg(short = 'a', long = "arg", value_name = "KEY=VALUE")]
        args: Vec<String>,
        /// Print the protocol's JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: Target,
    },
    /// Show which revisions a server negotiates, who it says it is, and what
    /// it declares and offers.
    Probe {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: Target,
    },
    /// Check a server is alive and time one round trip (`ping`, or
    /// `server/discover` on 2026-07-28, which has no `ping`).
    Ping {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        target: Target,
    },
}

fn prompt_arguments(pairs: &[String]) -> Result<BTreeMap<String, String>> {
    pairs
        .iter()
        .map(|pair| {
            let (key, value) = pair
                .split_once('=')
                .context("invalid `--arg`: expected `key=value`")
                .context(Failure::Usage)?;
            Ok((key.to_owned(), value.to_owned()))
        })
        .collect()
}

async fn run(cli: Cli) -> Result<()> {
    // `proxy` handles signals itself, draining what it serves.
    if matches!(cli.command, Command::Proxy(_)) {
        return operate(cli.command).await;
    }
    // A signal's default action ends this process without running
    // destructors, and a command server runs in a process group of its own,
    // which the signal doesn't reach: one that doesn't exit when its stdin
    // closes (a browser it holds, say) would outlive us. Handled, the signal
    // drops the operation instead, and the server with it.
    let interrupted = proxy::terminated();
    tokio::select! {
        result = operate(cli.command) => result,
        () = interrupted => {
            Err(anyhow::anyhow!("stopped by a signal").context(Failure::Interrupted))
        }
    }
}

async fn operate(command: Command) -> Result<()> {
    match command {
        Command::Proxy(args) => proxy::run(args).await,
        Command::Tools { json, target } => ops::tools(&target, json).await,
        Command::Resources { json, target } => ops::resources(&target, json).await,
        Command::Prompts { json, target } => ops::prompts(&target, json).await,
        Command::Call {
            tool,
            args,
            str_args,
            json_args,
            json,
            target,
        } => {
            let args =
                ops::arguments(json_args.as_deref(), &args, &str_args).context(Failure::Usage)?;
            ops::call(&target, &tool, args, json).await
        }
        Command::Read { uri, json, target } => ops::read(&target, &uri, json).await,
        Command::Prompt {
            name,
            args,
            json,
            target,
        } => ops::prompt(&target, &name, prompt_arguments(&args)?, json).await,
        Command::Probe { json, target } => ops::probe(&target, json).await,
        Command::Ping { json, target } => ops::ping(&target, json).await,
    }
}

fn init_stderr_logging() {
    // stdout is the protocol under `proxy` (and the output otherwise): logs
    // go to stderr.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();
}

#[cfg(feature = "telemetry")]
fn init_otlp_logging(endpoint: &str) -> Result<turbomcp::telemetry::TelemetryGuard> {
    use tracing_subscriber::layer::SubscriberExt as _;
    use tracing_subscriber::util::SubscriberInitExt as _;

    proxy::validate_otlp_endpoint(endpoint).context(Failure::Usage)?;
    let config = turbomcp::telemetry::OtlpConfig::new("turbomcp-proxy").with_endpoint(endpoint);
    let guard = turbomcp::telemetry::init_otlp_providers(config)
        .context("initializing OTLP telemetry")
        .context(Failure::Usage)?;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let fmt = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt)
        .with(guard.tracing_layer())
        .init();
    Ok(guard)
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    #[cfg(feature = "telemetry")]
    let _telemetry_guard = if let Command::Proxy(ref args) = cli.command
        && let Some(ref endpoint) = args.otlp_endpoint
    {
        match init_otlp_logging(endpoint) {
            Ok(guard) => Some(guard),
            Err(e) => return report_error(e),
        }
    } else {
        init_stderr_logging();
        None
    };
    #[cfg(not(feature = "telemetry"))]
    init_stderr_logging();

    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => report_error(e),
    }
}

fn report_error(e: anyhow::Error) -> ExitCode {
    // Server text can reach the message; a terminal escape in it
    // must not reach the terminal as one.
    let hint = e.downcast_ref::<Hint>();
    let message = e
        .chain()
        .skip(usize::from(hint.is_some()))
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ");
    eprintln!("error: {}", ops::shown(&message));
    if let Some(hint) = hint {
        eprintln!("hint: {hint}");
    }
    // anyhow finds a context value through every layer above it.
    ExitCode::from(
        e.downcast_ref::<Failure>()
            .map_or(UNCLASSIFIED, |f| f.code()),
    )
}
