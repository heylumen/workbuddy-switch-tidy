# Security Policy

## Supported versions

Only the latest published release and the current `main` branch receive security fixes.
Older releases may be incompatible with newer WorkBuddy clients and are not supported.

## Reporting a vulnerability

Please use GitHub's private vulnerability reporting flow:

<https://github.com/heylumen/workbuddy-switch-tidy/security/advisories/new>

Do not open a public issue for anything involving credentials, tokens, account data,
local authentication files, or a way to bypass the switch/snapshot protections.

Please include:

- affected version (the version shown in the app footer)
- WorkBuddy client version and operating system
- steps to reproduce, with tokens and account identifiers removed
- whether the issue requires a local attacker or only a crafted file/input

## Scope notes

This tool reads and writes local client authentication state. It does not upload tokens
to a project server. Encrypted `$wbEncrypted` envelopes are copied as opaque data and are
not decrypted by this project.

Reports about upstream WorkBuddy/CodeBuddy services, account bans, or server-side token
policy should go to the upstream vendor instead.
