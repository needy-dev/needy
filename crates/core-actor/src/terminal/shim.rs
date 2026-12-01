//! Guest `wl-paste` and `xclip` shims: parse the standard CLI invocations
//! used by Linux TUIs (including Claude Code) and query the actor's
//! `/run/needy/clipboard.sock`.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use needy_api_proto::v1::{ClipboardRequest, ClipboardResponse, ClipboardStatus};
use prost::Message as _;

use super::attachments::MAX_ATTACHMENT_BYTES;
use super::clipboard::{CLIPBOARD_TIMEOUT, MAX_IPC_FRAME};

/// Which standard Linux clipboard CLI the guest shim is impersonating.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
  WlPaste,
  Xclip,
}

impl Tool {
  /// Recognizes `wl-paste` or `xclip` from `argv[0]`.
  pub fn from_argv0(argv0: &str) -> Option<Self> {
    let name = Path::new(argv0).file_name()?.to_str()?;
    match name {
      "wl-paste" => Some(Self::WlPaste),
      "xclip" => Some(Self::Xclip),
      _ => None,
    }
  }
}

/// Parsed shim action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
  /// List available MIME types (`wl-paste --list-types` or `xclip -t TARGETS -o`).
  ListTypes { xclip_targets: bool },
  /// Read the first matching MIME type from the active client's clipboard.
  Read {
    mime_types: Vec<String>,
    /// Real `wl-paste` appends a trailing `\n` to text outputs unless `-n` /
    /// `--no-newline` is passed; binary/image outputs never get one.
    append_newline: bool,
  },
  /// Selection other than clipboard (e.g. X11 primary) — returns empty.
  EmptySelection,
  /// Write invocation (`xclip -i` / default xclip without `-o`).
  UnsupportedWrite,
  /// Print version banner and exit 0 (`wl-paste --version` / `xclip -version`).
  Version(&'static str),
}

/// Parses CLI arguments after `argv[0]` for `tool`.
pub fn parse_args(tool: Tool, args: &[String]) -> Result<Action, String> {
  match tool {
    Tool::WlPaste => parse_wl_paste(args),
    Tool::Xclip => parse_xclip(args),
  }
}

fn parse_wl_paste(args: &[String]) -> Result<Action, String> {
  let mut list_types = false;
  let mut no_newline = false;
  let mut primary = false;
  let mut mime: Option<String> = None;
  let mut i = 0;
  while i < args.len() {
    let arg = args[i].as_str();
    match arg {
      "-l" | "--list-types" => list_types = true,
      "-n" | "--no-newline" => no_newline = true,
      "-p" | "--primary" => primary = true,
      "-t" | "--type" => {
        i += 1;
        let Some(value) = args.get(i) else {
          return Err("wl-paste: --type requires a MIME type".into());
        };
        mime = Some(value.clone());
      }
      _ if arg.starts_with("--type=") => {
        mime = Some(arg.trim_start_matches("--type=").to_string());
      }
      _ if arg.len() > 2 && arg.starts_with("-t") => {
        mime = Some(arg[2..].to_string());
      }
      // Flags that carry no meaning for one-shot reads or have an ignored value.
      "-w" | "--watch" => return Err("wl-paste: --watch is not supported".into()),
      "-s" | "--seat" => {
        i += 1;
      }
      _ if arg.starts_with("--seat=") => {}
      "-v" | "--version" => return Ok(Action::Version("wl-paste (needy clipboard bridge)")),
      _ => {}
    }
    i += 1;
  }
  if primary {
    return Ok(Action::EmptySelection);
  }
  if list_types {
    return Ok(Action::ListTypes {
      xclip_targets: false,
    });
  }
  let mime_types = match mime {
    Some(value) => vec![value],
    None => vec!["text/plain;charset=utf-8".into(), "text/plain".into()],
  };
  Ok(Action::Read {
    mime_types,
    append_newline: !no_newline,
  })
}

fn parse_xclip(args: &[String]) -> Result<Action, String> {
  let mut read_mode = false;
  let mut write_mode = false;
  let mut selection = String::from("primary");
  let mut target: Option<String> = None;
  let mut i = 0;
  while i < args.len() {
    let arg = args[i].as_str();
    match arg {
      "-o" | "-out" => read_mode = true,
      "-i" | "-in" => write_mode = true,
      "-selection" | "-sel" => {
        i += 1;
        let Some(value) = args.get(i) else {
          return Err("xclip: -selection requires a selection name".into());
        };
        selection = value.clone();
      }
      "-t" | "-target" => {
        i += 1;
        let Some(value) = args.get(i) else {
          return Err("xclip: -t requires a target name".into());
        };
        target = Some(value.clone());
      }
      "-d" | "-display" | "-l" | "-loops" => {
        i += 1;
      }
      "-version" | "--version" => return Ok(Action::Version("xclip (needy clipboard bridge)")),
      _ => {}
    }
    i += 1;
  }
  if !read_mode || write_mode {
    return Ok(Action::UnsupportedWrite);
  }
  let sel = selection.to_ascii_lowercase();
  if !matches!(sel.as_str(), "clipboard" | "clip" | "c") {
    return Ok(Action::EmptySelection);
  }
  match target.as_deref() {
    Some("TARGETS") => Ok(Action::ListTypes {
      xclip_targets: true,
    }),
    Some("UTF8_STRING" | "STRING" | "TEXT") | None => Ok(Action::Read {
      mime_types: vec!["text/plain;charset=utf-8".into(), "text/plain".into()],
      append_newline: false,
    }),
    Some(mime) => Ok(Action::Read {
      mime_types: vec![mime.to_string()],
      append_newline: false,
    }),
  }
}

/// Runs the shim against `socket_path`, writing output to `stdout` / `stderr`,
/// and returns the process exit code.
pub fn run(tool: Tool, args: &[String], socket_path: &Path, stdout: &mut impl Write, stderr: &mut impl Write) -> i32 {
  let action = match parse_args(tool, args) {
    Ok(action) => action,
    Err(message) => {
      let _ = writeln!(stderr, "{message}");
      return 1;
    }
  };
  match action {
    Action::Version(banner) => {
      let _ = writeln!(stdout, "{banner}");
      let _ = stdout.flush();
      0
    }
    Action::UnsupportedWrite => {
      let _ = writeln!(stderr, "needy clipboard bridge supports reads only; use OSC 52 to write");
      1
    }
    Action::EmptySelection => {
      let _ = writeln!(stderr, "Nothing is copied");
      1
    }
    Action::ListTypes { xclip_targets } => {
      let response = match query_socket(socket_path, Vec::new(), 0) {
        Ok(response) => response,
        Err(message) => {
          let _ = writeln!(stderr, "{message}");
          return 1;
        }
      };
      if response.status() != ClipboardStatus::Ok || response.available_mime_types.is_empty() {
        let msg = if response.error.is_empty() {
          "Nothing is copied"
        } else {
          &response.error
        };
        let _ = writeln!(stderr, "{msg}");
        return 1;
      }
      if xclip_targets {
        let _ = writeln!(stdout, "TARGETS");
      }
      let mut has_utf8 = false;
      for mime in &response.available_mime_types {
        let _ = writeln!(stdout, "{mime}");
        if mime.starts_with("text/plain") {
          has_utf8 = true;
        }
      }
      if xclip_targets && has_utf8 {
        let _ = writeln!(stdout, "UTF8_STRING");
      }
      let _ = stdout.flush();
      0
    }
    Action::Read {
      mime_types,
      append_newline,
    } => {
      let response = match query_socket(socket_path, mime_types, MAX_ATTACHMENT_BYTES as u32) {
        Ok(response) => response,
        Err(message) => {
          let _ = writeln!(stderr, "{message}");
          return 1;
        }
      };
      if response.status() != ClipboardStatus::Ok {
        let msg = if response.error.is_empty() {
          "No matching clipboard content"
        } else {
          &response.error
        };
        let _ = writeln!(stderr, "{msg}");
        return 1;
      }
      if let Err(e) = stdout.write_all(&response.data) {
        let _ = writeln!(stderr, "clipboard write failed: {e}");
        return 1;
      }
      if append_newline && response.mime_type.starts_with("text/") && !response.data.ends_with(b"\n") {
        let _ = stdout.write_all(b"\n");
      }
      let _ = stdout.flush();
      0
    }
  }
}

/// Sends one synchronous IPC request over `socket_path` and decodes the reply.
pub fn query_socket(socket_path: &Path, mime_types: Vec<String>, max_bytes: u32) -> Result<ClipboardResponse, String> {
  let mut stream = UnixStream::connect(socket_path).map_err(|e| format!("cannot connect to clipboard bridge: {e}"))?;
  let timeout = Some(CLIPBOARD_TIMEOUT + Duration::from_secs(2));
  let _ = stream.set_read_timeout(timeout);
  let _ = stream.set_write_timeout(timeout);
  let req = ClipboardRequest {
    id: 0,
    mime_types,
    max_bytes,
  };
  let encoded = req.encode_to_vec();
  let len = u32::try_from(encoded.len()).map_err(|_| "clipboard request too large".to_string())?;
  stream.write_all(&len.to_be_bytes()).map_err(|e| format!("clipboard IPC write failed: {e}"))?;
  stream.write_all(&encoded).map_err(|e| format!("clipboard IPC write failed: {e}"))?;
  stream.flush().map_err(|e| format!("clipboard IPC flush failed: {e}"))?;

  let mut header = [0u8; 4];
  stream.read_exact(&mut header).map_err(|e| format!("clipboard IPC read failed: {e}"))?;
  let reply_len = u32::from_be_bytes(header) as usize;
  if reply_len > MAX_IPC_FRAME {
    return Err(format!("clipboard IPC reply exceeds limit ({reply_len} bytes)"));
  }
  let mut buf = vec![0u8; reply_len];
  stream.read_exact(&mut buf).map_err(|e| format!("clipboard IPC read failed: {e}"))?;
  ClipboardResponse::decode(buf.as_slice()).map_err(|e| format!("invalid clipboard IPC reply: {e}"))
}
