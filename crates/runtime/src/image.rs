//! Images in containerd: lookup and pull.

use anyhow::{Context, Result};
use containerd_client::{
    services::v1::{
        GetImageRequest, ReadContentRequest, TransferRequest,
        content_client::ContentClient,
        images_client::ImagesClient,
        snapshots::{StatSnapshotRequest, snapshots_client::SnapshotsClient},
        transfer_client::TransferClient,
    },
    to_any,
    types::{
        Platform,
        transfer::{ImageStore, OciRegistry, RegistryResolver, UnpackConfiguration},
    },
};
use oci_spec::{
    distribution::Reference,
    image::{Arch, Config, Descriptor, ImageConfiguration, ImageIndex, ImageManifest, Os},
};
use sha2::{Digest, Sha256};
use tonic::{Code, transport::Channel};

use crate::{SNAPSHOTTER, found, request};

pub(crate) struct Image {
    pub name: String,
    pub digest: String,
    /// The snapshot of its topmost layer.
    pub snapshot: String,
    pub config: Config,
}

/// The full name containerd stores an image under: busybox is
/// docker.io/library/busybox:latest, and a digest replaces a tag.
pub(crate) fn full_name(image: &str) -> Result<String> {
    let name: Reference = image.parse().with_context(|| format!("image {image:?}"))?;
    Ok(match name.digest() {
        Some(digest) => name.clone_with_digest(digest.to_owned()).whole(),
        None => name.whole(),
    })
}

/// Loads an image by its full name; `None` unless all of it is there, which an
/// interrupted pull does not leave.
pub(crate) async fn load(channel: &Channel, name: &str) -> Result<Option<Image>> {
    let request = request(GetImageRequest { name: name.to_owned() });
    let image = found(ImagesClient::new(channel.clone()).get(request).await)?;
    let Some(target) = image.and_then(|i| i.into_inner().image).and_then(|i| i.target) else { return Ok(None) };

    let Some(mut manifest) = read(channel, &target.digest).await? else { return Ok(None) };
    if target.media_type.contains("image.index") || target.media_type.contains("manifest.list") {
        let index = ImageIndex::from_reader(manifest.as_slice())?;
        let own = index.manifests().iter().find(|m| runs_here(m));
        let own = own.with_context(|| format!("image {name} is not available for {}", Arch::default()))?;
        match read(channel, own.digest().as_ref()).await? {
            Some(own) => manifest = own,
            None => return Ok(None),
        }
    }
    let manifest = ImageManifest::from_reader(manifest.as_slice())?;
    let Some(config) = read(channel, manifest.config().digest().as_ref()).await? else { return Ok(None) };
    let config = ImageConfiguration::from_reader(config.as_slice())?;

    let snapshot = chain_id(config.rootfs().diff_ids());
    let stat = StatSnapshotRequest { snapshotter: SNAPSHOTTER.into(), key: snapshot.clone() };
    if found(SnapshotsClient::new(channel.clone()).stat(crate::request(stat)).await)?.is_none() {
        return Ok(None);
    }
    let config = config.config().clone().unwrap_or_default();
    Ok(Some(Image { name: name.to_owned(), digest: target.digest, snapshot, config }))
}

/// Has containerd fetch and unpack an image.
pub(crate) async fn pull(channel: &Channel, name: &str) -> Result<()> {
    let platform =
        Platform { os: Os::Linux.to_string(), architecture: Arch::default().to_string(), ..Default::default() };
    let source = OciRegistry { reference: name.to_owned(), resolver: Some(RegistryResolver::default()) };
    let destination = ImageStore {
        name: name.to_owned(),
        platforms: vec![platform.clone()],
        unpacks: vec![UnpackConfiguration { platform: Some(platform), snapshotter: SNAPSHOTTER.into() }],
        ..Default::default()
    };
    let transfer =
        TransferRequest { source: Some(to_any(&source)), destination: Some(to_any(&destination)), options: None };
    match TransferClient::new(channel.clone()).transfer(request(transfer)).await {
        Err(e) if e.code() == Code::Unimplemented => Err(e).context("containerd 1.7 or newer is needed"),
        done => done.map(drop).map_err(Into::into),
    }
}

/// Reads a small blob; `None` if it is missing.
async fn read(channel: &Channel, digest: &str) -> Result<Option<Vec<u8>>> {
    let request = request(ReadContentRequest { digest: digest.to_owned(), ..Default::default() });
    let mut client = ContentClient::new(channel.clone());
    let read = async {
        let mut chunks = client.read(request).await?.into_inner();
        let mut blob = Vec::new();
        while let Some(chunk) = chunks.message().await? {
            blob.extend(chunk.data);
        }
        Ok(blob)
    };
    Ok(found(read.await)?)
}

fn runs_here(manifest: &Descriptor) -> bool {
    let Some(platform) = manifest.platform() else { return true };
    let baseline = match platform.architecture() {
        Arch::ARM64 => "v8",
        _ => "v1",
    };
    *platform.os() == Os::Linux
        && *platform.architecture() == Arch::default()
        && platform.variant().as_ref().is_none_or(|v| v == baseline)
}

/// The name containerd gives the snapshot of a stack of layers.
fn chain_id(layers: &[String]) -> String {
    let mut layers = layers.iter();
    let first = layers.next().cloned().unwrap_or_default();
    layers.fold(first, |chain, layer| format!("sha256:{:x}", Sha256::digest(format!("{chain} {layer}"))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_names() {
        let digest = format!("sha256:{}", "a".repeat(64));
        for (image, want) in [
            ("busybox".to_owned(), Some("docker.io/library/busybox:latest".to_owned())),
            ("busybox:1.37".into(), Some("docker.io/library/busybox:1.37".into())),
            ("index.docker.io/me/app:1".into(), Some("docker.io/me/app:1".into())),
            ("localhost:5000/app".into(), Some("localhost:5000/app:latest".into())),
            (format!("ghcr.io/me/app@{digest}"), Some(format!("ghcr.io/me/app@{digest}"))),
            (format!("ghcr.io/me/app:1@{digest}"), Some(format!("ghcr.io/me/app@{digest}"))),
            ("Not An Image".into(), None),
            (String::new(), None),
        ] {
            assert_eq!(full_name(&image).ok(), want, "{image}");
        }
    }

    #[test]
    fn chain_ids() {
        // From the image spec's definition: ChainID(a, b) = digest(a + " " + b).
        let layers = ["sha256:a".to_owned(), "sha256:b".to_owned(), "sha256:c".to_owned()];
        let two = format!("sha256:{:x}", Sha256::digest("sha256:a sha256:b"));
        let three = format!("sha256:{:x}", Sha256::digest(format!("{two} sha256:c")));
        for (count, want) in [(0, String::new()), (1, layers[0].clone()), (2, two), (3, three)] {
            assert_eq!(chain_id(&layers[..count]), want);
        }
    }
}
