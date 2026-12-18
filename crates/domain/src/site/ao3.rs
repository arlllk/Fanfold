//! Archive of Our Own, the site Fanfold was built for.
//!
//! Its work pages are the record of a work (see [`Site::keeps_record`]); mail notifications
//! and series are AO3's alone, and live in [`crate::work`] and [`crate::mail`].

use super::{PageUrlError, Site, is_canonical_number};
use crate::work::{Ao3WorkId, UrlError, parse_work_url};

/// [`Site`] for AO3: pages are works, `archiveofourown.org/works/<number>`.
#[derive(Debug, Clone, Copy)]
pub struct Ao3;

pub const NOT_A_WORK: PageUrlError =
    PageUrlError("not a link to an AO3 work (archiveofourown.org/works/<number>)");
pub const BAD_ID: PageUrlError = PageUrlError("the AO3 work number is not valid");

impl Site for Ao3 {
    fn key(&self) -> &'static str {
        "ao3"
    }

    fn name(&self) -> &'static str {
        "AO3"
    }

    fn page_noun(&self) -> &'static str {
        "work"
    }

    fn page_in(&self, url: &str) -> Option<Result<String, PageUrlError>> {
        match parse_work_url(url) {
            Ok(work) => Some(Ok(work.to_string())),
            Err(UrlError::Host | UrlError::Malformed | UrlError::Scheme) => None,
            Err(UrlError::NotAWork) => Some(Err(NOT_A_WORK)),
            Err(UrlError::BadId) => Some(Err(BAD_ID)),
        }
    }

    fn is_page_id(&self, id: &str) -> bool {
        is_canonical_number(id)
    }

    fn page_url(&self, id: &str) -> String {
        format!("https://archiveofourown.org/works/{id}")
    }

    fn keeps_record(&self) -> bool {
        true
    }
}

impl From<Ao3WorkId> for crate::source::Source {
    fn from(work: Ao3WorkId) -> Self {
        Self::from_ao3(work)
    }
}
