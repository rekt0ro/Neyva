# Security Policy

## Supported Versions

Neyva recommends using the latest stable release.

| Version | Supported |
|---|---|
| Latest stable release | Yes |
| Older releases | No |

Security fixes are primarily provided for the latest stable release. Users are encouraged to update to the latest version before reporting an issue.

## Reporting a Vulnerability

Please do not report security vulnerabilities through public GitHub Issues, Discussions, or Pull Requests.

Use GitHub's **Report a vulnerability** feature in the repository's Security tab to submit a private vulnerability report.

If private vulnerability reporting is unavailable, contact the repository maintainer privately through [GitHub](https://github.com/rekt0ro). Do not publicly disclose the vulnerability before coordinating with the maintainer.

When submitting a report, please include:

- A clear description of the vulnerability.
- The affected Neyva version or commit.
- The potential security impact.
- Steps to reproduce the issue.
- A proof of concept, screenshots, or relevant logs, if available.
- Any relevant operating system and environment details.

Please remove personal information, private file paths, access tokens, and sensitive media metadata from diagnostic information before sharing it.

## Scope

The following components are within the scope of this policy:

- Neyva desktop application and its Rust source code.
- Audio decoding, file parsing, and metadata extraction.
- Local music library scanning and filesystem operations.
- Audio metadata and artwork modification.
- Online metadata, lyrics, artwork, and fingerprint integrations.
- Configuration, caching, and local data storage.
- Official release packages and distribution artifacts.
- Official GitHub Actions and repository automation.

Security issues in bundled or integrated third-party dependencies are also relevant when they affect Neyva.

## Responsible Disclosure

Please allow the maintainer reasonable time to investigate and address a reported vulnerability before any public disclosure.

The maintainer aims to:

- Acknowledge vulnerability reports within 7 calendar days.
- Provide an initial assessment within 14 calendar days.
- Keep the reporter informed about significant investigation and remediation progress.
- Coordinate public disclosure after an appropriate fix or mitigation is available.

Response and remediation timelines may vary depending on the complexity and severity of the issue.

## Disclosure

Please avoid publishing vulnerability details, exploit code, or proof-of-concept attacks before coordinated disclosure.

Once a vulnerability has been addressed, the maintainer may publish a security advisory describing the issue, its impact, and the relevant fixes.

Thank you for helping keep Neyva and its users safe.
