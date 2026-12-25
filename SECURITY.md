# Security policy

## Report a vulnerability

Do not open a public issue. Use
[private vulnerability reporting](https://github.com/janbjorge/straum/security/advisories/new).

Give the version that `straum version` prints, the steps to repeat the
problem, and its effect.

## Supported versions

Only the newest release gets fixes. Upgrade to it before you report.

## Who Straum trusts

Straum trusts the operator, the PostgreSQL server that the DSN names, and
the save directory. It does not trust HTTP clients, the network, or the
text in table rows.

## What is in scope

Straum has no authentication and no TLS on its HTTP port. A client that
reaches the port can ask and read every row of every view. This is not a
vulnerability. Put a proxy or a network policy in front
([Who can ask](https://janbjorge.github.io/straum/deploy.html#who-can-ask)).

The role of Straum has the `REPLICATION` attribute. A holder
of the DSN can read every change in the database, past each grant and
each row-level security policy. Protect the DSN as you protect a
superuser secret. This is not a vulnerability.

These are in scope:

- A way to read data that no spec declares.
- A request that makes Straum run SQL that its role and spec do not
  allow.
- A request that makes Straum crash or use memory without a limit that
  [the limits](https://janbjorge.github.io/straum/deploy.html#connections)
  should apply.
- A fault in the image, the chart, or the attestations of a release.

Straum builds libpq and OpenSSL from source. Report a fault in one of
them to its own project. Tell us if Straum needs a new build to fix it.
