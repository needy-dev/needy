use super::*;

#[test]
fn a_refused_exec_is_denied_and_a_command_that_cannot_start_failed() {
  let refused = Error::from(tonic::Status::permission_denied("denied: no deleting here"));
  let cannot_start = Error::from(tonic::Status::failed_precondition("cannot start nope"));

  assert_eq!(refused.kind(), Kind::Denied);
  assert_eq!(refused.to_string(), "denied: no deleting here");
  assert_eq!(cannot_start.kind(), Kind::Failed);
}

#[test]
fn only_an_unavailable_server_is_worth_retrying() {
  assert!(Error::from(tonic::Status::unavailable("connection refused")).is_transient());
  assert!(!Error::InvalidEndpoint("ftp://example.com".into()).is_transient());
  assert!(!Error::from(tonic::Status::unauthenticated("missing token")).is_transient());
}

#[test]
fn a_failed_command_reports_its_error_output_or_its_exit() {
  let with_stderr = Error::Failed {
    exit: Exit {
      code: Some(2),
      signal: String::new(),
    },
    stderr: "tar: nope: Cannot open\n".into(),
  };
  let silent = Error::Failed {
    exit: Exit {
      code: None,
      signal: "SIGKILL".into(),
    },
    stderr: String::new(),
  };

  assert_eq!(with_stderr.to_string(), "tar: nope: Cannot open");
  assert_eq!(silent.to_string(), "killed by SIGKILL");
}

// A network failure alone cannot prove whether a dispatched command ran.
#[test]
fn unavailable_is_not_proof_that_a_command_was_not_started() {
  let ambiguous = super::Error::from(tonic::Status::unavailable("response lost"));
  assert!(!ambiguous.not_started());
  let confirmed = super::Error::from(crate::diagnostic::with_status(
    tonic::Status::unavailable("wait deadline expired"),
    needy_api_proto::v1::ErrorDiagnostic {
      reason: "process.not_started".into(),
      facts: Default::default(),
    },
  ));
  assert!(confirmed.not_started());
}

#[test]
fn a_closed_invocation_can_confirm_that_a_late_command_never_started() {
  let confirmed = super::Error::from(crate::diagnostic::with_status(
    tonic::Status::failed_precondition("the invocation ended"),
    needy_api_proto::v1::ErrorDiagnostic {
      reason: "process.not_started".into(),
      facts: Default::default(),
    },
  ));
  assert!(confirmed.not_started());
}

// ROOT CAUSE:
//
// When tonic surfaces an HTTP/2 read failure (`h2 protocol error: error
// reading a body from connection`), it builds a `Status` with `Code::Unknown`
// and attaches the underlying transport error as `source()`.
//
// Before the fix, `Error::kind()` mapped that status to `Kind::Other` and had
// no way to distinguish local transport loss from a server-returned status.
// The fix treats transport-sourced statuses without a server diagnostic as
// `Kind::Unavailable` and classifies them as `is_transport_loss()`.
#[test]
fn transport_loss_distinguishes_local_io_failures_from_terminal_server_statuses() {
  let io_err = std::io::Error::new(std::io::ErrorKind::ConnectionReset, "h2 protocol error: error reading a body from connection");
  let h2_status = Error::from(tonic::Status::from_error(Box::new(io_err)));
  assert_eq!(h2_status.kind(), Kind::Unavailable);
  assert!(h2_status.is_transport_loss());

  assert!(Error::from(tonic::Status::unavailable("proxy returned 502")).is_transport_loss());
  assert!(
    Error::Ended {
      reason: None,
      diagnostic: None
    }
    .is_transport_loss()
  );
  assert!(
    !Error::Ended {
      reason: Some("run stopped".into()),
      diagnostic: None,
    }
    .is_transport_loss()
  );

  // Server-returned statuses (no transport `source()`) are terminal.
  assert!(!Error::from(tonic::Status::not_found("no such process")).is_transport_loss());
  assert!(!Error::from(tonic::Status::unauthenticated("token revoked")).is_transport_loss());
  assert!(!Error::from(tonic::Status::permission_denied("denied")).is_transport_loss());
  assert!(!Error::from(tonic::Status::internal("server panic")).is_transport_loss());

  // Explicit terminal diagnostic on Unavailable does not retry, whereas
  // transient runner offline does.
  let run_ended = Error::from(crate::diagnostic::with_status(
    tonic::Status::unavailable("run ended"),
    needy_api_proto::v1::ErrorDiagnostic {
      reason: "run.ended".into(),
      facts: Default::default(),
    },
  ));
  assert!(!run_ended.is_transport_loss());

  let runner_offline = Error::from(crate::diagnostic::with_status(
    tonic::Status::unavailable("runner disconnected"),
    needy_api_proto::v1::ErrorDiagnostic {
      reason: "runner.offline".into(),
      facts: Default::default(),
    },
  ));
  assert!(runner_offline.is_transport_loss());
}

#[test]
fn control_restart_allows_only_attachment_recovery_and_leaves_the_outcome_unknown() {
  let restart = Error::Ended {
    reason: Some("maintenance".into()),
    diagnostic: Some(needy_api_proto::v1::ErrorDiagnostic {
      reason: "connection.control_restarting".into(),
      facts: Default::default(),
    }),
  };
  assert_eq!(restart.kind(), Kind::Ended);
  assert!(restart.is_attachment_reconnectable());
  assert!(!restart.is_transport_loss());
  assert!(!restart.not_started());

  // The same human-readable text, without producer authorization, is final.
  let legacy = Error::Ended {
    reason: Some("daemon shutting down".into()),
    diagnostic: None,
  };
  assert!(!legacy.is_attachment_reconnectable());

  let stopped = Error::Ended {
    reason: None,
    diagnostic: Some(needy_api_proto::v1::ErrorDiagnostic {
      reason: "run.ended".into(),
      facts: Default::default(),
    }),
  };
  assert!(!stopped.is_attachment_reconnectable(), "an explicit terminal diagnostic is final even without human-readable text");
}

// ROOT CAUSE:
//
// HTTP/2 ENHANCE_YOUR_CALM becomes a transport-sourced ResourceExhausted
// status. Treating it as executor admission failure skipped attachment
// recovery and displayed misleading capacity advice.
#[test]
fn http2_resource_exhaustion_recovers_attachments_but_server_capacity_refusals_do_not() {
  let transport = Error::from(tonic::Status::from_error(Box::new(h2::Error::from(h2::Reason::ENHANCE_YOUR_CALM))));
  assert_eq!(transport.kind(), Kind::Unavailable);
  assert!(transport.is_attachment_reconnectable());
  assert!(!transport.not_started(), "transport loss cannot authorize repeating Start");

  let refused = Error::from(tonic::Status::resource_exhausted("executor is full"));
  assert_eq!(refused.kind(), Kind::Exhausted);
  assert!(!refused.is_attachment_reconnectable());

  let diagnosed = Error::from(crate::diagnostic::with_status(
    tonic::Status::from_error(Box::new(h2::Error::from(h2::Reason::ENHANCE_YOUR_CALM))),
    needy_api_proto::v1::ErrorDiagnostic {
      reason: "run.ended".into(),
      facts: Default::default(),
    },
  ));
  assert!(!diagnosed.is_attachment_reconnectable(), "an explicit producer diagnostic remains authoritative");
}

// The runner bridge serializes statuses and cannot carry a Rust error source.
// Normalize transport failures before that boundary loses their provenance.
#[test]
fn a_transport_capacity_error_remains_recoverable_after_the_runner_bridge() {
  let status = tonic::Status::from_error(Box::new(h2::Error::from(h2::Reason::ENHANCE_YOUR_CALM)));
  let forwarded = Error::from(crate::diagnostic::task_status(crate::diagnostic::task_error(&status)));
  assert_eq!(forwarded.kind(), Kind::Unavailable);
  assert!(forwarded.is_attachment_reconnectable());

  let refusal = tonic::Status::resource_exhausted("executor is full");
  let forwarded = Error::from(crate::diagnostic::task_status(crate::diagnostic::task_error(&refusal)));
  assert_eq!(forwarded.kind(), Kind::Exhausted);
  assert!(!forwarded.is_attachment_reconnectable());
}
