# Windows Docker startup recovery

Run `scripts/Install-LocalAutostart.ps1` once after local initialization. It installs **Echelon Nano - Autostart** under the `\Echelon Nano\` Task Scheduler folder, for the same logged-in Windows user who owns the DPAPI recovery material. It runs hidden at logon and every minute, without storing a Windows password. Docker Desktop must already be running; the helper does not start or restart the shared Docker engine.

The five persistent Compose services use `restart: unless-stopped`. After Docker restarts, the host helper checks the configured installation, Docker context, user SID and the identities of all three persistent volumes. It refuses missing/replaced data volumes and an uninitialized Vault instead of creating an empty installation. An intentionally stopped Vault/installation remains stopped.

Vault volume permissions are prepared by an explicit `run --rm` initialization step. Ordinary `start` and restart operations do not depend on retaining a completed helper container. Bootstrap and permissions helpers leave no stopped backup/initialization containers behind.

If Vault is sealed, the helper decrypts the existing recovery material with CurrentUser DPAPI and sends the unseal key through a private process stdin pipe. It does not put the key in command arguments, environment variables, logs or a permanent container mount. It first allows the existing Core to become ready. If the scoped Core token has expired, the helper uses the existing initialization flow to rotate it and recreate only the necessary services. That fallback uses the same ACL-restricted temporary bootstrap files as manual initialization and removes them in `finally`. It neither imports other applications' credentials nor calls a model.

Backup, initialization and automatic recovery share a reentrant per-installation file lock. Another process cannot enter maintenance while a backup has stopped Core/Vault. Healthy checks do not rotate credentials or restart containers. A running Core with active business work is not forcibly replaced. Startup never resumes business Tasks, ingestion or reviews: the server retains interrupted checkpoints and still requires explicit reconciliation/resume.

`local-autostart.json` and the latest safe `local-autostart-status.json` live under ignored, restricted `.runtime`. Recovery needs this user's Windows logon session; it is not a pre-logon Windows service or an external KMS auto-unseal configuration. See Microsoft's [interactive task logon contract](https://learn.microsoft.com/en-us/windows/win32/taskschd/taskschedulerschema-logontype-principaltype-element).

For deliberate maintenance, use the normal backup/initialization scripts or disable the task:

```powershell
Disable-ScheduledTask -TaskPath '\Echelon Nano\' -TaskName 'Echelon Nano - Autostart'
Enable-ScheduledTask -TaskPath '\Echelon Nano\' -TaskName 'Echelon Nano - Autostart'
```

`scripts/Install-LocalAutostart.ps1 -Remove` removes the scheduled task without deleting data or credentials. Manual recovery remains `scripts/Initialize-Local.ps1 -SkipBuild`.

`scripts/Verify-LocalAutostart.ps1` checks syntax, concurrent maintenance exclusion, volume identity rejection and unavailable Docker handling. With `-RestartProject`, it requires zero active business jobs, cold-restarts only this Compose project's five containers, observes sealed Vault, and waits for the actual scheduled trigger to recover the service. It also injects an invalid scoped Core credential, verifies protected rotation and readiness, compares business-table fingerprints, and checks that other projects were untouched. It does not restart the shared Docker Desktop engine. Verification creates no synthetic business/knowledge records or additional backup images.
