mod accounts;
mod jev;
mod module_db;
mod module_ui;
mod modules;
pub(crate) mod muse;
mod muse_accounts;
mod overview;
mod service;

pub use jev::handle_update_jev_config;
pub use module_db::{
    handle_create_module_table, handle_delete_module_rows, handle_list_module_tables,
    handle_query_module_rows, handle_upsert_module_row,
};
pub use module_ui::{
    handle_get_module_config, handle_module_config_page, handle_module_config_page_for_id,
    handle_set_module_position, handle_update_module_config,
};
pub(crate) use modules::resolve_upgrade_source_candidate;
pub use modules::{
    clear_all_upgrade_locks, handle_get_module_doc, handle_get_upgrade_queue_status,
    handle_install_personal_module, handle_module_doc_page, handle_remove_personal_module,
    handle_set_module_state, handle_test_personal_module, handle_upgrade_all_modules,
    handle_upgrade_personal_module, handle_validate_module_config, try_acquire_upgrade,
    try_acquire_upgrade_with_ttl,
};
pub use muse::{handle_muse_manual_cleanup, handle_update_muse_config};
pub use muse_accounts::{
    handle_list_muse_accounts, handle_remove_muse_account, handle_reset_muse_cooldown,
    handle_toggle_muse_account, handle_update_muse_account, handle_upsert_muse_accounts,
};
pub use service::{
    handle_add_provider_accounts, handle_dashboard_asset, handle_dashboard_overview,
    handle_dashboard_page, handle_save_provider_settings, handle_update_gateway_config, mask_key,
    persist_jev_keys,
};
