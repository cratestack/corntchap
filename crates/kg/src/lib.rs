//! Code knowledge graph per repository (docs/plans/knowledge-graph.md): extraction, embedding client,
//! store and queries. No dependency on the server.
pub mod digest;
pub mod embed;
pub mod extract;
pub mod mentions;
pub mod model;
pub mod models;
pub mod qual;
pub mod query;
pub mod store;
