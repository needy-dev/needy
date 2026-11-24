//! `needy shell init`: prints the `needy` shell function through which
//! `activate` and `deactivate` change the current shell.

use std::io::IsTerminal;

use anyhow::Result;

use super::{Shell, script};
use crate::cli::Context;
use crate::output;

#[derive(clap::Args)]
pub struct Args {
  /// The shell that runs the code.
  #[arg(value_enum)]
  shell: Shell,
}

/// Prints the function, unless stdout is a terminal: then the code would
/// only be shown, and the user most likely left out `eval`.
pub async fn run(args: Args, _ctx: &Context) -> Result<i32> {
  let shell = args.shell;
  if std::io::stdout().is_terminal() {
    let name = shell.name();
    return Err(
      crate::diagnostics::Error::new("cli.invalid_arguments", "needy shell init prints shell code for your shell to run")
        .check(format!(
          "Run `eval \"$(needy shell init {name})\"`, or add that line to {}. To read the code, pipe it: `needy shell init {name} | less`.",
          shell.startup_file()
        ))
        .into(),
    );
  }
  output::out!("{}", script::init(shell))?;
  Ok(0)
}
