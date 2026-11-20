mod releases;

pub use releases::{
    AssetKind, GitHubLspBinaryVersion, GithubRelease, GithubReleaseAsset, build_asset_url,
    get_release_by_tag_name, latest_github_release,
};

#[cfg(not(target_family = "wasm"))]
mod download;
#[cfg(not(target_family = "wasm"))]
pub use download::*;

#[cfg(target_family = "wasm")]
mod download_wasm;
#[cfg(target_family = "wasm")]
pub use download_wasm::*;
