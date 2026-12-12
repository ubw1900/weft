//! Zed port of tgrep's `managed` module.
//!
//! Upstream `managed` implements the shared repository daemon (SQLite catalog,
//! owner leases, guarded storage). Zed only uses ordinary indexes, so this
//! module keeps just the items the ordinary index code refers to. The
//! capability types are uninhabited: every `Option<&Arc<WorkPermit>>` is
//! `None`, which makes the upstream controlled code paths unreachable without
//! rewriting them.

use serde::{Deserialize, Serialize};
use std::fmt;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorCategory {
    InvalidInput,
    Busy,
    StaleIdentity,
    StaleVersion,
    CacheEvicted,
    CacheMissing,
    GitObjectsUnavailable,
    Incompatible,
    CorruptMetadata,
    ResourcePressure,
    Permission,
    Io,
    Cancelled,
    Deadline,
    ReceiptExpired,
    RecoveryRequired,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CommitState {
    NotCommitted,
    Committed,
    Unknown,
}

/// `detail` is local diagnostic information, not an aggregate telemetry field.
#[derive(Debug, Serialize, Deserialize)]
pub struct Error {
    pub category: ErrorCategory,
    pub reason_code: String,
    pub retryable: bool,
    pub committed_state: CommitState,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_version: Option<u64>,
    #[serde(skip)]
    source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl Error {
    pub fn new(category: ErrorCategory, reason: &str, detail: impl Into<String>) -> Self {
        Self {
            category,
            reason_code: reason.into(),
            retryable: matches!(
                category,
                ErrorCategory::Busy
                    | ErrorCategory::ResourcePressure
                    | ErrorCategory::Io
                    | ErrorCategory::RecoveryRequired
            ),
            committed_state: CommitState::NotCommitted,
            detail: detail.into(),
            operation_id: None,
            current_version: None,
            source: None,
        }
    }

    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::new(ErrorCategory::InvalidInput, "invalid-input", detail)
    }

    pub fn corrupt(detail: impl Into<String>) -> Self {
        Self::new(ErrorCategory::CorruptMetadata, "invalid-catalog", detail)
    }

    pub fn busy(reason: &str) -> Self {
        Self::new(ErrorCategory::Busy, reason, reason)
    }

    pub fn pressure(reason: &str) -> Self {
        Self::new(ErrorCategory::ResourcePressure, reason, reason)
    }

    pub fn incompatible(detail: impl Into<String>) -> Self {
        Self::new(ErrorCategory::Incompatible, "incompatible-storage", detail)
    }

    pub fn committed(mut self, state: CommitState) -> Self {
        self.committed_state = state;
        self
    }

    pub fn operation(mut self, id: impl Into<String>) -> Self {
        self.operation_id = Some(id.into());
        self
    }

    pub fn io(error: std::io::Error) -> Self {
        let category = match error.kind() {
            std::io::ErrorKind::PermissionDenied => ErrorCategory::Permission,
            std::io::ErrorKind::WouldBlock => ErrorCategory::Busy,
            std::io::ErrorKind::StorageFull | std::io::ErrorKind::OutOfMemory => {
                ErrorCategory::ResourcePressure
            }
            _ => ErrorCategory::Io,
        };
        let reason = match error.kind() {
            std::io::ErrorKind::StorageFull => "storage-full",
            std::io::ErrorKind::OutOfMemory => "allocation-failed",
            _ => "filesystem-io",
        };
        let mut result = Self::new(category, reason, error.to_string());
        result.source = Some(Box::new(error));
        result
    }

    pub fn source_io_kind(&self) -> Option<std::io::ErrorKind> {
        self.source
            .as_deref()
            .and_then(|error| error.downcast_ref::<std::io::Error>())
            .map(std::io::Error::kind)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.reason_code, self.detail)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::io(error)
    }
}

impl From<ignore::Error> for Error {
    fn from(error: ignore::Error) -> Self {
        let detail = error.to_string();
        match error.into_io_error() {
            Some(error) => Self::io(error),
            None => Self::invalid(detail),
        }
    }
}

impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        if error.is_io() {
            return Self::io(error.into());
        }
        let mut result = Self::corrupt(error.to_string());
        result.source = Some(Box::new(error));
        result
    }
}

impl From<crate::Error> for Error {
    fn from(error: crate::Error) -> Self {
        match error {
            crate::Error::Io(error) => Self::io(error),
            crate::Error::Managed(error) => *error,
            error => Self::corrupt(error.to_string()),
        }
    }
}

/// Ordinary indexes never live in managed storage in Zed.
pub fn reject_unguarded(_path: &std::path::Path) -> crate::Result<()> {
    Ok(())
}

/// A physical incarnation identifier.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct Id(String);

impl Id {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileIdentity {
    pub volume: u64,
    pub file: u64,
}

impl FileIdentity {
    pub(crate) fn of(file: &std::fs::File) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata()?;
            Ok(Self {
                volume: metadata.dev(),
                file: metadata.ino(),
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
            };
            let mut information: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: the file owns a live handle and the output is correctly sized.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut information) } == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(Self {
                volume: u64::from(information.dwVolumeSerialNumber),
                file: (u64::from(information.nFileIndexHigh) << 32)
                    | u64::from(information.nFileIndexLow),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = file;
            Err(Error::incompatible(
                "native storage identity is unsupported",
            ))
        }
    }
}

/// A managed work capability. Never constructed in Zed.
pub enum WorkPermit {}

impl WorkPermit {
    pub(crate) fn check(&self) -> Result<()> {
        match *self {}
    }

    pub(crate) fn memory(&self, _bytes: u64) -> Result<work::MemoryCharge> {
        match *self {}
    }

    pub(crate) fn parallelism(&self, _requested: usize) -> Result<work::Parallelism> {
        match *self {}
    }

    pub(crate) fn cancel(&self) {
        match *self {}
    }
}

pub(crate) mod work {
    pub(crate) struct Parallelism {
        pub workers: usize,
    }

    /// Memory accounting for managed work. Never constructed in Zed.
    pub enum MemoryCharge {}

    impl MemoryCharge {
        pub(crate) fn bytes(&self) -> u64 {
            match *self {}
        }

        pub(crate) fn grow(&mut self, _bytes: u64) -> super::Result<()> {
            match *self {}
        }

        pub(crate) fn resize(&mut self, _bytes: u64) -> super::Result<()> {
            match *self {}
        }
    }
}

pub(crate) mod lifetime {
    /// A guarded managed object. Never constructed in Zed.
    pub enum ObjectGuard {}
}

pub(crate) mod memory {
    use super::{Error, Result};

    /// Memory retained for a managed reader. Never constructed in Zed.
    pub enum RetainedMemory {}

    pub(crate) fn hash_table_bytes<T>(allocation_capacity: usize) -> Result<u64> {
        if allocation_capacity == 0 {
            return Ok(0);
        }
        allocation_capacity
            .checked_mul(2)
            .and_then(|capacity| capacity.checked_mul(std::mem::size_of::<T>().checked_add(1)?))
            .and_then(|bytes| bytes.checked_add(64))
            .map(|bytes| bytes as u64)
            .ok_or_else(|| Error::pressure("hash-table-memory-overflow"))
    }

    #[derive(Clone, Copy, Default)]
    pub(crate) struct HashTableAllocation {
        capacity: usize,
    }

    impl HashTableAllocation {
        pub(crate) fn observe(&mut self, capacity: usize) {
            self.capacity = self.capacity.max(capacity);
        }

        pub(crate) fn bytes<T>(&self) -> Result<u64> {
            hash_table_bytes::<T>(self.capacity)
        }

        pub(crate) fn reserve_map<K, V, S>(
            &mut self,
            _map: &mut std::collections::HashMap<K, V, S>,
            _additional: usize,
            memory: &mut super::work::MemoryCharge,
        ) -> Result<()> {
            match *memory {}
        }

        pub(crate) fn reserve_set<T, S>(
            &mut self,
            _set: &mut std::collections::HashSet<T, S>,
            _additional: usize,
            memory: &mut super::work::MemoryCharge,
        ) -> Result<()> {
            match *memory {}
        }
    }
}

pub(crate) mod inputs {
    use super::{Result, WorkPermit};
    use std::io::Read;
    use std::sync::Arc;

    /// Bounded ignore-file input control for managed walks. Never constructed in Zed.
    pub enum InputControl {}

    pub(crate) fn read_bytes(
        reader: impl Read,
        limit: u64,
        _permit: Option<&Arc<WorkPermit>>,
    ) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        reader.take(limit).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    pub(crate) fn hash_bytes(data: &[u8], permit: Option<&Arc<WorkPermit>>) -> Result<[u8; 32]> {
        if let Some(permit) = permit {
            permit.check()?;
        }
        Ok(*blake3::hash(data).as_bytes())
    }
}
