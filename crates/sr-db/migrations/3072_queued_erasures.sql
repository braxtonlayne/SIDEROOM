-- moderation-admin-server-6: a pending row in account_delete_requests was never shown to anyone. Put
-- the ones still waiting into the data-request queue, where staff verify and run them.
INSERT INTO data_requests (id, kind, person_id, account_id, state, note, received_at, due_at, created_by)
SELECT r.id, 'erasure', a.person_id, a.id, 'open', r.reason, r.created_at,
       r.created_at + interval '30 days', r.requested_by
FROM account_delete_requests r
JOIN accounts a ON a.id = r.account_id
WHERE r.state = 'pending' AND a.state <> 'deleted'
ON CONFLICT DO NOTHING;
