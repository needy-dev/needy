use needy_config::value::{ByteSize, Template};
use needy_config::{Source, profile, validate};
use proptest::prelude::*;

proptest! {
  #[test]
  fn bytesize_display_roundtrips_for_all_u64(bytes in any::<u64>()) {
    // Construct via exact B string, format via Display, and parse back.
    let parsed: ByteSize = format!("{bytes}B").parse().expect("exact B string parses");
    prop_assert_eq!(parsed.bytes(), bytes);
    let formatted = parsed.to_string();
    let roundtripped: ByteSize = formatted.parse().expect("Display output always parses back");
    prop_assert_eq!(roundtripped, parsed);
  }

  #[test]
  fn bytesize_rejects_overflow_strings(n in (u64::MAX / (1 << 20) + 1)..=u64::MAX) {
    let text = format!("{n}MiB");
    prop_assert!(text.parse::<ByteSize>().is_err());
  }

  #[test]
  fn template_render_is_single_pass_without_double_expansion(
    a in "[a-z0-9_{}]{0,12}",
    b in "[a-z0-9_{}]{0,12}",
  ) {
    // Even if `a` contains literal `{b}`, rendering `{a}:{b}` must not expand `{b}` inside `a`.
    let tmpl = Template::new("{a}:{b}");
    let rendered = tmpl.render(&[("a", &a), ("b", &b)]);
    prop_assert_eq!(rendered, format!("{a}:{b}"));
  }

  #[test]
  fn validate_rejects_home_shadow_regardless_of_spelling(
    suffix in prop_oneof![
      Just("~".to_string()),
      Just("~/".to_string()),
      Just("~/.//".to_string()),
      Just("/home/needy".to_string()),
      Just("/home/needy/".to_string()),
      Just("/home/needy/.".to_string()),
      Just("/home/needy/../needy".to_string()),
      Just("/home//needy/sub/..".to_string()),
    ]
  ) {
    let yaml = format!(
      "actor: {{ driver: linux-container, container: {{ oci_runtime: runc }} }}\nuser: {{ name: needy, uid: 1000, gid: 1000 }}\nhost_fs:\n  enabled: true\n  roots: [{suffix:?}]\n"
    );
    let profile = profile::load(&Source::text(&yaml, ".")).expect("valid yaml");
    let findings = validate::profile(&profile);
    prop_assert!(
      findings.iter().any(|f| f.message.contains("shadow the actor's own home")),
      "expected home-shadow error for {suffix:?}, got {findings:?}"
    );
  }
}

#[test]
fn validate_detects_claimed_twice_across_tilde_and_slash_variants() {
  let yaml = r#"
actor: { driver: linux-container, container: { oci_runtime: runc } }
user: { name: needy, uid: 1000, gid: 1000 }
files:
  a:
    mode: sync
    from: host:/tmp/a
    to: actor:/home/needy/.config
  b:
    mode: copy-in
    from: host:/tmp/b
    to: actor:~/.config/
"#;
  let profile = profile::load(&Source::text(yaml, ".")).expect("valid yaml");
  let findings = validate::profile(&profile);
  assert!(findings.iter().any(|f| f.message.contains("both claim")), "expected claimed_twice error, got {findings:?}");
}

#[test]
fn bytesize_yaml_u64_overflow_returns_err_without_panic() {
  let yaml = format!("{}", u64::MAX);
  let res: Result<ByteSize, _> = serde_yaml::from_str(&yaml);
  assert!(res.is_err());
}
