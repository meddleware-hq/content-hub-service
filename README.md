# content-hub-service

The backend of the content hub: canonical posts, a public roadmap, and a publishing queue that renders each post per
platform and tracks every publication, automated or manual. One Rust binary with six subcommands, PostgreSQL for
state. Design: [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

**Status:** the admin API (OpenID Connect sign-in + the policy decision point, CSRF, cursor pagination, audit log, spend ceilings),
the public API (roadmap for people and for agents, JSON Feed, RSS and Atom, OpenAPI, `llms.txt`/`robots.txt`, ETag
caching), migrations, the seed import, and the text engine (rendering, counting, segmentation, intent links) that
validates every payload before it is queued, and the publishing worker (Discord, Telegram, Bluesky, Mastodon, the
owned feed; X built but disabled) with at-most-once sends, dry runs by default and spend caps, and the signed roadmap
snapshot (canonical JSON, a Sui personal-message signature, stored on Walrus). Operators:
[docs/PUBLISHING.md](docs/PUBLISHING.md), [docs/SNAPSHOT.md](docs/SNAPSHOT.md), [docs/PERSONAL_DATA.md](docs/PERSONAL_DATA.md).

## The roadmap snapshot signer

The signed roadmap snapshot (`docs/SNAPSHOT.md`) is checked against the signer's **public** address. A visitor should compare the address shown on the roadmap
page with this one and with the one in the Meddleware guides (docs site, "Status and roadmap"); an address shown only on the page cannot vouch for itself.

| Network | Signer (`content-hub-snapshot`) | Since |
| --- | --- | --- |
| Sui testnet | `0xbc02c5722a12687bee72c284f4683ff50c063a29e1b44884316a02cc2fd6ecbb` | 2026-10-30, until the second key's first snapshot |
| Sui testnet | `0x29591c44d019b0fe390fef700af3145f4dcdda9f9e7cc00448ee14de7af837b7` | published 2026-12-26; signs once the platform's server has been rebuilt |

A replacement is published here, in the guides and in the operator's rotation record before the first snapshot signed with it.

## Subcommands

| Subcommand | Runs as | Database role | Status |
| --- | --- | --- | --- |
| `content-hub admin` | Deployment | writer | implemented |
| `content-hub public` | Deployment | read-only | implemented (the feeds list owned-feed posts once the worker exists) |
| `content-hub worker` | Deployment | writer | implemented: dry runs unless `PUBLISHING_LIVE=1` and the target is live |
| `content-hub migrate` | Job before each rollout | owner | implemented |
| `content-hub seed [--path <file>] [--check \| --plan [--format text\|json] \| --expect <digest> [--accept-conflicts <n>]]` | Job (the plan: any writer process) | writer | the generic definitions, plus the instance seed (YAML, or JSON for `.json`) when given; `--check` validates without a database; `--plan` prints what an import would change, in a read-only transaction; an import into a hub that holds a roadmap needs the reviewed plan's `--expect` digest and writes only what changes (ARCHITECTURE.md §7) |
| `content-hub export [--out <file>]` | Job, on request | writer (reads only) | implemented: the hub's content as JSON Lines, one document per row, parent tables first ([docs/PERSONAL_DATA.md](docs/PERSONAL_DATA.md) "Taking the content out") |
| `content-hub export-snapshot` | CronJob | writer | implemented: signs and stores a snapshot ([docs/SNAPSHOT.md](docs/SNAPSHOT.md)) |
| `content-hub snapshot-key --out <path>` / `snapshot-address` | on the node, once | — | generates the signer's seed privately and prints only the address / prints the address of `SNAPSHOT_SIGNER_SEED` |

## Configuration (environment only)

| Variable | Default | Meaning |
| --- | --- | --- |
| `DATABASE_URL` | — (required) | `postgres://user:password@host:5432/content_hub?sslmode=verify-full&sslrootcert=/etc/postgres-ca/ca.crt`. Any other `sslmode` is refused |
| `ALLOW_INSECURE_DATABASE` | unset | `1` accepts a plaintext server (local tests only) |
| `LISTEN_ADDR` | `0.0.0.0:8080` | `admin` and `public` |
| `DB_POOL_SIZE` | `8` | 1 to 64 |
| `RUST_LOG` | `info` | log filter; logs are JSON on stdout |

`admin` also needs:

| Variable | Default | Meaning |
| --- | --- | --- |
| `ADMIN_AUTH` | `oidc` | which sign-in paths are accepted (see docs/ARCHITECTURE.md §4). Production accepts only `oidc`; `access` and `both` (the Cloudflare Access path) are development settings until stage 10 of the identity migration removes them. `oidc` reads no `ACCESS_*` setting |
| `ACCESS_TEAM_DOMAIN` | — (development, `ADMIN_AUTH=access` or `both`) | `https://<team>.cloudflareaccess.com`: the JWT issuer; the JWKS is `{team}/cdn-cgi/access/certs` |
| `ACCESS_AUD` | — (same) | the Access application's AUD tag |
| `ADMIN_ORIGIN` | — (required) | `https://` origin of the admin UI; state-changing requests must carry it as `Origin` |
| `OIDC_ISSUER` | — (required unless `ADMIN_AUTH=access`) | the provider's issuer URL, exactly as its discovery document names it (`https://`) |
| `OIDC_CLIENT_ID` | — (same) | this console's client id at the provider |
| `OIDC_CLIENT_SECRET_FILE` | — (same) | path of the file the client secret is mounted as (never an environment variable) |
| `OIDC_INTERNAL_BASE` | unset | in-cluster base URL that replaces the issuer's public origin for the console's own calls (token exchange, keys), e.g. `http://keycloak.auth.svc.cluster.local:8080` |
| `AUTHZ_URL` | — (same) | the policy decision point's store URL, e.g. `http://openfga.auth.svc.cluster.local:8080/stores/<id>`; membership is `console:<OIDC_RESOURCE>` `member` |
| `AUTHZ_KEY_FILE` | unset | path of the file holding the decision point's pre-shared key (sent as a Bearer token) |
| `OIDC_POST_LOGOUT_PATH` | `/` | a path on the console's own origin where the provider sends the browser after sign-out; behind Cloudflare Access, Access's logout address (`/cdn-cgi/access/logout?returnTo=…`) so the Access session ends too |
| `OIDC_RESOURCE` | `content-hub` | the console resource id in the policy model |
| `SESSION_IDLE_SECS`, `SESSION_ABSOLUTE_SECS` | `3600`, `43200` | session limits (60 to 604800) |
| `SPEND_CEILING_TOTAL_USD_MICROS` | `0` | the instance ceiling for all external spend per month; runtime caps cannot exceed it |
| `SPEND_CEILING_PER_PLATFORM_USD_MICROS` | `0` | the instance ceiling per platform per month |
| `CONTENT_HUB_ENVIRONMENT` | `production` | `development` enables the Access path (`ADMIN_AUTH=access` or `both`) with `ACCESS_JWKS_FILE` (a static JWKS) and `CONTENT_HUB_DEV_ADMINS` (comma-separated subjects, the path's only role source, required for it); production refuses the path |

`worker` reads:

| Variable | Default | Meaning |
| --- | --- | --- |
| `PUBLISHING_LIVE` | `0` | `1` allows real sends, to targets marked `live` only (outside production: sandbox targets only) |
| `CONTENT_HUB_ENVIRONMENT` | `production` | `development`: only sandbox targets can be sent to |
| `PLATFORM_*` | — | the credentials the targets name (`secret_ref`); see docs/PUBLISHING.md |
| `POLL_INTERVAL_MS` | `5000` | pause when nothing is due (500 to 60000) |
| `CLAIM_LEASE_SECONDS` | `600` | a `sending` row older than this becomes `unknown` (120 to 86400) |
| `MAX_ATTEMPTS` | `5` | sends per instance when each was provably not delivered (1 to 10) |
| `DAILY_POST_LIMIT` | `5` | posts per target per day, the ceiling of the runtime caps (1 to 1000) |
| `SPEND_CEILING_TOTAL_USD_MICROS`, `SPEND_CEILING_PER_PLATFORM_USD_MICROS` | `0` | the same ceilings as `admin` (alert levels, metrics) |
| `ALERT_DISCORD_WEBHOOK_URL` | unset | an internal Discord channel for the optional summary of failures and spend levels |
| `ALERT_INTERVAL_SECONDS` | `3600` | at most one summary per interval (300 to 86400) |
| `WATCH_WALLETS` | unset | `label=0xaddress,…` (at most ten public addresses): their SUI and WAL balances are checked and exposed on `/metrics` (docs/MONITORING.md) |
| `SUI_GRAPHQL_URL` | — (required with `WATCH_WALLETS`) | a Sui GraphQL endpoint, https, e.g. `https://graphql.testnet.sui.io/graphql` |
| `WATCH_WAL_TYPE` | — (required with `WATCH_WALLETS`) | the full WAL coin type of the watched network, `0xPACKAGE::wal::WAL`; coins are matched by full type, never by name, so a look-alike coin sent to the address is not counted |
| `WATCH_INTERVAL_SECONDS` | `300` | how often the balances are checked (60 to 3600) |

`export-snapshot` reads `SNAPSHOT_SIGNER_SEED` (required), `SNAPSHOT_NETWORK` (default `testnet`; mainnet needs
`SNAPSHOT_ALLOW_MAINNET=1`), `SNAPSHOT_EPOCHS`, `SNAPSHOT_MIN_INTERVAL_HOURS`, `SNAPSHOT_RENEW_MARGIN_DAYS`,
`WALRUS_PUBLISHER_URL` and `WALRUS_PUBLISHER_JWT_SECRET`; the full table is in [docs/SNAPSHOT.md](docs/SNAPSHOT.md).

`public` also needs:

| Variable | Default | Meaning |
| --- | --- | --- |
| `HOME_PAGE_URL` | — (required) | `https://` URL of the human roadmap site (the feeds link to it) |
| `FEEDS_BASE_URL` | — (required) | `https://` base URL the feeds are served from (their self links) |
| `FEED_TITLE` | `Updates` | title of both feeds |
| `LLMS_TXT_FILE`, `ROBOTS_TXT_FILE` | built-in | files (ConfigMap mounts) served at `/llms.txt` and `/robots.txt` |
| `WALRUS_AGGREGATOR_URL` | unset | a public Walrus aggregator (https), so `/public/v1/snapshot` can link the stored blob |

## Database roles

Three roles, provisioned before the first `migrate` (on the platform's database tier by its `owner`, `writer` and
`readonly` records; ARCHITECTURE.md §6). On another PostgreSQL, as a superuser (names are examples):

```sql
CREATE ROLE content_hub_migrate LOGIN PASSWORD '…';
CREATE ROLE content_hub_app     LOGIN PASSWORD '…';
CREATE ROLE content_hub_public  LOGIN PASSWORD '…';
ALTER ROLE content_hub_public SET default_transaction_read_only = on;
CREATE DATABASE content_hub OWNER content_hub_migrate;
REVOKE ALL ON DATABASE content_hub FROM PUBLIC;
GRANT CONNECT, TEMPORARY, CREATE ON DATABASE content_hub TO content_hub_migrate;
GRANT CONNECT ON DATABASE content_hub TO content_hub_app, content_hub_public;
\c content_hub
REVOKE ALL ON SCHEMA public FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA public TO content_hub_migrate;
GRANT USAGE ON SCHEMA public TO content_hub_app, content_hub_public;
ALTER DEFAULT PRIVILEGES FOR ROLE content_hub_migrate IN SCHEMA public GRANT SELECT ON TABLES TO content_hub_app, content_hub_public;
CREATE SCHEMA hub AUTHORIZATION content_hub_migrate;
GRANT USAGE ON SCHEMA hub TO content_hub_app;
ALTER DEFAULT PRIVILEGES FOR ROLE content_hub_migrate IN SCHEMA hub
  GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO content_hub_app;
```

## Development

```bash
bash scripts/test-postgres.sh start            # PostgreSQL 18 with TLS (DOCKER=podman works)
. "${TMPDIR:-/tmp}/content-hub-test-pg/env.sh"  # TEST_DATABASE_URL, REQUIRE_TEST_DATABASE=1
SQLX_OFFLINE=true cargo test --workspace --locked
SQLX_OFFLINE=true cargo clippy --workspace --all-targets --locked -- -D warnings
cargo deny check
bash scripts/test-postgres.sh stop
```

Queries are checked at compile time against `.sqlx/` (committed). After changing a query or a migration, regenerate
it against a migrated database:

```bash
export DATABASE_URL="$(printf '%s' "$TEST_DATABASE_URL" | sed 's#/postgres?#/content_hub_prepare?#')"
sqlx database create && sqlx migrate run --source crates/store/migrations
cargo sqlx prepare --workspace -- --all-targets
```

Image: `docker build -t content-hub-service:dev .`, then `bash scripts/smoke.sh content-hub-service:dev`.

## Repository layout

```text
crates/core       pure logic: enumerations, state machines, identifiers, platform definitions, seed validation and plans,
                  the text engine (markup, renderers, counters, segmentation, intent links) (no I/O)
crates/store      PostgreSQL: settings, migrations (migrations/), the test harness; all SQL lives here
crates/publish    platform publishers: the checked HTTP client, one sender per platform, the Walrus publisher client (`BlobStore`)
crates/worker     the publishing worker: claim, send, finish, janitor, metrics, alerts
crates/api        the admin and public routers, route tables, OpenAPI, sign-in (OpenID Connect + AuthZEN) and CSRF middleware
crates/cli        the `content-hub` binary
seed/             the generic platform definitions (embedded)
schema/           the public JSON Schema of an instance roadmap seed
vectors.json      copy of @meddleware/content-hub-client's golden vectors (checked against the published file;
                  regenerate with `cargo run -p content-hub-core --example gen-vectors`)
```

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test and propose a change, and [CHANGELOG.md](CHANGELOG.md) for what changed in each release.
Security problems go to the address in [SECURITY.md](SECURITY.md).

## Licence

0BSD — see [LICENSE](LICENSE).
