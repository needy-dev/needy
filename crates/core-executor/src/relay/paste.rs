//! Client-side drag-and-drop image paste interceptor: watches bracketed pastes
//! (`CSI 200 ~` … `CSI 201 ~`), detects pasted local image file path(s), and
//! returns them for staging via `ExecRequest::StageFile` before forwarding the
//! rewritten actor path(s).

use std::path::{Path, PathBuf};

/// Bracketed paste start/end markers (DEC private mode 2004).
// Source: https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-412/ctlseqs.txt#L1185
pub const PASTE_START: &[u8] = b"\x1b[200~";
pub const PASTE_END: &[u8] = b"\x1b[201~";

/// Maximum bracketed paste payload buffered while checking for local image
/// paths; larger or multi-line pastes flush immediately to pass-through.
pub const MAX_PASTE_BUFFER: usize = 4 * 1024;

/// Maximum local image file size eligible for automatic staging (20 MiB).
pub const MAX_STAGE_BYTES: usize = 20 * 1024 * 1024;

/// One action produced by [`PasteScanner::scan`].
#[derive(Debug, PartialEq, Eq)]
pub enum PasteAction {
  /// Forward raw stdin bytes directly to the remote process.
  Forward(Vec<u8>),
  /// A short, single-line bracketed paste finished; `content` is the bytes
  /// between `PASTE_START` and `PASTE_END`.
  PasteComplete(Vec<u8>),
}

/// Scans stdin chunks for short single-line bracketed pastes without holding
/// lone Escape bytes across reads.
#[derive(Default)]
pub struct PasteScanner {
  state: State,
}

#[derive(Default)]
enum State {
  #[default]
  Normal,
  /// Buffering bytes after `PASTE_START` until `PASTE_END` or fast-path flush.
  Buffering(Vec<u8>),
  /// Already flushed `PASTE_START` + early bytes; passing through until `PASTE_END`.
  PassThrough(Vec<u8>),
}

impl PasteScanner {
  pub fn scan(&mut self, input: &[u8]) -> Vec<PasteAction> {
    let mut actions = Vec::new();
    let mut forward = Vec::new();
    let mut i = 0;

    while i < input.len() {
      match &mut self.state {
        State::Normal => {
          if input[i..].starts_with(PASTE_START) {
            if !forward.is_empty() {
              actions.push(PasteAction::Forward(std::mem::take(&mut forward)));
            }
            i += PASTE_START.len();
            self.state = State::Buffering(Vec::new());
          } else {
            forward.push(input[i]);
            i += 1;
          }
        }
        State::Buffering(buf) => {
          buf.push(input[i]);
          i += 1;
          if buf.ends_with(PASTE_END) {
            let content_len = buf.len() - PASTE_END.len();
            let mut content = std::mem::take(buf);
            content.truncate(content_len);
            self.state = State::Normal;
            actions.push(PasteAction::PasteComplete(content));
          } else if matches!(buf.last(), Some(b'\n' | b'\r')) || buf.len() > MAX_PASTE_BUFFER {
            let mut flushed = Vec::with_capacity(PASTE_START.len() + buf.len());
            flushed.extend_from_slice(PASTE_START);
            flushed.extend_from_slice(buf);
            let keep = buf.len().saturating_sub(PASTE_END.len() - 1);
            let tail = buf[keep..].to_vec();
            self.state = State::PassThrough(tail);
            forward.extend_from_slice(&flushed);
          }
        }
        State::PassThrough(tail) => {
          let byte = input[i];
          i += 1;
          forward.push(byte);
          tail.push(byte);
          if tail.len() > PASTE_END.len() {
            tail.remove(0);
          }
          if tail.as_slice() == PASTE_END {
            self.state = State::Normal;
          }
        }
      }
    }

    if !forward.is_empty() {
      actions.push(PasteAction::Forward(forward));
    }
    actions
  }
}

/// One validated local image file ready to stage in the actor.
#[derive(Debug, PartialEq, Eq)]
pub struct LocalImage {
  pub path: PathBuf,
  pub filename: String,
  pub mime_type: &'static str,
  pub data: Vec<u8>,
}

/// Wraps `content` in bracketed paste markers.
pub fn bracketed(content: &[u8]) -> Vec<u8> {
  let mut out = Vec::with_capacity(PASTE_START.len() + content.len() + PASTE_END.len());
  out.extend_from_slice(PASTE_START);
  out.extend_from_slice(content);
  out.extend_from_slice(PASTE_END);
  out
}

/// Parses a short single-line bracketed paste payload. Returns `Some` only when
/// every shell-tokenized entry resolves to an existing local regular image
/// file within [`MAX_STAGE_BYTES`].
pub fn detect_local_images(raw: &[u8]) -> Option<Vec<LocalImage>> {
  let text = std::str::from_utf8(raw).ok()?.trim();
  if text.is_empty() {
    return None;
  }
  // TODO(paste-windows): a Windows terminal drops a path with backslashes
  // and double quotes, and POSIX shell words read each backslash as an
  // escape, so such a path never resolves and its paste passes through
  // unchanged. Staging from a Windows client is deferred, like its clipboard
  // reads (`TODO(clipboard-windows)`), until Windows terminal support lands.
  let tokens = shell_words::split(text).ok()?;
  if tokens.is_empty() {
    return None;
  }
  let mut images = Vec::with_capacity(tokens.len());
  for token in tokens {
    let path = PathBuf::from(&token);
    if !path.is_absolute() {
      return None;
    }
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() {
      return None;
    }
    let len = usize::try_from(meta.len()).ok()?;
    if len == 0 || len > MAX_STAGE_BYTES {
      return None;
    }
    image_mime_by_ext(&path)?;
    let data = std::fs::read(&path).ok()?;
    if data.is_empty() || data.len() > MAX_STAGE_BYTES {
      return None;
    }
    let mime_type = image_mime_by_magic(&data)?;
    let filename = path.file_name()?.to_string_lossy().into_owned();
    images.push(LocalImage {
      path,
      filename,
      mime_type,
      data,
    });
  }
  Some(images)
}

fn image_mime_by_ext(path: &Path) -> Option<&'static str> {
  let ext = path.extension()?.to_str()?.to_ascii_lowercase();
  match ext.as_str() {
    "png" => Some("image/png"),
    "jpg" | "jpeg" => Some("image/jpeg"),
    "gif" => Some("image/gif"),
    "webp" => Some("image/webp"),
    "bmp" => Some("image/bmp"),
    "tif" | "tiff" => Some("image/tiff"),
    "heic" | "heif" => Some("image/heic"),
    "avif" => Some("image/avif"),
    _ => None,
  }
}

/// Checks standard image file signatures (magic bytes) so non-image files with
/// a spoofed extension are not staged.
fn image_mime_by_magic(data: &[u8]) -> Option<&'static str> {
  if data.starts_with(b"\x89PNG\r\n\x1a\n") {
    return Some("image/png");
  }
  if data.starts_with(b"\xff\xd8\xff") {
    return Some("image/jpeg");
  }
  if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
    return Some("image/gif");
  }
  if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
    return Some("image/webp");
  }
  if data.starts_with(b"BM") {
    return Some("image/bmp");
  }
  if data.starts_with(b"II*\0") || data.starts_with(b"MM\0*") {
    return Some("image/tiff");
  }
  if data.len() >= 12 && &data[4..8] == b"ftyp" {
    let brand = &data[8..12];
    if matches!(brand, b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1") {
      return Some("image/heic");
    }
    if matches!(brand, b"avif" | b"avis") {
      return Some("image/avif");
    }
  }
  None
}

#[cfg(test)]
#[path = "paste_test.rs"]
mod tests;
