// Copyright (c) Microsoft Corporation. All rights reserved.
//
// Zed port: only the ordinary (legacy) index writer is kept; the managed and
// compatibility writers belong to the shared daemon, which is not ported.

use crate::Result;
use crate::managed::WorkPermit;
use crate::ondisk::IndexLayout;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Destination directory of an ordinary index build.
#[derive(Clone)]
pub(crate) struct Output(PathBuf);

impl Output {
    pub(crate) fn legacy(path: &Path) -> Self {
        Self(path.to_path_buf())
    }
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
    pub(crate) fn layout(&self) -> IndexLayout {
        IndexLayout::Legacy
    }
    pub(crate) fn control(&self) -> Option<&Arc<WorkPermit>> {
        None
    }
    pub(crate) fn check(&self) -> Result<()> {
        Ok(())
    }
    pub(crate) fn create(&self, name: &str) -> Result<OutputFile> {
        std::fs::create_dir_all(&self.0)?;
        Ok(OutputFile(File::create(self.0.join(name))?))
    }

    pub(crate) fn open_file(&self, name: &str) -> Result<File> {
        Ok(File::open(self.0.join(name))?)
    }
    pub(crate) fn write_json(&self, name: &str, value: &impl serde::Serialize) -> Result<()> {
        self.write_json_hashed(name, value).map(|_| ())
    }

    pub(crate) fn write_json_hashed(
        &self,
        name: &str,
        value: &impl serde::Serialize,
    ) -> Result<[u8; 32]> {
        let mut file = BufWriter::new(self.create(name)?);
        let mut hasher = blake3::Hasher::new();
        {
            let mut writer = HashingWriter {
                writer: &mut file,
                hasher: &mut hasher,
            };
            serde_json::to_writer(&mut writer, value)?;
        }
        file.flush()?;
        file.get_ref().sync()?;
        Ok(*hasher.finalize().as_bytes())
    }
    /// Ordinary builds spill next to the destination rather than into a
    /// separate managed object.
    pub(crate) fn spill(&self) -> Result<Option<Self>> {
        Ok(None)
    }
}

pub(crate) struct OutputFile(File);

impl OutputFile {
    pub(crate) fn sync(&self) -> Result<()> {
        Ok(self.0.sync_all()?)
    }
}

impl Write for OutputFile {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

struct HashingWriter<'a, W> {
    writer: &'a mut W,
    hasher: &'a mut blake3::Hasher,
}

impl<W: Write> Write for HashingWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = self.writer.write(&bytes[..bytes.len().min(64 * 1024)])?;
        self.hasher.update(&bytes[..written]);
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

pub(crate) fn checksum(
    value: &impl serde::Serialize,
    _permit: Option<&Arc<WorkPermit>>,
) -> Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    serde_json::to_writer(
        HashingWriter {
            writer: &mut std::io::sink(),
            hasher: &mut hasher,
        },
        value,
    )?;
    Ok(*hasher.finalize().as_bytes())
}
