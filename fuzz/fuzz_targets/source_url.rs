//! Any string: parsing never panics; an accepted link names a page in its site's canonical
//! form, whose URL parses back to the same source; an AO3 source is an AO3 work link.
#![no_main]

use fanfold_domain::{source::parse_source_url, work::parse_work_url};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let input = String::from_utf8_lossy(data);
    let Ok(source) = parse_source_url(&input) else {
        return;
    };
    assert!(source.site().site().is_page_id(source.site_id()));
    if let Some(work) = source.ao3() {
        assert_eq!(parse_work_url(&input), Ok(work));
    }
    assert_eq!(parse_source_url(&source.url()), Ok(source.clone()));
    assert_eq!(
        fanfold_domain::source::Source::from_parts(source.site().key(), source.site_id()),
        Some(source)
    );
});
