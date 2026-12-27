//! Storage backend selection (P2-095, FR-D-04).
//!
//! The worker runs against real S3/MinIO in production and
//! against the in-memory fake in tests. [`StorageProvider`]
//! uses native `async fn`, so it is not object-safe — the
//! trait cannot sit behind `dyn`. The enum below is the
//! concrete type the worker holds instead: one variant per
//! backend, with a delegating [`StorageProvider`] impl, so
//! [`WorkerServices`](crate::workers::WorkerServices) stays
//! non-generic and the handler code is backend-agnostic.

use detag_storage::memory::MemoryStorage;
use detag_storage::provider::{
    CompletedPart, CompletedUpload, ObjectHead, ObjectSummary, PresignedUrl, StorageError,
    StorageProvider,
};
use detag_storage::s3::S3Storage;
use std::sync::Arc;
use std::time::Duration;

/// One storage backend, selected at boot (S3) or by a test
/// (memory). The handler calls the trait methods on this
/// enum; the variants delegate.
#[derive(Clone, Debug)]
pub enum StorageBackend {
    /// Real S3/MinIO (production, `PF_S3_*` settings).
    S3(S3Storage),
    /// In-memory fake (tests only — never seeded in production).
    /// `Arc` because the fake holds mutexes and is not `Clone`.
    Memory(Arc<MemoryStorage>),
}

impl StorageProvider for StorageBackend {
    async fn presign_put_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: i32,
        expires_in: Duration,
    ) -> Result<PresignedUrl, StorageError> {
        match self {
            StorageBackend::S3(inner) => {
                inner
                    .presign_put_part(key, upload_id, part_number, expires_in)
                    .await
            }
            StorageBackend::Memory(inner) => {
                inner
                    .presign_put_part(key, upload_id, part_number, expires_in)
                    .await
            }
        }
    }

    async fn presign_get(
        &self,
        key: &str,
        expires_in: Duration,
    ) -> Result<PresignedUrl, StorageError> {
        match self {
            StorageBackend::S3(inner) => inner.presign_get(key, expires_in).await,
            StorageBackend::Memory(inner) => inner.presign_get(key, expires_in).await,
        }
    }

    async fn init_multipart(&self, key: &str) -> Result<String, StorageError> {
        match self {
            StorageBackend::S3(inner) => inner.init_multipart(key).await,
            StorageBackend::Memory(inner) => inner.init_multipart(key).await,
        }
    }

    async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: Vec<CompletedPart>,
    ) -> Result<CompletedUpload, StorageError> {
        match self {
            StorageBackend::S3(inner) => inner.complete_multipart(key, upload_id, parts).await,
            StorageBackend::Memory(inner) => inner.complete_multipart(key, upload_id, parts).await,
        }
    }

    async fn abort_multipart(&self, key: &str, upload_id: &str) -> Result<(), StorageError> {
        match self {
            StorageBackend::S3(inner) => inner.abort_multipart(key, upload_id).await,
            StorageBackend::Memory(inner) => inner.abort_multipart(key, upload_id).await,
        }
    }

    async fn head(&self, key: &str) -> Result<ObjectHead, StorageError> {
        match self {
            StorageBackend::S3(inner) => inner.head(key).await,
            StorageBackend::Memory(inner) => inner.head(key).await,
        }
    }

    async fn delete(&self, key: &str) -> Result<(), StorageError> {
        match self {
            StorageBackend::S3(inner) => inner.delete(key).await,
            StorageBackend::Memory(inner) => inner.delete(key).await,
        }
    }

    async fn list_by_prefix(&self, prefix: &str) -> Result<Vec<ObjectSummary>, StorageError> {
        match self {
            StorageBackend::S3(inner) => inner.list_by_prefix(prefix).await,
            StorageBackend::Memory(inner) => inner.list_by_prefix(prefix).await,
        }
    }

    async fn get_bytes(&self, key: &str) -> Result<Vec<u8>, StorageError> {
        match self {
            StorageBackend::S3(inner) => inner.get_bytes(key).await,
            StorageBackend::Memory(inner) => inner.get_bytes(key).await,
        }
    }

    async fn put_bytes(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> Result<(), StorageError> {
        match self {
            StorageBackend::S3(inner) => inner.put_bytes(key, bytes, content_type).await,
            StorageBackend::Memory(inner) => inner.put_bytes(key, bytes, content_type).await,
        }
    }
}
