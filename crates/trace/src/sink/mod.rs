//! Where events go. The dispatch worker owns its sinks and calls them one
//! event at a time, in order.

#[cfg(feature = "jsonl")]
pub mod jsonl;
#[cfg(feature = "memory")]
pub mod memory;
#[cfg(feature = "sqlite")]
pub mod sqlite;

use crate::{Error, Event};

#[async_trait::async_trait]
pub trait Sink: Send {
  async fn write(&mut self, event: &Event) -> Result<(), Error>;

  /// Writes a batch of events in order. Sinks with transactional storage
  /// override this to amortize commit overhead across bursts.
  async fn write_batch(&mut self, events: &[Event]) -> Result<(), Error> {
    for event in events {
      self.write(event).await?;
    }
    Ok(())
  }

  /// Makes what was written durable or visible to readers.
  async fn flush(&mut self) -> Result<(), Error> {
    Ok(())
  }
}
