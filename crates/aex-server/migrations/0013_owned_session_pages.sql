CREATE INDEX sessions_owned_brain_page ON sessions (account, id COLLATE "C")
WHERE state='owned' AND runtime='brain';
