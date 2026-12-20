-- Watching works for updates on sites that send no notification (Wattpad): jobs can come from
-- a look at a work's page, and what each look saw is kept, one row per page looked at.
ALTER TABLE jobs DROP CONSTRAINT jobs_source_check;
ALTER TABLE jobs ADD CONSTRAINT jobs_source_check CHECK (source IN ('mail', 'manual', 'watch'));

CREATE TABLE page_looks (
    site              text    NOT NULL,
    site_id           text    NOT NULL,
    -- The last look, good or failed.
    looked_at_ms      bigint  NOT NULL,
    -- What the last good look saw (all NULL until one succeeds; a failed look keeps them).
    chapters          integer CHECK (chapters >= 0),
    last_published_ms bigint,
    complete          boolean,
    CHECK ((chapters IS NULL) = (complete IS NULL)),
    CHECK (chapters IS NOT NULL OR last_published_ms IS NULL),
    PRIMARY KEY (site, site_id),
    -- Only a work's own page is looked at.
    FOREIGN KEY (site, site_id) REFERENCES work_links (site, site_id) ON DELETE CASCADE
);
