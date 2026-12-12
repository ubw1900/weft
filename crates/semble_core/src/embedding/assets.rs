//! Verified, atomic extraction of the embedded tokenizer and embedding matrix.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

use crate::{Error, Result};

// Store Blink's FP32 weights as FP16 to keep the embedding table within 32 MB.
static MODEL: &[u8] = include_bytes!("../../assets/blink-code-16M/model.safetensors.zst");
static TOKENIZER: &[u8] = include_bytes!("../../assets/blink-code-16M/tokenizer.json.zst");
const MODEL_SHA256: &str = "67d39649c61a4648d35aee37e78e9f32995a1565782f03140e75bdf5f6a71c02";
const TOKENIZER_SHA256: &str = "e045b2a8f3fefb32d2a3e3a0b50ef7c9bfa019387513d80cbb17bc4368d964d1";

/// One pinned model file: its embedded bytes, where it is extracted to, and its checksum.
#[derive(Clone)]
pub struct ModelAsset {
    pub path: PathBuf,
    compressed: &'static [u8],
    sha256: &'static str,
}

/// The model and tokenizer files, in that order.
pub fn model_assets(cache_root: &Path) -> [ModelAsset; 2] {
    let directory = cache_root.join("models/blink-code-16M");
    [
        ModelAsset {
            path: directory.join("model.safetensors"),
            compressed: MODEL,
            sha256: MODEL_SHA256,
        },
        ModelAsset {
            path: directory.join("tokenizer.json"),
            compressed: TOKENIZER,
            sha256: TOKENIZER_SHA256,
        },
    ]
}

impl ModelAsset {
    /// Extracts the file unless it already exists and matches the pinned checksum.
    pub fn ensure_installed(&self) -> Result<()> {
        if self.path.is_file() && digest(&self.path)? == self.sha256 {
            return Ok(());
        }
        let bytes =
            zstd::decode_all(self.compressed).map_err(|error| Error::io(&self.path, error))?;
        self.install(&bytes)
    }

    /// Verifies the bytes against the pinned checksum and atomically replaces the file.
    fn install(&self, bytes: &[u8]) -> Result<()> {
        let actual = hex::encode(Sha256::digest(bytes));
        if actual != self.sha256 {
            return Err(Error::ModelAsset(format!(
                "checksum mismatch for {}: expected {}, got {actual}",
                self.path.display(),
                self.sha256
            )));
        }
        let directory = self
            .path
            .parent()
            .ok_or_else(|| Error::ModelAsset("model asset path has no parent".into()))?;
        fs::create_dir_all(directory).map_err(|error| Error::io(directory, error))?;
        let temporary = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        let mut file =
            fs::File::create(&temporary).map_err(|error| Error::io(&temporary, error))?;
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|error| Error::io(&temporary, error))?;
        if self.path.exists() {
            fs::remove_file(&self.path).map_err(|error| Error::io(&self.path, error))?;
        }
        fs::rename(&temporary, &self.path).map_err(|error| Error::io(&self.path, error))
    }
}

fn digest(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).map_err(|error| Error::io(path, error))?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| Error::io(path, error))?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(hex::encode(hash.finalize()))
}
