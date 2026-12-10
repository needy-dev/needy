use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use boxide_fs::client::{FsClient, SessionConnector};
use boxide_fs::rbep_cap;
use boxide_fs::wire::errno::EIO;
use needy_api_proto::rbep::v1 as rbep;
use needy_api_proto::v1::{
  FsAttr, FsAttrReply, FsError, FsEvent, FsEventBatch, FsEventKind, FsForceUnmount, FsLockMode, FsMount, FsMounted, SessionRequest,
  SessionResponse, session_request, session_response,
};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::bridge::{ForceUnmountHandle, bridge_session};
use super::{EXEC_EPOCH_PATH, FsBackend, MountConfig, is_absent_remote_mount, parse_ttl_secs};

#[test]
fn fs_ttl_env_parses_positive_seconds_only() {
  assert_eq!(parse_ttl_secs(None), None);
  assert_eq!(parse_ttl_secs(Some("")), None);
  assert_eq!(parse_ttl_secs(Some("0")), None);
  assert_eq!(parse_ttl_secs(Some("abc")), None);
  assert_eq!(parse_ttl_secs(Some("15")), Some(Duration::from_secs(15)));
  assert_eq!(parse_ttl_secs(Some(" 30 ")), Some(Duration::from_secs(30)));
}

#[test]
fn fs_backend_parse_handles_defaults_and_overrides() {
  assert_eq!(FsBackend::parse(None), FsBackend::Auto);
  assert_eq!(FsBackend::parse(Some("")), FsBackend::Auto);
  assert_eq!(FsBackend::parse(Some("auto")), FsBackend::Auto);
  assert_eq!(FsBackend::parse(Some("unknown")), FsBackend::Auto);
  assert_eq!(FsBackend::parse(Some("sshfs")), FsBackend::Sshfs);
  assert_eq!(FsBackend::parse(Some(" SSHFS ")), FsBackend::Sshfs);
  assert_eq!(FsBackend::parse(Some("fuse3")), FsBackend::Fuse3);
  assert_eq!(FsBackend::parse(Some("FUSE3")), FsBackend::Fuse3);
}

#[cfg(unix)]
#[test]
fn is_unimplemented_detects_direct_and_wrapped_grpc_statuses() {
  use super::is_unimplemented;

  let direct_client_err: anyhow::Error = needy_api_client::Error::Status(tonic::Status::unimplemented("no FsService")).into();
  assert!(is_unimplemented(&direct_client_err));

  let wrapped_client_err = direct_client_err.context("mount /workspace");
  assert!(is_unimplemented(&wrapped_client_err));

  let direct_status: anyhow::Error = tonic::Status::unimplemented("missing method").into();
  assert!(is_unimplemented(&direct_status));

  let permission_denied: anyhow::Error = needy_api_client::Error::Status(tonic::Status::permission_denied("denied")).into();
  assert!(!is_unimplemented(&permission_denied));

  let other_err = anyhow::anyhow!("unrelated io failure");
  assert!(!is_unimplemented(&other_err));
}

#[test]
fn is_absent_remote_mount_detects_enoent_errors() {
  let typed: anyhow::Error = boxide_fs::Error::backend(boxide_fs::wire::errno::ENOENT, "missing").into();
  assert!(is_absent_remote_mount(&typed));

  let legacy = anyhow::anyhow!("FsMount failed with errno 2");
  assert!(is_absent_remote_mount(&legacy));

  let other: anyhow::Error = boxide_fs::Error::backend(boxide_fs::wire::errno::EACCES, "denied").into();
  assert!(!is_absent_remote_mount(&other));
}

#[test]
fn mount_config_maps_to_neutral_boxide_mount_options() {
  let mut config = MountConfig::new("/tmp", "local", "/private/tmp", true, 1000, 1001);
  config.lock_mode = FsLockMode::Remote;
  config.lazy = true;
  config.hybrid_tmp = true;
  config.case_insensitive = true;
  config.watch_supported = true;

  let opts = config.to_mount_options();
  assert_eq!(opts.target, "/tmp");
  assert_eq!(opts.executor, "local");
  assert_eq!(opts.source, "/private/tmp");
  assert!(opts.writable);
  assert_eq!(opts.lock_mode, rbep::FsLockMode::Remote);
  assert_eq!(opts.uid, 1000);
  assert_eq!(opts.gid, 1001);
  assert!(!opts.cache.prefetch);
  assert_eq!(opts.fs_name, "fuse-remote");
  assert_eq!(opts.exec_epoch_path, Path::new(EXEC_EPOCH_PATH));
  assert_eq!(opts.hybrid_tmp, Some(PathBuf::from("/run/needy/tmp-local")));
  assert_eq!(opts.hybrid_tmp_local_prefixes, vec![".attachments".to_owned(), ".merge-*".to_owned()]);
  assert!(opts.case_insensitive);
  assert!(opts.watch_supported);

  // Explicit hybrid_tmp_dir overrides default backing dir; read-only uses 300s TTL.
  let mut ro = MountConfig::new("/opt/tools", "local", "/opt/tools", false, 0, 0);
  ro.hybrid_tmp = true;
  ro.hybrid_tmp_dir = Some(PathBuf::from("/custom/tmp-local"));
  let ro_opts = ro.to_mount_options();
  assert!(!ro_opts.writable);
  assert_eq!(ro_opts.cache.attr_ttl, MountConfig::DEFAULT_READONLY_TTL);
  assert_eq!(ro_opts.cache.entry_ttl, MountConfig::DEFAULT_READONLY_TTL);
  assert!(ro_opts.cache.prefetch);
  assert_eq!(ro_opts.hybrid_tmp, Some(PathBuf::from("/custom/tmp-local")));
}

fn sample_mount_req() -> FsMount {
  FsMount {
    executor: "runner-x".into(),
    source: "/workspace".into(),
    target: "/home/actor/workspace".into(),
    writable: true,
    lock_mode: FsLockMode::Local.into(),
    ..Default::default()
  }
}

#[tokio::test]
async fn bridge_translates_mount_handshake_rpcs_and_events() {
  let (needy_tx, mut needy_rx) = mpsc::channel::<SessionRequest>(16);
  let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(16);

  tokio::spawn(async move {
    let first = needy_rx.recv().await.unwrap();
    assert_eq!(first.id, 0);
    assert!(matches!(first.body, Some(session_request::Body::Mount(_))));

    resp_tx
      .send(Ok(SessionResponse {
        id: 0,
        body: Some(session_response::Body::Mounted(FsMounted {
          root: Some(FsAttr {
            ino: 1,
            size: 4096,
            ..Default::default()
          }),
          generation: 7,
          lock_mode: FsLockMode::Remote.into(),
          writable: true,
          case_insensitive: true,
          watch_supported: true,
        })),
      }))
      .await
      .unwrap();

    // Push an unsolicited FsEventBatch.
    resp_tx
      .send(Ok(SessionResponse {
        id: 0,
        body: Some(session_response::Body::FsEvents(FsEventBatch {
          seq: 3,
          events: vec![FsEvent {
            kind: FsEventKind::Write.into(),
            path: "README.md".into(),
            old_path: String::new(),
            ino: 42,
            parent_ino: 1,
            name: "README.md".into(),
          }],
        })),
      }))
      .await
      .unwrap();

    // Serve two getattr calls out of order, then hold the stream open until the
    // client drops so `recv_events` does not race with stream-EOF cancellation.
    let r1 = needy_rx.recv().await.unwrap();
    let r2 = needy_rx.recv().await.unwrap();
    for r in [r2, r1] {
      let ino = match r.body.unwrap() {
        session_request::Body::Getattr(g) => g.ino,
        other => panic!("unexpected request: {other:?}"),
      };
      resp_tx
        .send(Ok(SessionResponse {
          id: r.id,
          body: Some(session_response::Body::Attr(FsAttrReply {
            attr: Some(FsAttr {
              ino,
              size: ino * 10,
              ..Default::default()
            }),
          })),
        }))
        .await
        .unwrap();
    }
    let _ = needy_rx.recv().await;
    drop(resp_tx);
  });

  let force_unmount = ForceUnmountHandle::default();
  let (rbep_tx, rbep_rx) = bridge_session(needy_tx, ReceiverStream::new(resp_rx), sample_mount_req(), force_unmount.clone()).await.unwrap();
  let (mounted, rbep_rx) = FsClient::read_mounted(rbep_rx).await.unwrap();
  assert!(!mounted.read_only);
  assert_eq!(mounted.generation, 7);
  assert_eq!(mounted.lock_mode, rbep::FsLockMode::Remote as i32);
  assert!(!mounted.capabilities.iter().any(|c| c == rbep_cap::CASE_SENSITIVE));
  assert!(mounted.capabilities.iter().any(|c| c == rbep_cap::WATCH));

  let client = FsClient::from_stream(rbep_tx, rbep_rx);
  force_unmount.attach(&client);

  let (a1, a2) = tokio::join!(client.getattr(10, None), client.getattr(20, None));
  assert_eq!(a1.unwrap().size, 100);
  assert_eq!(a2.unwrap().size, 200);

  let batch = client.recv_events().await.unwrap();
  assert_eq!(batch.seq, 3);
  assert_eq!(batch.events.len(), 1);
  assert_eq!(batch.events[0].name, b"README.md");
}

#[tokio::test]
async fn bridge_cancels_immediately_on_force_unmount_without_reconnecting() {
  let (needy_tx, mut needy_rx) = mpsc::channel::<SessionRequest>(8);
  let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(8);

  tokio::spawn(async move {
    let first = needy_rx.recv().await.unwrap();
    assert!(matches!(first.body, Some(session_request::Body::Mount(_))));
    resp_tx
      .send(Ok(SessionResponse {
        id: 0,
        body: Some(session_response::Body::Mounted(FsMounted {
          writable: true,
          lock_mode: FsLockMode::Local.into(),
          ..Default::default()
        })),
      }))
      .await
      .unwrap();

    // Wait for first RPC, then send ForceUnmount instead of replying.
    let _req = needy_rx.recv().await.unwrap();
    resp_tx
      .send(Ok(SessionResponse {
        id: 0,
        body: Some(session_response::Body::ForceUnmount(FsForceUnmount {
          reason: "run stopped".into(),
        })),
      }))
      .await
      .unwrap();
  });

  let attempts = Arc::new(AtomicUsize::new(0));
  let attempts_for_conn = Arc::clone(&attempts);
  let force_unmount = ForceUnmountHandle::default();
  let force_for_conn = force_unmount.clone();
  let connector: SessionConnector = Arc::new(move || {
    attempts_for_conn.fetch_add(1, Ordering::SeqCst);
    let force_for_conn = force_for_conn.clone();
    Box::pin(async move {
      if force_for_conn.is_triggered() {
        return Err(boxide_fs::Error::backend(EIO, "force unmounted"));
      }
      Err(boxide_fs::Error::backend(EIO, "connector must not be called on force unmount"))
    })
  });

  let (rbep_tx, rbep_rx) = bridge_session(needy_tx, ReceiverStream::new(resp_rx), sample_mount_req(), force_unmount.clone()).await.unwrap();
  let (_mounted, rbep_rx) = FsClient::read_mounted(rbep_rx).await.unwrap();
  let client = FsClient::with_connector(rbep_tx, rbep_rx, connector, Duration::from_secs(120));
  force_unmount.attach(&client);

  let err = tokio::time::timeout(Duration::from_secs(2), client.getattr(1, None))
    .await
    .expect("ForceUnmount must abort immediately without waiting for reconnect window")
    .unwrap_err();
  assert_eq!(err, EIO);
  assert!(client.is_cancelled());
  assert_eq!(force_unmount.reason().as_deref(), Some("run stopped"));
  assert_eq!(attempts.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn bridge_reconnects_after_transient_disconnect_and_replays_mount() {
  let (needy_tx1, mut needy_rx1) = mpsc::channel::<SessionRequest>(8);
  let (resp_tx1, resp_rx1) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(8);

  tokio::spawn(async move {
    let first = needy_rx1.recv().await.unwrap();
    assert!(matches!(first.body, Some(session_request::Body::Mount(_))));
    resp_tx1
      .send(Ok(SessionResponse {
        id: 0,
        body: Some(session_response::Body::Mounted(FsMounted {
          writable: true,
          lock_mode: FsLockMode::Local.into(),
          ..Default::default()
        })),
      }))
      .await
      .unwrap();

    // Receive the first RPC and drop the stream to simulate a transient cut.
    let _req = needy_rx1.recv().await.unwrap();
    drop(resp_tx1);
  });

  let mount_req = sample_mount_req();
  let expected_mount = mount_req.clone();
  let attempts = Arc::new(AtomicUsize::new(0));
  let replayed_mount = Arc::new(Mutex::new(None::<FsMount>));
  let force_unmount = ForceUnmountHandle::default();

  let attempts_for_conn = Arc::clone(&attempts);
  let replayed_for_conn = Arc::clone(&replayed_mount);
  let mount_for_conn = mount_req.clone();
  let force_for_conn = force_unmount.clone();
  let connector: SessionConnector = Arc::new(move || {
    let attempt = attempts_for_conn.fetch_add(1, Ordering::SeqCst);
    let replayed = Arc::clone(&replayed_for_conn);
    let mount_for_conn = mount_for_conn.clone();
    let force_for_conn = force_for_conn.clone();
    Box::pin(async move {
      let (tx, mut rx) = mpsc::channel::<SessionRequest>(8);
      let (resp_tx, resp_rx) = mpsc::channel::<Result<SessionResponse, tonic::Status>>(8);

      tokio::spawn(async move {
        let first = rx.recv().await.unwrap();
        assert_eq!(first.id, 0);
        if attempt == 0 {
          let _ = resp_tx
            .send(Ok(SessionResponse {
              id: 0,
              body: Some(session_response::Body::Error(FsError {
                errno: EIO,
                message: "runner not connected".into(),
              })),
            }))
            .await;
          return;
        }

        match first.body {
          Some(session_request::Body::Mount(m)) => {
            *replayed.lock().unwrap() = Some(m);
            resp_tx
              .send(Ok(SessionResponse {
                id: 0,
                body: Some(session_response::Body::Mounted(FsMounted {
                  writable: true,
                  lock_mode: FsLockMode::Local.into(),
                  ..Default::default()
                })),
              }))
              .await
              .unwrap();
          }
          other => panic!("expected replayed FsMount, got {other:?}"),
        }

        while let Some(req) = rx.recv().await {
          let body = match req.body.unwrap() {
            session_request::Body::Getattr(g) => session_response::Body::Attr(FsAttrReply {
              attr: Some(FsAttr {
                ino: g.ino,
                size: 77,
                ..Default::default()
              }),
            }),
            _ => session_response::Body::Error(FsError {
              errno: EIO,
              message: "unexpected".into(),
            }),
          };
          if resp_tx
            .send(Ok(SessionResponse {
              id: req.id,
              body: Some(body),
            }))
            .await
            .is_err()
          {
            break;
          }
        }
      });

      bridge_session(tx, ReceiverStream::new(resp_rx), mount_for_conn, force_for_conn).await
    })
  });

  let (rbep_tx, rbep_rx) = bridge_session(needy_tx1, ReceiverStream::new(resp_rx1), mount_req, force_unmount.clone()).await.unwrap();
  let (_mounted, rbep_rx) = FsClient::read_mounted(rbep_rx).await.unwrap();
  let client = FsClient::with_connector(rbep_tx, rbep_rx, connector, Duration::from_secs(5));
  force_unmount.attach(&client);

  // In-flight call fails with EIO, but the mount is NOT cancelled.
  assert_eq!(client.getattr(1, None).await.unwrap_err(), EIO);
  assert!(!client.is_cancelled());

  // Subsequent call waits through reconnect and succeeds on the new session.
  let attr = client.getattr(1, None).await.unwrap();
  assert_eq!(attr.ino, 1);
  assert_eq!(attr.size, 77);
  assert!(!client.is_cancelled());
  assert_eq!(client.session_epoch(), 1);
  assert_eq!(attempts.load(Ordering::SeqCst), 2);
  assert_eq!(replayed_mount.lock().unwrap().as_ref(), Some(&expected_mount));
}
