//! A producer's hold on the CAS blobs it stored, against the collector's sweep.
//!
//! A producer stores the blobs a result names and then publishes the result
//! (agent.rs `store_blob`, `store_action_result`). In between, nothing in the
//! store names those blobs, so a sweep would take them as the least recently
//! used, the publish would be refused for a missing blob, and the compilation
//! would run a second time. A producer therefore holds a [`BlobLease`], a
//! shared lock on each blob, from its store until it publishes or goes away.
//! The sweep claims a victim with [`BlobEviction::try_claim`], an exclusive
//! lock it does not wait for, and leaves a blob it cannot lock (law
//! in-flight producer safety
//! `lease`).
//!
//! The lock is the one [`ActionSlot`](crate::ActionSlot) takes: the kernel's
//! (flock on Unix, LockFileEx on Windows), checked against the inode the path
//! still names, and released when its descriptor closes, so a producer that
//! dies releases its blobs with it.

use crate::action_slot::lock_current;
use crate::{CacheDigest, LocalCas};
use eyre::Result;
use same_file::Handle;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// A shared lock on one CAS blob: while it lives, a sweep leaves the blob in
/// the store.
#[derive(Debug)]
pub struct BlobLease {
    _file: File,
}

impl LocalCas {
    /// Lease the blob stored under `digest`, waiting out a sweep that is
    /// unlinking it at that moment. `None` when the store does not hold it,
    /// that sweep's unlink included: the caller stores it again.
    pub fn lease(&self, digest: &CacheDigest) -> Result<Option<BlobLease>> {
        let path = self.path_for(digest)?;
        let file = lock_current(
            &path,
            OpenOptions::new().read(true),
            File::lock_shared,
            &mut || {},
        )?;
        Ok(file.map(|file| BlobLease { _file: file }))
    }
}

/// What the sweep found when it went to claim a blob.
#[derive(Debug)]
pub enum BlobClaim {
    /// Nothing is at the path.
    Missing,
    /// A producer leases it.
    Leased,
    /// The sweep holds it, and no producer can lease it until the claim is
    /// removed or dropped.
    Claimed(BlobEviction),
}

/// The sweep's exclusive lock on a blob it is about to unlink.
#[derive(Debug)]
pub struct BlobEviction {
    path: PathBuf,
    file: File,
}

impl BlobEviction {
    /// Claim the blob at `path` without waiting.
    pub fn try_claim(path: &Path) -> io::Result<BlobClaim> {
        let lock = |file: &File| file.try_lock().map_err(io::Error::from);
        // Linux NFS implements flock with fcntl locks, which require a
        // writable descriptor for an exclusive lock, as for an action slot.
        // A blob its owner cannot write is still locked through a read-only
        // descriptor, which a local filesystem's flock accepts.
        let locked = match lock_current(
            path,
            OpenOptions::new().read(true).write(true),
            lock,
            &mut || {},
        ) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                lock_current(path, OpenOptions::new().read(true), lock, &mut || {})
            }
            locked => locked,
        };
        match locked {
            Ok(None) => Ok(BlobClaim::Missing),
            Ok(Some(file)) => Ok(BlobClaim::Claimed(Self {
                path: path.into(),
                file,
            })),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(BlobClaim::Leased),
            Err(error) => Err(error),
        }
    }

    /// Unlink the claimed blob, unless the path names another blob now: a
    /// writer renamed a fresh copy over it, which a producer may lease.
    /// Answers whether it unlinked. The lock closes with the claim after the
    /// unlink, so a producer waiting to lease the blob then finds it gone.
    pub fn remove(self) -> io::Result<bool> {
        if Handle::from_path(&self.path)? != Handle::from_file(self.file.try_clone()?)? {
            return Ok(false);
        }
        std::fs::remove_file(&self.path).map(|()| true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(cas: &LocalCas, contents: &[u8]) -> (CacheDigest, PathBuf) {
        let digest = CacheDigest::blake3(contents);
        let path = cas.store_bytes(&digest, contents).unwrap();
        (digest, path)
    }

    #[test]
    fn a_leased_blob_cannot_be_claimed_until_the_lease_goes() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let (digest, path) = stored(&cas, b"leased");
        let lease = cas.lease(&digest).unwrap().unwrap();
        assert!(matches!(
            BlobEviction::try_claim(&path).unwrap(),
            BlobClaim::Leased
        ));
        drop(lease);
        let BlobClaim::Claimed(eviction) = BlobEviction::try_claim(&path).unwrap() else {
            panic!("an unleased blob is claimed");
        };
        assert!(eviction.remove().unwrap());
        assert!(!path.exists());
        assert!(cas.lease(&digest).unwrap().is_none());
    }

    #[test]
    fn a_claim_does_not_unlink_a_copy_renamed_over_its_blob() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let (_, path) = stored(&cas, b"replaced");
        let BlobClaim::Claimed(eviction) = BlobEviction::try_claim(&path).unwrap() else {
            panic!("an unleased blob is claimed");
        };
        let copy = path.with_extension("copy");
        std::fs::write(&copy, b"replaced").unwrap();
        std::fs::rename(&copy, &path).unwrap();
        assert!(!eviction.remove().unwrap());
        assert!(path.exists());
    }

    #[test]
    fn two_producers_lease_one_blob() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let (digest, path) = stored(&cas, b"shared");
        let first = cas.lease(&digest).unwrap().unwrap();
        let second = cas.lease(&digest).unwrap().unwrap();
        drop(first);
        assert!(matches!(
            BlobEviction::try_claim(&path).unwrap(),
            BlobClaim::Leased
        ));
        drop(second);
        assert!(matches!(
            BlobEviction::try_claim(&path).unwrap(),
            BlobClaim::Claimed(_)
        ));
    }

    #[test]
    fn a_blob_that_is_gone_is_neither_leased_nor_claimed() {
        let directory = tempfile::tempdir().unwrap();
        let cas = LocalCas::new(directory.path());
        let digest = CacheDigest::blake3(b"never stored");
        assert!(cas.lease(&digest).unwrap().is_none());
        assert!(matches!(
            BlobEviction::try_claim(&cas.path_for(&digest).unwrap()).unwrap(),
            BlobClaim::Missing
        ));
    }
}
