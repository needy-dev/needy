use super::*;

#[test]
fn scanner_completes_short_single_line_paste_and_flushes_multiline_or_large_pastes() {
  let mut scanner = PasteScanner::default();

  // Lone Escape is never held across reads.
  assert_eq!(scanner.scan(b"\x1b"), vec![PasteAction::Forward(b"\x1b".to_vec())]);

  // Single-line bracketed paste split across two reads.
  assert_eq!(scanner.scan(b"hi\x1b[200~/tmp/a"), vec![PasteAction::Forward(b"hi".to_vec())]);
  assert_eq!(
    scanner.scan(b".png\x1b[201~ok"),
    vec![
      PasteAction::PasteComplete(b"/tmp/a.png".to_vec()),
      PasteAction::Forward(b"ok".to_vec())
    ]
  );

  // Multi-line paste flushes immediately to pass-through and returns to normal after PASTE_END.
  let actions = scanner.scan(b"\x1b[200~line1\nline2\x1b[201~after");
  let combined: Vec<u8> = actions
    .into_iter()
    .flat_map(|a| match a {
      PasteAction::Forward(b) => b,
      PasteAction::PasteComplete(_) => panic!("multi-line paste must not buffer"),
    })
    .collect();
  assert_eq!(combined, b"\x1b[200~line1\nline2\x1b[201~after");

  // Paste exceeding MAX_PASTE_BUFFER flushes immediately.
  let big = vec![b'x'; MAX_PASTE_BUFFER + 10];
  let mut big_paste = PASTE_START.to_vec();
  big_paste.extend_from_slice(&big);
  big_paste.extend_from_slice(PASTE_END);
  let actions = scanner.scan(&big_paste);
  assert!(actions.iter().all(|a| matches!(a, PasteAction::Forward(_))));
}

// Ghostty's dropped paths are POSIX shell words. On Windows the test's own
// paths hold backslashes, which `shell_words` reads as escapes, so the test
// runs where such paths are dropped: see `TODO(paste-windows)` in `paste.rs`.
#[cfg(unix)]
#[test]
fn detects_ghostty_escaped_and_quoted_local_images_and_rejects_non_images() {
  let dir = tempfile::tempdir().unwrap();
  let png = dir.path().join("Screen Shot 1.png");
  let jpg = dir.path().join("photo.jpg");
  let fake_png = dir.path().join("fake.png");
  let txt = dir.path().join("notes.txt");

  let png_bytes = b"\x89PNG\r\n\x1a\nfake-body";
  let jpg_bytes = b"\xff\xd8\xff\xe0fake-jpeg";
  std::fs::write(&png, png_bytes).unwrap();
  std::fs::write(&jpg, jpg_bytes).unwrap();
  std::fs::write(&fake_png, b"not actually a png").unwrap();
  std::fs::write(&txt, b"plain text").unwrap();

  // Ghostty-style backslash-escaped space path.
  let escaped = png.display().to_string().replace(' ', "\\ ");
  let found = detect_local_images(format!("{escaped} ").as_bytes()).unwrap();
  assert_eq!(found.len(), 1);
  assert_eq!(found[0].filename, "Screen Shot 1.png");
  assert_eq!(found[0].mime_type, "image/png");
  assert_eq!(found[0].data, png_bytes);

  // Single-quoted + multi-file drop.
  let multi = format!("'{}' '{}'", png.display(), jpg.display());
  let found = detect_local_images(multi.as_bytes()).unwrap();
  assert_eq!(found.len(), 2);
  assert_eq!(found[1].mime_type, "image/jpeg");

  // Rejects spoofed magic bytes, non-image extensions, directories, relative paths, and plain text.
  assert!(detect_local_images(fake_png.display().to_string().as_bytes()).is_none());
  assert!(detect_local_images(txt.display().to_string().as_bytes()).is_none());
  assert!(detect_local_images(dir.path().display().to_string().as_bytes()).is_none());
  assert!(detect_local_images(b"relative/image.png").is_none());
  assert!(detect_local_images(b"https://example.com/a.png").is_none());
  assert!(detect_local_images(b"/nonexistent/path/image.png").is_none());
}
