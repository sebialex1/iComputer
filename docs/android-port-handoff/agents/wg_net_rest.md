# wg_net_rest — remaining host net + host modules wired or rejected

## Scope

The unwired modules named in the task, under `crates/wineglass-host/src/`:

`net/sockopt.rs`, `net/urlsession_task.rs`, `net/header_case.rs`, `net/cert_errors.rs`,
`net/req_log.rs`, `net/net_diag_ui.rs`, `net/poll_ready.rs`, `net/epipe.rs`,
`net/nserror_codes.rs`, `net/request_timeout.rs`, `net/urlsession_delegate.rs`,
`net/nb_connect.rs`, `net/curl_cainfo.rs`, `net/ca_bundle_serve.rs`, `net/redirects.rs`,
`net/http_methods.rs`, `host_present_mode_selection.rs`, `host_memory_pressure_handling.rs`.

Earlier stream (`agents/wg_net.md`) had left the first ten of these unreachable because every
call site lived in a file that stream could not edit. This task allowed edits to
`crates/wineglass-host/src/net.rs` and `lib.rs`, so any module whose real call site is in
`net.rs` could be wired directly. `auth_basic` was explicitly out of scope and was not touched.

## Result: 6 WIRED, 12 REJECTED

### WIRED (mod line plus a call at an existing site)

| Module | Call site now |
|---|---|
| `net/redirects.rs` | `execute_http` redirect loop: `is_redirect_status`, `next_request`, `MAX_REDIRECT_HOPS` replace the hand-rolled 6-hop loop and its ad-hoc relative-`Location` formatting. Method rules (303/301/302/307/308), hop-by-hop and entity header dropping, and RFC 3986 resolution now come from the module. |
| `net/http_methods.rs` | `execute_plain_http`: `plan()` + `MethodPlan::request_line()` build the request line (a method with CR/LF/space can no longer inject a header or a second request), and `wants_content_length_zero()` adds `Content-Length: 0` for a body-less POST/PUT/PATCH. |
| `net/header_case.rs` | `parse_http_response`: `parse_head()` + `to_lowercase_map()` replace the inline status-line and header splitting; a malformed head is refused instead of half-read. |
| `net/req_log.rs` | `execute_http`: one `RequestStart` per call, consumed by `finish_ok(status, body.len())` or `finish_error(&NetworkError)`. The guest route is `net::session::execute` -> `execute_http`, so every guest HTTP request produces one record. |
| `net/request_timeout.rs` | `execute_http` resolves `HttpRequest::timeout_secs` once into a `TimeoutBudget` shared across redirect hops; `execute_plain_http` arms the host socket with `TimeoutBudget::arm`. |
| `net/epipe.rs` | `SocketTable::send`, the guest `write`/`send` path (`wineglass-runtime/src/stubs.rs:1578`), writes through `epipe::write_nosigpipe`, so a closed peer returns `EPIPE` and never raises `SIGPIPE`. |

`lib.rs` needed no change: the six wired modules are private to `net` and are reached only
through `net::execute_http` / `net::SocketTable`, both already re-exported.

### REJECTED, with the concrete blocker

| Module | Why no real caller exists |
|---|---|
| `net/sockopt.rs` | `SocketTable` exposes no `setsockopt`/`getsockopt`; the guest calls are answered directly in `wineglass-runtime/src/stubs.rs` (off-limits). Adding a `SocketTable` method would be an API with no call path, i.e. invented state. |
| `net/urlsession_task.rs` | No NSURLSession data-task object exists in `wineglass-host`; the transport closure needs a task owner that no host type has. |
| `net/cert_errors.rs` | `NetworkError` has no NSURLError code channel (`TlsUnavailable` carries text only); the consumer of a code is `wineglass-frameworks/src/foundation_http.rs`. Wiring needs a new error variant. |
| `net/net_diag_ui.rs` | No diagnostics screen consumer in the host crate; the row model has no renderer. |
| `net/poll_ready.rs` | No caller holds several streams for one wait: host readiness is per-socket (`net::readiness`), and guest `select`/`poll` lives in the runtime stubs. |
| `net/nserror_codes.rs` | Same as `cert_errors`: the code mapping has no consumer in this crate and `NetworkError` carries no code. |
| `net/urlsession_delegate.rs` | No NSURLSession delegate surface in `wineglass-host`. |
| `net/nb_connect.rs` | The blocking transport already dials with `TcpStream::connect_timeout`, and `NbConnect` offers no ownership handoff (`stream()` only), so a poll-driven dial has no real site here; the poll schedule is a guest-side concern in the runtime. |
| `net/curl_cainfo.rs` | Its consumer is the guest libcurl `CURLOPT_CAINFO` file shim in `wineglass-runtime`; `wineglass-host` has no guest file-open path. |
| `net/ca_bundle_serve.rs` | No host bring-up or virtual-file entry point in `wineglass-host`; `install`/`serve` is consumed by the runtime guest stub shim. |
| `host_present_mode_selection.rs` | No swapchain or renderer in `wineglass-host` (no present-mode / Vulkan references anywhere in the crate), so `select()` has no call site. |
| `host_memory_pressure_handling.rs` | No low-memory signal delivery in `wineglass-host` (no `OnTrimMemory`/`LowMemory` path); the pure state machine has no observer here. |

## Behaviour changes introduced at the wired sites

All are the module's documented policy replacing looser inline code; none weakens a test.

- Redirects: 6 hops -> `MAX_REDIRECT_HOPS` (16, the URL loading system threshold); 301/302 on
  POST now become GET (was 303 only); relative `Location` is resolved per RFC 3986 rather than
  string-formatted onto `http://host:port`; a blank `Location` is refused as a bad URL instead
  of looping. The `https` short-circuit that returns `https::execute` on the first HTTPS hop is
  preserved exactly, so HTTPS redirects are still not followed by the plain path.
- Method policy: request line is built from a validated token, and body-less POST/PUT/PATCH now
  send `Content-Length: 0`.
- Timeouts: `timeout_secs == 0` now means the documented 60 s default instead of a 1 s floor;
  `arm()` errors are reported instead of ignored.
- Response head: parsed by `header_case`, so a malformed or obs-folded head is an error rather
  than a silently dropped line.
- Socket writes: `SocketTable::send` suppresses `SIGPIPE` per call.

## Tests

New test in `net.rs`: `relative_redirect_is_followed_through_the_redirect_policy` — a real
loopback server answers `/start` with `302 Location: /final` and `/final` with `200`, and the
guest entry `execute_http` returns the final body. This exercises `redirects::is_redirect_status`
and `redirects::next_request` on the real call path.

Module test counts in the gate run: redirects 16, header_case 15, http_methods 10,
request_timeout 7, epipe 5, req_log 5 = 58, all passing.

Command used for every run:

```
cd /home/mxxme/iComputer && TMPDIR=/home/mxxme/.wg-scratch/wg_net_rest /tmp/wg-build.sh test -p wineglass-host --offline --locked
```

Final gate line:

```
test result: ok. 276 passed; 0 failed; 5 ignored; 0 measured; 0 filtered out; finished in 6.14s
```
