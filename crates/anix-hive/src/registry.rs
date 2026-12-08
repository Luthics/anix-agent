//! Peer capability card loading from static TOML files and hot-discovered peer directories.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use hive_router::PeerCard;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
struct PeersFile {
    #[serde(default)]
    peer: Vec<PeerCard>,
}

/// Load peer cards from an optional TOML file and/or an optional directory of `*.toml` peer files.
/// Later entries with the same `id` override earlier ones.
pub fn load_peers(
    peers_file: Option<&Path>,
    peers_dir: Option<&Path>,
) -> Result<Vec<PeerCard>, String> {
    let mut by_id: BTreeMap<String, PeerCard> = BTreeMap::new();

    if let Some(file) = peers_file {
        let raw = fs::read_to_string(file)
            .map_err(|e| format!("failed reading peers file `{}`: {e}", file.display()))?;
        let parsed: PeersFile = toml::from_str(&raw)
            .map_err(|e| format!("failed parsing peers file `{}`: {e}", file.display()))?;
        for card in parsed.peer {
            by_id.insert(card.id.clone(), card);
        }
    }

    if let Some(dir) = peers_dir
        && dir.is_dir()
    {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| format!("failed reading peers dir `{}`: {e}", dir.display()))?
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().and_then(|s| s.to_str()) == Some("toml"))
            .collect();
        entries.sort();

        for path in entries {
            let raw = fs::read_to_string(&path)
                .map_err(|e| format!("failed reading peer card `{}`: {e}", path.display()))?;
            // Accept either a single PeerCard table or a `[[peer]]` list file.
            if let Ok(card) = toml::from_str::<PeerCard>(&raw) {
                by_id.insert(card.id.clone(), card);
            } else {
                let list: PeersFile = toml::from_str(&raw)
                    .map_err(|e| format!("failed parsing peer card `{}`: {e}", path.display()))?;
                for card in list.peer {
                    by_id.insert(card.id.clone(), card);
                }
            }
        }
    }

    Ok(by_id.into_values().collect())
}
