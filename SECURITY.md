# Security policy

## Supported versions

Only the newest release gets security fixes. A fix goes into the next release. Older versions get no fixes.

## Report a vulnerability

Do not open a public issue for a security problem.

Report it privately through GitHub:

1. Go to the [Security tab](https://github.com/wireless-cable/sjurygg-cast/security) of the repository.
2. Select **Report a vulnerability**.
3. Write the report.

Only the maintainers can see the report. Put this information in it:

- The version of sjurygg, and the operating system and its version.
- The `ffmpeg` version, when the problem is in the media processing.
- The steps that cause the problem, and a test file or a proof of concept, if you have one.
- What an attacker can do with the problem, and from where: the same user session, the local network, or a media file.

## What happens next

1. The maintainers tell you that they received the report.
2. They examine the problem. They can ask you for more data in the advisory.
3. When the problem is real, they make a fix and a release. Then they publish the advisory and, if you agree, give you credit in it.

Do not disclose the problem until the maintainers publish the advisory.

## Scope

The trust boundaries are in [ARCHITECTURE.md](ARCHITECTURE.md#7-trust-boundaries). These are in scope:

- D-Bus calls to the daemon from the user session (B1), and the named pipe on Windows (B6).
- HTTP requests from other hosts on the local network to the media server of the daemon (B2).
- mDNS discovery data (B3) and protocol replies from receivers (B4).
- Media files that `ffprobe` and `ffmpeg` read, and the sandbox around them (B5).

These are not in scope:

- A fake Cast device on the local network. sjurygg does no Cast device authentication: a fake device receives the URLs that sjurygg sends to it (B4).
- Vulnerabilities in `ffmpeg`, `bubblewrap`, GTK, Qt or other system packages. Report them to their projects. Report to us when sjurygg uses them in an unsafe way.
- Attacks that need control of the user account.
