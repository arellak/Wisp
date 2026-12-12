# Security policy

Wisp is in development. There is no supported stable release or security
backport schedule yet. The [release review](docs/security.md) tracks work in
progress. Treat development builds as experimental.

## Report a vulnerability

Use [GitHub's private vulnerability report form](https://github.com/arellak/Wisp/security/advisories/new)
for suspected security problems. Keep the details out of public issues, pull
requests and discussions. If the form is unavailable, open an issue asking
for a private contact method without describing the vulnerability.

Please include what you can safely share.

- The Wisp version or commit, Windows build, WSL version and affected component.
- The prerequisites and steps to reproduce in a disposable environment.
- What happened, what you expected and who or what could be affected.
- A minimal example using invented names and dummy credentials.

Remove passwords, tokens, private keys, registry credentials, personal paths
and private hostnames. Avoid attaching complete diagnostics archives, Docker
configuration files, disk images or real container data. If a credential was
exposed, revoke or rotate it promptly.

For ordinary bugs, use the [public issue tracker](https://github.com/arellak/Wisp/issues).
Review logs and screenshots before sharing them.
