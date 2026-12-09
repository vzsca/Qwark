# Local backups and account security

## Backups

Qwark stores backups under the application's local data directory:

- Windows: `%LOCALAPPDATA%\\local-ai-platform\\backups`
- macOS: `~/Library/Application Support/local-ai-platform/backups`
- Linux: `$XDG_DATA_HOME/local-ai-platform/backups`, or `~/.local/share/local-ai-platform/backups`

A backup contains:

- a transactionally consistent SQLite snapshot created with SQLite `VACUUM INTO`;
- the managed `models/` directory;
- the `logs/` directory, including the audit log;
- a versioned `manifest.json` with SHA-256 hashes and file sizes.

The backup is verified after creation. Verification checks the manifest, exact file set, file sizes, SHA-256 hashes and SQLite `integrity_check`. Symbolic links and special files are rejected. The cache and existing backup directory are excluded. A short-lived application data lock serializes backup snapshots with GGUF imports, model removals and restore operations. Incomplete multipart upload staging files are not included.

The current backup scope does **not** include installed components, the external component permission file, the runtime configuration file or operating-system settings. Local backups are uncompressed directory trees and contain the local account database, so the local backup directory must remain private. For portable copies, Qwark supports authenticated encrypted export/import using AES-256-GCM and PBKDF2-HMAC-SHA256 (600,000 iterations). The passphrase must be 12–1024 bytes.

Create and inspect backups from the Settings page, or use the CLI:

```bash
qwark backup create
qwark backup list
qwark backup verify <backup-id>
qwark backup export-encrypted <backup-id> <file.qwarkenc>
qwark backup import-encrypted <file.qwarkenc>
```

Encrypted import/export reads the passphrase from standard input, not command-line arguments or logs. Supply it through a protected input pipe or file descriptor; the CLI refuses interactive terminal input because it cannot safely disable terminal echo. Export writes an authenticated encrypted package. Import decrypts into a private, temporary staging directory, validates every path, size and SHA-256 digest, verifies the SQLite database, and only then registers the imported backup. Temporary plaintext staging is removed on success or failure. Keep the passphrase separate from the encrypted file; losing it makes the export unrecoverable.

To restore, stop Qwark completely first, then run:

```bash
qwark backup restore <backup-id>
```

Restore verifies the backup before touching current data, stages replacement files, clears the cache, and preserves the previous database/models/logs/cache for rollback if installation fails. Model removal uses a same-directory recovery marker so startup can restore a model if the catalogue update was interrupted, or finish deleting it if the catalogue update already committed. If rollback itself fails, Qwark leaves the recovery directory in place and reports its path. Do not start Qwark until you have resolved that recovery state.

Backups are currently manual. Automatic scheduling, retention policies and compression are not implemented yet.

## Optional two-factor authentication

Qwark supports optional TOTP (RFC 6238) compatible with common authenticator applications:

- six-digit SHA-1 TOTP codes with a 30-second period and a one-step clock-skew window;
- password reauthentication before enrollment and confirmation;
- ten one-time recovery codes generated with 128 bits of randomness;
- recovery codes stored only as SHA-256 hashes and consumed on use;
- password plus a valid TOTP/recovery code required to disable 2FA;
- disabling 2FA revokes all active sessions.

The TOTP seed is encrypted with AES-256-GCM using a key derived from the account password and a separate random salt. The seed is not stored as plaintext in SQLite. If the account password changes in a future version, the seed-encryption key must be re-derived and the stored seed re-encrypted as part of that password-change flow.

Enrollment is optional and is managed in **Settings → Two-factor authentication**. Save the recovery codes outside the Qwark installation; they are displayed only once. A recovery code should be treated like a password.

If an authenticator is unavailable, use one unused recovery code at sign-in. Each recovery code works once. Disabling 2FA signs out all sessions, after which sign in again with the account password.

The TOTP seed and account state are included in the SQLite backup. A restored backup therefore restores the 2FA configuration as well; the same account password is required to decrypt the TOTP seed.
