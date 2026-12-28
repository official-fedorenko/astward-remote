use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::{cmp::Ordering, fmt, str::FromStr};

/// Версия semver. Сравнение по старшинству: метаданные сборки (`+...`) не учитываются.
#[derive(Debug, Clone)]
pub struct Version {
    text: String,
    core: [u64; 3],
    pre: Vec<String>,
}

fn numeric(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn leading_zero(s: &str) -> bool {
    s.len() > 1 && s.starts_with('0')
}

fn valid_ids(s: &str) -> bool {
    s.split('.')
        .all(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

impl FromStr for Version {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        const BAD: &str = "неверная версия";
        if text.len() > 64 {
            return Err(BAD);
        }
        let (rest, build) = match text.split_once('+') {
            Some((r, b)) => (r, Some(b)),
            None => (text, None),
        };
        let (core_text, pre_text) = match rest.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (rest, None),
        };
        if !build.is_none_or(valid_ids) || !pre_text.is_none_or(valid_ids) {
            return Err(BAD);
        }
        let mut core = [0; 3];
        let mut parts = core_text.split('.');
        for slot in &mut core {
            let p = parts.next().ok_or(BAD)?;
            if !numeric(p) || leading_zero(p) {
                return Err(BAD);
            }
            *slot = p.parse().map_err(|_| BAD)?;
        }
        if parts.next().is_some() {
            return Err(BAD);
        }
        let pre: Vec<String> = pre_text
            .map(|p| p.split('.').map(str::to_owned).collect())
            .unwrap_or_default();
        if pre.iter().any(|id| numeric(id) && leading_zero(id)) {
            return Err(BAD);
        }
        Ok(Version {
            text: text.to_owned(),
            core,
            pre,
        })
    }
}

fn cmp_id(a: &str, b: &str) -> Ordering {
    match (numeric(a), numeric(b)) {
        // Ведущих нулей нет, поэтому длина решает, и переполнения не бывает.
        (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self
                    .pre
                    .iter()
                    .zip(&other.pre)
                    .map(|(a, b)| cmp_id(a, b))
                    .find(|o| o.is_ne())
                    .unwrap_or_else(|| self.pre.len().cmp(&other.pre.len())),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Version {}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Serialize for Version {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.text)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        String::deserialize(d)?.parse().map_err(de::Error::custom)
    }
}
