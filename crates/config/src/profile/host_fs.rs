//! First-class identity-path projection of an executor's filesystem into the
//! actor (`host_fs:`), enabled by default for native executors with layered
//! exclusions and read-only subtrees.

use serde::{Deserialize, Deserializer};

/// Linux actor system roots that `host_fs.roots` must never shadow, so the
/// actor OS, kernel interfaces, and Needy's own runtime remain intact.
pub const PROTECTED_ACTOR_ROOTS: &[&str] = &[
  "/", "/bin", "/sbin", "/usr", "/lib", "/lib64", "/etc", "/proc", "/sys", "/dev", "/run", "/.needy", "/root",
];

/// macOS auto-projected roots forced read-only by default so the actor cannot
/// accidentally mutate host applications or Homebrew installations.
pub const MACOS_DEFAULT_READ_ONLY: &[&str] = &["/Applications", "/opt/homebrew"];

/// Default exclusion patterns for [`ExcludePreset::Default`]:
/// 1. Security-sensitive credentials, keychains, and personal data stores.
/// 2. High-churn caches / trash that would cause WAN traversal storms.
/// 3. Conflicting local agent configuration and state directories (actor-side
///    agent configs stay isolated under `/home/agent` via explicit `files:` mounts).
pub const DEFAULT_EXCLUDES: &[&str] = &[
  // Security credentials and sensitive personal stores
  "~/.ssh",
  "~/Library/Keychains",
  "~/Library/Application Support/1Password",
  "~/Library/Cookies",
  "~/Library/Mail",
  "~/Library/Messages",
  "~/.aws",
  "~/.gnupg",
  "~/.kube",
  // WAN noise / caches
  "~/Library/Caches",
  "~/.Trash",
  // Conflicting local agent state
  "~/.claude",
  "~/.claude.json",
  "~/.config/claude",
  "~/.codex",
  "~/.config/opencode",
  "~/.local/share/opencode",
];

/// Minimal exclusion patterns for [`ExcludePreset::Minimal`].
pub const MINIMAL_EXCLUDES: &[&str] = &["~/Library/Keychains"];

/// First-class projection of an executor's filesystem into the actor at
/// identical paths.
///
/// Accepts either a boolean shorthand (`host_fs: false` to disable, `host_fs: true`
/// for defaults) or a mapping table (`host_fs: { ... }`). When omitted from a
/// profile, the daemon enables `host_fs` automatically for the run's native
/// executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFs {
  /// Whether `host_fs` projection is active (`true` by default). Set
  /// `host_fs: false` (or `enabled: false`) to opt out to single-workspace mode.
  pub enabled: bool,
  /// Optional executor name (`local`) or `executor:<name>` (`executor:local`)
  /// whose filesystem is projected; omitted selects the run's default/single
  /// native executor.
  pub from: Option<String>,
  /// Path projection mode (`identity` by default).
  pub mode: HostFsMode,
  /// Whether projected roots allow writes unless matched by `read_only`.
  pub writable: bool,
  /// How `/tmp` and `/private/tmp` are mapped (`hybrid`, `private-tmp`, `actor`).
  pub tmp: HostFsTmpMode,
  /// Working directory mode (`identity` uses the real executor workspace path;
  /// `workspace` keeps `actor.workspace.path`).
  pub cwd: HostFsCwdMode,
  /// Explicit executor root directories to project; empty auto-selects
  /// non-OS roots for the executor's platform.
  pub roots: Vec<String>,
  /// Executor-side path patterns forced read-only (`EROFS` on writes).
  pub read_only: Vec<String>,
  /// Built-in exclusion preset (`default`, `minimal`, `none`).
  pub exclude_preset: ExcludePreset,
  /// Additional executor-side path patterns hidden from the actor.
  pub exclude: Vec<String>,
}

impl Default for HostFs {
  fn default() -> Self {
    Self {
      enabled: true,
      from: None,
      mode: HostFsMode::default(),
      writable: true,
      tmp: HostFsTmpMode::default(),
      cwd: HostFsCwdMode::default(),
      roots: Vec::new(),
      read_only: Vec::new(),
      exclude_preset: ExcludePreset::default(),
      exclude: Vec::new(),
    }
  }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostFsTable {
  #[serde(default = "default_true")]
  enabled: bool,
  #[serde(default)]
  from: Option<String>,
  #[serde(default)]
  mode: HostFsMode,
  #[serde(default = "default_true")]
  writable: bool,
  #[serde(default)]
  tmp: HostFsTmpMode,
  #[serde(default)]
  cwd: HostFsCwdMode,
  #[serde(default)]
  roots: Vec<String>,
  #[serde(default)]
  read_only: Vec<String>,
  #[serde(default)]
  exclude_preset: ExcludePreset,
  #[serde(default)]
  exclude: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum HostFsRaw {
  Bool(bool),
  Table(HostFsTable),
}

impl<'de> Deserialize<'de> for HostFs {
  fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    match HostFsRaw::deserialize(deserializer)? {
      HostFsRaw::Bool(enabled) => Ok(Self {
        enabled,
        ..Self::default()
      }),
      HostFsRaw::Table(t) => Ok(Self {
        enabled: t.enabled,
        from: t.from,
        mode: t.mode,
        writable: t.writable,
        tmp: t.tmp,
        cwd: t.cwd,
        roots: t.roots,
        read_only: t.read_only,
        exclude_preset: t.exclude_preset,
        exclude: t.exclude,
      }),
    }
  }
}

fn default_true() -> bool {
  true
}

impl HostFs {
  /// Executor name explicitly referenced by [`Self::from`], stripping an
  /// optional `executor:` prefix. Returns `None` when `from` is omitted or empty.
  pub fn executor_name(&self) -> Option<&str> {
    let raw = self.from.as_deref()?.trim();
    let name = raw.strip_prefix("executor:").unwrap_or(raw).trim();
    (!name.is_empty()).then_some(name)
  }

  /// Effective exclusion patterns: preset defaults followed by user-defined
  /// [`Self::exclude`] entries.
  pub fn effective_excludes(&self) -> Vec<String> {
    let preset: &[&str] = match self.exclude_preset {
      ExcludePreset::Default => DEFAULT_EXCLUDES,
      ExcludePreset::Minimal => MINIMAL_EXCLUDES,
      ExcludePreset::None => &[],
    };
    let mut out: Vec<String> = preset.iter().map(|s| (*s).to_string()).collect();
    out.extend(self.exclude.iter().cloned());
    out
  }
}

/// How executor paths are projected into the actor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostFsMode {
  /// Mount non-OS executor roots at identical paths inside the actor.
  #[default]
  Identity,
}

/// How `/tmp` and macOS `/private/tmp` are projected into the actor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostFsTmpMode {
  /// Ordinary files under `/tmp` and `/private/tmp` go to the executor's
  /// temporary directory, while actor-local Unix sockets stay on actor tmpfs.
  #[default]
  Hybrid,
  /// Project `/private/tmp` directly; leave the actor's `/tmp` independent.
  PrivateTmp,
  /// Leave both `/tmp` and `/private/tmp` unprojected.
  Actor,
}

/// How the driving program's working directory is chosen under `host_fs`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HostFsCwdMode {
  /// Use the executor's real workspace path (e.g. `/Users/<user>/repo`).
  #[default]
  Identity,
  /// Keep `actor.workspace.path` (e.g. `/home/agent/workspace`).
  Workspace,
}

/// Built-in sensitive and conflict-isolation exclusion presets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExcludePreset {
  /// Exclude credentials (`~/.ssh`, Keychains, `~/.aws`, `~/.gnupg`, `~/.kube`),
  /// WAN noise (`~/Library/Caches`, `~/.Trash`), and conflicting local agent
  /// state (`~/.claude*`, `~/.codex`, `~/.config/opencode`, etc.).
  #[default]
  Default,
  /// Exclude only OS keychain paths (`~/Library/Keychains`).
  Minimal,
  /// Apply no built-in exclusions; use only `host_fs.exclude`.
  None,
}

/// True when `path` names a Linux actor system root that must never be
/// shadowed by `host_fs.roots`.
pub fn is_protected_actor_root(path: &str) -> bool {
  let trimmed = path.trim().trim_end_matches('/');
  let norm = if trimmed.is_empty() { "/" } else { trimmed };
  PROTECTED_ACTOR_ROOTS.contains(&norm)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn host_fs_defaults_and_presets_parse() {
    let parsed: HostFs = serde_yaml::from_str("from: executor:local\n").unwrap();
    assert!(parsed.enabled);
    assert_eq!(parsed.executor_name(), Some("local"));
    assert_eq!(parsed.mode, HostFsMode::Identity);
    assert!(parsed.writable);
    assert_eq!(parsed.tmp, HostFsTmpMode::Hybrid);
    assert_eq!(parsed.cwd, HostFsCwdMode::Identity);
    assert_eq!(parsed.exclude_preset, ExcludePreset::Default);
    let excludes = parsed.effective_excludes();
    assert!(excludes.iter().any(|e| e == "~/.ssh"));
    assert!(excludes.iter().any(|e| e == "~/Library/Application Support/1Password"));
    assert!(excludes.iter().any(|e| e == "~/.claude"));
    assert!(excludes.iter().any(|e| e == "~/.claude.json"));

    let disabled: HostFs = serde_yaml::from_str("false\n").unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.executor_name(), None);

    let enabled_shorthand: HostFs = serde_yaml::from_str("true\n").unwrap();
    assert!(enabled_shorthand.enabled);
    assert_eq!(enabled_shorthand.executor_name(), None);

    let without_from: HostFs = serde_yaml::from_str("cwd: workspace\n").unwrap();
    assert!(without_from.enabled);
    assert_eq!(without_from.executor_name(), None);
    assert_eq!(without_from.cwd, HostFsCwdMode::Workspace);

    let plain: HostFs = serde_yaml::from_str(
      r#"
from: local
writable: false
tmp: private-tmp
cwd: workspace
exclude_preset: none
exclude: ["~/.secret"]
read_only: ["/opt/homebrew"]
"#,
    )
    .unwrap();
    assert!(plain.enabled);
    assert_eq!(plain.executor_name(), Some("local"));
    assert!(!plain.writable);
    assert_eq!(plain.tmp, HostFsTmpMode::PrivateTmp);
    assert_eq!(plain.cwd, HostFsCwdMode::Workspace);
    assert_eq!(plain.effective_excludes(), vec!["~/.secret".to_string()]);
    assert_eq!(plain.read_only, vec!["/opt/homebrew".to_string()]);
  }

  #[test]
  fn host_fs_validation_rejects_unknown_executor_protected_roots_and_actor_home() {
    let check = |yaml: &str| -> Vec<crate::validate::Finding> {
      let loaded = crate::profile::load(&crate::Source::text(yaml, ".")).unwrap();
      crate::validate::profile(&loaded)
    };

    let ok = check(
      r#"
actor: { driver: linux-firecracker }
executors:
  local: { driver: native }
host_fs:
  from: executor:local
  roots: ["/Users", "/Volumes"]
  read_only: ["/Applications"]
"#,
    );
    assert!(ok.is_empty(), "valid host_fs profile should have no findings: {ok:?}");

    let bad_exec = check(
      r#"
actor: { driver: linux-firecracker }
executors:
  local: { driver: native }
host_fs:
  from: executor:missing
"#,
    );
    assert!(bad_exec.iter().any(|f| f.severity == crate::validate::Severity::Error), "unknown executor must fail validation");

    let bad_root = check(
      r#"
actor: { driver: linux-firecracker }
executors:
  local: { driver: native }
host_fs:
  from: executor:local
  roots: ["/etc"]
"#,
    );
    assert!(bad_root.iter().any(|f| f.severity == crate::validate::Severity::Error), "protected actor root must fail validation");

    let bad_home = check(
      r#"
actor: { driver: linux-firecracker }
user: { name: agent }
executors:
  local: { driver: native }
host_fs:
  from: executor:local
  roots: ["/home/agent"]
"#,
    );
    assert!(bad_home.iter().any(|f| f.severity == crate::validate::Severity::Error), "shadowing actor home must fail validation");
  }
}
