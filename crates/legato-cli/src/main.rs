//! `legato`: share one keyboard and mouse between machines.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use legato_core::{Align, Side};
use legato_engine::{Engine, Status};
use legato_net::PairedPeer;

mod audio;
mod commands;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Parser)]
#[command(
    name = "legato",
    version,
    about = "Use one keyboard and mouse across your computers"
)]
struct Cli {
    /// State directory (identity, paired devices, settings). Defaults to the per-user app
    /// data directory; `LEGATO_HOME` also works.
    #[arg(long, global = true, value_name = "DIR")]
    home: Option<PathBuf>,
    /// More logging (-v debug, -vv trace).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List Legato devices on this network, and paired devices.
    Devices {
        /// Keep watching until Ctrl+C.
        #[arg(long)]
        watch: bool,
    },
    /// Pair with a device on this network. Run it on both devices.
    Pair {
        /// Name (or id prefix) of the device to pair with. Leave out to choose from a list,
        /// or to wait for the other device to start pairing.
        device: Option<String>,
    },
    /// Forget a paired device.
    Unpair {
        /// Paired device name or unique ID prefix.
        device: String,
    },
    /// Say where a paired device sits, e.g. `legato layout MacBook --side below --display 2`.
    Layout {
        /// Paired device name or unique ID prefix.
        device: String,
        #[arg(long, value_enum)]
        side: SideArg,
        /// This machine's display it sits next to, counted from 1, left to right (see
        /// `legato doctor`).
        #[arg(long)]
        display: usize,
        #[arg(long, value_enum, default_value = "center")]
        align: AlignArg,
        /// Shift along the shared edge, in scaled pixels.
        #[arg(long, default_value_t = 0.0, allow_hyphen_values = true)]
        nudge: f64,
    },
    /// Start sharing: control paired devices from this machine's keyboard and mouse, or
    /// let them control this one.
    Run {
        #[command(flatten)]
        audio: audio::Options,
    },
    /// List local audio output IDs without opening a stream. Use one with run --audio-output.
    AudioOutputs,
    /// Show displays, permissions, network status and paired devices, for bug reports.
    Doctor,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum SideArg {
    Left,
    Right,
    Above,
    Below,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum AlignArg {
    Start,
    Center,
    End,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    init_logging(cli.verbose);
    #[cfg(windows)]
    legato_windows::init_dpi_awareness();

    let result = match cli.command {
        Command::Devices { watch } => commands::devices(&cli.home, watch).await,
        Command::Pair { device } => commands::pair(&cli.home, device).await,
        Command::Unpair { device } => commands::unpair(&cli.home, &device).await,
        Command::Layout {
            device,
            side,
            display,
            align,
            nudge,
        } => {
            commands::layout(
                &cli.home,
                &device,
                side.into(),
                display,
                align.into(),
                nudge,
            )
            .await
        }
        Command::Run { audio } => run(&cli.home, audio).await,
        Command::AudioOutputs => audio::list(),
        Command::Doctor => commands::doctor(&cli.home).await,
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn init_logging(verbose: u8) {
    let ours = match verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let default = format!(
        "error,legato={ours},legato_engine={ours},legato_net={ours},legato_macos={ours},legato_windows={ours}"
    );
    let filter = tracing_subscriber::EnvFilter::try_from_env("LEGATO_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(verbose > 0)
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .init();
}

impl From<SideArg> for Side {
    fn from(s: SideArg) -> Self {
        match s {
            SideArg::Left => Side::Left,
            SideArg::Right => Side::Right,
            SideArg::Above => Side::Above,
            SideArg::Below => Side::Below,
        }
    }
}

impl From<AlignArg> for Align {
    fn from(a: AlignArg) -> Self {
        match a {
            AlignArg::Start => Align::Start,
            AlignArg::Center => Align::Center,
            AlignArg::End => Align::End,
        }
    }
}

/// Starts the engine (which also makes sure no other Legato uses the same state).
pub(crate) async fn start_engine(home: &Option<PathBuf>) -> Result<std::sync::Arc<Engine>> {
    Engine::start(home.clone(), VERSION).await
}

/// Finds a paired device by id prefix or (case-insensitive) name.
fn find_paired(peers: &[PairedPeer], query: &str, allow_partial_name: bool) -> Result<PairedPeer> {
    if query.trim().is_empty() {
        bail!("specify a device name or unique ID prefix");
    }
    let q = query.to_lowercase();
    let exact: Vec<_> = peers
        .iter()
        .filter(|p| p.id.to_string().starts_with(&q) || p.name.to_lowercase() == q)
        .collect();
    let matches = if exact.is_empty() && allow_partial_name {
        peers
            .iter()
            .filter(|p| p.name.to_lowercase().contains(&q))
            .collect()
    } else {
        exact
    };
    match matches.as_slice() {
        [one] => Ok((*one).clone()),
        [] => bail!("no paired device matches \"{query}\" (see `legato devices`)"),
        many => bail!(
            "\"{query}\" matches several devices: {}",
            many.iter()
                .map(|p| format!("{} ({})", p.name, p.id))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

async fn run(home: &Option<PathBuf>, audio: audio::Options) -> Result<()> {
    let engine = Engine::start(home.clone(), VERSION).await?;
    if engine.net().paired_peers().is_empty() {
        bail!("no paired devices yet: run `legato pair` on both devices first");
    }
    let route = audio.resolve(engine.net())?;
    engine.start_sharing_with_audio(route)?;
    tracing::info!(
        "Legato {VERSION} running as \"{}\". Ctrl+C to stop.",
        engine.net().config().name
    );
    let name_of = |id: &legato_net::EndpointId| {
        engine
            .net()
            .store()
            .peer(id)
            .map_or_else(|| id.fmt_short().to_string(), |p| p.name)
    };
    let mut failed = None;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            event = engine.next_status() => {
                if let Some(text) = legato_engine::describe(&event, name_of) {
                    match &event {
                        Status::Problem(_)
                        | Status::LayoutProblem(_)
                        | Status::PeerIssue { .. }
                        | Status::FileTransferFailed { .. } => tracing::warn!("{text}"),
                        Status::Error(e) => {
                            tracing::error!("{text}");
                            failed = Some(e.clone());
                        }
                        _ => tracing::info!("{text}"),
                    }
                }
                if event == Status::Sharing(false) {
                    break;
                }
            }
        }
    }
    engine.stop_sharing().await;
    engine.net().clone().shutdown().await;
    match failed {
        Some(e) => bail!("sharing stopped: {e}"),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_selectors_resolve_to_one_full_id_or_report_the_choices() {
        let device = |name: &str, id: &str| PairedPeer {
            name: name.into(),
            id: id.parse().unwrap(),
            os: legato_proto::Os::MacOs,
            paired_at: 0,
            pairing: None,
        };
        let peers = [
            device(
                "Mac",
                "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c",
            ),
            device(
                "MacBook",
                "8139770ea87d175f56a35466c34c7ecccb8d8a91b4ee37a25df60f5b8fc9b394",
            ),
        ];
        assert_eq!(find_paired(&peers, "8A", false).unwrap(), peers[0]);
        assert_eq!(find_paired(&peers, "mac", true).unwrap(), peers[0]);
        assert_eq!(find_paired(&peers, "book", true).unwrap(), peers[1]);
        assert!(
            find_paired(&peers, "book", false).is_err(),
            "audio needs a full name"
        );
        assert!(find_paired(&peers[..1], "", true).is_err());
        for query in ["8", "ma"] {
            let error = find_paired(&peers, query, true).unwrap_err().to_string();
            for peer in &peers {
                assert!(error.contains(&peer.id.to_string()), "{error}");
            }
        }
    }
}
