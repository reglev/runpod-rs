//! Copy a network volume between Runpod datacenters using its S3-compatible API.
//! Files are streamed; no secrets are stored in the progress or error values.
use crate::vault::Secret;
use futures_util::StreamExt;
use object_store::{
    ClientOptions, ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, WriteMultipart,
    aws::AmazonS3Builder, path::Path as ObjectPath,
};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const ENDPOINTS: &[(&str, &str)] = &[
    ("EU-CZ-1", "https://s3api-eu-cz-1.runpod.io"),
    ("EU-RO-1", "https://s3api-eu-ro-1.runpod.io"),
    ("EUR-IS-1", "https://s3api-eur-is-1.runpod.io"),
    ("EUR-NO-1", "https://s3api-eur-no-1.runpod.io"),
    ("US-CA-2", "https://s3api-us-ca-2.runpod.io"),
    ("US-GA-2", "https://s3api-us-ga-2.runpod.io"),
    ("US-IL-1", "https://s3api-us-il-1.runpod.io"),
    ("US-KS-2", "https://s3api-us-ks-2.runpod.io"),
    ("US-MD-1", "https://s3api-us-md-1.runpod.io"),
    ("US-MO-1", "https://s3api-us-mo-1.runpod.io"),
    ("US-MO-2", "https://s3api-us-mo-2.runpod.io"),
    ("US-NC-1", "https://s3api-us-nc-1.runpod.io"),
    ("US-NC-2", "https://s3api-us-nc-2.runpod.io"),
    ("US-NE-1", "https://s3api-us-ne-1.runpod.io"),
    ("US-WA-1", "https://s3api-us-wa-1.runpod.io"),
];

pub fn endpoint(datacenter: &str) -> Option<&'static str> {
    ENDPOINTS
        .iter()
        .find(|(dc, _)| *dc == datacenter)
        .map(|(_, url)| *url)
}

pub fn s3_supported(datacenter: &str) -> bool {
    endpoint(datacenter).is_some()
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TransferError {
    Config,
    Auth,
    Network,
    Conflict,
    Cancelled,
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Config => "S3 transfer is not configured",
            Self::Auth => "S3 credentials were rejected",
            Self::Network => "S3 transfer failed; destination retained",
            Self::Conflict => "Destination contains different data",
            Self::Cancelled => "Transfer cancelled; destination retained",
        })
    }
}

#[derive(Clone, Default)]
pub struct Progress {
    pub files_done: usize,
    pub files_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub current: String,
    pub verifying: bool,
}

pub type SharedProgress = Arc<Mutex<Progress>>;

fn store(
    datacenter: &str,
    volume: &str,
    account: &str,
    secret: &Secret,
) -> Result<AmazonS3, TransferError> {
    let endpoint = endpoint(datacenter).ok_or(TransferError::Config)?;
    if !valid_id(volume) || account.is_empty() || secret.expose().is_empty() {
        return Err(TransferError::Config);
    }
    let options = ClientOptions::new().with_timeout(Duration::from_secs(300));
    AmazonS3Builder::new()
        .with_endpoint(endpoint)
        .with_bucket_name(volume)
        .with_region(datacenter)
        .with_access_key_id(account)
        .with_secret_access_key(secret.expose())
        .with_allow_http(false)
        .with_virtual_hosted_style_request(false)
        .with_client_options(options)
        .build()
        .map_err(|_| TransferError::Config)
}

type AmazonS3 = object_store::aws::AmazonS3;

/// Check the source listing before allocating billable destination storage.
/// An empty bucket is valid. A successful read does not imply write access.
pub async fn check_volume_access(
    datacenter: &str,
    volume: &str,
    account: &str,
    secret: &Secret,
) -> Result<(), TransferError> {
    let source = store(datacenter, volume, account, secret)?;
    let mut listing = source.list(None);
    if let Some(item) = listing.next().await {
        item.map_err(map_error)?;
    }
    Ok(())
}

fn map_error(error: object_store::Error) -> TransferError {
    use object_store::Error as E;
    match error {
        E::Unauthenticated { .. } | E::PermissionDenied { .. } | E::NotImplemented { .. } => {
            TransferError::Auth
        }
        E::AlreadyExists { .. } | E::Precondition { .. } => TransferError::Conflict,
        _ => TransferError::Network,
    }
}

/// Copy all objects from one volume to another, verifying each file. Existing
/// objects with the same size and ETag are skipped; differing objects abort
/// the transfer rather than being overwritten.
pub async fn copy_volume(
    account: String,
    secret: Secret,
    source: (String, String),
    destination: (String, String),
    progress: SharedProgress,
    cancel: Arc<AtomicBool>,
) -> Result<Progress, TransferError> {
    let (src_dc, src_volume) = source;
    let (dst_dc, dst_volume) = destination;
    let src = store(&src_dc, &src_volume, &account, &secret)?;
    let dst = store(&dst_dc, &dst_volume, &account, &secret)?;
    copy_between(
        &src,
        &dst,
        8 * 1024 * 1024,
        16 * 1024 * 1024,
        &progress,
        &cancel,
    )
    .await
}

async fn list_objects(
    src: &dyn ObjectStore,
    cancel: &AtomicBool,
) -> Result<Vec<object_store::ObjectMeta>, TransferError> {
    let mut objects = Vec::new();
    let mut listing = src.list(None);
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        let Some(item) = listing.next().await else {
            break;
        };
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        let meta = item.map_err(map_error)?;
        if !meta
            .location
            .parts()
            .any(|part| part.as_ref() == ".s3compat_uploads")
        {
            objects.push(meta);
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(TransferError::Cancelled);
    }
    objects.sort_by(|a, b| a.location.cmp(&b.location));
    Ok(objects)
}

fn same_etag(left: Option<&str>, right: Option<&str>) -> bool {
    matches!((left, right), (Some(left), Some(right)) if !left.is_empty() && left == right)
}

async fn copy_between(
    src: &dyn ObjectStore,
    dst: &dyn ObjectStore,
    small_limit: usize,
    chunk_size: usize,
    progress: &SharedProgress,
    cancel: &AtomicBool,
) -> Result<Progress, TransferError> {
    let objects = list_objects(src, cancel).await?;
    {
        let mut state = progress.lock().map_err(|_| TransferError::Network)?;
        *state = Progress {
            files_total: objects.len(),
            bytes_total: objects.iter().map(|m| m.size).sum(),
            ..Default::default()
        };
    }
    let mut done = 0usize;
    for meta in &objects {
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        let path = &meta.location;
        match dst.head(path).await {
            Ok(head) => {
                let same = head.size == meta.size
                    && same_etag(head.e_tag.as_deref(), meta.e_tag.as_deref());
                if !same {
                    return Err(TransferError::Conflict);
                }
                done += 1;
                let mut state = progress.lock().map_err(|_| TransferError::Network)?;
                state.files_done = done;
                state.bytes_done = state.bytes_done.saturating_add(meta.size);
                continue;
            }
            Err(object_store::Error::NotFound { .. }) => {}
            Err(error) => return Err(map_error(error)),
        }
        {
            let mut state = progress.lock().map_err(|_| TransferError::Network)?;
            state.current = path.to_string();
            state.verifying = false;
        }
        let fetched = src.get(path).await.map_err(map_error)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        if fetched.meta.size != meta.size {
            return Err(TransferError::Network);
        }
        let mut stream = match fetched.payload {
            object_store::GetResultPayload::Stream(stream) => stream,
            #[allow(unreachable_patterns)]
            _ => return Err(TransferError::Network),
        };
        let mut hasher = Sha256::new();
        if meta.size <= small_limit as u64 {
            let mut bytes = Vec::with_capacity(meta.size as usize);
            while let Some(chunk) = stream.next().await {
                if cancel.load(Ordering::Relaxed) {
                    return Err(TransferError::Cancelled);
                }
                let chunk = chunk.map_err(map_error)?;
                hasher.update(&chunk);
                bytes.extend_from_slice(&chunk);
                let mut state = progress.lock().map_err(|_| TransferError::Network)?;
                state.bytes_done = state.bytes_done.saturating_add(chunk.len() as u64);
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(TransferError::Cancelled);
            }
            if bytes.len() as u64 != meta.size {
                return Err(TransferError::Network);
            }
            let result = dst
                .put_opts(
                    path,
                    PutPayload::from_bytes(bytes.into()),
                    PutOptions {
                        mode: PutMode::Create,
                        ..Default::default()
                    },
                )
                .await
                .map_err(map_error)?;
            let digest = hasher.finalize();
            if !same_etag(result.e_tag.as_deref(), fetched.meta.e_tag.as_deref()) {
                verify(dst, path, &digest, progress, cancel).await?;
            }
        } else {
            let upload = dst.put_multipart(path).await.map_err(map_error)?;
            let mut writer = WriteMultipart::new_with_chunk_size(upload, chunk_size);
            let mut read = 0u64;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    let _ = writer.abort().await;
                    return Err(TransferError::Cancelled);
                }
                writer
                    .wait_for_capacity(2)
                    .await
                    .map_err(|_| TransferError::Network)?;
                if cancel.load(Ordering::Relaxed) {
                    let _ = writer.abort().await;
                    return Err(TransferError::Cancelled);
                }
                match stream.next().await {
                    Some(Ok(data)) => {
                        if cancel.load(Ordering::Relaxed) {
                            let _ = writer.abort().await;
                            return Err(TransferError::Cancelled);
                        }
                        hasher.update(&data);
                        read = read.saturating_add(data.len() as u64);
                        writer.write(&data);
                        let mut state = progress.lock().map_err(|_| TransferError::Network)?;
                        state.bytes_done = state.bytes_done.saturating_add(data.len() as u64);
                    }
                    Some(Err(error)) => {
                        let _ = writer.abort().await;
                        return Err(map_error(error));
                    }
                    None => break,
                }
            }
            if cancel.load(Ordering::Relaxed) {
                let _ = writer.abort().await;
                return Err(TransferError::Cancelled);
            }
            if read != meta.size {
                let _ = writer.abort().await;
                return Err(TransferError::Network);
            }
            let result = writer.finish().await.map_err(map_error)?;
            if cancel.load(Ordering::Relaxed) {
                return Err(TransferError::Cancelled);
            }
            let head = dst.head(path).await.map_err(map_error)?;
            if head.size != meta.size {
                return Err(TransferError::Network);
            }
            let digest = hasher.finalize();
            if !same_etag(result.e_tag.as_deref(), fetched.meta.e_tag.as_deref()) {
                verify(dst, path, &digest, progress, cancel).await?;
            }
        }
        done += 1;
        let mut state = progress.lock().map_err(|_| TransferError::Network)?;
        state.files_done = done;
    }
    let final_objects = list_objects(src, cancel).await?;
    if final_objects != objects {
        return Err(TransferError::Network);
    }
    Ok(progress.lock().map_err(|_| TransferError::Network)?.clone())
}

async fn verify(
    dst: &dyn ObjectStore,
    path: &ObjectPath,
    expected: &[u8],
    progress: &SharedProgress,
    cancel: &AtomicBool,
) -> Result<(), TransferError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(TransferError::Cancelled);
    }
    {
        let mut state = progress.lock().map_err(|_| TransferError::Network)?;
        state.verifying = true;
    }
    let result = async {
        let fetched = dst.get(path).await.map_err(map_error)?;
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        let mut stream = match fetched.payload {
            object_store::GetResultPayload::Stream(stream) => stream,
            #[allow(unreachable_patterns)]
            _ => return Err(TransferError::Network),
        };
        let mut hasher = Sha256::new();
        while let Some(chunk) = stream.next().await {
            if cancel.load(Ordering::Relaxed) {
                return Err(TransferError::Cancelled);
            }
            hasher.update(&chunk.map_err(map_error)?);
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(TransferError::Cancelled);
        }
        if hasher.finalize().as_slice() != expected {
            return Err(TransferError::Network);
        }
        Ok(())
    }
    .await;
    if let Ok(mut state) = progress.lock() {
        state.verifying = false;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures_util::StreamExt;
    use futures_util::stream::BoxStream;
    use object_store::{
        CopyOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, PutMultipartOptions,
        PutResult, memory::InMemory,
    };
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug)]
    struct TestStore {
        inner: InMemory,
        hide_etags: bool,
        corrupt_writes: bool,
        cancel_on_first_list: Option<Arc<AtomicBool>>,
        list_error_after_first: bool,
        mutate_source_on_get: bool,
        mutated: AtomicBool,
        list_items: Arc<AtomicUsize>,
        get_calls: Arc<AtomicUsize>,
    }

    impl TestStore {
        fn new(inner: InMemory) -> Self {
            Self {
                inner,
                hide_etags: false,
                corrupt_writes: false,
                cancel_on_first_list: None,
                list_error_after_first: false,
                mutate_source_on_get: false,
                mutated: AtomicBool::new(false),
                list_items: Default::default(),
                get_calls: Default::default(),
            }
        }

        fn hide_etags(mut self) -> Self {
            self.hide_etags = true;
            self
        }

        fn corrupt_writes(mut self) -> Self {
            self.corrupt_writes = true;
            self
        }

        fn cancel_on_first_list(mut self, cancel: Arc<AtomicBool>) -> Self {
            self.cancel_on_first_list = Some(cancel);
            self
        }

        fn list_error_after_first(mut self) -> Self {
            self.list_error_after_first = true;
            self
        }

        fn mutate_source_on_get(mut self) -> Self {
            self.mutate_source_on_get = true;
            self
        }
    }

    impl fmt::Display for TestStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("test store")
        }
    }

    #[async_trait]
    impl ObjectStore for TestStore {
        async fn put_opts(
            &self,
            location: &ObjectPath,
            mut payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            if self.corrupt_writes {
                let mut bytes: Vec<u8> = payload
                    .iter()
                    .flat_map(|part| part.iter().copied())
                    .collect();
                if let Some(first) = bytes.first_mut() {
                    *first ^= 0xff;
                }
                payload = PutPayload::from_bytes(bytes.into());
            }
            let mut result = self.inner.put_opts(location, payload, opts).await?;
            if self.hide_etags {
                result.e_tag = None;
            }
            Ok(result)
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjectPath,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &ObjectPath,
            options: object_store::GetOptions,
        ) -> object_store::Result<GetResult> {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            let mut result = self.inner.get_opts(location, options).await?;
            if self.hide_etags {
                result.meta.e_tag = None;
            }
            if self.mutate_source_on_get
                && !self.mutated.swap(true, Ordering::SeqCst)
                && result.meta.size == 4
            {
                self.inner
                    .put(location, PutPayload::from_static(b"done"))
                    .await?;
            }
            Ok(result)
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<ObjectPath>>,
        ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            let hide_etags = self.hide_etags;
            let cancel = self.cancel_on_first_list.clone();
            let fail = self.list_error_after_first;
            let count = self.list_items.clone();
            self.inner
                .list(prefix)
                .map(move |item| {
                    let seen = count.fetch_add(1, Ordering::SeqCst);
                    if fail && seen >= 1 {
                        return Err(object_store::Error::Generic {
                            store: "test",
                            source: "listing failed".into(),
                        });
                    }
                    match item {
                        Ok(mut meta) => {
                            if hide_etags {
                                meta.e_tag = None;
                            }
                            if seen == 0
                                && let Some(cancel) = &cancel
                            {
                                cancel.store(true, Ordering::SeqCst);
                            }
                            Ok(meta)
                        }
                        Err(error) => Err(error),
                    }
                })
                .boxed()
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjectPath,
            to: &ObjectPath,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn transfers_skip_verified_files_and_refuse_to_overwrite_foreign_data() {
        let src = InMemory::new();
        let dst = InMemory::new();
        let progress: SharedProgress = Default::default();
        let cancel = AtomicBool::new(false);
        src.put(
            &ObjectPath::from("models/weights.bin"),
            PutPayload::from_bytes(vec![7u8; 64].into()),
        )
        .await
        .unwrap();
        src.put(
            &ObjectPath::from("new.bin"),
            PutPayload::from_bytes(vec![9u8; 64].into()),
        )
        .await
        .unwrap();
        src.put(
            &ObjectPath::from(".s3compat_uploads/part"),
            PutPayload::from_static(b"x"),
        )
        .await
        .unwrap();
        let first = copy_between(&src, &dst, 48, 16, &progress, &cancel)
            .await
            .unwrap();
        assert_eq!(first.files_done, 2);
        assert_eq!(first.files_total, 2);
        assert!(
            dst.head(&ObjectPath::from(".s3compat_uploads/part"))
                .await
                .is_err()
        );
        // Resume: the same sizes and ETags are skipped, and new files copied.
        src.put(
            &ObjectPath::from("more.bin"),
            PutPayload::from_bytes(vec![8u8; 20].into()),
        )
        .await
        .unwrap();
        let second = copy_between(&src, &dst, 48, 16, &progress, &cancel)
            .await
            .unwrap();
        assert_eq!(second.files_done, 3);
        // A different existing object is never overwritten.
        dst.put(
            &ObjectPath::from("new.bin"),
            PutPayload::from_static(b"changed"),
        )
        .await
        .unwrap();
        assert_eq!(
            copy_between(&src, &dst, 48, 16, &progress, &cancel)
                .await
                .err(),
            Some(TransferError::Conflict)
        );
        let head = dst.head(&ObjectPath::from("new.bin")).await.unwrap();
        assert_eq!(head.size, 7);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reports_progress_for_small_files() {
        let src = InMemory::new();
        let dst = InMemory::new();
        src.put(
            &ObjectPath::from("a.bin"),
            PutPayload::from_bytes(vec![1u8; 10].into()),
        )
        .await
        .unwrap();
        src.put(
            &ObjectPath::from("dir/b.bin"),
            PutPayload::from_bytes(vec![2u8; 20].into()),
        )
        .await
        .unwrap();
        let progress: SharedProgress = Default::default();
        let cancel = AtomicBool::new(false);
        let result = copy_between(&src, &dst, 64, 16, &progress, &cancel)
            .await
            .unwrap();
        assert_eq!(result.files_done, 2);
        assert_eq!(result.files_total, 2);
        assert_eq!(result.bytes_done, 30);
        assert_eq!(result.bytes_total, 30);
        assert!(!result.verifying);
        assert_eq!(progress.lock().unwrap().bytes_done, 30);
        assert_eq!(
            dst.get(&ObjectPath::from("dir/b.bin"))
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            vec![2u8; 20].as_slice()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_stops_empty_source_before_listing() {
        let src = InMemory::new();
        let dst = InMemory::new();
        let progress: SharedProgress = Default::default();
        let cancel = AtomicBool::new(true);
        assert_eq!(
            copy_between(&src, &dst, 64, 16, &progress, &cancel)
                .await
                .err(),
            Some(TransferError::Cancelled)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_stops_while_listing() {
        let cancel = Arc::new(AtomicBool::new(false));
        let src = TestStore::new(InMemory::new())
            .cancel_on_first_list(cancel.clone())
            .list_error_after_first();
        src.put(&ObjectPath::from("a.bin"), PutPayload::from_static(b"a"))
            .await
            .unwrap();
        src.put(&ObjectPath::from("b.bin"), PutPayload::from_static(b"b"))
            .await
            .unwrap();
        let dst = InMemory::new();
        let progress: SharedProgress = Default::default();
        assert_eq!(
            copy_between(&src, &dst, 64, 16, &progress, cancel.as_ref())
                .await
                .err(),
            Some(TransferError::Cancelled)
        );
        assert_eq!(src.list_items.load(Ordering::SeqCst), 1);
        assert!(dst.list(None).next().await.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn verifies_content_when_etags_are_missing() {
        let src = TestStore::new(InMemory::new()).hide_etags();
        let dst = TestStore::new(InMemory::new()).hide_etags();
        src.put(
            &ObjectPath::from("small.bin"),
            PutPayload::from_static(b"same"),
        )
        .await
        .unwrap();
        let progress: SharedProgress = Default::default();
        let cancel = AtomicBool::new(false);
        let result = copy_between(&src, &dst, 64, 16, &progress, &cancel)
            .await
            .unwrap();
        assert_eq!(result.files_done, 1);
        // One call for head and one full read for content verification.
        assert_eq!(dst.get_calls.load(Ordering::SeqCst), 2);

        let corrupt = TestStore::new(InMemory::new())
            .hide_etags()
            .corrupt_writes();
        assert_eq!(
            copy_between(&src, &corrupt, 64, 16, &progress, &cancel)
                .await
                .err(),
            Some(TransferError::Network)
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rejects_source_changes_during_copy() {
        let src = TestStore::new(InMemory::new()).mutate_source_on_get();
        let dst = InMemory::new();
        src.put(
            &ObjectPath::from("file.bin"),
            PutPayload::from_static(b"same"),
        )
        .await
        .unwrap();
        let progress: SharedProgress = Default::default();
        let cancel = AtomicBool::new(false);
        assert_eq!(
            copy_between(&src, &dst, 64, 16, &progress, &cancel)
                .await
                .err(),
            Some(TransferError::Network)
        );
        assert!(dst.head(&ObjectPath::from("file.bin")).await.is_ok());
    }

    #[test]
    fn only_documented_https_endpoints_are_accepted() {
        assert!(s3_supported("EU-CZ-1"));
        assert!(!s3_supported("evil.example"));
        assert!(endpoint("US-KS-2").unwrap().starts_with("https://s3api-"));
    }
}
