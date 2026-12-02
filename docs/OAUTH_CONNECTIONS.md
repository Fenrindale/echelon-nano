# OAuth reconnection

Returning sign-in reuses the selected registration's issued client ID, validated subject and the installation's stable host ID. It creates fresh state, nonce and PKCE parameters. The existing connection ID and Vault path remain stable; successful sign-in replaces its atomic token record and advances its generation. Token refresh also replaces this record instead of adding a connection.

`POST /v1/auth/start {}` reuses the sole active registration. If several are saved, callers must select `connection_id`. First sign-in can create a registration when none exists. Only an explicit `{ "new_account": true }` request registers an additional account. `scripts/Start-Login.ps1 -ConnectionId ID` selects a registration; `-NewAccount` explicitly requests another. Conflicting selectors are rejected.

Settings offers **다시 로그인** per account and distinguishes **ChatGPT 다시 연결** from **다른 ChatGPT 계정 추가**. Completing sign-in selects the returned connection, refreshes its model catalog and clears previous local errors. A rejected renewable grant is marked as requiring reauthorization rather than continuing to report a healthy connection.

`POST /v1/auth/connections/{id}/archive` deactivates an obsolete registration locally. It is operator-only, refuses a registration used by running/queued work, and is idempotent. Inactive registrations are excluded from the active picker and cannot make model/refresh requests. Registration metadata, encrypted historical credentials and usage/audit evidence remain preserved. This is local deactivation, not a claim of remote token revocation. Existing Task/checkpoint references are never silently redirected to another identity.

Distinct registrations are not merged by email or presumed account similarity. Their issued clients and validated identities remain separate. This follows the official [accounts and sessions](https://developers.openai.com/siwc/token-sharing-open-source/profiles-and-sessions) contract.

Verify with `docker build --target checks .`, the isolated PostgreSQL suite and `scripts/Verify-OAuthRegistration.ps1` in a fresh port-18432 verification copy. The fixture verifies returning URLs, fresh anti-replay parameters, ambiguous-account rejection, explicit new registration and inactive-account guards without contacting OpenAI. `scripts/Verify-LiveOAuth.ps1 -ConnectionId ID` separately verifies actual inference, coalesced refresh and inference after rotation using the explicitly connected account. Only an actual consented callback establishes live reauthorization success.
