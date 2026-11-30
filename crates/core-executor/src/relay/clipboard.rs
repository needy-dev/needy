//! Client-side clipboard policy, `Ctrl+V` gesture gate, and OS clipboard
//! readers for the actor clipboard bridge.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use needy_api_proto::v1::{ClipboardRequest, ClipboardResponse, ClipboardStatus};

/// Maximum clipboard payload returned to an actor (20 MiB).
pub const MAX_CLIPBOARD_BYTES: usize = 20 * 1024 * 1024;

/// How long after a local `Ctrl+V` keystroke the client permits clipboard
/// reads from the actor. One `Ctrl+V` typically triggers `list_types` followed
/// by `read`, so the window stays open for both within this bound.
pub const GESTURE_WINDOW: Duration = Duration::from_secs(3);

/// Client clipboard bridge policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClipboardMode {
  /// Never answer clipboard requests from the actor.
  #[default]
  Off,
  /// Answer `image/*` requests within [`GESTURE_WINDOW`] of a local `Ctrl+V`.
  Images,
  /// Answer `image/*` and `text/*` requests within [`GESTURE_WINDOW`] of a
  /// local `Ctrl+V`.
  All,
}

impl ClipboardMode {
  pub fn enabled(self) -> bool {
    !matches!(self, Self::Off)
  }

  pub(crate) fn allows(self, mime: &str) -> bool {
    match self {
      Self::Off => false,
      Self::Images => mime.starts_with("image/"),
      Self::All => mime.starts_with("image/") || mime.starts_with("text/"),
    }
  }
}

/// Shared timestamp of the most recent local `Ctrl+V` paste gesture.
#[derive(Clone, Default)]
pub struct GestureClock(Arc<Mutex<Option<Instant>>>);

impl GestureClock {
  pub fn record(&self, at: Instant) {
    *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(at);
  }

  pub fn last(&self) -> Option<Instant> {
    *self.0.lock().unwrap_or_else(|p| p.into_inner())
  }
}

// Source: https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-412/ctlseqs.txt#L1185
// (bracketed paste) and https://github.com/kovidgoyal/kitty/blob/v0.50.0/docs/keyboard-protocol.rst?plain=1#L79-L130
// (`CSI 118 ; 5 u` for Ctrl+V, 'v' = 118).
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const CTRL_V_SEQUENCES: &[&[u8]] = &[b"\x16", b"\x1b[118;5u", b"\x1b[118;5:1u", b"\x1b[27;5;118~"];

/// Watches forwarded stdin bytes for local `Ctrl+V` keystrokes outside
/// bracketed pastes.
#[derive(Default)]
pub struct GestureScanner {
  in_paste: bool,
  tail: Vec<u8>,
}

impl GestureScanner {
  /// Scans `bytes` and returns `true` if a `Ctrl+V` keystroke occurred outside
  /// a bracketed paste.
  pub fn observe(&mut self, bytes: &[u8]) -> bool {
    let mut saw_ctrl_v = false;
    for &byte in bytes {
      self.tail.push(byte);
      if self.tail.len() > 16 {
        self.tail.remove(0);
      }
      if self.in_paste {
        if self.tail.ends_with(PASTE_END) {
          self.in_paste = false;
        }
        continue;
      }
      if self.tail.ends_with(PASTE_START) {
        self.in_paste = true;
        continue;
      }
      if CTRL_V_SEQUENCES.iter().any(|seq| self.tail.ends_with(seq)) {
        saw_ctrl_v = true;
      }
    }
    saw_ctrl_v
  }
}

/// Result of reading a single MIME type from the local OS clipboard.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
  TooLarge,
  Failed(String),
}

/// OS boundary for reading the client's local clipboard.
pub trait ClipboardProvider: Send + Sync {
  fn list_types(&self) -> Result<Vec<String>, String>;
  fn read(&self, mime_types: &[String], max_bytes: usize) -> Result<Option<(String, Vec<u8>)>, ReadError>;
}

/// Evaluates policy and gesture gate, then fulfills `request` via `provider`.
pub fn handle_request(
  mode: ClipboardMode,
  last_gesture: Option<Instant>,
  now: Instant,
  provider: &dyn ClipboardProvider,
  request: &ClipboardRequest,
) -> ClipboardResponse {
  if mode == ClipboardMode::Off {
    return status_response(request.id, ClipboardStatus::Denied, "clipboard bridge is disabled");
  }
  if last_gesture.is_none_or(|t| now.saturating_duration_since(t) > GESTURE_WINDOW) {
    return status_response(request.id, ClipboardStatus::Denied, "clipboard read requires a recent Ctrl+V paste gesture");
  }

  if request.mime_types.is_empty() {
    return match provider.list_types() {
      Ok(types) => {
        let filtered: Vec<String> = types.into_iter().filter(|m| mode.allows(m)).collect();
        if filtered.is_empty() {
          status_response(request.id, ClipboardStatus::Empty, "no allowed content in clipboard")
        } else {
          ClipboardResponse {
            id: request.id,
            status: ClipboardStatus::Ok.into(),
            available_mime_types: filtered,
            mime_type: String::new(),
            data: Vec::new(),
            error: String::new(),
          }
        }
      }
      Err(err) => status_response(request.id, ClipboardStatus::Error, &err),
    };
  }

  let allowed: Vec<String> = request.mime_types.iter().filter(|m| mode.allows(m)).cloned().collect();
  if allowed.is_empty() {
    return status_response(request.id, ClipboardStatus::Denied, "requested MIME type is not allowed by clipboard policy");
  }
  let cap = if request.max_bytes == 0 {
    MAX_CLIPBOARD_BYTES
  } else {
    (request.max_bytes as usize).min(MAX_CLIPBOARD_BYTES)
  };
  match provider.read(&allowed, cap) {
    Ok(Some((mime_type, data))) => {
      if data.len() > cap {
        return status_response(request.id, ClipboardStatus::TooLarge, "clipboard content exceeds size limit");
      }
      ClipboardResponse {
        id: request.id,
        status: ClipboardStatus::Ok.into(),
        available_mime_types: vec![mime_type.clone()],
        mime_type,
        data,
        error: String::new(),
      }
    }
    Ok(None) => status_response(request.id, ClipboardStatus::Empty, "no matching content in clipboard"),
    Err(ReadError::TooLarge) => status_response(request.id, ClipboardStatus::TooLarge, "clipboard content exceeds size limit"),
    Err(ReadError::Failed(err)) => status_response(request.id, ClipboardStatus::Error, &err),
  }
}

fn status_response(id: u64, status: ClipboardStatus, error: &str) -> ClipboardResponse {
  ClipboardResponse {
    id,
    status: status.into(),
    available_mime_types: Vec::new(),
    mime_type: String::new(),
    data: Vec::new(),
    error: error.into(),
  }
}

/// Default OS clipboard reader for the current platform.
pub struct SystemClipboard;

#[cfg(target_os = "macos")]
impl ClipboardProvider for SystemClipboard {
  fn list_types(&self) -> Result<Vec<String>, String> {
    macos::list_types()
  }

  fn read(&self, mime_types: &[String], max_bytes: usize) -> Result<Option<(String, Vec<u8>)>, ReadError> {
    macos::read(mime_types, max_bytes)
  }
}

#[cfg(target_os = "linux")]
impl ClipboardProvider for SystemClipboard {
  fn list_types(&self) -> Result<Vec<String>, String> {
    linux::list_types()
  }

  fn read(&self, mime_types: &[String], max_bytes: usize) -> Result<Option<(String, Vec<u8>)>, ReadError> {
    linux::read(mime_types, max_bytes)
  }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl ClipboardProvider for SystemClipboard {
  // TODO(clipboard-windows): Windows clipboard reader is deferred until
  // Windows client terminals are supported (see `terminal::interactive`).
  fn list_types(&self) -> Result<Vec<String>, String> {
    Ok(Vec::new())
  }

  fn read(&self, _mime_types: &[String], _max_bytes: usize) -> Result<Option<(String, Vec<u8>)>, ReadError> {
    Ok(None)
  }
}

#[cfg(target_os = "macos")]
mod macos {
  use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardTypePNG, NSPasteboardTypeString, NSPasteboardTypeTIFF,
  };
  use objc2_foundation::NSDictionary;

  use super::ReadError;

  pub(super) fn list_types() -> Result<Vec<String>, String> {
    let pasteboard = NSPasteboard::generalPasteboard();
    let Some(types) = pasteboard.types() else {
      return Ok(Vec::new());
    };
    let mut has_png = false;
    let mut has_text = false;
    // SAFETY: `NSPasteboardType*` are immutable AppKit framework constants.
    let (png_type, tiff_type, string_type) = unsafe { (NSPasteboardTypePNG, NSPasteboardTypeTIFF, NSPasteboardTypeString) };
    let png_name = png_type.to_string();
    let tiff_name = tiff_type.to_string();
    let string_name = string_type.to_string();
    for i in 0..types.count() {
      let s = types.objectAtIndex(i).to_string();
      if s == png_name || s == tiff_name {
        has_png = true;
      } else if s == string_name {
        has_text = true;
      }
    }
    let mut result = Vec::new();
    if has_png {
      result.push("image/png".into());
    }
    if has_text {
      result.push("text/plain;charset=utf-8".into());
    }
    Ok(result)
  }

  pub(super) fn read(mime_types: &[String], max_bytes: usize) -> Result<Option<(String, Vec<u8>)>, ReadError> {
    let pasteboard = NSPasteboard::generalPasteboard();
    // SAFETY: `NSPasteboardType*` are immutable AppKit framework constants.
    let (png_type, tiff_type, string_type) = unsafe { (NSPasteboardTypePNG, NSPasteboardTypeTIFF, NSPasteboardTypeString) };
    for mime in mime_types {
      match mime.as_str() {
        "image/png" => {
          if let Some(data) = pasteboard.dataForType(png_type) {
            let bytes = data.to_vec();
            if bytes.len() > max_bytes {
              return Err(ReadError::TooLarge);
            }
            return Ok(Some(("image/png".into(), bytes)));
          }
          if let Some(tiff) = pasteboard.dataForType(tiff_type)
            && let Some(rep) = NSBitmapImageRep::imageRepWithData(&tiff)
          {
            let props = NSDictionary::new();
            // SAFETY: `NSDictionary::new()` is an empty properties dictionary
            // accepted by `representationUsingType:properties:`.
            if let Some(png) = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &props) } {
              let bytes = png.to_vec();
              if bytes.len() > max_bytes {
                return Err(ReadError::TooLarge);
              }
              return Ok(Some(("image/png".into(), bytes)));
            }
          }
        }
        "text/plain;charset=utf-8" | "text/plain" => {
          if let Some(text) = pasteboard.stringForType(string_type) {
            let bytes = text.to_string().into_bytes();
            if bytes.len() > max_bytes {
              return Err(ReadError::TooLarge);
            }
            return Ok(Some((mime.clone(), bytes)));
          }
        }
        _ => {}
      }
    }
    Ok(None)
  }
}

#[cfg(target_os = "linux")]
mod linux {
  use std::process::Command;

  use super::ReadError;

  // NOTICE: Linux clients shell out to `wl-paste` / `xclip` rather than
  // linking X11/Wayland C libraries so static musl builds stay portable.
  enum Backend {
    Wayland,
    X11,
  }

  fn detect() -> Option<Backend> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
      return Some(Backend::Wayland);
    }
    if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
      return Some(Backend::X11);
    }
    None
  }

  pub(super) fn list_types() -> Result<Vec<String>, String> {
    let Some(backend) = detect() else {
      return Ok(Vec::new());
    };
    let output = match backend {
      Backend::Wayland => Command::new("wl-paste").arg("--list-types").output(),
      Backend::X11 => Command::new("xclip").args(["-selection", "clipboard", "-t", "TARGETS", "-o"]).output(),
    };
    let output = match output {
      Ok(output) if output.status.success() => output,
      Ok(_) => return Ok(Vec::new()),
      Err(e) => return Err(format!("cannot run clipboard tool: {e}")),
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let mut types = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
      if line == "UTF8_STRING" {
        if !types.iter().any(|t| t == "text/plain;charset=utf-8") {
          types.push("text/plain;charset=utf-8".into());
        }
      } else if line.contains('/') && !types.iter().any(|t| t == line) {
        types.push(line.to_string());
      }
    }
    Ok(types)
  }

  pub(super) fn read(mime_types: &[String], max_bytes: usize) -> Result<Option<(String, Vec<u8>)>, ReadError> {
    let Some(backend) = detect() else {
      return Ok(None);
    };
    for mime in mime_types {
      let output = match backend {
        Backend::Wayland => Command::new("wl-paste").args(["--no-newline", "--type", mime]).output(),
        Backend::X11 => Command::new("xclip").args(["-selection", "clipboard", "-t", mime, "-o"]).output(),
      };
      let output = match output {
        Ok(output) if output.status.success() => output,
        Ok(_) => continue,
        Err(e) => return Err(ReadError::Failed(format!("cannot run clipboard tool: {e}"))),
      };
      if output.stdout.len() > max_bytes {
        return Err(ReadError::TooLarge);
      }
      if !output.stdout.is_empty() {
        return Ok(Some((mime.clone(), output.stdout)));
      }
    }
    Ok(None)
  }
}

#[cfg(test)]
#[path = "clipboard_test.rs"]
mod tests;
