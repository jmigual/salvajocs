//! Listing the packs of a WebDAV repository several folders at a time.

use std::collections::BTreeMap;
use std::fmt;
use std::panic::resume_unwind;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use rustic_backend::OpenDALBackend;
use rustic_core::{
    BytesList, Excludes, FileType, Id, ReadBackend, ReadSource, RusticResult, WriteBackend,
};

use super::monitor::Watch;

/// How many folders are listed at the same time, unless the repository's `connections` is lower.
const AT_ONCE: usize = 8;

/// The folders of `data/`, `00` to `ff`: the first two digits of a pack's name.
const FOLDERS: u64 = 256;

/// The WebDAV backend `inner`, listing its packs [`AT_ONCE`] folders at a time. rustic asks for
/// one folder after another, since servers such as Nextcloud refuse to list all in one request.
pub(super) struct ByFolder {
    inner: Arc<dyn WriteBackend>,
    options: BTreeMap<String, String>,
    watch: Watch,
}

impl ByFolder {
    /// The backend `inner`, which rustic made from `options`, telling `watch` of each folder.
    pub(super) fn new(
        inner: Arc<dyn WriteBackend>,
        options: BTreeMap<String, String>,
        watch: Watch,
    ) -> Self {
        Self {
            inner,
            options,
            watch,
        }
    }

    fn packs(&self) -> RusticResult<Vec<(Id, u32)>> {
        let connections = self.options.get("connections");
        let at_once = connections
            .and_then(|connections| connections.parse().ok())
            .unwrap_or(AT_ONCE)
            .clamp(1, AT_ONCE);
        self.watch.step_length(FOLDERS);
        let next = AtomicUsize::new(0);
        let worker = || -> RusticResult<Vec<(Id, u32)>> {
            let mut packs = Vec::new();
            while let Ok(folder) = u8::try_from(next.fetch_add(1, Ordering::Relaxed)) {
                packs.extend(self.folder(folder)?);
                self.watch.step_inc(1);
            }
            Ok(packs)
        };
        thread::scope(|scope| {
            let workers: Vec<_> = (0..at_once).map(|_| scope.spawn(worker)).collect();
            let mut packs = Vec::new();
            for worker in workers {
                packs.extend(worker.join().unwrap_or_else(|panic| resume_unwind(panic))?);
            }
            Ok(packs)
        })
    }

    /// The packs of one folder. rustic lists only whole repositories, so the folder is opened as
    /// the root of a backend of its own.
    fn folder(&self, folder: u8) -> RusticResult<Vec<(Id, u32)>> {
        let mut options = self.options.clone();
        let root = options.entry("root".to_owned()).or_default();
        *root = format!("{}/data/{folder:02x}", root.trim_end_matches('/'));
        let files = OpenDALBackend::new("webdav", options)?.as_source(&Excludes::default())?;
        let mut packs = Vec::new();
        for file in files.entries() {
            let node = file?.node;
            let id = node.name().to_str().and_then(|name| name.parse().ok());
            if let (Some(id), Ok(size)) = (id, node.meta.size.try_into()) {
                packs.push((id, size));
            }
        }
        Ok(packs)
    }
}

/// Without the options, which hold the password.
impl fmt::Debug for ByFolder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

impl ReadBackend for ByFolder {
    fn location(&self) -> String {
        self.inner.location()
    }

    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        match tpe {
            FileType::Pack => self.packs(),
            _ => self.inner.list_with_size(tpe),
        }
    }

    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        self.inner.list(tpe)
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<bytes::Bytes> {
        self.inner.read_full(tpe, id)
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<bytes::Bytes> {
        self.inner.read_partial(tpe, id, cacheable, offset, length)
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.inner.warmup_path(tpe, id)
    }

    fn needs_warm_up(&self) -> bool {
        self.inner.needs_warm_up()
    }

    fn warm_up(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        self.inner.warm_up(tpe, id)
    }
}

impl WriteBackend for ByFolder {
    fn create(&self) -> RusticResult<()> {
        self.inner.create()
    }

    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()> {
        self.inner.write_bytes(tpe, id, cacheable, content)
    }

    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()> {
        self.inner.remove(tpe, id, cacheable)
    }
}

#[cfg(test)]
mod tests;
