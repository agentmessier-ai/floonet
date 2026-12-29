//! Images sent with a message, kept on disk for the recipient to open.
//!
//! A message stays text in the mailbox, and the terminal still sees only the
//! control string. An image is written under `~/.teleport/attachments/`, one
//! directory per message (0700, files 0600), and the message body names the
//! absolute paths, which the receiving agent opens with its own file tool.
//!
//! Only images, recognised by their bytes rather than by the type the sender
//! names, and only the formats an agent can read (Claude Code's Read tool
//! takes JPEG, PNG, GIF and WebP). Files are removed after `KEEP`.

use anyhow::{bail, Context, Result};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MAX_IMAGES: usize = 4;
/// Per image, decoded. Above what an agent can take in one image anyway.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
/// How long an attachment stays on disk after it was sent.
pub const KEEP: Duration = Duration::from_secs(14 * 24 * 3600);

/// One image as the sender gave it.
pub struct Image {
    pub name: Option<String>,
    pub mime: String,
    pub bytes: Vec<u8>,
}

pub fn dir() -> PathBuf {
    tp_db::teleport_dir().join("attachments")
}

/// The extension for an image whose bytes are what its stated type says.
fn extension(mime: &str, bytes: &[u8]) -> Result<&'static str> {
    let (ext, ok) = match mime {
        "image/jpeg" => ("jpg", bytes.starts_with(&[0xFF, 0xD8, 0xFF])),
        "image/png" => ("png", bytes.starts_with(b"\x89PNG\r\n\x1a\n")),
        "image/gif" => ("gif", bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")),
        "image/webp" => (
            "webp",
            bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        ),
        "image/heic" | "image/heif" => bail!(
            "{mime} cannot be opened by the receiving agent: convert it to image/jpeg before sending"
        ),
        other => bail!("{other:?} is not accepted: send image/jpeg, image/png, image/gif or image/webp"),
    };
    if !ok {
        bail!("the data is not a {mime} image");
    }
    Ok(ext)
}

/// A name that is safe as part of one file name, or `image`.
fn stem(name: Option<&str>) -> String {
    let base = name
        .and_then(|n| Path::new(n).file_stem())
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let clean: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(48)
        .collect();
    if clean.trim_matches('_').is_empty() {
        "image".to_string()
    } else {
        clean
    }
}

/// Check every image, then write them all under `root`. Nothing is written
/// when any one is refused. Returns the absolute paths, in order.
pub fn store_in(root: &Path, images: &[Image]) -> Result<Vec<PathBuf>> {
    if images.len() > MAX_IMAGES {
        bail!("{} images; at most {MAX_IMAGES} per message", images.len());
    }
    let mut checked = Vec::with_capacity(images.len());
    for (i, img) in images.iter().enumerate() {
        if img.bytes.len() > MAX_IMAGE_BYTES {
            bail!(
                "image {} is {} bytes; at most {MAX_IMAGE_BYTES} each — scale it down before sending",
                i + 1,
                img.bytes.len()
            );
        }
        let ext = extension(&img.mime, &img.bytes).with_context(|| format!("image {}", i + 1))?;
        checked.push((
            format!("{}-{}.{ext}", i + 1, stem(img.name.as_deref())),
            &img.bytes,
        ));
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(root)?;
    let here = root.join(uuid::Uuid::new_v4().to_string());
    builder.create(&here)?;
    let mut paths = Vec::new();
    for (file, bytes) in checked {
        let path = here.join(file);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("create {}", path.display()))?;
        f.write_all(bytes)?;
        paths.push(path);
    }
    Ok(paths)
}

pub fn store(images: &[Image]) -> Result<Vec<PathBuf>> {
    store_in(&dir(), images)
}

/// Remove the directory a `store` call wrote, for a message that was then not
/// sent.
pub fn discard(paths: &[PathBuf]) {
    if let Some(d) = paths.first().and_then(|p| p.parent()) {
        let _ = std::fs::remove_dir_all(d);
    }
}

/// Remove message directories older than `keep`. Returns how many.
pub fn prune_in(root: &Path, keep: Duration) -> Result<usize> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Ok(0);
    };
    let mut removed = 0;
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > keep);
        if old && e.path().is_dir() {
            std::fs::remove_dir_all(e.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

pub fn prune() -> Result<usize> {
    prune_in(&dir(), KEEP)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn png() -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
        b.extend_from_slice(&[0; 16]);
        b
    }

    fn img(name: Option<&str>, mime: &str, bytes: Vec<u8>) -> Image {
        Image {
            name: name.map(str::to_string),
            mime: mime.to_string(),
            bytes,
        }
    }

    #[test]
    fn an_image_is_written_owner_only_under_a_safe_name() {
        let root = tempfile::tempdir().unwrap();
        let paths = store_in(
            root.path(),
            &[img(Some("../../etc/passwd shot.png"), "image/png", png())],
        )
        .unwrap();
        assert_eq!(paths.len(), 1);
        let p = &paths[0];
        assert!(p.starts_with(root.path()), "{p:?}");
        assert_eq!(p.file_name().unwrap(), "1-passwd_shot.png");
        assert_eq!(std::fs::read(p).unwrap(), png());
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(p), 0o600);
        assert_eq!(mode(p.parent().unwrap()), 0o700);
    }

    #[test]
    fn the_bytes_must_be_the_image_the_type_names() {
        let root = tempfile::tempdir().unwrap();
        let e = store_in(root.path(), &[img(None, "image/jpeg", png())]).unwrap_err();
        assert!(format!("{e:#}").contains("not a image/jpeg"), "{e:#}");
        let e = store_in(
            root.path(),
            &[img(None, "text/x-shellscript", b"#!/bin/sh".to_vec())],
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("not accepted"), "{e:#}");
        let e = store_in(root.path(), &[img(None, "image/heic", vec![0; 16])]).unwrap_err();
        assert!(
            format!("{e:#}").contains("convert it to image/jpeg"),
            "{e:#}"
        );
    }

    #[test]
    fn one_refused_image_writes_nothing() {
        let root = tempfile::tempdir().unwrap();
        let big = vec![0u8; MAX_IMAGE_BYTES + 1];
        assert!(store_in(
            root.path(),
            &[img(None, "image/png", png()), img(None, "image/png", big)]
        )
        .is_err());
        assert!(!root.path().exists() || std::fs::read_dir(root.path()).unwrap().next().is_none());
        let five: Vec<Image> = (0..5).map(|_| img(None, "image/png", png())).collect();
        assert!(store_in(root.path(), &five).is_err());
    }

    #[test]
    fn old_message_directories_are_pruned_and_new_ones_kept() {
        let root = tempfile::tempdir().unwrap();
        store_in(root.path(), &[img(None, "image/png", png())]).unwrap();
        assert_eq!(prune_in(root.path(), KEEP).unwrap(), 0);
        assert_eq!(prune_in(root.path(), Duration::ZERO).unwrap(), 1);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
