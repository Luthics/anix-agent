//! One local writer per store. Never persist shell commands or outstanding nonces.
use super::*;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pairings {
    cluster_fp: String,
    host_node_id: String,
    owners: Vec<(NodeCert, HitlPairingRegistration)>,
    revoked: Vec<OwnerKeyId>,
}

impl From<io::Error> for HitlError {
    fn from(error: io::Error) -> Self {
        Self::Store(error.to_string())
    }
}

impl HitlApprovalBridge {
    /// Open an exclusively host-managed file in a trusted local directory.
    /// A missing file starts empty. An unreadable or mismatched file fails closed.
    pub fn open(
        verifier: Arc<CertVerifier>,
        host_node_id: String,
        ttl_secs: u64,
        path: PathBuf,
    ) -> Result<Self, HitlError> {
        let mut bridge = Self::new(verifier, host_node_id, ttl_secs)?;
        match fs::read(&path) {
            Ok(bytes) => {
                let saved: Pairings =
                    serde_json::from_slice(&bytes).map_err(|e| HitlError::Store(e.to_string()))?;
                if saved.cluster_fp != bridge.verifier.cluster_fp()
                    || saved.host_node_id != bridge.host_node_id
                {
                    return Err(HitlError::InvalidConfiguration);
                }
                for id in saved.revoked {
                    bridge.revoke_owner(id)?;
                }
                for (cert, owner) in saved.owners {
                    bridge.insert_owner(&cert, &owner)?;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        bridge.store = Some(path);
        bridge.refresh_revocations(&mut *bridge.lock()?)?;
        Ok(bridge)
    }

    pub(super) fn save(&self, state: &State) -> Result<(), HitlError> {
        let Some(path) = &self.store else {
            return Ok(());
        };
        let mut saved = Pairings {
            cluster_fp: self.verifier.cluster_fp(),
            host_node_id: self.host_node_id.clone(),
            owners: Vec::new(),
            revoked: Vec::new(),
        };
        for (id, key) in &state.keys {
            match key {
                Some(owner) => saved.owners.push((
                    owner.cert.clone(),
                    HitlPairingRegistration {
                        public_key_sec1: owner.key.to_encoded_point(false).as_bytes().to_vec(),
                    },
                )),
                None => saved.revoked.push(*id),
            }
        }
        let bytes = serde_json::to_vec(&saved).map_err(|_| HitlError::Encoding)?;
        replace(path, &bytes)?;
        Ok(())
    }
}

fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        #[cfg(unix)]
        {
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
