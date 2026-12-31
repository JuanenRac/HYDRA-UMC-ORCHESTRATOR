# tiny_http 0.12.0, with limits on what a client can make the server do

The published 0.12.0 sources, unchanged except for:

1. A request that announces a body over 1 MiB is answered `413` and its connection closed before the request is handed
   to the program.
2. The unread rest of a body is thrown away through a fixed 8 KiB buffer (before, one allocation of the announced size).
3. An accepted connection has a read and a write time limit of 30 seconds.

No TLS: the `ssl` features are not usable in this copy.
