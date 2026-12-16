# Security policy

## Supported versions

Only the latest release receives security fixes. Run `citadel update` to get it.

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub:
**Security → Report a vulnerability** on
[mberetvas/citadel](https://github.com/mberetvas/citadel/security/advisories/new).

Do not open a public issue, pull request or discussion for a vulnerability.

You can expect a first reply within a week. Once a fix is released, the advisory is published
with credit to the reporter, unless you ask to stay anonymous.

## Verifying a release

Every release asset carries a signed build provenance attestation, and published releases are
immutable. To check a downloaded archive:

```bash
gh attestation verify citadel-vX.Y.Z-<target>.tar.gz -R mberetvas/citadel
```
