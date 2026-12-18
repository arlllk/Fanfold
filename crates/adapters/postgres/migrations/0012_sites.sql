-- The sites works are downloaded from, one row per site Fanfold knows (domain::site::SITES).
-- Adding a site is a migration with one INSERT here; links and chosen sources refer to it, so
-- no other table changes.
CREATE TABLE sites (
    -- The site's storage key (Site::key): never changes once stored.
    key  text PRIMARY KEY CHECK (key ~ '^[a-z0-9-]{1,32}$'),
    -- Its name, for people reading the database.
    name text NOT NULL
);
INSERT INTO sites (key, name) VALUES ('ao3', 'AO3'), ('wattpad', 'Wattpad');

ALTER TABLE work_links DROP CONSTRAINT work_links_site_check;
ALTER TABLE work_links ADD CONSTRAINT work_links_site_fkey FOREIGN KEY (site) REFERENCES sites;
-- work_sources refers to work_links, which refers to sites.
ALTER TABLE work_sources DROP CONSTRAINT work_sources_site_check;
