//! Playbook versions (`major.minor.patch[-pre]`) and the ranges calls pin.
//!
//! Owner rule, the same for Desktop, Lite and Brain: a patch is a fix, a
//! minor is a compatible addition, a major is a contract change. A call to
//! another playbook pins a compatible range such as `^1.2`.

use std::{cmp::Ordering, fmt};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    /// Pre-release tag after `-` (empty for a release).
    pub pre: String,
}

impl Version {
    /// Parse `major.minor.patch` with an optional SemVer `-pre` tag: one or
    /// more `.`-separated identifiers of ASCII letters, digits and `-`, none
    /// empty, numeric ones without leading zeros. No build metadata.
    pub fn parse(s: &str) -> Option<Self> {
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, p),
            None => (s, ""),
        };
        if s.contains('-') && (pre.is_empty() || !pre.split('.').all(valid_pre_ident)) {
            return None;
        }
        let mut it = core.split('.');
        let (ma, mi, pa) = (num(it.next()?)?, num(it.next()?)?, num(it.next()?)?);
        if it.next().is_some() {
            return None;
        }
        Some(Self {
            major: ma,
            minor: mi,
            patch: pa,
            pre: pre.to_string(),
        })
    }

    pub fn bump(&self, b: Bump) -> Self {
        match b {
            Bump::None => self.clone(),
            Bump::Patch => Self::new(self.major, self.minor, self.patch + 1),
            Bump::Minor => Self::new(self.major, self.minor + 1, 0),
            Bump::Major => Self::new(self.major + 1, 0, 0),
        }
    }

    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: String::new(),
        }
    }

    /// The bump that takes `from` to `self` (`None` when not greater).
    pub fn bump_from(&self, from: &Version) -> Option<Bump> {
        if self <= from {
            return None;
        }
        Some(if self.major != from.major {
            Bump::Major
        } else if self.minor != from.minor {
            Bump::Minor
        } else if self.patch != from.patch {
            Bump::Patch
        } else {
            // Same numbers, different pre-release (e.g. rc1 -> release).
            Bump::None
        })
    }
}

fn valid_pre_ident(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && (!id.bytes().all(|b| b.is_ascii_digit()) || num(id).is_some())
}

/// SemVer pre-release precedence: identifier by identifier, numeric ones
/// numerically and below alphanumeric ones, a shorter list first when it is
/// a prefix of the other.
fn cmp_pre(a: &str, b: &str) -> Ordering {
    let mut ia = a.split('.');
    let mut ib = b.split('.');
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let o = match (num(x), num(y)) {
                    (Some(nx), Some(ny)) => nx.cmp(&ny),
                    (Some(_), None) => Ordering::Less,
                    (None, Some(_)) => Ordering::Greater,
                    (None, None) => x.cmp(y),
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
        }
    }
}

fn num(s: &str) -> Option<u64> {
    if s.is_empty() || (s.len() > 1 && s.starts_with('0')) || !s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    s.parse().ok()
}

impl Ord for Version {
    fn cmp(&self, o: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(o.major, o.minor, o.patch))
            .then_with(|| match (self.pre.is_empty(), o.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => cmp_pre(&self.pre, &o.pre),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre)?;
        }
        Ok(())
    }
}

/// How much a version moves. Ordered: `None < Patch < Minor < Major`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Bump {
    None,
    Patch,
    Minor,
    Major,
}

impl Bump {
    pub const fn as_str(self) -> &'static str {
        match self {
            Bump::None => "none",
            Bump::Patch => "patch",
            Bump::Minor => "minor",
            Bump::Major => "major",
        }
    }
}

/// A compatible range: `^1.2` / `^1.2.3` / `^1`, `~1.2` / `~1.2.3`, or an
/// exact `1.2.3` / `=1.2.3`. Pre-releases only satisfy an exact range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range {
    text: String,
    lo: Version,
    /// Exclusive upper bound; `None` for an exact range.
    hi: Option<Version>,
}

impl Range {
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        let partial = |t: &str| -> Option<(u64, Option<u64>, Option<u64>)> {
            let mut it = t.split('.');
            let a = num(it.next()?)?;
            let b = match it.next() {
                Some(x) => Some(num(x)?),
                None => None,
            };
            let c = match it.next() {
                Some(x) => Some(num(x)?),
                None => None,
            };
            if it.next().is_some() || (b.is_none() && c.is_some()) {
                return None;
            }
            Some((a, b, c))
        };
        let (lo, hi) = if let Some(t) = s.strip_prefix('^') {
            let (a, b, c) = partial(t)?;
            let lo = Version::new(a, b.unwrap_or(0), c.unwrap_or(0));
            let hi = if a > 0 {
                Version::new(a + 1, 0, 0)
            } else if let Some(b) = b.filter(|b| *b > 0) {
                Version::new(0, b + 1, 0)
            } else if let (Some(_), Some(c)) = (b, c) {
                Version::new(0, 0, c + 1)
            } else if b.is_some() {
                Version::new(0, 1, 0)
            } else {
                Version::new(1, 0, 0)
            };
            (lo, Some(hi))
        } else if let Some(t) = s.strip_prefix('~') {
            let (a, b, c) = partial(t)?;
            let lo = Version::new(a, b.unwrap_or(0), c.unwrap_or(0));
            let hi = match b {
                Some(b) => Version::new(a, b + 1, 0),
                None => Version::new(a + 1, 0, 0),
            };
            (lo, Some(hi))
        } else {
            (Version::parse(s.strip_prefix('=').unwrap_or(s))?, None)
        };
        Some(Self {
            text: s.to_string(),
            lo,
            hi,
        })
    }

    pub fn matches(&self, v: &Version) -> bool {
        match &self.hi {
            None => v == &self.lo,
            Some(hi) => v.pre.is_empty() && v >= &self.lo && v < hi,
        }
    }

    /// The newest of `versions` this range accepts.
    pub fn best<'a>(&self, versions: impl IntoIterator<Item = &'a Version>) -> Option<&'a Version> {
        versions.into_iter().filter(|v| self.matches(v)).max()
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).expect(s)
    }

    #[test]
    fn parses_release_and_prerelease_versions_only() {
        assert_eq!(v("1.2.3"), Version::new(1, 2, 3));
        assert_eq!(v("3.0.0-rc1").pre, "rc1");
        assert_eq!(v("3.0.0-rc.1-x").pre, "rc.1-x");
        for bad in [
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.2.x",
            "",
            "1.2.3-",
            "v1.2.3",
            "1.2.3+b",
            "1.0.0-rc..1",
            "1.0.0-rc.",
            "1.0.0-.rc",
            "1.0.0-rc.01",
            "1.0.0-r_c",
        ] {
            assert!(Version::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn orders_prereleases_before_their_release() {
        assert!(v("2.0.0-rc1") < v("2.0.0"));
        // SemVer precedence: numeric identifiers compare numerically.
        assert!(v("1.0.0-rc.2") < v("1.0.0-rc.10"));
        assert!(v("1.0.0-alpha") < v("1.0.0-alpha.1"));
        assert!(v("1.0.0-alpha.1") < v("1.0.0-alpha.beta"));
        assert!(v("1.0.0-1") < v("1.0.0-alpha"));
        assert!(v("1.10.0") > v("1.9.9"));
    }

    #[test]
    fn bump_from_names_the_largest_part_that_moved() {
        assert_eq!(v("1.2.4").bump_from(&v("1.2.3")), Some(Bump::Patch));
        assert_eq!(v("1.3.0").bump_from(&v("1.2.3")), Some(Bump::Minor));
        assert_eq!(v("2.0.0").bump_from(&v("1.2.3")), Some(Bump::Major));
        assert_eq!(v("1.2.3").bump_from(&v("1.2.3")), None);
        assert_eq!(v("1.2.2").bump_from(&v("1.2.3")), None);
        assert_eq!(v("1.2.3").bump(Bump::Minor), v("1.3.0"));
    }

    #[test]
    fn caret_and_tilde_ranges() {
        let r = |s: &str| Range::parse(s).expect(s);
        assert!(r("^1.2").matches(&v("1.2.0")));
        assert!(r("^1.2").matches(&v("1.9.3")));
        assert!(!r("^1.2").matches(&v("1.1.9")));
        assert!(!r("^1.2").matches(&v("2.0.0")));
        assert!(!r("^1.2").matches(&v("1.3.0-rc1")));
        assert!(r("^0.3").matches(&v("0.3.7")));
        assert!(!r("^0.3").matches(&v("0.4.0")));
        assert!(r("~1.2").matches(&v("1.2.9")));
        assert!(!r("~1.2").matches(&v("1.3.0")));
        assert!(r("1.2.3").matches(&v("1.2.3")));
        assert!(!r("=1.2.3").matches(&v("1.2.4")));
        for bad in ["^", "^1.x", ">=1", "^1..2", "1.2"] {
            assert!(Range::parse(bad).is_none(), "{bad}");
        }
        let vs = [v("1.1.0"), v("1.2.0"), v("1.4.1"), v("2.0.0")];
        assert_eq!(r("^1.2").best(&vs), Some(&vs[2]));
    }
}
