# Startup query cache (approved feature)

Owner approved configurable startup preexecution on 2026-12-11. Projects remain live executor mounts; there is no project copy.

## Contract

An opt-in actor environment configuration declares exact read-only argv vectors, a short TTL, and bounded output. After a fresh routing decision, noninteractive EOF-only matching queries may reuse stdout, stderr and the original exit code in the same launch namespace. TTY, stdin data, denied/faulted/local decisions, oversized output and signal exits bypass storage. Nonmatching routed execution invalidates that actor's query generation. Cache failures fall back to normal execution. TTL deliberately permits bounded staleness for unobserved executor edits; it is not filesystem coherence. No implicit command classification.

The launcher exposes independent metadata prewarming and query-cache/preexecute settings, disabled by default. A guest startup worker reads bounded configured metadata and executes configured queries concurrently with the entry program. The worker has a deadline and never extends the TTL by replaying a cache hit. Workers cannot alter the main program's output, signals or status. Each independent launch has a private namespace. Diagnostics contain outcome and timing, never argv/env/output.

No Protobuf or runner API changes. No restart of existing actors or daemons. Existing FUSE caches and watch invalidation remain owned by boxide-fs; this slice prewarms through their public filesystem surface instead of forking the dependency.

## Validation

Behavior tests cover exact key boundaries, nonzero exit/stderr replay, TTL expiry, invalidation, output bounds, simultaneous misses, stdin/TTY bypass and default-off startup behavior. Verify native workspace checks and guest compilation; separately report live measurements, with all warmup cost included, or explicitly mark deployment pending.

## Configuration and behavior

For independent actor programs (`run exec --actor`, with or without a terminal), set `NEEDY_STARTUP_WARMUP` in the program's environment to a JSON object:

```json
{"metadata_paths":[".git/HEAD"],"max_entries":32,"query_cache":{"ttl_ms":1500,"max_output_bytes":65536,"queries":[["tool","--read-config"]]},"preexecute":true,"budget_ms":1500,"window_ms":10000,"diagnostics":false}
```

Directory names and commands have no special meaning to Needy. The owner declares exact read-only argv; the proxy does not infer safety. Omit `query_cache` to warm metadata alone. Defaults do no work. Startup work uses at most four concurrent child process groups, with a separate group from the entry program, and a 5-second maximum budget. Metadata visits at most 256 entries, one level below explicitly named directories, without following symlinks. Regular files up to 32 KiB are read into existing FUSE caches. The main program starts concurrently.

The wrapper creates a private `/run/needy/tmp/query-cache-*` namespace, inherited by that launch's captured children. A worker deletes it after at most 60 seconds. `NEEDY_QUERY_CACHE` and `NEEDY_QUERY_CACHE_DIR` are internal handoffs. The proxy runs policy on every call before consulting results, hashes the effective request and sorted environment, coalesces concurrent misses for up to 500 ms, preserves separate output streams and exit codes, and invalidates before/after uncacheable external routed executions. TTY and input that is not proven EOF bypass result reuse. Output is limited to 64 KiB and 1024 chunks. Partial, oversized, signaled or control-interactive streams are not stored.

`diagnostics:true` writes outcome/timing-only JSONL to `/run/needy/tmp/needy-startup-query-cache-*.jsonl`; logs contain no argv, environment values or process output. The hidden local command `needy config startup-cache` reports implementation version 1. Launchers should probe the actual guest once before enabling work; old guests must not silently appear to support it.

NOTICE: unobserved executor edits and actor-local mutations may remain stale until the configured result TTL expires (maximum 5 seconds). FUSE invalidation does not currently invalidate these separate query results. A future watch-generation API could remove this bounded staleness, but requires a separately approved boxide-fs integration. Disable result caching for freshness-sensitive queries. Metadata warming alone retains existing filesystem invalidation semantics.

## Evidence level

Behavior tests and compiler checks are supporting evidence; live guest measurements and deployment status are recorded separately. No speedup is claimed from compilation or warm-only measurements.

Initial nonterminal profile entries do not yet use this wrapper. NOTICE: extending their separate user/environment boundary is deferred until requested; a profile-wide environment variable must not be read as support for every entry path.

Cancellation uses the executor stream's canonical `SIGKILL` name and waits briefly for its exit. A disconnected transport can leave the remote outcome unknown; diagnostics report that condition, and there is no automatic retry. The namespace has an absolute expiry checked on every acquisition, independent of worker cleanup.

## Verification record

The final implementation passed macOS `make check` and `make test` with the file limit raised to 4096. The Linux ARM64 musl guest built with the available Rust 1.100.1 Docker toolchain; the pinned toolchain download stalled, so it is not reported as a successful pinned-toolchain guest build. Linux cache/startup/proxy regression tests also passed on a compatible backport of these modules.

A live macOS-vz actor with a macOS executor confirmed preexecution followed by a cache hit, concurrent-miss sharing, exit-code-1/stderr replay, write invalidation, TTL refresh and stdin bypass. One Git-version query sample took roughly 140 ms without a warm result and 40 ms on a hit; this is a single-query observation, not an overall startup speed claim. Whole interactive-program startup remained variable, so defaults stay disabled. The timeout probe observed the routed test process disappear and the entry program exit normally; exit acknowledgement timed out in that sample and was correctly reported as unknown rather than cached or retried.

A fresh read-only review found operational setup failure, recursive-capture bypass, and remote cancellation defects. Regression probes reproduced the failures before the fixes. The final worker explicitly enters the existing proxy; temporary setup failures allow entry; cancellation uses the executor stream's canonical signal name. Absolute namespace expiry also prevents a dead cleanup worker from extending result reuse. A read-only `/tmp` fixture verified that diagnostics still work on actor-private tmpfs.

These are compilation, automated-test and isolated live-probe evidence levels. The feature has not replaced guests in existing daily VMs, and no broad cross-platform support or overall startup improvement is claimed.
