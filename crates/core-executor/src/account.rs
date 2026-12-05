//! The profile's user in a container's account files, set up from the
//! host for both `linux-container` drivers: the executor's container runs
//! as the user from its start, and the actor's has a read-only root and an
//! init that may not mount, so neither can rewrite `/etc/passwd` itself.
//!
//! The image's `/etc/passwd`, `/etc/group` and `/etc/shadow` are read
//! through the engine from a container that is created and never started,
//! rewritten for the user ([`needy_common::account`]) into a host
//! directory, and bind-mounted read-only over the originals. `whoami`, `id`,
//! `getent passwd` and the `HOME` the engine sets from passwd then name the
//! profile's user, which owns the workspace on both sides.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use needy_common::account::{Account, FILES};

use crate::engine::{Engine, Error, models::ContainerCreateBody};

/// Maximum number of immutable image IDs whose raw `/etc/{passwd,group,shadow}`
/// files are retained in memory.
const ACCOUNT_CACHE_MAX_ENTRIES: usize = 64;

type CachedAccountFiles = Vec<Option<String>>;

fn account_cache() -> &'static Mutex<HashMap<String, CachedAccountFiles>> {
  static CACHE: OnceLock<Mutex<HashMap<String, CachedAccountFiles>>> = OnceLock::new();
  CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_get(image_id: &str) -> Option<CachedAccountFiles> {
  if image_id.is_empty() {
    return None;
  }
  needy_common::sync::lock(account_cache()).get(image_id).cloned()
}

fn cache_insert(image_id: String, files: CachedAccountFiles) {
  if image_id.is_empty() {
    return;
  }
  let mut cache = needy_common::sync::lock(account_cache());
  if cache.len() >= ACCOUNT_CACHE_MAX_ENTRIES && !cache.contains_key(&image_id) {
    // Simple bounded eviction: drop one entry when over cap.
    if let Some(oldest) = cache.keys().next().cloned() {
      cache.remove(&oldest);
    }
  }
  cache.insert(image_id, files);
}

/// Writes the account files of `image`, rewritten for `user`, into `dir`
/// and returns their binds (`SOURCE:/etc/NAME:ro`). `scratch` names the
/// container the files are read from, removed again before this returns. An
/// image without a file gets no bind for it; a missing image is pulled, as
/// `docker run` does.
pub async fn binds(engine: &dyn Engine, image: &str, scratch: &str, dir: &Path, user: &Account<'_>) -> Result<Vec<String>, Error> {
  binds_with_pull(engine, image, scratch, dir, user, true).await
}

/// Like [`binds`], for a locally loaded image (such as a materialized
/// `needy-snapshot:<digest>`) that must already exist in `engine` and must
/// never fall back to pulling from a remote registry.
pub async fn binds_local(engine: &dyn Engine, image: &str, scratch: &str, dir: &Path, user: &Account<'_>) -> Result<Vec<String>, Error> {
  binds_with_pull(engine, image, scratch, dir, user, false).await
}

async fn binds_with_pull(
  engine: &dyn Engine,
  image: &str,
  scratch: &str,
  dir: &Path,
  user: &Account<'_>,
  pull_if_missing: bool,
) -> Result<Vec<String>, Error> {
  // Fast path: `/etc/{passwd,group,shadow}` depend only on the immutable OCI
  // image ID. Reuse cached copies to avoid creating and deleting a scratch
  // container (6 Docker API calls) on every run.
  let mut image_id = engine.inspect_image(image).await.ok().flatten().map(|info| info.id).unwrap_or_default();

  let raw_files = if let Some(cached) = cache_get(&image_id) {
    cached
  } else {
    let body = ContainerCreateBody {
      image: Some(image.to_string()),
      // Never started; a command only satisfies an image without one.
      entrypoint: Some(vec!["/bin/true".into()]),
      cmd: Some(Vec::new()),
      ..Default::default()
    };
    // One left by an earlier daemon would block the name.
    engine.remove(scratch).await?;
    match engine.create(scratch, body.clone()).await {
      Err(e) if pull_if_missing && e.is_not_found() => {
        engine.pull(image).await?;
        image_id = engine.inspect_image(image).await.ok().flatten().map(|info| info.id).unwrap_or_default();
        engine.create(scratch, body).await?;
      }
      created => created?,
    }
    let read = read_files(engine, scratch).await;
    if let Err(e) = engine.remove(scratch).await {
      tracing::warn!("cannot remove {scratch}: {e}");
    }
    let files = read?;
    cache_insert(image_id, files.clone());
    files
  };

  let mut binds = Vec::new();
  for ((name, rewrite), text) in FILES.iter().zip(raw_files) {
    let Some(text) = text else {
      continue;
    };
    let source = dir.join(name);
    write(&source, &rewrite(&text, user), *name == "shadow")
      .map_err(|e| Error::Refused(format!("cannot write {}: {e}", source.display())))?;
    binds.push(format!("{}:/etc/{name}:ro", source.display()));
  }
  Ok(binds)
}

/// The text of each account file in the container `name`, or `None`.
async fn read_files(engine: &dyn Engine, name: &str) -> Result<Vec<Option<String>>, Error> {
  let mut files = Vec::new();
  for (file, _) in FILES {
    let path = format!("/etc/{file}");
    let text = match engine.download(name, &path).await? {
      Some(archive) => Some(first_file(&archive).map_err(|e| Error::Refused(format!("cannot read {path} from {name}: {e}")))?),
      None => None,
    };
    files.push(text);
  }
  Ok(files)
}

/// The content of the first entry of a tar `archive`: the engine archives
/// one file as one entry.
// Reference: https://github.com/moby/moby/blob/v28.5.1/api/swagger.yaml#L7869-L7905
// (`GET /containers/{id}/archive`: "a tar archive of a resource in the
// filesystem of container id").
fn first_file(archive: &[u8]) -> std::io::Result<String> {
  let mut archive = tar::Archive::new(archive);
  let mut entry = archive.entries()?.next().ok_or_else(|| std::io::Error::other("an empty archive"))??;
  let mut text = String::new();
  entry.read_to_string(&mut text)?;
  Ok(text)
}

/// Writes an account file the container reads: shadow 0640, the others
/// 0644, as in the image. The container's root reads shadow through its
/// `CAP_DAC_OVERRIDE`.
fn write(path: &Path, text: &str, secret: bool) -> std::io::Result<()> {
  if let Some(dir) = path.parent() {
    std::fs::create_dir_all(dir)?;
  }
  std::fs::write(path, text)?;
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(if secret { 0o640 } else { 0o644 }))?;
  }
  #[cfg(not(unix))]
  let _ = secret;
  Ok(())
}

#[cfg(test)]
#[path = "account_test.rs"]
mod tests;
