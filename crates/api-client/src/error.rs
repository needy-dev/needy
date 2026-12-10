//! Errors of the client: connecting, the daemon's statuses mapped to a
//! [`Kind`], and exec streams that end early.

use needy_common::process::Exit;

#[derive(Debug, thiserror::Error)]
pub enum Error {
  #[error("invalid endpoint: {0}")]
  InvalidEndpoint(String),
  #[error("token is not a valid header value")]
  InvalidToken,
  #[error("invalid request header {name}: {message}")]
  InvalidHeader { name: String, message: String },
  /// A fact observed at the external connector process boundary.
  #[error("connector {program}: {message}")]
  Connector {
    reason: &'static str,
    program: String,
    message: String,
    exit_code: Option<i32>,
  },
  #[error(transparent)]
  Transport(#[from] tonic::transport::Error),
  /// The server did not answer its health check in time.
  #[error("cannot reach {endpoint}: {message}")]
  Unreachable { endpoint: String, message: String },
  #[error(
    "health identity mismatch: expected role {expected_role} and instance {expected_instance}; received role {role} and instance {instance}"
  )]
  IdentityMismatch {
    expected_role: String,
    expected_instance: String,
    role: String,
    instance: String,
  },
  /// The server refused or ended a call. The status is not a `source`, so a
  /// chained report shows its message once.
  #[error("{}", .0.message())]
  Status(tonic::Status),
  /// The executor reported an error instead of an exit.
  #[error("{0}")]
  Remote(String),
  /// In-band error retaining the additive producer facts.
  #[error("{message}")]
  RemoteDiagnostic {
    message: String,
    diagnostic: needy_api_proto::v1::ErrorDiagnostic,
  },
  /// The exec stream ended before the process exited, so the command's
  /// outcome is unknown. `Some`, including empty text, preserves an explicit
  /// ended frame; `None` means the transport closed without that frame.
  #[error("the connection ended before the command exited{}", .reason.as_deref().filter(|reason| !reason.is_empty()).map(|r| format!(": {r}")).unwrap_or_default())]
  Ended {
    reason: Option<String>,
    /// Bounded producer facts from the ended-stream response.
    diagnostic: Option<needy_api_proto::v1::ErrorDiagnostic>,
  },
  /// The exec stream's input is closed: the stream has ended.
  #[error("the exec stream is closed")]
  Closed,
  /// A command run to completion exited unsuccessfully; `stderr` is its
  /// error output.
  #[error("{}", failed(.exit, .stderr))]
  Failed { exit: Exit, stderr: String },
  /// What the caller streams could not be read, such as an archive the
  /// guest uploads; the call was cancelled.
  #[error("reading what to send: {0}")]
  Read(#[source] std::io::Error),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;

fn failed(exit: &Exit, stderr: &str) -> String {
  let stderr = stderr.trim();
  if !stderr.is_empty() {
    return stderr.to_string();
  }
  match exit.code {
    Some(code) => format!("exited with {code}"),
    None => format!("killed by {}", exit.signal),
  }
}

/// What a refused or failed call means to a caller, independent of gRPC.
/// The server maps its errors to statuses in one table
/// (`needy_api_server::protocol::status`); this is its inverse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
  /// No token, or a wrong one.
  Unauthenticated,
  /// A rule, an injected fault or the caller's role refused the request.
  Denied,
  NotFound,
  /// The request is malformed.
  Invalid,
  /// The request cannot be carried out; for an exec, the command cannot
  /// start.
  Failed,
  /// A limit is reached, such as an executor's `max_procs`.
  Exhausted,
  /// The server is not reachable or is going away.
  Unavailable,
  /// An exec stream ended before its command exited: the daemon ended it,
  /// for example because its run stopped, or the connection closed.
  Ended,
  /// Anything else: a bug, or a status this build does not map.
  Other,
}

impl Error {
  /// The producer confirms that this command was not started. A lost
  /// connection or missing start acknowledgement alone is not such proof.
  pub fn not_started(&self) -> bool {
    self.diagnostic().is_some_and(|value| value.reason == "process.not_started")
  }

  /// Bounded producer facts, when available; the original cause stays intact.
  pub fn diagnostic(&self) -> Option<needy_api_proto::v1::ErrorDiagnostic> {
    let value = match self {
      Self::Status(status) => crate::diagnostic::from_status(status),
      Self::IdentityMismatch {
        expected_role,
        expected_instance,
        role,
        instance,
      } => Some(needy_api_proto::v1::ErrorDiagnostic {
        reason: if role != expected_role {
          "connection.wrong_role"
        } else {
          "connection.wrong_instance"
        }
        .into(),
        facts: [
          ("expected_role".into(), expected_role.clone()),
          ("expected_instance".into(), expected_instance.clone()),
          ("role".into(), role.clone()),
          ("instance".into(), instance.clone()),
        ]
        .into(),
      }),
      Self::Connector {
        reason,
        program,
        exit_code,
        ..
      } => {
        let mut facts = std::collections::HashMap::from([("program".into(), program.clone())]);
        if let Some(code) = exit_code {
          facts.insert("exit_code".into(), code.to_string());
        }
        Some(needy_api_proto::v1::ErrorDiagnostic {
          reason: (*reason).into(),
          facts,
        })
      }
      Self::RemoteDiagnostic { diagnostic, .. }
      | Self::Ended {
        diagnostic: Some(diagnostic),
        ..
      } => needy_api_proto::diagnostic::validated(diagnostic),
      _ => None,
    }?;
    needy_api_proto::diagnostic::validated(&value)
  }

  pub fn kind(&self) -> Kind {
    match self {
      Self::Status(status) => {
        if status_is_transport_error(status) {
          Kind::Unavailable
        } else {
          status.code().into()
        }
      }
      Self::Transport(_) | Self::Unreachable { .. } | Self::Connector { .. } => Kind::Unavailable,
      Self::InvalidEndpoint(_) | Self::InvalidToken | Self::InvalidHeader { .. } | Self::IdentityMismatch { .. } => Kind::Invalid,
      Self::Failed { .. } => Kind::Failed,
      Self::Ended { .. } => Kind::Ended,
      Self::Remote(_) | Self::RemoteDiagnostic { .. } | Self::Closed | Self::Read(_) => Kind::Other,
    }
  }

  /// Whether transport recovery may succeed. This is used for readiness
  /// probes; it does not authorize replaying a mutating request.
  pub fn is_transient(&self) -> bool {
    self.kind() == Kind::Unavailable
  }

  /// Whether this error represents a lost transport or dead tunnel rather than
  /// a terminal server refusal or explicit server-side end. Safe to use as the
  /// reconnect trigger for idempotent viewer attachments (`ExecAttach`); never
  /// authorizes replaying `Start` or previously sent input.
  pub fn is_transport_loss(&self) -> bool {
    match self {
      Self::Transport(_) | Self::Unreachable { .. } | Self::Connector { .. } => true,
      // A stream that hit EOF without an explicit `ExecEnded(reason)` lost its transport.
      Self::Ended {
        reason: None,
        diagnostic: None,
      } => true,
      Self::Status(status) => {
        if status_is_transport_error(status) {
          return true;
        }
        if status.code() == tonic::Code::Unavailable {
          return crate::diagnostic::from_status(status)
            .is_none_or(|d| d.reason.starts_with("connection.") || d.reason == "runner.offline" || d.reason == "runner.not_connected");
        }
        false
      }
      _ => false,
    }
  }

  /// Whether an attachment may be reopened on the same target. This never
  /// authorizes repeating Start or already-sent input, even before Started.
  pub fn is_attachment_reconnectable(&self) -> bool {
    // NOTICE: legacy shutdown text remains terminal; recovery requires the
    // producer's structured signal. See the control-restart attachment
    // contract in docs/ai/references/cli/2026-12-09-control-restart-attachment-recovery.md.
    self.is_transport_loss()
      || matches!(self, Self::Ended { .. })
        && self.diagnostic().is_some_and(|diagnostic| diagnostic.reason == "connection.control_restarting")
  }
}

/// Tonic wraps local HTTP/2, hyper, and I/O failures (such as `h2 protocol
/// error: error reading a body from connection` or keepalive timeouts) into a
/// `Status` with a concrete `source()` error, whereas server-returned gRPC
/// statuses decoded from trailers have no `source()`.
pub(crate) fn status_is_transport_error(status: &tonic::Status) -> bool {
  // Source: https://github.com/hyperium/tonic/blob/4c0f455c264fe2ec9f9ab5d0cc7fd2824d5daf70/tonic/src/status.rs#L415-L435
  // Reference: gRPC's HTTP/2 error mapping in that table.
  // NOTICE: ENHANCE_YOUR_CALM is ResourceExhausted at the transport layer,
  // not proof that an executor refused admission. Require its local source
  // and no producer diagnostic so genuine server capacity errors stay final.
  std::error::Error::source(status).is_some()
    && crate::diagnostic::from_status(status).is_none()
    && matches!(
      status.code(),
      tonic::Code::Unknown
        | tonic::Code::Internal
        | tonic::Code::Unavailable
        | tonic::Code::DeadlineExceeded
        | tonic::Code::Cancelled
        | tonic::Code::ResourceExhausted
    )
}

impl From<tonic::Status> for Error {
  fn from(status: tonic::Status) -> Self {
    Self::Status(status)
  }
}

impl From<tonic::Code> for Kind {
  fn from(code: tonic::Code) -> Self {
    use tonic::Code;
    match code {
      Code::Unauthenticated => Self::Unauthenticated,
      Code::PermissionDenied => Self::Denied,
      Code::NotFound => Self::NotFound,
      Code::InvalidArgument => Self::Invalid,
      Code::FailedPrecondition => Self::Failed,
      Code::ResourceExhausted => Self::Exhausted,
      Code::Unavailable => Self::Unavailable,
      _ => Self::Other,
    }
  }
}

#[cfg(test)]
#[path = "error_test.rs"]
mod tests;
