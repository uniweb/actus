# Changelog

All notable changes to Actus are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
follows [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Versions before `1.0` may make breaking changes in a minor release; every such
change is called out explicitly so a `cargo update` is never a silent surprise.
See [Stability](README.md#stability) for what the `1.x` series commits to.

## [Unreleased]

## [1.12.0]

### Added

- **A streamed body is compressed as it is sent.** With
  `Server::with_compression`, a `reply::stream` whose reply names a
  compressible `Content-Type` is now gzip- or brotli-encoded, as a buffered
  body is, so a handler can send a long JSON body without holding it whole
  and without giving up compression. Whenever the stream pauses, and every
  64 KiB of it, all it gave is sent, so a client never waits for what the
  compressor holds back. A stream that fails is cut without the encoding's
  end, so a client can tell it from one that finished. A `Content-Length` the
  handler gave is dropped. At the default quality, brotli holds under 4 MB for
  each stream being sent, whatever its chunks, and gzip under 0.5 MB.
  **Behavior change:**
  such a stream used to go out as it was. One with no `Content-Type`, and
  every Server-Sent Events stream, still does; `Cache-Control: no-transform`
  keeps any other as it is.

### Fixed

- **A part of a body is never compressed.** A reply with a `Content-Range`
  was encoded like any other, and its bytes were then not the ones the range
  named (RFC 9110 §14.4).

## [1.11.1]

### Fixed

- **A `HEAD` follows declaration order, as other verbs do.** In 1.11.0 a
  route that declared `HEAD` took every `HEAD` its pattern matched, ahead of
  an earlier, more specific `GET` route: with `GET "export"` and then
  `HEAD "{id}"`, `HEAD /export` reached the `{id}` route and got a `400`
  where `GET /export` got a `200`. Now a route that accepts `GET` answers a
  `HEAD` in declaration order, unless a route declares `HEAD` for the same
  pattern, which then takes it wherever it is declared.
- **Actus requires hyper 1.6 and hyper-util 0.1.2**, where 1.11.0's
  header-read timeout works. It allowed hyper 1.3 and hyper-util 0.1.0:
  hyper-util before 0.1.2 has no `rt::TokioTimer`, so actus-server failed to
  compile against it, and before hyper 1.6 the timeout neither closes an
  idle keep-alive connection nor counts as a timeout, so it was logged as an
  error.
- **`Server::with_header_read_timeout` takes any duration.** hyper adds it
  to the clock unchecked, so a very long one (`Duration::MAX`, for "never")
  panicked every connection, and every client got a reset. A duration over
  a year is now taken as a year.
- **A header-read timeout during graceful shutdown is logged at `DEBUG`**,
  as it is otherwise, not as an error.
- **A method no route can declare is answered `501 Not Implemented`.** A
  request whose method is none of the seven a route can declare (`TRACE`,
  `CONNECT`, an extension method like `PURGE` or `PROPFIND`) was dispatched
  as a `GET`: a cache sending `PURGE` got the page and a `200`, as though it
  had purged something. RFC 9110 §9.1 asks for `501`, whatever the path
  under a mounted controller; a path no controller is mounted at is still a
  `404`. The `before` chain still runs first, so a middleware can answer
  such a method itself, and the `501` goes through the `after` chain like
  any other error. `Request::to_params` returns it as `WebError::Problem`,
  so a middleware answering such a method reads the request directly.
  **Behavior change:** such a request used to reach the `GET` handler.

### Changed

- **actus-controller requires the exact actus-controller-macros version it
  ships with.** The macros emit code that calls actus-controller, since 1.11
  `Params::set_verb`, which older versions lack. With a caret requirement,
  Cargo could pair the 1.11 macros with actus-controller 1.10, and then every
  `#[controller]` failed to compile. An exact requirement prevents it from
  here on; a lockfile still holding actus-controller 1.10 should update the
  two together.

### Documentation

- `Server::with_header_read_timeout` says to set it longer than the idle
  timeout of a proxy or load balancer in front of the server. It also closes
  idle keep-alive connections, and a server that closes them before the
  proxy does turns into intermittent `502`s at the proxy.
- The README says that a `HEAD` runs its `GET`'s handler, side effects
  included, and how to keep a `GET` that spends a one-time token or counts a
  download from running on one: declare a `HEAD` route for its pattern, with
  the `GET`'s parameters. `RouteDef::verb` is documented as the verbs a
  route declares, which leave out the `HEAD` a `GET` brings, and
  `Params::set_verb` as what any dispatcher calls after `routing::resolve`,
  a hand-written one included.

## [1.11.0]

### Changed

- **`HEAD` is answered wherever `GET` is.** A `HEAD` to a route that
  accepts `GET` got `405 Method Not Allowed`, with an `Allow` that did not
  name `HEAD`, so uptime monitors and link checkers that send `HEAD` saw a
  running service as down. RFC 9110 §9.1 requires every general-purpose
  server to support it. Such a request is now handled as that `GET` (the
  same route, `prepare` hook, middleware and handler) and answered with the
  `GET`'s status and headers, without the body. A reply with a body keeps
  the `Content-Length` the `GET` states (an empty reply's implicit `0` is
  left off); a streamed one, an SSE stream included, is dropped unread.
  `params.verb()` reports `GET` for it, so a
  hook or a handler only ever sees a verb its route declares, while
  `Request::method`, which middleware and the access log read, still says
  `HEAD`. A route that declares `HEAD` takes it, ahead of a `GET` route for
  the same path. A `405`'s `Allow` names `HEAD` wherever it names `GET`. The
  OpenAPI document is unchanged: it lists declared operations.
  **Behavior change:** such a request used to get a `405`, and now reaches
  the `GET` handler. **Upgrading:** a `before` middleware that gates on
  `request.method == Method::GET` now lets the `HEAD` of a gated `GET` reach
  its handler. Gate both, or key the gate on the matched controller's
  declaration.
- **Actus no longer builds hyper's client or HTTP/2 into your application.**
  The workspace declared `hyper` and `hyper-util` with `features = ["full"]`,
  so every application on Actus compiled hyper's client, its HTTP/2 support
  and the `h2` crate, none of which Actus uses: it serves HTTP/1.1. It now
  asks for hyper's `server` and `http1` and for hyper-util's `tokio`, and 19
  crates leave its dependency tree, `h2` among them. An application that
  uses hyper or hyper-util itself, but relied on Actus to turn on the
  features it needs, must now name them in its own `Cargo.toml`.

### Added

- **`Params::set_verb`** sets the verb a request is dispatched with, which
  `Params::verb` then reports. The `#[controller]` dispatch calls it for a
  `HEAD` it routes as a `GET`.

### Fixed

- **`Server::with_header_read_timeout` works.** It set hyper's header-read
  timeout without the timer hyper enforces it with, and hyper panics on
  that: every connection's task panicked before reading its request, so a
  server with the setting answered nothing and every client got a reset.
  The server now gives hyper a tokio timer when the timeout is set. A
  client that has not sent its request's headers in time is disconnected
  without a reply, and so is a keep-alive connection left idle that long,
  since hyper starts the clock whenever it waits for a request. The server
  logs such a close at `DEBUG`, not as an error. Without the setting,
  nothing changes: there is still no header-read timeout by default.

## [1.10.1]

### Documentation

- One tagline everywhere: the banner's **"Explicit architecture for Rust web
  apps."**, with one sentence of what it means. Every endpoint, the services
  it uses and who can call it are declared in two macros the compiler checks.
  The crate description said "ergonomic" and the crate docs and the README
  said "pragmatic"; all now say this.
- `assets/actus-social-preview.jpg` (1280×640), the repository's social
  preview.

## [1.10.0]

### Added

- **`Server::with_access_log()`** writes an access log: one `tracing` event
  for every response the server sends, when the response ends, at `INFO`
  under the target `actus::access`, inside the request's span:
  `method=GET path=/users/7 status=200 elapsed_ms=1.284`. Every response
  means a `404` from the router, a refused body, a CORS preflight, a WebSocket
  handshake's `101`, a request timeout's `504`, and the `500` an `after`
  hook's error becomes, each with the status actually sent. A streamed
  response is logged when its stream ends, its whole life as its time. The
  server writes it after everything that can change a reply, so there is no
  middleware to register in the right place.
- **`Server::with_request_span(make)`** names the `tracing` span each request
  runs in. `make` gets the `Request` as it arrived (method, path, query and
  headers) before routing. A field set there from the request, such as a
  correlation id, is on every line the request emits, a router `404`'s
  included. A field declared `Empty` and recorded where the request learns
  it, such as the caller a `prepare` hook resolved, rides on every line after
  that. The default is still `span!(Level::INFO, "request")`.
- **`ReplyData::status()`** — the status a reply stands to be sent with: the
  reader to `set_status`, for an `after` hook that decides from it.

### Changed

- A request timeout's `504` is answered inside the request's span, so the
  server's `request exceeded configured timeout` warning carries the span's
  fields.

### Fixed

- **A request timeout's `504` carries the CORS headers.** It was built
  one-shot and sent without them, so a cross-origin page met a CORS failure
  where every other error gave it a status it could read. The after chain
  still does not run on it.

### Documentation

- Actus has a logo and a mascot. The README opens with the banner, every
  crate's docs.rs pages carry the icon, and the images live in `assets/`.

## [1.9.0]

### Added

- **`Server::with_gzip_request_bodies()`** decodes gzip request bodies
  instead of refusing them with `415`: a request sent with
  `Content-Encoding: gzip` (or `x-gzip`, its alias) reaches middleware and
  the handler as the content it encodes, with `Content-Encoding` and
  `Content-Length` removed. **The body cap applies to the decoded size**, as
  well as to the coded bytes read, so a few KB of gzip that would decode to
  gigabytes is a `413` as soon as its output passes the cap; decoding is
  streamed, so memory stays at the cap; a corrupt or truncated stream is a
  `400`. Only a single gzip is decoded: any other coding, or codings stacked,
  is still a `415`, whose `Accept-Encoding` now reads `gzip, identity`.
  Requires the `compression` feature, whose `flate2` already carries the
  decoder.

## [1.8.0]

### Changed

- **A request body that would reach its handler still encoded is refused.**
  Actus decodes no request coding, yet it handed such a body over as though
  it were the content: a JSON route failed with a misleading `400` ("body is
  not valid JSON"), and a route storing bytes stored the encoded ones — a
  gzip-compressed upload was saved, and served back, as gzip. Now, after
  routing (an unknown path is still a `404`) and before the body is read:

  - a `Content-Encoding` other than `identity` gets `415 Unsupported Media
    Type` with `Accept-Encoding: identity` (RFC 9110 §12.5.3), which tells a
    client to resend the body unencoded; a request with no body is not
    refused over the header alone;
  - a `Transfer-Encoding` other than a lone `chunked` gets `501 Not
    Implemented` (RFC 9112 §6.1). hyper refuses a request whose last coding
    is not `chunked`, but passed `gzip, chunked` on with only the chunked
    framing removed.

  Both flow through the after-chain and CORS like any other error.
  **Behavior change:** such a request used to reach its handler.

### Added

- **`Server::with_sent_bytes(counter)`** counts every byte the server writes to
  its connections into an `Arc<AtomicU64>` the caller owns — what actually
  went out: status lines and headers, bodies after compression, chunked
  framing, and an upgraded connection's WebSocket frames. Each write is
  counted as the operating system accepts it, so the count is live, and a
  response cut short by a disconnect counts only what was written. Request
  bytes are not counted. Typical use is metering a deployment's egress.

### Documentation

- README § "Parameter extraction": to carry a request's query onto a redirect,
  rebuild it from `params.query()` — a form-style query's names and values
  all survive, each name's values in request order — and sort by name when
  re-encoding, since the map's iteration order varies between requests.

## [1.7.0]

### Added

- **Host aliases** — a `hosts { … }` block in `app_routes!`, with
  `RouterBuilder::host_alias` underneath it, makes a host a name for a
  mounted controller. `"{tenant}.example.com" => "tenants/{tenant}" shares
  ["assets"]` routes `GET /orders/7` on `acme.example.com` exactly as
  `GET /tenants/acme/orders/7`: the host's label becomes the first segment of
  the controller's action, and the controller's own routes, typed parameters,
  verb rules, body cap and floor apply. On an aliased host only the aliased
  mount and the shared mounts — at their own paths — are reachable; a host no
  alias names is routed exactly as before. Matching ignores the port, ASCII
  case and a trailing dot, and uses an absolute-form request's authority over
  `Host`. The host side may be an `Option`, and `None` means the alias does
  not exist in that deployment. `init()` fails, naming the entry, on a
  malformed pattern or when a target or shared mount is not exactly a mounted
  controller.

  The alias is applied before anything else sees the request, so
  `Request::path_parts` holds the aliased path for the router, every
  middleware and the handler: `router.match_controller(&request.path_parts)`
  in a middleware keeps returning the controller the server dispatched to. An
  aliased request is identical, apart from `Host`, to one any client could
  send to the aliased path directly — an alias adds addresses, never
  capabilities. Without a `hosts` block the server does no host work at all;
  it does not read `Host`.

- `Params::alias_prefix()` — `Some("tenants/acme")` when a host alias routed
  the request, `None` otherwise: the router's answer to "did this arrive on an
  aliased host?", so a handler never has to match `Host` a second time.
  `Params::set_alias_prefix` records it; the server calls it, and it is public
  so a test can build the `Params` an aliased request carries.

- `HostAliasError`, returned by `RouterBuilder::host_alias` (and re-exported
  as `actus::HostAliasError`).

### Documentation

- README § "Host aliases".

## [1.6.0]

### Fixed

- **A header set under two spellings reached the wire as a coin flip.**
  `ReplyData::add_header` and `ReplySpec::header` stored names exactly as
  given, so `"Cache-Control"` and `"cache-control"` were two keys in the
  reply's header map. The finalizer sent only one of them — whichever it
  iterated last, which varied from one reply to the next: an `after`
  middleware adding `cache-control` over a handler's `Cache-Control` won 106
  of 200 identical requests in one run and 129 in the next. Field names are
  case-insensitive (RFC 9110 §5.1), so both methods now replace any header of
  the same name in any letter case. The framework's own lowercase keys
  collided too: `reply::sse` sets `cache-control` and `content-type`.

  Only an outcome that was already random changes; writing the same spelling
  twice replaced before and still does. Writing to `ReplySpec::headers`
  directly still bypasses the rule (its doc says so).

### Added

- `ReplyData::header(name)` — the value a reply will send for a header, with
  the name matched case-insensitively: a header set on the reply, otherwise
  the `Content-Type` a `Json` / `Bytes` payload implies. It is the check an
  `after` middleware needs to fill in a default without overwriting a
  handler's choice: `if response.header("cache-control").is_none() { … }`.

### Documentation

- New guide, [`docs/guides/cache-control.md`](docs/guides/cache-control.md):
  what a missing `Cache-Control` lets caches do, and the Actus pattern for a
  per-controller default with per-route exceptions.

- The README's `bool` example now shows `verbose: bool = false` as code, not
  only in prose. The block previously demonstrated `= true` and the bare
  (required) form, leaving the shape a reader actually needs — "optional,
  `false` when omitted" — inferable but never shown. That is the line someone
  copies after a bare `verbose: bool` 400s on them.

- That example is now pinned by a test. README code blocks are not doctested
  (no crate does `include_str!` of it), so nothing checked that the parameter
  section's routes behaved as described — including its central claim that a
  bare `bool` is a `400`.

## [1.5.0]

### Fixed

- **A declared `bool` route-parameter default was unreachable.** Every typed
  parameter reaches its default through the generated
  `get_x(name).unwrap_or(default)`, which works because `get_x` returns `Err`
  on a missing parameter. `bool` is the one type whose *absence* is itself a
  usable value, so `get_bool` answered `Ok(false)` rather than erroring —
  `unwrap_or` unwrapped that `false` and **the default was dead code**. Every
  `param: bool = true` silently behaved as `false`. Found in a consumer: a
  cancellation route declaring `at_period_end: bool = true` cancelled
  *immediately* when the client omitted the parameter — the destructive
  direction, and the opposite of what the route documented. It stayed invisible
  because the route behaved correctly whenever the parameter *was* supplied.

  A **bare** `param: bool` is unchanged — it is **required**, and a request
  omitting it gets a `400`, exactly as a bare `String` or `u64` does. (An
  earlier draft of this entry said a bare `bool` reads `false` when absent.
  That was wrong and unverified: `routing::resolve` rejects it before
  extraction. An optional flag is spelled `confirm: bool = false`.)

- **`ExtractedParams::get_bool` now returns `400` when the parameter is absent**,
  as `get_string`, `get_i64` and every other scalar getter already did. It was
  the one getter that invented a value — `Ok(false)` — instead of erroring, and
  that invented value is what made a declared `bool` default unreachable.

  **Not a breaking change**, despite being a behaviour change to a public
  method: `ExtractedParams` has private fields and no public constructor, so
  `routing::resolve` is the only way to obtain one, and it rejects an absent
  bare `bool` before this method can be reached. The branch was unreachable from
  outside the crate. Use `get_bool_optional` to tell absence from an explicit
  `false`.

### Added

- `ExtractedParams::get_bool_optional` — distinguishes an **absent** bool
  parameter (`None`) from one supplied as `false`, which is the reader a
  declared default needs. Mirrors `Params::get_bool_optional` on the
  pre-resolution type.

- `routing::param_is_required(&ParamDef)`, re-exported at
  `actus::routing`: whether an absent value for a parameter makes the request a
  `400` — **the rule `routing::resolve` enforces**, exported so a tool reporting
  requiredness cannot disagree with the router. The OpenAPI generator's
  `required` flag now calls it instead of re-deriving the same expression in a
  second crate, where the two agreed only by diligence and would have diverged
  the first time a new inherently-optional type was added.

  The rule it fixes in one place: a query parameter is **required unless it
  declared a default**, uniformly across every scalar type, so requiredness is
  readable off a `routes!` block without knowing the type. `ParamType::StringArray`
  is the sole exemption, and a forced one — urlencoding cannot express "present
  but empty", so no distinction is available to lose. `bool` is deliberately not
  exempt: exempting it would leave no way to declare a required bool, and would
  discard a distinction the wire does carry.

## [1.4.0]

### Added

- `routing::covering_family(mount, prefixes)` (and `routing::family_segments`),
  re-exported at `actus::routing`: which family covers a mount, by the exact
  rule the `families` block of `app_routes!` applies at compile time —
  segment-aligned, longest prefix wins, `*` sugar, root covers all. A boot-time
  coverage check written against it cannot disagree with the compile-time one.
  Consumers had been re-deriving the rule as `mount.split('/').next()`, which
  agrees only while every family is a single segment and diverges silently the
  moment one nests — found in production the first time a family was nested.
  The README snippet and `examples/advanced` now use it.

## [1.3.0]

### Added

- **Route families, Phase 2 — the compile-time half.** `app_routes!` accepts a
  `families { "api" => ["credential", "anonymous"], "hooks" => ["signature"],
  "admin" }` block: every controller mounted under a listed prefix must carry
  `#[controller(expects = "…")]` or the crate does not compile (an `E0277`
  whose message names the controller and says what to add), and an entry with
  an accepted list also checks the declared floor in a `const` evaluated when
  `init` is compiled (`E0080`). Prefix matching is segment-wise and treats
  `"api/*"` as `"api"`; a family covering no mount is a compile error at its
  literal. New public items in `actus-controller`: the `DeclaresExpectation`
  marker trait (emitted by `#[controller(expects = …)]`, with the
  `on_unimplemented` diagnostic), the `Family` trait, the `const fn`s
  `str_eq` / `floor_accepted`, and the pass-throughs `declares_expectation` /
  `declares_expectation_in`. `expects` must now be a `const` expression (a
  string literal or a `const` path). Doctests on the `actus` crate root pin
  all three failure modes as `compile_fail`.

## [1.2.0]

### Added

- **Route families, Phase 1** — a coverage mechanism for client-segregated
  route surfaces; coverage, not authorization (README § "Route families";
  design record `docs/proposals/route-family-contracts.md`):
  - `#[controller(expects = "…")]` declares the controller's caller **floor**
    — the least-privileged caller it is written to accept. An opaque
    `&'static str` the framework never interprets; surfaced as
    `Controller::actus_expects()` (defaulted, so every existing controller
    keeps compiling).
  - `Controller::actus_prepare()` — the `prepare` hook's presence (and its
    written path, e.g. `"Self::auth"`), so a coverage rule can require *"a
    `"credential"` floor has a hook to resolve one"*.
  - `Router::mounts()` — the per-mount inventory: one `Mount` row (mount
    path, controller name, `expects`, `prepare`, rate-limit class, body cap)
    for **every** mounted controller, absences included — the omission is a
    row, not a skip, which is what makes a coverage check able to catch it.
    `Mount` is `#[non_exhaustive]` and can grow fields in minor releases.
    (`Router::rate_limit_classes()` keeps its declaring-only shape; its
    rustdoc now documents the asymmetry and points at `mounts()`.)
  - `Server::router()` — shares the served route tree (`Arc<Router>`), so
    application middleware can use the framework's own longest-prefix
    matcher — e.g. a declaration-keyed gate reading
    `match_controller(...).controller.actus_expects()` — instead of
    re-deriving the routing.
  - `examples/advanced` grows the worked example: `family_coverage` (boot
    check, wired into `--check`), a `FloorGate` middleware, and unit +
    integration tests for both.

## [1.1.0]

### Added

- `Server::run_listener` / `Server::run_with_shutdown_listener` — serve on a
  listener the caller already bound or inherited. This is the **socket
  activation** entry point (systemd `LISTEN_FDS`, launchd): the supervisor
  owns the socket, so connections arriving during a process restart queue in
  the kernel's accept backlog instead of being refused, and the next process
  serves them. Also the race-free shape for tests and embedding (bind
  `127.0.0.1:0`, keep the listener, pass it in). `run_with_shutdown_on` is
  now a thin bind-then-delegate over the listener form; behavior of every
  existing `run*` method is unchanged.

## [1.0.1]

Documentation-only release; the public API is identical to 1.0.0.

- Enriched the crate-level rustdoc landing page that docs.rs renders — added
  Philosophy, Design principles, and a feature overview so it mirrors the
  README, plus a repository link. The README's badge row also dropped the
  flaky crates.io license badge.

## [1.0.0]

First stable release. `1.0` is an API-stability commitment: from here, breaking
changes go through a `2.0`. The public surface was validated by a substantial
production backend, every public item is documented, and the
late-0.4 surface was reviewed (see `docs/1.0-freeze-audit.md`) before the freeze.

### Added

- `KIB` / `MIB` / `GIB` byte-unit consts (prelude-exported) so a body cap reads
  the same in an attribute, a builder call, or any expression: `4 * KIB`,
  `2 * MIB`.

### Changed (breaking)

The final pre-1.0 polish — renames for consistency and explicitness:

- `#[controller(max_body = N)]` → `#[controller(max_body_bytes = N)]`, and the
  `Controller::actus_max_body` trait method → `actus_max_body_bytes`, matching
  `Server::with_max_body_bytes` / `DEFAULT_MAX_BODY_BYTES`.
- `Router::rate_limit_classes()` now returns `Vec<RateLimitClass>` (fields
  `mount: String`, `class: &'static str`) instead of `Vec<(String, &'static str)>`.
- `CompressionLayer::quality(u32)` → `CompressionLayer::brotli_quality(u32)`
  (it only ever set brotli quality; gzip is unaffected).
- Lowered the default `DEFAULT_MAX_BODY_BYTES` from **16 MiB → 2 MiB** (matches
  axum; a default should lean safe). Endpoints that accept larger bodies opt in
  via `Server::with_max_body_bytes` or `#[controller(max_body_bytes = …)]`.

## [0.4.0]

### Added

- DoS-mitigation knobs: `Server::with_max_connections`,
  `Server::with_max_inflight_body_bytes`, `Server::with_header_read_timeout`.
- `WebError::Timeout`, `WebError::Busy`, and `WebError::TooManyRequests`
  (the last emits `429` plus `Retry-After` when given a hint).
- `Server::with_drain_deadline` for bounded graceful shutdown.
- Per-controller rate-limit scoping: `#[controller(rate_limit = "class")]`
  stamps `request.rate_limit_class` before the middleware chain runs.
- `Router::rate_limit_classes()` for a startup coverage check that turns a
  typo'd rate-limit class into a boot failure instead of a silently-unlimited
  controller.
- `CompressionLayer::quality(u32)` to tune brotli quality.
- OpenAPI 3.x document generation behind the `openapi` feature
  (`actus::openapi::generate`).

### Changed

- Request lifecycle reordered so route matching happens before body buffering;
  nonexistent paths now `404` without buffering the request body.
- Compression honors `Cache-Control: no-transform`.
- The after-chain now runs on every reply that has a body.

[Unreleased]: https://github.com/uniweb/actus/compare/v1.12.0...HEAD
[1.12.0]: https://github.com/uniweb/actus/compare/v1.11.1...v1.12.0
[1.11.1]: https://github.com/uniweb/actus/compare/v1.11.0...v1.11.1
[1.11.0]: https://github.com/uniweb/actus/compare/v1.10.1...v1.11.0
[1.10.1]: https://github.com/uniweb/actus/compare/v1.10.0...v1.10.1
[1.10.0]: https://github.com/uniweb/actus/compare/v1.9.0...v1.10.0
[1.9.0]: https://github.com/uniweb/actus/compare/v1.8.0...v1.9.0
[1.8.0]: https://github.com/uniweb/actus/compare/v1.7.0...v1.8.0
[1.7.0]: https://github.com/uniweb/actus/compare/v1.6.0...v1.7.0
[1.6.0]: https://github.com/uniweb/actus/compare/v1.5.0...v1.6.0
[1.5.0]: https://github.com/uniweb/actus/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/uniweb/actus/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/uniweb/actus/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/uniweb/actus/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/uniweb/actus/compare/v1.0.1...v1.1.0
[1.0.1]: https://github.com/uniweb/actus/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/uniweb/actus/releases/tag/v1.0.0
[0.4.0]: https://github.com/uniweb/actus/releases/tag/v0.4.0
