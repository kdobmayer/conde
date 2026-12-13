-- Antigravity conversations as a harness kind.
ALTER TABLE agents DROP CONSTRAINT agents_address_kind_check,
    ADD CONSTRAINT agents_address_kind_check
        CHECK (address_kind IN ('claude', 'codex', 'antigravity', 'human', 'mailbox')),
    DROP CONSTRAINT agents_actor_kind_check,
    ADD CONSTRAINT agents_actor_kind_check
        CHECK (actor_kind IN ('claude', 'codex', 'antigravity', 'human', 'service'));
