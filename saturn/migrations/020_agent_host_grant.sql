-- Per-agent grants to reach a non-public host (VPN/LAN resources), added only
-- after the human user approves the agent's `request_private_host` request.
--
-- The row pins `(host, ip)` together: the guard re-resolves at request time and
-- requires the resolved address to match a granted pair, so a later DNS answer
-- pointing the same hostname at a different private address is still refused.
-- Loopback and cloud-metadata addresses are never grantable — the guard rejects
-- them before a request is ever offered to the user.
CREATE TABLE IF NOT EXISTS agent_host_grant (
    agent_id TEXT NOT NULL,
    host TEXT NOT NULL,
    ip TEXT NOT NULL,
    granted_at INTEGER NOT NULL,

    PRIMARY KEY (agent_id, host, ip),
    FOREIGN KEY (agent_id) REFERENCES agents(id)
);

CREATE INDEX IF NOT EXISTS idx_agent_host_grant_agent
    ON agent_host_grant(agent_id);
