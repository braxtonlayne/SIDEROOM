-- 3080: restoring an old email address (D-1089).
-- A purpose of its own for the "This wasn't me" link of a change the member made: the row's
-- `email` column (already present) remembers the address the link was sent to, and using the
-- link can put it back. `cancel_email_change` rows stay sign-out only (staff notices, and links
-- mailed before this). Adding an enum value is safe inside the migration transaction as long as
-- it is not used here.
ALTER TYPE email_token_purpose ADD VALUE IF NOT EXISTS 'revert_email_change';
