# Changelog

## [Unreleased]

### Changed

- README: the second testnet snapshot signer's address is published before its first use (planned key replacement at the 2026-12 rebuild). No change to the image.

## [0.0.18] - 2026-12-25

### Added

- `content-hub seed --path <file> --plan [--format text|json]`: what an import would change, computed in a `READ ONLY` transaction and printed public part first (people, then bots), then every row with each field before and after, each change's class (C0 internal, C1 public progress, C2 public wording, C3 exposure), the console edits the import would replace (conflicts), the rows only the hub holds, and a digest whose first eight characters are the plan's code (workspace ADR-0019, D214).
- `--expect <digest>` and `--accept-conflicts <n>` (or `SEED_EXPECT`, `SEED_ACCEPT_CONFLICTS`): the import locks the roadmap, plans again and writes nothing unless the digest is the reviewed one and any conflicts are accepted by their number. An import into a hub that already holds a roadmap needs `--expect`; the first import into an empty hub does not.
- Every import records one audit entry per row it writes (`seed.phase`, `seed.item`, `seed.task`, before and after); the summary entry carries the seed's hash, the plan's digest and its class.

### Changed

- `ADMIN_AUTH` defaults to `oidc`, and production accepts only `oidc`: `access` and `both` now stop the admin process at startup unless
  `CONTENT_HUB_ENVIRONMENT=development`, where the Access path keeps working with its fixed admin list (`CONTENT_HUB_DEV_ADMINS`, now required for it)
  until stage 10 of the identity migration removes it. Tested in the CLI (`production_signs_in_only_through_openid_connect`).
- The smoke test and the client contract start the admin process with OpenID Connect settings (example values; nothing is fetched).
- An import writes only the rows that change. Before, every row was rewritten, so a re-import that changed nothing still moved every `updated_at`, and with it the public roadmap's `updated_at` and the next signed snapshot (a new paid Walrus store the next morning).
- A re-import keeps a recurring task's `next_review_at` unless its interval changes (before, every import postponed every review), and a task whose only change is a dependency or a platform keeps its row.

### Removed

- The Keto role source of the Cloudflare Access sign-in path (`KETO_READ_URL`): the platform's Ory stack, and the role tuples it held, were deleted
  (workspace D216, FU-0381). The live console has signed in through OpenID Connect and the policy decision point since 2026-12-24.

## [0.0.17] - 2026-12-24

### Changed

- Roadmap items keep a chosen order on the public roadmap: migration 3 adds `sort_order` to items (and, for ordering only, to `public_v1_items`); the seed import numbers each phase's items in the order of the file, the admin API accepts `sort_order` on create and patch, and the public lists order by it, then `updated_at`, then `public_id`. Before, a seed import showed a phase's items in random order (workspace FU-0366).
- CI: the green-CI read is pinned to the web-foundation commit that refuses a tag on a commit that is not on main, even when the CI fallback would pass (workspace FU-0361).
- CI: a release reads the green CI result instead of running CI again; the private-registry mirror job is removed (the private registry is filled on the node).

## [0.0.16] - 2026-12-19

### Changed

- Published from the GitHub organisation `meddleware-hq`: the repository moved, so the release signature, provenance and registry namespace follow. No code change.

## [0.0.12] - 2026-12-10

- The runtime base is the distroless `cc-debian13:nonroot` rebuild `sha256:14722696…` (glibc 2.41-12+deb13u6): it fixes CVE-2026-136270 in `libc6`, which the image scan refused in the previous base.
- `Cargo.lock`: `serde_json` 1.0.157 (RUSTSEC-2026-0649, 0650 and 0659: untrusted JSON could overflow the stack, and a `RawValue` skipped validation) and `serde` 1.0.230 (1.0.229 was yanked).
- A `{target_base}` with a user name or password in it is refused when a manual-assist link is built (`IntentError::BaseHasCredentials`); the message does not repeat the value. The client library does the same.

- `GET /public/v1/feed.atom`: the owned feed as Atom 1.0 (RFC 4287): the feed's own address as its id, `updated` from the newest entry (the epoch for an empty feed), one author, RFC 3339 times, the same `urn:uuid` ids as the other feeds; escaping and forbidden-character tests. A feed validator in CI and WebSub are still open (FU-0188).

- `content-hub export [--out <file>]`: the hub's content as JSON Lines (one document per row, 17 tables, parents first; sign-in state and the staff list are not included), read-only; documented in `docs/PERSONAL_DATA.md` (FU-0205, audit F22). An import is not built.

- README: the roadmap snapshot signer's public address (testnet), and `docs/SNAPSHOT.md` step 5 names the places to compare it with (FU-0074).

## [0.0.11] - 2026-12-06

- The runtime base is the distroless `cc-debian13:nonroot` rebuild `sha256:46bae195…` (Debian 13.8, OpenSSL 3.5.10): it fixes CVE-2026-107494 and CVE-2026-124709 in `libssl3t64`, which the image scan refused in the old base (workspace FU-0227).
- Dependency updates (Rust crates, the Rust build image, the contract tests' npm packages). No behaviour change.

## [0.0.10] - 2026-12-03

- `Cargo.lock`: `pin-project-lite` 0.2.17 was yanked and failed the cargo-deny gate; updated to 0.2.19. (`v0.0.9` was tagged first and stopped at that gate; nothing was published under it: its changes are released here.)

## [0.0.9] - 2026-12-03 (not published)

- `OIDC_POST_LOGOUT_PATH` (a same-site path, `/` by default) says where the provider sends the browser after sign-out. While Cloudflare Access is still in front of the console it is set to Access's own logout address, so signing out of the console ends the Access session too; before, Access signed the person straight back in as the email identity and the console looked as if sign-out had done nothing.

## [0.0.8] - 2026-11-27

- A 401 from a process that accepts OpenID Connect sessions (`ADMIN_AUTH` `both` or `oidc`) names where a sign-in starts (`"signIn": "/auth/login"`), so the console can send the person there; an Access-only process answers as before. Used by content-hub-ui 0.0.14.

## [0.0.7] - 2026-11-27

- **Sign-in through the platform's OpenID Connect provider (ADR-0016 stage 6).** New `ADMIN_AUTH` setting (`access` default, `both`, `oidc`). The admin process is a confidential
  client: `/auth/login`, `/auth/callback`, `/auth/logout` and a cluster-internal `/auth/backchannel-logout`; authorization code with PKCE `S256`, the issuer check of RFC 9207,
  an ID token verified by the shared `meddleware-identity` crate (the `phr` class required), membership decided by the policy decision point (AuthZEN to OpenFGA, allow cached 30 s,
  deny 5 s, fail closed), a server-side session (`__Host-hub-admin`, 12 hours absolute, 1 hour idle, new identifier at every sign-in). `GET /api/v1/me` gains `via` (`access` or
  `oidc`). Migration 0002 adds `hub.login_attempts` and `hub.admin_sessions` (hashes only). `ADMIN_AUTH=access` behaves exactly as 0.0.6.
- `deny.toml` allows one git source: the identity contract repository (`meddleware-identity`, pinned by tag and `Cargo.lock`).

## [0.0.6] - 2026-11-27


- Docs: one runbook per publishing platform (`docs/platforms/`), with the limits checked against each platform's current documentation on 2026-11-27.
- Documentation pass: every file now has a header, every declaration (private items, fields and variants included) a doc comment, and the code,
  manifests, workflows and scripts carry line-level comments that say why. `missing_docs` and `clippy::missing_docs_in_private_items` are
  denied in the workspace lints, so a missing doc comment fails the build. No behaviour changed; the Rust diff is comment-only (compared with
  comment lines stripped) apart from documentation-driven shape changes that keep the same behaviour (struct-variant fields written out one
  per line so each can be documented).
- `CONTRIBUTING.md` added.

## 0.0.5 — 2026-11-19

- **Security:** runtime base `distroless/cc-debian13` moved to the digest that carries `zlib1g 1:1.3.dfsg+really1.3.1-1+b1+deb13u1`, the
  fix for CVE-2026-85091 (heap buffer overflow in `gz_vacate()`, HIGH); the previous base shipped the vulnerable build. No code change.
- `deny.toml`: RUSTSEC-2026-0543 (chrono unmaintained, informational) is accepted with its reason until the move to jiff or time
  (workspace FU-0161).

## 0.0.4 — 2026-11-06

- Runtime base `distroless/cc-debian13` refreshed to the newest digest and the dev tools of the Dependabot groups merged (the contract tests' `vitest`, `taiki-e/install-action`); no code change.

## 0.0.3 — 2026-11-05

- **Fixed (security):** the wallet watch identified coins by the last segment of their type, so a coin of anyone's own type named
  `…::sui::SUI` or `…::wal::WAL` sent to the watched public address was counted as the real balance and could keep the balance alerts
  silent while the float ran out. Coins are now matched by full type: SUI by its canonical type, WAL by the new required `WATCH_WAL_TYPE`
  (the worker refuses to start without a valid one when `WATCH_WALLETS` is set). Balance sums use checked arithmetic: a reply whose sum
  does not fit in 128 bits is a failed check.

## 0.0.2 — 2026-10-30

- Worker metrics: the latest snapshot's generation time and estimated Walrus storage end per network, so a failing export or
  a spent float shows days before the record expires.
- The wallet watch: `WATCH_WALLETS`, `SUI_GRAPHQL_URL`, `WATCH_INTERVAL_SECONDS` expose the SUI and WAL balances of public
  addresses (one polling task, last good reading kept, time of the last success and a failure counter alongside).
- docs/MONITORING.md lists every metric and the alerts worth making.

## 0.0.1 — released 2026-10-30

- Schema version 1 (`crates/store/migrations/0001_init.sql`): 18 tables in schema `hub`, four public views in
  `public`, append-only audit log and spend ledger.
- `content-hub migrate`: embedded, checksummed, forward-only migrations under an advisory lock; a newer schema is
  refused.
- `content-hub admin`: the admin API — phases, items, tasks (state machine, dependencies, platforms, links), posts and
  revisions, enqueue (rendered and counted per platform; a platform with a non-zero cost is refused until the worker reserves
  spend), instances (mark posted,
  cancel, resolve unknown, retry), platform definitions and targets, budgets, the schedule, stats, the audit log;
  Cloudflare Access JWT verification (ring RS256, cached JWKS), Keto roles (fail closed), CSRF; keyset pagination;
  1 MiB / 30 s limits; URLs must be `https` to a public host (private, loopback, link-local and internal names
  refused).
- `content-hub public`: `/public/v1/roadmap`, `/public/v1/roadmap-bot`, `/public/v1/feed.json` (JSON Feed 1.1),
  `/public/v1/feed.xml` (RSS 2.0), `/public/v1/openapi.json`, `/llms.txt`, `/robots.txt`; ETag and Cache-Control;
  16 KiB / 10 s limits.
- `content-hub seed [--path] [--check]`: the generic definitions and an instance seed (YAML or JSON) upserted in one
  transaction, idempotent; an operator's edits to a definition's limits and enabled flag survive a re-seed.
- Core: the text engine — a CommonMark subset, five renderers with offset maps, six counters (including X's weighted
  count and Mastodon's URL and mention rules), segmentation for the composer and per-platform limit checks, intent
  links with RFC 3986 encoding — and the counting, rendering and segmentation vectors (`examples/gen-vectors.rs`).
- `content-hub worker`: claims due instances (`SKIP LOCKED`), commits `sending` before every call, sends the stored
  payload once, records every attempt, retries only what provably did not go out (bounded, backoff with jitter), never
  retries `unknown`; janitor; dry runs unless `PUBLISHING_LIVE=1` and the target is live (outside production only
  sandbox targets); the `publishing.paused` stop switch; posts per target per day; `/metrics`; an optional alert
  summary; daily Mastodon instance limits. Publishers: Discord webhooks (mentions never parsed; optional crosspost),
  Telegram, Bluesky (link facets, fixed record keys), Mastodon (Idempotency-Key), the owned feed; X (OAuth 1.0a)
  built but disabled.
- Enqueue stores the validated payload (title, body, SHA-256, post revision) on each instance, reserves paid sends'
  cost under the caps (over a cap: `manual_required`), and every operator re-queue re-validates and re-reserves;
  cancelling releases, confirming an `unknown` as posted settles.
- `GET /api/v1/preview/roadmap?audience=human|bot` (the public document itself, for the console's preview); stats gain
  `posts_by_phase`; `GET`/`PUT /api/v1/publishing` (the stop switch); targets gain `live`; credential names must start with `PLATFORM_`;
  Mastodon instance URLs and Bluesky `pds` must be https on a public host.
- `content-hub export-snapshot`, `snapshot-key`, `snapshot-address` and `GET /public/v1/snapshot`: the canonical JSON
  snapshot of both public roadmaps, signed as a Sui personal message (verified against `@mysten/sui` in CI), stored on
  Walrus through the internal publisher (HS256 tokens bound to the exact epochs and size), recorded with its hash,
  signature, signer, blob and estimated expiry; at most one new snapshot a day, renewed before storage ends, mainnet off
  unless allowed. The Walrus client for the publisher may call only its configured host.
- docs/PERSONAL_DATA.md and scripts/erase-person.sql: what is stored about signed-in people, and a tested erasure path (smoke step 9).
- docs/SNAPSHOT.md: the format, the signature, verification and operation.
- docs/PUBLISHING.md: platforms, credentials, least-privilege accounts, egress, going live.
- Roadmap items have an optional public due date (`public_due_at`, exposed as `due_at` in the public views).
- Core: enumerations, task and platform-instance state machines, identifier shapes, the 38 generic platform
  definitions (checked against each platform's documentation on 2026-10-25).
- The public JSON Schema of an instance roadmap seed (`schema/roadmap-seed.schema.json`).
