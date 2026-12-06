use super::*;

#[test]
fn socket_path_is_deterministic_and_isolated_by_argv() {
  let dir = Path::new("/tmp/needy-test");
  let a = socket_path(
    dir,
    &[
      "cloudflared".into(),
      "access".into(),
      "tcp".into(),
      "--hostname".into(),
      "a.example".into(),
    ],
  );
  let a2 = socket_path(
    dir,
    &[
      "cloudflared".into(),
      "access".into(),
      "tcp".into(),
      "--hostname".into(),
      "a.example".into(),
    ],
  );
  let b = socket_path(
    dir,
    &[
      "cloudflared".into(),
      "access".into(),
      "tcp".into(),
      "--hostname".into(),
      "b.example".into(),
    ],
  );
  assert_eq!(a, a2);
  assert_ne!(a, b);
  assert!(a.file_name().unwrap().to_str().unwrap().starts_with("proxy-command-"));
  assert_eq!(a.extension().and_then(|e| e.to_str()), Some("sock"));
}

#[cfg(unix)]
#[tokio::test]
async fn mux_multiplexes_multiple_http2_clients_over_one_proxy_command_and_exits_when_idle() {
  use std::pin::Pin;
  use std::sync::Arc;
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::task::{Context, Poll};
  use std::time::Duration;

  use http::{Request, Response, StatusCode};
  use hyper::body::{Body, Bytes, Frame, Incoming};
  use hyper::service::service_fn;
  use hyper_util::rt::{TokioExecutor, TokioIo};
  use tokio::net::{TcpListener, UnixListener};

  struct BytesBody(Option<Bytes>);
  impl Body for BytesBody {
    type Data = Bytes;
    type Error = hyper::Error;
    fn poll_frame(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
      Poll::Ready(self.0.take().map(|b| Ok(Frame::data(b))))
    }
  }

  async fn collect(mut body: Incoming) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
      if let Ok(frame) = frame
        && let Ok(data) = frame.into_data()
      {
        out.extend_from_slice(&data);
      }
    }
    out
  }

  // Start a minimal HTTP/2 upstream server on localhost and count accepted TCP
  // connections to prove multiple mux clients share one upstream connection.
  let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
  let port = tcp.local_addr().unwrap().port();
  let accepted = Arc::new(AtomicUsize::new(0));
  let accepted_srv = accepted.clone();

  let server_task = tokio::spawn(async move {
    while let Ok((stream, _)) = tcp.accept().await {
      accepted_srv.fetch_add(1, Ordering::SeqCst);
      tokio::spawn(async move {
        let io = TokioIo::new(stream);
        let svc = service_fn(|req: Request<Incoming>| async move {
          let auth = req.headers().get("authorization").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
          let body = Bytes::from(format!("{}:{auth}", req.uri().path()));
          Ok::<_, hyper::Error>(Response::builder().status(StatusCode::OK).body(BytesBody(Some(body))).unwrap())
        });
        let _ = hyper::server::conn::http2::Builder::new(TokioExecutor::new()).serve_connection(io, svc).await;
      });
    }
  });

  // A stdio relay command that connects stdin/stdout to the local TCP server
  // (matching how `cloudflared access tcp` / `ssh -W` work).
  let py_relay = format!(
    r#"import os, select, socket, sys
s = socket.create_connection(('127.0.0.1', {port}))
infd = sys.stdin.fileno()
outfd = sys.stdout.fileno()
while True:
  r, _, _ = select.select([infd, s], [], [])
  if infd in r:
    d = os.read(infd, 65536)
    if not d:
      break
    s.sendall(d)
  if s in r:
    d = s.recv(65536)
    if not d:
      break
    os.write(outfd, d)
"#
  );
  let argv = vec!["python3".into(), "-u".into(), "-c".into(), py_relay];

  let dir = tempfile::tempdir().unwrap();
  let sock = dir.path().join("mux.sock");
  let listener = UnixListener::bind(&sock).unwrap();

  let mux_task = tokio::spawn(unix::serve_listener(listener, argv, Duration::from_millis(250)));

  // Send 4 requests from 4 separate downstream HTTP/2 connections with distinct
  // Authorization headers.
  for i in 0..4 {
    let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http2::Builder::new(TokioExecutor::new()).handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move {
      let _ = conn.await;
    });
    let req = Request::builder()
      .uri(format!("http://localhost/ping/{i}"))
      .header("authorization", format!("Bearer tok-{i}"))
      .body(BytesBody(None))
      .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = collect(resp.into_body()).await;
    assert_eq!(body, format!("/ping/{i}:Bearer tok-{i}").as_bytes());
  }

  assert_eq!(accepted.load(Ordering::SeqCst), 1, "all 4 clients must share 1 upstream proxy_command connection");

  // Idle timeout should end the mux cleanly.
  let code = tokio::time::timeout(Duration::from_secs(3), mux_task).await.expect("mux exited on idle").unwrap().unwrap();
  assert_eq!(code, 0);
  server_task.abort();
}
