//! Where a work's chapters are downloaded from.
//!
//! A [`Source`] is one page of a work on one site: its AO3 page, or a copy on Wattpad. It is
//! plain data, a [`SiteRef`] and the site's id for the page, so nothing here changes when a
//! site is added (see [`crate::site`]). A work ([`WorkId`](crate::work::WorkId)) is linked to
//! every source it is known by (a work deleted from AO3 keeps its AO3 link next to its
//! Wattpad one), and one of them may be chosen: the one it is downloaded from
//! ([`SourceRecord`]).

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::{
    Timestamp,
    site::{PageUrlError, SITES, SiteRef, SiteSet},
    work::Ao3WorkId,
};

/// One page of a work on one site, which it can be downloaded from.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "Parts", into = "Parts")]
pub struct Source {
    site: SiteRef,
    id: Box<str>,
}

impl Source {
    /// Page `id` on `site`; `None` unless `id` is in the site's canonical form.
    #[must_use]
    pub fn new(site: SiteRef, id: &str) -> Option<Self> {
        site.site().is_page_id(id).then(|| Self {
            site,
            id: id.into(),
        })
    }

    /// The AO3 work.
    #[must_use]
    pub fn from_ao3(work: Ao3WorkId) -> Self {
        Self {
            site: SiteRef::AO3,
            id: work.to_string().into(),
        }
    }

    /// Inverse of `(site().key(), site_id())`; only a known site and the canonical id form
    /// are accepted.
    #[must_use]
    pub fn from_parts(site: &str, id: &str) -> Option<Self> {
        Self::new(SiteRef::from_key(site)?, id)
    }

    #[must_use]
    pub const fn site(&self) -> SiteRef {
        self.site
    }

    /// The site's own id for the page, in canonical text form.
    #[must_use]
    pub fn site_id(&self) -> &str {
        &self.id
    }

    /// The site's name, for people.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.site.name()
    }

    /// The AO3 work, for a source on AO3.
    #[must_use]
    pub fn ao3(&self) -> Option<Ao3WorkId> {
        if self.is_ao3() {
            self.id.parse().ok().and_then(Ao3WorkId::new)
        } else {
            None
        }
    }

    #[must_use]
    pub fn is_ao3(&self) -> bool {
        self.site == SiteRef::AO3
    }

    /// Whether this page is the work's record when it has one (see [`Site::keeps_record`]).
    ///
    /// [`Site::keeps_record`]: crate::site::Site::keeps_record
    #[must_use]
    pub fn keeps_record(&self) -> bool {
        self.site.site().keeps_record()
    }

    /// The page's address.
    #[must_use]
    pub fn url(&self) -> String {
        self.site.site().page_url(&self.id)
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {}",
            self.site.name(),
            self.site.site().page_noun(),
            self.id
        )
    }
}

/// [`Source`]'s serialized form: `{"site": "<key>", "id": "<id>"}`.
#[derive(Serialize, Deserialize)]
struct Parts {
    site: String,
    id: String,
}

impl TryFrom<Parts> for Source {
    type Error = String;

    fn try_from(parts: Parts) -> Result<Self, Self::Error> {
        Self::from_parts(&parts.site, &parts.id)
            .ok_or_else(|| format!("not a page: {} {}", parts.site, parts.id))
    }
}

impl From<Source> for Parts {
    fn from(source: Source) -> Self {
        Self {
            site: source.site.key().to_owned(),
            id: source.id.into(),
        }
    }
}

/// A work's chosen source, and when it was last changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRecord {
    pub source: Source,
    pub changed_at: Timestamp,
}

impl SourceRecord {
    /// Whether a book stored at `book_updated_at` was made before the source changed, and so
    /// from another site: such a book is replaced from scratch, never updated, or one site's
    /// chapters would be appended to the other's.
    #[must_use]
    pub fn predates(&self, book_updated_at: Timestamp) -> bool {
        book_updated_at < self.changed_at
    }
}

/// Why a link cannot be a work's source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SourceUrlError {
    #[error("not a valid URL")]
    Malformed,
    #[error("only http and https are supported")]
    Scheme,
    #[error("only links to {} are supported", crate::site::names(SITES, "and"))]
    Host,
    /// On a site, but not a work's page there.
    #[error("{0}")]
    Page(PageUrlError),
    /// On a site downloads are turned off for.
    #[error("downloading from {0} is turned off")]
    Disabled(SiteRef),
}

/// A link to a work's page on any of the [`SITES`].
pub fn parse_source_url(input: &str) -> Result<Source, SourceUrlError> {
    let url = Url::parse(input.trim()).map_err(|_| SourceUrlError::Malformed)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(SourceUrlError::Scheme);
    }
    for site in SITES {
        if let Some(page) = site.site().page_in(input) {
            let id = page.map_err(SourceUrlError::Page)?;
            return Source::new(*site, &id).ok_or(SourceUrlError::Page(PageUrlError(
                "the site gave a page id it does not accept",
            )));
        }
    }
    Err(SourceUrlError::Host)
}

impl SiteSet {
    /// A link to a work's page on one of these sites.
    pub fn parse(&self, input: &str) -> Result<Source, SourceUrlError> {
        let source = parse_source_url(input)?;
        self.check(&source)?;
        Ok(source)
    }

    /// `source`, if downloads from its site are on.
    pub fn check(&self, source: &Source) -> Result<(), SourceUrlError> {
        if self.allows(source.site()) {
            Ok(())
        } else {
            Err(SourceUrlError::Disabled(source.site()))
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::site::{ao3, wattpad};

    fn story(n: u64) -> Source {
        Source::new(SiteRef::WATTPAD, &n.to_string()).unwrap()
    }

    fn work(n: u64) -> Source {
        Source::from_ao3(Ao3WorkId::new(n).unwrap())
    }

    #[test]
    fn story_links_in_every_common_shape() {
        for (input, expected) in [
            (
                "https://www.wattpad.com/story/123456789-the-lighthouse-keeper",
                123_456_789,
            ),
            ("https://www.wattpad.com/story/123456789", 123_456_789),
            ("http://wattpad.com/story/42-x?utm_source=share#c", 42),
            ("https://m.wattpad.com/story/7-a-b-c/parts", 7),
            ("  HTTPS://WWW.WATTPAD.COM/story/9  ", 9),
            ("https://www.wattpad.com/story/007-bond", 7),
        ] {
            assert_eq!(parse_source_url(input), Ok(story(expected)), "{input}");
        }
    }

    #[test]
    fn what_is_not_a_page_link_says_why() {
        let page = SourceUrlError::Page;
        for (input, err) in [
            ("not a url", SourceUrlError::Malformed),
            ("ftp://www.wattpad.com/story/1", SourceUrlError::Scheme),
            ("https://example.com/story/1", SourceUrlError::Host),
            (
                "https://www.wattpad.com.evil.com/story/1",
                SourceUrlError::Host,
            ),
            (
                "https://www.wattpad.com/987654-chapter-one",
                page(wattpad::CHAPTER_LINK),
            ),
            (
                "https://www.wattpad.com/987654",
                page(wattpad::CHAPTER_LINK),
            ),
            (
                "https://www.wattpad.com/user/someone",
                page(wattpad::NOT_A_STORY),
            ),
            ("https://www.wattpad.com/", page(wattpad::NOT_A_STORY)),
            ("https://www.wattpad.com/story/", page(wattpad::BAD_ID)),
            (
                "https://www.wattpad.com/story/abc-title",
                page(wattpad::BAD_ID),
            ),
            ("https://www.wattpad.com/story/-5", page(wattpad::BAD_ID)),
            (
                "https://www.wattpad.com/story/0-zero",
                page(wattpad::BAD_ID),
            ),
            (
                "https://www.wattpad.com/story/99999999999999999999",
                page(wattpad::BAD_ID),
            ),
            (
                "https://archiveofourown.org/series/1",
                page(ao3::NOT_A_WORK),
            ),
            ("https://archiveofourown.org/works/0", page(ao3::BAD_ID)),
        ] {
            assert_eq!(parse_source_url(input), Err(err), "{input}");
        }
        assert_eq!(
            SourceUrlError::Host.to_string(),
            "only links to AO3 and Wattpad are supported"
        );
    }

    #[test]
    fn an_ao3_link_is_an_ao3_source() {
        assert_eq!(
            parse_source_url("https://archiveofourown.org/works/10000001/chapters/3"),
            Ok(work(10_000_001))
        );
    }

    #[test]
    fn a_site_set_refuses_links_to_sites_it_leaves_out() {
        let only_ao3 = SiteSet::only(&[SiteRef::AO3]);
        assert_eq!(
            only_ao3.parse("https://www.wattpad.com/story/5"),
            Err(SourceUrlError::Disabled(SiteRef::WATTPAD))
        );
        assert_eq!(
            only_ao3.parse("https://archiveofourown.org/works/5"),
            Ok(work(5))
        );
        assert_eq!(
            SourceUrlError::Disabled(SiteRef::WATTPAD).to_string(),
            "downloading from Wattpad is turned off"
        );
    }

    #[test]
    fn urls_and_storage_form() {
        assert_eq!(
            work(10_000_001).url(),
            "https://archiveofourown.org/works/10000001"
        );
        assert_eq!(story(55).url(), "https://www.wattpad.com/story/55");
        for source in [work(10_000_001), story(55)] {
            assert_eq!(
                Source::from_parts(source.site().key(), source.site_id()),
                Some(source.clone())
            );
            assert_eq!(parse_source_url(&source.url()), Ok(source));
        }
        for (site, id) in [
            ("ao3", "0"),
            ("ao3", "007"),
            ("ao3", "+7"),
            ("ao3", ""),
            ("wattpad", "x"),
            ("ffnet", "1"),
        ] {
            assert_eq!(Source::from_parts(site, id), None, "{site} {id}");
        }
        assert!(work(1).is_ao3() && work(1).keeps_record());
        assert!(!story(1).is_ao3() && !story(1).keeps_record());
        assert_eq!(work(3).ao3(), Ao3WorkId::new(3));
        assert_eq!(story(1).ao3(), None);
        assert_eq!(story(1).name(), "Wattpad");
        assert_eq!(work(1).name(), "AO3");
        assert_eq!(work(4).to_string(), "AO3 work 4");
        assert_eq!(story(4).to_string(), "Wattpad story 4");
    }

    #[test]
    fn a_book_made_before_the_change_predates_it() {
        let at = |ms: i64| Timestamp::from_millisecond(ms).unwrap();
        let record = SourceRecord {
            source: story(1),
            changed_at: at(2_000),
        };
        assert!(record.predates(at(1_999)));
        assert!(!record.predates(at(2_000)));
        assert!(!record.predates(at(2_001)));
    }

    #[test]
    fn serde_shape() {
        assert_eq!(
            serde_json::to_string(&story(5)).unwrap(),
            r#"{"site":"wattpad","id":"5"}"#
        );
        assert_eq!(
            serde_json::from_str::<Source>(r#"{"site":"ao3","id":"4"}"#).unwrap(),
            work(4)
        );
        assert!(serde_json::from_str::<Source>(r#"{"site":"wattpad","id":"0"}"#).is_err());
        assert!(serde_json::from_str::<Source>(r#"{"site":"ffnet","id":"1"}"#).is_err());
    }

    proptest! {
        #[test]
        fn wattpad_urls_roundtrip(n in 1u64..=i64::MAX as u64) {
            prop_assert_eq!(parse_source_url(&story(n).url()), Ok(story(n)));
        }

        #[test]
        fn parsing_never_panics(s in "\\PC*") {
            if let Ok(source) = parse_source_url(&s) {
                prop_assert_eq!(parse_source_url(&source.url()), Ok(source));
            }
        }
    }
}
