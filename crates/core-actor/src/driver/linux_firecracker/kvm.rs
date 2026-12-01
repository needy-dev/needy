//! KVM on this machine: whether Firecracker can open it, and what this
//! machine's CPU and KVM offer, for checking a recipe against the host it
//! runs on. Parsing lives in `needy_core::recipe::HostInfo`; this module reads
//! the machine.

use std::path::Path;

use needy_core::recipe::HostInfo;

use needy_config::profile::ActorDriver;

use crate::driver::Error;

/// The KVM device Firecracker opens.
// Source: https://github.com/rust-vmm/kvm/blob/b4c9ed8df95a9e10a68f50f5ef5e7d04108759ba/kvm-ioctls/src/ioctls/system.rs#L97-L128
// (kvm-ioctls v0.25.0, which Firecracker v1.17.0 uses: `Kvm::new` opens
// `/dev/kvm` with `O_RDWR`).
// Reference: https://www.kernel.org/doc/html/v6.12/virt/kvm/api.html#general-description
pub const KVM: &str = "/dev/kvm";

/// Fails unless `path`, the KVM device, opens for reading and writing, as
/// Firecracker opens it. A host without KVM, or whose KVM the daemon's user
/// may not use, fails here instead of in a VM that exits at once.
pub fn check_kvm(path: &Path) -> Result<(), Error> {
  // NOTICE: the OS error is part of the message and not its `source`, so a
  // caller that prints the error with its causes says it once. The message
  // names no repository path: a user with only the binary cannot follow one.
  std::fs::OpenOptions::new().read(true).write(true).open(path).map(drop).map_err(|error| {
    Error::driver(
      ActorDriver::LinuxFirecracker,
      format!("this host has no usable KVM: cannot open {}: {error}; {}", path.display(), without_kvm(cfg!(target_os = "macos"))),
    )
  })
}

/// What works on a host without KVM, for the error of a linux-firecracker
/// actor: on macOS, a macos-vz actor, since a `linux-container` actor needs
/// a Linux host; elsewhere, a linux-container actor. Commands outside runs
/// need no actor at all.
fn without_kvm(macos: bool) -> &'static str {
  if macos {
    "a linux-firecracker actor needs Linux with KVM. On macOS, use a macos-vz actor (`actor: { driver: macos-vz }`, also in a \
     profile that extends a `builtin:` one); commands outside runs also work: `needy proc exec --runner`, `proc ls`, `proc attach`, \
     `proc kill` and `fs cp`"
  } else {
    "a linux-firecracker actor needs it. Without KVM, use a linux-container actor (`actor: { driver: linux-container, container: { \
     oci_runtime: runsc } }`); commands outside runs also work: `needy proc exec --runner`, `proc ls`, `proc attach`, `proc kill` \
     and `fs cp`"
  }
}

/// This machine's CPU, and the CPUID entries its KVM supports. Other systems
/// than Linux report no flags, which skips the recipe's host checks.
pub fn detect() -> std::io::Result<HostInfo> {
  if cfg!(target_os = "linux") {
    let mut info = cpuinfo(Path::new("/proc/cpuinfo"))?;
    info.kvm_cpuid = kvm_cpuid();
    Ok(info)
  } else {
    Ok(HostInfo::default())
  }
}

/// The CPU described by a `/proc/cpuinfo` file, such as one saved from
/// another host.
pub fn cpuinfo(path: &Path) -> std::io::Result<HostInfo> {
  Ok(HostInfo::from_cpuinfo(&std::fs::read_to_string(path)?))
}

/// The `(leaf, subleaf)` entries `KVM_GET_SUPPORTED_CPUID` reports, read as
/// Firecracker reads them; `None` without a usable `/dev/kvm`.
// Source: https://github.com/firecracker-microvm/firecracker/blob/95f868c8e345b1cc8faccd1a3c910b4989dc3f58/src/vmm/src/arch/x86_64/kvm.rs#L53-L57
// Reference: https://www.kernel.org/doc/html/v6.12/virt/kvm/api.html#kvm-get-supported-cpuid
// NOTICE: Firecracker first asks for the AMX state permission
// (`request_dynamic_xstate_features`), which can add leaf 0xD subleaves; no
// recipe feature lives there, so the entries read here suffice.
// NOTICE: `KVM_GET_SUPPORTED_CPUID` is x86 only: kvm-ioctls 0.25.1 defines
// `get_supported_cpuid` under `#[cfg(target_arch = "x86_64")]`
// (`src/ioctls/system.rs` L419-L420) and kvm-bindings 0.14.2 defines
// `KVM_MAX_CPUID_ENTRIES` in `src/x86_64/fam_wrappers.rs` (L11), so an arm64
// build (the `macos-vz` actor's guest) reports none, as other systems do.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn kvm_cpuid() -> Option<std::collections::BTreeSet<(u32, u32)>> {
  let kvm = match kvm_ioctls::Kvm::new() {
    Ok(kvm) => kvm,
    Err(e) => {
      tracing::debug!("cannot open /dev/kvm: {e}");
      return None;
    }
  };
  match kvm.get_supported_cpuid(kvm_bindings::KVM_MAX_CPUID_ENTRIES) {
    Ok(cpuid) => Some(cpuid.as_slice().iter().map(|entry| (entry.function, entry.index)).collect()),
    Err(e) => {
      tracing::warn!("cannot read KVM's supported CPUID: {e}");
      None
    }
  }
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
fn kvm_cpuid() -> Option<std::collections::BTreeSet<(u32, u32)>> {
  None
}

#[cfg(test)]
#[path = "kvm_test.rs"]
mod tests;
