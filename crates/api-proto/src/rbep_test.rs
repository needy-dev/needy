use prost::Message;

use crate::rbep::v1::{ExecStart, Frame, SessionRequest, StreamOpen, frame, stream_open};

// The gRPC binding wraps each frame in `SessionRequest`; the WebSocket and
// stdio bindings carry the same `Frame` bytes directly (spec §3).
#[test]
fn grpc_binding_carries_the_same_frame() {
  let frame = Frame {
    stream: 1,
    body: Some(frame::Body::Open(StreamOpen {
      kind: Some(stream_open::Kind::Exec(ExecStart {
        argv: vec!["git".into(), "status".into()],
        cwd: "/work".into(),
        ..Default::default()
      })),
    })),
    extensions: [("dev.needy.run".to_string(), b"r-1".to_vec())].into(),
  };

  let wrapped = SessionRequest {
    frame: Some(frame.clone()),
  }
  .encode_to_vec();
  let unwrapped = SessionRequest::decode(wrapped.as_slice()).expect("decodes").frame;

  assert_eq!(unwrapped.as_ref(), Some(&frame));
  assert_eq!(Frame::decode(frame.encode_to_vec().as_slice()).expect("decodes"), frame);
}
