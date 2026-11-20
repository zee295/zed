use std::{
    path::Path,
    sync::{Arc, OnceLock},
};

use anyhow::{Result, anyhow};
use serde_json::json;
use wasm_rpc::RpcClient;

use gpui::{BackgroundExecutor, Task};
use http_client::HttpClient;

use crate::AssetKind;

static CLIENT: OnceLock<RpcClient> = OnceLock::new();

pub fn set_remote_client(client: RpcClient) {
    let _ = CLIENT.set(client);
}

fn client() -> Result<&'static RpcClient> {
    CLIENT
        .get()
        .ok_or_else(|| anyhow!("binary download server is not connected"))
}

#[derive(serde::Deserialize, serde::Serialize, Debug)]
pub struct GithubBinaryMetadata {
    pub metadata_version: u64,
    pub digest: Option<String>,
}

impl GithubBinaryMetadata {
    pub async fn read_from_file(metadata_path: &Path) -> Result<Self> {
        let content: String = client()?
            .call("Fs::load", &json!({"path": metadata_path}))
            .await?;
        Ok(serde_json::from_str(&content)?)
    }

    pub async fn write_to_file(&self, metadata_path: &Path) -> Result<()> {
        client()?
            .call_void(
                "Fs::atomic_write",
                &json!({
                    "path": metadata_path, "text": serde_json::to_string(self)?,
                }),
            )
            .await
    }
}

pub fn download_server_binary(
    executor: &BackgroundExecutor,
    _http_client: Arc<dyn HttpClient>,
    url: &str,
    digest: Option<&str>,
    destination_path: &Path,
    asset_kind: AssetKind,
) -> Task<Result<()>> {
    let url = url.to_owned();
    let digest = digest.map(ToOwned::to_owned);
    let destination_path = destination_path.to_owned();
    executor.spawn(async move {
        let kind = match asset_kind {
            AssetKind::TarGz => "tar.gz",
            AssetKind::TarBz2 => "tar.bz2",
            AssetKind::Gz => "gz",
            AssetKind::Zip => "zip",
        };
        client()?
            .call_void(
                "Binary::download",
                &json!({
                    "url": url, "digest": digest, "destination": destination_path, "kind": kind,
                }),
            )
            .await
    })
}

pub fn download_server_raw_binary(
    executor: &BackgroundExecutor,
    _http_client: Arc<dyn HttpClient>,
    url: &str,
    digest: Option<&str>,
    destination_path: &Path,
    binary_file_name: &str,
) -> Task<Result<()>> {
    let url = url.to_owned();
    let digest = digest.map(ToOwned::to_owned);
    let destination_path = destination_path.to_owned();
    let binary_file_name = binary_file_name.to_owned();
    executor.spawn(async move {
        client()?
            .call_void(
                "Binary::download",
                &json!({
                    "url": url, "digest": digest, "destination": destination_path,
                    "kind": "raw", "file_name": binary_file_name,
                }),
            )
            .await
    })
}
