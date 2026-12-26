//! Smart collection materialization and shared virtual-library rules.

mod rules;
pub(crate) use rules::build_virtual_library_rules;
mod scope;
mod sync;

pub use rules::{
    TICKS_PER_MINUTE, apply_virtual_library_config_to_item_query, virtual_library_allowed_types,
};
pub(crate) use scope::physical_library_ids;
pub use scope::visible_physical_library_ids;
pub use sync::{
    evaluate_smart_collection_matched_ids, lock_smart_collection_sync,
    parse_smart_collection_config, refresh_all_smart_collections,
    sync_smart_collection_members_locked,
};
