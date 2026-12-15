use anyhow::{Result, anyhow};
use async_trait::async_trait;
use base64::Engine as _;
use fs::{
    CopyOptions, CreateOptions, FileHandle, FileLock, FileLockKind, Fs, JobEvent, JobEventReceiver,
    MTime, Metadata, PathEvent, PathEventKind, RemoveOptions, RenameOptions, TrashId,
    TrashRestoreError, Watcher,
};
use futures::{Stream, StreamExt, channel::mpsc, io::AsyncReadExt, stream};
use gpui::BackgroundExecutor;
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::io;
use std::pin::Pin;
#[cfg(target_family = "wasm")]
use std::sync::TryLockError;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::git::RemoteGitRepository;
use crate::transport::RemoteClient;

fn lock_shared<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    #[cfg(target_family = "wasm")]
    loop {
        match mutex.try_lock() {
            Ok(guard) => return guard,
            Err(TryLockError::Poisoned(error)) => return error.into_inner(),
            Err(TryLockError::WouldBlock) => std::hint::spin_loop(),
        }
    }

    #[cfg(not(target_family = "wasm"))]
    {
        mutex.lock().unwrap_or_else(|error| error.into_inner())
    }
}

/// A remote implementation of `fs::Fs` that forwards every operation over a
/// WebSocket JSON-RPC channel to a backend `zed-server`.
pub struct RemoteFs {
    client: RemoteClient,
    executor: BackgroundExecutor,
    watch_subscriptions: Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<Vec<PathEvent>>>>>,
    prefetched_metadata: Arc<Mutex<HashMap<std::path::PathBuf, MetadataResponse>>>,
    prefetched_directories: Arc<Mutex<HashMap<std::path::PathBuf, Vec<std::path::PathBuf>>>>,
    tree_prefetch_roots: Arc<Mutex<HashSet<std::path::PathBuf>>>,
}

struct RemoteFileLock {
    client: RemoteClient,
    executor: BackgroundExecutor,
    id: u64,
}

impl Drop for RemoteFileLock {
    fn drop(&mut self) {
        let client = self.client.clone();
        let id = self.id;
        self.executor
            .spawn(async move {
                if let Err(error) = client
                    .call_void("Fs::unlock_file", &json!({"id": id}))
                    .await
                {
                    log::warn!("Failed to release remote file lock: {error:#}");
                }
            })
            .detach();
    }
}

impl RemoteFs {
    async fn acquire_file_lock(
        &self,
        path: &std::path::Path,
        kind: FileLockKind,
        wait: bool,
    ) -> Result<Option<FileLock>> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        // Install the guard before sending so cancelling an in-flight request also unlocks it.
        let guard = RemoteFileLock {
            client: self.client.clone(),
            executor: self.executor.clone(),
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
        };
        let params = json!({
            "id": guard.id,
            "path": path_arg(path),
            "shared": kind == FileLockKind::Shared,
        });
        let mut delay = Duration::from_millis(5);
        loop {
            if self
                .client
                .call::<_, bool>("Fs::try_lock_file", &params)
                .await?
            {
                return Ok(Some(FileLock::new(guard)));
            }
            if !wait {
                return Ok(None);
            }
            self.executor.timer(delay).await;
            delay = (delay * 2).min(Duration::from_millis(250));
        }
    }

    pub fn new(client: RemoteClient, executor: BackgroundExecutor) -> Self {
        let subscriptions: Arc<Mutex<HashMap<u64, mpsc::UnboundedSender<Vec<PathEvent>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let prefetched_metadata = Arc::new(Mutex::new(HashMap::new()));
        let prefetched_directories = Arc::new(Mutex::new(HashMap::new()));
        let tree_prefetch_roots = Arc::new(Mutex::new(HashSet::new()));

        // Register a single notification handler that routes remote file-system
        // events to the active watch subscriptions.
        let subs_for_handler = subscriptions.clone();
        let metadata_for_handler = prefetched_metadata.clone();
        client.on_notification("Fs::watch_event", move |params| {
            let Ok(payload) = serde_json::from_value::<WatchNotification>(params) else {
                return;
            };
            lock_shared(&metadata_for_handler).clear();
            let events: Vec<PathEvent> = payload
                .events
                .into_iter()
                .filter_map(|event| {
                    let kind = match event.kind.as_deref() {
                        Some("created") => Some(PathEventKind::Created),
                        Some("changed") => Some(PathEventKind::Changed),
                        Some("removed") => Some(PathEventKind::Removed),
                        _ => None,
                    };
                    Some(PathEvent {
                        path: std::path::PathBuf::from(event.path),
                        kind,
                    })
                })
                .collect();
            if let Some(tx) = lock_shared(&subs_for_handler).get(&payload.subscription_id) {
                tx.unbounded_send(events).ok();
            }
        });

        let mut reconnects = client.subscribe_reconnect();
        let reconnect_client = client.clone();
        let reconnect_subscriptions = subscriptions.clone();
        executor
            .spawn(async move {
                while reconnects.next().await.is_some() {
                    let subscription_ids = lock_shared(&reconnect_subscriptions)
                        .keys()
                        .copied()
                        .collect::<Vec<_>>();
                    if subscription_ids.is_empty() {
                        continue;
                    }
                    reconnect_client
                        .call_void(
                            "Fs::attach_watches",
                            &json!({ "subscription_ids": subscription_ids }),
                        )
                        .await
                        .ok();
                }
            })
            .detach();

        Self {
            client,
            executor,
            watch_subscriptions: subscriptions,
            prefetched_metadata,
            prefetched_directories,
            tree_prefetch_roots,
        }
    }

    /// Marks a worktree root for one bulk server-side directory enumeration.
    ///
    /// The normal Zed worktree scanner still owns the resulting snapshot, but
    /// its initial `read_dir` calls are served from this cache rather than
    /// making one network round trip per directory.
    pub fn prefetch_tree_on_first_read(&self, root: std::path::PathBuf) {
        lock_shared(&self.tree_prefetch_roots).insert(root);
    }

    fn install_prefetched_tree(&self, root: &std::path::Path, response: ReadDirTreeResponse) {
        let mut directories = lock_shared(&self.prefetched_directories);
        if response.root_complete {
            directories.insert(
                root.to_path_buf(),
                response
                    .entries
                    .into_iter()
                    .map(std::path::PathBuf::from)
                    .collect(),
            );
        }
        directories.extend(response.directories.into_iter().map(|(path, entries)| {
            (
                std::path::PathBuf::from(path),
                entries.into_iter().map(std::path::PathBuf::from).collect(),
            )
        }));
        drop(directories);

        lock_shared(&self.prefetched_metadata).extend(
            response
                .metadata
                .into_iter()
                .map(|(path, metadata)| (std::path::PathBuf::from(path), metadata)),
        );
    }
}

#[derive(Clone, Deserialize)]
struct MetadataResponse {
    inode: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    is_symlink: bool,
    is_dir: bool,
    len: u64,
    is_fifo: bool,
    is_executable: bool,
    is_writable: bool,
}

#[derive(Deserialize)]
struct ReadDirResponse {
    entries: Vec<String>,
    #[serde(default)]
    metadata: HashMap<String, MetadataResponse>,
}

#[derive(Deserialize)]
struct ReadDirWithTypesResponse {
    entries: Vec<ReadDirEntryResponse>,
}

#[derive(Deserialize)]
struct ReadDirTreeResponse {
    entries: Vec<String>,
    #[serde(default)]
    root_complete: bool,
    #[serde(default)]
    directories: HashMap<String, Vec<String>>,
    #[serde(default)]
    metadata: HashMap<String, MetadataResponse>,
}

#[derive(Deserialize)]
struct ReadDirEntryResponse {
    path: String,
    is_dir: bool,
}

#[derive(Deserialize)]
struct RestoreResponse {
    ok: bool,
    path: Option<String>,
    error: Option<String>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct WatchNotification {
    subscription_id: u64,
    events: Vec<WatchEvent>,
}

#[derive(Deserialize)]
struct WatchEvent {
    path: String,
    kind: Option<String>,
}

#[derive(Debug)]
struct RemoteFileHandle {
    path: std::path::PathBuf,
}

impl FileHandle for RemoteFileHandle {
    fn current_path(&self, _fs: &Arc<dyn Fs>) -> Result<std::path::PathBuf> {
        Ok(self.path.clone())
    }
}

#[derive(Deserialize)]
struct WatchResponse {
    subscription_id: u64,
    #[serde(default)]
    excluded_directories: Option<Vec<String>>,
}

struct RemoteWatcher {
    changes: mpsc::UnboundedSender<(std::path::PathBuf, bool)>,
}

impl Watcher for RemoteWatcher {
    fn add(&self, path: &std::path::Path) -> Result<()> {
        self.changes
            .unbounded_send((path.to_path_buf(), true))
            .map_err(Into::into)
    }

    fn remove(&self, path: &std::path::Path) -> Result<()> {
        self.changes
            .unbounded_send((path.to_path_buf(), false))
            .map_err(Into::into)
    }
}

fn path_arg(path: &std::path::Path) -> String {
    path.to_string_lossy().to_string()
}

fn decode_base64(text: &str) -> Result<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .map_err(|e| anyhow!("base64 decode error: {}", e))
}

fn metadata_from_response(metadata: MetadataResponse) -> Metadata {
    Metadata {
        inode: metadata.inode,
        mtime: MTime::from_seconds_and_nanos(metadata.mtime_secs, metadata.mtime_nanos),
        is_symlink: metadata.is_symlink,
        is_dir: metadata.is_dir,
        len: metadata.len,
        is_fifo: metadata.is_fifo,
        is_executable: metadata.is_executable,
        is_writable: metadata.is_writable,
    }
}

#[async_trait]
impl Fs for RemoteFs {
    async fn create_dir(&self, path: &std::path::Path) -> Result<()> {
        self.client
            .call_void("Fs::create_dir", &json!({ "path": path_arg(path) }))
            .await
    }

    async fn create_symlink(
        &self,
        path: &std::path::Path,
        target: std::path::PathBuf,
    ) -> Result<()> {
        self.client
            .call_void(
                "Fs::create_symlink",
                &json!({
                    "path": path_arg(path),
                    "target": target.to_string_lossy(),
                }),
            )
            .await
    }

    async fn create_file(&self, path: &std::path::Path, options: CreateOptions) -> Result<()> {
        self.client
            .call_void(
                "Fs::create_file",
                &json!({
                    "path": path_arg(path),
                    "overwrite": options.overwrite,
                    "ignore_if_exists": options.ignore_if_exists,
                }),
            )
            .await
    }

    async fn create_file_with(
        &self,
        path: &std::path::Path,
        mut content: Pin<&mut (dyn futures::io::AsyncRead + Send)>,
    ) -> Result<()> {
        let mut bytes = Vec::new();
        content.read_to_end(&mut bytes).await?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
        self.client
            .call_void(
                "Fs::create_file_with",
                &json!({
                    "path": path_arg(path),
                    "content": encoded,
                }),
            )
            .await
    }

    async fn copy_file(
        &self,
        source: &std::path::Path,
        target: &std::path::Path,
        options: CopyOptions,
    ) -> Result<()> {
        self.client
            .call_void(
                "Fs::copy_file",
                &json!({
                    "source": path_arg(source),
                    "target": path_arg(target),
                    "overwrite": options.overwrite,
                    "ignore_if_exists": options.ignore_if_exists,
                }),
            )
            .await
    }

    async fn rename(
        &self,
        source: &std::path::Path,
        target: &std::path::Path,
        options: RenameOptions,
    ) -> Result<()> {
        self.client
            .call_void(
                "Fs::rename",
                &json!({
                    "source": path_arg(source),
                    "target": path_arg(target),
                    "overwrite": options.overwrite,
                    "ignore_if_exists": options.ignore_if_exists,
                    "create_parents": options.create_parents,
                }),
            )
            .await
    }

    async fn remove_dir(&self, path: &std::path::Path, options: RemoveOptions) -> Result<()> {
        self.client
            .call_void(
                "Fs::remove_dir",
                &json!({
                    "path": path_arg(path),
                    "recursive": options.recursive,
                    "ignore_if_not_exists": options.ignore_if_not_exists,
                }),
            )
            .await
    }

    async fn trash(&self, path: &std::path::Path, options: RemoveOptions) -> Result<TrashId> {
        let trash_id: u64 = self
            .client
            .call(
                "Fs::trash",
                &json!({
                    "path": path_arg(path),
                    "recursive": options.recursive,
                    "ignore_if_not_exists": options.ignore_if_not_exists,
                }),
            )
            .await?;
        Ok(TrashId::from_proto(trash_id))
    }

    async fn remove_file(&self, path: &std::path::Path, options: RemoveOptions) -> Result<()> {
        self.client
            .call_void(
                "Fs::remove_file",
                &json!({
                    "path": path_arg(path),
                    "recursive": options.recursive,
                    "ignore_if_not_exists": options.ignore_if_not_exists,
                }),
            )
            .await
    }

    async fn lock_file(&self, path: &std::path::Path, kind: FileLockKind) -> Result<FileLock> {
        self.acquire_file_lock(path, kind, true)
            .await?
            .ok_or_else(|| anyhow!("Failed to acquire file lock for {}", path.display()))
    }

    async fn try_lock_file(
        &self,
        path: &std::path::Path,
        kind: FileLockKind,
    ) -> Result<Option<FileLock>> {
        self.acquire_file_lock(path, kind, false).await
    }

    async fn open_handle(&self, path: &std::path::Path) -> Result<Arc<dyn FileHandle>> {
        let path_string: String = self
            .client
            .call("Fs::open_handle", &json!({ "path": path_arg(path) }))
            .await?;
        Ok(Arc::new(RemoteFileHandle {
            path: std::path::PathBuf::from(path_string),
        }))
    }

    async fn open_sync(
        &self,
        path: &std::path::Path,
    ) -> Result<Box<dyn fs::ReadSeek + Send + Sync>> {
        let encoded: String = self
            .client
            .call("Fs::open_sync", &json!({ "path": path_arg(path) }))
            .await?;
        let bytes = decode_base64(&encoded)?;
        Ok(Box::new(io::Cursor::new(bytes)))
    }

    async fn load_bytes(&self, path: &std::path::Path) -> Result<Vec<u8>> {
        let encoded: String = self
            .client
            .call("Fs::load_bytes", &json!({ "path": path_arg(path) }))
            .await?;
        decode_base64(&encoded)
    }

    async fn atomic_write(&self, path: std::path::PathBuf, text: String) -> Result<()> {
        self.client
            .call_void(
                "Fs::atomic_write",
                &json!({
                    "path": path_arg(&path),
                    "text": text,
                }),
            )
            .await
    }

    async fn save(
        &self,
        path: &std::path::Path,
        text: &rope::Rope,
        line_ending: text::LineEnding,
    ) -> Result<()> {
        self.client
            .call_void(
                "Fs::save",
                &json!({
                    "path": path_arg(path),
                    "text": text.to_string(),
                    "line_ending": line_ending.as_str(),
                }),
            )
            .await
    }

    async fn write(&self, path: &std::path::Path, content: &[u8]) -> Result<()> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(content);
        self.client
            .call_void(
                "Fs::write",
                &json!({
                    "path": path_arg(path),
                    "content": encoded,
                }),
            )
            .await
    }

    async fn canonicalize(&self, path: &std::path::Path) -> Result<std::path::PathBuf> {
        let result: String = self
            .client
            .call("Fs::canonicalize", &json!({ "path": path_arg(path) }))
            .await?;
        Ok(std::path::PathBuf::from(result))
    }

    async fn is_file(&self, path: &std::path::Path) -> bool {
        self.client
            .call("Fs::is_file", &json!({ "path": path_arg(path) }))
            .await
            .unwrap_or(false)
    }

    async fn is_dir(&self, path: &std::path::Path) -> bool {
        if let Some(metadata) = lock_shared(&self.prefetched_metadata).get(path) {
            return metadata.is_dir;
        }
        self.client
            .call("Fs::is_dir", &json!({ "path": path_arg(path) }))
            .await
            .unwrap_or(false)
    }

    async fn metadata(&self, path: &std::path::Path) -> Result<Option<Metadata>> {
        let response = lock_shared(&self.prefetched_metadata).remove(path);
        let response = match response {
            Some(response) => Some(response),
            None => {
                self.client
                    .call("Fs::metadata", &json!({ "path": path_arg(path) }))
                    .await?
            }
        };
        Ok(response.map(metadata_from_response))
    }

    async fn is_symlink(&self, path: &std::path::Path) -> Result<bool> {
        self.client
            .call("Fs::is_symlink", &json!({"path": path_arg(path)}))
            .await
    }

    async fn read_link(&self, path: &std::path::Path) -> Result<std::path::PathBuf> {
        let result: String = self
            .client
            .call("Fs::read_link", &json!({ "path": path_arg(path) }))
            .await?;
        Ok(std::path::PathBuf::from(result))
    }

    async fn read_dir(
        &self,
        path: &std::path::Path,
    ) -> Result<Pin<Box<dyn Send + Stream<Item = Result<std::path::PathBuf>>>>> {
        if let Some(entries) = lock_shared(&self.prefetched_directories).remove(path) {
            return Ok(Box::pin(stream::iter(entries.into_iter().map(Ok))));
        }

        let should_prefetch = lock_shared(&self.tree_prefetch_roots).remove(path);
        if should_prefetch {
            match self
                .client
                .call::<_, ReadDirTreeResponse>(
                    "Fs::read_dir_tree",
                    &json!({ "path": path_arg(path) }),
                )
                .await
            {
                Ok(response) => {
                    self.install_prefetched_tree(path, response);
                    if let Some(entries) = lock_shared(&self.prefetched_directories).remove(path) {
                        return Ok(Box::pin(stream::iter(entries.into_iter().map(Ok))));
                    }
                }
                Err(error) => {
                    log::warn!(
                        "server-side worktree prefetch failed for {}: {error:#}",
                        path.display()
                    );
                }
            }
        }

        let response: ReadDirResponse = self
            .client
            .call("Fs::read_dir", &json!({ "path": path_arg(path) }))
            .await?;
        lock_shared(&self.prefetched_metadata).extend(
            response
                .metadata
                .into_iter()
                .map(|(path, metadata)| (std::path::PathBuf::from(path), metadata)),
        );
        let entries = response
            .entries
            .into_iter()
            .map(|s| Ok(std::path::PathBuf::from(s)))
            .collect::<Vec<_>>();
        Ok(Box::pin(stream::iter(entries)))
    }

    async fn read_dir_with_types(
        &self,
        path: &std::path::Path,
    ) -> Result<Vec<(std::path::PathBuf, bool)>> {
        let response: ReadDirWithTypesResponse = self
            .client
            .call(
                "Fs::read_dir_with_types",
                &json!({ "path": path_arg(path) }),
            )
            .await?;
        Ok(response
            .entries
            .into_iter()
            .map(|entry| (std::path::PathBuf::from(entry.path), entry.is_dir))
            .collect())
    }

    fn path_exists(&self, _: &std::path::Path) -> bool {
        false
    }

    fn is_path_case_sensitive(&self, _: &std::path::Path) -> bool {
        true
    }

    fn requires_poll_watcher(&self, _: &std::path::Path) -> bool {
        false
    }

    async fn watch(
        &self,
        path: &std::path::Path,
        latency: Duration,
    ) -> (
        Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
        Arc<dyn Watcher>,
    ) {
        let response: WatchResponse = self
            .client
            .call(
                "Fs::watch",
                &json!({
                    "path": path_arg(path),
                    "latency": latency.as_secs_f64(),
                }),
            )
            .await
            .unwrap_or(WatchResponse {
                subscription_id: 0,
                excluded_directories: None,
            });

        let (tx, rx) = mpsc::unbounded::<Vec<PathEvent>>();
        lock_shared(&self.watch_subscriptions).insert(response.subscription_id, tx.clone());

        let subscriptions = self.watch_subscriptions.clone();
        let subscription_id = response.subscription_id;
        let excluded_directories = response.excluded_directories;
        let stream = stream::unfold(rx, move |mut rx| async move {
            let item = rx.next().await;
            item.map(|events| (events, rx))
        });

        let (changes, mut changes_rx) = mpsc::unbounded::<(std::path::PathBuf, bool)>();
        let client = self.client.clone();
        let root = path.to_path_buf();
        // Serialize add/remove requests, including Git metadata and linked
        // worktree directories outside the initial recursive subscription.
        self.executor
            .spawn(async move {
                let mut paths = HashMap::from([(root, subscription_id)]);
                while let Some((path, add)) = changes_rx.next().await {
                    if add {
                        if paths.contains_key(&path) {
                            continue;
                        }
                        // Server watches are recursive except for explicitly
                        // excluded trees. Avoid one RPC/subscription per scanned
                        // directory, while still registering .git separately.
                        if let Some(excluded) = &excluded_directories
                            && paths.keys().any(|root| {
                                path.strip_prefix(root).is_ok_and(|relative| {
                                    !relative.components().any(|part| {
                                        part.as_os_str().to_str().is_some_and(|name| {
                                            excluded.iter().any(|entry| entry == name)
                                        })
                                    })
                                })
                            })
                        {
                            continue;
                        }
                        match client
                            .call::<_, WatchResponse>(
                                "Fs::watch",
                                &json!({
                                    "path": path_arg(&path), "latency": latency.as_secs_f64(),
                                }),
                            )
                            .await
                        {
                            Ok(response) => {
                                lock_shared(&subscriptions)
                                    .insert(response.subscription_id, tx.clone());
                                paths.insert(path.clone(), response.subscription_id);
                                // Cover changes between requesting the watch and
                                // registering its notification destination.
                                let _ = tx.unbounded_send(vec![PathEvent { path, kind: None }]);
                            }
                            Err(error) => {
                                log::error!("failed to watch {}: {error:#}", path.display())
                            }
                        }
                    } else if let Some(id) = paths.remove(&path) {
                        lock_shared(&subscriptions).remove(&id);
                        let _ = client
                            .call_void("Fs::unwatch", &json!({"subscription_id": id}))
                            .await;
                    }
                }
                // Dropping the watcher closes the command stream. This also cleans
                // up watches whose registration was in flight during the drop.
                for id in paths.into_values() {
                    lock_shared(&subscriptions).remove(&id);
                    let _ = client
                        .call_void("Fs::unwatch", &json!({"subscription_id": id}))
                        .await;
                }
            })
            .detach();
        let watcher = Arc::new(RemoteWatcher { changes });

        (
            Box::pin(stream) as Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
            watcher,
        )
    }

    fn open_repo(
        &self,
        abs_dot_git: &std::path::Path,
        _system_git_binary_path: Option<&std::path::Path>,
    ) -> Result<Arc<dyn git::repository::GitRepository>> {
        Ok(Arc::new(RemoteGitRepository::new(
            self.client.clone(),
            abs_dot_git.to_path_buf(),
            self.executor.clone(),
        )))
    }

    async fn git_init(
        &self,
        abs_work_directory: &std::path::Path,
        fallback_branch_name: String,
    ) -> Result<()> {
        self.client
            .call_void(
                "Fs::git_init",
                &json!({
                    "abs_work_directory": path_arg(abs_work_directory),
                    "fallback_branch_name": fallback_branch_name,
                }),
            )
            .await
    }

    async fn git_clone(&self, abs_work_directory: &std::path::Path, repo_url: &str) -> Result<()> {
        self.client
            .call_void(
                "Fs::git_clone",
                &json!({
                    "abs_work_directory": path_arg(abs_work_directory),
                    "repo_url": repo_url,
                }),
            )
            .await
    }

    async fn git_config(
        &self,
        abs_work_directory: &std::path::Path,
        args: Vec<String>,
    ) -> Result<String> {
        self.client
            .call(
                "Fs::git_config",
                &json!({
                    "abs_work_directory": path_arg(abs_work_directory),
                    "args": args,
                }),
            )
            .await
    }

    async fn git_command(
        &self,
        _git_binary_path: &std::path::Path,
        abs_work_directory: &std::path::Path,
        args: Vec<String>,
    ) -> Result<String> {
        self.client
            .call(
                "Fs::git_worktree_query",
                &json!({
                    "abs_work_directory": path_arg(abs_work_directory),
                    "args": args,
                }),
            )
            .await
    }

    fn is_fake(&self) -> bool {
        false
    }

    async fn is_case_sensitive(&self) -> bool {
        self.client
            .call("Fs::is_case_sensitive", &json!({}))
            .await
            .unwrap_or(false)
    }

    fn subscribe_to_jobs(&self) -> JobEventReceiver {
        let (_, rx) = futures::channel::mpsc::unbounded::<JobEvent>();
        rx
    }

    fn original_path_for_trash_id(&self, _: TrashId) -> Option<std::path::PathBuf> {
        None
    }

    async fn restore(
        &self,
        item: TrashId,
    ) -> std::result::Result<std::path::PathBuf, TrashRestoreError> {
        let response: RestoreResponse = self
            .client
            .call("Fs::restore", &json!({ "trash_id": item.to_proto() }))
            .await
            .map_err(|error| TrashRestoreError::Unknown {
                description: error.to_string(),
            })?;

        if response.ok {
            return response.path.map(std::path::PathBuf::from).ok_or_else(|| {
                TrashRestoreError::Unknown {
                    description: "remote restore omitted the restored path".to_string(),
                }
            });
        }

        let path = response
            .path
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        match response.error.as_deref() {
            Some("not_found") => Err(TrashRestoreError::NotFound { path }),
            Some("collision") => Err(TrashRestoreError::Collision { path }),
            Some("already_restored") => Err(TrashRestoreError::AlreadyRestored),
            _ => Err(TrashRestoreError::Unknown {
                description: response
                    .description
                    .unwrap_or_else(|| "remote restore failed".to_string()),
            }),
        }
    }
}
