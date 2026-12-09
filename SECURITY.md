# Security

Please report a security problem privately, with the **Report a vulnerability** button on this
repository's **Security** tab, rather than in a public issue.

The launcher downloads and runs software, so its trust chain matters most: the signed feed
(minisign), the SHA-256 of every download, archive extraction, and its own self-update. It also
reads files it cannot trust: zip, tar.gz and disc images it probes (`.iso`, `.cue`, `.chd`,
`.gdi`, `.ciso`, ...), covers and save pictures. A way to make it run or install something the
feed did not sign, or a crash, hang or memory error that a crafted file or feed can cause, is
worth reporting.
