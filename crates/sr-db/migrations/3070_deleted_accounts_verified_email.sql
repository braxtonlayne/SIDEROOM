-- D-1104: registration also matches the staff archive of erased accounts, so that erasing a banned
-- account is not a way around the ban. Only verified addresses match. Rows archived before this
-- migration carry no record of verification and stay FALSE.
ALTER TABLE deleted_accounts ADD COLUMN email_verified BOOLEAN NOT NULL DEFAULT FALSE;
CREATE INDEX deleted_accounts_email_idx ON deleted_accounts (email) WHERE email_verified;
