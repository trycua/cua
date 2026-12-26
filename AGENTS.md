Follow [CONTRIBUTING.md](.github/CONTRIBUTING.md) for credit and release scope.
Report suspected vulnerabilities privately via [SECURITY.md](.github/SECURITY.md).
Use `bin/ci --quick` on shared hosts. Keep desktop input and VM tests isolated and opt-in.
Delete superseded code instead of adding parallel paths; keep shared logic in core crates and avoid synchronous waits on hot paths.
