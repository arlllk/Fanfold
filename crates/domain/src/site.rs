//! The sites works are downloaded from, as plugins.
//!
//! A site is one implementation of [`Site`]: its storage key, its name, and how its links
//! read. Every site Fanfold knows is in [`SITES`]. Nothing else in the domain names a site:
//! a [`Source`](crate::source::Source) is plain data (a site and the site's id for the page),
//! so adding a site is
//!
//! 1. an implementation of [`Site`] (a module next to [`ao3`] and [`wattpad`]),
//! 2. a line in [`SITES`],
//! 3. a row in the database's `sites` table (a migration with one `INSERT`),
//! 4. if FanFicFare needs settings for it, an entry in the downloader's site profiles,
//!
//! and, in the configuration, `[sites.<key>]` turns it off or adds FanFicFare settings.

use std::{cmp::Ordering, fmt, hash::Hash};

use thiserror::Error;

pub mod ao3;
pub mod wattpad;

/// One site works can be downloaded from.
pub trait Site: Send + Sync + 'static {
    /// Stable storage key: lower-case ASCII letters, digits and `-`. Never changes once
    /// stored (it is in `work_links` and in the `sites` table).
    fn key(&self) -> &'static str;

    /// The site's name, for people.
    fn name(&self) -> &'static str;

    /// What the site calls a work's page ("work", "story"), for people.
    fn page_noun(&self) -> &'static str {
        "page"
    }

    /// The page an http(s) link names, as the site's id for it in canonical form; `None`
    /// when the link is not on this site at all (another host), so the next site is asked.
    fn page_in(&self, url: &str) -> Option<Result<String, PageUrlError>>;

    /// Whether `id` is a page id in the canonical form [`Site::page_in`] returns.
    fn is_page_id(&self, id: &str) -> bool;

    /// The address of the page `id` (canonical: what the downloader is given).
    fn page_url(&self, id: &str) -> String;

    /// Whether the site's page is the work's record when the work has one there: its title,
    /// creators, tags and series are kept when the work is downloaded from a copy elsewhere.
    fn keeps_record(&self) -> bool {
        false
    }
}

/// Every site Fanfold knows. The first is the one a site-less form defaults to.
pub static SITES: &[SiteRef] = &[SiteRef::AO3, SiteRef::WATTPAD];

/// A handle on one of the [`SITES`]: cheap to copy, compared by key.
#[derive(Clone, Copy)]
pub struct SiteRef(&'static dyn Site);

impl SiteRef {
    pub const AO3: Self = Self(&ao3::Ao3);
    pub const WATTPAD: Self = Self(&wattpad::Wattpad);

    /// The site stored as `key`.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        SITES.iter().copied().find(|s| s.key() == key)
    }

    #[must_use]
    pub fn key(self) -> &'static str {
        self.0.key()
    }

    #[must_use]
    pub fn name(self) -> &'static str {
        self.0.name()
    }

    #[must_use]
    pub fn site(self) -> &'static dyn Site {
        self.0
    }
}

impl PartialEq for SiteRef {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for SiteRef {}

impl Hash for SiteRef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

impl PartialOrd for SiteRef {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SiteRef {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key().cmp(other.key())
    }
}

impl fmt::Debug for SiteRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

/// The site's name.
impl fmt::Display for SiteRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Why a link on a site does not name a work's page there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct PageUrlError(pub &'static str);

/// The sites downloads may come from: all of [`SITES`] unless the configuration turns some
/// off.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteSet {
    enabled: Vec<SiteRef>,
}

impl Default for SiteSet {
    fn default() -> Self {
        Self::all()
    }
}

impl SiteSet {
    #[must_use]
    pub fn all() -> Self {
        Self {
            enabled: SITES.to_vec(),
        }
    }

    /// Only `enabled`, in [`SITES`] order.
    #[must_use]
    pub fn only(enabled: &[SiteRef]) -> Self {
        Self {
            enabled: SITES
                .iter()
                .copied()
                .filter(|s| enabled.contains(s))
                .collect(),
        }
    }

    #[must_use]
    pub fn allows(&self, site: SiteRef) -> bool {
        self.enabled.contains(&site)
    }

    pub fn iter(&self) -> impl Iterator<Item = SiteRef> + '_ {
        self.enabled.iter().copied()
    }

    /// "AO3 and Wattpad", for people.
    #[must_use]
    pub fn names(&self) -> String {
        names(&self.enabled, "and")
    }

    /// "AO3 or Wattpad", for people.
    #[must_use]
    pub fn names_or(&self) -> String {
        names(&self.enabled, "or")
    }
}

/// "A", "A and B", "A, B and C" (with `and` or `or`).
pub(crate) fn names(sites: &[SiteRef], conjunction: &str) -> String {
    match sites {
        [] => "no site".to_owned(),
        [one] => one.name().to_owned(),
        [rest @ .., last] => format!(
            "{} {conjunction} {}",
            rest.iter().map(|s| s.name()).collect::<Vec<_>>().join(", "),
            last.name()
        ),
    }
}

/// `true` when `id` is a positive number that fits an `i64`, written canonically (no sign,
/// no leading zeros): the page ids of the sites that number their pages.
#[must_use]
pub fn is_canonical_number(id: &str) -> bool {
    id.parse::<u64>()
        .ok()
        .filter(|n| *n > 0 && i64::try_from(*n).is_ok())
        .is_some_and(|n| n.to_string() == id)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn every_site_has_a_distinct_well_formed_key() {
        let keys: HashSet<&str> = SITES.iter().map(|s| s.key()).collect();
        assert_eq!(keys.len(), SITES.len());
        for site in SITES {
            assert!(
                !site.key().is_empty()
                    && site.key().len() <= 32
                    && site
                        .key()
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{site:?}"
            );
            assert_eq!(SiteRef::from_key(site.key()), Some(*site));
        }
        assert_eq!(SiteRef::from_key("nowhere"), None);
    }

    #[test]
    fn a_site_set_keeps_the_order_of_sites() {
        let only = SiteSet::only(&[SiteRef::WATTPAD, SiteRef::AO3]);
        assert_eq!(only, SiteSet::all());
        let wattpad = SiteSet::only(&[SiteRef::WATTPAD]);
        assert!(!wattpad.allows(SiteRef::AO3));
        assert_eq!(wattpad.names(), "Wattpad");
        assert_eq!(SiteSet::all().names(), "AO3 and Wattpad");
        assert_eq!(SiteSet::all().names_or(), "AO3 or Wattpad");
        assert_eq!(SiteSet::only(&[]).names(), "no site");
    }

    #[test]
    fn canonical_numbers() {
        for good in ["1", "42", "9223372036854775807"] {
            assert!(is_canonical_number(good), "{good}");
        }
        for bad in ["", "0", "007", "+7", "-1", "x", "9223372036854775808", " 1"] {
            assert!(!is_canonical_number(bad), "{bad}");
        }
    }
}
