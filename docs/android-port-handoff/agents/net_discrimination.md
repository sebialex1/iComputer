# net_discrimination (read-only analysis)

## Scope
Decide whether GD online requests use Foundation (foundation_http.rs) or in-guest libcurl+OpenSSL (CCHttpClient).

## Decision table (log signature -> conclusion)
| Signature | Conclusion |
|---|---|
| `[wineglass:guest-https] transport=foundation host=.. status=N` | Foundation/NSURLConnection path, host rustls transport completed. N is the real server answer. |
| `guest-https transport=foundation ... error=Offline/Scheme/BlockedByPolicy/InvalidUrl/TlsUnavailable` | Foundation path; failed before/inside host transport (policy/scheme/TLS), not server. |
| `guest-https transport=tls ... handshake=ok status=N` / `handshake=.. error=` | host https_tls.rs reached (Foundation uses it). TLS ok + status N = reached edge. |
| `[wineglass:guest-net] dns/connect/select/poll thread=worker ...` (any) | In-guest libcurl: guest called getaddrinfo/socket itself. CCHttpClient path. |
| `workercall` lines with `_sscanf`, `_inet_pton`, `_getenv` on a non-main thread, and no guest-net/guest-https | CCHttpClient worker thread running libcurl URL parsing (Curl_parse_url); request dies before DNS. In-guest path. |
| `firstcall ... NO-HANDLER` / `workercall ... NO-HANDLER` | Unimplemented import on that thread; request stops there. |
| Only Reachability GetFlags, none of the above | Request never started (or dies in guest before any net call). |

## Device evidence (installed old APK, logcat now)
Worker thread (tid 1255) calls `_sscanf` x3 (site 0x10055d160/d228/dde0), `_getenv`, then
`_inet_pton a0=0x1e ... NO-HANDLER`. Zero guest-net, zero guest-https. So the request is on the
in-guest libcurl (CCHttpClient) path, stalled in Curl_parse_url, not Foundation.
`inet_pton` handler exists in source (stubs/inet.rs) but not in the installed APK. The sscanf scanset
fix (4f7d50f) and inet_pton are both absent from the installed build.

## Grep set
adb logcat -d -s RustStdoutStderr | grep -E "guest-https|guest-net" | tail -40
adb logcat -d -s RustStdoutStderr | grep -E "workercall.*(sscanf|inet_pton|getaddrinfo|socket|connect|curl|SSL)|NO-HANDLER|unresolved" | tail -40
adb logcat -d -s RustStdoutStderr | grep -c "transport=foundation"   # >0 => Foundation path

## Outcome meaning
- status=403 with handshake=ok (or in-guest: guest-net connect+return, TLS done): transport worked; Cloudflare/edge refused the request (UA/headers/JA3/missing GD params). Fix = request shape, not transport.
- No status, error=Tls*/handshake error, connect errno, or stops after dns: transport failure.
- Nothing after workercall sscanf/inet_pton: guest-side parser/stub failure, not network at all.

## Blockers / next
Need CI APK containing 4f7d50f + inet.rs; reinstall, retry Featured, rerun grep set.
