//! The original, unversioned legato.toml allowed prefixes and stored both an
//! anchor and an optional overriding offset. Only this reader sees those forms.

use std::collections::HashSet;

use anyhow::{Context, Result, bail, ensure};
use legato_core::{Align, Side};
use legato_net::EndpointId;
use serde::Deserialize;

use super::{Config, Position};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Neighbor {
    peer: String,
    side: Side,
    display: usize,
    #[serde(default)]
    align: Align,
    #[serde(default)]
    nudge: f64,
    offset: Option<[f64; 2]>,
}

fn resolve(saved: &str, ids: impl Iterator<Item = EndpointId>) -> Result<EndpointId> {
    // A full ID need not be paired here, e.g. a controller relayed by a third machine.
    if let Ok(id) = saved.parse() {
        return Ok(id);
    }
    ensure!(!saved.is_empty(), "empty device ID; specify the full ID");
    let mut matches = ids.filter(|id| id.to_string().starts_with(saved));
    let Some(first) = matches.next() else {
        bail!("no device matches {saved:?}; specify the full ID");
    };
    if let Some(second) = matches.next() {
        bail!(
            "ambiguous device ID {saved:?} matches both {first} and {second}; specify the full ID"
        );
    }
    Ok(first)
}

pub(super) fn migrate(
    mut document: toml::Table,
    local: EndpointId,
    paired: &HashSet<EndpointId>,
) -> Result<Config> {
    let neighbors: Vec<Neighbor> = document
        .remove("neighbor")
        .map(toml::Value::try_into)
        .transpose()?
        .unwrap_or_default();
    if let Some(toml::Value::String(saved)) = document
        .get_mut("control")
        .and_then(|control| control.get_mut("controller"))
    {
        let ids = paired.iter().copied().chain([local]);
        *saved = resolve(saved, ids)
            .context("control.controller")?
            .to_string();
    }
    let mut config: Config = document.try_into()?;
    for neighbor in neighbors {
        let peer = resolve(&neighbor.peer, paired.iter().copied()).context("neighbor.peer")?;
        let position = match neighbor.offset {
            Some(top_left) => Position::Absolute { top_left },
            None => Position::Anchored {
                side: neighbor.side,
                display: neighbor.display,
                align: neighbor.align,
                nudge: neighbor.nudge,
            },
        };
        ensure!(
            config.neighbors.insert(peer, position).is_none(),
            "multiple positions for {peer}; keep only one [[neighbor]] entry"
        );
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::config::{Remap, load_from, path};
    use crate::test_id as id;

    #[test]
    fn migrates_once_before_later_pairings_can_change_a_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(dir.path());
        let [peer, later, local, offline] = [1, 2, 3, 4].map(id);
        let old = format!(
            r#"
            [[neighbor]]
            peer = "8"
            side = "below"
            display = 2

            [[neighbor]]
            peer = "{offline}"
            side = "left"
            display = 99
            align = "start"
            nudge = -12.5
            offset = [416.0, 1440.0]

            [control]
            controller = "8"
            updated_at = 42

            [switching]
            push_distance = 20
            [keys]
            remap = "none"
            [[keys.mapping]]
            target = "mac"
            from = "ControlRight"
            to = "Fn"
            [clipboard]
            enabled = false
            [extend]
            width = 2560
            height = 1440
            [scrolling]
            invert_wheel = true
        "#
        );
        fs::write(&file, &old).unwrap();
        let config = load_from(dir.path(), local, &[peer].into()).unwrap();
        assert_eq!(
            config.neighbors[&peer],
            Position::Anchored {
                side: Side::Below,
                display: 2,
                align: Align::Center,
                nudge: 0.0,
            }
        );
        assert_eq!(
            config.neighbors[&offline],
            Position::Absolute {
                top_left: [416.0, 1440.0]
            }
        );
        assert_eq!(config.control.controller, Some(peer));
        assert_eq!(config.control.updated_at, 42);
        assert_eq!(config.switching.push_distance, 20.0);
        assert_eq!(config.keys.remap, Remap::None);
        assert_eq!(config.keys.mappings.len(), 1);
        assert!(!config.clipboard.enabled && config.scrolling.invert_wheel);
        assert_eq!((config.extend.width, config.extend.height), (2560, 1440));

        let backup = dir.path().join("legato.toml.v1.bak");
        assert_eq!(fs::read_to_string(&backup).unwrap(), old);
        let saved = fs::read_to_string(&file).unwrap();
        assert!(saved.contains("version = 2") && !saved.contains("display = 99"));
        let reloaded = load_from(dir.path(), local, &[peer, later].into()).unwrap();
        assert_eq!(config, reloaded);
        assert!(!reloaded.control.allows(later));
        assert!(!reloaded.neighbors.contains_key(&later));
        assert_eq!(fs::read_to_string(&file).unwrap(), saved);

        // A rollback followed by a second upgrade must not overwrite the original.
        fs::write(&file, "[clipboard]\nenabled = true").unwrap();
        load_from(dir.path(), local, &HashSet::new()).unwrap();
        assert_eq!(fs::read_to_string(backup).unwrap(), old);
    }

    #[test]
    fn local_prefix_and_unpaired_full_controller_keep_their_clock() {
        let dir = tempfile::tempdir().unwrap();
        let local = id(1);
        for (saved, expected) in [("8".into(), local), (id(2).to_string(), id(2))] {
            fs::write(
                path(dir.path()),
                format!("[control]\ncontroller = '{saved}'\nupdated_at = 19"),
            )
            .unwrap();
            let config = load_from(dir.path(), local, &HashSet::new()).unwrap();
            assert_eq!(config.control.controller, Some(expected));
            assert_eq!(config.control.updated_at, 19);
        }
    }

    #[test]
    fn invalid_or_ambiguous_settings_are_reported_without_rewriting() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(dir.path());
        let [first, second, local] = [1, 2, 3].map(id);
        let neighbor = "[[neighbor]]\npeer = '8'\nside = 'below'\ndisplay = 2";
        for (text, error) in [
            ("[control]\ncontroller = ''".into(), "empty device ID"),
            ("[control]\ncontroller = '8'".into(), "ambiguous device ID"),
            (
                "[control]\ncontroller = 'unknown'".into(),
                "no device matches",
            ),
            (neighbor.into(), "ambiguous device ID"),
            (format!("{neighbor}\nextra = true"), "unknown field"),
            ("version = 3".into(), "unsupported settings version"),
            (
                "version = 2\n[control]\ncontroller = '8'".into(),
                "invalid length",
            ),
            (
                format!(
                    "version = 2\n[neighbor.{first}]\nkind = 'absolute'\ntop_left = [0.0, 0.0]\ndisplay = 1"
                ),
                "unknown field",
            ),
        ] {
            fs::write(&file, &text).unwrap();
            let err = load_from(dir.path(), local, &[first, second].into()).unwrap_err();
            assert!(format!("{err:#}").contains(error), "{text}: {err:#}");
            assert_eq!(fs::read_to_string(&file).unwrap(), text);
        }

        assert!(!dir.path().join("legato.toml.v1.bak").exists());

        // A local/remote collision matters for control but not for peer positions.
        fs::write(&file, "[control]\ncontroller = '8'").unwrap();
        let err = load_from(dir.path(), first, &[second].into()).unwrap_err();
        assert!(format!("{err:#}").contains("ambiguous device ID"));
        fs::write(&file, format!("{neighbor}\n{neighbor}")).unwrap();
        let err = load_from(dir.path(), first, &[second].into()).unwrap_err();
        assert!(format!("{err:#}").contains("multiple positions"));
    }
}
