//! Any string, for any work: parsing never panics; an accepted Wattpad link names a story
//! whose canonical URL parses back to it, and AO3 is accepted only as the work's own link.
#![no_main]

use fanfold_domain::{
    source::{Source, parse_source_url, parse_wattpad_url},
    work::{WorkId, parse_work_url},
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&first, rest)) = data.split_first() else {
        return;
    };
    let Some(work) = WorkId::new(u64::from(first) + 1) else {
        return;
    };
    let input = String::from_utf8_lossy(rest);
    match parse_source_url(&input, work) {
        Ok(Source::Wattpad(story)) => {
            assert_eq!(parse_wattpad_url(&story.canonical_url()), Ok(story));
            assert!(story.get() > 0 && i64::try_from(story.get()).is_ok());
        }
        Ok(Source::Ao3) => assert_eq!(parse_work_url(&input), Ok(work)),
        Err(_) => {}
    }
});
