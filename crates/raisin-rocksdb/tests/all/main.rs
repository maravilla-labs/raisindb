//! All `raisin-rocksdb` integration tests, compiled into ONE binary.
//!
//! Each former `tests/<name>.rs` is now `tests/all/<name>.rs` and appears
//! below as a module. Cargo links one test binary per target, and each binary
//! statically links the whole dependency graph (rocksdb, tantivy, candle,
//! tesseract) — so 37 separate targets cost ~6 GB of `target/` and 37 link
//! steps. One target costs one.
//!
//! Running a single test now names the module:
//!
//! ```bash
//! cargo test -p raisin-rocksdb --test all ordered_children_keyset_test
//! cargo test -p raisin-rocksdb --test all ordered_children_keyset_test::forward_paging
//! ```
//!
//! Adding a test file? Drop it in `tests/all/` and add a `mod` line here.

// Helpers are shared per-module, so unused ones in a given module are expected.
#![allow(dead_code)]

mod apply_revision_capture_test;
mod apply_revision_immutability_bypass_test;
mod apply_revision_test;
mod audit_attribution_test;
mod backup_restore_probe_test;
mod backup_round_trip_test;
mod batch_get_equivalence_test;
mod batch_get_out_of_order_test;
mod batch_get_resolve_test;
mod batch_get_test;
mod block_overlay_cleanup_repair_test;
mod block_overlay_dead_generation_test;
mod block_overlay_delete_test;
mod branch_fork_index_copies_test;
mod branch_fork_publish_test;
mod branch_fork_spatial_index_test;
mod branch_head_monotonic_test;
mod branch_reset_test;
mod builtin_nodetype_resync_test;
mod checkpoint_network_test;
mod cluster_integration_test;
mod cluster_move_node_test;
mod compare_put_vs_add;
mod create_path_uniqueness_test;
mod cross_branch_displacement_test;
mod cross_branch_prune_replication_test;
mod debug_msgpack_issue;
mod deep_children_golden_test;
mod default_language_change_test;
mod delete_event_publish_test;
mod delete_order_tombstone_test;
mod delta_writer;
mod embedding_spec_hash_test;
mod encrypted_field_vaulting_test;
mod fulltext_job_store_integration;
mod fulltext_rebuild_language_test;
mod has_children_consistency;
mod history_gc_collapse;
mod history_gc_test;
mod hnsw_integration_test;
mod immutable_nodetype_test;
mod index_parity_test;
mod integration_tests;
mod legacy_node_op_test;
mod legacy_translation_op_test;
mod localized_name;
mod merge_apply_funnel_test;
mod merge_placement_test;
mod merge_resolution_applies_test;
mod merge_translation_resolution_test;
mod move_copy_to_workspace_root_test;
mod move_tree_compound_reindex_test;
mod move_tree_readback_test;
mod move_tree_stale_child_link_test;
mod multi_node_crdt_integration;
mod named_embedding_specs_test;
mod nested_reference_paths_test;
mod node_delete_index_backfill_test;
mod node_delete_index_test;
mod node_dev_rls_test;
mod node_dev_test;
mod node_history_test;
mod node_path_auto_backfill_test;
mod node_path_backfill_race_test;
mod node_path_tx_move_test;
mod node_path_writer_test;
mod node_record_replication_test;
mod node_service_event_once_test;
mod one_time_token_store_test;
mod oplog_write_read_test;
mod order_repair_test;
mod ordered_children_keyset_test;
mod perf_counters;
mod permission_resolution_tests;
mod phase2_read_fixes_test;
mod profile_breakdown;
mod profile_detailed;
mod profile_node_creation;
mod profile_put_detailed;
mod profile_put_operation;
mod promote_stale_values_test;
mod promotion_placement_test;
mod promotion_unique_cold_test;
mod promotion_unique_test;
mod property_index_reader_test;
mod quick_100node_test;
mod rebuild_preserves_chunks_test;
mod reference_index_consistency_test;
mod reference_retarget_test;
mod reference_walkers_agree_test;
mod rename_updates_node_identity_test;
mod reorder_persists_order_key_test;
mod replica_compound_state_test;
mod replicated_node_ops;
mod replication_attribution_test;
mod replication_baseline_test;
mod replication_out_of_order_test;
mod replication_performance_test;
mod repository_delete_purge_test;
mod revision_seek_test;
mod rls_integration_tests;
mod scheduled_invocation_test;
mod schema_event_local_publish_test;
mod secret_lifecycle_test;
mod simple_operation_capture_test;
mod spatial_compaction_test;
mod spatial_copy_test;
mod spatial_index_test;
mod spatial_policy_change_test;
mod storage_5ktest;
mod stranded_above_head_write_test;
mod subtree_document_order_test;
mod test_graph_algorithms;
mod test_nodetype_operation_msgpack;
mod test_relationships;
mod test_tombstone_handling;
mod translation_copy_test;
mod translation_delete_convergence_test;
mod translation_delete_read_rule_test;
mod translation_history_floor_test;
mod translation_replication_test;
mod translation_resync_test;
mod translation_substrate_test;
mod translation_tombstone_tx_test;
mod two_node_replication_test;
mod unique_claim_convergence_test;
mod user_home_key_test;
mod vector_regenerate_missing_test;
mod virtual_mount_sync_e2e_test;
mod workspace_replication_test;
