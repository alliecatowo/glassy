# Security Policy

## Reporting a vulnerability

Please report security problems privately using GitHub's **private vulnerability reporting**: open this repository's **Security** tab and choose **Report a vulnerability**.

Please do not open a public issue for a vulnerability, and do not include secrets or exploit details in public places.

Include what you found, how to reproduce it, and which glassy version (`glassy --version`) or commit, OS and install method (Homebrew, `.dmg`, `install.sh`, `.deb`/`.rpm`, AUR, source) you tested. I will acknowledge your report as soon as I can and keep you updated on the fix.

Areas that are especially in scope for a terminal emulator: escape-sequence handling that can write files, run commands or leak data (OSC 52 clipboard, OSC 8 links, title and query reports), the IPC control socket, clipboard image paste temp files, and the release and install pipeline (`install.sh`, checksums, package repositories).

## Supported versions

Fixes go to the latest release and the `main` branch. Older versions are not patched.
