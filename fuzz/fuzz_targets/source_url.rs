//! Any string: parsing never panics; an accepted Wattpad link names a story whose canonical
//! URL parses back to it, an accepted AO3 link is a work link, and a source's canonical URL
//! parses back to the same source.
#![no_main]

use fanfold_domain::{
    source::{Source, parse_source_url, parse_wattpad_url},
    work::parse_work_url,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let input = String::from_utf8_lossy(data);
    let Ok(source) = parse_source_url(&input) else {
        return;
    };
    match source {
        Source::Wattpad(story) => {
            assert_eq!(parse_wattpad_url(&story.canonical_url()), Ok(story));
            assert!(story.get() > 0 && i64::try_from(story.get()).is_ok());
        }
        Source::Ao3(work) => assert_eq!(parse_work_url(&input), Ok(work)),
    }
    assert_eq!(parse_source_url(&source.url()), Ok(source));
    assert_eq!(
        Source::from_parts(source.site(), &source.site_id()),
        Some(source)
    );
});
