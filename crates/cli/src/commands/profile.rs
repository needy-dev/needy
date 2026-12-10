//! `needy profile check`: the profile's and the recipe's findings, where its
//! actor and executors would run, where each command would run, and the
//! chaos faults that match it.
//!
//! The control plane checks the profile against its runners: its selectors
//! resolve, and its recipe fits the CPU of the host its actor would run on.
//! `--local` checks offline against this machine instead.

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use clap::Subcommand;
use needy_api_client::proto::v1::{self, CheckProfileRequest};
use needy_chaos::{Injector, Subject};
use needy_config::Source;
use needy_config::profile::{Fault, Profile, service_host};
use needy_config::validate::{self, Finding, Severity};
use needy_core::intercept::exec::ExecContext;
use needy_core::recipe::{PerRun, Smbios, VmIdentity};
use needy_core::rules;
use needy_core::types::Outcome;
use serde::Serialize;

use super::config::DocumentFormat;
use crate::cli::{ConnectionArgs, Context};
use crate::output::{self, OutputFormat, Row, outln};

#[derive(clap::Args)]
pub struct Args {
  #[command(subcommand)]
  command: Command,
}

#[derive(Subcommand)]
enum Command {
  /// Hash the resolved profile, recipe, and effective image lock for runtime reuse.
  Fingerprint { profile: PathBuf },
  /// List local named profiles and built-in profiles.
  Ls {
    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t)]
    output: OutputFormat,
  },
  /// Show a profile's YAML or JSON definition with credentials redacted.
  ///
  /// Environment values and credentials are masked; arbitrary argv or free text
  /// may still contain unredacted values.
  Show {
    /// Profile name, file path, or `builtin:NAME`.
    profile: PathBuf,
    /// Expand `extends` chains and inline references before displaying.
    #[arg(long)]
    resolved: bool,
    /// Document output format.
    #[arg(short = 'o', long, value_enum, default_value_t)]
    output: DocumentFormat,
  },
  /// Validate a profile's schema, routing rules, and optional placement.
  Check {
    /// Profile name, file path, or `builtin:NAME`.
    #[arg(required_unless_present = "file", conflicts_with = "file")]
    profile: Option<PathBuf>,
    /// Profile file on this machine (same as `run create -f`).
    #[arg(short = 'f', long, value_name = "FILE")]
    file: Option<PathBuf>,
    /// Simulate routing for a command line (repeat for multiple commands).
    #[arg(long = "cmd")]
    commands: Vec<String>,
    /// Validation depth: `static` (schema only), `host` (local KVM/recipe), or `control` (control plane).
    #[arg(long, value_enum, default_value_t)]
    mode: Mode,
    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t)]
    output: OutputFormat,
    #[command(flatten)]
    connection: ConnectionArgs,
  },
}

#[derive(Clone, Copy, Default, clap::ValueEnum)]
enum Mode {
  #[default]
  Static,
  Host,
  Control,
}

impl Args {
  pub(crate) fn connection(&self) -> ConnectionArgs {
    match &self.command {
      Command::Check { connection, .. } => connection.clone(),
      _ => ConnectionArgs::default(),
    }
  }
}

#[derive(Serialize)]
struct Decision {
  command: String,
  target: String,
  argv: Vec<String>,
  rules: Vec<usize>,
  faults: Vec<String>,
}

impl Row for Decision {
  const HEADER: &'static [&'static str] = &["COMMAND", "TARGET", "ARGV", "RULES", "FAULTS"];

  fn cells(&self) -> Vec<String> {
    vec![
      self.command.clone(),
      self.target.clone(),
      shell_words::join(&self.argv),
      self.rules.iter().map(usize::to_string).collect::<Vec<_>>().join(","),
      self.faults.join("; "),
    ]
  }
}

pub async fn run(args: Args, ctx: &Context) -> Result<i32> {
  match args.command {
    Command::Fingerprint { profile } => {
      outln!("{}", fingerprint(&ctx.profile_source(&profile)?)?)?;
      Ok(0)
    }
    Command::Ls { output } => {
      #[derive(Serialize)]
      struct ProfileRow {
        name: String,
        source: PathBuf,
        finding: String,
      }
      impl Row for ProfileRow {
        const HEADER: &'static [&'static str] = &["NAME", "SOURCE", "FINDING"];
        fn cells(&self) -> Vec<String> {
          vec![
            self.name.clone(),
            self.source.display().to_string(),
            self.finding.clone(),
          ]
        }
      }
      let mut rows: Vec<_> = entries(ctx)?
        .into_iter()
        .map(|(name, source, finding)| ProfileRow {
          name,
          source,
          finding,
        })
        .collect();
      rows.extend(needy_config::builtin::profiles().map(|name| ProfileRow {
        name: format!("builtin:{name}"),
        source: PathBuf::from("builtin"),
        finding: String::new(),
      }));
      output::print(output, &rows)?;
      Ok(0)
    }
    Command::Show {
      profile,
      resolved,
      output,
    } => {
      let source = ctx.profile_source(&profile)?;
      let yaml = if resolved {
        needy_config::profile::resolve(&source)?.yaml
      } else {
        match &source {
          Source::File(path) => std::fs::read_to_string(path).with_context(|| format!("cannot read profile {}", path.display()))?,
          Source::Builtin(name) => {
            needy_config::builtin::profile_yaml(name).ok_or_else(|| anyhow::anyhow!("no built-in profile named {name:?}"))?.to_string()
          }
          Source::Text { text, .. } => text.clone(),
        }
      };
      let mut value: serde_json::Value = serde_yaml::from_str(&yaml).context("invalid profile YAML")?;
      let config = ctx.configuration()?;
      let secrets: Vec<_> = config.contexts.values().map(|c| c.credential.as_str()).collect();
      crate::configuration::redact(&mut value, &secrets);
      match output {
        DocumentFormat::Yaml => output::write(format_args!("{}", crate::configuration::yaml(&value)?))?,
        DocumentFormat::Json => outln!("{}", serde_json::to_string_pretty(&value)?)?,
      }
      Ok(0)
    }
    Command::Check {
      profile,
      file,
      commands,
      mode,
      output,
      connection,
    } => {
      if !matches!(mode, Mode::Control) && connection.is_set() {
        anyhow::bail!("--context, --address, and --credential-file require --mode control");
      }
      let source = ctx.profile_source(&file.or(profile).expect("clap requires a profile or --file"))?;
      match output {
        OutputFormat::Json => check_json(&source, &commands, mode, ctx).await,
        OutputFormat::Table => match mode {
          Mode::Static => check_static(&source, &commands),
          Mode::Host => check_local(&source, &commands),
          Mode::Control => check(&source, &commands, ctx).await,
        },
      }
    }
  }
}

fn fingerprint(source: &Source) -> Result<String> {
  use sha2::{Digest, Sha256};
  let resolved = needy_config::profile::resolve(source)?;
  let mut hash = Sha256::new();
  hash.update(resolved.yaml.as_bytes());
  hash.update([0]);
  hash.update(resolved.recipe_yaml.unwrap_or_default().as_bytes());
  let image = resolved.image_file.as_deref().or(match source {
    Source::File(path) => Some(path.as_path()),
    _ => None,
  });
  if let Some(image) = image {
    let lock = super::image::lockfile::path_for(image);
    match std::fs::read(&lock) {
      Ok(bytes) => hash.update(bytes),
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
      Err(error) => return Err(error).with_context(|| format!("cannot read image lock {}", lock.display())),
    }
  }
  Ok(format!("{:x}", hash.finalize()))
}

pub(super) fn entries(ctx: &Context) -> Result<Vec<(String, PathBuf, String)>> {
  let directory = ctx.paths()?.profiles();
  let listing = match std::fs::read_dir(&directory) {
    Ok(listing) => listing,
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
    Err(e) => return Err(e).context("cannot list named profiles"),
  };
  let mut rows = Vec::new();
  for entry in listing {
    let path = entry?.path();
    if !matches!(path.extension().and_then(|s| s.to_str()), Some("yaml" | "yml")) || !path.is_file() {
      continue;
    }
    let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let finding = needy_config::profile::load(&Source::file(&path)).err().map(|e| e.to_string()).unwrap_or_default();
    rows.push((name, path, finding));
  }
  rows.sort_by(|a, b| a.0.cmp(&b.0));
  Ok(rows)
}

fn check_static(source: &Source, commands: &[String]) -> Result<i32> {
  let profile = needy_config::profile::load(source)?;
  let findings = validate::profile(&profile);
  if let Some(reference) = &profile.actor.recipe {
    needy_config::recipe::load(&Source::reference(reference, &profile.base_dir))?;
  }
  outln!("runtime placement and host recipe facts: unresolved (static mode)")?;
  finish(&profile, findings, commands)
}

/// Asks the control plane where the profile would run and what it finds,
/// prints that and the commands' decisions, and returns the exit code.
async fn check(source: &Source, commands: &[String], ctx: &Context) -> Result<i32> {
  let profile = needy_config::profile::load(source)?;
  // As `run create` sends it: the control plane may run on another machine.
  let resolved = needy_config::profile::resolve(source)?;
  let progress = output::Progress::new(ctx.connection_feedback(), "Checking profile with control service");
  let connection = ctx.connect().await?;
  let request = CheckProfileRequest {
    profile_yaml: resolved.yaml,
    recipe_yaml: resolved.recipe_yaml.unwrap_or_default(),
  };
  let check = connection.runs().check_profile(request).await.map_err(needy_api_client::Error::from)?.into_inner();
  progress.finish();
  outln!("user: {} ({}:{})", profile.user.name, profile.user.uid, profile.user.gid)?;
  let host = |placement: Option<&v1::Placement>| match placement {
    None => "unresolved".to_string(),
    Some(p) if p.runner.is_empty() => "the control host".to_string(),
    Some(p) => format!("runner {}", p.runner),
  };
  let actor = host(check.actor.as_ref());
  if check.actor_cpu.is_empty() {
    outln!("actor: {actor}")?;
  } else {
    outln!("actor: {actor} ({})", check.actor_cpu)?;
  }
  match (check.actor_image.as_str(), check.actor_base_abi.as_str()) {
    ("", _) => {}
    (image, "") => outln!("actor image: {image}")?,
    (image, abi) => outln!("actor image: {image} (base ABI {abi})")?,
  }
  let executors: Vec<String> = profile.executors.keys().map(|name| format!("{name} ({})", host(check.executors.get(name)))).collect();
  outln!("executors: {}", executors.join(", "))?;
  print_route_names(&profile)?;
  if profile.actor.recipe.is_some() {
    // The control plane checked the recipe against the actor's host; the
    // summary does not depend on the host, so it is compiled here.
    print_recipe(&profile, &Default::default())?;
  }
  for finding in &check.findings {
    if let Some(diagnostic) = &finding.diagnostic {
      outln!("reason: {} {}", diagnostic.reason, serde_json::to_string(&diagnostic.facts)?)?;
    }
  }
  let findings: Vec<Finding> = check
    .findings
    .into_iter()
    .map(|f| match f.severity() {
      v1::FindingSeverity::Warning => Finding::warning(f.message),
      // An unspecified severity from a newer control plane counts as an
      // error rather than being dropped.
      _ => Finding::error(f.message),
    })
    .collect();
  finish(&profile, findings, commands)
}

/// Checks the profile against this machine, without a control plane.
fn check_local(source: &Source, commands: &[String]) -> Result<i32> {
  let profile = needy_config::profile::load(source)?;
  let mut findings = validate::profile(&profile);
  outln!("user: {} ({}:{})", profile.user.name, profile.user.uid, profile.user.gid)?;
  outln!("executors: {}", profile.executors.keys().cloned().collect::<Vec<_>>().join(", "))?;
  print_route_names(&profile)?;
  if profile.actor.recipe.is_some() {
    findings.extend(print_recipe(&profile, &needy_core_actor::driver::linux_firecracker::kvm::detect()?)?);
  }
  finish(&profile, findings, commands)
}

/// The actor's route names, its services and the run's faults.
fn print_route_names(profile: &Profile) -> std::io::Result<()> {
  outln!("route names: {}", rules::route_names(profile).map(|n| n.join(",")).unwrap_or_else(|| "* (every exec)".into()))?;
  let services: Vec<String> =
    profile.actor.network.services.iter().map(|(name, service)| format!("http://{} -> {}", service_host(name), service.url)).collect();
  if !services.is_empty() {
    outln!("services: {}", services.join(", "))?;
  }
  let faults: Vec<String> =
    profile.chaos.faults.iter().map(|(name, fault)| format!("{name} ({}: {})", fault.domain(), describe(fault))).collect();
  if !faults.is_empty() {
    outln!("faults: {}", faults.join("; "))?;
  }
  Ok(())
}

/// Prints the recipe compiled against `host` and returns its findings.
fn print_recipe(profile: &Profile, host: &needy_core::recipe::HostInfo) -> Result<Vec<Finding>> {
  let Some(reference) = &profile.actor.recipe else {
    return Ok(Vec::new());
  };
  let recipe = needy_config::recipe::load(&Source::reference(reference, &profile.base_dir))?;
  // A run compiles the recipe with a seed from its ID and the time it was
  // created, which a check does not have. Compiling with two of each shows
  // which values they decide.
  let compiled = needy_core::recipe::compile(&recipe, host, &PerRun::at(1, 0));
  let other = needy_core::recipe::compile(&recipe, host, &PerRun::at(2, 86_400_000 + 3_661_000));
  let hostname = per_run(compiled.hostname.as_deref(), other.hostname.as_deref()).unwrap_or("not set");
  outln!("recipe: {} vCPU, {} MiB, hostname {hostname}, uptime offset {} s", compiled.vcpus, compiled.mem_mib, compiled.uptime_offset_secs)?;
  print_identity(&compiled.identity, &other.identity)?;
  Ok(
    compiled
      .findings
      .into_iter()
      .map(|f| Finding {
        message: format!("recipe: {}", f.message),
        ..f
      })
      .collect(),
  )
}

/// Prints the findings and where each command would run; exits 1 when a
/// finding is an error.
fn finish(profile: &Profile, findings: Vec<Finding>, commands: &[String]) -> Result<i32> {
  for finding in &findings {
    outln!("{finding}")?;
  }
  let code = if findings.iter().any(|f| f.severity == Severity::Error) {
    1
  } else {
    0
  };
  if commands.is_empty() {
    return Ok(code);
  }
  let rows = decisions(profile, commands)?;
  outln!()?;
  output::print_table(&rows)?;
  Ok(code)
}

/// Route evaluation is shared by human and JSON renderers.
fn decisions(profile: &Profile, commands: &[String]) -> Result<Vec<Decision>> {
  let injector = Injector::new(&profile.chaos);
  let mut rows = Vec::new();
  for command in commands {
    let argv = shell_words::split(command).with_context(|| format!("cannot split {command:?}"))?;
    let decision = rules::decide(
      profile,
      &ExecContext {
        argv: argv.clone(),
        cwd: format!("/home/{}/workspace", profile.user.name),
        env: Default::default(),
        tty: false,
        ancestors: Vec::new(),
      },
    );
    let target = match &decision.outcome {
      Outcome::Run(placement) => placement.to_string(),
      Outcome::Deny(message) => format!("deny ({message})"),
      Outcome::Fault(name) => format!("fault ({name})"),
    };
    // The daemon checks exec faults against the command as typed. Nothing
    // fires here, so a fault that would fire later is still listed.
    let faults = injector.matching(Subject::Exec(&argv)).into_iter().map(|(name, fault)| format!("{name}: {}", describe(&fault))).collect();
    rows.push(Decision {
      command: command.clone(),
      target,
      argv: decision.argv,
      rules: decision.matched,
      faults,
    });
  }
  Ok(rows)
}

async fn check_json(source: &Source, commands: &[String], mode: Mode, ctx: &Context) -> Result<i32> {
  let profile = needy_config::profile::load(source)?;
  let mut findings = validate::profile(&profile);
  let mut placement = serde_json::json!({"status":"unresolved"});
  let mut recipe_facts = serde_json::Value::Null;
  let mut diagnostics = Vec::new();
  match mode {
    Mode::Static => {
      if let Some(reference) = &profile.actor.recipe {
        needy_config::recipe::load(&Source::reference(reference, &profile.base_dir))?;
      }
    }
    Mode::Host => {
      if let Some(reference) = &profile.actor.recipe {
        let recipe = needy_config::recipe::load(&Source::reference(reference, &profile.base_dir))?;
        let host = needy_core_actor::driver::linux_firecracker::kvm::detect()?;
        let compiled = needy_core::recipe::compile(&recipe, &host, &PerRun::at(1, 0));
        recipe_facts = serde_json::json!({"vcpus":compiled.vcpus,"mem_mib":compiled.mem_mib});
        findings.extend(compiled.findings.into_iter().map(|f| Finding {
          message: format!("recipe: {}", f.message),
          ..f
        }));
      }
    }
    Mode::Control => {
      let resolved = needy_config::profile::resolve(source)?;
      let checked = ctx
        .connect()
        .await?
        .runs()
        .check_profile(CheckProfileRequest {
          profile_yaml: resolved.yaml,
          recipe_yaml: resolved.recipe_yaml.unwrap_or_default(),
        })
        .await
        .map_err(needy_api_client::Error::from)?
        .into_inner();
      let host = |p: &v1::Placement| {
        if p.runner.is_empty() {
          "control host".to_owned()
        } else {
          format!("runner {}", p.runner)
        }
      };
      placement = serde_json::json!({"status":"checked","actor":checked.actor.as_ref().map(host),"executors":checked.executors.iter().map(|(name,p)| (name.clone(),host(p))).collect::<std::collections::BTreeMap<_,_>>(),"actor_cpu":checked.actor_cpu,"actor_image":checked.actor_image,"actor_base_abi":checked.actor_base_abi});
      diagnostics =
        checked.findings.iter().map(|f| f.diagnostic.as_ref().map(|d| serde_json::json!({"reason":d.reason,"facts":d.facts}))).collect();
      findings = checked
        .findings
        .into_iter()
        .map(|f| match f.severity() {
          v1::FindingSeverity::Warning => Finding::warning(f.message),
          _ => Finding::error(f.message),
        })
        .collect();
    }
  }
  let code = i32::from(findings.iter().any(|f| f.severity == Severity::Error));
  let findings: Vec<_> = findings.into_iter().enumerate().map(|(index, f)| serde_json::json!({"severity":f.severity.to_string(),"message":f.message,"diagnostic":diagnostics.get(index).cloned().flatten()})).collect();
  let report = serde_json::json!({"mode":match mode { Mode::Static=>"static",Mode::Host=>"host",Mode::Control=>"control" },"findings":findings,"placement":placement,"recipe":recipe_facts,"decisions":decisions(&profile, commands)?});
  outln!("{}", serde_json::to_string_pretty(&report)?)?;
  Ok(code)
}

/// What a check prints for a value of the compiled recipe: the value, or
/// `generated per run` when compiling with another seed (`other`) changes it.
fn per_run<'a>(value: Option<&'a str>, other: Option<&str>) -> Option<&'a str> {
  if value == other {
    value
  } else {
    Some("generated per run")
  }
}

/// The machine a recipe presents through the hypervisor, one line per part;
/// `other` is the same recipe compiled with another seed.
fn print_identity(identity: &VmIdentity, other: &VmIdentity) -> std::io::Result<()> {
  if let Some(brand) = per_run(identity.cpu_brand.as_deref(), other.cpu_brand.as_deref()) {
    outln!("  cpu brand: {brand}")?;
  }
  if identity.hide_hypervisor {
    outln!("  hypervisor: hidden")?;
  }
  if let Some(smbios) = &identity.smbios {
    let fields = |smbios: &Smbios| {
      [
        ("sys_vendor", smbios.sys_vendor.clone()),
        ("product_name", smbios.product_name.clone()),
        ("product_version", smbios.product_version.clone()),
        ("serial", smbios.serial.clone()),
        ("board_vendor", smbios.board_vendor.clone()),
        ("board_name", smbios.board_name.clone()),
        ("bios_vendor", smbios.bios_vendor.clone()),
        ("bios_version", smbios.bios_version.clone()),
        ("bios_date", smbios.bios_date.clone()),
        ("chassis_type", smbios.chassis_type.map(|n| n.to_string())),
        ("uuid", Some(smbios.uuid.clone())),
      ]
    };
    let others = fields(other.smbios.as_ref().unwrap_or(smbios));
    let text = fields(smbios)
      .iter()
      .zip(others.iter())
      .filter_map(|((k, v), (_, o))| per_run(v.as_deref(), o.as_deref()).map(|v| format!("{k}={v}")))
      .collect::<Vec<_>>()
      .join(", ");
    outln!("  smbios: {text}")?;
  }
  if let Some(id) = identity.pci_host_bridge {
    outln!("  pci host bridge: {id}")?;
  }
  if let Some(id) = identity.pci_isa_bridge {
    outln!("  pci isa bridge: {id}")?;
  }
  Ok(())
}

/// A fault's effect and when it fires, for example `exit 7, times=3` or
/// `delay 500ms, nth=2`; with no trigger it fires on every match.
fn describe(fault: &Fault) -> String {
  let duration = |d: needy_config::value::Duration| humantime::format_duration(*d).to_string();
  let mut parts = Vec::new();
  let effects = [
    fault.exit.map(|code| format!("exit {code}")),
    fault.signal.clone(),
    fault.stderr.as_ref().map(|_| "stderr".to_string()),
    fault.hang.then(|| "hang".to_string()),
    fault.errno.clone(),
    fault.refuse.then(|| "refuse".to_string()),
    fault.reset.then(|| "reset".to_string()),
    fault.status.map(|status| format!("status {status}")),
    fault.delay.map(|d| format!("delay {}", duration(d))),
    fault.sensor.as_ref().and_then(|r| r.temp_c).map(|c| format!("temp {c} C")),
  ];
  parts.extend(effects.into_iter().flatten());
  let triggers = [
    fault.probability.map(|p| format!("p={p}")),
    fault.nth.map(|n| format!("nth={n}")),
    fault.times.map(|n| format!("times={n}")),
    fault.after.map(|d| format!("after {}", duration(d))),
    fault.until.map(|d| format!("until {}", duration(d))),
    fault.at.map(|d| format!("at {}", duration(d))),
  ];
  parts.extend(triggers.into_iter().flatten());
  parts.join(", ")
}

#[cfg(test)]
mod fingerprint_tests {
  use super::*;

  #[test]
  fn inherited_environment_and_image_pins_change_the_runtime_key() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent.yaml");
    let child = dir.path().join("child.yaml");
    std::fs::write(&parent, "actor: {driver: macos-vz, env: {SHARED: one}}\n").unwrap();
    std::fs::write(&child, "extends: parent.yaml\n").unwrap();
    let source = Source::file(&child);
    let first = fingerprint(&source).unwrap();
    std::fs::write(&parent, "actor: {driver: macos-vz, env: {SHARED: two}}\n").unwrap();
    let second = fingerprint(&source).unwrap();
    assert_ne!(first, second);
    std::fs::write(super::super::image::lockfile::path_for(&child), "version: 1\n").unwrap();
    assert_ne!(second, fingerprint(&source).unwrap());
  }
}
