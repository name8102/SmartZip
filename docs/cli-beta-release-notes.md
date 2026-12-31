SmartZip 0.1.0-beta.1 for Linux x86_64 (Ubuntu 24.04+) and macOS arm64 (macOS 14+).

Desktop archives include GUI + CLI; CLI-only archives remain available. Verify the SHA-256 file, then run `smartzip doctor` to check the bundled 7-Zip library and worker. See the included desktop-beta.md for installation, upgrade, removal, dependencies and recovery boundaries. macOS applications are ad-hoc signed, not notarized.

This beta provides intelligent extraction, archive browsing and bounded text/image previews, persistent execution and interrupted-commit recovery. It fixes legacy ZIP names, unverified listing-password hints, long-prefix scanning and duplicate inputs across concurrent roots. It also supports archive creation and editing. Upgrade the SDK, CLI, worker and integrations together: service requests and session opens require protocol v3 and member selections require a matching catalog version.

Back up configuration and the database before upgrading. Use the documented database backup and migration commands before switching all writers to the new database. Extraction preserves already verified outputs; temporary passwords are not persisted in execution snapshots. Resource limits are periodic checks, not an OS sandbox. Password storage is plaintext. Linux commit crash tests do not establish power-loss durability or macOS native GUI acceptance.
