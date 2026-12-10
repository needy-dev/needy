//! Executor endpoints: machines that serve an executor's commands and files
//! over RBEP, the remote exec protocol (`boxide-proto` / `boxide-rbep`, spec
//! `docs/ai/references/architecture/2026-11-27-rbep-protocol-spec.md`). This
//! is the client side: a session over a byte transport, and an
//! [`Executor`](crate::Executor) whose commands and files an endpoint serves.

pub mod executor;
mod fs;
pub use boxide_rbep as session;

pub use boxide_rbep::{Hello, Session, SessionError};
pub use executor::{CommandConnector, Connector, EndpointExecutor, UnixConnector, connector_from_address};
