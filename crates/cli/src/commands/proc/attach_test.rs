use std::time::Duration;

use super::{detected_clock_jump, is_reconnectable_connect_error, reconnect_delay};

#[test]
fn reconnect_delay_backs_off_exponentially_with_bounded_jitter() {
  let expected_bases_ms = [500u64, 1000, 2000, 4000, 8000, 10000, 10000];
  for (idx, base) in expected_bases_ms.into_iter().enumerate() {
    let attempt = (idx + 1) as u32;
    let lo = Duration::from_millis(base - base / 10);
    let hi = Duration::from_millis(base + base / 10);
    for seed in [0, 1, 7, 42, 999_999] {
      let delay = reconnect_delay(attempt, seed);
      assert!(delay >= lo && delay <= hi, "attempt {attempt} seed {seed}: delay {delay:?} outside [{lo:?}, {hi:?}]");
    }
  }
}

#[test]
fn clock_jump_detects_host_sleep_without_false_positives() {
  assert!(!detected_clock_jump(Some(Duration::from_millis(255)), Duration::from_millis(250)));
  assert!(!detected_clock_jump(None, Duration::from_millis(250)));
  assert!(detected_clock_jump(Some(Duration::from_secs(12)), Duration::from_millis(250)));
}

#[test]
fn connect_error_classification_separates_transport_from_terminal_failures() {
  let unreachable: anyhow::Error = crate::diagnostics::Error::new("connection.unreachable", "cannot reach").into();
  assert!(is_reconnectable_connect_error(&unreachable));

  let timeout: anyhow::Error = crate::diagnostics::Error::new("connection.timeout", "timed out").into();
  assert!(is_reconnectable_connect_error(&timeout));

  let connector: anyhow::Error = crate::diagnostics::Error::new("connector.failed", "ssh exited").into();
  assert!(is_reconnectable_connect_error(&connector));

  let wrong_instance: anyhow::Error = crate::diagnostics::Error::new("connection.wrong_instance", "mismatch").into();
  assert!(!is_reconnectable_connect_error(&wrong_instance));

  let unauth: anyhow::Error = needy_api_client::Error::from(tonic::Status::unauthenticated("revoked")).into();
  assert!(!is_reconnectable_connect_error(&unauth));

  let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "h2 reset");
  let transport: anyhow::Error = needy_api_client::Error::from(tonic::Status::from_error(Box::new(io_err))).into();
  assert!(is_reconnectable_connect_error(&transport));
}
