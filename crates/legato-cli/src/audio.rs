//! Audio selection lasts only until this invocation of `legato run` exits.

use std::collections::HashMap;

use anyhow::{Context, Result, ensure};
use legato_engine::audio::{Route, outputs};
use legato_net::Net;

#[cfg(windows)]
const OUTPUT_NOTICE: &str = "Windows also lists virtual outputs. Choose the physical speaker or headphones directly to avoid forwarding sound to other devices.";

#[derive(clap::Args)]
pub(super) struct Options {
    /// Mirror all other apps' playback to this paired computer. Local playback continues.
    #[arg(long, value_name = "DEVICE", conflicts_with_all = ["audio_output", "audio_from", "audio_local"])]
    mirror_to: Option<String>,
    /// Exact local output ID from "legato audio-outputs". Never switches to a substitute.
    #[arg(
        long,
        value_name = "ID",
        requires = "audio_from",
        allow_hyphen_values = true
    )]
    audio_output: Option<String>,
    /// Accept a paired device's audio at 0–100 percent (default 100). Repeat for multiple sources.
    #[arg(long, value_name = "DEVICE[=PERCENT]", requires = "audio_output")]
    audio_from: Vec<String>,
    /// Also mirror this machine's playback to that output. Omit if already audible there.
    #[arg(long, value_name = "PERCENT", requires = "audio_output", value_parser = clap::value_parser!(u8).range(0..=100))]
    audio_local: Option<u8>,
}

pub(super) fn list() -> Result<()> {
    let available = outputs()?;
    ensure!(!available.is_empty(), "no active audio outputs");
    #[cfg(windows)]
    eprintln!("{OUTPUT_NOTICE}");
    for output in available {
        let role = if output.is_default { " (default)" } else { "" };
        println!("{}{role}\n  {}", output.name, output.id);
    }
    Ok(())
}

fn source(value: &str) -> Result<(&str, f32)> {
    let (name, volume) = value.rsplit_once('=').unwrap_or((value, "100"));
    ensure!(!name.trim().is_empty(), "missing audio source name");
    let percent = volume
        .parse::<u8>()
        .context("expected a volume from 0 to 100")?;
    ensure!(percent <= 100, "expected a volume from 0 to 100");
    Ok((name, f32::from(percent) / 100.))
}

// Sharing private system audio must not rely on a partial name search.
fn paired(net: &Net, name: &str) -> Result<legato_net::PairedPeer> {
    let peer = crate::find_paired(net, name)?;
    ensure!(
        peer.name.to_lowercase() == name.to_lowercase()
            || peer.id.to_string().starts_with(&name.to_lowercase()),
        "use the full paired device name or a unique device ID prefix for audio"
    );
    Ok(peer)
}

impl Options {
    pub(super) fn resolve(self, net: &Net) -> Result<Option<Route>> {
        if let Some(name) = self.mirror_to {
            ensure!(!name.trim().is_empty(), "missing destination device");
            let sink = paired(net, &name)?;
            tracing::info!(peer = %sink.id.fmt_short(),
                "Audio enabled for {}. Other apps' sound, including calls and notifications, will be mirrored until you stop sharing.", sink.name);
            return Ok(Some(Route::MirrorTo(sink.id)));
        }
        let Some(id) = self.audio_output else {
            return Ok(None);
        };
        let output = outputs()?
            .into_iter()
            .find(|device| device.id == id)
            .context("selected audio output is unavailable. Check `legato audio-outputs`")?;
        #[cfg(windows)]
        tracing::warn!("Selected {}. {OUTPUT_NOTICE}", output.name);
        let mut sources = HashMap::new();
        for value in self.audio_from {
            let (name, gain) = source(&value)?;
            let peer = paired(net, name)?;
            ensure!(
                sources.insert(peer.id, gain).is_none(),
                "duplicate audio source {name}"
            );
            tracing::info!(peer = %peer.id.fmt_short(), gain, "accepting audio from {} on {}", peer.name, output.name);
        }
        if self.audio_local.is_some() {
            tracing::info!(
                "Also mirroring this computer's apps. They remain audible on their original outputs."
            );
        }
        Ok(Some(Route::Output {
            id,
            sources,
            local_gain: self.audio_local.map(|v| f32::from(v) / 100.),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;
    use clap::Parser;

    #[test]
    fn mutually_exclusive_roles_and_explicit_output() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["legato", "run"].into_iter().chain(args.iter().copied()))
        };
        assert!(parse(&[]).is_ok());
        assert!(parse(&["--mirror-to", "Mac"]).is_ok());
        let output = [
            "--audio-output",
            "usb",
            "--audio-from",
            "PC=40",
            "--audio-from",
            "PC2",
        ];
        assert!(parse(&output).is_ok());
        assert!(parse(&["--audio-output", "usb"]).is_err());
        assert!(parse(&["--audio-from", "PC"]).is_err());
        assert!(parse(&["--audio-local", "20"]).is_err());
        assert!(parse(&[&output[..], &["--mirror-to", "Mac"]].concat()).is_err());
        assert!(parse(&[&output[..], &["--audio-local", "101"]].concat()).is_err());
    }

    #[test]
    fn only_bounded_volume_and_nonempty_peers() {
        assert_eq!(source("Gaming PC=35").unwrap(), ("Gaming PC", 0.35));
        assert_eq!(source("PC").unwrap(), ("PC", 1.0));
        assert_eq!(source("PC=0").unwrap(), ("PC", 0.0));
        for invalid in [" ", "=10", "PC=101", "PC=NaN", "PC=-1", "PC="] {
            assert!(source(invalid).is_err());
        }
    }
}
