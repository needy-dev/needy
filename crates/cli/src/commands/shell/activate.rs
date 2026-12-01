//! `needy shell activate`: prints the activation script that the `needy`
//! shell function from `needy shell init` runs in the current shell.

use std::path::PathBuf;

use anyhow::Result;

use super::sandboxed::SandboxedCommand;
use super::{Shell, script};
use crate::cli::{ConnectionArgs, Context};
use crate::output;

#[derive(clap::Args)]
pub struct Args {
  #[command(flatten)]
  pub(crate) connection: ConnectionArgs,
  /// Profile whose driving program this shell runs in a sandbox (`builtin:NAME`, a name in `profiles/`, or a file).
  #[arg(short = 'f', long)]
  profile: PathBuf,
  /// Print the activation script for SHELL.
  ///
  /// The function `needy shell init` prints passes it; without it, the call
  /// did not come through that function.
  #[arg(long, value_name = "SHELL", value_enum, hide = true)]
  print: Option<Shell>,
}

pub async fn run(args: Args, ctx: &Context) -> Result<i32> {
  let Some(shell) = args.print else {
    return Err(super::needs_function().into());
  };
  let command = SandboxedCommand::resolve(&args.profile, ctx)?;
  // stderr: the function runs only what goes to stdout.
  output::message(format_args!("{} -> profile {} (needy shell deactivate restores it)", command.name, args.profile.display()));
  let script = match shell {
    Shell::Zsh | Shell::Bash => script::activation(&command),
  };
  output::out!("{script}")?;
  Ok(0)
}
