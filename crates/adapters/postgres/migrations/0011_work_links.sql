-- Works get an identity of their own: work_id is Fanfold's id for a work, and work_links says
-- which page on which site is which work. Until now every work was an AO3 work numbered as AO3
-- numbers it; those keep their number (and so their paths and page addresses), and from now on
-- a work first added from AO3 is still numbered after it. A work first added from any other
-- site gets an id from work_ids, which starts far above any AO3 number.
CREATE TABLE work_links (
    site        text   NOT NULL CHECK (site IN ('ao3', 'wattpad')),
    -- The site's own id for the page, in its canonical text form.
    site_id     text   NOT NULL CHECK (site_id <> ''),
    work_id     bigint NOT NULL CHECK (work_id > 0),
    added_at_ms bigint NOT NULL,
    -- A page is one work's.
    PRIMARY KEY (site, site_id)
);
CREATE INDEX work_links_by_work ON work_links (work_id, added_at_ms);
-- What work_sources refers to: a link together with the work it belongs to.
ALTER TABLE work_links ADD CONSTRAINT work_links_of_work UNIQUE (site, site_id, work_id);

CREATE SEQUENCE work_ids AS bigint START WITH 1000000000000 MINVALUE 1000000000000;

-- Every work known so far is the AO3 work of the same number: its first link (dated 0, before
-- any copy chosen for it).
INSERT INTO work_links (site, site_id, work_id, added_at_ms)
SELECT 'ao3', id::text, id, 0
FROM (
    SELECT target_id AS id FROM jobs WHERE target_kind = 'work'
    UNION SELECT work_id FROM books
    UNION SELECT work_id FROM works
    UNION SELECT work_id FROM work_sources
) known;

-- The copies chosen so far (Wattpad stories) are links of their works too.
INSERT INTO work_links (site, site_id, work_id, added_at_ms)
SELECT site, site_id::text, work_id, changed_at_ms
FROM work_sources
WHERE site <> 'ao3'
ORDER BY changed_at_ms
ON CONFLICT (site, site_id) DO NOTHING;

-- work_sources becomes the source each work is downloaded from, one of its own links.
ALTER TABLE work_sources DROP CONSTRAINT work_sources_check;
ALTER TABLE work_sources DROP CONSTRAINT work_sources_site_id_check;
ALTER TABLE work_sources ALTER COLUMN site_id TYPE text USING site_id::text;
UPDATE work_sources SET site_id = work_id::text WHERE site = 'ao3';
-- A story chosen for two works (which nothing prevented) stays with the first; the other work
-- goes back to downloading from its own first link.
DELETE FROM work_sources s
WHERE NOT EXISTS (
    SELECT 1 FROM work_links l
    WHERE l.site = s.site AND l.site_id = s.site_id AND l.work_id = s.work_id
);
ALTER TABLE work_sources ALTER COLUMN site_id SET NOT NULL;
ALTER TABLE work_sources ADD CONSTRAINT work_sources_is_a_link_of_the_work
    FOREIGN KEY (site, site_id, work_id) REFERENCES work_links (site, site_id, work_id);
