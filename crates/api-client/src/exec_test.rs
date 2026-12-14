use super::*;
use needy_api_proto::v1::{ErrorDiagnostic, ExecEnded, ExecResponse};

fn stream(responses: Vec<ExecResponse>) -> ExecStream {
  let (tx, _rx) = mpsc::channel(1);
  ExecStream {
    observer: None,
    input: Input(tx),
    responses: Box::pin(tokio_stream::iter(responses.into_iter().map(Ok))),
  }
}

// An explicit terminal frame must not turn into retryable EOF when its text
// is empty, including when untrusted diagnostic metadata is discarded.
#[tokio::test]
async fn an_empty_explicit_end_is_terminal_but_transport_eof_is_recoverable() {
  for diagnostic in [
    None,
    Some(ErrorDiagnostic {
      reason: "invalid reason".into(),
      facts: Default::default(),
    }),
  ] {
    let mut explicit = stream(vec![ExecResponse {
      payload: Some(exec_response::Payload::Ended(ExecEnded {
        reason: String::new(),
      })),
      diagnostic,
    }]);
    let error = explicit.next().await.unwrap_err();
    assert!(!error.is_attachment_reconnectable(), "explicit end is not transport loss: {error}");
    assert_eq!(error.to_string(), "the connection ended before the command exited");
  }
  let error = stream(Vec::new()).run(None).await.unwrap_err();
  assert!(error.is_attachment_reconnectable());
}

#[tokio::test]
async fn observer_preserves_delivered_output_and_exit() {
  let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
  let observer = seen.clone();
  let mut stream = stream(vec![
    ExecResponse {
      payload: Some(exec_response::Payload::Stdout(b"out".to_vec())),
      ..Default::default()
    },
    ExecResponse {
      payload: Some(exec_response::Payload::Stderr(b"err".to_vec())),
      ..Default::default()
    },
    ExecResponse {
      payload: Some(exec_response::Payload::Exited(ExecExited {
        code: Some(1),
        ..Default::default()
      })),
      ..Default::default()
    },
  ])
  .observe(move |event| observer.lock().unwrap().push(event.clone()));
  let mut delivered = Vec::new();
  while let Some(event) = stream.next().await.unwrap() {
    delivered.push(event);
  }
  assert_eq!(*seen.lock().unwrap(), delivered);
  assert!(matches!(delivered[2], Event::Exited(ref exit) if exit.code == Some(1)));
}
