use std::time::{Duration, Instant};

use needy_api_proto::v1::{ClipboardRequest, ClipboardStatus};

use super::*;

struct FakeClipboard {
  types: Vec<String>,
  png: Option<Vec<u8>>,
  text: Option<Vec<u8>>,
}

impl ClipboardProvider for FakeClipboard {
  fn list_types(&self) -> Result<Vec<String>, String> {
    Ok(self.types.clone())
  }

  fn read(&self, mime_types: &[String], max_bytes: usize) -> Result<Option<(String, Vec<u8>)>, ReadError> {
    for mime in mime_types {
      let data = match mime.as_str() {
        "image/png" => self.png.as_ref(),
        "text/plain;charset=utf-8" | "text/plain" => self.text.as_ref(),
        _ => None,
      };
      if let Some(bytes) = data {
        if bytes.len() > max_bytes {
          return Err(ReadError::TooLarge);
        }
        return Ok(Some((mime.clone(), bytes.clone())));
      }
    }
    Ok(None)
  }
}

#[test]
fn gesture_scanner_detects_ctrl_v_encodings_and_ignores_bracketed_pastes() {
  let mut scanner = GestureScanner::default();
  assert!(!scanner.observe(b"hello"));
  assert!(scanner.observe(b"\x16"));
  assert!(scanner.observe(b"\x1b[118;5u"));
  assert!(scanner.observe(b"\x1b[118;5:1u"));
  assert!(scanner.observe(b"\x1b[118;5:2u"));
  // Kitty alternate keys and CapsLock / NumLock modifier bits.
  assert!(scanner.observe(b"\x1b[118:86;5u"));
  assert!(scanner.observe(b"\x1b[118::118;5u"));
  assert!(scanner.observe(b"\x1b[118;69u"));
  assert!(scanner.observe(b"\x1b[118;133u"));
  // Key release event (event == 3) and Alt+Ctrl+V must not arm the gesture.
  assert!(!scanner.observe(b"\x1b[118;5:3u"));
  assert!(!scanner.observe(b"\x1b[118;7u"));
  assert!(scanner.observe(b"\x1b[27;5;118~"));
  // Split across reads.
  assert!(!scanner.observe(b"\x1b[118;"));
  assert!(scanner.observe(b"5u"));
  // Literal 0x16 inside a bracketed paste does not arm a Ctrl+V gesture.
  assert!(!scanner.observe(b"\x1b[200~abc\x16def\x1b[201~"));
  assert!(scanner.observe(b"\x16"));
}

#[test]
fn clipboard_policy_enforces_gesture_window_mime_filter_and_size_limit() {
  let provider = FakeClipboard {
    types: vec!["image/png".into(), "text/plain;charset=utf-8".into()],
    png: Some(b"\x89PNG\r\n\x1a\n1234".to_vec()),
    text: Some(b"secret-password".to_vec()),
  };
  let now = Instant::now();
  let recent = Some(now - Duration::from_secs(1));
  let stale = Some(now - GESTURE_WINDOW - Duration::from_secs(1));

  let list_req = ClipboardRequest {
    id: 1,
    mime_types: Vec::new(),
    max_bytes: 0,
  };
  let png_req = ClipboardRequest {
    id: 2,
    mime_types: vec!["image/png".into()],
    max_bytes: 1024,
  };
  let text_req = ClipboardRequest {
    id: 3,
    mime_types: vec!["text/plain;charset=utf-8".into()],
    max_bytes: 1024,
  };

  // Disabled or missing/stale gesture is denied.
  assert_eq!(handle_request(ClipboardMode::Off, recent, now, &provider, &png_req).status(), ClipboardStatus::Denied);
  assert_eq!(handle_request(ClipboardMode::Images, None, now, &provider, &png_req).status(), ClipboardStatus::Denied);
  assert_eq!(handle_request(ClipboardMode::Images, stale, now, &provider, &png_req).status(), ClipboardStatus::Denied);

  // `Images` mode filters list_types to `image/*`, allows `image/png`, denies text.
  let listed = handle_request(ClipboardMode::Images, recent, now, &provider, &list_req);
  assert_eq!(listed.status(), ClipboardStatus::Ok);
  assert_eq!(listed.available_mime_types, vec!["image/png"]);

  let img = handle_request(ClipboardMode::Images, recent, now, &provider, &png_req);
  assert_eq!(img.status(), ClipboardStatus::Ok);
  assert_eq!(img.mime_type, "image/png");
  assert_eq!(img.data, b"\x89PNG\r\n\x1a\n1234");

  assert_eq!(handle_request(ClipboardMode::Images, recent, now, &provider, &text_req).status(), ClipboardStatus::Denied);

  // `All` mode permits text within the gesture window.
  let text = handle_request(ClipboardMode::All, recent, now, &provider, &text_req);
  assert_eq!(text.status(), ClipboardStatus::Ok);
  assert_eq!(text.data, b"secret-password");

  // Size limit enforcement.
  let tiny_req = ClipboardRequest {
    id: 4,
    mime_types: vec!["image/png".into()],
    max_bytes: 4,
  };
  assert_eq!(handle_request(ClipboardMode::Images, recent, now, &provider, &tiny_req).status(), ClipboardStatus::TooLarge);
}
