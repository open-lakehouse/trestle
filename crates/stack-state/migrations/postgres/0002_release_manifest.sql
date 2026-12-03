-- Shared schema version 2: the release manifest (`neon-manifest.json`) an environment's Neon
-- Functions deploy from, with its draft and with each revision, so every path plans with it.
-- NULL without one, and for environments and revisions from before.

ALTER TABLE environment ADD COLUMN draft_release_manifest TEXT;
ALTER TABLE revision ADD COLUMN release_manifest TEXT;
