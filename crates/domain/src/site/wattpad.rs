//! Wattpad, where works deleted from AO3 are often found again. Pages are stories,
//! `wattpad.com/story/<number>-<slug>`.

use url::Url;

use super::{PageUrlError, Site, is_canonical_number};

/// [`Site`] for Wattpad.
#[derive(Debug, Clone, Copy)]
pub struct Wattpad;

const HOSTS: [&str; 2] = ["wattpad.com", "m.wattpad.com"];

pub const CHAPTER_LINK: PageUrlError = PageUrlError(
    "that is a Wattpad chapter link; use the story's link (wattpad.com/story/<number>-…), from the story's page",
);
pub const NOT_A_STORY: PageUrlError =
    PageUrlError("not a link to a Wattpad story (wattpad.com/story/<number>-…)");
pub const BAD_ID: PageUrlError = PageUrlError("the Wattpad story number is not valid");

impl Site for Wattpad {
    fn key(&self) -> &'static str {
        "wattpad"
    }

    fn name(&self) -> &'static str {
        "Wattpad"
    }

    fn page_noun(&self) -> &'static str {
        "story"
    }

    /// `/story/<id>` or `/story/<id>-<slug>`, on any of [`HOSTS`] (with or without `www.`),
    /// any query or fragment. A chapter link (`/<id>-<slug>`) names a part, not the story;
    /// telling which story it belongs to takes a request to Wattpad, so it is refused with a
    /// hint instead.
    fn page_in(&self, url: &str) -> Option<Result<String, PageUrlError>> {
        let url = Url::parse(url.trim()).ok()?;
        let host = url.host_str()?;
        if !HOSTS.contains(&host.strip_prefix("www.").unwrap_or(host)) {
            return None;
        }
        Some(story_in(&url))
    }

    fn is_page_id(&self, id: &str) -> bool {
        is_canonical_number(id)
    }

    /// The form FanFicFare's Wattpad adapter reads without asking Wattpad's API first.
    fn page_url(&self, id: &str) -> String {
        format!("https://www.wattpad.com/story/{id}")
    }
}

/// The number a path segment starts with (`123` in `123-a-title`).
fn leading_number(segment: &str) -> Option<&str> {
    let digits = segment
        .split_once('-')
        .map_or(segment, |(number, _)| number);
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then_some(digits)
}

fn story_in(url: &Url) -> Result<String, PageUrlError> {
    let mut segments = url.path_segments().ok_or(NOT_A_STORY)?;
    let first = segments.next().unwrap_or_default();
    if first != "story" {
        return Err(if leading_number(first).is_some() {
            CHAPTER_LINK
        } else {
            NOT_A_STORY
        });
    }
    let digits = segments.next().and_then(leading_number).ok_or(BAD_ID)?;
    let id = digits.parse::<u64>().map_err(|_| BAD_ID)?.to_string();
    if is_canonical_number(&id) {
        Ok(id)
    } else {
        Err(BAD_ID)
    }
}
