//! Startup phases that redraw in place on terminals and stay plain in pipes.
//! A timer lives only as long as its pending operation, never as a detached task.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};

#[derive(Clone)]
pub(crate) struct Startup {
  enabled: bool,
  interval: Duration,
  since: Instant,
  offset: Duration,
  display: Arc<Mutex<Option<ProgressBar>>>,
}

struct Feedback<'a>(&'a Startup);

impl Drop for Feedback<'_> {
  fn drop(&mut self) {
    self.0.clear();
  }
}

impl Startup {
  pub(crate) fn new(human: bool) -> Self {
    let seconds = std::env::var("NEEDY_STARTUP_TICK_SECONDS")
      .ok()
      .and_then(|value| value.parse::<f64>().ok())
      .filter(|value| value.is_finite() && *value > 0.0)
      .unwrap_or(5.0);
    Self {
      enabled: human && !super::is_quiet() && std::env::var_os("NEEDY_STARTUP_PROGRESS").is_some_and(|value| value == "1"),
      interval: Duration::from_secs_f64(seconds.max(0.01)),
      since: Instant::now(),
      offset: std::env::var("NEEDY_STARTUP_ORIGIN_MS")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|origin| *origin >= 0)
        .map(|origin| Duration::from_millis(needy_common::time::now_ms().saturating_sub(origin).max(0) as u64))
        .unwrap_or_default(),
      display: Arc::default(),
    }
  }

  fn message(&self, message: impl std::fmt::Display) -> String {
    // The launcher's epoch aligns independent local processes. Once aligned,
    // keep elapsed time monotonic even if the wall clock is adjusted.
    let elapsed = (self.offset + self.since.elapsed()).as_secs_f64();
    format!("[+{elapsed:.1}s] {message}")
  }

  pub(crate) fn enabled(&self) -> bool {
    self.enabled
  }

  /// Called before the relay writes child output, including during raw mode.
  pub(crate) fn clear(&self) {
    if let Some(bar) = self.display.lock().unwrap_or_else(|p| p.into_inner()).take() {
      bar.finish_and_clear();
    }
  }

  pub(crate) async fn wait<T, E>(&self, phase: &str, operation: impl Future<Output = Result<T, E>>) -> Result<T, E> {
    let since = Instant::now();
    tracing::debug!(phase, "exec startup: beginning phase");
    let terminal = self.enabled && super::stderr_animated();
    let feedback = Feedback(self);
    if self.enabled {
      if terminal {
        let bar = ProgressBar::with_draw_target(None, ProgressDrawTarget::stderr())
          .with_style(ProgressStyle::with_template("needy: {msg}").expect("startup progress template is valid"))
          .with_message(self.message(phase));
        bar.tick();
        *self.display.lock().unwrap_or_else(|p| p.into_inner()) = Some(bar);
      } else {
        super::message(self.message(phase));
      }
    }
    tokio::pin!(operation);
    let mut timer = tokio::time::interval_at(tokio::time::Instant::now() + self.interval, self.interval);
    let result = loop {
      tokio::select! {
        biased;
        result = &mut operation => break result,
        _ = timer.tick(), if self.enabled => {
          let message = self.message(format_args!("{phase}: still waiting ({:.1}s)", since.elapsed().as_secs_f64()));
          if terminal {
            if let Some(bar) = self.display.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
              bar.set_message(message);
            }
          } else {
            super::message(message);
          }
        }
      }
    };
    drop(feedback);
    tracing::debug!(phase, elapsed_ms = since.elapsed().as_millis(), failed = result.is_err(), "exec startup: phase finished");
    if self.enabled && result.is_err() {
      super::message(self.message(format_args!("{phase}: failed after {:.1}s", since.elapsed().as_secs_f64())));
    }
    result
  }

  pub(crate) async fn started(&self, flag: &AtomicBool) {
    self.wait_flag("Waiting for remote process start confirmation", flag).await;
  }

  pub(crate) async fn first_output(&self, flag: &AtomicBool) {
    self.wait_flag("Waiting for first process output", flag).await;
  }

  async fn wait_flag(&self, phase: &str, flag: &AtomicBool) {
    if flag.load(Ordering::Acquire) {
      return;
    }
    let result: Result<(), std::convert::Infallible> = self
      .wait(phase, async {
        while !flag.load(Ordering::Acquire) {
          tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
      })
      .await;
    let Ok(()) = result;
  }

  pub(crate) fn ready(&self, tty: bool) {
    if self.enabled {
      // The relay has entered raw mode. CRLF leaves the next frame at column 0.
      let carriage = if tty { "\r" } else { "" };
      let message = self.message("Remote process created; waiting for initial output.");
      super::stderr_ln(format_args!("{carriage}needy: {message}{carriage}"));
    }
    tracing::debug!("exec startup: remote process start confirmed");
  }
}
