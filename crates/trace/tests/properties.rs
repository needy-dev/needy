use needy_trace::sink::memory::Memory;
use needy_trace::{Dispatch, Options, event};
use proptest::prelude::*;
use serde_json::value::RawValue;
use std::time::Duration;

fn raw(n: u64) -> Box<RawValue> {
  RawValue::from_string(format!("{{\"n\":{n}}}")).unwrap()
}

proptest! {
  #![proptest_config(ProptestConfig::with_cases(32))]

  #[test]
  fn dispatch_seq_is_strictly_monotonic_and_conserves_events_under_flush_and_timing(
    capacity in 1usize..16,
    ops in prop::collection::vec(0u8..4, 1..80),
  ) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async move {
      let sink = Memory::new();
      let reader = sink.clone();
      let dispatch = Dispatch::new(
        "prop-run",
        vec![Box::new(sink)],
        Options {
          capacity,
          version: 1,
          timing: true,
        },
      );
      let mut emitted = 0u64;
      for (i, op) in ops.into_iter().enumerate() {
        match op {
          0 | 1 => {
            dispatch.emit("test.event", raw(i as u64));
            emitted += 1;
          }
          2 => {
            dispatch.time("hook", Duration::from_micros(10));
          }
          _ => {
            // Queue an event immediately after initiating flush to stress ordering.
            let fut = dispatch.flush();
            dispatch.emit("test.after_flush", raw(i as u64));
            emitted += 1;
            fut.await;
          }
        }
      }
      dispatch.flush().await;
      drop(dispatch);
      // Give the worker a tick to exit cleanly.
      tokio::task::yield_now().await;

      let written = reader.events();
      let mut prev_seq: Option<u64> = None;
      let mut non_meta = 0u64;
      let mut dropped = 0u64;
      for ev in written.iter() {
        if let Some(prev) = prev_seq {
          prop_assert!(
            ev.seq > prev,
            "non-monotonic seq: prev={prev}, curr={} (kind={})",
            ev.seq,
            ev.kind
          );
        }
        prev_seq = Some(ev.seq);
        if ev.kind == event::GAP {
          let v: serde_json::Value = serde_json::from_str(ev.payload.get()).unwrap();
          dropped += v["dropped"].as_u64().unwrap();
        } else if ev.kind != event::TIMING {
          non_meta += 1;
        }
      }
      prop_assert_eq!(non_meta + dropped, emitted);
      Ok(())
    })?;
  }
}
