//! `needy shell deactivate`: the `needy` shell function from
//! `needy shell init` runs it in the shell itself, so a call that reaches
//! this program came from a shell without that function.

use anyhow::Result;

use crate::cli::Context;

#[derive(clap::Args)]
pub struct Args {}

pub async fn run(_args: Args, _ctx: &Context) -> Result<i32> {
  Err(super::needs_function().into())
}
