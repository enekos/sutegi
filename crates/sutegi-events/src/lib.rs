//! **Event sourcing** for sutegi: state as an append-only log of facts.
//!
//! Instead of overwriting rows, an event-sourced app appends immutable events
//! (`"deposited"`, `"order.shipped"`) to per-entity **streams**, and derives
//! every current-state view from them: fold a stream into an [`Aggregate`] to
//! make a decision, or run [`Projections`] in the background to maintain
//! queryable read models. The log is the source of truth; everything else can
//! be rebuilt from it.
//!
//! Three pieces, all riding on the ORM's [`Backend`](sutegi_orm::Backend) seam
//! so the same code runs on SQLite (single-node) or Postgres (multi-pod):
//!
//! - [`EventStore`] — append events with **optimistic concurrency**
//!   ([`Expected`]), read streams, fold aggregates. Appends are transactional
//!   and safe across pods: conflicts surface as [`EventError::Conflict`].
//! - [`Aggregate`] — a `Default` state plus `apply(event)`; [`EventStore::load`]
//!   folds a stream into `(state, version)` for the load → decide → append loop.
//! - [`Projections`] — named background consumers with durable checkpoints.
//!   Each batch runs **in one transaction with the checkpoint update**, so a
//!   read model is exactly-once per projection and rebuildable via
//!   [`Projections::reset`].
//!
//! ```no_run
//! use sutegi_events::{event, EventStore, Expected};
//! use sutegi_json::Json;
//! use sutegi_orm::db::Db;
//!
//! let store = EventStore::new(Db::open("app.db").unwrap());
//! store.migrate().unwrap();
//! store
//!     .append(
//!         "account:42",
//!         Expected::NoStream,
//!         &[event("opened", Json::obj(vec![("owner", Json::str("eneko"))]))],
//!     )
//!     .unwrap();
//! ```
//!
//! ## Ordering and the global log
//!
//! Every event gets a gap-free global `position`, assigned inside the append
//! transaction as `MAX(position) + 1` and protected by the primary key: two
//! racing appends can't both commit the same position. On PostgreSQL appends
//! queue on a transaction-scoped advisory lock; on SQLite `BEGIN IMMEDIATE`
//! already admits one writer at a time. Readers paging `position > checkpoint` therefore never
//! skip an event — the property projections depend on. The cost is that
//! appends serialize at the head of the log (writes to *different* streams
//! still conflict on `position`); plenty for a typical app, and the honest
//! trade against gap-scanning complexity.
//!
//! A projection handler that keeps failing halts its projection — deliberate,
//! because ordered processing cannot skip an event. The batch rolls back and
//! is retried each poll; after [`Projections::park_after`] consecutive
//! failures the projection **parks** instead of retrying forever, with the
//! error on its checkpoint row ([`Projections::status`], `EventStore::stats`).
//! Fix the handler, then [`Projections::resume`]; the checkpoint hasn't moved.

mod projection;
mod store;

pub use projection::{
    DEFAULT_PARK_AFTER, ProjectionFn, ProjectionStatus, ProjectionWorkers, Projections,
};
pub use store::{EventError, EventStore, Expected, NewEvent, StoredEvent, append_tx, event};

/// Current state folded from a stream: start at `Default`, [`apply`]
/// (Aggregate::apply) each stored event in order. Keep `apply` pure — it runs
/// on every load and on any future replay.
///
/// Decision logic (command handling) stays outside the trait: load the
/// aggregate, decide, then [`EventStore::append`] with the loaded version as
/// [`Expected::Version`] so a concurrent writer surfaces as a conflict.
pub trait Aggregate: Default {
    fn apply(&mut self, event: &StoredEvent);
}
