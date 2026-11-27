# Security

Report a vulnerability privately, through GitHub's private vulnerability
reporting on this repository ("Report a vulnerability" under the Security
tab), not in a public issue. If that option is missing, open an issue asking
for a private contact, without details. An index is trusted input: a damaged
index can make a search miscount or panic, but never read out of bounds, so
a report that it does is in scope. `fmgrep serve` has no authentication and
listens on 127.0.0.1 by default; do not expose it to other hosts. fmgrep
reads the indexed tree with the permissions of the user running it.

A `.fmgrep` file checked into a repository chooses the server for the
searches below it. That server receives the patterns and the paths of the
locally changed files, and what it answers is printed. fmgrep contacts it
only when its host is loopback or is in the user's trusted-hosts file
(`fmgrep trust`), which is never read from the repository. A witness
cannot run code or change the user's settings.
