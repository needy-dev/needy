//! Rex OSC 7577 (Program Resume Protocol) emitter for interactive `needy` attachments.
//!
//! Reference: <https://www.superlogical.com/rex/docs/build/program-resume>

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use sha2::{Digest as _, Sha256};

/// Environment variable set by an OSC 7577-capable terminal (such as Rex).
const TOKEN_ENV: &str = "OSC7577_TOKEN";

/// Minimum accepted token length in bytes per OSC 7577.
const MIN_TOKEN_LEN: usize = 22;

/// Maximum accepted token length in bytes per OSC 7577.
const MAX_TOKEN_LEN: usize = 64;

/// Stateful OSC 7577 emitter bound to the current process and terminal token.
///
/// Inactive (no-op) when stdout is not an interactive TTY or `OSC7577_TOKEN` is
/// absent or invalid.
pub(crate) struct Reporter {
  token: Option<String>,
  pid: u32,
  last_time: u64,
}

impl Reporter {
  /// Creates a reporter from `OSC7577_TOKEN` when `tty` is `true`.
  pub(crate) fn from_env(tty: bool) -> Self {
    let token = if tty {
      std::env::var(TOKEN_ENV).ok().filter(|t| is_valid_token(t))
    } else {
      None
    };
    Self::new(token, std::process::id())
  }

  fn new(token: Option<String>, pid: u32) -> Self {
    Self {
      token: token.filter(|t| is_valid_token(t)),
      pid,
      last_time: 0,
    }
  }

  /// Emits an OSC 7577 resume report to stdout when active and `argv` is valid.
  pub(crate) fn report(&mut self, argv: &[String], cwd: Option<&Path>) {
    if let Some(seq) = self.format_report(argv, cwd, now_secs()) {
      write_sequence(&seq);
    }
  }

  /// Emits an OSC 7577 `clear=1` sequence to stdout when active.
  pub(crate) fn clear(&mut self) {
    if let Some(seq) = self.format_clear(now_secs()) {
      write_sequence(&seq);
    }
  }

  fn next_time(&mut self, now_secs: u64) -> u64 {
    let ts = now_secs.max(self.last_time);
    self.last_time = ts;
    ts
  }

  /// Formats an OSC 7577 resume report sequence without performing I/O.
  ///
  /// Returns `None` when inactive, when `argv` is empty, or when `argv[0]` is
  /// `"env"` (which Rex rejects as a wrapper command).
  fn format_report(&mut self, argv: &[String], cwd: Option<&Path>, now_secs: u64) -> Option<String> {
    if self.token.is_none() || argv.is_empty() || argv[0] == "env" {
      return None;
    }
    let ts = self.next_time(now_secs);
    let token = self.token.as_deref()?;
    let mut body = format!("pid={}:time={ts}:argv=", self.pid);
    for (idx, arg) in argv.iter().enumerate() {
      if idx > 0 {
        body.push(',');
      }
      body.push_str(&STANDARD.encode(arg.as_bytes()));
    }
    if let Some(path) = cwd.filter(|p| p.is_absolute()).and_then(|p| p.to_str()) {
      body.push_str(":cwd=");
      body.push_str(&STANDARD.encode(path.as_bytes()));
    }
    let mac = sha256_mac(&body, token);
    Some(format!("\x1b]7577;{body}:mac={mac}\x1b\\"))
  }

  /// Formats an OSC 7577 `clear=1` sequence without performing I/O.
  fn format_clear(&mut self, now_secs: u64) -> Option<String> {
    self.token.as_ref()?;
    let ts = self.next_time(now_secs);
    let token = self.token.as_deref()?;
    let body = format!("pid={}:time={ts}:clear=1", self.pid);
    let mac = sha256_mac(&body, token);
    Some(format!("\x1b]7577;{body}:mac={mac}\x1b\\"))
  }
}

/// Validates an `OSC7577_TOKEN`: 22–64 bytes of `[A-Za-z0-9_-]`.
///
/// Reference: <https://www.superlogical.com/rex/docs/build/program-resume>
fn is_valid_token(token: &str) -> bool {
  (MIN_TOKEN_LEN..=MAX_TOKEN_LEN).contains(&token.len()) && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Computes the OSC 7577 MAC: plain SHA-256 (not HMAC) of `<body>:<token>` as
/// 64 lowercase hexadecimal characters.
///
/// Reference: <https://www.superlogical.com/rex/docs/build/program-resume>
fn sha256_mac(body: &str, token: &str) -> String {
  let mut hasher = Sha256::new();
  hasher.update(body.as_bytes());
  hasher.update(b":");
  hasher.update(token.as_bytes());
  let digest = hasher.finalize();
  let mut hex = String::with_capacity(64);
  for byte in digest {
    let _ = write!(hex, "{byte:02x}");
  }
  hex
}

fn now_secs() -> u64 {
  SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn write_sequence(sequence: &str) {
  let mut stdout = std::io::stdout().lock();
  // Best-effort: terminal resume hints must never fail an interactive attach or detach.
  let _ = stdout.write_all(sequence.as_bytes());
  let _ = stdout.flush();
}

#[cfg(test)]
mod tests {
  use super::*;

  const VALID_TOKEN: &str = "0123456789abcdefABCDEF_-01234567";

  #[test]
  fn sha256_mac_uses_plain_sha256_over_body_colon_token() {
    // Reference: https://www.superlogical.com/rex/docs/build/program-resume
    // Plain SHA-256 of `<body-before-:mac=>:<token>` (not HMAC).
    let body = "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt";
    let expected = {
      let mut h = Sha256::new();
      h.update(format!("{body}:{VALID_TOKEN}").as_bytes());
      h.finalize().iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    assert_eq!(sha256_mac(body, VALID_TOKEN), expected);
    assert_eq!(expected.len(), 64);

    // Known SHA-256 test vector: SHA-256("abc:def")
    // Verified with `printf 'abc:def' | shasum -a 256` -> ec5952851b8051e1ecf6b6076d99d05646cd90a9f293c17250105742b9e4a19e
    assert_eq!(sha256_mac("abc", "def"), "ec5952851b8051e1ecf6b6076d99d05646cd90a9f293c17250105742b9e4a19e");
  }

  #[test]
  fn format_report_matches_rex_spec_test_vectors() {
    // Source: https://www.superlogical.com/rex/docs/build/program-resume
    // Official spec examples using `OSC7577_TOKEN=dummy-token-replace-me`.
    let token = "dummy-token-replace-me";

    let mut nvim = Reporter::new(Some(token.into()), 74877);
    let nvim_argv = vec![
      "nvim".into(),
      "-S".into(),
      "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into(),
    ];
    assert_eq!(
      nvim.format_report(&nvim_argv, None, 1_795_543_200).unwrap(),
      "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"
    );

    let mut ssh = Reporter::new(Some(token.into()), 90412);
    let ssh_argv = vec!["resume-wrap".into(), "ssh".into(), "devbox".into()];
    assert_eq!(
      ssh.format_report(&ssh_argv, None, 1_795_543_200).unwrap(),
      "\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\"
    );
  }

  #[test]
  fn format_report_encodes_argv_cwd_and_monotonic_time() {
    let mut reporter = Reporter::new(Some(VALID_TOKEN.into()), 74877);
    let argv = vec![
      "needy".into(),
      "run".into(),
      "attach".into(),
      "run-123".into(),
    ];
    #[cfg(windows)]
    let cwd_str = r"C:\work\project";
    #[cfg(not(windows))]
    let cwd_str = "/work/project";

    let seq = reporter.format_report(&argv, Some(Path::new(cwd_str)), 1_795_543_200).unwrap();

    let expected_body = format!(
      "pid=74877:time=1795543200:argv={},{},{},{}:cwd={}",
      STANDARD.encode("needy"),
      STANDARD.encode("run"),
      STANDARD.encode("attach"),
      STANDARD.encode("run-123"),
      STANDARD.encode(cwd_str),
    );
    let expected_mac = sha256_mac(&expected_body, VALID_TOKEN);
    assert_eq!(seq, format!("\x1b]7577;{expected_body}:mac={expected_mac}\x1b\\"));

    // Clock moving backwards must not decrease `time=`.
    let seq_backwards = reporter.format_report(&argv, None, 1_795_543_100).unwrap();
    assert!(seq_backwards.contains("pid=74877:time=1795543200:"));
    assert!(!seq_backwards.contains(":cwd="));

    // Relative cwd is omitted.
    let seq_rel = reporter.format_report(&argv, Some(Path::new("relative/dir")), 1_795_543_205).unwrap();
    assert!(seq_rel.contains("pid=74877:time=1795543205:"));
    assert!(!seq_rel.contains(":cwd="));
  }

  #[test]
  fn format_clear_emits_signed_clear_sequence() {
    let mut reporter = Reporter::new(Some(VALID_TOKEN.into()), 4242);
    let seq = reporter.format_clear(1_795_543_300).unwrap();
    let expected_body = "pid=4242:time=1795543300:clear=1";
    let expected_mac = sha256_mac(expected_body, VALID_TOKEN);
    assert_eq!(seq, format!("\x1b]7577;{expected_body}:mac={expected_mac}\x1b\\"));
  }

  #[test]
  fn invalid_or_missing_token_is_noop() {
    let argv = vec![
      "needy".into(),
      "run".into(),
      "attach".into(),
      "run-1".into(),
    ];
    for bad in [
      None,
      Some(""),
      Some("too_short_21_chars___"),
      Some(&"a".repeat(65)),
      Some("valid_len_with space_123456"),
      Some("valid_len_with+plus_123456"),
    ] {
      let mut reporter = Reporter::new(bad.map(str::to_owned), 100);
      assert_eq!(reporter.format_report(&argv, None, 10), None, "expected no-op for {bad:?}");
      assert_eq!(reporter.format_clear(10), None, "expected clear no-op for {bad:?}");
    }
  }

  #[test]
  fn skips_empty_argv_and_env_wrapper() {
    let mut reporter = Reporter::new(Some(VALID_TOKEN.into()), 100);
    assert_eq!(reporter.format_report(&[], None, 10), None);
    let env_argv = vec![
      "env".into(),
      "NEEDY_EXECUTION=foo".into(),
      "needy".into(),
      "run".into(),
    ];
    assert_eq!(reporter.format_report(&env_argv, None, 10), None);
  }
}
