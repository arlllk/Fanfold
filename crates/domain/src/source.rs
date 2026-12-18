//! Where a work's chapters are downloaded from.
//!
//! A work is always known by its AO3 id: that is its identity in the library, its path and
//! its history. Its *source* is where the downloader fetches it: AO3 itself unless the work
//! was pointed somewhere else, such as a Wattpad copy of a work deleted from AO3.

use std::{fmt, num::NonZeroU64};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

use crate::{
    Timestamp,
    work::{UrlError, WorkId, parse_work_url},
};

/// Numeric Wattpad story id, the number in `wattpad.com/story/<id>-<slug>`. Non-zero and
/// representable as `i64`, like the AO3 ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "u64", into = "u64")]
pub struct WattpadStoryId(NonZeroU64);

/// A value that is not a valid [`WattpadStoryId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("Wattpad story id must be between 1 and {max} (got {0})", max = i64::MAX)]
pub struct InvalidWattpadStoryId(pub u64);

impl WattpadStoryId {
    #[must_use]
    pub fn new(id: u64) -> Option<Self> {
        if i64::try_from(id).is_err() {
            return None;
        }
        NonZeroU64::new(id).map(Self)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// Storage form; lossless by construction.
    #[must_use]
    pub fn to_i64(self) -> i64 {
        i64::try_from(self.get()).unwrap_or(i64::MAX)
    }

    #[must_use]
    pub fn from_i64(id: i64) -> Option<Self> {
        u64::try_from(id).ok().and_then(Self::new)
    }

    /// The story's address in the form FanFicFare's Wattpad adapter reads without asking
    /// Wattpad's API first.
    #[must_use]
    pub fn canonical_url(self) -> String {
        format!("https://www.wattpad.com/story/{self}")
    }
}

impl TryFrom<u64> for WattpadStoryId {
    type Error = InvalidWattpadStoryId;

    fn try_from(value: u64) -> Result<Self, Self::Error> {
        Self::new(value).ok_or(InvalidWattpadStoryId(value))
    }
}

impl From<WattpadStoryId> for u64 {
    fn from(id: WattpadStoryId) -> Self {
        id.get()
    }
}

impl fmt::Display for WattpadStoryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Where a work is downloaded from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "site", content = "id", rename_all = "snake_case")]
pub enum Source {
    /// The work's own AO3 page.
    #[default]
    Ao3,
    /// A copy of the work on Wattpad.
    Wattpad(WattpadStoryId),
}

/// Stable storage names of the sites, [`Source::site`].
pub const SITES: [&str; 2] = ["ao3", "wattpad"];

impl Source {
    /// Stable storage name of the site.
    #[must_use]
    pub const fn site(self) -> &'static str {
        match self {
            Self::Ao3 => "ao3",
            Self::Wattpad(_) => "wattpad",
        }
    }

    /// The site's id for the work, in storage form; `None` for AO3, whose id is the work's.
    #[must_use]
    pub fn site_id(self) -> Option<i64> {
        match self {
            Self::Ao3 => None,
            Self::Wattpad(story) => Some(story.to_i64()),
        }
    }

    /// Inverse of `(site(), site_id())`.
    #[must_use]
    pub fn from_parts(site: &str, id: Option<i64>) -> Option<Self> {
        match (site, id) {
            ("ao3", None) => Some(Self::Ao3),
            ("wattpad", Some(id)) => WattpadStoryId::from_i64(id).map(Self::Wattpad),
            _ => None,
        }
    }

    /// The site's name, for people.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ao3 => "AO3",
            Self::Wattpad(_) => "Wattpad",
        }
    }

    #[must_use]
    pub const fn is_ao3(self) -> bool {
        matches!(self, Self::Ao3)
    }

    /// The address `work` is downloaded from.
    #[must_use]
    pub fn url_for(self, work: WorkId) -> String {
        match self {
            Self::Ao3 => work.canonical_url(),
            Self::Wattpad(story) => story.canonical_url(),
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ao3 => f.write_str("AO3"),
            Self::Wattpad(story) => write!(f, "Wattpad story {story}"),
        }
    }
}

/// A work's source, and when it was last changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

/// Why a link cannot become a work's source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SourceUrlError {
    #[error("not a valid URL")]
    Malformed,
    #[error("only http and https are supported")]
    Scheme,
    #[error("only AO3 and Wattpad links are supported")]
    Host,
    #[error("that is a link to another AO3 work (only this work's own AO3 link switches back)")]
    OtherWork,
    #[error("not a link to an AO3 work: {0}")]
    Ao3(UrlError),
    #[error(
        "that is a Wattpad chapter link; use the story's link (wattpad.com/story/<number>-…), from the story's page"
    )]
    WattpadPart,
    #[error("not a link to a Wattpad story (wattpad.com/story/<number>-…)")]
    NotAStory,
    #[error("the story id is not a valid number")]
    BadId,
}

const WATTPAD_HOSTS: [&str; 2] = ["wattpad.com", "m.wattpad.com"];

/// The story in a Wattpad link.
///
/// `/story/<id>` or `/story/<id>-<slug>`, any host in [`WATTPAD_HOSTS`] (with or without
/// `www.`), any query or fragment. A chapter link
/// (`/<id>-<slug>`) names a part, not the story; telling which story it belongs to takes a
/// request to Wattpad, so it is refused with a hint instead.
pub fn parse_wattpad_url(input: &str) -> Result<WattpadStoryId, SourceUrlError> {
    let url = Url::parse(input.trim()).map_err(|_| SourceUrlError::Malformed)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(SourceUrlError::Scheme);
    }
    let host = url.host_str().ok_or(SourceUrlError::Host)?;
    let host = host.strip_prefix("www.").unwrap_or(host);
    if !WATTPAD_HOSTS.contains(&host) {
        return Err(SourceUrlError::Host);
    }
    let mut segments = url.path_segments().ok_or(SourceUrlError::NotAStory)?;
    let first = segments.next().unwrap_or_default();
    let leading_number = |segment: &str| {
        let digits: &str = segment
            .split_once('-')
            .map_or(segment, |(number, _)| number);
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.to_owned())
    };
    if first != "story" {
        return Err(if leading_number(first).is_some() {
            SourceUrlError::WattpadPart
        } else {
            SourceUrlError::NotAStory
        });
    }
    let id = segments
        .next()
        .and_then(leading_number)
        .ok_or(SourceUrlError::BadId)?;
    id.parse::<u64>()
        .ok()
        .and_then(WattpadStoryId::new)
        .ok_or(SourceUrlError::BadId)
}

/// What the "Download from" form accepts for `work`: a Wattpad story link, or the work's
/// own AO3 link (to go back to AO3).
pub fn parse_source_url(input: &str, work: WorkId) -> Result<Source, SourceUrlError> {
    match parse_wattpad_url(input) {
        Err(SourceUrlError::Host) => {}
        other => return other.map(Source::Wattpad),
    }
    match parse_work_url(input) {
        Ok(linked) if linked == work => Ok(Source::Ao3),
        Ok(_) => Err(SourceUrlError::OtherWork),
        Err(UrlError::Host) => Err(SourceUrlError::Host),
        Err(e) => Err(SourceUrlError::Ao3(e)),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn story(n: u64) -> WattpadStoryId {
        WattpadStoryId::new(n).unwrap()
    }

    fn work(n: u64) -> WorkId {
        WorkId::new(n).unwrap()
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
        ] {
            assert_eq!(parse_wattpad_url(input), Ok(story(expected)), "{input}");
        }
    }

    #[test]
    fn what_is_not_a_story_link_says_why() {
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
                SourceUrlError::WattpadPart,
            ),
            (
                "https://www.wattpad.com/987654",
                SourceUrlError::WattpadPart,
            ),
            (
                "https://www.wattpad.com/user/someone",
                SourceUrlError::NotAStory,
            ),
            ("https://www.wattpad.com/", SourceUrlError::NotAStory),
            ("https://www.wattpad.com/story/", SourceUrlError::BadId),
            (
                "https://www.wattpad.com/story/abc-title",
                SourceUrlError::BadId,
            ),
            ("https://www.wattpad.com/story/-5", SourceUrlError::BadId),
            (
                "https://www.wattpad.com/story/0-zero",
                SourceUrlError::BadId,
            ),
            (
                "https://www.wattpad.com/story/99999999999999999999",
                SourceUrlError::BadId,
            ),
        ] {
            assert_eq!(parse_wattpad_url(input), Err(err), "{input}");
        }
    }

    #[test]
    fn the_form_takes_wattpad_or_this_works_own_ao3_link() {
        let w = work(10_000_001);
        assert_eq!(
            parse_source_url("https://www.wattpad.com/story/55-x", w),
            Ok(Source::Wattpad(story(55)))
        );
        assert_eq!(
            parse_source_url("https://archiveofourown.org/works/10000001/chapters/3", w),
            Ok(Source::Ao3)
        );
        for (input, err) in [
            (
                "https://archiveofourown.org/works/10000002",
                SourceUrlError::OtherWork,
            ),
            (
                "https://archiveofourown.org/series/1",
                SourceUrlError::Ao3(UrlError::NotAWork),
            ),
            ("https://example.com/works/10000001", SourceUrlError::Host),
            (
                "https://www.wattpad.com/1-part",
                SourceUrlError::WattpadPart,
            ),
            ("nonsense", SourceUrlError::Malformed),
        ] {
            assert_eq!(parse_source_url(input, w), Err(err), "{input}");
        }
    }

    #[test]
    fn urls_and_storage_form() {
        let w = work(10_000_001);
        assert_eq!(
            Source::Ao3.url_for(w),
            "https://archiveofourown.org/works/10000001"
        );
        assert_eq!(
            Source::Wattpad(story(55)).url_for(w),
            "https://www.wattpad.com/story/55"
        );
        for source in [Source::Ao3, Source::Wattpad(story(55))] {
            assert!(SITES.contains(&source.site()));
            assert_eq!(
                Source::from_parts(source.site(), source.site_id()),
                Some(source)
            );
        }
        assert_eq!(Source::from_parts("ao3", Some(1)), None);
        assert_eq!(Source::from_parts("wattpad", None), None);
        assert_eq!(Source::from_parts("wattpad", Some(0)), None);
        assert_eq!(Source::from_parts("ffnet", Some(1)), None);
        assert_eq!(Source::default(), Source::Ao3);
        assert!(Source::Ao3.is_ao3());
        assert!(!Source::Wattpad(story(1)).is_ao3());
        assert_eq!(Source::Wattpad(story(1)).name(), "Wattpad");
        assert_eq!(Source::Ao3.name(), "AO3");
    }

    #[test]
    fn a_book_made_before_the_change_predates_it() {
        let at = |ms: i64| Timestamp::from_millisecond(ms).unwrap();
        let record = SourceRecord {
            source: Source::Wattpad(story(1)),
            changed_at: at(2_000),
        };
        assert!(record.predates(at(1_999)));
        assert!(!record.predates(at(2_000)));
        assert!(!record.predates(at(2_001)));
    }

    #[test]
    fn serde_shape() {
        assert_eq!(
            serde_json::to_string(&Source::Wattpad(story(5))).unwrap(),
            r#"{"site":"wattpad","id":5}"#
        );
        assert_eq!(
            serde_json::to_string(&Source::Ao3).unwrap(),
            r#"{"site":"ao3"}"#
        );
        assert!(serde_json::from_str::<Source>(r#"{"site":"wattpad","id":0}"#).is_err());
    }

    proptest! {
        #[test]
        fn canonical_url_roundtrips(n in 1u64..=i64::MAX as u64) {
            prop_assert_eq!(parse_wattpad_url(&story(n).canonical_url()), Ok(story(n)));
        }

        #[test]
        fn parsing_never_panics(s in "\\PC*", n in 1u64..1000) {
            let _ = parse_source_url(&s, work(n));
        }
    }
}
