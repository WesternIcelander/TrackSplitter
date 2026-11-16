//! Spotify Web API app credentials.
//!
//! Read from `<cache>/spotify-app-token.json`:
//!
//! ```json
//! { "clientId": "", "clientSecret": "" }
//! ```
//!
//! The file is created with empty values if it doesn't exist, so it can be
//! filled in. Spotify lookups are enabled only when both values are set.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FILE_NAME: &str = "spotify-app-token.json";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Credentials {
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
}

pub enum Status {
    /// The file didn't exist and an empty one was created.
    Created(PathBuf),
    /// The file exists but clientId or clientSecret is empty.
    Empty(PathBuf),
    #[allow(dead_code)] // Read once the Spotify lookup is added.
    Ready(Credentials),
}

impl Credentials {
    pub fn is_complete(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }
}

/// Load the credentials, creating an empty template file if there is none.
pub fn load_or_create(cache_dir: &Path) -> Result<Status, String> {
    let path = cache_dir.join(FILE_NAME);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let creds: Credentials = serde_json::from_slice(&bytes)
                .map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
            Ok(if creds.is_complete() { Status::Ready(creds) } else { Status::Empty(path) })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            create_template(&path)?;
            Ok(Status::Created(path))
        }
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn create_template(path: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("cannot create {}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(err)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    // create_new: never overwrite a file that appeared in the meantime.
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        // It will hold a secret: readable by the owner only.
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(err(e)),
    };
    let mut json = serde_json::to_vec_pretty(&Credentials::default()).map_err(|e| e.to_string())?;
    json.push(b'\n');
    file.write_all(&json).map_err(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_template_then_reads_it() {
        let dir = std::env::temp_dir().join(format!("tracksplitter-spotify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(matches!(load_or_create(&dir).unwrap(), Status::Created(_)));
        let text = std::fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({ "clientId": "", "clientSecret": "" })
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(FILE_NAME)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        assert!(matches!(load_or_create(&dir).unwrap(), Status::Empty(_)));
        std::fs::write(dir.join(FILE_NAME), r#"{"clientId":"a","clientSecret":"b"}"#).unwrap();
        assert!(matches!(load_or_create(&dir).unwrap(), Status::Ready(c) if c.client_id == "a"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
