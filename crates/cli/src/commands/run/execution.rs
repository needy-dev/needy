//! Automatic client execution holder. A detached child inherits this process's
//! OS account; control credentials never confer authority to become another user.

use crate::{cli::Context, connection::Resolved};
use anyhow::{Context as _, Result};
use needy_api_client::Client;
use needy_api_client::proto::v1::PrepareClientExecutionRequest;
use needy_api_server::control::RunnerHost;
use needy_api_server::protocol::domain::proto_runner_host;
use needy_daemon::runner::ClientExecutionConfig;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

#[cfg(unix)]
struct HolderChild(std::process::Child);

#[cfg(unix)]
impl HolderChild {
  fn kill(&mut self) -> std::io::Result<()> {
    self.0.kill()
  }

  fn wait(&mut self) -> std::io::Result<()> {
    self.0.wait().map(|_| ())
  }
}

#[cfg(windows)]
struct HolderChild(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl HolderChild {
  fn kill(&mut self) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::System::Threading::TerminateProcess;
    // SAFETY: self.0 is a valid process handle owned exclusively by HolderChild.
    let ok = unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
    if ok == 0 {
      return Err(std::io::Error::last_os_error());
    }
    Ok(())
  }

  fn wait(&mut self) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    // SAFETY: self.0 is a valid process handle owned exclusively by HolderChild.
    let status = unsafe { WaitForSingleObject(self.0.as_raw_handle(), INFINITE) };
    if status == u32::MAX {
      return Err(std::io::Error::last_os_error());
    }
    Ok(())
  }
}

pub(super) struct Holder {
  pub capability: String,
  child: Option<HolderChild>,
  directory: PathBuf,
  kept: bool,
}

impl Holder {
  pub fn keep(&mut self) {
    // std::process::Child has no kill-on-drop. The holder now belongs to the
    // invocation; its runtime directory is reclaimed by the child.
    // Transfer wait ownership independently of the CLI's attach lifetime.
    // Keeping work alive must not leave an exited child without a waiter.
    if let Some(mut child) = self.child.take() {
      std::thread::spawn(move || {
        if let Err(error) = child.wait() {
          tracing::warn!("cannot reap the client execution holder: {error}");
        }
      });
    }
    self.kept = true;
  }
}

impl Drop for Holder {
  fn drop(&mut self) {
    if self.kept {
      return;
    }
    if let Some(child) = &mut self.child {
      if let Err(error) = child.kill() {
        tracing::debug!("cannot stop failed creation's execution holder: {error}");
      }
      if let Err(error) = child.wait() {
        tracing::warn!("cannot reap failed creation's execution holder: {error}");
      }
    }
    if let Err(error) = std::fs::remove_dir_all(&self.directory)
      && error.kind() != std::io::ErrorKind::NotFound
    {
      tracing::warn!("cannot remove failed holder runtime directory: {error}");
    }
  }
}

#[cfg(unix)]
fn spawn_holder(exe: &Path, directory: &Path, payload: &[u8]) -> Result<HolderChild> {
  use std::os::unix::process::CommandExt as _;
  use std::process::{Command, Stdio};

  let mut command = Command::new(exe);
  command
    .args(["run", "execution-holder", "--startup-stdin", "--directory"])
    .arg(directory)
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
  // SAFETY: setsid is async-signal-safe and touches no Rust state after fork.
  unsafe {
    command.pre_exec(|| {
      if libc::setsid() == -1 {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }
  let mut child = command.spawn().context("cannot launch this account's client execution holder")?;
  // Deliver the startup capability and headers exclusively over the anonymous
  // stdin pipe so no secret touches the filesystem or process environment.
  let mut stdin = child.stdin.take().context("client execution holder stdin pipe missing")?;
  let write_result = stdin.write_all(payload);
  drop(stdin);
  if let Err(error) = write_result {
    let _ = child.kill();
    let _ = child.wait();
    return Err(error).context("cannot send startup configuration to client execution holder");
  }
  Ok(HolderChild(child))
}

/// Quote one argument for Windows `CommandLineToArgvW` / MSVCRT parsing.
///
/// Reference: https://learn.microsoft.com/en-us/cpp/c-language/parsing-c-command-line-arguments (retrieved 2026-11-28)
#[cfg(any(windows, test))]
fn quote_windows_arg(arg: &str) -> String {
  if !arg.is_empty() && !arg.bytes().any(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'"')) {
    return arg.to_owned();
  }
  let mut out = String::with_capacity(arg.len() + 2);
  out.push('"');
  let mut backslashes = 0usize;
  for ch in arg.chars() {
    match ch {
      '\\' => backslashes += 1,
      '"' => {
        for _ in 0..(backslashes * 2 + 1) {
          out.push('\\');
        }
        backslashes = 0;
        out.push('"');
      }
      _ => {
        for _ in 0..backslashes {
          out.push('\\');
        }
        backslashes = 0;
        out.push(ch);
      }
    }
  }
  for _ in 0..(backslashes * 2) {
    out.push('\\');
  }
  out.push('"');
  out
}

#[cfg(windows)]
fn spawn_holder(exe: &Path, directory: &Path, payload: &[u8]) -> Result<HolderChild> {
  let exe_str = exe.to_str().context("needy executable path is not valid UTF-8")?;
  let dir_str = directory.to_str().context("holder runtime directory path is not valid UTF-8")?;
  let args = [
    exe_str,
    "run",
    "execution-holder",
    "--startup-stdin",
    "--directory",
    dir_str,
  ];
  spawn_windows_with_handle_list(exe, &args, payload)
}

/// Spawn a detached Windows child process that inherits ONLY its anonymous
/// `stdin` pipe read end and `NUL` for `stdout`/`stderr`.
///
/// NOTICE: `std::process::Command::spawn()` sets `bInheritHandles = TRUE`
/// without `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, causing detached children to
/// inherit the parent's redirected stdout/stderr pipes (for example PowerShell
/// capture pipes) and stall callers until the holder exits. Restricting the
/// handle list to `[stdin_read, nul]` prevents all parent handle leakage.
///
/// Reference: https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute (retrieved 2026-11-28)
#[cfg(windows)]
fn spawn_windows_with_handle_list(exe: &Path, args: &[&str], stdin_payload: &[u8]) -> Result<HolderChild> {
  use std::ffi::OsStr;
  use std::os::windows::ffi::OsStrExt as _;
  use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
  use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
  };
  use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
  use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
  use windows_sys::Win32::System::Pipes::CreatePipe;
  use windows_sys::Win32::System::Threading::{
    CREATE_NEW_PROCESS_GROUP, CreateProcessW, DETACHED_PROCESS, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
  };

  struct AttrListGuard {
    _buf: Vec<u64>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
  }
  impl Drop for AttrListGuard {
    fn drop(&mut self) {
      // SAFETY: ptr was initialized by InitializeProcThreadAttributeList.
      unsafe { DeleteProcThreadAttributeList(self.ptr) };
    }
  }

  let inheritable_sa = SECURITY_ATTRIBUTES {
    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
    lpSecurityDescriptor: std::ptr::null_mut(),
    bInheritHandle: 1,
  };

  let mut read_raw: HANDLE = std::ptr::null_mut();
  let mut write_raw: HANDLE = std::ptr::null_mut();
  // SAFETY: valid out pointers and SECURITY_ATTRIBUTES.
  if unsafe { CreatePipe(&mut read_raw, &mut write_raw, &inheritable_sa, 0) } == 0 {
    return Err(std::io::Error::last_os_error()).context("cannot create holder startup pipe");
  }
  // SAFETY: CreatePipe returned fresh owned handles.
  let stdin_read = unsafe { OwnedHandle::from_raw_handle(read_raw) };
  let stdin_write = unsafe { OwnedHandle::from_raw_handle(write_raw) };
  // Ensure the write end is never inherited by the child.
  // SAFETY: stdin_write is a valid pipe handle.
  if unsafe { SetHandleInformation(stdin_write.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
    return Err(std::io::Error::last_os_error()).context("cannot mark holder startup pipe write end non-inheritable");
  }

  let nul_wide: Vec<u16> = OsStr::new("NUL").encode_wide().chain(Some(0)).collect();
  // SAFETY: null-terminated UTF-16 path and valid SECURITY_ATTRIBUTES.
  let nul_raw = unsafe {
    CreateFileW(
      nul_wide.as_ptr(),
      GENERIC_READ | GENERIC_WRITE,
      FILE_SHARE_READ | FILE_SHARE_WRITE,
      &inheritable_sa,
      OPEN_EXISTING,
      FILE_ATTRIBUTE_NORMAL,
      std::ptr::null_mut(),
    )
  };
  if nul_raw == INVALID_HANDLE_VALUE {
    return Err(std::io::Error::last_os_error()).context("cannot open NUL for holder stdio");
  }
  // SAFETY: CreateFileW returned a fresh owned handle.
  let nul = unsafe { OwnedHandle::from_raw_handle(nul_raw) };

  let mut attr_size: usize = 0;
  // SAFETY: first call queries required byte size for 1 attribute.
  unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attr_size) };
  anyhow::ensure!(attr_size > 0, "InitializeProcThreadAttributeList returned zero size");
  let mut attr_buf = vec![0u64; attr_size.div_ceil(std::mem::size_of::<u64>())];
  let attr_ptr = attr_buf.as_mut_ptr().cast();
  // SAFETY: attr_buf is aligned and has at least attr_size bytes.
  if unsafe { InitializeProcThreadAttributeList(attr_ptr, 1, 0, &mut attr_size) } == 0 {
    return Err(std::io::Error::last_os_error()).context("InitializeProcThreadAttributeList failed");
  }
  let attr_list = AttrListGuard {
    _buf: attr_buf,
    ptr: attr_ptr,
  };

  let mut handles: [HANDLE; 2] = [stdin_read.as_raw_handle(), nul.as_raw_handle()];
  // SAFETY: handles stays live on the stack until after CreateProcessW returns.
  if unsafe {
    UpdateProcThreadAttribute(
      attr_list.ptr,
      0,
      PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
      handles.as_mut_ptr().cast(),
      std::mem::size_of_val(&handles),
      std::ptr::null_mut(),
      std::ptr::null(),
    )
  } == 0
  {
    return Err(std::io::Error::last_os_error()).context("UpdateProcThreadAttribute(HANDLE_LIST) failed");
  }

  // SAFETY: zeroed STARTUPINFOEXW is valid before setting cb and fields.
  let mut startup_ex: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
  startup_ex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
  startup_ex.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
  startup_ex.StartupInfo.hStdInput = stdin_read.as_raw_handle();
  startup_ex.StartupInfo.hStdOutput = nul.as_raw_handle();
  startup_ex.StartupInfo.hStdError = nul.as_raw_handle();
  startup_ex.lpAttributeList = attr_list.ptr;

  let exe_wide: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
  let cmdline_str = args.iter().map(|arg| quote_windows_arg(arg)).collect::<Vec<_>>().join(" ");
  let mut cmdline_wide: Vec<u16> = OsStr::new(&cmdline_str).encode_wide().chain(Some(0)).collect();

  // SAFETY: zeroed PROCESS_INFORMATION receives output handles.
  let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
  let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | EXTENDED_STARTUPINFO_PRESENT;
  // SAFETY: all pointers remain live for the duration of CreateProcessW.
  let ok = unsafe {
    CreateProcessW(
      exe_wide.as_ptr(),
      cmdline_wide.as_mut_ptr(),
      std::ptr::null(),
      std::ptr::null(),
      1,
      flags,
      std::ptr::null(),
      std::ptr::null(),
      &startup_ex.StartupInfo,
      &mut proc_info,
    )
  };
  if ok == 0 {
    return Err(std::io::Error::last_os_error()).context("cannot launch this account's client execution holder");
  }

  // Close the primary thread handle immediately; retain only the process handle.
  // SAFETY: CreateProcessW succeeded and populated hThread and hProcess.
  unsafe { CloseHandle(proc_info.hThread) };
  let mut child = HolderChild(unsafe { OwnedHandle::from_raw_handle(proc_info.hProcess) });

  // Drop the parent's copies of child handles before writing startup payload.
  drop(attr_list);
  drop(stdin_read);
  drop(nul);

  let mut stdin_file = std::fs::File::from(stdin_write);
  let write_result = stdin_file.write_all(stdin_payload);
  drop(stdin_file);
  if let Err(error) = write_result {
    let _ = child.kill();
    let _ = child.wait();
    return Err(error).context("cannot send startup configuration to client execution holder");
  }
  Ok(child)
}

pub(super) async fn launch(ctx: &Context, selection: &Resolved, client: &Client) -> Result<Holder> {
  let reserved = client
    .runs()
    .prepare_client_execution(PrepareClientExecutionRequest {
      host: Some(proto_runner_host(&RunnerHost {
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        home: needy_core_executor::driver::home(),
        cpu: Default::default(),
      })),
    })
    .await
    .map_err(needy_api_client::Error::from)?
    .into_inner();
  let directory = ctx.paths()?.runtime.join("client-executions").join(uuid::Uuid::new_v4().simple().to_string());
  #[cfg(unix)]
  needy_api_server::create_private_dir(&directory)?;
  #[cfg(not(unix))]
  std::fs::create_dir_all(&directory)?;
  let directory = directory.canonicalize()?;
  let mut holder = Holder {
    capability: reserved.capability.clone(),
    child: None,
    directory: directory.clone(),
    kept: false,
  };
  let (control, command) = match (&selection.address, &selection.proxy_command) {
    (None, Some(argv)) => match crate::proxy_command::ensure_address(argv).await {
      Some(mux_addr) => (Some(mux_addr), None),
      None => (None, Some(argv.clone())),
    },
    (addr, cmd) => (addr.clone(), cmd.clone()),
  };
  let config = ClientExecutionConfig {
    control,
    command,
    headers: selection.headers().clone(),
    holder: reserved.holder,
    capability: reserved.capability.clone(),
    run: reserved.run_id,
    directory: directory.clone(),
  };
  let payload = serde_json::to_vec(&config)?;
  let exe = std::env::current_exe().context("cannot locate needy for client execution")?;
  holder.child = Some(spawn_holder(&exe, &directory, &payload)?);
  Ok(holder)
}

fn parse_startup(bytes: &[u8], directory: &Path) -> Result<ClientExecutionConfig> {
  let config: ClientExecutionConfig = serde_json::from_slice(bytes).context("cannot parse holder startup")?;
  let expected = directory.canonicalize().context("cannot resolve holder runtime directory")?;
  anyhow::ensure!(expected == config.directory, "holder runtime directory does not match startup configuration");
  Ok(config)
}

pub(super) async fn serve(startup_stdin: bool, directory: &Path) -> Result<i32> {
  anyhow::ensure!(startup_stdin, "execution-holder requires --startup-stdin");
  // Client execution holders serve `FsService` and routed exec streams just
  // like long-lived runners; raise macOS's 256-fd soft cap so walking broad
  // `host_fs` directories (e.g. `/private/tmp`) does not hit `EMFILE`.
  crate::commands::daemon::raise_nofile_limit();
  let mut bytes = Vec::new();
  std::io::stdin().read_to_end(&mut bytes).context("cannot read holder startup from stdin")?;
  let config = parse_startup(&bytes, directory)?;
  let directory = config.directory.clone();
  let served = needy_daemon::runner::serve_client_execution(config).await;
  if let Err(error) = std::fs::remove_dir_all(&directory)
    && error.kind() != std::io::ErrorKind::NotFound
  {
    tracing::warn!("cannot remove client execution holder directory: {error}");
  }
  served?;
  Ok(0)
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::collections::BTreeMap;

  fn sample_config(directory: PathBuf) -> ClientExecutionConfig {
    ClientExecutionConfig {
      control: Some("tcp://127.0.0.1:9000".into()),
      command: None,
      headers: BTreeMap::new(),
      holder: "client-1234567890ab".into(),
      capability: "needy-runner.client-1234567890ab.secret".into(),
      run: "run-1234567890ab".into(),
      directory,
    }
  }

  #[test]
  fn parse_startup_accepts_matching_runtime_directory() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = dir.path().canonicalize().unwrap();
    let payload = serde_json::to_vec(&sample_config(canonical.clone())).unwrap();
    let parsed = parse_startup(&payload, dir.path()).unwrap();
    assert_eq!(parsed.directory, canonical);
    assert_eq!(parsed.holder, "client-1234567890ab");
  }

  #[test]
  fn parse_startup_rejects_mismatched_runtime_directory() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let payload = serde_json::to_vec(&sample_config(dir_a.path().canonicalize().unwrap())).unwrap();
    let error = parse_startup(&payload, dir_b.path()).err().expect("mismatched directory must fail");
    assert!(error.to_string().contains("does not match startup configuration"), "{error:#}");
  }

  #[test]
  fn parse_startup_rejects_invalid_payload() {
    let dir = tempfile::tempdir().unwrap();
    let error = parse_startup(b"{not-json", dir.path()).err().expect("invalid payload must fail");
    assert!(error.to_string().contains("cannot parse holder startup"), "{error:#}");
  }

  #[test]
  fn quote_windows_arg_handles_spaces_quotes_and_trailing_backslashes() {
    assert_eq!(quote_windows_arg("plain"), "plain");
    assert_eq!(quote_windows_arg(""), r#""""#);
    assert_eq!(quote_windows_arg(r#"C:\Users\my name\dir\"#), r#""C:\Users\my name\dir\\""#);
    assert_eq!(quote_windows_arg(r#"a\"b"#), r#""a\\\"b""#);
    assert_eq!(quote_windows_arg(r#"\\?\C:\Users\needy\client-executions\abc"#), r#"\\?\C:\Users\needy\client-executions\abc"#);
  }

  // ROOT CAUSE:
  //
  // If `execution-holder` is spawned on Windows via `std::process::Command`
  // with `Stdio::piped()`, `CreateProcessW(..., bInheritHandles = TRUE)`
  // without `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` duplicates every inheritable
  // handle in the parent process (such as PowerShell's stdout pipe) into the
  // detached holder, stalling callers until the holder exits.
  //
  // Before the fix, dropping the parent's pipe write end did not produce EOF
  // while the detached child was still running.
  // The fix restricts inheritance to `[stdin_read, nul]`.
  #[cfg(windows)]
  #[test]
  fn windows_spawn_does_not_inherit_parent_pipe_handles() {
    use std::os::windows::io::{FromRawHandle as _, OwnedHandle};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::CreatePipe;

    let sa = SECURITY_ATTRIBUTES {
      nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
      lpSecurityDescriptor: std::ptr::null_mut(),
      bInheritHandle: 1,
    };
    let mut read_raw: HANDLE = std::ptr::null_mut();
    let mut write_raw: HANDLE = std::ptr::null_mut();
    // SAFETY: valid pointers.
    assert_ne!(unsafe { CreatePipe(&mut read_raw, &mut write_raw, &sa, 0) }, 0);
    // SAFETY: CreatePipe returned fresh owned handles.
    let mut parent_read = std::fs::File::from(unsafe { OwnedHandle::from_raw_handle(read_raw) });
    let parent_write = unsafe { OwnedHandle::from_raw_handle(write_raw) };

    let comspec = std::env::var_os("COMSPEC").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
    let comspec_str = comspec.to_str().unwrap();
    let mut child = spawn_windows_with_handle_list(&comspec, &[comspec_str, "/C", "ping", "-n", "4", "127.0.0.1"], b"").unwrap();

    // Dropping the parent's write handle must immediately yield EOF on
    // parent_read even though the child stays alive for ~3 seconds.
    drop(parent_write);
    let mut buf = [0u8; 16];
    let n = parent_read.read(&mut buf).unwrap();
    assert_eq!(n, 0, "detached child must not inherit unrelated parent pipe handles");

    let _ = child.kill();
    let _ = child.wait();
  }
}
