# ADR-0021: Straum lives inside 1024 open files

Status: Accepted 2026-11-28; revised 2026-12-19

## Context

Each connection that Straum serves holds a file descriptor. So does
each PostgreSQL connection, each listener and each open file. A process
gets no more file descriptors than its soft limit of open files,
`RLIMIT_NOFILE`. A container gets a soft limit of 1024 by default:
Kubernetes on containerd 2.0 and later, and Docker Engine 29 and later
(https://github.com/containerd/containerd/blob/v2.0.0/docs/containerd-2.0.md,
https://github.com/moby/moby/issues/51485). Kubernetes has no field of
a pod for the limit (https://github.com/kubernetes/kubernetes/issues/3595).
`std` has no call that sets it. Until 2026-11-28 Straum served 1024
connections at once. At a limit of 1024 they took every file
descriptor. Then each accept failed and Straum tried again 10 times a
second without a log line, the health listener answered no probe, and
the next PostgreSQL connection failed, which ended Straum.

## Decision

Straum lives inside 1024 open files. It does not read the limit, and it
does not raise it. A raise needs `setrlimit`, which `std` does not
have, and the owner wants no dependency and no `unsafe` code for it.

`MAX_CONNECTIONS` in `straum-http` follows from three named constants:
`OPEN_FILES` (1024), `MAX_HEALTH_CONNECTIONS` (16) and `OWN_FILES`
(27). `OWN_FILES` counts the files that Straum holds for itself. On
2026-11-28 Straum ran with PostgreSQL 18, a limit of 1024 soft and
hard, `--health-listen` and `--max-memory`. A thread counted
`/proc/1/fd` from the start of the process on. With no client, the
peak came at the end of the load: 22 files with `--wal physical`, and
19 with `--wal logical`. The 22 are stdin, stdout and stderr, the two
listeners, the status file of the memory watch, three files of the
runtime, three Unix sockets for its signals and ten PostgreSQL
connections. A spec of three tables held the same 22.

Two more files cover a file that libpq reads while a connection
starts: the root certificates, the password file or the service file.
libpq opens one at a time and closes it before the connection is open.
The writer and the watchdog can connect at the same time. So
`OWN_FILES` was 24, and `MAX_CONNECTIONS` was 1024 - 16 - 24 = 984.
Then 1,100 clients on the main port and 15 on the health port were
held for 40 s. The runs used
no TLS, and gave a peak of 1021 files with `--wal physical` and 1018
with `--wal logical`. `/livez` on the health port answered 200 to each
probe, and Straum ran on.

On 2026-12-01 the same runs went again with libpq and TLS on, and the
DSN named a root file. The thread read `/proc/self/fd` each
millisecond. With no client the peaks were 22 and 19 again. With the
clients they were 1020 and 1017, and `/livez` answered 200 to each
probe. The thread caught no file of libpq's open at a peak.

With `--save-dir` Straum holds more files. The lock file stays open
for the life of Straum: one file. A save opens the temp file. It
reads `/dev/urandom` for the file id, and closes it again. Then it
opens the directory to sync it, while the temp file is still open.
A start that serves the save holds the save file, and opens the
directory to delete the file. So the peak is the lock file and two
more: 22 + 3 = 25. The two files for libpq stay. So `OWN_FILES` is
25 + 2 = 27, and
`MAX_CONNECTIONS` is 1024 - 16 - 27 = 981.

On 2026-12-18 Straum did not run on Linux for this. The 3 files come
from the code of `straum-disk` and of `saved.rs`. A run with
`--save-dir` that counts `/proc/self/fd` during a save and a serve
can confirm the 25.

libpq waits for its socket with `PQsocketPoll`, and so does
`straum-libpq`. `pq-src` builds libpq without `HAVE_POLL`, so
`PQsocketPoll` calls select(), not poll() (`fe-misc.c`). select() takes
no file descriptor of 1024 or more (`FD_SETSIZE`). Straum holds at most
1024 files, and the kernel gives a new file the lowest free number. So
each file descriptor of libpq's stays below 1024.

An accept error ends Straum, unless it is one client's. `serve`
returns the error, and `straum run` logs it and exits with 1
(ADR-0009). EMFILE, no free file descriptor, is one such error, and
a wrong `OWN_FILES` would cause it. ENFILE, ENOMEM and ENOBUFS end
Straum too. So does a broken listener, such as EBADF or EINVAL. If it
did not, the accept loop would spin and use all of a CPU.

An error of one client's connection is passed by. Else a client could
end Straum when it closes its own connection at the wrong moment.
These are ECONNABORTED, a client that gave up before the accept, and
the network errors that Linux hands over from the new connection
(accept(2), "Error handling"). `std` gives EPROTO, ENOPROTOOPT,
EHOSTDOWN and ENONET of them no name, so the test names their
numbers. These four errors now pass as one client's. Every other
error ends Straum. On 2026-11-28 a client that reset its connection
in the listen backlog made no accept fail at all, on Linux 6 and on
macOS.

More connections come back only with a higher limit that Straum can
count on: a field of the pod for the limit in Kubernetes (KEP-5758, at
alpha on 2026-11-28), or a call in `std` that sets it. Then
`OPEN_FILES` follows that limit, and `OWN_FILES` is measured again.
A higher limit first needs a libpq that waits with poll().

Straum does not take these alternatives:

- Raise the soft limit to the hard limit at the start, as Go does: it
  needs `nix` or `libc`, and so a dependency or `unsafe` code.
- Read the limit from `/proc/self/limits` and fit the connections to
  it: that file is only on Linux, and the count of connections then
  changes from host to host.

## Consequences

- A change that holds one more file or PostgreSQL connection for the
  life of Straum measures `OWN_FILES` again.
- Straum serves 981 connections, not 1024. More clients need another
  Straum.
- A subscription holds its connection until its deadline or a stop,
  so each open subscription takes one of the 981 (ADR-0022).
- On a host with a higher limit, Straum still uses at most 1024 files.
- A failed accept that is no client's stops Straum, and the supervisor's
  restart count shows it.
