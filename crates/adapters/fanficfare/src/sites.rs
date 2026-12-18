//! What FanFicFare needs to know about each site: the downloader's half of a site plugin
//! (the domain's half is `fanfold_domain::site::Site`).
//!
//! FanFicFare reads most sites without help, so a site needs an entry in [`PROFILES`] only
//! when it needs settings, the browser, or a different reading of its tags. Everything here
//! reaches the worker as plain data (the request's `browser` and `tag_lists`, the personal
//! ini), so the Python side never names a site.

use fanfold_domain::site::SiteRef;

/// How FanFicFare downloads from one site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SiteProfile {
    /// The site's section in FanFicFare's ini (its domain); `""` for none.
    pub ini_section: &'static str,
    /// Settings FanFicFare needs for the site, ini lines for [`SiteProfile::ini_section`].
    pub ini: &'static str,
    /// Fetch through fanfold-browser, when one is configured (a site behind Cloudflare).
    pub browser: bool,
    /// Which of FanFicFare's metadata lists hold which kind of tag, as `(list, kind)` pairs;
    /// `None` for the worker's own reading (AO3's lists).
    pub tag_lists: Option<&'static [(&'static str, &'static str)]>,
}

impl SiteProfile {
    /// For a site FanFicFare reads without help.
    pub const PLAIN: Self = Self {
        ini_section: "",
        ini: "",
        browser: false,
        tag_lists: None,
    };
}

/// The sites that need more than [`SiteProfile::PLAIN`], by site key.
pub static PROFILES: &[(&str, SiteProfile)] = &[
    (
        "ao3",
        SiteProfile {
            // The section is written with the login (`ini.rs`), which comes first.
            ini_section: "archiveofourown.org",
            ini: "",
            // Cloudflare and AO3's bot filter.
            browser: true,
            tag_lists: None,
        },
    ),
    (
        "wattpad",
        SiteProfile {
            ini_section: "www.wattpad.com",
            // Mature stories, as AO3's adult works (no login; the story API needs none).
            ini: "is_adult:true",
            browser: false,
            // One kind of tag, which FanFicFare calls "genre": free-form tags.
            tag_lists: Some(&[("genre", "freeform")]),
        },
    ),
];

/// How FanFicFare downloads from `site`.
#[must_use]
pub fn profile(site: SiteRef) -> SiteProfile {
    PROFILES
        .iter()
        .find(|(key, _)| *key == site.key())
        .map_or(SiteProfile::PLAIN, |(_, p)| *p)
}

#[cfg(test)]
mod tests {
    use fanfold_domain::site::SITES;

    use super::*;

    #[test]
    fn every_profile_is_for_a_known_site() {
        for (key, _) in PROFILES {
            assert!(SiteRef::from_key(key).is_some(), "{key}");
        }
        for site in SITES {
            let p = profile(*site);
            assert!(p.ini.is_empty() || !p.ini_section.is_empty(), "{site:?}");
        }
        assert!(profile(SiteRef::AO3).browser);
        assert!(!profile(SiteRef::WATTPAD).browser);
    }
}
