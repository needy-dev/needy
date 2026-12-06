//! The `needy` binary: CLI, daemon, executor, and the actor guest supervisor and proxy.

// Commands print with `output::out!` and `outln!`, whose errors end a command
// quietly when stdout is closed; `print!` would panic instead.
#![warn(clippy::print_stdout)]

mod cli;
mod commands;
mod configuration;
mod connection;
mod diagnostics;
mod logging;
mod output;
mod paths;
mod proxy_command;
mod runs;

fn main() {
  // Inside an actor the same binary, injected as the guest needy, is the
  // init process, the exec proxy and the shims.
  #[cfg(target_os = "linux")]
  guest();
  std::process::exit(cli::run());
}

/// Becomes the actor's init, proxy or a shim when one of the base image's
/// stubs started it (the base ABI, `needy_core_actor::image::base`); actors
/// are Linux.
#[cfg(target_os = "linux")]
fn guest() {
  use needy_core_actor::contract::{GUEST, INIT_ARG};
  use needy_core_actor::guest;
  // The boot stub starts `/.needy/needy init` before /proc is mounted, so
  // argv says it; init started again as the user's program says so too.
  let mut args = std::env::args_os();
  let argv0 = args.next();
  if argv0.as_deref() == Some(std::ffi::OsStr::new(GUEST)) && args.next().as_deref() == Some(std::ffi::OsStr::new(INIT_ARG)) {
    guest::init_main();
  }
  // Clipboard shims (`/run/needy/tools/{wl-paste,xclip}`) are direct symlinks
  // to `/.needy/needy`.
  if let Some(argv0) = argv0.as_deref().and_then(|v| v.to_str())
    && let Some(tool) = needy_core_actor::terminal::ClipboardTool::from_argv0(argv0)
    && std::fs::read_link("/proc/self/exe").ok().as_deref() == Some(std::path::Path::new(GUEST))
  {
    guest::clipboard_main(tool);
  }
  // SAFETY: first thing in `main`, before any thread exists.
  if let Some(stub) = unsafe { guest::Stub::take() } {
    guest::stub_main(stub);
  }
}
