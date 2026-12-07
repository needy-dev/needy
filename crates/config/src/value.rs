//! Values users write in profiles and recipes: durations, sizes, word lists,
//! globs and templates. Each one checks its form when the document loads, so
//! a typo fails at load time instead of when a run uses it.

use std::fmt;
use std::ops::Deref;
use std::str::FromStr;

use serde::de::{self, Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize, Serializer};

/// A value that does not have the form its type needs.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ValueError(pub(crate) String);

/// A span of time: `500ms`, `2s`, `10m` or `3d4h`. A bare number is seconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Duration(std::time::Duration);

impl Duration {
  pub const fn from_secs(secs: u64) -> Self {
    Self(std::time::Duration::from_secs(secs))
  }

  fn from_secs_f64(secs: f64) -> Result<Self, ValueError> {
    std::time::Duration::try_from_secs_f64(secs).map(Self).map_err(|_| ValueError(format!("invalid duration {secs}")))
  }
}

impl Deref for Duration {
  type Target = std::time::Duration;

  fn deref(&self) -> &std::time::Duration {
    &self.0
  }
}

impl From<Duration> for std::time::Duration {
  fn from(value: Duration) -> Self {
    value.0
  }
}

impl From<std::time::Duration> for Duration {
  fn from(value: std::time::Duration) -> Self {
    Self(value)
  }
}

impl AsRef<std::time::Duration> for Duration {
  fn as_ref(&self) -> &std::time::Duration {
    &self.0
  }
}

impl fmt::Display for Duration {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(&humantime::format_duration(self.0), f)
  }
}

impl FromStr for Duration {
  type Err = ValueError;

  fn from_str(text: &str) -> Result<Self, ValueError> {
    let text = text.trim();
    if let Ok(secs) = text.parse::<f64>() {
      return Self::from_secs_f64(secs);
    }
    humantime::parse_duration(text).map(Self).map_err(|err| ValueError(format!("invalid duration {text:?}: {err}")))
  }
}

/// Written back as users write it: `500ms`, `2s`, `1m 30s`.
impl Serialize for Duration {
  fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(self)
  }
}

impl<'de> Deserialize<'de> for Duration {
  fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
    struct V;
    impl Visitor<'_> for V {
      type Value = Duration;

      fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a duration such as 500ms, 2s, 10m or 3d4h, or a number of seconds")
      }

      fn visit_u64<E: de::Error>(self, secs: u64) -> Result<Duration, E> {
        Ok(Duration::from_secs(secs))
      }

      fn visit_i64<E: de::Error>(self, secs: i64) -> Result<Duration, E> {
        u64::try_from(secs).map(Duration::from_secs).map_err(|_| E::custom(format!("invalid duration {secs}")))
      }

      fn visit_f64<E: de::Error>(self, secs: f64) -> Result<Duration, E> {
        Duration::from_secs_f64(secs).map_err(E::custom)
      }

      fn visit_str<E: de::Error>(self, text: &str) -> Result<Duration, E> {
        text.parse().map_err(E::custom)
      }
    }
    d.deserialize_any(V)
  }
}

/// A memory size: `512MiB`, `16GiB`, `2G`. A bare number is MiB.
///
/// Written by hand because the size crates read a bare number as bytes and
/// `G` as 10^9; recipes have always meant MiB and GiB.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ByteSize {
  bytes: u64,
}

const MIB: u64 = 1 << 20;

impl ByteSize {
  pub const fn from_mib(mib: u64) -> Self {
    Self { bytes: mib * MIB }
  }

  pub const fn bytes(&self) -> u64 {
    self.bytes
  }

  /// The size in whole MiB, rounded to the nearest.
  pub const fn mib(&self) -> u64 {
    (self.bytes + MIB / 2) / MIB
  }
}

impl fmt::Display for ByteSize {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    const KIB: u64 = 1 << 10;
    const GIB: u64 = 1 << 30;
    const TIB: u64 = 1 << 40;
    if self.bytes == 0 {
      f.write_str("0MiB")
    } else if self.bytes.is_multiple_of(TIB) {
      write!(f, "{}TiB", self.bytes / TIB)
    } else if self.bytes.is_multiple_of(GIB) {
      write!(f, "{}GiB", self.bytes / GIB)
    } else if self.bytes.is_multiple_of(MIB) {
      write!(f, "{}MiB", self.bytes / MIB)
    } else if self.bytes.is_multiple_of(KIB) {
      write!(f, "{}KiB", self.bytes / KIB)
    } else {
      write!(f, "{}B", self.bytes)
    }
  }
}

impl FromStr for ByteSize {
  type Err = ValueError;

  fn from_str(text: &str) -> Result<Self, ValueError> {
    let text = text.trim();
    let split = text.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let unit_bytes: u64 = match unit.trim() {
      "B" => 1,
      "K" | "KiB" | "KB" => 1 << 10,
      "" | "M" | "MiB" | "MB" => MIB,
      "G" | "GiB" | "GB" => 1 << 30,
      "T" | "TiB" | "TB" => 1 << 40,
      other => return Err(ValueError(format!("invalid size unit {other:?} in {text:?}; use B, KiB, MiB, GiB or TiB"))),
    };
    if !number.contains('.') {
      let exact: u64 = number.parse().map_err(|_| ValueError(format!("invalid size {text:?}")))?;
      let bytes = exact.checked_mul(unit_bytes).ok_or_else(|| ValueError(format!("size {text:?} overflows u64")))?;
      return Ok(Self { bytes });
    }
    let number: f64 = number.parse().map_err(|_| ValueError(format!("invalid size {text:?}")))?;
    if !number.is_finite() || number < 0.0 {
      return Err(ValueError(format!("invalid size {text:?}")));
    }
    let scaled = (number * unit_bytes as f64).round();
    if !scaled.is_finite() || scaled < 0.0 || scaled >= u64::MAX as f64 {
      return Err(ValueError(format!("size {text:?} overflows u64")));
    }
    Ok(Self {
      bytes: scaled as u64,
    })
  }
}

impl<'de> Deserialize<'de> for ByteSize {
  fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
    struct V;
    impl Visitor<'_> for V {
      type Value = ByteSize;

      fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a size such as 512MiB or 16GiB, or a number of MiB")
      }

      fn visit_u64<E: de::Error>(self, mib: u64) -> Result<ByteSize, E> {
        mib.checked_mul(MIB).map(|bytes| ByteSize { bytes }).ok_or_else(|| E::custom(format!("size {mib}MiB overflows u64")))
      }

      fn visit_str<E: de::Error>(self, text: &str) -> Result<ByteSize, E> {
        text.parse().map_err(E::custom)
      }
    }
    d.deserialize_any(V)
  }
}

/// A command's words: a YAML list, or one string split on whitespace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Words(Vec<String>);

impl Words {
  pub fn into_vec(self) -> Vec<String> {
    self.0
  }
}

impl Deref for Words {
  type Target = [String];

  fn deref(&self) -> &[String] {
    &self.0
  }
}

impl Extend<String> for Words {
  fn extend<I: IntoIterator<Item = String>>(&mut self, words: I) {
    self.0.extend(words);
  }
}

impl From<Vec<String>> for Words {
  fn from(words: Vec<String>) -> Self {
    Self(words)
  }
}

impl From<Words> for Vec<String> {
  fn from(words: Words) -> Self {
    words.0
  }
}

impl AsRef<[String]> for Words {
  fn as_ref(&self) -> &[String] {
    &self.0
  }
}

impl IntoIterator for Words {
  type Item = String;
  type IntoIter = std::vec::IntoIter<String>;

  fn into_iter(self) -> Self::IntoIter {
    self.0.into_iter()
  }
}

impl<'a> IntoIterator for &'a Words {
  type Item = &'a String;
  type IntoIter = std::slice::Iter<'a, String>;

  fn into_iter(self) -> Self::IntoIter {
    self.0.iter()
  }
}

impl<'de> Deserialize<'de> for Words {
  fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
    /// One list item: a string, or a number or boolean taken as its text.
    struct Word(String);
    impl<'de> Deserialize<'de> for Word {
      fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
          type Value = Word;

          fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a word")
          }

          fn visit_str<E: de::Error>(self, text: &str) -> Result<Word, E> {
            Ok(Word(text.to_string()))
          }

          fn visit_u64<E: de::Error>(self, n: u64) -> Result<Word, E> {
            Ok(Word(n.to_string()))
          }

          fn visit_i64<E: de::Error>(self, n: i64) -> Result<Word, E> {
            Ok(Word(n.to_string()))
          }

          fn visit_f64<E: de::Error>(self, n: f64) -> Result<Word, E> {
            Ok(Word(n.to_string()))
          }

          fn visit_bool<E: de::Error>(self, b: bool) -> Result<Word, E> {
            Ok(Word(b.to_string()))
          }
        }
        d.deserialize_any(V)
      }
    }

    struct V;
    impl<'de> Visitor<'de> for V {
      type Value = Words;

      fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of words or one space-separated string")
      }

      fn visit_unit<E: de::Error>(self) -> Result<Words, E> {
        Ok(Words::default())
      }

      fn visit_str<E: de::Error>(self, text: &str) -> Result<Words, E> {
        Ok(Words(text.split_whitespace().map(str::to_string).collect()))
      }

      fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Words, A::Error> {
        let mut words = Vec::new();
        while let Some(Word(word)) = seq.next_element()? {
          words.push(word);
        }
        Ok(Words(words))
      }
    }
    d.deserialize_any(V)
  }
}

/// A glob pattern in `glob-match` syntax: `*`, `**`, `?`, `{a,b}`, `[ab]`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Glob(String);

impl Glob {
  pub fn new(pattern: impl Into<String>) -> Self {
    Self(pattern.into())
  }

  pub fn as_str(&self) -> &str {
    &self.0
  }

  pub fn matches(&self, text: &str) -> bool {
    glob_match::glob_match(&self.0, text)
  }

  /// Whether `host` matches this pattern as a host name: case-insensitively
  /// (host names are, RFC 4343), and with `*.example.com` also matching
  /// `example.com` itself. The actor gateway's allowlist and the profile's
  /// `network.allow` both use it, so a profile check and the gateway agree.
  pub fn matches_host(&self, host: &str) -> bool {
    let pattern = self.0.to_ascii_lowercase();
    let host = host.to_ascii_lowercase();
    pattern.strip_prefix("*.").is_some_and(|domain| domain == host) || glob_match::glob_match(&pattern, &host)
  }
}

impl fmt::Display for Glob {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.0)
  }
}

impl AsRef<str> for Glob {
  fn as_ref(&self) -> &str {
    &self.0
  }
}

impl From<String> for Glob {
  fn from(pattern: String) -> Self {
    Self(pattern)
  }
}

impl From<&str> for Glob {
  fn from(pattern: &str) -> Self {
    Self(pattern.to_string())
  }
}

/// Text with `{name}` placeholders that are filled in later, such as an
/// executor key `"{run}"` or a hostname `"instance-{hash}"`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(transparent)]
pub struct Template(String);

impl Template {
  pub fn new(text: impl Into<String>) -> Self {
    Self(text.into())
  }

  pub fn as_str(&self) -> &str {
    &self.0
  }

  /// Replaces each `{name}` with its value in a single pass; unknown
  /// placeholders stay as written, and substituted values are never re-expanded.
  pub fn render(&self, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(self.0.len());
    let mut rest = self.0.as_str();
    while let Some(open) = rest.find('{') {
      out.push_str(&rest[..open]);
      let after_open = &rest[open + 1..];
      if let Some(close) = after_open.find('}') {
        let name = &after_open[..close];
        if let Some((_, value)) = values.iter().find(|(k, _)| *k == name) {
          out.push_str(value);
          rest = &after_open[close + 1..];
          continue;
        }
      }
      out.push('{');
      rest = after_open;
    }
    out.push_str(rest);
    out
  }
}

impl fmt::Display for Template {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str(&self.0)
  }
}

impl AsRef<str> for Template {
  fn as_ref(&self) -> &str {
    &self.0
  }
}

impl From<String> for Template {
  fn from(text: String) -> Self {
    Self(text)
  }
}

impl From<&str> for Template {
  fn from(text: &str) -> Self {
    Self(text.to_string())
  }
}

#[cfg(test)]
#[path = "value_test.rs"]
mod tests;
