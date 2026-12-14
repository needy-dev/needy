//! The matrix: its dimensions, and the cells that cover them.
//!
//! The full product of every dimension is thousands of runs, most of them
//! testing the same code twice. The matrix is a covering set instead: for
//! every actor driver, each value of each dimension appears in at least one
//! cell, and the combinations that hid the bugs this harness was written for
//! are cells of their own (nested copy-in, mirror-out with a filter for every
//! way a run ends, an executor's mirror-out, a renamed user on a container
//! executor). The design note lists them:
//! `docs/ai/references/architecture/2026-11-13-e2e-harness-design.md`.

use std::fmt;

pub use super::transport::Transport;

/// Where a cell can run at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
  Any,
  Linux,
  Macos,
}

impl Platform {
  pub fn this() -> Self {
    if cfg!(target_os = "linux") {
      Platform::Linux
    } else if cfg!(target_os = "macos") {
      Platform::Macos
    } else {
      // Unreachable in practice: the harness is Unix only, and other Unixes
      // run neither driver family.
      Platform::Any
    }
  }

  fn name(self) -> &'static str {
    match self {
      Platform::Any => "any platform",
      Platform::Linux => "Linux",
      Platform::Macos => "macOS",
    }
  }

  /// Where both `self` and `other` hold, or `None` when nowhere does.
  fn and(self, other: Platform) -> Option<Platform> {
    match (self, other) {
      (Platform::Any, p) | (p, Platform::Any) => Some(p),
      (a, b) if a == b => Some(a),
      _ => None,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Oci {
  Runc,
  Runsc,
}

impl Oci {
  pub fn name(self) -> &'static str {
    match self {
      Oci::Runc => "runc",
      Oci::Runsc => "runsc",
    }
  }
}

/// The actor driver dimension. `Host` is the cells without an actor:
/// `needy proc exec --host` and `needy fs cp` against the control daemon's own native
/// executor, which need no VM or engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Driver {
  Host,
  Firecracker,
  Container(Oci),
  Vz,
  AppleContainer,
}

impl Driver {
  pub const ACTORS: [Driver; 5] = [
    Driver::Firecracker,
    Driver::Container(Oci::Runc),
    Driver::Container(Oci::Runsc),
    Driver::Vz,
    Driver::AppleContainer,
  ];

  /// The name in cell IDs: the profile's `actor.driver`, with the OCI
  /// runtime for `linux-container`.
  pub fn name(self) -> String {
    match self {
      Driver::Host => "none".into(),
      Driver::Firecracker => "linux-firecracker".into(),
      Driver::Container(oci) => format!("linux-container.{}", oci.name()),
      Driver::Vz => "macos-vz".into(),
      Driver::AppleContainer => "macos-apple-container".into(),
    }
  }

  /// The profile's `actor.driver`.
  pub fn profile_name(self) -> &'static str {
    match self {
      Driver::Host => "",
      Driver::Firecracker => "linux-firecracker",
      Driver::Container(_) => "linux-container",
      Driver::Vz => "macos-vz",
      Driver::AppleContainer => "macos-apple-container",
    }
  }

  pub fn platform(self) -> Platform {
    match self {
      Driver::Host => Platform::Any,
      // NOTICE: `linux-container` is detected wherever an engine answers,
      // a Mac with Docker Desktop or OrbStack included, but its channels are
      // host Unix sockets bind-mounted into the container, which only work
      // where the container shares the daemon's kernel (the NOTICE in
      // `crates/core-actor/src/driver/linux_container/mod.rs`). Its cells
      // are Linux cells.
      Driver::Firecracker | Driver::Container(_) => Platform::Linux,
      Driver::Vz | Driver::AppleContainer => Platform::Macos,
    }
  }

  /// Whether the driver presents sensors and the overheat fault (README's
  /// driver table: ❌ for `macos-apple-container`).
  fn has_sensors(self) -> bool {
    !matches!(self, Driver::AppleContainer | Driver::Host)
  }
}

/// The terminal dimension: how the driving program meets a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Terminal {
  /// No terminal: `run create` alone, output in the actor's console.
  None,
  /// `run create -t`, then `run attach` later, detach, attach again.
  Later,
  /// `run create -it`: attached at once; the create returns the program's
  /// exit code.
  Now,
}

impl Terminal {
  pub fn name(self) -> &'static str {
    match self {
      Terminal::None => "none",
      Terminal::Later => "t",
      Terminal::Now => "it",
    }
  }
}

/// How a run ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
  /// The driving program exits.
  Exit,
  /// `needy run stop`.
  Stop,
  /// `needy run stop --now`, when this needy has it.
  StopNow,
  /// The actual actor VM/container is forcibly ended while control remains
  /// available; control loss belongs to the lifecycle continuity journey.
  RuntimeKill,
}

impl End {
  pub fn name(self) -> &'static str {
    match self {
      End::Exit => "exit",
      End::Stop => "stop",
      End::StopNow => "stop-now",
      End::RuntimeKill => "runtime-kill",
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Executor {
  Native,
  Container,
}

impl Executor {
  pub fn name(self) -> &'static str {
    match self {
      Executor::Native => "native",
      Executor::Container => "linux-container",
    }
  }

  pub fn platform(self) -> Platform {
    match self {
      Executor::Native => Platform::Any,
      // NOTICE: the executor's socket sits in a bind-mounted directory,
      // which works only where the container shares the daemon's kernel
      // (`crates/core-executor/src/driver/linux_container/mod.rs`).
      Executor::Container => Platform::Linux,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum User {
  /// `agent`, 1000:1000, as the base image has it.
  Default,
  /// `bob`, 1001:1001: a name and IDs the image does not have.
  Renamed,
}

impl User {
  pub fn name(self) -> &'static str {
    match self {
      User::Default => "default",
      User::Renamed => "renamed",
    }
  }

  pub fn account(self) -> (&'static str, u32) {
    match self {
      User::Default => ("agent", 1000),
      User::Renamed => ("bob", 1001),
    }
  }
}

/// Where the actor's workspace comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workspace {
  Executor(Executor),
  Host,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
  Exec,
  File,
  Net,
  Sensor,
  /// `needy run chaos add` while the run is live.
  Added,
}

impl Fault {
  fn name(self) -> &'static str {
    match self {
      Fault::Exec => "exec",
      Fault::File => "file",
      Fault::Net => "net",
      Fault::Sensor => "sensor",
      Fault::Added => "chaos-add",
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Net {
  Allow,
  Deny,
  Service,
}

impl Net {
  fn name(self) -> &'static str {
    match self {
      Net::Allow => "allow",
      Net::Deny => "deny",
      Net::Service => "service",
    }
  }
}

/// Where the runner of a runner cell runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerAt {
  /// A second needy on this host, `daemon --mode runner`, joined to the
  /// control daemon's loopback port over a transport (the transport
  /// dimension, `super::transport`).
  Local(Transport),
  /// A Windows machine over ssh (`--windows-runner`), joined through a
  /// reverse tunnel to the control daemon's loopback port.
  Windows,
}

impl RunnerAt {
  fn name(self) -> &'static str {
    match self {
      RunnerAt::Local(_) => "local",
      RunnerAt::Windows => "windows",
    }
  }
}

/// Where the invocation that supplies execution runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAt {
  Local,
  Remote,
}

/// The real resource and process lifetime boundaries, independent of a viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
  Continuity,
  ActorLoss,
}

impl Lifecycle {
  fn name(self) -> &'static str {
    match self {
      Self::Continuity => "continuity",
      Self::ActorLoss => "actor-loss",
    }
  }
}

/// What a cell exercises. Each scenario fixes the dimensions it does not
/// vary itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
  /// Opt-in user service lifecycle on this platform manager.
  Service,
  /// Image definitions (`run:` layers, `env`/`PATH`), `image build`, `image edit`,
  /// lockfile commits, and `image rollback`.
  Image,
  /// Dev Container feature layers: OCI fetch, `install.sh` build session,
  /// lockfile feature pinning, `containerEnv` / `PATH`, and cached rebuild.
  ImageFeature,
  /// Routing to a native executor on a runner that joined the control
  /// plane, and `needy proc exec --runner`.
  Runner(RunnerAt),
  /// Public CLI creation supplies a same-account native execution holder.
  ClientExecution(ClientAt),
  /// The original driving program across viewer/control loss, or actual runtime loss.
  Lifecycle(Lifecycle),
  /// Copy-in from the host into the actor, nested and single-level; mirror-out
  /// from the actor with and without a filter.
  ActorFiles,
  /// Copy-in from the host into an executor, nested and single-level;
  /// mirror-out from it with and without a filter.
  ExecutorFiles,
  Workspace(Workspace),
  /// File and populated-directory mounts over a sync directory.
  FileMount,
  /// Routed and local placement, exit codes, a denied command.
  Routing,
  Chaos(Fault),
  Network(Net),
  /// `whoami`, `id`, `HOME` and `getent` in the actor and on an executor.
  Identity,
  /// The terminal modes with a program that reads a line.
  Terminal,
  /// Independent programs and Unix socket IPC inside one long-lived actor.
  ActorPrograms,
  /// Actor session startup and cleanup while /tmp is served by FUSE.
  ActorProgramsHybridTmp,
  /// What agents do without an account: nested config under the home,
  /// routed shells, input on a terminal, waiting to be stopped, and its
  /// login kept across two runs.
  FakeAgent,
  /// A TUI fidelity case from `super::tui`, by its index there.
  Tui(usize),
  /// `needy proc exec --host` outside any run: exit codes, a terminal, JSON output.
  HostExec,
  /// `needy fs cp` outside any run, into a nested directory and back.
  HostCopy,
  /// Control daemon without KVM, static-credential runner with activity hook,
  /// and outbound `needy actor serve` Firecracker bridge.
  RemoteActorHost,
}

/// One cell: a scenario with every dimension fixed.
#[derive(Debug, Clone)]
pub struct Cell {
  pub driver: Driver,
  pub scenario: Scenario,
  pub terminal: Terminal,
  pub end: End,
  /// The executor the scenario routes to, if it has one.
  pub executor: Option<Executor>,
  pub user: User,
  /// The daemon runs as root. No cell needs it today (see the design
  /// note); the field keeps the dimension visible in the output.
  // TODO(e2e-root): no cell runs its daemon as root. A cell that genuinely
  // needs root (an operator-only option, a privileged mount) sets this, and
  // the runner then needs `sudo -n`; add it with that cell, with the owner.
  pub root: bool,
}

impl Cell {
  fn new(driver: Driver, scenario: Scenario) -> Self {
    // Scenarios that route somewhere route to a native executor unless the
    // cell says otherwise; the others have none.
    let executor = match scenario {
      Scenario::Service
      | Scenario::Image
      | Scenario::ImageFeature
      | Scenario::Terminal
      | Scenario::ActorPrograms
      | Scenario::Tui(_)
      | Scenario::Network(_)
      | Scenario::Workspace(Workspace::Host) => None,
      Scenario::Chaos(Fault::Net | Fault::Sensor) => None,
      _ => Some(Executor::Native),
    };
    Self {
      driver,
      scenario,
      terminal: Terminal::None,
      end: End::Exit,
      executor,
      user: User::Default,
      root: false,
    }
  }

  /// The cell's ID: `DRIVER/SCENARIO[/DIM=VALUE,...]`, what `--only` and
  /// `--skip` match.
  pub fn id(&self) -> String {
    let driver = self.driver.name();
    let executor = self.executor.map(Executor::name).unwrap_or("none");
    match self.scenario {
      Scenario::Lifecycle(journey) => format!("{driver}/lifecycle/{}", journey.name()),
      Scenario::ActorFiles => format!("{driver}/actor-files/end={}", self.end.name()),
      Scenario::ExecutorFiles => format!("{driver}/executor-files/executor={executor},end={}", self.end.name()),
      Scenario::Workspace(Workspace::Executor(e)) => format!("{driver}/workspace/from=executor-{}", e.name()),
      Scenario::Workspace(Workspace::Host) => format!("{driver}/workspace/from=host"),
      Scenario::FileMount => format!("{driver}/file-mount"),
      Scenario::Routing => format!("{driver}/routing"),
      Scenario::Chaos(fault) => format!("{driver}/chaos/fault={}", fault.name()),
      Scenario::Network(net) => format!("{driver}/network/{}", net.name()),
      Scenario::Identity => format!("{driver}/identity/user={},executor={executor}", self.user.name()),
      Scenario::Terminal => format!("{driver}/terminal/mode={}", self.terminal.name()),
      Scenario::ActorPrograms => format!("{driver}/actor-programs"),
      Scenario::ActorProgramsHybridTmp => format!("{driver}/actor-programs-hybrid-tmp"),
      Scenario::FakeAgent => format!("{driver}/fake-agent"),
      Scenario::Runner(RunnerAt::Local(transport)) => format!("{driver}/runner/at=local,transport={}", transport.name()),
      Scenario::Runner(at) => format!("{driver}/runner/at={}", at.name()),
      Scenario::ClientExecution(at) => format!(
        "{driver}/client-execution/at={}",
        match at {
          ClientAt::Local => "local",
          ClientAt::Remote => "remote",
        }
      ),
      Scenario::Tui(i) => format!("{driver}/tui/{}", super::tui::cases().get(i).map(|c| c.name).unwrap_or("?")),
      Scenario::HostExec => format!("{driver}/exec"),
      Scenario::HostCopy => format!("{driver}/fs-cp"),
      Scenario::Service => format!("{driver}/service/user"),
      Scenario::Image => format!("{driver}/image"),
      Scenario::ImageFeature => format!("{driver}/image-feature"),
      Scenario::RemoteActorHost => format!("{driver}/remote-actor-host"),
    }
  }

  /// The file mappings the cell exercises, for the output's dimensions.
  pub fn files(&self) -> Vec<&'static str> {
    match self.scenario {
      Scenario::ActorFiles => vec![
        "copy-in host->actor nested (filtered)",
        "copy-in host->actor single-level",
        "mirror-out actor->host",
        "mirror-out actor->host filtered",
      ],
      Scenario::ExecutorFiles => vec![
        "copy-in host->executor nested (filtered)",
        "copy-in host->executor single-level",
        "mirror-out executor->host",
        "mirror-out executor->host filtered",
      ],
      Scenario::Workspace(Workspace::Executor(_)) => vec!["workspace from executor (mount)"],
      Scenario::Workspace(Workspace::Host) => vec!["workspace from host (copied in)"],
      Scenario::FileMount => vec!["file and populated-directory mounts, nested under sync"],
      Scenario::ActorProgramsHybridTmp => vec!["hybrid /tmp from native executor"],
      Scenario::FakeAgent => vec![
        "copy-in host->actor nested (filtered)",
        "mirror-out actor->host filtered",
      ],
      Scenario::ClientExecution(_) => vec![
        "client workspace mount",
        "actor and routed-command writes on creating client",
      ],
      Scenario::Runner(_) => vec![],
      Scenario::RemoteActorHost => vec!["workspace from executor (mount)"],
      Scenario::HostCopy => vec!["fs cp host->executor nested", "fs cp executor->host"],
      _ => vec![],
    }
  }

  pub fn chaos(&self) -> &'static str {
    match self.scenario {
      Scenario::Chaos(fault) => fault.name(),
      _ => "none",
    }
  }

  pub fn network(&self) -> &'static str {
    match self.scenario {
      Scenario::Network(net) => net.name(),
      Scenario::Chaos(Fault::Net) => "service",
      Scenario::RemoteActorHost => "allow+deny",
      _ => "none",
    }
  }

  /// Where this cell can run, or why nowhere.
  /// Where this cell can run; `None` when its dimensions exclude each
  /// other (a macOS driver with a Linux-only executor), which [`cells`]
  /// never builds.
  pub fn platform(&self) -> Option<Platform> {
    let executor = self.executor.map(Executor::platform).unwrap_or(Platform::Any);
    self.driver.platform().and(executor)
  }

  /// Why the cell does not run on `here`, if it does not.
  pub fn elsewhere(&self, here: Platform) -> Option<String> {
    match self.platform() {
      Some(Platform::Any) => None,
      Some(platform) if platform == here => None,
      Some(platform) => Some(format!("runs on {} only", platform.name())),
      None => Some("its dimensions exclude each other".into()),
    }
  }

  /// Whether the actor's workspace is mounted from an executor, which a
  /// `linux-container` actor does with sshfs on the host.
  pub fn mounts_workspace(&self) -> bool {
    matches!(
      self.scenario,
      Scenario::Workspace(Workspace::Executor(_))
        | Scenario::FileMount
        | Scenario::Chaos(Fault::File)
        | Scenario::ClientExecution(_)
        | Scenario::RemoteActorHost
    )
  }
}

impl fmt::Display for Cell {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.id())
  }
}

/// Every cell of the matrix, for every platform.
pub fn cells() -> Vec<Cell> {
  let mut cells = vec![
    Cell {
      executor: Some(Executor::Native),
      ..Cell::new(Driver::Host, Scenario::HostExec)
    },
    Cell::new(Driver::Host, Scenario::HostCopy),
    Cell::new(Driver::Host, Scenario::Service),
  ];
  for driver in Driver::ACTORS {
    let cell = |scenario| Cell::new(driver, scenario);
    for end in [End::Exit, End::Stop, End::StopNow, End::RuntimeKill] {
      cells.push(Cell {
        end,
        ..cell(Scenario::ActorFiles)
      });
    }
    for executor in [Executor::Native, Executor::Container] {
      for end in [End::Exit, End::Stop, End::RuntimeKill] {
        cells.push(Cell {
          end,
          executor: Some(executor),
          ..cell(Scenario::ExecutorFiles)
        });
      }
    }
    for from in [
      Workspace::Executor(Executor::Native),
      Workspace::Executor(Executor::Container),
      Workspace::Host,
    ] {
      let executor = match from {
        Workspace::Executor(e) => Some(e),
        Workspace::Host => None,
      };
      cells.push(Cell {
        executor,
        ..cell(Scenario::Workspace(from))
      });
    }
    cells.push(cell(Scenario::FileMount));
    cells.push(cell(Scenario::Routing));
    for fault in [
      Fault::Exec,
      Fault::File,
      Fault::Net,
      Fault::Sensor,
      Fault::Added,
    ] {
      if fault == Fault::Sensor && !driver.has_sensors() {
        continue;
      }
      cells.push(cell(Scenario::Chaos(fault)));
    }
    for net in [Net::Allow, Net::Deny, Net::Service] {
      cells.push(cell(Scenario::Network(net)));
    }
    for user in [User::Default, User::Renamed] {
      for executor in [Executor::Native, Executor::Container] {
        cells.push(Cell {
          user,
          executor: Some(executor),
          ..cell(Scenario::Identity)
        });
      }
    }
    for terminal in [Terminal::Later, Terminal::Now] {
      cells.push(Cell {
        terminal,
        ..cell(Scenario::Terminal)
      });
    }
    cells.push(cell(Scenario::ActorPrograms));
    if matches!(driver, Driver::Firecracker | Driver::Vz) {
      cells.push(Cell {
        end: End::Stop,
        ..cell(Scenario::ActorProgramsHybridTmp)
      });
    }
    cells.push(Cell {
      terminal: Terminal::Later,
      end: End::Stop,
      ..cell(Scenario::FakeAgent)
    });
    for transport in Transport::ALL {
      cells.push(cell(Scenario::Runner(RunnerAt::Local(transport))));
    }
    cells.push(cell(Scenario::Runner(RunnerAt::Windows)));
    for at in [ClientAt::Local, ClientAt::Remote] {
      cells.push(Cell {
        terminal: Terminal::Later,
        end: End::Stop,
        ..cell(Scenario::ClientExecution(at))
      });
    }
    // NOTICE: lifecycle acceptance starts with the authorized Linux
    // Firecracker/runc hosts. Add macOS/runsc cells with their real resource
    // identity/loss probes when those acceptance hosts are scheduled.
    if matches!(driver, Driver::Firecracker | Driver::Container(Oci::Runc)) {
      for journey in [Lifecycle::Continuity, Lifecycle::ActorLoss] {
        cells.push(Cell {
          terminal: Terminal::Later,
          end: End::Stop,
          ..cell(Scenario::Lifecycle(journey))
        });
      }
    }
    if driver == Driver::Firecracker {
      cells.push(cell(Scenario::RemoteActorHost));
    }
    cells.push(cell(Scenario::Image));
    cells.push(cell(Scenario::ImageFeature));
    for (i, _) in super::tui::cases().iter().enumerate() {
      cells.push(Cell {
        terminal: Terminal::Now,
        ..cell(Scenario::Tui(i))
      });
    }
  }
  // A macOS driver has no container executor: those combinations are not
  // cells at all, rather than cells that never run.
  cells.retain(|c| c.platform().is_some());
  cells
}

/// Whether `id` is selected by `--only` (any pattern, or none given) and
/// not by `--skip`. A pattern is a glob over the cell ID (`*` stays within
/// one `/` segment, `**` crosses them) or, without glob characters, a
/// substring of it.
pub fn selected(id: &str, only: &[String], skip: &[String]) -> bool {
  let hit = |pattern: &String| {
    if pattern.contains(['*', '?', '[', '{']) {
      glob_match::glob_match(pattern, id)
    } else {
      id.contains(pattern.as_str())
    }
  };
  (only.is_empty() || only.iter().any(hit)) && !skip.iter().any(hit)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn real_actor_lifecycle_cells_cover_restart_and_loss_on_linux() {
    let mine: Vec<_> = cells().into_iter().filter(|cell| selected(&cell.id(), &["lifecycle".into()], &[])).collect();
    assert_eq!(mine.len(), 4, "Firecracker and runc each need continuity and actual-loss acceptance");
    for driver in ["linux-firecracker", "linux-container.runc"] {
      for journey in ["continuity", "actor-loss"] {
        let expected = format!("{driver}/lifecycle/{journey}");
        let cell = mine.iter().find(|cell| cell.id() == expected).unwrap_or_else(|| panic!("missing {expected}"));
        assert_eq!(cell.platform(), Some(Platform::Linux));
        assert_eq!(cell.terminal, Terminal::Later);
        assert_eq!(cell.executor, Some(Executor::Native));
        assert!(!cell.root, "lifecycle acceptance must use a non-root daemon");
      }
    }
  }

  #[test]
  fn client_execution_is_selectable_without_enabling_runner_or_restart_cells() {
    let mine: Vec<_> = cells().into_iter().filter(|cell| selected(&cell.id(), &["client-execution".into()], &[])).collect();
    assert_eq!(mine.len(), Driver::ACTORS.len() * 2);
    for driver in Driver::ACTORS {
      for at in [ClientAt::Local, ClientAt::Remote] {
        let cell = mine.iter().find(|cell| cell.driver == driver && cell.scenario == Scenario::ClientExecution(at)).unwrap();
        assert_eq!(cell.end, End::Stop);
        assert!(cell.mounts_workspace());
      }
    }
    let remote: Vec<_> = mine.iter().filter(|cell| selected(&cell.id(), &["**/client-execution/at=remote".into()], &[])).collect();
    assert_eq!(remote.len(), Driver::ACTORS.len());
    assert!(remote.iter().all(|cell| cell.scenario == Scenario::ClientExecution(ClientAt::Remote)));
  }

  #[test]
  fn image_cells_cover_vm_and_container_drivers() {
    let mine: Vec<_> = cells().into_iter().filter(|cell| selected(&cell.id(), &["*/image".into()], &[])).collect();
    let ids: Vec<String> = mine.iter().map(Cell::id).collect();
    assert_eq!(
      ids,
      vec![
        "linux-firecracker/image",
        "linux-container.runc/image",
        "linux-container.runsc/image",
        "macos-vz/image",
        "macos-apple-container/image",
      ]
    );
    assert!(mine.iter().all(|cell| cell.executor.is_none() && !cell.root));
  }

  #[test]
  fn image_feature_cells_cover_vm_and_container_drivers() {
    let mine: Vec<_> = cells().into_iter().filter(|cell| selected(&cell.id(), &["*/image-feature".into()], &[])).collect();
    let ids: Vec<String> = mine.iter().map(Cell::id).collect();
    assert_eq!(
      ids,
      vec![
        "linux-firecracker/image-feature",
        "linux-container.runc/image-feature",
        "linux-container.runsc/image-feature",
        "macos-vz/image-feature",
        "macos-apple-container/image-feature",
      ]
    );
    assert!(mine.iter().all(|cell| cell.executor.is_none() && !cell.root));
  }

  #[test]
  fn ids_are_unique() {
    let cells = cells();
    let mut ids: Vec<String> = cells.iter().map(Cell::id).collect();
    ids.sort();
    let before = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), before, "duplicate cell IDs");
  }

  #[test]
  fn every_actor_driver_covers_every_end_terminal_user_and_executor() {
    let cells = cells();
    for driver in Driver::ACTORS {
      let mine: Vec<&Cell> = cells.iter().filter(|c| c.driver == driver).collect();
      for end in [End::Exit, End::Stop, End::StopNow, End::RuntimeKill] {
        assert!(mine.iter().any(|c| c.end == end), "{} lacks end {}", driver.name(), end.name());
      }
      for terminal in [Terminal::None, Terminal::Later, Terminal::Now] {
        assert!(mine.iter().any(|c| c.terminal == terminal), "{} lacks terminal {}", driver.name(), terminal.name());
      }
      for user in [User::Default, User::Renamed] {
        assert!(mine.iter().any(|c| c.user == user), "{} lacks user {}", driver.name(), user.name());
      }
      let executors: &[Executor] = match driver.platform() {
        Platform::Linux => &[Executor::Native, Executor::Container],
        _ => &[Executor::Native],
      };
      for executor in executors {
        assert!(mine.iter().any(|c| c.executor == Some(*executor)), "{} lacks executor {}", driver.name(), executor.name());
      }
      for transport in Transport::ALL {
        assert!(
          mine.iter().any(|c| c.scenario == Scenario::Runner(RunnerAt::Local(transport))),
          "{} lacks transport {}",
          driver.name(),
          transport.name()
        );
      }
      // The bugs of 2026-11-13 hid in these combinations.
      assert!(mine.iter().any(|c| c.scenario == Scenario::ActorFiles && c.end == End::Stop));
      assert!(mine.iter().any(|c| c.scenario == Scenario::ExecutorFiles && c.end == End::Stop));
      assert!(mine.iter().any(|c| c.scenario == Scenario::Identity && c.user == User::Renamed));
    }
  }

  #[test]
  fn container_executors_and_linux_drivers_are_linux_cells() {
    let cell = Cell {
      executor: Some(Executor::Container),
      ..Cell::new(Driver::Vz, Scenario::Identity)
    };
    // A macOS driver with a Linux-only executor runs nowhere, so it is not
    // a cell.
    assert_eq!(cell.platform(), None);
    assert!(!cells().iter().any(|c| c.driver == Driver::Vz && c.executor == Some(Executor::Container)));
    assert!(Cell::new(Driver::Firecracker, Scenario::Routing).elsewhere(Platform::Macos).is_some());
    assert!(Cell::new(Driver::Firecracker, Scenario::Routing).elsewhere(Platform::Linux).is_none());
    assert!(Cell::new(Driver::Host, Scenario::HostExec).elsewhere(Platform::Macos).is_none());
  }

  #[test]
  fn selection_takes_globs_and_substrings() {
    let id = "macos-vz/actor-files/end=stop";
    assert!(selected(id, &[], &[]));
    assert!(selected(id, &["macos-vz/**".into()], &[]));
    assert!(!selected(id, &["macos-vz/*".into()], &[]));
    assert!(selected(id, &["end=stop".into()], &[]));
    assert!(!selected(id, &[], &["actor-files".into()]));
    assert!(!selected(id, &["linux-*/**".into()], &[]));
  }
}
