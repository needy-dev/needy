//! A stalled transport must still tell a launcher user what it is waiting for.

use super::*;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::sync::mpsc;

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
    .args([
      "proc",
      "exec",
      "--host",
      "-T",
      "--",
      "/bin/sh",
      "-c",
      "sleep .2; printf READY; exit 7",
    ])
    .output()
    .unwrap();
  assert_eq!(result.status.code(), Some(7), "{}", stderr(&result));
  assert_eq!(result.stdout, b"READY");
  assert!(stderr(&result).contains("Waiting for first process output: still waiting"), "{}", stderr(&result));
}
