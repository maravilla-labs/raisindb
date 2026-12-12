//! Repository trait implementations for RocksDB

mod archetypes;
mod audit;
mod branches;
pub(crate) mod compound_index;
mod element_types;
mod embedding_storage;
mod excerpt_fetcher;
mod fulltext_job_store;
mod garbage_collection;
mod identity;
mod node_types;
pub(crate) mod nodes;
mod oplog;
mod processing_rules;
mod property_index;
mod reference_index;
mod registry;
mod relations;
mod repository_management;
mod revisions;
pub(crate) mod schema_events;
mod session;
pub mod spatial_index;
mod system_updates;
mod tags;
mod tenant_ai_config;
mod tenant_auth_config;
mod tenant_embedding_config;
pub(crate) mod translations;
mod trees;
mod unique_index;
mod versioning;
mod workspaces;

pub use archetypes::ArchetypeRepositoryImpl;
pub use audit::{RocksDBAuditRepo, DEFAULT_AUDIT_READ_LIMIT};
pub(crate) use branches::lock_branch_record;
pub(crate) use branches::purge_branch_in_background;
pub use branches::BranchRepositoryImpl;
pub(crate) use branches::HeadWrite;
pub use compound_index::CompoundIndexRepositoryImpl;
pub use element_types::ElementTypeRepositoryImpl;
pub use embedding_storage::{RocksDBEmbeddingJobStore, RocksDBEmbeddingStorage};
pub use excerpt_fetcher::RocksDBExcerptFetcher;
pub use fulltext_job_store::RocksDbJobStore;
pub use garbage_collection::GarbageCollectionRepositoryImpl;
pub use identity::IdentityRepository;
pub use node_types::NodeTypeRepositoryImpl;
pub use nodes::NodeRepositoryImpl;
// Re-exported so the virtual-mount batch writer reuses the SAME unique-property
// walk the write path enforces, rather than mirroring it. (`hash_property_value`
// is already re-exported below.)
pub(crate) use nodes::crud::indexing::unique_indexes::extract_unique_property_names;
pub use oplog::{OpLogRepository, OpLogStats};
pub use processing_rules::{ProcessingRulesRepositoryImpl, CF_PROCESSING_RULES};
pub use property_index::orphans::{
    detect_property_index_orphans, PropertyIndexOrphan, PropertyIndexOrphanReason,
};
pub use property_index::PropertyIndexRepositoryImpl;
pub use reference_index::ReferenceIndexRepositoryImpl;
pub use registry::RegistryRepositoryImpl;
pub use relations::RelationRepositoryImpl;
pub use repository_management::RepositoryManagementRepositoryImpl;
pub use revisions::RevisionRepositoryImpl;
pub use session::SessionRepository;
pub use spatial_index::{
    ProximityResult, SpatialEntry, SpatialGeometryKind, SpatialIndexEntry, SpatialIndexRepository,
    DEFAULT_SPATIAL_MAX_ENTRIES_PER_CELL,
};
pub use system_updates::SystemUpdateRepositoryImpl;
pub use tags::TagRepositoryImpl;
pub use tenant_ai_config::TenantAIConfigRepository;
pub use tenant_auth_config::TenantAuthConfigRepository;
pub use tenant_embedding_config::{TenantEmbeddingConfigRepository, TenantEmbeddingSpecResolver};
pub use translations::RocksDBTranslationRepository;
pub use trees::TreeRepositoryImpl;
pub use unique_index::UniqueIndexManager;
pub use versioning::VersioningRepositoryImpl;
pub use workspaces::WorkspaceRepositoryImpl;

// Re-export helpers for internal use
pub(crate) use nodes::hash_property_value;
pub(crate) use nodes::StorageNode;
pub(crate) use nodes::{
    add_reference_index_entries, add_stale_reference_tombstones, walk_references,
};

// Re-export relation helpers for job handlers
pub(crate) use relations::collect_incoming_relations;
pub(crate) use relations::helpers::put_full_relation_to_batch;
pub(crate) use relations::helpers::{
    deserialize_full_relation, deserialize_relation_ref, get_relation_cf,
    is_tombstone as is_relation_tombstone, packed_adjacency_cleanup_puts, read_packed_relations_at,
    serialize_compact_relations, TOMBSTONE as RELATION_TOMBSTONE,
};

// Re-export node helpers for job handlers
pub(crate) use nodes::helpers::is_tombstone as is_node_tombstone;
