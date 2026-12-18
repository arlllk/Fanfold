-- Where a work is downloaded from, when that is not its own AO3 page (a copy of a work deleted
-- from AO3, for example). No row: AO3. A row for 'ao3' remembers when the work was switched
-- back, so a book made from the copy is replaced from scratch rather than updated.
-- Not tied to books: removing a book keeps its work's source.
CREATE TABLE work_sources (
    work_id       bigint PRIMARY KEY CHECK (work_id > 0),
    site          text   NOT NULL CHECK (site IN ('ao3', 'wattpad')),
    -- The site's own id for the work; none for AO3, whose id is the work's.
    site_id       bigint CHECK (site_id > 0),
    changed_at_ms bigint NOT NULL,
    CHECK ((site = 'ao3') = (site_id IS NULL))
);
