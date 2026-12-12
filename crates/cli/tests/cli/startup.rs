//! A stalled transport must still tell a launcher user what it is waiting for.

use super::*;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;
use std::time::SystemTime;

#[test]
fn startup_feedback_remains_visible_while_the_control_connection_is_stalled() {
  let home = Home::new();
  let credential = home.write("credential", "example-credential");
  std::fs::set_permissions(&credential, std::fs::Permissions::from_mode(0o600)).unwrap();
  let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
  let address = format!("tcp://{}", listener.local_addr().unwrap());
  // Keep the TCP listener open but never answer the HTTP/2 handshake.
  let mut child = home
    .needy()
    .env("NEEDY_STARTUP_PROGRESS", "1")
    .env("NEEDY_STARTUP_TICK_SECONDS", "0.03")
    .args([
      "proc",
      "exec",
      "--host",
      "--address",
      &address,
      "--credential-file",
      credential.to_str().unwrap(),
      "--",
      "true",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
  let stderr = child.stderr.take().unwrap();
  let (send, receive) = mpsc::channel();
  let reader = std::thread::spawn(move || {
    for line in BufReader::new(stderr).lines().map_while(Result::ok) {
      if send.send(line).is_err() {
        break;
      }
    }
  });
  let mut lines = Vec::new();
  let deadline = Instant::now() + Duration::from_secs(2);
  while Instant::now() < deadline {
    if let Ok(line) = receive.recv_timeout(Duration::from_millis(100)) {
      let waiting = line.contains("still waiting");
      lines.push(line);
      if waiting {
        break;
      }
    }
  }
  let still_running = child.try_wait().unwrap().is_none();
  let _ = child.kill();
  child.wait().unwrap();
  reader.join().unwrap();
  drop(listener);
  let feedback = lines.join("\n");
  assert!(still_running, "the probe did not remain blocked: {feedback}");
  assert!(feedback.contains("Connecting to control service"), "no connection phase: {feedback}");
  assert!(feedback.contains("still waiting"), "no live wait feedback: {feedback}");
  assert!(!feedback.contains("example-credential"), "credential leaked into progress");
}

#[test]
fn feedback_waits_for_initial_output_and_preserves_process_output_and_exit() {
  let home = Home::new();
  let _daemon = Daemon::start(&home);
  let result = home
    .needy()
    .env("NEEDY_STARTUP_PROGRESS", "1")
    .env("NEEDY_STARTUP_TICK_SECONDS", "0.03")
    .env("NEEDY_STARTUP_ORIGIN_MS", (SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() - 3_000).to_string())
    .args([
      "proc",
      "exec",
      "--host",
      "-T",
      "--",
      "/bin/sh",
      "-c",
      "sleep .2; printf READY; sleep .2; exit 7",
    ])
    .output()
    .unwrap();
  assert_eq!(result.status.code(), Some(7), "{}", stderr(&result));
  assert_eq!(result.stdout, b"READY");
  assert!(stderr(&result).contains("Waiting for first process output: still waiting"), "{}", stderr(&result));
  let feedback = stderr(&result);
  let timestamps: Vec<f64> = feedback
    .lines()
    .filter(|line| line.starts_with("needy:"))
    .map(|line| {
      line
        .strip_prefix("needy: [+")
        .and_then(|line| line.split_once("s] "))
        .and_then(|(seconds, _)| seconds.parse().ok())
        .unwrap_or_else(|| panic!("startup line has no relative timestamp: {line}"))
    })
    .collect();
  assert!(!timestamps.is_empty(), "{feedback}");
  assert!(timestamps[0] >= 3.0, "the child reset its launcher's clock: {feedback}");
  assert!(timestamps.windows(2).all(|pair| pair[0] <= pair[1]), "{feedback}");
  assert!(!result.stderr.contains(&b'\x1b'), "piped feedback contains terminal escapes: {}", stderr(&result));
  assert!(!result.stderr.contains(&b'\r'), "piped feedback contains carriage returns: {}", stderr(&result));
}

// ROOT CAUSE:
// Timer ticks appended ordinary newlines after the relay entered raw mode,
// scrolling the terminal diagonally. Redrawing must stay on one row and stop
// before the first stdout or stderr bytes reach the terminal.
#[test]
fn terminal_startup_updates_one_line_and_clears_before_process_output() {
  let home = Home::new();
  let _daemon = Daemon::start(&home);
  for tty in ["-t", "-T"] {
    for output in ["printf READY", "printf READY >&2"] {
      let script = format!("sleep .5; {output}; exit 7");
      let mut pending = Vec::new();
      let (code, written) = on_terminal_with_env(
        &home,
        &[
          "proc", "exec", "--host", tty, "--", "/bin/sh", "-c", &script,
        ],
        (24, 100),
        &[
          ("NEEDY_STARTUP_PROGRESS", "1"),
          ("NEEDY_STARTUP_TICK_SECONDS", "0.03"),
          ("NO_COLOR", ""),
        ],
        |_, written| {
          let deadline = Instant::now() + Duration::from_secs(5);
          loop {
            pending = written.lock().unwrap().clone();
            let text = String::from_utf8_lossy(&pending);
            if text.matches("Waiting for first process output: still waiting").count() >= 3 || text.contains("READY") {
              break;
            }
            assert!(Instant::now() < deadline, "no startup updates: {text:?}");
            std::thread::sleep(Duration::from_millis(10));
          }
        },
      );
      assert_eq!(code, Some(7), "{:?}", String::from_utf8_lossy(&written));
      let mut screen = vt100::Parser::new(24.try_into().unwrap(), 100.try_into().unwrap(), 100);
      screen.process(&pending);
      let waiting = screen.screen().contents();
      assert!(!waiting.contains("READY"), "missed the pending phase: {waiting:?}");
      assert_eq!(waiting.matches("Waiting for first process output").count(), 1, "wait feedback scrolled: {waiting:?}");
      screen.process(&written[pending.len()..]);
      let finished = screen.screen().contents();
      assert!(finished.lines().any(|line| line == "READY"), "process output was overwritten or indented: {finished:?}");
      assert!(!finished.contains("Waiting for first process output"), "stale wait feedback: {finished:?}");
    }
  }
}

#[test]
fn terminal_startup_clears_when_a_silent_process_exits() {
  let home = Home::new();
  let _daemon = Daemon::start(&home);
  let (code, written) = on_terminal_with_env(
    &home,
    &[
      "proc",
      "exec",
      "--host",
      "-t",
      "--",
      "/bin/sh",
      "-c",
      "sleep .2; exit 7",
    ],
    (24, 100),
    &[
      ("NEEDY_STARTUP_PROGRESS", "1"),
      ("NEEDY_STARTUP_TICK_SECONDS", "0.03"),
      ("NO_COLOR", ""),
    ],
    |_, _| {},
  );
  assert_eq!(code, Some(7), "{:?}", String::from_utf8_lossy(&written));
  assert!(String::from_utf8_lossy(&written).contains("still waiting"), "the process exited before feedback was drawn");
  let mut screen = vt100::Parser::new(24.try_into().unwrap(), 100.try_into().unwrap(), 0);
  screen.process(&written);
  assert!(!screen.screen().contents().contains("Waiting for first process output"), "wait feedback survived process exit");
  assert_eq!(screen.screen().cursor_position().1, 0, "terminal cursor was left indented");
}
