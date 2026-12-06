# Sutegi documentation

The same pages make up the [documentation site](https://enekos.github.io/sutegi/). Start with the [overview](index.md), follow the [Todo tutorial](TUTORIAL.md), or browse a reference topic below.

[Project README](https://github.com/enekos/sutegi/blob/master/README.md) · [Examples](https://github.com/enekos/sutegi/tree/master/examples) · [Agent contract](https://github.com/enekos/sutegi/blob/master/AGENTS.md)

## Prologue

- [Introduction](reference/introduction.md)
- [Philosophy & the bet](reference/philosophy.md)
- [Is it production-ready?](reference/honesty.md)

## Getting Started

- [Installation](reference/installation.md)
- [Your first app](reference/first-app.md)
- [Configuration](reference/configuration.md)
- [Feature flags](reference/features.md)
- [Directory structure](reference/layout.md)
- [Deployment](reference/deploying.md)

## Architecture Concepts

- [Request lifecycle](reference/internals.md)
- [The workspace map](reference/crates.md)
- [Hexagonal architecture](reference/hexagonal.md) · [deep dive](HEXAGONAL.md)
- [Listeners](reference/listeners.md) · [deep dive](LISTENERS.md)

## The Basics

- [Routing](reference/routing.md)
- [Middleware, CORS & guards](reference/middleware.md)
- [Requests & the Ctx](reference/requests.md)
- [Responses & errors](reference/responses.md)
- [Templates](reference/templates.md)
- [Sessions & CSRF](reference/sessions.md)
- [Validation](reference/validation.md)
- [Static files](reference/static.md)
- [Logging](reference/logging.md) · [deep dive](LOGGING.md)

## Digging Deeper

- [The CLI](reference/cli.md)
- [The REPL](reference/repl.md)
- [Collections](reference/collections.md)
- [Event sourcing](reference/events.md)
- [Mail](reference/mail.md)
- [Queues](reference/queues.md)
- [Actors & supervision](reference/actors.md) · [deep dive](ACTORS.md)
- [File storage](reference/storage.md)

## Security

- [Authentication](reference/auth.md)
- [Crypto primitives](reference/crypto.md)
- [Security posture](reference/security.md)

## Database

- [Backends & capabilities](reference/backend.md)
- [The query builder](reference/queries.md)
- [Migrations](reference/migrations.md) · [deep dive](MIGRATIONS.md)
- [Locks, isolation, bulk](reference/concurrency.md) · [deep dive](CONCURRENCY.md)
- [Advisory locks](reference/advisory.md) · [deep dive](LOCKS.md)
- [JSON path queries](reference/json.md) · [deep dive](JSON.md)
- [Full-text & hybrid search](reference/search.md) · [deep dive](SEARCH.md)
- [Embeddings & vectors](reference/vectors.md)
- [Reactive queries](reference/reactive.md) · [deep dive](REACTIVE.md)
- [The key/value store](reference/kv.md)

## ORM

- [Models](reference/models.md)
- [Relations](reference/relations.md)

## AI Agents

- [The agent surface](reference/agents.md)
- [Defining tools](reference/tools.md)

## Realtime

- [Streaming & SSE](reference/streaming.md)
- [WebSockets](reference/websockets.md) · [deep dive](REALTIME.md)
- [PubSub](reference/pubsub.md) · [deep dive](REALTIME.md)
- [Channels & presence](reference/channels.md) · [deep dive](REALTIME.md)

## Testing

- [Testing](reference/testing.md)

## Operations

- [Tuning & limits](reference/options.md)
- [Operational endpoints](reference/ops.md)

## Deep dives

Long-form guides, maintained by hand and linked from the reference page they extend.

- [Actors & supervision](ACTORS.md)
- [Calls in Sutegi](CALLS.md)
- [Concurrency & throughput](CONCURRENCY.md)
- [Building clean, hexagonal apps in sutegi](HEXAGONAL.md)
- [JSON path queries](JSON.md)
- [Listeners — non-HTTP socket loops under the app lifecycle](LISTENERS.md)
- [Advisory locks](LOCKS.md)
- [Logging — one line format for the framework and the app](LOGGING.md)
- [Migrations](MIGRATIONS.md)
- [PostgreSQL extensions in Rust](PGEXT.md)
- [Reactive queries](REACTIVE.md)
- [Realtime: WebSockets, PubSub, Channels, Presence](REALTIME.md)
- [Full-text + hybrid search](SEARCH.md)
- [Tracing — OpenTelemetry on std](TRACING.md)
- [Streaming uploads](UPLOADS.md)

## Maintaining these docs

Every page is plain Markdown and the source of truth: edit it here and the
[documentation site](https://enekos.github.io/sutegi/) rebuilds from this folder
on merge (Jekyll with the just-the-docs theme, configured in `_config.yml`).

- A new page needs a `defaults` entry in `_config.yml` that names its title,
  section (`parent`) and position (`nav_order`), so the page itself stays free of
  front matter on GitHub. Add it to the lists above as well.
- Link pages with relative `.md` paths; the site rewrites them. Link anything
  outside `docs/` with a full GitHub URL.
- Diagrams are ` ```mermaid ` fences, rendered by both GitHub and the site.
- The docs workflow builds the site and checks every link on pull requests.
